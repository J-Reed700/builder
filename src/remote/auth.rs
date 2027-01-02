use super::Shared;
use anyhow::{Result, ensure};
use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use builder_store::Store;
use serde_json::json;
use std::{
    io::{Read, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};
use subtle::ConstantTimeEq;
use uuid::Uuid;

pub(super) fn load_token(home: &Path) -> Result<String> {
    drop(Store::open(home)?);
    let path = home.join("remote-token");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            file.write_all(token.as_bytes())?;
            file.sync_all()?;
            Ok(token)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(&path)?;
            ensure!(
                metadata.file_type().is_file(),
                "remote-token must be a regular file"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    metadata.permissions().mode() & 0o077 == 0,
                    "remote-token must be private: chmod 600 the token file"
                );
            }
            let mut token = String::new();
            std::fs::File::open(path)?
                .take(129)
                .read_to_string(&mut token)?;
            ensure!(
                builder_remote_protocol::is_hex_secret(&token),
                "Invalid remote-token; stop remote control and remove the file to regenerate it"
            );
            Ok(token)
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) async fn headers(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let is_mcp_frame = path == builder_remote_protocol::MCP_FRAME_PATH;
    let is_immutable_asset = builder_remote_protocol::is_immutable_asset_path(&path);
    let mut response = next.run(request).await;
    for &(key, value) in builder_remote_protocol::COMMON_SECURITY_HEADERS {
        response
            .headers_mut()
            .insert(key, HeaderValue::from_static(value));
    }
    if is_immutable_asset && matches!(response.status(), StatusCode::OK | StatusCode::NOT_MODIFIED)
    {
        response.headers_mut().insert(
            "cache-control",
            HeaderValue::from_static(builder_remote_protocol::CACHE_CONTROL_IMMUTABLE),
        );
    }
    let specific = if is_mcp_frame {
        builder_remote_protocol::MCP_FRAME_SECURITY_HEADERS
    } else {
        builder_remote_protocol::DEFAULT_SECURITY_HEADERS
    };
    for &(key, value) in specific {
        response
            .headers_mut()
            .insert(key, HeaderValue::from_static(value));
    }
    response
}

/// Whether `path` performs potentially heavy workspace git/filesystem scanning
/// that should be isolated from lightweight metadata and approval routes.
fn is_heavy_workspace_route(path: &str) -> bool {
    path == "/api/changes"
        || path == "/api/files/search"
        || path == "/api/worktrees"
        || path.starts_with("/api/worktrees/")
}

/// Default wall-clock limit for authenticated API requests (below the gateway's 12s limit).
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Wall-clock limit for `POST /api/run` (above `execution::http`'s 15s startup
/// deadline and below the gateway's 20s `/api/run` limit).
pub(super) const RUN_REQUEST_TIMEOUT: Duration = Duration::from_secs(18);

pub(super) async fn authenticate(
    State(shared): State<Arc<Shared>>,
    request: Request,
    next: Next,
) -> Response {
    let supplied = request
        .headers()
        .get("x-buildog-token")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if supplied.len() != shared.token.len()
        || !bool::from(supplied.as_bytes().ct_eq(shared.token.as_bytes()))
    {
        return problem(
            StatusCode::UNAUTHORIZED,
            "Enter the host's remote-control token",
        );
    }
    // No cookie auth or CORS. Browser writes must come from the configured exact origin,
    // and duplicate or non-ASCII Origin headers are never accepted on any method.
    let mut origins = request.headers().get_all("origin").iter();
    let origin_ok = match (origins.next(), origins.next()) {
        (None, _) => request.method() == axum::http::Method::GET,
        (Some(value), None) => value.to_str().ok() == Some(shared.options.origin.as_str()),
        (Some(_), Some(_)) => false,
    };
    if !origin_ok {
        return problem(
            StatusCode::FORBIDDEN,
            "Browser origin differs from buildog remote --origin",
        );
    }
    let lane = if is_heavy_workspace_route(request.uri().path()) {
        &shared.heavy_readers
    } else {
        &shared.readers
    };
    let Ok(_permit) = lane.clone().try_acquire_owned() else {
        return problem(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
    };
    let timeout =
        if request.method() == axum::http::Method::POST && request.uri().path() == "/api/run" {
            RUN_REQUEST_TIMEOUT
        } else {
            REQUEST_TIMEOUT
        };
    match tokio::time::timeout(timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_) => problem(
            StatusCode::REQUEST_TIMEOUT,
            "Request timed out; refresh status before taking another action",
        ),
    }
}

pub(super) fn problem(code: StatusCode, message: &str) -> Response {
    (code, Json(json!({"error":message}))).into_response()
}
pub(super) fn failure(error: anyhow::Error) -> Response {
    problem(StatusCode::CONFLICT, &format!("{error:#}"))
}
