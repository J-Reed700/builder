//! The status a failed remote request answers with. Handlers that can fail
//! for more than one reason return `Result<_, ApiError>`; an `anyhow::Error`
//! converts into a 409, as the routes that predate this type always answered.

use super::{auth::problem, ceiling::Refused};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

#[derive(Debug)]
pub(super) struct ApiError {
    pub(super) status: StatusCode,
    pub(super) message: String,
    /// Fields added to the `{"error": …}` body, such as the files a
    /// confirmation is asked for.
    extra: Option<Value>,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            extra: None,
        }
    }
    pub(super) fn with_body(mut self, extra: Value) -> Self {
        self.extra = Some(extra);
        self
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
    pub(super) fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::conflict(format!("{error:#}"))
    }
}

impl From<Refused> for ApiError {
    fn from(refused: Refused) -> Self {
        Self::forbidden(refused.message())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let Some(Value::Object(extra)) = self.extra else {
            return problem(self.status, &self.message);
        };
        let mut body = serde_json::Map::from_iter([("error".to_owned(), json!(self.message))]);
        body.extend(extra);
        (self.status, Json(Value::Object(body))).into_response()
    }
}
