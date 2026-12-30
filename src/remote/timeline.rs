//! The turns of a chat, and starting a new chat from one of them:
//! `GET /api/sessions/{id}/timeline` and `POST /api/sessions/{id}/fork`.

use super::{Shared, auth::problem, catalog::scoped_session, error::ApiError};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_store::Store;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/sessions/{id}/timeline", get(timeline))
        .route("/api/sessions/{id}/fork", post(fork))
}

async fn timeline(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let store = Store::open(&shared.options.home)?;
        scoped_session(&store, &shared.options, &id)?;
        let turns = store.turn_timeline(&id)?;
        let current_turn = turns.len();
        Ok(json!({
            "session_id": id,
            "turns": turns,
            "current_turn": current_turn,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Storage worker failed"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForkRequest {
    up_to_seq: Option<i64>,
    title: Option<String>,
}

async fn fork(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    Json(body): Json<ForkRequest>,
) -> Response {
    if let Some(seq) = body.up_to_seq
        && seq <= 0
    {
        return problem(StatusCode::BAD_REQUEST, "up_to_seq must be positive");
    }
    if let Some(title) = body
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        && (title.chars().count() > 80 || title.chars().any(char::is_control))
    {
        return problem(
            StatusCode::BAD_REQUEST,
            "Fork title must contain 1–80 characters without control characters",
        );
    }

    let up_to_seq = body.up_to_seq;
    let title = body
        .title
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());

    let shared_for_task = Arc::clone(&shared);
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let mut store = Store::open(&shared_for_task.options.home)?;
        scoped_session(&store, &shared_for_task.options, &id)?;
        if store.is_subagent(&id)? {
            return Err(ApiError::bad_request(
                "Cannot fork a subagent child session",
            ));
        }
        let child_id = store
            .fork_session_with_title(&id, up_to_seq, title.as_deref())
            .map_err(|error| ApiError::conflict(format!("{error:#}")))?;
        let forked = store.session(&child_id)?;
        builder_app::agent::undo::copy_to_fork(&store, &forked.workspace, &id, &child_id)?;
        Ok(json!({
            "session_id": child_id,
            "title": forked.title,
            "forked_from": id,
            "up_to_seq": up_to_seq,
        }))
    })
    .await;

    match result {
        Ok(Ok(value)) => {
            shared.notify_event();
            (StatusCode::CREATED, Json(value)).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Storage worker failed"),
    }
}
