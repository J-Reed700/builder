//! Remote host API for background subagents: listing running and finished
//! tasks (`/tasks`), stopping a running subagent, sending follow-up messages
//! to a child session, and bridging subagent approvals & completion turns.
use super::{
    RemoteOptions, Shared,
    auth::problem,
    catalog,
    error::{ApiError, Transient},
    execution,
    session::Admitted,
};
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
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

/// How long a chat that could not take its subagents' reports is left alone.
/// Another process can free the chat without this host hearing of it, so the
/// chat is asked again, and each time opens the store.
const DELIVERY_RETRY: Duration = Duration::from_secs(2);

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
            "/api/sessions/{id}/subagents/recover",
            post(recover_subagents),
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

/// Start the host's single background coordinator for subagent approvals and
/// completion deliveries, if a Tokio runtime is active and the host is open.
/// Running this off the HTTP `GET /api/status` path keeps `GET` strictly
/// read-only and ensures completions deliver even without an active poller.
pub(super) fn ensure_background_pump(shared: &Arc<Shared>) {
    if shared.closing.load(Ordering::Acquire) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if shared
        .subagent_pump_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let shared = Arc::clone(shared);
    let mut shutdown = shared.shutdown_tx.subscribe();
    handle.spawn(async move {
        let mut last_version = shared.subagents.version();
        loop {
            if shared.closing.load(Ordering::Acquire) || *shutdown.borrow() {
                break;
            }
            let approvals_changed = drain_approvals(&shared);
            dispatch_completions(&shared);
            let version = shared.subagents.version();
            if approvals_changed || version != last_version {
                last_version = version;
                shared.notify_event();
            }
            // Reports waiting for their chat need no faster turn: a run that
            // ends wakes this loop, and any other wait has its own delay.
            let active = !shared.subagents.panel_snapshots(None).is_empty()
                || !locked(&shared.subagent_approvals).is_empty();
            let delay = if active {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(250)
            };
            tokio::select! {
                biased;
                _ = execution::worker::cancelled(&mut shutdown) => break,
                _ = shared.subagent_wake.notified() => {},
                _ = tokio::time::sleep(delay) => {},
            }
        }
    });
}

/// Prune cancelled subagent approvals and move newly arrived requests into
/// `shared.subagent_approvals` so live prompts stay visible across `/api/status`
/// polls until answered or cancelled.
pub(super) fn drain_approvals(shared: &Shared) -> bool {
    let mut map = locked(&shared.subagent_approvals);
    let before = map.len();
    map.retain(|_, pending| !pending.request.is_cancelled());
    let mut changed = map.len() != before;
    while let Some(request) = shared.subagents.take_approval(None) {
        if !request.is_cancelled() {
            map.insert(request.id.clone(), SubagentApprovalPending { request });
            changed = true;
        }
    }
    changed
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
    shared.notify_event();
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
/// at a time, and none for [`DELIVERY_RETRY`] after one the chat could not
/// take.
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
    let awaiting = shared.subagents.parents_awaiting_delivery();
    let now = Instant::now();
    locked(&shared.delivering).forget_all_but(&awaiting);
    for parent in awaiting {
        if busy.contains(&parent) || !locked(&shared.delivering).begin(&parent, now) {
            continue;
        }
        let mut delivery = Delivery {
            shared: Arc::clone(shared),
            parent,
            in_flight: Vec::new(),
            refused: false,
        };
        tokio::spawn(async move { deliver_reports(&mut delivery).await });
    }
}

/// The chats a delivery of subagent reports is under way for, and when those
/// that could not take one are tried again.
#[derive(Default)]
pub(super) struct DeliverySlots {
    under_way: HashSet<String>,
    retry_at: HashMap<String, Instant>,
}

impl DeliverySlots {
    /// Take `parent`'s slot, unless a delivery holds it or its retry is not
    /// due at `now`.
    fn begin(&mut self, parent: &str, now: Instant) -> bool {
        if self.retry_at.get(parent).is_some_and(|at| now < *at) {
            return false;
        }
        self.retry_at.remove(parent);
        self.under_way.insert(parent.to_owned())
    }

    /// Free `parent`'s slot, for a delivery from `retry_at` on if given.
    fn end(&mut self, parent: &str, retry_at: Option<Instant>) {
        self.under_way.remove(parent);
        if let Some(at) = retry_at {
            self.retry_at.insert(parent.to_owned(), at);
        }
    }

    /// Drop the retries of chats whose reports no longer wait: a run of the
    /// chat may have taken them.
    fn forget_all_but(&mut self, awaiting: &[String]) {
        self.retry_at.retain(|parent, _| awaiting.contains(parent));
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
    /// The chat could not take its reports for now; they are still queued.
    refused: bool,
}

impl Drop for Delivery {
    fn drop(&mut self) {
        self.shared.subagents.settle(&self.in_flight);
        let retry_at = self.refused.then(|| Instant::now() + DELIVERY_RETRY);
        locked(&self.shared.delivering).end(&self.parent, retry_at);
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

async fn deliver_reports(delivery: &mut Delivery) {
    let shared = Arc::clone(&delivery.shared);
    let parent = delivery.parent.clone();
    let readiness = {
        let shared = Arc::clone(&shared);
        let parent = parent.clone();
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
            let gone = shared.subagents.take_completions(Some(&parent));
            shared.subagents.settle(&session_ids(&gone));
            return;
        }
        _ => {
            delivery.refused = true;
            return;
        }
    }
    let items = shared
        .subagents
        .take_batch(&parent, execution::MAX_PROMPT_BYTES);
    if items.is_empty() {
        return;
    }
    let ids = session_ids(&items);
    delivery.in_flight.clone_from(&ids);
    let prompt = format_subagent_completion_prompt(&items);
    let response =
        execution::trigger_background_followup(Arc::clone(&shared), parent, prompt, ids.clone())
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
        delivery.refused = true;
    } else {
        // Refused for good (an unrunnable profile, a run that could not
        // start): the store keeps them undelivered, and the chat's next run
        // finds them ([`SubagentManager::recover`]).
        shared.subagents.settle(&ids);
    }
    delivery.in_flight.clear();
}

fn session_ids(items: &[builder_app::agent::SubagentCompletion]) -> Vec<String> {
    items.iter().map(|item| item.session_id.clone()).collect()
}

async fn with_store<T: Send + 'static>(
    shared: &Arc<Shared>,
    f: impl FnOnce(&Store, &RemoteOptions) -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let shared = Arc::clone(shared);
    match tokio::task::spawn_blocking(move || {
        let store = Store::open(&shared.options.home)?;
        f(&store, &shared.options)
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(ApiError::internal("Storage worker failed")),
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

    let records = match with_store(&shared, move |store, options| {
        catalog::scoped_session(store, options, &id)?;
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
    let slot_summary = shared.subagents.slot_summary();
    Json(json!({ "subagents": out, "slot_summary": slot_summary })).into_response()
}

async fn recover_subagents(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    if shared.closing.load(Ordering::Acquire) {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "Host is stopping");
    }
    ensure_background_pump(&shared);
    let shared_for_task = Arc::clone(&shared);
    let result = tokio::task::spawn_blocking(move || -> Result<usize, ApiError> {
        let mut store = Store::open(&shared_for_task.options.home)?;
        catalog::scoped_session(&store, &shared_for_task.options, &id)?;
        let _guard = store.lock(&id).map_err(|error| {
            let contended = error.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(builder_config::files::lockfile::lock_contended)
            });
            if contended {
                ApiError::transient(format!("{error:#}"))
            } else {
                error.into()
            }
        })?;
        Ok(shared_for_task.subagents.recover(&mut store, &id)?)
    })
    .await;
    match result {
        Ok(Ok(recovered)) => {
            shared.subagent_wake.notify_one();
            Json(json!({ "recovered": recovered })).into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Storage worker failed"),
    }
}

async fn stop_subagent(
    State(shared): State<Arc<Shared>>,
    Path((id, subagent_id)): Path<(String, String)>,
) -> Response {
    let parent_id = id.clone();
    if let Err(error) = with_store(&shared, move |store, options| {
        catalog::scoped_session(store, options, &parent_id)?;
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
    let shared_for_task = Arc::clone(&shared);
    let parent_id = id.clone();
    let child_id = subagent_id.clone();
    let result = with_store(&shared, move |store, options| {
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
        assert!(locked(&shared.delivering).begin("chat", Instant::now()));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _delivery = Delivery {
                shared: Arc::clone(&shared),
                parent: "chat".into(),
                in_flight: vec!["child".into()],
                refused: false,
            };
            panic!("the delivery panicked");
        }));
        assert!(panicked.is_err());
        assert!(locked(&shared.delivering).begin("chat", Instant::now()));
    }

    #[tokio::test]
    async fn message_subagent_loads_config_home_and_enforces_admission_and_status_codes() {
        use axum::body::Body;
        use axum::http::Request;
        use builder_core::domain::subagent::{
            SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentStartMeta, SubagentStatus,
        };
        use tower::ServiceExt;

        let data_home = tempfile::tempdir().unwrap();
        let config_home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();

        // Write config ONLY to `config_home` (distinct from `data_home`) with a
        // custom chat profile and an unrunnable embedding-only profile.
        let mut config = builder_config::Config::default();
        let mut custom = config.profiles["local"].clone();
        custom.model = "custom-config-model".into();
        config.profiles.insert("custom".into(), custom);
        let mut embed = config.profiles["local"].clone();
        embed.roles = vec![builder_config::ModelRole::Embed];
        config.profiles.insert("embed".into(), embed);
        config.save(config_home.path()).unwrap();

        let control = RemoteControl::new(RemoteOptions {
            home: data_home.path().into(),
            config_home: config_home.path().into(),
            workspace: workspace.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        })
        .unwrap();
        let token = control.token().to_owned();
        let app = control.router();

        let mut store = Store::open(data_home.path()).unwrap();
        let parent_ok = store
            .create("hi", "custom", workspace.path(), "system")
            .unwrap();
        let parent_archived = store
            .create("archived", "custom", workspace.path(), "system")
            .unwrap();
        store.archive_chat(&parent_archived, true).unwrap();
        let parent_embed = store
            .create("embed", "embed", workspace.path(), "system")
            .unwrap();

        let register_child = |store: &mut Store, parent_id: &str, call_id: &str| -> String {
            let child_id = store
                .create_subagent(parent_id, call_id, "helper", "system")
                .unwrap();
            store
                .record_subagent_start(
                    &child_id,
                    &SubagentStartMeta {
                        description: "helper",
                        model: "custom-config-model",
                        isolation: SubagentIsolation::ReadOnly,
                        mode: SubagentMode::Background,
                        context_window: None,
                    },
                )
                .unwrap();
            store
                .finish_subagent(
                    &child_id,
                    &SubagentFinishMeta {
                        status: SubagentStatus::Completed,
                        actions: 1,
                        context_used: 0,
                        context_window: None,
                        total_tokens: 0,
                        elapsed_ms: 10,
                        summary: Some("done"),
                        error: None,
                        report: None,
                    },
                )
                .unwrap();
            child_id
        };
        let child_ok = register_child(&mut store, &parent_ok, "call-ok");
        let child_archived = register_child(&mut store, &parent_archived, "call-arch");
        let child_embed = register_child(&mut store, &parent_embed, "call-embed");

        let send = |parent: &str, child: &str, message: String| {
            let app = app.clone();
            let token = token.clone();
            let uri = format!("/api/sessions/{parent}/subagents/{child}/message");
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("x-builder-token", token)
                    .header("origin", "http://127.0.0.1:7432")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"message": message}).to_string()))
                    .unwrap();
                app.oneshot(req).await.unwrap().status()
            }
        };

        // Empty and oversized messages are 400 Bad Request.
        assert_eq!(
            send(&parent_ok, &child_ok, "   ".into()).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            send(
                &parent_ok,
                &child_ok,
                "a".repeat(execution::MAX_PROMPT_BYTES + 1)
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        // Unknown parent, unknown child, and cross-session child are 404 Not Found.
        assert_eq!(
            send("missing", &child_ok, "hi".into()).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&parent_ok, "missing", "hi".into()).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&parent_ok, &child_archived, "hi".into()).await,
            StatusCode::NOT_FOUND
        );
        // Archived parent and unrunnable profile return 409 Conflict (never coerced to 404).
        assert_eq!(
            send(&parent_archived, &child_archived, "hi".into()).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(&parent_embed, &child_embed, "hi".into()).await,
            StatusCode::CONFLICT
        );
        // Valid parent with config ONLY in `config_home` succeeds with 200 OK.
        assert_eq!(
            send(&parent_ok, &child_ok, "follow up".into()).await,
            StatusCode::OK
        );
        // Once the host is shutting down, follow-ups return 503 Service Unavailable.
        control
            .shared
            .closing
            .store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(
            send(&parent_ok, &child_ok, "during shutdown".into()).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        control.shutdown().await;
    }

    #[tokio::test]
    async fn get_subagents_is_read_only_and_explicit_recover_marks_orphaned_tasks() {
        use axum::body::Body;
        use axum::http::Request;
        use builder_core::domain::subagent::{
            SubagentIsolation, SubagentMode, SubagentStartMeta, SubagentStatus,
        };
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let control = RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        })
        .unwrap();
        let token = control.token().to_owned();
        let app = control.router();

        let mut store = Store::open(home.path()).unwrap();
        let parent = store
            .create("hi", "local", workspace.path(), "system")
            .unwrap();
        let child = store
            .create_subagent(&parent, "call-orphan", "orphan", "system")
            .unwrap();
        store
            .record_subagent_start(
                &child,
                &SubagentStartMeta {
                    description: "orphan",
                    model: "local-model",
                    isolation: SubagentIsolation::ReadOnly,
                    mode: SubagentMode::Background,
                    context_window: None,
                },
            )
            .unwrap();

        // GET /api/sessions/{id}/subagents must not mutate SQLite or queue deliveries.
        let get_req = Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{parent}/subagents"))
            .header("x-builder-token", &token)
            .header("origin", "http://127.0.0.1:7432")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(get_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            store.subagent(&child).unwrap().unwrap().status,
            SubagentStatus::Running
        );
        assert!(
            control
                .shared
                .subagents
                .parents_awaiting_delivery()
                .is_empty()
        );

        // Explicit POST .../recover reconciles the orphaned subagent in SQLite.
        let recover_req = Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{parent}/subagents/recover"))
            .header("x-builder-token", &token)
            .header("origin", "http://127.0.0.1:7432")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(recover_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            store.subagent(&child).unwrap().unwrap().status,
            SubagentStatus::Failed
        );
        control.shutdown().await;
    }

    /// A host whose background pump is stopped, and a chat with one finished
    /// subagent whose report is queued for it.
    fn host_with_a_queued_report(
        home: &std::path::Path,
        workspace: &std::path::Path,
    ) -> (RemoteControl, Store, String) {
        use builder_core::domain::subagent::{
            SavedReport, SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentStartMeta,
            SubagentStatus,
        };

        let control = RemoteControl::new(RemoteOptions {
            home: home.into(),
            config_home: home.into(),
            workspace: workspace.into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        })
        .unwrap();
        let _ = control.shared.shutdown_tx.send(true);

        let mut store = Store::open(home).unwrap();
        let parent = store.create("hi", "local", workspace, "system").unwrap();
        let child = store
            .create_subagent(&parent, "call-done", "done", "system")
            .unwrap();
        store
            .record_subagent_start(
                &child,
                &SubagentStartMeta {
                    description: "done",
                    model: "local-model",
                    isolation: SubagentIsolation::ReadOnly,
                    mode: SubagentMode::Background,
                    context_window: None,
                },
            )
            .unwrap();
        store
            .finish_subagent(
                &child,
                &SubagentFinishMeta {
                    status: SubagentStatus::Completed,
                    actions: 1,
                    context_used: 0,
                    context_window: None,
                    total_tokens: 0,
                    elapsed_ms: 5,
                    summary: Some("finished"),
                    error: None,
                    report: Some(SavedReport {
                        text: "report body",
                        delivered: false,
                    }),
                },
            )
            .unwrap();
        assert_eq!(
            control
                .shared
                .subagents
                .recover(&mut store, &parent)
                .unwrap(),
            1
        );
        (control, store, parent)
    }

    #[tokio::test]
    async fn get_status_is_read_only_and_does_not_dispatch_deliveries() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let (control, _store, parent) = host_with_a_queued_report(home.path(), workspace.path());
        let token = control.token().to_owned();
        let app = control.router();
        let version_before = control.shared.subagents.version();

        let req = Request::builder()
            .method("GET")
            .uri("/api/status")
            .header("x-builder-token", &token)
            .header("origin", "http://127.0.0.1:7432")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(control.shared.subagents.version(), version_before);
        assert_eq!(
            control.shared.subagents.parents_awaiting_delivery(),
            vec![parent]
        );
        assert!(locked(&control.shared.delivering).under_way.is_empty());
        control.shutdown().await;
    }

    #[tokio::test]
    async fn a_report_for_an_archived_chat_waits_without_being_tried_again_at_once() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let (control, mut store, parent) = host_with_a_queued_report(home.path(), workspace.path());
        store.archive_chat(&parent, true).unwrap();

        dispatch_completions(&control.shared);
        assert!(
            locked(&control.shared.delivering)
                .under_way
                .contains(&parent)
        );
        tokio::time::timeout(Duration::from_secs(20), async {
            while !locked(&control.shared.delivering).under_way.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            control.shared.subagents.parents_awaiting_delivery(),
            vec![parent.clone()],
            "the report stays queued"
        );
        let retry_at = locked(&control.shared.delivering).retry_at[&parent];
        assert!(retry_at <= Instant::now() + DELIVERY_RETRY);
        assert!(
            !locked(&control.shared.delivering).begin(&parent, retry_at - Duration::from_millis(1))
        );
        assert!(locked(&control.shared.delivering).begin(&parent, retry_at));
        control.shutdown().await;
    }

    #[test]
    fn delivery_slots_hold_one_delivery_a_chat_and_forget_retries_no_longer_needed() {
        let now = Instant::now();
        let mut slots = DeliverySlots::default();
        assert!(slots.begin("chat", now));
        assert!(!slots.begin("chat", now), "one delivery at a time");
        slots.end("chat", None);
        assert!(slots.begin("chat", now), "a finished delivery frees it");

        let later = now + DELIVERY_RETRY;
        slots.end("chat", Some(later));
        assert!(!slots.begin("chat", now));
        assert!(slots.begin("other", now), "only the refusing chat waits");
        slots.forget_all_but(&["chat".into()]);
        assert!(!slots.begin("chat", now));
        slots.forget_all_but(&[]);
        assert!(slots.begin("chat", now), "its reports were taken since");
    }
}
