//! One relayed request: validate it, run it against the local remote API, and
//! always produce exactly one bounded response.
use anyhow::{Context, ensure};
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use builder_remote_protocol::{
    HostMessage, MAX_RESPONSE_BODY, MAX_WIRE_MESSAGE, request_body_limit,
};
use tower::ServiceExt;
use uuid::Uuid;

/// A gateway of the same protocol version that predates `content_type` drops the
/// whole link on a field it does not know, and nothing in the handshake tells
/// the host which one it reached. Gateways that know the field already work out
/// the type of every response the host relays, so it stays unsent until
/// `PROTOCOL_VERSION` goes up.
const UNSENT_CONTENT_TYPE: Option<String> = None;

/// What the host adds to every relayed request so the local API accepts it.
#[derive(Clone)]
pub(super) struct Authority {
    pub(super) token: String,
    pub(super) origin: String,
}

pub(super) struct Relayed {
    pub(super) request_id: String,
    pub(super) method: String,
    pub(super) path: String,
    pub(super) body: String,
}

pub(super) async fn dispatch(
    router: axum::Router,
    authority: &Authority,
    request: Relayed,
) -> HostMessage {
    let response = async {
        ensure!(
            Uuid::parse_str(&request.request_id).is_ok(),
            "Invalid gateway request ID"
        );
        ensure!(
            request.body.len() <= request_body_limit(&request.method, &request.path),
            "Gateway request body is too large"
        );
        ensure!(
            request.path.starts_with("/api/")
                && !request.path.starts_with("/api/gateway/")
                && request.path.len() <= 2048,
            "Gateway request path is outside the remote API"
        );
        if request.path == "/api/events" || request.path.starts_with("/api/events?") {
            return Ok::<_, anyhow::Error>((
                501,
                json_error("Live event streaming is not supported over gateway relay"),
            ));
        }
        let method: Method = request
            .method
            .parse()
            .context("Invalid gateway request method")?;
        ensure!(
            method == Method::GET || method == Method::POST,
            "Unsupported gateway request method"
        );
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(&request.path)
            .header("x-buildog-token", &authority.token);
        if method == Method::POST {
            builder = builder
                .header("origin", &authority.origin)
                .header("content-type", "application/json");
        }
        let response = router
            .oneshot(builder.body(Body::from(request.body))?)
            .await
            .context("Remote API failed")?;
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BODY)
            .await
            .context("Remote API response exceeded the gateway limit")?;
        let body =
            String::from_utf8(bytes.to_vec()).context("Remote API returned non-UTF-8 data")?;
        Ok::<_, anyhow::Error>((status, body))
    }
    .await;
    let (status, body) = match response {
        Ok(response) => response,
        Err(error) => (
            502,
            json_error(&format!("Host rejected the gateway request: {error:#}")),
        ),
    };
    HostMessage::Response {
        request_id: request.request_id,
        status,
        body,
        content_type: UNSENT_CONTENT_TYPE,
    }
}

/// An immediate answer for a request the host will not run.
pub(super) fn refusal(request_id: String, status: u16, message: &str) -> HostMessage {
    HostMessage::Response {
        request_id,
        status,
        body: json_error(message),
        content_type: UNSENT_CONTENT_TYPE,
    }
}

/// Serialises a host message for the wire. A response that would exceed the
/// wire limit after JSON escaping (control characters expand six-fold) is
/// replaced by an error for the same request rather than breaking the link.
pub(super) fn encode(message: &HostMessage) -> String {
    match serde_json::to_string(message) {
        Ok(text) if text.len() <= MAX_WIRE_MESSAGE => text,
        _ => {
            let fallback = match message {
                HostMessage::Response { request_id, .. } => refusal(
                    request_id.clone(),
                    502,
                    "Remote API response exceeded the gateway limit",
                ),
                HostMessage::Hello { .. } | HostMessage::Event { .. } => return String::new(),
            };
            serde_json::to_string(&fallback).unwrap_or_default()
        }
    }
}

fn json_error(message: &str) -> String {
    serde_json::to_string(&serde_json::json!({"error":message}))
        .unwrap_or_else(|_| "{\"error\":\"Host request failed\"}".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    fn relayed(path: &str) -> Relayed {
        Relayed {
            request_id: Uuid::new_v4().to_string(),
            method: "GET".into(),
            path: path.into(),
            body: String::new(),
        }
    }

    fn authority() -> Authority {
        Authority {
            token: "token".into(),
            origin: "https://buildog.example.com".into(),
        }
    }

    #[tokio::test]
    async fn gateway_paths_and_foreign_paths_never_reach_the_api() {
        let router =
            axum::Router::new().fallback(get(|| async { axum::http::StatusCode::IM_A_TEAPOT }));
        for path in ["/api/gateway/status", "/healthz"] {
            let HostMessage::Response { status, .. } =
                dispatch(router.clone(), &authority(), relayed(path)).await
            else {
                unreachable!()
            };
            assert_eq!(status, 502, "{path}");
        }
    }

    /// What a gateway released before `content_type` accepts from a host.
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    enum EarlierHostMessage {
        Response {
            request_id: String,
            status: u16,
            body: String,
        },
    }

    #[tokio::test]
    async fn an_earlier_gateway_reads_every_response() {
        let router = axum::Router::new()
            .route("/api/json", get(|| async { axum::Json(1) }))
            .route("/api/text", get(|| async { "1" }));
        let mut sent = vec![refusal("refused".into(), 503, "busy")];
        for path in ["/api/json", "/api/text", "/api/events", "/healthz"] {
            sent.push(dispatch(router.clone(), &authority(), relayed(path)).await);
        }
        for message in sent {
            let text = encode(&message);
            let EarlierHostMessage::Response {
                request_id,
                status,
                body,
            } = serde_json::from_str(&text).unwrap_or_else(|error| panic!("{error}: {text}"));
            assert!(!request_id.is_empty() && status >= 200 && !body.is_empty());
        }
    }

    #[tokio::test]
    async fn the_local_token_is_attached_to_relayed_requests() {
        let router = axum::Router::new().route(
            "/api/echo",
            get(|headers: axum::http::HeaderMap| async move {
                headers["x-buildog-token"].to_str().unwrap().to_owned()
            }),
        );
        let HostMessage::Response { status, body, .. } =
            dispatch(router, &authority(), relayed("/api/echo")).await
        else {
            unreachable!()
        };
        assert_eq!((status, body.as_str()), (200, "token"));
    }

    #[tokio::test]
    async fn sse_events_route_returns_501_over_gateway_relay() {
        let router = axum::Router::new();
        let HostMessage::Response { status, body, .. } =
            dispatch(router, &authority(), relayed("/api/events")).await
        else {
            unreachable!()
        };
        assert_eq!(status, 501);
        assert!(body.contains("Live event streaming"), "{body}");
    }

    #[tokio::test]
    async fn large_post_run_body_is_relayed_while_other_routes_stay_capped() {
        use axum::{extract::DefaultBodyLimit, routing::post};
        use builder_remote_protocol::{MAX_REQUEST_BODY, MAX_RUN_REQUEST_BODY};

        let router = axum::Router::new()
            .route(
                "/api/run",
                post(|body: String| async move { body.len().to_string() })
                    .layer(DefaultBodyLimit::max(MAX_RUN_REQUEST_BODY)),
            )
            .route(
                "/api/pause",
                post(|body: String| async move { body.len().to_string() }),
            );
        let large_body = "x".repeat(MAX_REQUEST_BODY + 32 * 1024);

        let HostMessage::Response { status, body, .. } = dispatch(
            router.clone(),
            &authority(),
            Relayed {
                request_id: Uuid::new_v4().to_string(),
                method: "POST".into(),
                path: "/api/run".into(),
                body: large_body.clone(),
            },
        )
        .await
        else {
            unreachable!()
        };
        assert_eq!(status, 200);
        assert_eq!(body, large_body.len().to_string());

        let HostMessage::Response { status, body, .. } = dispatch(
            router,
            &authority(),
            Relayed {
                request_id: Uuid::new_v4().to_string(),
                method: "POST".into(),
                path: "/api/pause".into(),
                body: large_body,
            },
        )
        .await
        else {
            unreachable!()
        };
        assert_eq!(status, 502);
        assert!(body.contains("too large"), "{body}");
    }

    #[test]
    fn an_oversized_encoding_becomes_an_error_for_the_same_request() {
        let request_id = Uuid::new_v4().to_string();
        let message = HostMessage::Response {
            request_id: request_id.clone(),
            status: 200,
            body: "\u{1}".repeat(MAX_RESPONSE_BODY),
            content_type: None,
        };
        let text = encode(&message);
        assert!(text.len() <= MAX_WIRE_MESSAGE);
        let decoded: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded["request_id"], request_id.as_str());
        assert_eq!(decoded["status"], 502);
    }
}
