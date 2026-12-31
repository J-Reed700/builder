use super::{
    approvals::approval,
    policy::{ApprovalError, run_approval},
    prepare::{RunInput, prepare},
    worker::spawn_worker,
};
use crate::remote::{
    MAX_RETAINED_CHATS, MAX_RUNS, Phase, Run, Shared, Snapshot,
    auth::{failure, problem},
    error::ApiError,
    locked,
    session::{self, OverrideEdit},
    subagents, workspace_display_name,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{get, post},
};
use builder_app::agent::ApprovalMode;
use builder_remote_protocol::{ApprovalReply, StatusResponse};
use futures_util::stream;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::watch;
use uuid::Uuid;

/// The most a run's message may hold, in bytes.
pub(crate) const MAX_PROMPT_BYTES: usize = 64 * 1024;
/// Maximum JSON body size for `/api/run`: every image one message may carry,
/// which base64 makes a third larger, and room for the rest of the request.
/// All other API routes keep the 128 KiB default limit.
const RUN_BODY_LIMIT: usize =
    (builder_core::domain::image::MAX_MESSAGE_IMAGE_BYTES as usize).div_ceil(3) * 4 + 1024 * 1024;
/// Minimum coalescing window between rapid SSE status pushes so token bursts
/// stay smooth without flooding the browser.
const SSE_COALESCE: Duration = Duration::from_millis(30);

pub(crate) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/events", get(events))
        .route(
            "/api/run",
            post(start).layer(DefaultBodyLimit::max(RUN_BODY_LIMIT)),
        )
        .route("/api/pause", post(pause))
        .route("/api/approval", post(approval_dispatch))
}

async fn approval_dispatch(
    State(shared): State<Arc<Shared>>,
    Json(reply): Json<ApprovalReply>,
) -> Response {
    if let Some(response) =
        crate::remote::mcp_apps::try_answer_approval(&shared, &reply.approval_id, reply.allow).await
    {
        return response;
    }
    approval(State(shared), Json(reply)).await
}

/// Build the pure read-only status snapshot shared by `GET /api/status` and
/// `GET /api/events`.
pub(super) fn status_payload(shared: &Shared) -> StatusResponse {
    let registry = locked(&shared.registry);
    let states: Vec<Value> = registry
        .order
        .iter()
        .filter_map(|id| registry.runs.get(id))
        .map(|run| serde_json::to_value(&*locked(&run.snapshot)).unwrap())
        .collect();
    let latest = states
        .last()
        .cloned()
        .unwrap_or_else(|| json!(Snapshot::default()));
    let subagents = shared
        .subagents
        .panel_snapshots(None)
        .into_iter()
        .map(|snap| serde_json::to_value(snap).unwrap())
        .collect();
    let subagent_version = shared.subagents.version();
    let subagent_approvals: Vec<Value> = {
        let map = locked(&shared.subagent_approvals);
        map.values()
            .filter(|p| !p.request.is_cancelled())
            .map(|p| {
                let req = &p.request;
                serde_json::to_value(subagents::SubagentApprovalView {
                    id: &req.id,
                    session_id: &req.parent_id,
                    subagent_description: &req.subagent_description,
                    tool: &req.tool,
                    description: &req.description,
                    ask_reason: req.ask_reason.as_deref(),
                })
                .unwrap()
            })
            .collect()
    };
    let subagent_slots = shared
        .subagents
        .slot_summary()
        .into_iter()
        .map(|slot| serde_json::to_value(slot).unwrap())
        .collect();
    let mcp_app_approvals = crate::remote::mcp_apps::pending_approvals(shared);
    StatusResponse {
        workspace: workspace_display_name(&shared.options.workspace),
        approval_mode: shared.options.approval.name().to_owned(),
        approval_ceiling: shared.options.approval.name().to_owned(),
        approval_locked: shared.options.approval == ApprovalMode::ReadOnly,
        state: latest,
        states,
        subagents,
        subagent_version,
        subagent_approvals,
        subagent_slots,
        max_concurrent_runs: MAX_RUNS,
        mcp_app_approvals,
    }
}

/// Pure read-only status snapshot. Subagent approval draining and completion
/// delivery run on the host's background subagent coordinator rather than as
/// side effects of HTTP `GET`.
async fn status(State(shared): State<Arc<Shared>>) -> Response {
    Json(status_payload(&shared)).into_response()
}

/// Live Server-Sent Events stream emitting `status` snapshots whenever runs,
/// previews, thinking, approvals, or subagents change.
async fn events(State(shared): State<Arc<Shared>>) -> Response {
    if shared.closing.load(Ordering::Acquire) {
        return stopping();
    }
    let Ok(permit) = shared.sse_clients.clone().try_acquire_owned() else {
        return problem(StatusCode::TOO_MANY_REQUESTS, "Too many live event streams");
    };
    let events_rx = shared.events_tx.subscribe();
    let shutdown_rx = shared.shutdown_tx.subscribe();
    struct SseState {
        shared: Arc<Shared>,
        events_rx: watch::Receiver<u64>,
        shutdown_rx: watch::Receiver<bool>,
        sent_initial: bool,
        _permit: tokio::sync::OwnedSemaphorePermit,
    }
    let initial = SseState {
        shared,
        events_rx,
        shutdown_rx,
        sent_initial: false,
        _permit: permit,
    };
    let stream = stream::unfold(initial, |mut state| async move {
        if !state.sent_initial {
            state.sent_initial = true;
            let _ = state.events_rx.borrow_and_update();
            let data = serde_json::to_string(&status_payload(&state.shared)).unwrap_or_default();
            return Some((
                Ok::<SseEvent, Infallible>(SseEvent::default().event("status").data(data)),
                state,
            ));
        }
        if state.shared.closing.load(Ordering::Acquire) || *state.shutdown_rx.borrow() {
            return None;
        }
        tokio::select! {
            biased;
            _ = super::worker::cancelled(&mut state.shutdown_rx) => None,
            changed = state.events_rx.changed() => {
                if changed.is_err() || state.shared.closing.load(Ordering::Acquire) {
                    return None;
                }
                tokio::time::sleep(SSE_COALESCE).await;
                let _ = state.events_rx.borrow_and_update();
                let data = serde_json::to_string(&status_payload(&state.shared)).unwrap_or_default();
                Some((
                    Ok::<SseEvent, Infallible>(SseEvent::default().event("status").data(data)),
                    state,
                ))
            }
        }
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

/// Start the run that delivers the reports of the subagent sessions in
/// `reports`, as `prompt`, to chat `session_id`.
pub(crate) async fn trigger_background_followup(
    shared: Arc<Shared>,
    session_id: String,
    prompt: String,
    reports: Vec<String>,
) -> Response {
    start(
        State(shared),
        Json(RunRequest {
            request_id: Uuid::new_v4().to_string(),
            session: Some(session_id),
            operation: RunAction::Message { prompt },
            profile: None,
            workspace: None,
            approval: None,
            attachments: Vec::new(),
            inline_images: Vec::new(),
            model: None,
            overrides: None,
            plan_mode: None,
            auto_execute: false,
            reports,
        }),
    )
    .await
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum RunAction {
    Message { prompt: String },
    Retry,
    Compact,
}

fn operation_name(operation: &RunAction) -> &'static str {
    match operation {
        RunAction::Message { .. } => "message",
        RunAction::Retry => "retry",
        RunAction::Compact => "compact",
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RunRequest {
    pub(super) request_id: String,
    pub(super) session: Option<String>,
    pub(super) operation: RunAction,
    pub(super) profile: Option<String>,
    /// Folder inside the host root for a new chat; ignored (but checked) for saved chats.
    pub(super) workspace: Option<String>,
    /// `ask`, `read-only`, or `trust` for this run; defaults to the host's `--approval`.
    approval: Option<String>,
    /// Workspace files sent to the model with this message, never saved in it.
    #[serde(default)]
    attachments: Vec<String>,
    /// Clipboard-pasted or dropped inline images (raw base64 or `data:` URLs).
    #[serde(default)]
    inline_images: Vec<crate::remote::files::InlineImage>,
    /// A model for the chat, in the grammar of `/model` on its profile. Saved
    /// as the chat's `model` override.
    pub(super) model: Option<String>,
    /// `key=value` overrides saved with the chat. Keys bound to the model
    /// server are refused.
    pub(super) overrides: Option<Vec<String>>,
    /// Plan mode from this run on, as `/plan on` or `/plan off` sets it:
    /// writes and shell execution are blocked. Left out, the chat keeps the
    /// mode it has.
    #[serde(default)]
    pub(super) plan_mode: Option<bool>,
    /// Arm the automated Implement <-> Review workflow for this run (equivalent
    /// to `/plan execute --auto`). Cannot be combined with `plan_mode`.
    #[serde(default)]
    pub(super) auto_execute: bool,
    /// The subagent sessions whose reports this run delivers, when the host
    /// started it for them rather than the person: it does not run on a
    /// paused turn, marks them delivered with its message, and leaves plan
    /// mode and an automated workflow as they stand. Never read from a
    /// request body.
    #[serde(skip)]
    pub(super) reports: Vec<String>,
}

impl RunRequest {
    pub(super) fn edit(&self) -> OverrideEdit<'_> {
        OverrideEdit {
            set: self.overrides.as_deref().unwrap_or(&[]),
            model: self.model.as_deref(),
            ..Default::default()
        }
    }
}

async fn start(State(shared): State<Arc<Shared>>, Json(request): Json<RunRequest>) -> Response {
    start_run(shared, request)
        .await
        .unwrap_or_else(|refused| refused)
}

/// Accept a run: check the request, prepare its chat and start the worker
/// that drives it. `Err` is the response that refuses it.
async fn start_run(shared: Arc<Shared>, request: RunRequest) -> Result<Response, Response> {
    subagents::ensure_background_pump(&shared);
    check_request(&request).map_err(IntoResponse::into_response)?;
    let attachments = crate::remote::files::load_attachments(
        &shared,
        matches!(request.operation, RunAction::Message { .. }),
        request.session.as_deref(),
        request.workspace.as_deref(),
        &request.attachments,
        &request.inline_images,
    )
    .await
    .map_err(IntoResponse::into_response)?;
    // Before the gate, so memory work that is slow to stop holds up only its own
    // chat. A request already accepted is refused below and stops nothing.
    if let Some(id) = &request.session
        && !accepted(&shared, &request)
    {
        stop_maintenance(&shared, id).await;
    }
    // Serialize only admission/storage preparation. Model runs remain independent.
    let gate = shared
        .starts
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| stopping())?;
    if shared.closing.load(Ordering::Acquire) {
        return Err(stopping());
    }
    if accepted(&shared, &request) {
        return Err(problem(
            StatusCode::CONFLICT,
            "Request already accepted; inspect status",
        ));
    }
    if let Some(id) = &request.session {
        settle_last_run(&shared, id).await?;
    }
    let approval = run_approval(&shared.options, request.approval.as_deref())
        .map_err(ApprovalError::into_response)?;
    let permit = shared.worker.clone().try_acquire_owned().map_err(|_| {
        ApiError::transient("Four chats are running; pause one or wait for completion")
            .into_response()
    })?;
    let worker_shared = shared.clone();
    // The gate and the permit are held until preparation ends, even when the
    // request that asked for it is dropped meanwhile.
    let prepared = tokio::task::spawn_blocking(move || {
        let prepared = prepare(&worker_shared, request, approval, attachments);
        (prepared, permit, gate)
    })
    .await;
    let (session, input, permit, gate) = match prepared {
        Ok((Ok((session, input)), permit, gate)) => (session, input, permit, gate),
        Ok((Err(error), ..)) => return Err(error.into_response()),
        Err(_) => {
            return Err(problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not prepare session",
            ));
        }
    };
    let run_id = input.request.request_id.clone();
    let (cancel, receiver) = watch::channel(false);
    if shared.closing.load(Ordering::Acquire) {
        return Err(stopping());
    }
    let run = register(&shared, &session, &input, cancel);
    drop(gate);
    let (started, ready) = tokio::sync::oneshot::channel();
    if let Err(error) = spawn_worker(
        shared.clone(),
        run.clone(),
        input,
        receiver,
        started,
        permit,
    ) {
        run.done.store(true, Ordering::Release);
        {
            let mut state = locked(&run.snapshot);
            state.phase = Phase::Failed;
            state.error = Some("Could not start host worker".into());
        }
        shared.notify_event();
        return Err(failure(error.into()));
    }
    match ready.await {
        Ok(Ok(())) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"run_id":run_id,"session":session})),
        )
            .into_response()),
        Ok(Err(error)) => Err((
            StatusCode::CONFLICT,
            Json(json!({"error":error,"run_id":run_id,"session":session})),
        )
            .into_response()),
        Err(_) => Err(problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Host failed to start; inspect status before resubmitting",
        )),
    }
}

/// The refusal while the host shuts down.
fn stopping() -> Response {
    problem(StatusCode::SERVICE_UNAVAILABLE, "Host is stopping")
}

/// What a request must say before anything is opened for it.
fn check_request(request: &RunRequest) -> Result<(), ApiError> {
    if Uuid::parse_str(&request.request_id).is_err() {
        return Err(ApiError::bad_request("request_id must be a UUID"));
    }
    if request.plan_mode == Some(true) && request.auto_execute {
        return Err(ApiError::bad_request(
            "auto_execute cannot be combined with plan_mode",
        ));
    }
    if let RunAction::Message { prompt } = &request.operation
        && (prompt.trim().is_empty() || prompt.len() > MAX_PROMPT_BYTES)
    {
        return Err(ApiError::bad_request("Prompt must contain 1–65536 bytes"));
    }
    session::check_edit(&request.edit())
}

/// Whether this request already started a run.
fn accepted(shared: &Shared, request: &RunRequest) -> bool {
    locked(&shared.registry)
        .requests
        .contains(&request.request_id)
}

/// How long the memory work after an answer may take to stop for a follow-up:
/// a busy machine needs seconds, and the request itself is given ten.
const MAINTENANCE_STOP: Duration = Duration::from_secs(5);

/// Cancel the memory work that follows the chat's last answer, if any is
/// going, and wait for it to stop.
async fn stop_maintenance(shared: &Shared, id: &str) {
    let Some(run) = locked(&shared.registry).runs.get(id).cloned() else {
        return;
    };
    if cancel_maintenance(&run) {
        finished(&run, MAINTENANCE_STOP).await;
    }
}

/// Cancel the run's memory work; false when it is not at that stage.
fn cancel_maintenance(run: &Run) -> bool {
    let snapshot = locked(&run.snapshot);
    if snapshot.phase != Phase::Maintaining {
        return false;
    }
    if let Some(cancel) = &snapshot.cancel {
        let _ = cancel.send(true);
    }
    true
}

/// Wait for the run's worker to finish, at most `within`.
async fn finished(run: &Run, within: Duration) {
    let _ = tokio::time::timeout(within, async {
        while !run.done.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

/// Let the chat's last run end before another starts: a run that is over is
/// given a moment to release the chat; one still going refuses the new one.
async fn settle_last_run(shared: &Shared, id: &str) -> Result<(), Response> {
    let Some(run) = locked(&shared.registry).runs.get(id).cloned() else {
        return Ok(());
    };
    cancel_maintenance(&run);
    let going = matches!(
        locked(&run.snapshot).phase,
        Phase::Running | Phase::AwaitingApproval
    );
    if !going {
        finished(&run, Duration::from_millis(500)).await;
    }
    if !run.done.load(Ordering::Acquire) {
        return Err(ApiError::transient(
            "This chat is running; pause it before sending a follow-up",
        )
        .into_response());
    }
    Ok(())
}

/// Record the run as the chat's current one, so status reports it and its
/// request is not accepted twice; the oldest finished chat is forgotten past
/// the host's bound.
fn register(
    shared: &Shared,
    session: &str,
    input: &RunInput,
    cancel: watch::Sender<bool>,
) -> Arc<Run> {
    let run_id = input.request.request_id.clone();
    let run = Arc::new(Run {
        snapshot: Mutex::new(Snapshot {
            phase: Phase::Running,
            approval_mode: Some(input.approval.name()),
            operation: Some(operation_name(&input.request.operation)),
            compacting: false,
            run_id: Some(run_id.clone()),
            session: Some(session.to_owned()),
            cancel: Some(cancel),
            ..Default::default()
        }),
        done: AtomicBool::new(false),
    });
    let mut registry = locked(&shared.registry);
    registry.remember_request(run_id);
    registry.order.retain(|id| id != session);
    if registry.runs.len() >= MAX_RETAINED_CHATS
        && !registry.runs.contains_key(session)
        && let Some(index) = registry
            .order
            .iter()
            .position(|id| registry.runs[id].done.load(Ordering::Acquire))
    {
        let old = registry.order.remove(index).unwrap();
        registry.runs.remove(&old);
    }
    registry.order.push_back(session.to_owned());
    registry.runs.insert(session.to_owned(), run.clone());
    drop(registry);
    shared.notify_event();
    run
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunIdentity {
    run_id: String,
}

async fn pause(State(shared): State<Arc<Shared>>, Json(request): Json<RunIdentity>) -> Response {
    let Some(run) = find_run(&shared, &request.run_id) else {
        return problem(StatusCode::CONFLICT, "This run is no longer current");
    };
    let state = locked(&run.snapshot);
    if state.run_id.as_deref() != Some(&request.run_id) {
        return problem(StatusCode::CONFLICT, "This run is no longer current");
    }
    if let Some(cancel) = &state.cancel {
        let _ = cancel.send(true);
    }
    Json(json!({"pausing":true})).into_response()
}

pub(super) fn find_run(shared: &Shared, id: &str) -> Option<Arc<Run>> {
    locked(&shared.registry)
        .runs
        .values()
        .find(|run| locked(&run.snapshot).run_id.as_deref() == Some(id))
        .cloned()
}
