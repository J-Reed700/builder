//! One relayed request: validate it, run it against the local remote API, and
//! always produce exactly one bounded response.
use anyhow::{Context, ensure};
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use builder_remote_protocol::{HostMessage, MAX_REQUEST_BODY, MAX_RESPONSE_BODY, MAX_WIRE_MESSAGE};
use tower::ServiceExt;
use uuid::Uuid;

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
            request.body.len() <= MAX_REQUEST_BODY,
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
                Some("application/json; charset=utf-8".to_owned()),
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
            .header("x-builder-token", &authority.token);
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
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BODY)
            .await
            .context("Remote API response exceeded the gateway limit")?;
        let body =
            String::from_utf8(bytes.to_vec()).context("Remote API returned non-UTF-8 data")?;
        Ok::<_, anyhow::Error>((status, body, content_type))
    }
    .await;
    let (status, body, content_type) = match response {
        Ok(response) => response,
        Err(error) => (
            502,
            json_error(&format!("Host rejected the gateway request: {error:#}")),
            Some("application/json; charset=utf-8".to_owned()),
        ),
    };
    HostMessage::Response {
        request_id: request.request_id,
        status,
        body,
        content_type,
    }
}

/// An immediate answer for a request the host will not run.
pub(super) fn refusal(request_id: String, status: u16, message: &str) -> HostMessage {
    HostMessage::Response {
        request_id,
        status,
        body: json_error(message),
        content_type: Some("application/json; charset=utf-8".to_owned()),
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
                HostMessage::Hello { .. } => return String::new(),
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
            origin: "https://builder.example.com".into(),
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

    #[tokio::test]
    async fn the_local_token_is_attached_to_relayed_requests() {
        let router = axum::Router::new().route(
            "/api/echo",
            get(|headers: axum::http::HeaderMap| async move {
                headers["x-builder-token"].to_str().unwrap().to_owned()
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
