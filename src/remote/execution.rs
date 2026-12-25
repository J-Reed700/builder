use super::{
    ApprovalRequest, FinishRun, GrantOffer, MAX_RETAINED_CHATS, MAX_RUNS, Phase, RemoteOptions,
    Run, Shared, Snapshot, SnapshotUsage,
    auth::{failure, problem},
    catalog::{chat_folder, scoped_session},
    error::ApiError,
    session::{self, ChatProfile, OverrideEdit},
};
use crate::remote::locked;
use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_app::agent::{
    Agent, AgentEvent, ApprovalMode, AutomatedPlanWorkflow, RunOptions, SubagentActivity,
    permissions::{ApprovalChoice, PolicyDecision, ShellGrant, shell_grant},
};
use builder_config::{Config, ProfileOverrides};
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::session::{
    ChatListRepository, JournalRepository, SessionLocks, SessionRepository, SessionStateRepository,
};
use builder_core::domain::subagent::SubagentRepository;
use builder_provider::{Activity, Endpoint, Event};
use builder_store::{SessionGuard, Store};
use builder_tools::{Action, Workspace};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/run", post(start))
        .route("/api/pause", post(pause))
        .route("/api/approval", post(approval))
}

async fn status(State(shared): State<Arc<Shared>>) -> Response {
    super::subagents::drain_approvals(&shared);
    super::subagents::dispatch_completions(&shared);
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
    let subagents = shared.subagents.panel_snapshots(None);
    let subagent_version = shared.subagents.version();
    let subagent_approvals: Vec<Value> = {
        let map = locked(&shared.subagent_approvals);
        map.values()
            .filter(|p| !p.request.is_cancelled())
            .map(|p| {
                let req = &p.request;
                serde_json::to_value(super::subagents::SubagentApprovalView {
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
    Json(json!({
        "workspace": shared.options.workspace,
        "root": shared.options.workspace,
        "approval_mode": shared.options.approval.name(),
        "approval_ceiling": shared.options.approval.name(),
        "approval_locked": shared.options.approval == ApprovalMode::ReadOnly,
        "state": latest,
        "states": states,
        "subagents": subagents,
        "subagent_version": subagent_version,
        "subagent_approvals": subagent_approvals,
        "max_concurrent_runs": MAX_RUNS
    }))
    .into_response()
}

/// The most a run's message may hold, in bytes.
pub(super) const MAX_PROMPT_BYTES: usize = 64 * 1024;

/// Start the run that delivers the reports of the subagent sessions in
/// `reports`, as `prompt`, to chat `session_id`.
pub(super) async fn trigger_background_followup(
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
            model: None,
            overrides: None,
            plan_mode: None,
            auto_execute: false,
            reports,
        }),
    )
    .await
}

/// Whether `error` says another process holds the session's lock.
fn contended(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(builder_config::files::lockfile::lock_contended)
    })
}

#[derive(Debug, PartialEq, Eq)]
enum ApprovalError {
    Unknown(builder_core::domain::session::UnknownApprovalMode),
    Escalation {
        requested: ApprovalMode,
        ceiling: ApprovalMode,
    },
}
impl ApprovalError {
    fn into_response(self) -> Response {
        match self {
            Self::Unknown(unknown) => problem(StatusCode::BAD_REQUEST, &unknown.to_string()),
            Self::Escalation { requested, ceiling } => problem(
                StatusCode::FORBIDDEN,
                &format!(
                    "Requested approval mode '{}' exceeds the host's configured '--approval {}' ceiling",
                    requested.name(),
                    ceiling.name()
                ),
            ),
        }
    }
}
/// The host's configured `--approval` mode is a hard ceiling: a request may
/// keep or tighten permissions (e.g. `trust -> ask -> read-only`), never
/// escalate above the host's configured mode.
fn run_approval(
    options: &RemoteOptions,
    requested: Option<&str>,
) -> std::result::Result<ApprovalMode, ApprovalError> {
    let mode = match requested {
        None => options.approval,
        Some(name) => name.parse().map_err(ApprovalError::Unknown)?,
    };
    builder_app::session::admit_approval(mode, Some(options.approval)).map_err(|above| {
        ApprovalError::Escalation {
            requested: above.requested,
            ceiling: above.ceiling,
        }
    })
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum RunAction {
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
struct RunRequest {
    request_id: String,
    session: Option<String>,
    operation: RunAction,
    profile: Option<String>,
    /// Folder inside the host root for a new chat; ignored (but checked) for saved chats.
    workspace: Option<String>,
    /// `ask`, `read-only`, or `trust` for this run; defaults to the host's `--approval`.
    approval: Option<String>,
    /// Workspace files sent to the model with this message, never saved in it.
    #[serde(default)]
    attachments: Vec<String>,
    /// A model for the chat, in the grammar of `/model` on its profile. Saved
    /// as the chat's `model` override.
    model: Option<String>,
    /// `key=value` overrides saved with the chat. Keys bound to the model
    /// server are refused.
    overrides: Option<Vec<String>>,
    /// Plan mode from this run on, as `/plan on` or `/plan off` sets it:
    /// writes and shell execution are blocked. Left out, the chat keeps the
    /// mode it has.
    #[serde(default)]
    plan_mode: Option<bool>,
    /// Arm the automated Implement <-> Review workflow for this run (equivalent
    /// to `/plan execute --auto`). Cannot be combined with `plan_mode`.
    #[serde(default)]
    auto_execute: bool,
    /// The subagent sessions whose reports this run delivers, when the host
    /// started it for them rather than the person: it does not run on a
    /// paused turn, marks them delivered with its message, and leaves plan
    /// mode and an automated workflow as they stand. Never read from a
    /// request body.
    #[serde(skip)]
    reports: Vec<String>,
}

impl RunRequest {
    fn edit(&self) -> OverrideEdit<'_> {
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
    check_request(&request).map_err(IntoResponse::into_response)?;
    let attachments = super::files::load_attachments(
        &shared,
        matches!(request.operation, RunAction::Message { .. }),
        request.session.as_deref(),
        request.workspace.as_deref(),
        &request.attachments,
    )
    .await
    .map_err(IntoResponse::into_response)?;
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
    if locked(&shared.registry)
        .requests
        .contains(&request.request_id)
    {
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
    if let Err(error) = spawn_worker(shared, run.clone(), input, receiver, started, permit) {
        run.done.store(true, Ordering::Release);
        let mut state = locked(&run.snapshot);
        state.phase = Phase::Failed;
        state.error = Some("Could not start host worker".into());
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

/// Let the chat's last run end before another starts: idle maintenance is
/// cancelled and given a moment to stop; a run still going refuses the new
/// one.
async fn settle_last_run(shared: &Shared, id: &str) -> Result<(), Response> {
    let Some(run) = locked(&shared.registry).runs.get(id).cloned() else {
        return Ok(());
    };
    let maintaining = locked(&run.snapshot).phase == Phase::Maintaining;
    if maintaining && let Some(cancel) = &locked(&run.snapshot).cancel {
        let _ = cancel.send(true);
    }
    if !matches!(
        locked(&run.snapshot).phase,
        Phase::Running | Phase::AwaitingApproval
    ) {
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            while !run.done.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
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

/// Open the chat a request runs, saved or new, locked, on the profile it
/// runs, as the session service holds it: what its worker takes, and the
/// chat's id.
fn prepare(
    shared: &Shared,
    request: RunRequest,
    approval: ApprovalMode,
    attachments: super::files::Attachments,
) -> Result<(String, RunInput), ApiError> {
    let options = &shared.options;
    let mut store = Store::open(&options.home)?;
    let config = Config::load(&options.config_home)?;
    let (existing, workspace) = admit_chat(options, &store, &request)?;
    // Read once here; the run's workspace is opened from the same bytes.
    let trust_gate = builder_config::Gate::read(&workspace, &config.trusted_workspaces)?;
    let requested = match &existing {
        Some(chat) => Some(options.chat_profile(chat)),
        None => options.profile.as_deref().or(request.profile.as_deref()),
    };
    let stack = ChatProfile::open(&config, &trust_gate, requested)?;
    let (session, guard, overrides) = match existing {
        Some(saved) => continue_chat(shared, &mut store, &config, &stack, saved, &request)?,
        None => new_chat(options, &mut store, &config, &stack, &workspace, &request)?,
    };
    let builder_config::Resolved {
        profile,
        overrides: running,
        ..
    } = ChatProfile::resolved(options, &stack, &overrides)?;
    stack.config().check_run(stack.name(), &profile)?;
    if !profile.supports_chat() {
        return Err(ApiError::conflict("Select a chat profile"));
    }
    // A session started read-only (in the terminal) stays read-only here.
    let approval_locked = store.approval(&session)?.is_some_and(|saved| saved.locked);
    // The project's tightenings are part of the config this run reads.
    let run_config = stack.config().clone();
    // The chat as the session service holds it, as a terminal session is:
    // the router proposes only moves the session could start on (the user's
    // config, with the chat's overrides and the flags as the host was given
    // them), and utility and extraction calls run under the same derivation.
    let state = super::session::chat_session(options, &config, stack, running, &profile)
        .locked_read_only(approval_locked);
    let small = state.utility_for(&profile)?;
    let extraction = state.extraction_target()?;
    Ok((
        session,
        RunInput {
            store,
            guard,
            config: run_config,
            state,
            profile,
            small,
            extraction,
            request,
            workspace,
            trust_gate,
            approval: if approval_locked {
                ApprovalMode::ReadOnly
            } else {
                approval
            },
            attachments,
        },
    ))
}

/// The saved chat a request continues, if it names one, and the folder the
/// run works in: a saved chat's own, or the one a new chat asks for.
fn admit_chat(
    options: &RemoteOptions,
    store: &Store,
    request: &RunRequest,
) -> Result<(Option<builder_core::domain::session::Session>, PathBuf), ApiError> {
    let existing = request
        .session
        .as_deref()
        .map(|id| scoped_session(store, options, id))
        .transpose()?;
    if let Some(session) = &existing
        && store.chat_archived(&session.id)?
    {
        return Err(ApiError::transient(
            "Restore this archived chat before continuing",
        ));
    }
    if request
        .profile
        .as_deref()
        .is_some_and(|selected| options.fixes_another_than(selected))
    {
        return Err(ApiError::conflict("The host fixes the endpoint profile"));
    }
    // A saved chat runs on its own profile, which only `switch_profile`
    // changes; a new chat takes the one it asks for.
    if let (Some(session), Some(selected)) = (&existing, &request.profile)
        && &session.profile != selected
        && options.profile.is_none()
    {
        return Err(ApiError::bad_request(
            "A saved chat keeps its profile; change it with switch_profile",
        ));
    }
    // A saved chat is pinned to the folder it was created in; a new chat
    // resolves its folder from the request (the host root when omitted).
    let workspace = match &existing {
        Some(session) => {
            if request.workspace.is_some()
                && chat_folder(store, options, request.workspace.as_deref())? != session.workspace
            {
                return Err(ApiError::conflict("A saved chat keeps its folder"));
            }
            session.workspace.clone()
        }
        None => chat_folder(store, options, request.workspace.as_deref())?,
    };
    Ok((existing, workspace))
}

/// Lock a saved chat for the run and bring its record in line with the
/// request: its id, its lock, and its own overrides.
fn continue_chat(
    shared: &Shared,
    store: &mut Store,
    config: &Config,
    stack: &builder_config::Stack,
    session: builder_core::domain::session::Session,
    request: &RunRequest,
) -> Result<(String, SessionGuard, ProfileOverrides), ApiError> {
    let name = stack.name();
    // Read the overrides under the lock, so a change made through
    // `set_overrides` meanwhile is not overwritten by this run's.
    let guard = store.lock(&session.id).map_err(|error| {
        if contended(&error) {
            ApiError::transient(format!("{error:#}"))
        } else {
            error.into()
        }
    })?;
    // Subagents a stopped host left running are interrupted, and the reports
    // the chat never received are queued for it again.
    shared.subagents.recover(store, &session.id)?;
    if !request.reports.is_empty() && builder_app::agent::pending(&store.messages(&session.id)?) {
        return Err(ApiError::transient(
            "This chat is paused on a turn; its subagent reports wait for it",
        ));
    }
    let (mut overrides, _warnings) =
        builder_app::bootstrap::startup::saved_overrides(store, &session.id, stack)?;
    let changes = request.model.is_some() || request.overrides.is_some();
    if changes {
        session::edit_overrides(
            &shared.options,
            config,
            stack,
            &mut overrides,
            &request.edit(),
        )?;
    }
    // A chat saved on another profile than the host fixes moves to it, as a
    // resumed terminal session does, so its record and the routes that read
    // it agree on what it runs.
    if changes || session.profile != name {
        builder_app::session::save_record(store, &session.id, name, stack.base(), &overrides)?;
    }
    // Its routing was the other profile's.
    if session.profile != name {
        builder_core::domain::routing::RoutingRepository::forget_routing(store, &session.id)?;
    }
    Ok((session.id, guard, overrides))
}

/// Create the chat a request's first message starts, locked for the run: its
/// id, its lock, and its own overrides. Everything is checked before the chat
/// exists: a refused override or an unrunnable profile creates nothing.
fn new_chat(
    options: &RemoteOptions,
    store: &mut Store,
    config: &Config,
    stack: &builder_config::Stack,
    workspace: &std::path::Path,
    request: &RunRequest,
) -> Result<(String, SessionGuard, ProfileOverrides), ApiError> {
    let name = stack.name();
    let mut overrides = ProfileOverrides::default();
    let changes = request.model.is_some() || request.overrides.is_some();
    if changes {
        session::edit_overrides(options, config, stack, &mut overrides, &request.edit())?;
    }
    let profile = ChatProfile::resolved(options, stack, &overrides)?.profile;
    stack.config().check_run(name, &profile)?;
    let RunAction::Message { prompt } = &request.operation else {
        return Err(ApiError::conflict("Retry requires a saved session"));
    };
    let system = builder_app::bootstrap::startup::system_prompt(
        stack,
        workspace,
        &options.config_home,
        None,
    );
    let id = store.create(prompt, name, workspace, &system)?;
    let guard = store.lock(&id)?;
    if changes {
        builder_app::session::save_record(store, &id, name, stack.base(), &overrides)?;
    }
    Ok((id, guard, overrides))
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
    run
}

/// Drive `input` on a thread and runtime of its own, holding the host's
/// `permit` until it ends; `started` says whether the message was accepted.
fn spawn_worker(
    shared: Arc<Shared>,
    run: Arc<Run>,
    input: RunInput,
    cancel: watch::Receiver<bool>,
    started: tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("builder-remote".into())
        .spawn(move || {
            let finish = FinishRun(run.clone());
            let _permit = permit;
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                    let runtime = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build()?;
                    let result =
                        runtime.block_on(drive(shared, run.clone(), input, cancel, started));
                    // Local inference may finish on a blocking worker after its
                    // caller is cancelled. It must not retain the session lock
                    // or delay the next foreground run while the runtime drops.
                    runtime.shutdown_background();
                    result
                }));
            // `drive` owned the journal and the session lock and has released
            // both by now, so the run is done before a failure is published.
            drop(finish);
            if let Err(error) = result.unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "Host worker stopped unexpectedly; inspect the saved session before retrying"
                ))
            }) {
                let mut state = locked(&run.snapshot);
                state.phase = Phase::Failed;
                state.error = Some(format!("{error:#}"));
                state.approval = None;
                state.reply = None;
            }
        })
        .map(drop)
}

async fn cancelled(receiver: &mut watch::Receiver<bool>) {
    loop {
        if *receiver.borrow() {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

struct RunInput {
    store: Store,
    /// Held for the whole run and released before its terminal phase is published.
    guard: SessionGuard,
    config: Config,
    /// The chat as the session service holds it: its profile, its overrides
    /// with the project's values and the host's flags attached (a model
    /// chosen in any of them, the host's `--model` too, stands against the
    /// router's first move, as in the terminal), and the router.
    state: builder_app::session::Session,
    profile: builder_config::Profile,
    /// Where the agent's utility calls go (`routing.small`).
    small: Option<builder_config::Profile>,
    /// The profile `memory.extraction_profile` names, derived like a role target.
    extraction: Option<builder_config::Profile>,
    request: RunRequest,
    workspace: PathBuf,
    /// The workspace's gated files as read when the run was prepared.
    trust_gate: builder_config::Gate,
    approval: ApprovalMode,
    attachments: super::files::Attachments,
}

/// Drops a chat's policy entry when the run ends, however it ends (finished,
/// failed or panicked), unless the policy holds a grant.
struct ForgetUngranted<'a> {
    shared: &'a Shared,
    session: &'a str,
}

impl Drop for ForgetUngranted<'_> {
    fn drop(&mut self) {
        self.shared.forget_ungranted(self.session);
    }
}

/// Run `input` to its end. A run that fails keeps the chat's grants, but a
/// chat that has none keeps no policy entry for it either.
async fn drive(
    shared: Arc<Shared>,
    run: Arc<Run>,
    input: RunInput,
    cancel: watch::Receiver<bool>,
    started: tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
) -> Result<()> {
    let session = locked(&run.snapshot).session.clone().unwrap();
    let _forget = ForgetUngranted {
        shared: &shared,
        session: &session,
    };
    drive_run(&shared, run, input, cancel, started).await
}

async fn drive_run(
    shared: &Shared,
    run: Arc<Run>,
    input: RunInput,
    mut cancel: watch::Receiver<bool>,
    started: oneshot::Sender<std::result::Result<(), String>>,
) -> Result<()> {
    let RunInput {
        mut store,
        guard,
        config,
        mut state,
        profile,
        small,
        extraction,
        request,
        workspace,
        trust_gate,
        approval,
        attachments,
    } = input;
    let session = locked(&run.snapshot).session.clone().unwrap();
    if profile.tools && profile.pipeline.todos {
        match store.todos(&session) {
            Ok(todos) => locked(&run.snapshot).todos = todos,
            Err(error) => {
                let _ = started.send(Err(format!("{error:#}")));
                return Err(error);
            }
        }
    }
    let policy = shared.policy(&session, &config.permissions);
    let opened = Workspace::open(
        &workspace,
        &trust_gate,
        &shared.options.config_home,
        builder_tools::WorkspacePolicy::of(&config),
    )
    .and_then(|workspace| {
        open_agent(
            shared, &config, workspace, profile, small, &session, approval,
        )
    });
    let (mut agent, notices) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            let _ = started.send(Err(format!("{error:#}")));
            return Err(error);
        }
    };
    {
        let mut state = locked(&run.snapshot);
        for notice in notices {
            push_notice(&mut state, notice);
        }
    }

    let outcome = drive_opened(
        OpenedRun {
            shared,
            run: &run,
            store: &mut store,
            state: &mut state,
            policy: &policy,
            request: &request,
            attachments: &attachments,
            extraction: extraction.as_ref(),
            approval,
            session: &session,
        },
        &mut agent,
        &mut cancel,
        started,
    )
    .await;

    // Always shut down MCP extensions once `open_agent` succeeded, even when
    // `begin`, `save_state`, or another step returned early with `?`.
    if let Some(extensions) = &agent.extensions {
        extensions.shutdown().await;
    }
    // Release this run's `Arc` handle to the policy before `settle_grants`
    // checks `Arc::strong_count == 1`.
    drop(policy);
    let ending = outcome?;
    // A terminal phase tells the browser the chat can be managed or continued,
    // so release the chat before publishing it: close the journal, drop the
    // session lock, then mark the run done. Publishing first left a window in
    // which `manage_chat` and `start` saw a finished phase but still found the
    // chat running; on Windows, closing the database kept that window open
    // long enough for both to reject the request.
    settle_grants(shared, &store, &session);
    drop(store);
    drop(guard);
    run.done.store(true, Ordering::Release);
    let mut state = locked(&run.snapshot);
    state.phase = ending.phase;
    state.error = ending.error;
    Ok(())
}

struct OpenedRun<'a> {
    shared: &'a Shared,
    run: &'a Arc<Run>,
    store: &'a mut Store,
    state: &'a mut builder_app::session::Session,
    policy: &'a Arc<Mutex<builder_app::agent::permissions::PermissionPolicy>>,
    request: &'a RunRequest,
    attachments: &'a super::files::Attachments,
    extraction: Option<&'a builder_config::Profile>,
    approval: ApprovalMode,
    session: &'a str,
}

async fn drive_opened(
    ctx: OpenedRun<'_>,
    agent: &mut Agent<Endpoint>,
    cancel: &mut watch::Receiver<bool>,
    started: oneshot::Sender<std::result::Result<(), String>>,
) -> Result<Ending> {
    let OpenedRun {
        shared,
        run,
        store,
        state,
        policy,
        request,
        attachments,
        extraction,
        approval,
        session,
    } = ctx;
    let begun = begin(run, state, agent, store, policy, request, attachments).await;
    let waiting = match begun {
        Ok(waiting) => waiting,
        Err(error) => {
            let _ = started.send(Err(format!("{error:#}")));
            return Err(error);
        }
    };
    // The caller receives 202 only after the submitted user message is durable.
    let _ = started.send(Ok(()));
    if let Some(error) = waiting {
        state.save_state(store, agent)?;
        return Err(error);
    }
    let mut emit = |event: AgentEvent| {
        locked(policy).end_grants_on(&event);
        event_update(run, event)
    };
    let approval_cancel = cancel.clone();
    let switches_before = state.router.profile_switches();
    let mut approve = |asked: &builder_app::agent::Approval<'_>| {
        // Never hold `Mutex<PermissionPolicy>` across the browser approval wait:
        // evaluate briefly, prompt unlocked, then record the answer briefly.
        if asked.ask_reason.is_none() {
            match locked(policy).evaluate(approval, asked.action) {
                PolicyDecision::Allow => return true,
                PolicyDecision::Deny => return false,
                PolicyDecision::Prompt => {}
            }
        }
        let grant = match asked.action {
            Action::Shell { command, .. } | Action::ShellBg { command } => shell_grant(command),
            _ => None,
        };
        let choice = prompt_browser(run, asked.action, grant.as_ref(), &approval_cancel);
        let mut choice = Some(choice);
        locked(policy).ask_with(asked.action, |_, _| {
            choice.take().unwrap_or(ApprovalChoice::No)
        })
    };
    let result = tokio::select! {
        biased;
        _ = cancelled(cancel) => None,
        result = tokio::time::timeout(Duration::from_secs(3600), async {
            if matches!(request.operation, RunAction::Compact) { agent.compact(store, &mut emit).await.map(|_| ()) }
            else {
                agent
                    .run_with_options(
                        store,
                        &mut emit,
                        &mut approve,
                        RunOptions {
                            router: Some(&mut state.router),
                            subagents: Some(Arc::clone(&shared.subagents)),
                        },
                    )
                    .await
            }
        }) => Some(result.context("Run exceeded its one-hour deadline; inspect before retrying").and_then(|r| r)),
    };
    store.interrupt_attempts(session)?;
    // A run whose routing left the chat's endpoint makes where it ended the
    // chat's profile, as in the terminal; then what changed is saved (a remote
    // run's approval mode is the request's, not the chat's to keep).
    state.sync_after_run(agent, store, switches_before).await;
    tell(run, state);
    state.save_state(store, agent)?;
    let assessment =
        if matches!(result, Some(Ok(()))) && !matches!(request.operation, RunAction::Compact) {
            Some(builder_app::agent::completion::assess_in_detail(
                store,
                session,
                &agent.workspace,
                &agent.profile.pipeline,
            )?)
        } else {
            None
        };
    let ending = Ending::of(result, assessment.as_ref());
    let maintenance = ending.phase == Phase::Complete && agent.memory.is_some();
    ending.show(run, assessment.as_ref(), maintenance);
    if maintenance {
        // A completed run stays complete when its upkeep cannot start; the
        // chat says why, as the terminal's status does.
        tokio::select! {
            biased;
            _ = cancelled(cancel) => {},
            passed = idle_pass(agent, extraction, store, session) => {
                if let Err(error) = passed {
                    push_notice(
                        &mut locked(&run.snapshot),
                        format!("Memory maintenance could not start: {error:#}"),
                    );
                }
            },
        }
    }
    Ok(ending)
}

/// The chat's agent on `workspace`, with its memory, utility routing and
/// extensions, and what the chat is told about them: the workspace's notices,
/// and extensions that failed to load, as in the terminal.
fn open_agent(
    shared: &Shared,
    config: &Config,
    workspace: Workspace,
    profile: builder_config::Profile,
    small: Option<builder_config::Profile>,
    session: &str,
    approval: ApprovalMode,
) -> Result<(Agent<Endpoint>, Vec<String>)> {
    let mut notices = workspace.notices();
    let (agent, extensions_failed) = Agent::new(
        Endpoint::new(profile.clone())?,
        profile,
        workspace,
        session.to_owned(),
        approval,
        shared.options.max_rounds,
    )
    .equip(config, &shared.options.config_home, small)?;
    if let Some(error) = extensions_failed {
        notices.push(format!("Extensions unavailable: {error:#}"));
    }
    Ok((agent, notices))
}

/// Bring the chat to where the request starts its run: its routing and the
/// files its model has seen restored, plan mode and the workflow as the
/// request has them, and its message saved. `Err` refuses the request;
/// `Ok(Some)` is a message saved while its turn waits for an inspection, the
/// reason the run ends at once.
async fn begin(
    run: &Run,
    state: &mut builder_app::session::Session,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    policy: &Mutex<builder_app::agent::permissions::PermissionPolicy>,
    request: &RunRequest,
    attachments: &super::files::Attachments,
) -> Result<Option<anyhow::Error>> {
    // Validate message preconditions before mutating profile, router, or grants
    // so a rejected submission never leaves side effects behind.
    let prepared_message = match &request.operation {
        RunAction::Message { prompt } => {
            anyhow::ensure!(!prompt.trim().is_empty(), "Prompt is empty");
            let images = attachments.attach_images()?;
            builder_core::domain::image::check_total(images.iter().map(|image| image.bytes))
                .map_err(anyhow::Error::msg)?;
            Some((prompt.as_str(), images))
        }
        RunAction::Retry | RunAction::Compact => None,
    };
    // The chat's routing as its last run or escalation left it, and the file
    // contents its model has seen; this run's workspace is new.
    state.resume_state(store, agent)?;
    // Plan mode is the router's, set by the person's runs: the same proposal
    // `/plan on` (or `/plan off`) makes, applied before the message is sent.
    // A run that does not say leaves it as it stands, as do a compaction and
    // a delivery of subagent reports; executing a plan ends it.
    let by_person = request.reports.is_empty() && !matches!(request.operation, RunAction::Compact);
    let mut clear_grants = false;
    if by_person {
        let carried = if request.auto_execute {
            Some(state.execute_for_run(agent, store).await)
        } else if let Some(on) = request.plan_mode {
            Some(state.plan_mode_for_run(agent, store, on).await)
        } else {
            None
        };
        if let Some(carried) = carried {
            tell(run, state);
            if carried? {
                clear_grants = true;
            }
        }
    }
    // The workflow is the router's and saved with the chat's routing:
    // `auto_execute` starts one, a retry goes on with a paused one, and a new
    // message from the person ends it. Subagent reports are not one.
    if request.auto_execute {
        let workflow = AutomatedPlanWorkflow::new(
            state.router.routing().max_review_cycles,
            state.router.routing().reviewer.is_some(),
        );
        state.router.start_workflow(workflow);
    } else if matches!(request.operation, RunAction::Message { .. }) && by_person {
        state.router.end_workflow();
    }
    // The browser's context meter shows the fitted window through the
    // compaction events, so no separate notice is needed here.
    let Some((prompt, images)) = prepared_message else {
        if clear_grants {
            locked(policy).clear_session_grants();
        }
        return Ok(None);
    };
    let submitted = agent.submit_with_images_and_context(
        store,
        prompt,
        images,
        attachments.context().as_deref(),
    );
    // Saved, though the turn waits for an inspection: the message is in the
    // journal, so the caller is told it was accepted, and the run ends with
    // the reason.
    if !builder_app::agent::in_journal(&submitted) {
        return Err(submitted.unwrap_err());
    }
    if clear_grants {
        locked(policy).clear_session_grants();
    }
    // Delivered with the message that carries them, under the chat's lock, so
    // no other delivery or recovery takes them again.
    if let Err(error) = store.set_subagents_delivered(&request.reports, true) {
        push_notice(
            &mut locked(&run.snapshot),
            format!(
                "Subagent reports were delivered but could not be marked so; a restart may deliver them again: {error:#}"
            ),
        );
    }
    Ok(submitted.err())
}

/// Where a finished run leaves the chat.
struct Ending {
    phase: Phase,
    error: Option<String>,
    task_outcome: Option<builder_app::agent::completion::Outcome>,
}

impl Ending {
    /// The end of a run that came to `result` (`None` when it was paused),
    /// as its completion `assessment` judged it.
    fn of(
        result: Option<Result<()>>,
        assessment: Option<&builder_app::agent::completion::Assessment>,
    ) -> Self {
        let task_outcome = assessment.map(|assessment| assessment.outcome);
        let (phase, error) = match (result, task_outcome) {
            (None, _) => (Phase::Paused, None),
            (Some(Ok(())), Some(outcome)) if outcome.requires_attention() => (
                Phase::Failed,
                Some(format!(
                    "Task outcome: {outcome:?}. Inspect the saved evidence before retrying."
                )),
            ),
            (Some(Ok(())), _) => (Phase::Complete, None),
            (Some(Err(error)), _) => (Phase::Failed, Some(format!("{error:#}"))),
        };
        Self {
            phase,
            error,
            task_outcome,
        }
    }

    /// Show the run's outcome and clear what only a live run shows; the phase
    /// is published once the chat is released, or now as maintaining when
    /// idle `maintenance` follows.
    fn show(
        &self,
        run: &Run,
        assessment: Option<&builder_app::agent::completion::Assessment>,
        maintenance: bool,
    ) {
        let mut state = locked(&run.snapshot);
        state.task_outcome = self.task_outcome;
        if let Some(note) = assessment.and_then(|assessment| assessment.note()) {
            push_notice(&mut state, note);
        }
        state.approval = None;
        state.reply = None;
        state.compacting = false;
        // A preview is never represented as a committed answer.
        state.preview.clear();
        state.preview_limited = false;
        state.thinking.clear();
        if maintenance {
            state.phase = Phase::Maintaining;
        }
    }
}

/// One idle memory pass after a completed run, within a deadline.
async fn idle_pass(
    agent: &Agent<Endpoint>,
    extraction: Option<&builder_config::Profile>,
    store: &mut Store,
    session: &str,
) -> Result<()> {
    let Some(memory) = &agent.memory else {
        return Ok(());
    };
    let idle = builder_app::memory::IdleExtraction::new(
        extraction,
        &agent.profile,
        agent.utility_profile(),
    )?;
    let _ = tokio::time::timeout(
        Duration::from_secs(105),
        memory.idle_pass(&idle, store, session, &agent.workspace),
    )
    .await;
    Ok(())
}

/// Show what the session's use cases had to say as the run's notices.
fn tell(run: &Run, state: &mut builder_app::session::Session) {
    let notices = state.take_notices();
    if notices.is_empty() {
        return;
    }
    let mut snapshot = locked(&run.snapshot);
    for notice in notices {
        push_notice(
            &mut snapshot,
            match notice {
                builder_app::session::Notice::Note(note) => note,
                builder_app::session::Notice::Problem(error) => format!("{error:#}"),
            },
        );
    }
}

fn event_update(run: &Run, event: AgentEvent) {
    let mut state = locked(&run.snapshot);
    if !matches!(
        event,
        AgentEvent::Model(Event::Delta(_) | Event::Reasoning(_) | Event::Usage(_))
            | AgentEvent::CompactionProgress { .. }
            | AgentEvent::Model(Event::PromptProgress { .. } | Event::ToolProgress { .. })
    ) {
        state.transcript_version += 1;
    }
    match event {
        AgentEvent::Model(Event::Usage(usage)) => {
            state.usage = SnapshotUsage {
                prompt_tokens: usage.effective_prompt_tokens(),
                completion_tokens: usage.effective_completion_tokens(),
                cached_tokens: usage.effective_cached_tokens(),
                tok_per_sec: usage
                    .timings
                    .as_ref()
                    .and_then(|timings| timings.predicted_per_second),
            };
        }
        AgentEvent::Model(Event::Delta(text)) => {
            if state.preview.len() + text.len() <= 64 * 1024 {
                state.preview.push_str(&text);
            } else {
                state.preview_limited = true;
            }
        }
        AgentEvent::Model(Event::Reasoning(text)) => {
            if state.thinking.len() + text.len() <= 64 * 1024 {
                state.thinking.push_str(&text);
            }
        }
        AgentEvent::CompactionProgress { fraction, .. } => {
            live_line(
                &mut state,
                "Summarizing older context · ",
                format!("Summarizing older context · {:.0}%", fraction * 100.0),
            );
        }
        AgentEvent::Model(Event::PromptProgress { processed, total }) => {
            live_line(
                &mut state,
                "Reading prompt · ",
                crate::presentation::prompt_progress_line(processed, total),
            );
        }
        AgentEvent::Model(Event::ToolProgress { name, calls, bytes }) => {
            live_line(
                &mut state,
                "Preparing ",
                crate::presentation::tool_progress_line(&name, calls, bytes),
            );
        }
        AgentEvent::Model(
            event @ (Event::Prompt { .. } | Event::Attempt { .. } | Event::Retry { .. }),
        ) => {
            state.preview.clear();
            state.preview_limited = false;
            state.thinking.clear();
            // The terminal says so too: a retry, and a later attempt, are
            // things the person waiting should see.
            let line = match event {
                Event::Retry { delay_ms, reason } => Some(crate::presentation::retry_line(
                    &reason.chars().take(300).collect::<String>(),
                    delay_ms,
                )),
                Event::Attempt { number, maximum } if number > 1 => {
                    Some(crate::presentation::attempt_line(number, maximum))
                }
                _ => None,
            };
            if let Some(line) = line {
                push_notice(&mut state, line);
            }
        }
        event => {
            if matches!(&event, AgentEvent::Compacting { .. }) {
                state.compacting = true;
            } else if matches!(&event, AgentEvent::Compacted { .. }) {
                state.compacting = false;
            }
            let notice = match event {
                AgentEvent::ToolStarted { name, .. } => {
                    state.preview.clear();
                    state.thinking.clear();
                    format!("Running {name}")
                }
                AgentEvent::ToolFinished { name, failed, .. } => format!(
                    "{name}: {}",
                    if failed {
                        "failed or denied"
                    } else {
                        "finished"
                    }
                ),
                AgentEvent::MemoryNotice(text) => text,
                AgentEvent::Model(Event::Activity(activity)) => match activity {
                    Activity::Connected => "Model connected".into(),
                    Activity::Thinking => "Model is thinking".into(),
                    Activity::PreparingTools => "Model is preparing tools".into(),
                },
                AgentEvent::AutoCompact { .. } => "Context is nearing its configured limit".into(),
                AgentEvent::ContextTrimmed {
                    before,
                    after,
                    superseded_reads,
                    folded_outputs,
                } => crate::presentation::context_trimmed_line(
                    before,
                    after,
                    superseded_reads,
                    folded_outputs,
                ),
                AgentEvent::Compacting { .. } => {
                    "Summarizing older context; originals remain saved".into()
                }
                AgentEvent::Compacted { .. } => "Context summary saved".into(),
                AgentEvent::OutputRecovery { .. } => {
                    "Retrying an incomplete response with more output room".into()
                }
                AgentEvent::SummaryRecovery { .. } => "Shortening the context summary".into(),
                AgentEvent::ExplorationRecovery { .. } => {
                    "Recovering from repeated tool failures".into()
                }
                AgentEvent::RepetitionNotice { name, .. } => {
                    format!("Repeated {name} call; checking progress")
                }
                AgentEvent::PhaseRouted {
                    phase,
                    profile,
                    model,
                    same_endpoint,
                    ..
                } => {
                    let kind = builder_app::agent::switch_kind(same_endpoint);
                    format!("Routing [{phase}] → {profile} · {model} ({kind})")
                }
                AgentEvent::WorkflowStageChanged {
                    stage,
                    cycle,
                    max_cycles,
                    detail,
                } => format!("Workflow [{stage} {cycle}/{max_cycles}] · {detail}"),
                // Finished calls only: streamed phases would push every other
                // notice out of the bounded list.
                AgentEvent::SubagentProgress {
                    description,
                    actions,
                    activity: activity @ SubagentActivity::Tool { .. },
                    ..
                } => format!(
                    "Subagent {description} · {actions} actions · {}",
                    crate::presentation::subagent_activity(&activity)
                ),
                AgentEvent::SubagentProgress { .. } => return,
                AgentEvent::SubagentNotice(message) => message,
                AgentEvent::TodosUpdated(list) => {
                    state.todos = Some(list);
                    return;
                }
                // Every model event but activity was taken above; each is
                // named so that a new one has to be placed here or there.
                AgentEvent::Model(
                    Event::Prompt { .. }
                    | Event::Attempt { .. }
                    | Event::Delta(_)
                    | Event::Reasoning(_)
                    | Event::Retry { .. }
                    | Event::PromptProgress { .. }
                    | Event::ToolProgress { .. }
                    | Event::Usage(_),
                )
                | AgentEvent::PromptSize { .. }
                | AgentEvent::CompactionProgress { .. } => return,
            };
            let notice = if notice.len() > 2048 {
                "Activity details exceed the live display limit; inspect saved history".into()
            } else {
                notice
            };
            if state.notices.len() == 32 {
                state.notices.pop_front();
            }
            state.notices.push_back(notice);
        }
    }
}

/// One live line, replaced in place while it goes on rather than flooding the
/// log, and left alone when it would read the same.
fn live_line(state: &mut Snapshot, prefix: &str, line: String) {
    match state.notices.back() {
        Some(last) if last == &line => return,
        Some(last) if last.starts_with(prefix) => {
            state.notices.pop_back();
        }
        _ => {}
    }
    push_notice(state, line);
}

fn push_notice(state: &mut Snapshot, notice: String) {
    if state.notices.len() == 32 {
        state.notices.pop_front();
    }
    state.notices.push_back(notice);
}

/// When a run ends, a chat that was deleted or archived keeps no grants, and a
/// chat without any needs no policy kept for it.
fn settle_grants(shared: &Shared, store: &Store, session: &str) {
    let gone = store.session(session).is_err() || store.chat_archived(session).unwrap_or(false);
    if gone {
        shared.forget_grants(session);
    } else {
        shared.forget_ungranted(session);
    }
}

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

async fn wait_for_approval(
    receive: oneshot::Receiver<ApprovalChoice>,
    cancel: &mut watch::Receiver<bool>,
    timeout: Duration,
) -> ApprovalChoice {
    if *cancel.borrow() {
        return ApprovalChoice::No;
    }
    tokio::select! {
        biased;
        _ = cancelled(cancel) => ApprovalChoice::No,
        _ = tokio::time::sleep(timeout) => ApprovalChoice::No,
        answer = receive => {
            if *cancel.borrow() {
                ApprovalChoice::No
            } else {
                answer.unwrap_or(ApprovalChoice::No)
            }
        }
    }
}

/// Put `action` to the browser. The card offers a session grant only when the
/// policy has one for this action, worded as the policy words it: for shell,
/// the command prefix or exact command `grant` is, and never anything for a
/// command that cannot be prefix-granted; for another tool, every call of it
/// at this risk.
fn prompt_browser(
    run: &Run,
    action: &Action,
    grant: Option<&ShellGrant>,
    cancel: &watch::Receiver<bool>,
) -> ApprovalChoice {
    let description = action.description();
    // Never ask a user to authorize a clipped action.
    if description.len() > 128 * 1024 {
        return ApprovalChoice::No;
    }
    let is_shell = matches!(action, Action::Shell { .. } | Action::ShellBg { .. });
    let offer = if is_shell {
        grant.map(|grant| (grant.label(), ApprovalChoice::Prefix))
    } else {
        Some((
            format!(
                "every `{}` call at {} risk",
                action.tool_name(),
                format!("{:?}", action.risk()).to_lowercase()
            ),
            ApprovalChoice::Always,
        ))
    };
    let id = Uuid::new_v4().to_string();
    let (send, receive) = oneshot::channel();
    {
        let mut state = locked(&run.snapshot);
        state.phase = Phase::AwaitingApproval;
        state.approval = Some(ApprovalRequest {
            id,
            tool: action.tool_name().to_owned(),
            description,
            grant: offer.as_ref().map(|(label, _)| GrantOffer {
                label: label.clone(),
            }),
        });
        state.offered = offer.map(|(_, choice)| choice);
        state.reply = Some(send);
    }
    let choice = match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            let mut cancel = cancel.clone();
            tokio::task::block_in_place(move || {
                handle.block_on(wait_for_approval(receive, &mut cancel, APPROVAL_TIMEOUT))
            })
        }
        _ => {
            let mut cancel = cancel.clone();
            std::thread::scope(|scope| {
                scope
                    .spawn(move || {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_time()
                            .build()
                            .map(|rt| {
                                rt.block_on(wait_for_approval(
                                    receive,
                                    &mut cancel,
                                    APPROVAL_TIMEOUT,
                                ))
                            })
                            .unwrap_or(ApprovalChoice::No)
                    })
                    .join()
                    .unwrap_or(ApprovalChoice::No)
            })
        }
    };
    let mut state = locked(&run.snapshot);
    state.approval = None;
    state.offered = None;
    state.reply = None;
    state.phase = Phase::Running;
    choice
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
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalReply {
    run_id: String,
    approval_id: String,
    allow: bool,
    /// `once` allows this action; `grant` also records the grant the card
    /// offered. Ignored when `allow` is false.
    #[serde(default)]
    scope: ApprovalScope,
}
#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ApprovalScope {
    #[default]
    Once,
    Grant,
}
async fn approval(
    State(shared): State<Arc<Shared>>,
    Json(request): Json<ApprovalReply>,
) -> Response {
    if let Some(response) =
        super::subagents::try_answer_approval(&shared, &request.approval_id, request.allow)
    {
        return response;
    }
    let Some(run) = find_run(&shared, &request.run_id) else {
        return problem(StatusCode::CONFLICT, "This run is no longer current");
    };
    let mut state = locked(&run.snapshot);
    if state.run_id.as_deref() != Some(&request.run_id)
        || state.approval.as_ref().map(|a| a.id.as_str()) != Some(&request.approval_id)
        || state.cancel.as_ref().is_some_and(|cancel| *cancel.borrow())
    {
        return problem(
            StatusCode::CONFLICT,
            "Approval is stale or the run is paused",
        );
    }
    let choice = match (request.allow, request.scope) {
        (false, _) => ApprovalChoice::No,
        (true, ApprovalScope::Once) => ApprovalChoice::Yes,
        (true, ApprovalScope::Grant) => match state.offered {
            Some(offered) => offered,
            None => {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "This action was offered no session grant; allow it once",
                );
            }
        },
    };
    let Some(reply) = state.reply.take() else {
        return problem(StatusCode::CONFLICT, "Approval already answered");
    };
    match reply.send(choice) {
        Ok(()) => Json(json!({"accepted":true})).into_response(),
        Err(_) => problem(StatusCode::CONFLICT, "Approval expired"),
    }
}

fn find_run(shared: &Shared, id: &str) -> Option<Arc<Run>> {
    locked(&shared.registry)
        .runs
        .values()
        .find(|run| locked(&run.snapshot).run_id.as_deref() == Some(id))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::session::SessionLocks;

    fn options_with_approval(approval: ApprovalMode) -> RemoteOptions {
        RemoteOptions {
            home: PathBuf::from("/tmp"),
            config_home: PathBuf::from("/tmp"),
            workspace: PathBuf::from("/tmp"),
            profile: None,
            flags: Default::default(),
            approval,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        }
    }

    #[test]
    fn a_usage_report_reaches_the_snapshot_without_moving_the_transcript() {
        use builder_core::domain::protocol::{Timings, Usage};
        let run = Run {
            snapshot: Mutex::new(Snapshot::default()),
            done: AtomicBool::new(false),
        };
        event_update(
            &run,
            AgentEvent::Model(Event::Usage(Usage {
                prompt_tokens: Some(120),
                completion_tokens: Some(30),
                cached_tokens: Some(100),
                timings: Some(Timings {
                    predicted_per_second: Some(42.5),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        );
        let state = run.snapshot.lock().unwrap();
        let usage = serde_json::to_value(&state.usage).unwrap();
        assert_eq!(
            usage,
            json!({"prompt_tokens":120,"completion_tokens":30,"cached_tokens":100,"tok_per_sec":42.5})
        );
        assert_eq!(state.transcript_version, 0);
    }

    #[tokio::test]
    async fn a_run_that_fails_to_start_leaves_no_policy_behind() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        Config::default().save(home.path()).unwrap();
        let control = crate::remote::RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            ..options_with_approval(ApprovalMode::Ask)
        })
        .unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let id = store
            .create("hi", "local", workspace.path(), "system")
            .unwrap();
        let guard = store.lock(&id).unwrap();
        let config = Config::load(home.path()).unwrap();
        let profile = config.profiles["local"].clone();
        let run = Arc::new(Run {
            snapshot: Mutex::new(Snapshot {
                session: Some(id.clone()),
                ..Default::default()
            }),
            done: AtomicBool::new(false),
        });
        let (_cancel, receiver) = watch::channel(false);
        let (started, ready) = tokio::sync::oneshot::channel();
        // The gate was read for another folder, so the workspace will not open.
        let stack = builder_config::Stack::open(&config, &[], Some("local")).unwrap();
        let state = crate::remote::session::chat_session(
            &control.shared.options,
            &config,
            stack,
            ProfileOverrides::default(),
            &profile,
        );
        let input = RunInput {
            store,
            guard,
            config,
            state,
            profile,
            small: None,
            extraction: None,
            request: serde_json::from_value(json!({
                "request_id": Uuid::new_v4().to_string(),
                "operation": {"action": "message", "prompt": "hi"}
            }))
            .unwrap(),
            workspace: workspace.path().into(),
            trust_gate: builder_config::Gate::read(elsewhere.path(), &[]).unwrap(),
            approval: ApprovalMode::Ask,
            attachments: Default::default(),
        };
        let shared = control.shared.clone();
        let error = drive(shared.clone(), run, input, receiver, started)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("trust gate"), "{error:#}");
        let start_error = ready.await.unwrap().unwrap_err();
        assert!(start_error.contains("trust gate"), "{start_error}");
        assert!(shared.policies.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_report_delivery_is_told_which_refusals_may_clear_up() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let mut embedding = config.profiles["local"].clone();
        embedding.roles = vec![builder_config::ModelRole::Embed];
        config.profiles.insert("embedding".into(), embedding);
        config.save(home.path()).unwrap();
        let control = crate::remote::RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            ..options_with_approval(ApprovalMode::Ask)
        })
        .unwrap();
        let shared = control.shared.clone();
        let mut store = Store::open(home.path()).unwrap();
        let chat = store
            .create("hi", "local", workspace.path(), "system")
            .unwrap();
        let deliver = |id: &str| {
            trigger_background_followup(shared.clone(), id.to_owned(), "Reports".into(), Vec::new())
        };
        let refusal = |response: Response| {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            response
                .extensions()
                .get::<super::super::error::Transient>()
                .is_some()
        };

        // Another process holds the chat, or it is archived: for now.
        let held = store.lock(&chat).unwrap();
        assert!(refusal(deliver(&chat).await), "a held chat");
        drop(held);
        store.archive_chat(&chat, true).unwrap();
        assert!(refusal(deliver(&chat).await), "an archived chat");

        // A chat whose profile cannot chat is refused for good.
        let unrunnable = store
            .create("hi", "embedding", workspace.path(), "system")
            .unwrap();
        assert!(!refusal(deliver(&unrunnable).await), "an unrunnable chat");
    }

    #[tokio::test]
    async fn a_panicking_run_leaves_no_policy_behind_unless_it_holds_a_grant() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let control = crate::remote::RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            ..options_with_approval(ApprovalMode::Ask)
        })
        .unwrap();
        let shared = control.shared.clone();
        let permissions = Config::default().permissions;
        let panicking_run = |session: &str| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _forget = ForgetUngranted {
                    shared: &shared,
                    session,
                };
                panic!("the run panicked");
            }));
        };
        shared.policy("bare", &permissions);
        panicking_run("bare");
        assert!(shared.policies.lock().unwrap().is_empty());
        // A chat that holds a grant keeps its policy, and another chat's
        // entry is left alone.
        let granted = shared.policy("granted", &permissions);
        shared.policy("other", &permissions);
        let action = Action::Shell {
            command: "cargo test".into(),
            timeout_secs: None,
        };
        assert!(
            granted
                .lock()
                .unwrap()
                .authorize_with(ApprovalMode::Ask, &action, |_, _| ApprovalChoice::Prefix)
        );
        panicking_run("granted");
        let mut kept: Vec<_> = shared.policies.lock().unwrap().keys().cloned().collect();
        kept.sort();
        assert_eq!(kept, ["granted", "other"]);
    }

    #[test]
    fn approval_ceiling_allows_same_or_stricter_and_rejects_escalation() {
        let read_only = options_with_approval(ApprovalMode::ReadOnly);
        assert_eq!(run_approval(&read_only, None), Ok(ApprovalMode::ReadOnly));
        assert_eq!(
            run_approval(&read_only, Some("read-only")),
            Ok(ApprovalMode::ReadOnly)
        );
        assert_eq!(
            run_approval(&read_only, Some("ask")),
            Err(ApprovalError::Escalation {
                requested: ApprovalMode::Ask,
                ceiling: ApprovalMode::ReadOnly,
            })
        );
        assert_eq!(
            run_approval(&read_only, Some("trust")),
            Err(ApprovalError::Escalation {
                requested: ApprovalMode::Trust,
                ceiling: ApprovalMode::ReadOnly,
            })
        );
        assert_eq!(
            run_approval(&read_only, Some("auto")),
            Err(ApprovalError::Escalation {
                requested: ApprovalMode::Trust,
                ceiling: ApprovalMode::ReadOnly,
            })
        );

        let ask = options_with_approval(ApprovalMode::Ask);
        assert_eq!(run_approval(&ask, None), Ok(ApprovalMode::Ask));
        assert_eq!(run_approval(&ask, Some("ask")), Ok(ApprovalMode::Ask));
        assert_eq!(
            run_approval(&ask, Some("read-only")),
            Ok(ApprovalMode::ReadOnly)
        );
        assert_eq!(
            run_approval(&ask, Some("trust")),
            Err(ApprovalError::Escalation {
                requested: ApprovalMode::Trust,
                ceiling: ApprovalMode::Ask,
            })
        );
        assert_eq!(
            run_approval(&ask, Some("auto")),
            Err(ApprovalError::Escalation {
                requested: ApprovalMode::Trust,
                ceiling: ApprovalMode::Ask,
            })
        );

        let trust = options_with_approval(ApprovalMode::Trust);
        assert_eq!(run_approval(&trust, None), Ok(ApprovalMode::Trust));
        assert_eq!(run_approval(&trust, Some("trust")), Ok(ApprovalMode::Trust));
        assert_eq!(run_approval(&trust, Some("auto")), Ok(ApprovalMode::Trust));
        assert_eq!(run_approval(&trust, Some("ask")), Ok(ApprovalMode::Ask));
        assert_eq!(
            run_approval(&trust, Some("read-only")),
            Ok(ApprovalMode::ReadOnly)
        );

        assert_eq!(
            run_approval(&ask, Some("superuser")),
            Err(ApprovalError::Unknown(
                builder_core::domain::session::UnknownApprovalMode("superuser".into())
            ))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_prompt_does_not_hold_policy_lock_and_wakes_immediately_on_cancel() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let control = crate::remote::RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            ..options_with_approval(ApprovalMode::Ask)
        })
        .unwrap();
        let shared = control.shared.clone();
        let policy = shared.policy("chat-1", &Config::default().permissions);
        let run = Arc::new(Run {
            snapshot: Mutex::new(Snapshot {
                session: Some("chat-1".into()),
                run_id: Some("run-1".into()),
                ..Default::default()
            }),
            done: AtomicBool::new(false),
        });
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let run_for_prompt = run.clone();
        let prompt_task = tokio::spawn(async move {
            let action = Action::Shell {
                command: "cargo test".into(),
                timeout_secs: None,
            };
            let grant = shell_grant("cargo test");
            prompt_browser(&run_for_prompt, &action, grant.as_ref(), &cancel_rx)
        });
        // Wait until the approval is published on the snapshot.
        for _ in 0..50 {
            if locked(&run.snapshot).approval.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(locked(&run.snapshot).approval.is_some());
        // The policy mutex is NOT held across the wait, so `try_lock` and `end_grants` never stall.
        assert!(policy.try_lock().is_ok());
        shared.end_grants("chat-1");

        let started = std::time::Instant::now();
        let _ = cancel_tx.send(true);
        let choice = prompt_task.await.unwrap();
        assert_eq!(choice, ApprovalChoice::No);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancellation should wake approval wait immediately"
        );
    }

    #[tokio::test]
    async fn begin_validates_submission_preconditions_before_mutating_profile_or_grants() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let mut cloud = config.profiles["local"].clone();
        cloud.base_url = "https://api.example.com/v1".into();
        cloud.model = "cloud-planner".into();
        config.profiles.insert("cloud".into(), cloud);
        config.profiles.get_mut("local").unwrap().routing.planner =
            Some(builder_config::RoleTarget {
                profile: Some("cloud".into()),
                model: None,
            });
        config.save(home.path()).unwrap();

        let control = crate::remote::RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            ..options_with_approval(ApprovalMode::Ask)
        })
        .unwrap();
        let shared = control.shared.clone();
        let mut store = Store::open(home.path()).unwrap();
        let id = store
            .create("hi", "local", workspace.path(), "system")
            .unwrap();
        let gate =
            builder_config::Gate::read(workspace.path(), &config.trusted_workspaces).unwrap();
        let (stack, _) =
            builder_app::bootstrap::startup::open_stack(&config, &gate, Some("local")).unwrap();
        let profile = config.profiles["local"].clone();
        let mut state = crate::remote::session::chat_session(
            &shared.options,
            &config,
            stack,
            ProfileOverrides::default(),
            &profile,
        );
        let ws = Workspace::open(
            workspace.path(),
            &gate,
            home.path(),
            builder_tools::WorkspacePolicy::of(&config),
        )
        .unwrap();
        let (mut agent, _) =
            open_agent(&shared, &config, ws, profile, None, &id, ApprovalMode::Ask).unwrap();
        let policy = shared.policy(&id, &config.permissions);
        let action = Action::Shell {
            command: "cargo test".into(),
            timeout_secs: None,
        };
        assert!(
            policy
                .lock()
                .unwrap()
                .authorize_with(ApprovalMode::Ask, &action, |_, _| ApprovalChoice::Prefix)
        );
        let run = Run {
            snapshot: Mutex::new(Snapshot {
                session: Some(id.clone()),
                ..Default::default()
            }),
            done: AtomicBool::new(false),
        };
        let bad_request: RunRequest = serde_json::from_value(json!({
            "request_id": Uuid::new_v4().to_string(),
            "session": id,
            "plan_mode": true,
            "operation": {"action": "message", "prompt": "   "}
        }))
        .unwrap();
        let err = begin(
            &run,
            &mut state,
            &mut agent,
            &mut store,
            &policy,
            &bad_request,
            &Default::default(),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("empty"), "{err:#}");
        // Session grants and active profile remain untouched on rejected submission.
        assert!(policy.lock().unwrap().session_summary().is_some());
        assert_eq!(agent.profile.model, config.profiles["local"].model);
        assert!(!state.router.plan_mode());
    }
}
