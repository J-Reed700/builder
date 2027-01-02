//! Bounded request relay. Ambiguous mutations are never replayed.
use super::security::{
    check_optional_origin, constant_time_equal, identity, peer_ip, problem, require_origin,
};
use super::{MAX_PENDING_REQUESTS, PendingRequest, REQUEST_TIMEOUT, RUN_REQUEST_TIMEOUT, Shared};
use crate::locked;
use axum::{
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use builder_remote_protocol::{GatewayMessage, MAX_WIRE_MESSAGE, RUN_PATH, request_body_limit};
use std::sync::Arc;
use tokio::sync::oneshot;
use uuid::Uuid;

/// Own a registry slot for exactly the lifetime of its response future.
/// Dropping the future releases capacity; a dispatched host action is never
/// cancelled or replayed, and a late response is simply no longer observed.
struct PendingResponse<'a> {
    shared: &'a Shared,
    request_id: &'a str,
}

impl Drop for PendingResponse<'_> {
    fn drop(&mut self) {
        locked(&self.shared.pending).remove(self.request_id);
    }
}

pub(super) async fn proxy(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let owner = match identity(request.headers(), peer_ip(request.extensions()), &shared) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    let method = request.method().clone();
    if method != Method::GET && method != Method::POST {
        return problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "Unsupported remote API method",
        );
    }
    let origin_check = if method == Method::POST {
        require_origin(request.headers(), &shared)
    } else {
        check_optional_origin(request.headers(), &shared)
    };
    if let Err(response) = origin_check {
        return *response;
    }
    let route_path = request.uri().path().to_owned();
    let is_mcp_frame =
        method == Method::GET && route_path == builder_remote_protocol::MCP_FRAME_PATH;
    let is_run_post = method == Method::POST && route_path == RUN_PATH;
    let body_limit = request_body_limit(method.as_str(), &route_path);
    let path = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or(&route_path)
        .to_owned();
    if path.len() > 2048 {
        return problem(StatusCode::URI_TOO_LONG, "Remote API path is too long");
    }
    let too_large = if is_run_post {
        "This message is too large for the gateway. Attach fewer or smaller images."
    } else {
        "Remote API body is too large"
    };
    let body = match to_bytes(request.into_body(), body_limit).await {
        Ok(body) => match String::from_utf8(body.to_vec()) {
            Ok(body) => body,
            Err(_) => return problem(StatusCode::BAD_REQUEST, "Remote API body must be UTF-8"),
        },
        Err(_) => {
            return problem(StatusCode::PAYLOAD_TOO_LARGE, too_large);
        }
    };
    // Under the device's lock, so a host unpaired or paired anew meanwhile is
    // never sent a request on the connection it had before.
    let connection = {
        let device = locked(&shared.device);
        let connection = locked(&shared.connection);
        connection
            .as_ref()
            .filter(|connection| {
                connection.owner == owner
                    && device.as_ref().is_some_and(|device| {
                        device.id == connection.device_id
                            && device.owner == owner
                            && constant_time_equal(&device.token_hash, &connection.token_hash)
                    })
            })
            .cloned()
    };
    let Some(connection) = connection else {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "Buildog host is offline");
    };
    let request_id = Uuid::new_v4().to_string();
    let message = GatewayMessage::Request {
        request_id: request_id.clone(),
        method: method.to_string(),
        path,
        body,
    };
    // Guard against adversarial JSON escaping (e.g., control chars expanding 6x)
    // exceeding the host WebSocket frame limit and dropping the live link.
    if let GatewayMessage::Request { ref body, .. } = message
        && body.len() > MAX_WIRE_MESSAGE / 6
    {
        let wire_len = serde_json::to_string(&message)
            .map(|encoded| encoded.len())
            .unwrap_or(usize::MAX);
        if wire_len > MAX_WIRE_MESSAGE {
            return problem(StatusCode::PAYLOAD_TOO_LARGE, too_large);
        }
    }
    let (reply, response) = oneshot::channel();
    {
        let mut pending = locked(&shared.pending);
        if pending.len() >= MAX_PENDING_REQUESTS {
            return problem(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many pending host requests",
            );
        }
        pending.insert(
            request_id.clone(),
            PendingRequest {
                generation: connection.generation.clone(),
                reply,
            },
        );
    }
    let _pending = PendingResponse {
        shared: &shared,
        request_id: &request_id,
    };
    if connection.outgoing.try_send(message).is_err() {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Buildog host connection is busy",
        );
    }
    let timeout = if is_run_post {
        RUN_REQUEST_TIMEOUT
    } else {
        REQUEST_TIMEOUT
    };
    match tokio::time::timeout(timeout, response).await {
        Ok(Ok(device_response)) => {
            let status =
                StatusCode::from_u16(device_response.status).unwrap_or(StatusCode::BAD_GATEWAY);
            let content_type = resolve_content_type(
                is_mcp_frame,
                status,
                device_response.content_type.as_deref(),
            );
            let mut response = (status, Body::from(device_response.body)).into_response();
            response.headers_mut().insert(CONTENT_TYPE, content_type);
            response
        }
        Ok(Err(_)) | Err(_) => uncertain_response(&method),
    }
}

/// Strictly allowlist relayed `Content-Type` values:
/// - `text/html; charset=utf-8` is allowed ONLY for `200 OK` responses on `/api/mcp/apps/frame`
///   (and is also the default for legacy hosts that omit `content_type` on that route).
/// - All other routes allow only `application/json` or `text/plain` (with optional `charset=utf-8`),
///   falling back to `application/json; charset=utf-8`.
pub(super) fn resolve_content_type(
    is_mcp_frame: bool,
    status: StatusCode,
    raw: Option<&str>,
) -> HeaderValue {
    let allow_html = is_mcp_frame && status == StatusCode::OK;
    let default = if allow_html {
        HeaderValue::from_static("text/html; charset=utf-8")
    } else {
        HeaderValue::from_static("application/json; charset=utf-8")
    };
    let Some(raw) = raw else {
        return default;
    };
    let normalized = raw.trim().to_ascii_lowercase();
    let mut parts = normalized.split(';');
    let media_type = parts.next().map(str::trim).unwrap_or("");
    let valid_params = parts
        .map(str::trim)
        .filter(|param| !param.is_empty())
        .all(|param| param == "charset=utf-8");
    if !valid_params {
        return default;
    }
    match media_type {
        "text/html" if allow_html => HeaderValue::from_static("text/html; charset=utf-8"),
        "application/json" => HeaderValue::from_static("application/json; charset=utf-8"),
        "text/plain" => HeaderValue::from_static("text/plain; charset=utf-8"),
        _ => default,
    }
}

fn uncertain_response(method: &Method) -> Response {
    if *method == Method::POST {
        problem(
            StatusCode::BAD_GATEWAY,
            "Connection lost before Buildog acknowledged this request; inspect the chat before trying again",
        )
    } else {
        problem(
            StatusCode::BAD_GATEWAY,
            "Connection to the Buildog host was lost",
        )
    }
}
