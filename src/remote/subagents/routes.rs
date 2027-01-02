//! HTTP routes for listing, recovering, stopping, and messaging subagents.

use super::pump::{drain_approvals, ensure_background_pump};
use crate::remote::{
    Shared, auth::problem, catalog, error::ApiError, execution, session::Admitted,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_app::agent::{FollowupSubagentRequest, SubagentSnapshot};
use builder_core::domain::{
    session::{ChatListRepository, Reopen},
    subagent::SubagentRepository,
};
use builder_provider::{Endpoint, Provider};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

pub(crate) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/sessions/{id}/subagents", get(list_subagents))
        .route(
            "/api/sessions/{id}/subagents/recover",
            post(recover_subagents),
        )
        .route(
            "/api/sessions/{id}/subagents/{subagent_id}/messages",
            get(subagent_messages),
        )
        .route(
            "/api/sessions/{id}/subagents/{subagent_id}/stop",
            post(stop_subagent),
        )
        .route(
            "/api/sessions/{id}/subagents/{subagent_id}/message",
            post(message_subagent),
        )
}

/// Paginated subagent transcript returning enriched history entries (including
/// full `tool_calls`, `reasoning`, `call_summaries`, and `tool_outcome`) with
/// optional `before` sequence pagination.
async fn subagent_messages(
    State(shared): State<Arc<Shared>>,
    Path((id, subagent_id)): Path<(String, String)>,
    Query(query): Query<catalog::HistoryQuery>,
) -> Response {
    let result = shared
        .with_store(move |shared, store| {
            let parent = catalog::scoped_session(store, &shared.options, &id)?;
            let child = store
                .subagent(&subagent_id)?
                .ok_or_else(|| ApiError::not_found("Subagent session not found"))?;
            if child.parent_id != parent.id {
                return Err(ApiError::not_found("Subagent session not found"));
            }
            catalog::enriched_history_page(
                store,
                &child.session_id,
                query.before,
                query.include_archived,
            )
        })
        .await;
    match result {
        Ok(page) => Json(page).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Pure read-only listing of a chat's persisted and live subagents.
/// Orphaned subagent recovery mutates persistent state and queues follow-up
/// deliveries, so it runs only on explicit `POST` transitions (`POST /api/run`
/// or `POST /api/sessions/{id}/subagents/recover`), never on `GET`.
async fn list_subagents(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    let live = shared.subagents.snapshots_for_parent(&id);
    let mut by_session: HashMap<String, SubagentSnapshot> = live
        .into_iter()
        .map(|s| (s.session_id.clone(), s))
        .collect();

    let records = match shared
        .with_store(move |shared, store| {
            catalog::scoped_session(store, &shared.options, &id)?;
            Ok(store.list_subagents(&id)?)
        })
        .await
    {
        Ok(records) => records,
        Err(error) => return error.into_response(),
    };

    let mut out = Vec::with_capacity(records.len().max(by_session.len()));
    for rec in records {
        if let Some(snap) = by_session.remove(&rec.session_id) {
            out.push(snap);
        } else {
            out.push(SubagentSnapshot {
                call_id: rec.call_id,
                session_id: rec.session_id,
                parent_id: rec.parent_id,
                description: rec.description,
                model: rec.model,
                isolation: rec.isolation,
                mode: rec.mode,
                status: rec.status,
                activity: rec.status.as_str().replace('_', " "),
                actions: rec.actions,
                round: 0,
                reporting: false,
                context_used: rec.context_used,
                context_window: rec.context_window,
                total_tokens: rec.total_tokens,
                elapsed_ms: rec.elapsed_ms,
                slot_in_use: None,
                slot_limit: None,
                queue_position: None,
                wait_elapsed_ms: 0,
                finished_at_epoch_ms: None,
                summary: rec.summary,
                error: rec.error,
            });
        }
    }
    for (_, snap) in by_session {
        out.push(snap);
    }
    Json(json!({ "subagents": out })).into_response()
}

async fn recover_subagents(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    if shared.closing.load(Ordering::Acquire) {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "Host is stopping");
    }
    ensure_background_pump(&shared);
    let result = shared
        .with_store_mut(move |shared, store| {
            catalog::scoped_session(store, &shared.options, &id)?;
            let _guard = Shared::lock_session(store, &id)?;
            Ok(shared.subagents.recover(store, &id)?)
        })
        .await;
    match result {
        Ok(recovered) => {
            shared.subagent_wake.notify_one();
            Json(json!({ "recovered": recovered })).into_response()
        }
        Err(error) => error.into_response(),
    }
}

async fn stop_subagent(
    State(shared): State<Arc<Shared>>,
    Path((id, subagent_id)): Path<(String, String)>,
) -> Response {
    let parent_id = id.clone();
    if let Err(error) = shared
        .with_store(move |shared, store| {
            catalog::scoped_session(store, &shared.options, &parent_id)?;
            Ok(())
        })
        .await
    {
        return error.into_response();
    }
    let stopped = shared.subagents.stop(&id, &subagent_id);
    if stopped {
        drain_approvals(&shared);
        shared.subagent_wake.notify_one();
    }
    Json(json!({ "stopped": stopped })).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageSubagentRequest {
    message: String,
}

async fn message_subagent(
    State(shared): State<Arc<Shared>>,
    Path((id, subagent_id)): Path<(String, String)>,
    Json(body): Json<MessageSubagentRequest>,
) -> Response {
    if shared.closing.load(Ordering::Acquire) {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "Host is stopping");
    }
    ensure_background_pump(&shared);
    let message = body.message.trim().to_owned();
    if message.is_empty() || message.len() > execution::MAX_PROMPT_BYTES {
        return problem(
            StatusCode::BAD_REQUEST,
            "Message must contain 1–65536 bytes",
        );
    }
    let parent_id = id.clone();
    let child_id = subagent_id.clone();
    let result = shared
        .with_store(move |shared, store| {
            let options = &shared.options;
            let parent = catalog::scoped_session(store, options, &parent_id)?;
            if store.chat_archived(&parent.id)? {
                return Err(ApiError::conflict(
                    "Restore this archived chat before continuing",
                ));
            }
            let child = store
                .subagent(&child_id)?
                .ok_or_else(|| ApiError::not_found("Subagent session not found"))?;
            if child.parent_id != parent.id {
                return Err(ApiError::not_found("Subagent session not found"));
            }
            let admitted = Admitted::open(
                options,
                Some((store, &parent.id)),
                &parent.workspace,
                |_| Some(options.chat_profile(&parent).to_owned()),
            )?;
            admitted.check_run()?;
            if !admitted.chat.effective.supports_chat() {
                return Err(ApiError::conflict("Select a chat profile"));
            }
            let profile_name = admitted.chat.name().to_owned();
            let base_profile = admitted.chat.effective;
            let endpoint_key = base_profile.endpoint_key();
            let gate_active = shared.subagents.is_endpoint_gate_managed(&endpoint_key);
            let resolved = shared.subagents.resolve_subagent_model(
                &endpoint_key,
                &base_profile.model,
                gate_active,
                None,
            );
            let profile = if resolved.model != base_profile.model {
                let effective = base_profile.effective_for_model(&resolved.model);
                admitted
                    .chat
                    .stack
                    .config()
                    .check_run(&profile_name, &effective)?;
                effective
            } else {
                base_profile
            };
            let workspace = builder_tools::Workspace::open(
                &parent.workspace,
                &admitted.gate,
                &options.config_home,
                builder_tools::WorkspacePolicy::of(admitted.chat.stack.config()),
            )?;
            let endpoint = Endpoint::new(profile.clone())?;
            let provider = endpoint
                .background_provider(&profile)?
                .ok_or_else(|| ApiError::conflict("Provider unavailable"))?;
            let child_store = store.reopen()?;
            shared.subagents.send_followup_message(
                child_store,
                FollowupSubagentRequest {
                    parent_session: parent.id,
                    child_session: child.session_id,
                    description: child.description,
                    message,
                    profile,
                    workspace,
                    tool_filter: None,
                    provider,
                    gate_active,
                },
            )?;
            Ok(())
        })
        .await;
    match result {
        Ok(()) => {
            shared.subagent_wake.notify_one();
            Json(json!({ "accepted": true })).into_response()
        }
        Err(error) => error.into_response(),
    }
}
