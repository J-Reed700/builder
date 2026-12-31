//! The status a failed remote request answers with. Handlers that can fail
//! for more than one reason return `Result<_, ApiError>`; an `anyhow::Error`
//! converts into a 409, as the routes that predate this type always answered.

use super::{RemoteOptions, Shared, auth::problem, ceiling::Refused};
use axum::{
    Json,
    extract::{Request, State},
    http::{
        StatusCode,
        header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING},
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

#[derive(Debug)]
pub(super) struct ApiError {
    pub(super) status: StatusCode,
    pub(super) message: String,
    /// Fields added to the `{"error": …}` body, such as the files a
    /// confirmation is asked for.
    extra: Option<Value>,
    /// The refusal may not last ([`Transient`]).
    transient: bool,
}

/// Marks a refusal that may not last: the chat or the host is busy, or the
/// chat is paused or archived, for now. Kept on the response for the host's
/// own callers, such as the delivery of subagent reports, which tries again
/// after such a refusal and accepts any other; a browser sees the 409 alone.
#[derive(Debug, Clone, Copy)]
pub(super) struct Transient;

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            extra: None,
            transient: false,
        }
    }
    pub(super) fn with_body(mut self, extra: Value) -> Self {
        self.extra = Some(extra);
        self
    }
    pub(super) fn too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, message)
    }
    pub(super) fn unsupported_media(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, message)
    }
    pub(super) fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
    pub(super) fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }
    pub(super) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    pub(super) fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }
    pub(super) fn timed_out(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, message)
    }
    pub(super) fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }
    /// A 409 that may not last ([`Transient`]).
    pub(super) fn transient(message: impl Into<String>) -> Self {
        Self {
            transient: true,
            ..Self::conflict(message)
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::conflict(format!("{error:#}"))
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(error: serde_json::Error) -> Self {
        Self::conflict(format!("{error}"))
    }
}

impl From<std::io::Error> for ApiError {
    fn from(error: std::io::Error) -> Self {
        Self::conflict(format!("{error}"))
    }
}

impl From<Refused> for ApiError {
    fn from(refused: Refused) -> Self {
        Self::forbidden(refused.message())
    }
}

impl From<super::catalog::FolderError> for ApiError {
    fn from(error: super::catalog::FolderError) -> Self {
        match error {
            super::catalog::FolderError::Invalid(message) => Self::bad_request(message),
            super::catalog::FolderError::Forbidden(message) => Self::forbidden(message),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = match self.extra {
            Some(Value::Object(extra)) => {
                let mut body =
                    serde_json::Map::from_iter([("error".to_owned(), json!(self.message))]);
                body.extend(extra);
                (self.status, Json(Value::Object(body))).into_response()
            }
            _ => problem(self.status, &self.message),
        };
        if self.transient {
            response.extensions_mut().insert(Transient);
        }
        response
    }
}

/// The host's own paths in the spellings an error message may carry, read
/// once when the host starts so that answering an error never touches the
/// file system.
pub(super) struct HostPaths {
    /// The exposed folder, as configured and as the file system names it.
    workspaces: Vec<String>,
    /// The data and configuration directories, likewise.
    hidden: Vec<String>,
}

impl HostPaths {
    pub(super) fn of(options: &RemoteOptions) -> Self {
        let spellings = |path: &Path| {
            let mut spellings = vec![path.to_string_lossy().into_owned()];
            if let Ok(canonical) = dunce::canonicalize(path) {
                spellings.push(canonical.to_string_lossy().into_owned());
            }
            spellings
        };
        Self {
            workspaces: spellings(&options.workspace),
            hidden: [&options.home, &options.config_home]
                .into_iter()
                .flat_map(|path| spellings(path))
                .collect(),
        }
    }

    /// `text` made safe to show a browser: the exposed folder becomes a
    /// relative path, and the data and configuration directories (usually
    /// under a home directory that carries the user's name) become `~`.
    pub(super) fn scrub(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for root in &self.workspaces {
            out = out.replace(&format!("{root}/"), "");
            out = out.replace(root, ".");
        }
        for hidden in self.hidden.iter().filter(|hidden| hidden.len() > 1) {
            out = out.replace(hidden, "~");
        }
        out
    }
}

/// Every error response of the API has the one shape `{"error": "..."}`,
/// whoever produced it: a handler, the auth layer, or an extractor that
/// refused the request (bad JSON syntax, a wrong content type, a body over
/// the limit), which would otherwise answer in plain text. The message is
/// scrubbed of host paths ([`HostPaths::scrub`]). The rest of the response, its
/// headers included (an `Allow` on a 405), is the one that was produced.
pub(super) async fn normalize(
    State(shared): State<Arc<Shared>>,
    request: Request,
    next: Next,
) -> Response {
    let response = next.run(request).await;
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024)
        .await
        .unwrap_or_default();
    let mut value = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(|value| value.get("error").is_some_and(Value::is_string))
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim();
            let message = if text.is_empty() {
                status.canonical_reason().unwrap_or("Request failed")
            } else {
                text
            };
            json!({"error": message})
        });
    if let Some(Value::String(message)) = value.get_mut("error") {
        *message = shared.paths.scrub(message);
    }
    let mut rebuilt = (status, Json(value)).into_response();
    // What describes the body is the new body's own; the rest stays.
    for (name, value) in &parts.headers {
        if ![
            CONTENT_TYPE,
            CONTENT_LENGTH,
            CONTENT_ENCODING,
            TRANSFER_ENCODING,
        ]
        .contains(name)
        {
            rebuilt.headers_mut().append(name.clone(), value.clone());
        }
    }
    rebuilt
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, middleware, routing::post};

    /// What `normalize` makes of the answers of a host started on a
    /// workspace under the user's home.
    async fn answered(path: &str, method: reqwest::Method) -> reqwest::Response {
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("work");
        std::fs::create_dir(&workspace).unwrap();
        builder_config::Config::default().save(home.path()).unwrap();
        let control = super::super::RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.clone(),
            profile: None,
            flags: Default::default(),
            approval: builder_app::agent::ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:1".into(),
        })
        .unwrap();
        let shared = control.shared.clone();
        let canonical = dunce::canonicalize(&workspace).unwrap();
        let failing = move || {
            let message = format!("could not read {}/src/lib.rs", canonical.display());
            async move { ApiError::internal(message) }
        };
        let app = Router::new()
            .route("/fails", post(failing.clone()))
            .route("/only-post", post(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(shared, normalize));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await });
        reqwest::Client::new()
            .request(method, format!("http://127.0.0.1:{port}{path}"))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_error_keeps_the_headers_of_the_response_it_replaces() {
        let response = answered("/only-post", reqwest::Method::GET).await;
        assert_eq!(response.status(), 405);
        assert_eq!(response.headers()["allow"], "POST");
        assert_eq!(response.headers()["content-type"], "application/json");
        let body: Value = response.json().await.unwrap();
        assert!(body["error"].is_string(), "{body}");
    }

    #[tokio::test]
    async fn host_paths_are_scrubbed_from_an_error_message() {
        let response = answered("/fails", reqwest::Method::POST).await;
        assert_eq!(response.status(), 500);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], "could not read src/lib.rs");
    }
}
