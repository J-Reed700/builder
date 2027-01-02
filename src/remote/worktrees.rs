//! The checkouts worktree subagents are working in: `GET /api/worktrees` says
//! how much each has changed, and `GET /api/worktrees/{session}/diff` shows it.
//!
//! A checkout exists only while its subagent works, so a finished subagent has
//! none. What the subagents are doing is in the host's status.

use super::{
    Shared,
    catalog::scoped_session,
    changes::{collect_changes, count_changes},
    error::ApiError,
    files::Policy,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    routing::get,
};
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
    let session_id = query.session.clone();
    if let Err(error) = shared
        .with_store(move |shared, store| {
            scoped_session(store, &shared.options, &session_id)?;
            Ok(())
        })
        .await
    {
        return error.into_response();
    }
    let checkouts = shared.subagents.checkouts(Some(&query.session));
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let worktrees: Vec<Value> = checkouts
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
    .unwrap_or_else(|_| Err(ApiError::internal("Worktree worker failed")));
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn diff(State(shared): State<Arc<Shared>>, Path(session): Path<String>) -> Response {
    let Some((subagent, checkout)) = shared
        .subagents
        .checkouts(None)
        .into_iter()
        .find(|(subagent, _)| subagent.session_id == session)
    else {
        return ApiError::not_found("This subagent has no worktree now").into_response();
    };
    let parent_id = subagent.parent_id;
    if let Err(error) = shared
        .with_store(move |shared, store| {
            scoped_session(store, &shared.options, &parent_id)?;
            Ok(())
        })
        .await
    {
        return error.into_response();
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let policy = Policy::for_checkout(&shared.options, &checkout)?;
        Ok(collect_changes(&policy)?)
    })
    .await
    .unwrap_or_else(|_| Err(ApiError::internal("Worktree diff worker failed")));
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}
