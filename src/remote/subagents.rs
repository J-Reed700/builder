//! Remote host API for background subagents: listing running and finished
//! tasks (`/tasks`), stopping a running subagent, sending follow-up messages
//! to a child session, and bridging subagent approvals & completion turns.
use super::{RemoteOptions, Shared, auth::problem, catalog, error::Transient, execution};
use crate::remote::locked;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_app::agent::{
    FollowupSubagentRequest, SubagentApprovalRequest, SubagentSnapshot,
    format_subagent_completion_prompt,
};
use builder_core::domain::{
    session::{ChatListRepository, JournalRepository, Reopen, SessionLocks, SessionRepository},
    subagent::SubagentRepository,
};
use builder_provider::{Endpoint, Provider};
use builder_store::Store;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::HashMap, sync::Arc};

/// Pending permission request raised by a running subagent, exposed in
/// `GET /api/status` and answered via `POST /api/approval`.
pub(super) struct SubagentApprovalPending {
    pub request: SubagentApprovalRequest,
}

#[derive(Serialize)]
pub(super) struct SubagentApprovalView<'a> {
    pub id: &'a str,
    pub session_id: &'a str,
    pub subagent_description: &'a str,
    pub tool: &'a str,
    pub description: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_reason: Option<&'a str>,
}

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/sessions/{id}/subagents", get(list_subagents))
        .route(
            "/api/sessions/{id}/subagents/{subagent_id}/stop",
            post(stop_subagent),
        )
        .route(
            "/api/sessions/{id}/subagents/{subagent_id}/message",
            post(message_subagent),
        )
}

/// Prune cancelled subagent approvals and move newly arrived requests into
/// `shared.subagent_approvals` so live prompts stay visible across `/api/status`
/// polls until answered or cancelled.
pub(super) fn drain_approvals(shared: &Shared) {
    let mut map = locked(&shared.subagent_approvals);
    map.retain(|_, pending| !pending.request.is_cancelled());
    while let Some(request) = shared.subagents.take_approval(None) {
        if !request.is_cancelled() {
            map.insert(request.id.clone(), SubagentApprovalPending { request });
        }
    }
}

/// Answer a pending subagent approval if `approval_id` belongs to one.
pub(super) fn try_answer_approval(
    shared: &Shared,
    approval_id: &str,
    allow: bool,
) -> Option<Response> {
    let pending = {
        let mut map = locked(&shared.subagent_approvals);
        map.remove(approval_id)?
    };
    Some(if pending.request.respond(allow) {
        Json(json!({"accepted": true})).into_response()
    } else {
        problem(StatusCode::CONFLICT, "Approval expired")
    })
}

/// Deliver finished background subagents' reports to their chats, each
/// batch as a follow-up turn the host starts. A chat that is running,
/// archived or paused on a turn keeps its reports queued: a report is not the
/// instruction a paused turn waits for from the person. One delivery per chat
/// at a time.
pub(super) fn dispatch_completions(shared: &Arc<Shared>) {
    if shared.closing.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let busy: Vec<String> = {
        let registry = locked(&shared.registry);
        registry
            .runs
            .iter()
            .filter(|(_, run)| !run.done.load(std::sync::atomic::Ordering::Acquire))
            .map(|(id, _)| id.clone())
            .collect()
    };
    for parent in shared.subagents.parents_awaiting_delivery() {
        if busy.contains(&parent) || !locked(&shared.delivering).insert(parent.clone()) {
            continue;
        }
        let mut delivery = Delivery {
            shared: Arc::clone(shared),
            parent,
            in_flight: Vec::new(),
        };
        tokio::spawn(async move {
            deliver_reports(&delivery.shared, &delivery.parent, &mut delivery.in_flight).await;
        });
    }
}

/// One chat's delivery. However it ends, a panic included, it releases the
/// reports it took and did not settle, and the chat is free for the next
/// delivery: the store still holds those reports as undelivered, and the
/// chat's next run queues them again ([`SubagentManager::recover`]).
///
/// [`SubagentManager::recover`]: builder_app::agent::SubagentManager::recover
struct Delivery {
    shared: Arc<Shared>,
    parent: String,
    /// The sessions of the reports taken for this delivery and not settled.
    in_flight: Vec<String>,
}

impl Drop for Delivery {
    fn drop(&mut self) {
        self.shared.subagents.settle(&self.in_flight);
        locked(&self.shared.delivering).remove(&self.parent);
    }
}

/// Whether a chat can take its subagents' reports now.
enum Readiness {
    Ready,
    /// Archived, or paused on a turn: the reports wait, queued.
    Waiting,
    /// The chat is gone: so are its reports.
    Gone,
}

async fn deliver_reports(shared: &Arc<Shared>, parent: &str, in_flight: &mut Vec<String>) {
    let readiness = {
        let shared = Arc::clone(shared);
        let parent = parent.to_owned();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Readiness> {
            let store = Store::open(&shared.options.home)?;
            if store.session(&parent).is_err() {
                return Ok(Readiness::Gone);
            }
            Ok(
                if store.chat_archived(&parent)? || store.chat_pending(&parent)? {
                    Readiness::Waiting
                } else {
                    Readiness::Ready
                },
            )
        })
        .await
    };
    match readiness {
        Ok(Ok(Readiness::Ready)) => {}
        Ok(Ok(Readiness::Gone)) => {
            let gone = shared.subagents.take_completions(Some(parent));
            shared.subagents.settle(&session_ids(&gone));
            return;
        }
        _ => return,
    }
    let items = shared
        .subagents
        .take_batch(parent, execution::MAX_PROMPT_BYTES);
    if items.is_empty() {
        return;
    }
    let ids = session_ids(&items);
    in_flight.clone_from(&ids);
    let prompt = format_subagent_completion_prompt(&items);
    let response = execution::trigger_background_followup(
        Arc::clone(shared),
        parent.to_owned(),
        prompt,
        ids.clone(),
    )
    .await;
    let transient = response.status() == StatusCode::SERVICE_UNAVAILABLE
        || response.extensions().get::<Transient>().is_some();
    if response.status() == StatusCode::ACCEPTED {
        // The run saved the message and marked the reports delivered with it.
        shared.subagents.settle(&ids);
    } else if transient {
        // Busy for now (a run, another process, the host's run limit), or
        // paused or archived since it was checked: tried again later.
        shared.subagents.requeue(items);
    } else {
        // Refused for good (an unrunnable profile, a run that could not
        // start): the store keeps them undelivered, and the chat's next run
        // finds them ([`SubagentManager::recover`]).
        shared.subagents.settle(&ids);
    }
    in_flight.clear();
}

fn session_ids(items: &[builder_app::agent::SubagentCompletion]) -> Vec<String> {
    items.iter().map(|item| item.session_id.clone()).collect()
}

async fn with_store<T: Send + 'static>(
    shared: &Arc<Shared>,
    f: impl FnOnce(&Store, &RemoteOptions) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Box<Response>> {
    let shared = Arc::clone(shared);
    match tokio::task::spawn_blocking(move || {
        let store = Store::open(&shared.options.home)?;
        f(&store, &shared.options)
    })
    .await
    {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(err)) => Err(Box::new(problem(StatusCode::NOT_FOUND, &err.to_string()))),
        Err(_) => Err(Box::new(problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Storage worker failed",
        ))),
    }
}

async fn list_subagents(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    // A chat no process drives (its lock is free) has no live subagents but
    // this host's: any other recorded as running was cut short by a restart.
    {
        let shared = Arc::clone(&shared);
        let id = id.clone();
        let _ = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut store = Store::open(&shared.options.home)?;
            catalog::scoped_session(&store, &shared.options, &id)
                .map_err(|_| anyhow::anyhow!("No such chat"))?;
            if let Ok(_guard) = store.lock(&id) {
                shared.subagents.recover(&mut store, &id)?;
            }
            Ok(())
        })
        .await;
    }
    let live = shared.subagents.snapshots_for_parent(&id);
    let mut by_session: HashMap<String, SubagentSnapshot> = live
        .into_iter()
        .map(|s| (s.session_id.clone(), s))
        .collect();

    let records = match with_store(&shared, move |store, options| {
        let _ = catalog::scoped_session(store, options, &id)
            .map_err(|_| anyhow::anyhow!("No such chat"))?;
        store.list_subagents(&id)
    })
    .await
    {
        Ok(records) => records,
        Err(response) => return *response,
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

async fn stop_subagent(
    State(shared): State<Arc<Shared>>,
    Path((id, subagent_id)): Path<(String, String)>,
) -> Response {
    let parent_id = id.clone();
    if let Err(response) = with_store(&shared, move |store, options| {
        let _ = catalog::scoped_session(store, options, &parent_id)
            .map_err(|_| anyhow::anyhow!("No such chat"))?;
        Ok(())
    })
    .await
    {
        return *response;
    }
    let stopped = shared.subagents.stop(&id, &subagent_id);
    if stopped {
        drain_approvals(&shared);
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
    let message = body.message.trim().to_owned();
    if message.is_empty() {
        return problem(StatusCode::BAD_REQUEST, "Message is empty");
    }
    let shared_for_task = Arc::clone(&shared);
    let parent_id = id.clone();
    let child_id = subagent_id.clone();
    let result = with_store(&shared, move |store, options| {
        let parent = catalog::scoped_session(store, options, &parent_id)
            .map_err(|_| anyhow::anyhow!("No such chat"))?;
        let child = store
            .subagent(&child_id)?
            .ok_or_else(|| anyhow::anyhow!("Subagent session not found"))?;
        anyhow::ensure!(
            child.parent_id == parent.id,
            "Subagent does not belong to this session"
        );
        let config = builder_config::Config::load(&options.home)?;
        let profile_name = options.chat_profile(&parent).to_owned();
        let (_, base_profile) = config.profile(Some(&profile_name))?;
        let endpoint_key = base_profile.endpoint_key();
        let gate_active = shared_for_task
            .subagents
            .is_endpoint_gate_managed(&endpoint_key);
        let resolved = shared_for_task.subagents.resolve_subagent_model(
            &endpoint_key,
            &base_profile.model,
            gate_active,
            None,
        );
        let profile = if resolved.model != base_profile.model {
            base_profile.effective_for_model(&resolved.model)
        } else {
            base_profile
        };
        let endpoint = Endpoint::new(profile.clone())?;
        let provider = endpoint
            .background_provider(&profile)?
            .ok_or_else(|| anyhow::anyhow!("Provider unavailable"))?;
        let workspace = builder_tools::Workspace::read_only(&parent.workspace)?;
        let child_store = store.reopen()?;
        shared_for_task.subagents.send_followup_message(
            child_store,
            FollowupSubagentRequest {
                parent_session: parent.id,
                child_session: child.session_id,
                description: child.description,
                message,
                profile,
                workspace,
                provider,
                parallel_capacity: None,
                gate_active,
            },
        )?;
        Ok(())
    })
    .await;
    match result {
        Ok(()) => Json(json!({ "accepted": true })).into_response(),
        Err(response) => *response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{RemoteControl, RemoteOptions};
    use builder_app::agent::ApprovalMode;

    #[test]
    fn a_delivery_that_panics_frees_its_chat_for_the_next_one() {
        let home = tempfile::tempdir().unwrap();
        let control = RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: home.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        })
        .unwrap();
        let shared = control.shared.clone();
        assert!(locked(&shared.delivering).insert("chat".into()));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _delivery = Delivery {
                shared: Arc::clone(&shared),
                parent: "chat".into(),
                in_flight: vec!["child".into()],
            };
            panic!("the delivery panicked");
        }));
        assert!(panicked.is_err());
        assert!(locked(&shared.delivering).insert("chat".into()));
    }
}
