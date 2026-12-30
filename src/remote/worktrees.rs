//! The checkouts worktree subagents are working in: `GET /api/worktrees` says
//! how much each has changed, and `GET /api/worktrees/{session}/diff` shows it.
//!
//! A checkout exists only while its subagent works, so a finished subagent has
//! none. What the subagents are doing is in the host's status.

use super::{
    Shared,
    auth::problem,
    catalog::scoped_session,
    changes::{collect_changes, count_changes},
    error::ApiError,
    files::Policy,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use builder_store::Store;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/worktrees", get(list))
        .route("/api/worktrees/{session}/diff", get(diff))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorktreesQuery {
    /// The chat whose subagents are asked for.
    session: String,
}

async fn list(State(shared): State<Arc<Shared>>, Query(query): Query<WorktreesQuery>) -> Response {
    respond(shared, move |shared, store| {
        scoped_session(store, &shared.options, &query.session)?;
        let worktrees: Vec<Value> = shared
            .subagents
            .checkouts(Some(&query.session))
            .into_iter()
            // One that has just finished has no folder to count.
            .filter_map(|(subagent, checkout)| {
                let policy = Policy::for_checkout(&shared.options, &checkout).ok()?;
                Some(json!({
                    "session_id": subagent.session_id,
                    "changes": count_changes(&policy),
                }))
            })
            .collect();
        Ok(json!({ "worktrees": worktrees }))
    })
    .await
}

async fn diff(State(shared): State<Arc<Shared>>, Path(session): Path<String>) -> Response {
    respond(shared, move |shared, store| {
        let (subagent, checkout) = shared
            .subagents
            .checkouts(None)
            .into_iter()
            .find(|(subagent, _)| subagent.session_id == session)
            .ok_or_else(|| ApiError::not_found("This subagent has no worktree now"))?;
        scoped_session(store, &shared.options, &subagent.parent_id)?;
        let policy = Policy::for_checkout(&shared.options, &checkout)?;
        Ok(collect_changes(&policy)?)
    })
    .await
}

async fn respond(
    shared: Arc<Shared>,
    work: impl FnOnce(&Shared, &Store) -> Result<Value, ApiError> + Send + 'static,
) -> Response {
    let result = tokio::task::spawn_blocking(move || {
        let store = Store::open(&shared.options.home)?;
        work(&shared, &store)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Worktree worker failed"),
    }
}
