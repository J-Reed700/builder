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
    hub::{HubFrame, ResumePlan},
    locked,
    session::{self, OverrideEdit},
    subagents,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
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
    collections::VecDeque,
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

/// The most a run's message may hold, in bytes.
pub(crate) const MAX_PROMPT_BYTES: usize = 64 * 1024;
/// Maximum JSON body size for `/api/run`: every image one message may carry,
/// which base64 makes a third larger, and room for the rest of the request.
/// All other API routes keep the 128 KiB default limit.
const RUN_BODY_LIMIT: usize =
    (builder_core::domain::image::MAX_MESSAGE_IMAGE_BYTES as usize).div_ceil(3) * 4 + 1024 * 1024;
/// How long `POST /api/run` waits for the message to be saved, before it
/// answers `504`. Kept below the host's 18s `RUN_REQUEST_TIMEOUT` and the
/// gateway's 20s `RUN_REQUEST_TIMEOUT`, so that the answer can say what
/// happened. A run whose worker has started goes on: prompt hooks may take
/// longer than this.
const RUN_START_TIMEOUT: Duration = Duration::from_secs(15);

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

/// Subagent and MCP approval components shared by full `status_payload` and
/// compact `event: subagents` SSE delta frames.
pub(crate) fn subagent_status_parts(
    shared: &Shared,
) -> (Vec<Value>, u64, Vec<Value>, Vec<Value>, Vec<Value>) {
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
    (
        subagents,
        subagent_version,
        subagent_approvals,
        subagent_slots,
        mcp_app_approvals,
    )
}

/// Build the pure read-only status snapshot shared by `GET /api/status` and
/// `GET /api/events`.
pub(crate) fn status_payload(shared: &Shared) -> StatusResponse {
    let registry = locked(&shared.registry);
    let states: Vec<Value> = registry
        .order
        .iter()
        .filter_map(|id| registry.runs.get(id))
        .map(|run| serde_json::to_value(&*locked(&run.snapshot)).unwrap())
        .collect();
    drop(registry);
    let latest = states
        .last()
        .cloned()
        .unwrap_or_else(|| json!(Snapshot::default()));
    let (subagents, subagent_version, subagent_approvals, subagent_slots, mcp_app_approvals) =
        subagent_status_parts(shared);
    StatusResponse {
        workspace: shared.options.workspace.to_string_lossy().into_owned(),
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

fn parse_last_event_id(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u64>().ok())
}

fn sse_frame(seq: u64, event: &'static str, data: &str) -> SseEvent {
    SseEvent::default()
        .id(seq.to_string())
        .event(event)
        .data(data)
}

/// Live Server-Sent Events stream emitting an initial `status` snapshot (or
/// replaying missed frames from the 512-event ring buffer when `Last-Event-ID`
/// is recent), followed by single-encoded typed delta frames (`delta`,
/// `run_state`, `transcript_dirty`, `notice`, `subagents`, or `status`).
async fn events(State(shared): State<Arc<Shared>>, req_headers: HeaderMap) -> Response {
    if shared.closing.load(Ordering::Acquire) {
        return stopping();
    }
    let Ok(permit) = shared.sse_clients.clone().try_acquire_owned() else {
        return problem(StatusCode::TOO_MANY_REQUESTS, "Too many live event streams");
    };
    let last_event_id = parse_last_event_id(&req_headers);
    let plan = shared.event_hub.subscribe(last_event_id);
    let shutdown_rx = shared.shutdown_tx.subscribe();

    let (backlog, send_sync_comment, last_sent_seq, rx) = match plan {
        ResumePlan::Replay {
            frames,
            last_seq,
            rx,
        } => {
            let empty = frames.is_empty();
            (VecDeque::from(frames), empty, last_seq, rx)
        }
        ResumePlan::FullSnapshot { seq, rx } => {
            let data: Arc<str> = serde_json::to_string(&status_payload(&shared))
                .unwrap_or_default()
                .into();
            let mut initial = VecDeque::with_capacity(1);
            initial.push_back(HubFrame {
                seq,
                event: "status",
                data,
            });
            (initial, false, seq, rx)
        }
    };

    struct SseState {
        shared: Arc<Shared>,
        backlog: VecDeque<HubFrame>,
        send_sync_comment: bool,
        last_sent_seq: u64,
        rx: broadcast::Receiver<HubFrame>,
        shutdown_rx: watch::Receiver<bool>,
        _permit: tokio::sync::OwnedSemaphorePermit,
    }
    let initial = SseState {
        shared,
        backlog,
        send_sync_comment,
        last_sent_seq,
        rx,
        shutdown_rx,
        _permit: permit,
    };
    let stream = stream::unfold(initial, |mut state| async move {
        if let Some(frame) = state.backlog.pop_front() {
            state.last_sent_seq = state.last_sent_seq.max(frame.seq);
            return Some((
                Ok::<SseEvent, Infallible>(sse_frame(frame.seq, frame.event, &frame.data)),
                state,
            ));
        }
        if state.send_sync_comment {
            state.send_sync_comment = false;
            return Some((
                Ok::<SseEvent, Infallible>(SseEvent::default().comment("ok")),
                state,
            ));
        }
        loop {
            if state.shared.closing.load(Ordering::Acquire) || *state.shutdown_rx.borrow() {
                return None;
            }
            tokio::select! {
                biased;
                _ = super::worker::cancelled(&mut state.shutdown_rx) => return None,
                received = state.rx.recv() => match received {
                    Ok(frame) => {
                        if frame.seq <= state.last_sent_seq {
                            continue;
                        }
                        state.last_sent_seq = frame.seq;
                        return Some((
                            Ok::<SseEvent, Infallible>(sse_frame(frame.seq, frame.event, &frame.data)),
                            state,
                        ));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if state.shared.closing.load(Ordering::Acquire) {
                            return None;
                        }
                        let seq = state.shared.event_hub.current_seq();
                        state.last_sent_seq = seq;
                        let data = serde_json::to_string(&status_payload(&state.shared))
                            .unwrap_or_default();
                        return Some((
                            Ok::<SseEvent, Infallible>(sse_frame(seq, "status", &data)),
                            state,
                        ));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }
    });
    (
        [("x-accel-buffering", "no")],
        Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))),
    )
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

fn remaining_until(deadline: tokio::time::Instant) -> Duration {
    deadline.saturating_duration_since(tokio::time::Instant::now())
}

fn startup_timed_out() -> Response {
    ApiError::timed_out("Run startup timed out; inspect status before retrying").into_response()
}

/// The answer for a run that goes on starting. Not `202`, which says that the
/// message is saved: a prompt hook may still refuse it.
fn still_starting() -> Response {
    ApiError::timed_out("This message is taking long to start, and will run once it is ready")
        .into_response()
}

/// Accept a run: check the request, prepare its chat and start the worker
/// that drives it. `Err` is the response that refuses it.
async fn start_run(shared: Arc<Shared>, request: RunRequest) -> Result<Response, Response> {
    start_run_within(shared, request, RUN_START_TIMEOUT).await
}

async fn start_run_within(
    shared: Arc<Shared>,
    request: RunRequest,
    startup_limit: Duration,
) -> Result<Response, Response> {
    subagents::ensure_background_pump(&shared);
    check_request(&request).map_err(IntoResponse::into_response)?;
    let deadline = tokio::time::Instant::now() + startup_limit;
    let attachments = tokio::time::timeout_at(
        deadline,
        crate::remote::files::load_attachments(
            &shared,
            matches!(request.operation, RunAction::Message { .. }),
            request.session.as_deref(),
            request.workspace.as_deref(),
            &request.attachments,
            &request.inline_images,
        ),
    )
    .await
    .map_err(|_| startup_timed_out())?
    .map_err(IntoResponse::into_response)?;
    // Before the gate, so memory work that is slow to stop holds up only its own
    // chat. A request already accepted is refused below and stops nothing.
    if let Some(id) = &request.session
        && !accepted(&shared, &request)
    {
        stop_maintenance(&shared, id, deadline).await;
    }
    if remaining_until(deadline).is_zero() {
        return Err(startup_timed_out());
    }
    // Serialize only admission/storage preparation. Model runs remain independent.
    let gate = tokio::time::timeout_at(deadline, shared.starts.clone().acquire_owned())
        .await
        .map_err(|_| startup_timed_out())?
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
        settle_last_run(&shared, id, deadline).await?;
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
    let prepared = tokio::time::timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || {
            let prepared = prepare(&worker_shared, request, approval, attachments);
            (prepared, permit, gate)
        }),
    )
    .await
    .map_err(|_| startup_timed_out())?;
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
        shared.publish_run_state_for(&run);
        return Err(failure(error.into()));
    }
    match tokio::time::timeout_at(deadline, ready).await {
        Ok(Ok(Ok(()))) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"run_id":run_id,"session":session})),
        )
            .into_response()),
        Ok(Ok(Err(error))) => Err((
            StatusCode::CONFLICT,
            Json(json!({"error":error,"run_id":run_id,"session":session})),
        )
            .into_response()),
        Ok(Err(_)) => Err(problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Host failed to start; inspect status before resubmitting",
        )),
        Err(_) => Err(still_starting()),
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
/// a busy machine needs seconds, while leaving room inside `RUN_START_TIMEOUT`
/// for session prep and hooks.
const MAINTENANCE_STOP: Duration = Duration::from_secs(5);

/// Cancel the memory work that follows the chat's last answer, if any is
/// going, and wait for it to stop within the remaining startup deadline.
async fn stop_maintenance(shared: &Shared, id: &str, deadline: tokio::time::Instant) {
    let Some(run) = locked(&shared.registry).runs.get(id).cloned() else {
        return;
    };
    if cancel_maintenance(&run) {
        finished(&run, MAINTENANCE_STOP.min(remaining_until(deadline))).await;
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
async fn settle_last_run(
    shared: &Shared,
    id: &str,
    deadline: tokio::time::Instant,
) -> Result<(), Response> {
    let Some(run) = locked(&shared.registry).runs.get(id).cloned() else {
        return Ok(());
    };
    cancel_maintenance(&run);
    let going = matches!(
        locked(&run.snapshot).phase,
        Phase::Running | Phase::AwaitingApproval
    );
    if !going {
        finished(
            &run,
            Duration::from_millis(500).min(remaining_until(deadline)),
        )
        .await;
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
    shared.publish_run_state_for(&run);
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

// These need a hook that sleeps.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::remote::{RemoteControl, RemoteOptions};
    use builder_core::domain::session::JournalRepository;
    use builder_store::Store;

    /// A host whose prompt hook takes a second. Its model server refuses
    /// connections, so a run that is not stopped fails at the model.
    struct SlowStart {
        control: RemoteControl,
        home: tempfile::TempDir,
        _workspace: tempfile::TempDir,
        _config: tempfile::TempDir,
    }

    impl SlowStart {
        fn new() -> Self {
            let workspace = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let config = tempfile::tempdir().unwrap();
            std::fs::write(
                config.path().join("hooks.toml"),
                "[[user_prompt_submit]]\nname = \"slow\"\ncommand = \"sleep 1\"\n",
            )
            .unwrap();
            let mut settings = builder_config::Config::default();
            for profile in settings.profiles.values_mut() {
                profile.base_url = "http://127.0.0.1:1/v1".into();
                profile.local_server = None;
            }
            settings.save(config.path()).unwrap();
            let control = RemoteControl::new(RemoteOptions {
                home: home.path().to_path_buf(),
                config_home: config.path().to_path_buf(),
                workspace: workspace.path().to_path_buf(),
                profile: None,
                flags: Default::default(),
                approval: ApprovalMode::Ask,
                max_rounds: None,
                origin: "http://127.0.0.1:0".into(),
            })
            .unwrap();
            Self {
                control,
                home,
                _workspace: workspace,
                _config: config,
            }
        }

        async fn start(&self, limit: Duration) -> StatusCode {
            let request = serde_json::from_value(json!({
                "request_id": Uuid::new_v4().to_string(),
                "operation": {"action": "message", "prompt": "hello"},
            }))
            .unwrap();
            start_run_within(self.control.shared.clone(), request, limit)
                .await
                .unwrap_or_else(|refused| refused)
                .status()
        }

        fn run(&self) -> Option<Arc<Run>> {
            locked(&self.control.shared.registry)
                .runs
                .values()
                .next()
                .cloned()
        }

        /// The run's phase once it is over, having checked that its message
        /// was saved.
        async fn ending(self) -> Phase {
            tokio::time::timeout(Duration::from_secs(30), async {
                while self.control.is_working() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the run must end");
            let run = self.run().expect("registered run");
            let (session, phase) = {
                let state = locked(&run.snapshot);
                (state.session.clone().unwrap(), state.phase)
            };
            let messages = Store::open(self.home.path())
                .unwrap()
                .messages(&session)
                .unwrap();
            assert!(messages.iter().any(|m| m.is_from_user()), "{messages:?}");
            self.control.shutdown().await;
            phase
        }
    }

    #[tokio::test]
    async fn a_run_goes_on_when_its_start_outlasts_the_request() {
        let host = SlowStart::new();
        assert_eq!(
            host.start(Duration::from_millis(500)).await,
            StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(host.ending().await, Phase::Failed, "the model was asked");
    }

    #[tokio::test]
    async fn a_run_goes_on_when_its_caller_leaves_during_the_start() {
        let host = SlowStart::new();
        // Dropped, as axum drops the handler of a page that was reloaded.
        tokio::select! {
            status = host.start(RUN_START_TIMEOUT) => panic!("answered {status}"),
            _ = async {
                while host.run().is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
        }
        assert_eq!(host.ending().await, Phase::Failed, "the model was asked");
    }

    #[tokio::test]
    async fn a_pause_during_the_start_keeps_the_message() {
        let host = SlowStart::new();
        let (status, ()) = tokio::join!(host.start(RUN_START_TIMEOUT), async {
            let run = loop {
                if let Some(run) = host.run() {
                    break run;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            let cancel = locked(&run.snapshot).cancel.clone().unwrap();
            cancel.send(true).unwrap();
        });
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(host.ending().await, Phase::Paused);
    }
}
