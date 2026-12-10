use super::{
    ApprovalRequest, FinishRun, MAX_RETAINED_CHATS, MAX_RUNS, Phase, RemoteOptions, Run, Shared,
    Snapshot,
    auth::{failure, problem},
    catalog::{chat_folder, scoped_session},
};
use crate::{
    agent::{Agent, AgentEvent, ApprovalMode, SubagentActivity},
    memory::MemoryRuntime,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_core::{
    config::{Config, ProfileOverrides},
    store::{SessionGuard, Store},
};
use builder_provider::{Activity, Endpoint, Event};
use builder_tools::{Action, Workspace};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;
use uuid::Uuid;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/run", post(start))
        .route("/api/pause", post(pause))
        .route("/api/approval", post(approval))
}

async fn status(State(shared): State<Arc<Shared>>) -> Response {
    let registry = shared.registry.lock().unwrap();
    let states: Vec<Value> = registry
        .order
        .iter()
        .filter_map(|id| registry.runs.get(id))
        .map(|run| serde_json::to_value(&*run.snapshot.lock().unwrap()).unwrap())
        .collect();
    let latest = states
        .last()
        .cloned()
        .unwrap_or_else(|| json!(Snapshot::default()));
    Json(json!({
        "workspace": shared.options.workspace,
        "root": shared.options.workspace,
        "approval_mode": approval_name(shared.options.approval),
        "approval_ceiling": approval_name(shared.options.approval),
        "approval_locked": shared.options.approval == ApprovalMode::ReadOnly,
        "state": latest,
        "states": states,
        "max_concurrent_runs": MAX_RUNS
    }))
    .into_response()
}
fn approval_name(mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::Ask => "ask",
        ApprovalMode::ReadOnly => "read-only",
        ApprovalMode::Trust => "trust",
    }
}
fn approval_rank(mode: ApprovalMode) -> u8 {
    match mode {
        ApprovalMode::ReadOnly => 0,
        ApprovalMode::Ask => 1,
        ApprovalMode::Trust => 2,
    }
}
#[derive(Debug, PartialEq, Eq)]
enum ApprovalError {
    Unknown(String),
    Escalation {
        requested: ApprovalMode,
        ceiling: ApprovalMode,
    },
}
impl ApprovalError {
    fn into_response(self) -> Response {
        match self {
            Self::Unknown(other) => problem(
                StatusCode::BAD_REQUEST,
                &format!("Unknown approval mode {other:?}; use ask, read-only, or trust"),
            ),
            Self::Escalation { requested, ceiling } => problem(
                StatusCode::FORBIDDEN,
                &format!(
                    "Requested approval mode '{}' exceeds the host's configured '--approval {}' ceiling",
                    approval_name(requested),
                    approval_name(ceiling)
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
        Some("ask") => ApprovalMode::Ask,
        Some("read-only") => ApprovalMode::ReadOnly,
        Some("trust" | "auto") => ApprovalMode::Trust,
        Some(other) => return Err(ApprovalError::Unknown(other.to_owned())),
    };
    if approval_rank(mode) > approval_rank(options.approval) {
        return Err(ApprovalError::Escalation {
            requested: mode,
            ceiling: options.approval,
        });
    }
    Ok(mode)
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
}

async fn start(State(shared): State<Arc<Shared>>, Json(request): Json<RunRequest>) -> Response {
    if Uuid::parse_str(&request.request_id).is_err() {
        return problem(StatusCode::BAD_REQUEST, "request_id must be a UUID");
    }
    if let RunAction::Message { prompt } = &request.operation
        && (prompt.trim().is_empty() || prompt.len() > 64 * 1024)
    {
        return problem(StatusCode::BAD_REQUEST, "Prompt must contain 1–65536 bytes");
    }
    let attachments = match super::files::load_attachments(
        &shared,
        matches!(request.operation, RunAction::Message { .. }),
        request.session.as_deref(),
        request.workspace.as_deref(),
        &request.attachments,
    )
    .await
    {
        Ok(attachments) => attachments,
        Err(response) => return response,
    };
    // Serialize only admission/storage preparation. Model runs remain independent.
    let gate = match shared.starts.clone().acquire_owned().await {
        Ok(gate) => gate,
        Err(_) => return problem(StatusCode::SERVICE_UNAVAILABLE, "Host is stopping"),
    };
    if shared.closing.load(Ordering::Acquire) {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "Host is stopping");
    }
    {
        let registry = shared.registry.lock().unwrap();
        if registry.requests.contains(&request.request_id) || registry.requests.len() >= 4096 {
            return problem(
                StatusCode::CONFLICT,
                "Request already accepted or request limit reached; inspect status",
            );
        }
    }
    if let Some(id) = &request.session {
        let current = shared.registry.lock().unwrap().runs.get(id).cloned();
        if let Some(run) = current {
            let maintaining = run.snapshot.lock().unwrap().phase == Phase::Maintaining;
            if maintaining && let Some(cancel) = &run.snapshot.lock().unwrap().cancel {
                let _ = cancel.send(true);
            }
            if !matches!(
                run.snapshot.lock().unwrap().phase,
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
                return problem(
                    StatusCode::CONFLICT,
                    "This chat is running; pause it before sending a follow-up",
                );
            }
        }
    }
    let approval = match run_approval(&shared.options, request.approval.as_deref()) {
        Ok(approval) => approval,
        Err(error) => return error.into_response(),
    };
    let permit = match shared.worker.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return problem(
                StatusCode::CONFLICT,
                "Four chats are running; pause one or wait for completion",
            );
        }
    };
    let worker_shared = shared.clone();
    let prepared = tokio::task::spawn_blocking(move || -> Result<_> {
        let options = &worker_shared.options;
        let mut store = Store::open(&options.home)?;
        let config = Config::load(&options.config_home)?;
        let existing = request
            .session
            .as_deref()
            .map(|id| scoped_session(&store, options, id))
            .transpose()?;
        if let Some(session) = &existing {
            ensure!(
                !store.chat_archived(&session.id)?,
                "Restore this archived chat before continuing"
            );
        }
        if let (Some(fixed), Some(selected)) = (&options.profile, &request.profile) {
            ensure!(fixed == selected, "The host fixes the endpoint profile");
        }
        // A saved chat is pinned to the folder it was created in; a new chat
        // resolves its folder from the request (the host root when omitted).
        let workspace = match &existing {
            Some(session) => {
                if request.workspace.is_some() {
                    ensure!(
                        chat_folder(options, request.workspace.as_deref())? == session.workspace,
                        "A saved chat keeps its folder"
                    );
                }
                session.workspace.clone()
            }
            None => chat_folder(options, request.workspace.as_deref())?,
        };
        // Read once here; the run's workspace is opened from the same bytes.
        let trust_gate = builder_core::config::Gate::read(&workspace, &config.trusted_workspaces)?;
        let (stack, _) = crate::startup::open_stack(
            &config,
            &trust_gate,
            options
                .profile
                .as_deref()
                .or(request.profile.as_deref())
                .or_else(|| existing.as_ref().map(|s| s.profile.as_str())),
        )?;
        let name = stack.name().to_owned();
        let resolved = stack.resolve(
            ProfileOverrides::default(),
            &options.flags_for(&config, &name)?,
        )?;
        stack.config().check_run(stack.name(), &resolved.profile)?;
        // The router proposes only moves the session could start on, as every
        // other run does (the user's config, with the flags this chat has).
        let admission = stack.admission(
            config.clone(),
            builder_core::config::SessionInputs::fixed(
                &ProfileOverrides::default(),
                &options.flags_for(&config, &name)?,
            ),
        );
        let profile = resolved.profile;
        ensure!(profile.supports_chat(), "Select a chat profile");
        let small = profile.resolve_small(&name, &config.profiles)?;
        // The project's tightenings are part of the config this run reads.
        let config = stack.config().clone();
        let session = if let Some(session) = existing {
            session.id
        } else {
            let RunAction::Message { prompt } = &request.operation else {
                anyhow::bail!("Retry requires a saved session");
            };
            let system =
                crate::startup::system_prompt(&stack, &workspace, &options.config_home, None);
            store.create(prompt, &name, &workspace, &system)?
        };
        let guard = store.lock(&session)?;
        Ok((
            store,
            guard,
            config,
            (name, profile, small, admission),
            session,
            request,
            workspace,
            trust_gate,
            permit,
            gate,
        ))
    })
    .await;
    let (
        store,
        guard,
        config,
        (name, profile, small, admission),
        session,
        request,
        workspace,
        trust_gate,
        permit,
        gate,
    ) = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => return failure(error),
        Err(_) => {
            return problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not prepare session",
            );
        }
    };
    let run_id = request.request_id.clone();
    let operation = operation_name(&request.operation);
    let (cancel, receiver) = watch::channel(false);
    if shared.closing.load(Ordering::Acquire) {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "Host is stopping");
    }
    let run = Arc::new(Run {
        snapshot: Mutex::new(Snapshot {
            phase: Phase::Running,
            approval_mode: Some(approval_name(approval)),
            operation: Some(operation),
            compacting: false,
            run_id: Some(run_id.clone()),
            session: Some(session.clone()),
            cancel: Some(cancel),
            ..Default::default()
        }),
        done: AtomicBool::new(false),
    });
    {
        let mut registry = shared.registry.lock().unwrap();
        registry.requests.insert(run_id.clone());
        registry.order.retain(|id| id != &session);
        if registry.runs.len() >= MAX_RETAINED_CHATS
            && !registry.runs.contains_key(&session)
            && let Some(index) = registry
                .order
                .iter()
                .position(|id| registry.runs[id].done.load(Ordering::Acquire))
        {
            let old = registry.order.remove(index).unwrap();
            registry.runs.remove(&old);
        }
        registry.order.push_back(session.clone());
        registry.runs.insert(session.clone(), run.clone());
    }
    drop(gate);
    let worker_shared = shared.clone();
    let worker_run = run.clone();
    let (started, ready) = tokio::sync::oneshot::channel();
    let spawn = std::thread::Builder::new()
        .name("builder-remote".into())
        .spawn(move || {
            let finish = FinishRun(worker_run.clone());
            let _permit = permit;
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    let result = runtime.block_on(drive(
                        worker_shared.clone(),
                        worker_run.clone(),
                        RunInput {
                            store,
                            guard,
                            config,
                            profile_name: name,
                            profile,
                            small,
                            admission,
                            request,
                            workspace,
                            trust_gate,
                            approval,
                            attachments,
                        },
                        receiver,
                        started,
                    ));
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
                let mut state = worker_run.snapshot.lock().unwrap();
                state.phase = Phase::Failed;
                state.error = Some(format!("{error:#}"));
                state.approval = None;
                state.reply = None;
            }
        });
    if let Err(error) = spawn {
        run.done.store(true, Ordering::Release);
        let mut state = run.snapshot.lock().unwrap();
        state.phase = Phase::Failed;
        state.error = Some("Could not start host worker".into());
        return failure(error.into());
    }
    match ready.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error":error,"run_id":run_id,"session":session})),
            )
                .into_response();
        }
        Err(_) => {
            return problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Host failed to start; inspect status before resubmitting",
            );
        }
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({"run_id":run_id,"session":session})),
    )
        .into_response()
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
    profile_name: String,
    profile: builder_core::config::Profile,
    /// Where the agent's utility calls go (`routing.small`).
    small: Option<builder_core::config::Profile>,
    /// What the router may move the run to ([`builder_core::config::Stack::admission`]).
    admission: builder_core::config::Admission,
    request: RunRequest,
    workspace: PathBuf,
    /// The workspace's gated files as read when the run was prepared.
    trust_gate: builder_core::config::Gate,
    approval: ApprovalMode,
    attachments: super::files::Attachments,
}

async fn drive(
    shared: Arc<Shared>,
    run: Arc<Run>,
    input: RunInput,
    mut cancel: watch::Receiver<bool>,
    started: tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
) -> Result<()> {
    let RunInput {
        mut store,
        guard,
        config,
        profile_name,
        profile,
        small,
        admission,
        request,
        workspace,
        trust_gate,
        approval,
        attachments,
    } = input;
    let session = run.snapshot.lock().unwrap().session.clone().unwrap();
    if profile.tools && profile.pipeline.todos {
        run.snapshot.lock().unwrap().todos = store.todos(&session)?;
    }
    let mut agent = Agent::new(
        Endpoint::new(profile.clone())?,
        profile,
        Workspace::open(
            &workspace,
            &trust_gate,
            &shared.options.config_home,
            builder_tools::WorkspacePolicy::of(&config),
        )?,
        session.clone(),
        approval,
        shared.options.max_rounds,
    )
    .with_memory(MemoryRuntime::from_config(&config)?);
    agent.route_utility_to(small)?;
    // What this run ignored or could not load shows in its status.
    run.snapshot
        .lock()
        .unwrap()
        .notices
        .extend(agent.workspace.notices());
    let mut router = crate::agent::MacroPhaseRouter::new(
        profile_name,
        agent.profile.clone(),
        config.profiles.clone(),
    )
    .with_admission(admission);
    // The browser's context meter shows the fitted window through the
    // compaction events, so no separate notice is needed here.
    if let RunAction::Message { prompt } = &request.operation
        && let Err(error) =
            agent.submit_with_context(&mut store, prompt, attachments.context().as_deref())
    {
        let _ = started.send(Err(format!("{error:#}")));
        return Err(error);
    }
    // The caller receives 202 only after the submitted user message is durable.
    let _ = started.send(Ok(()));
    let mut emit = |event| event_update(&run, event);
    let approval_cancel = cancel.clone();
    let mut approve = |approval: &crate::agent::Approval<'_>| ask(&run, approval, &approval_cancel);
    let result = tokio::select! {
        biased;
        _ = cancelled(&mut cancel) => None,
        result = tokio::time::timeout(Duration::from_secs(3600), async {
            if matches!(request.operation, RunAction::Compact) { agent.compact(&mut store, &mut emit).await.map(|_| ()) }
            else {
                let router = router.is_active().then_some(&mut router);
                agent.run_with_options(&mut store, &mut emit, &mut approve, crate::agent::RunOptions { router }).await
            }
        }) => Some(result.context("Run exceeded its one-hour deadline; inspect before retrying").and_then(|r| r)),
    };
    store.interrupt_attempts(&session)?;
    let task_outcome =
        if matches!(result, Some(Ok(()))) && !matches!(request.operation, RunAction::Compact) {
            Some(crate::completion::assess(
                &store,
                &session,
                &agent.workspace,
                &agent.profile.pipeline,
            )?)
        } else {
            None
        };
    let (phase, error) = match &result {
        None => (Phase::Paused, None),
        Some(Ok(())) if task_outcome.is_some_and(|outcome| outcome.requires_attention()) => (
            Phase::Failed,
            Some(format!(
                "Task outcome: {:?}. Inspect the saved evidence before retrying.",
                task_outcome.unwrap()
            )),
        ),
        Some(Ok(())) => (Phase::Complete, None),
        Some(Err(error)) => (Phase::Failed, Some(format!("{error:#}"))),
    };
    let maintenance = phase == Phase::Complete && agent.memory.is_some();
    {
        let mut state = run.snapshot.lock().unwrap();
        state.task_outcome = task_outcome;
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
    if maintenance && let Some(memory) = &agent.memory {
        let (extraction_profile, separate_endpoint) = crate::memory::resolve_extraction_profile(
            &config,
            &agent.profile,
            agent.utility_profile(),
        )?;
        let extraction_profile = extraction_profile.clone();
        let extraction_provider = MemoryRuntime::extraction_provider(&extraction_profile)?;
        tokio::select! {
            biased;
            _ = cancelled(&mut cancel) => {},
            _ = tokio::time::timeout(Duration::from_secs(105), async {
                let guard = crate::memory::check_idle_extraction_guard(
                    &extraction_provider,
                    &extraction_profile,
                    separate_endpoint,
                )
                .await;
                if guard.should_extract() {
                    let _ = memory
                        .maintain(
                            &extraction_provider,
                            &mut store,
                            &session,
                            &agent.workspace,
                            &extraction_profile,
                        )
                        .await;
                } else {
                    let _ = memory.maintain_deterministic(&mut store, &agent.workspace).await;
                }
            }) => {},
        }
    }
    // A terminal phase tells the browser the chat can be managed or continued,
    // so release the chat before publishing it: close the journal, drop the
    // session lock, then mark the run done. Publishing first left a window in
    // which `manage_chat` and `start` saw a finished phase but still found the
    // chat running; on Windows, closing the database kept that window open
    // long enough for both to reject the request.
    drop(store);
    drop(guard);
    run.done.store(true, Ordering::Release);
    let mut state = run.snapshot.lock().unwrap();
    state.phase = phase;
    state.error = error;
    Ok(())
}

fn event_update(run: &Run, event: AgentEvent) {
    let mut state = run.snapshot.lock().unwrap();
    if !matches!(
        event,
        AgentEvent::Model(Event::Delta(_) | Event::Reasoning(_))
            | AgentEvent::CompactionProgress { .. }
    ) {
        state.transcript_version += 1;
    }
    match event {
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
            // One live line, replaced in place rather than flooding the log.
            const PREFIX: &str = "Summarizing older context · ";
            if state
                .notices
                .back()
                .is_some_and(|notice| notice.starts_with(PREFIX))
            {
                state.notices.pop_back();
            } else if state.notices.len() == 32 {
                state.notices.pop_front();
            }
            state
                .notices
                .push_back(format!("{PREFIX}{:.0}%", fraction * 100.0));
        }
        AgentEvent::Model(Event::Prompt { .. } | Event::Attempt { .. } | Event::Retry { .. }) => {
            state.preview.clear();
            state.preview_limited = false;
            state.thinking.clear();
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
                AgentEvent::ProgressNudge {
                    calls,
                    step,
                    repeated_reads,
                    planning,
                } => crate::presentation::nudge_line(calls, step, repeated_reads, planning),
                AgentEvent::EditFocus { calls, step, reads } => {
                    crate::presentation::edit_focus_line(calls, step, reads)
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
                    let kind = crate::agent::switch_kind(same_endpoint);
                    format!("Macro-phase [{phase}] → {profile} · {model} ({kind})")
                }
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
                AgentEvent::TodosUpdated(list) => {
                    state.todos = Some(list);
                    return;
                }
                AgentEvent::Model(_)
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

fn ask(run: &Run, action: &Action, cancel: &watch::Receiver<bool>) -> bool {
    let description = action.description();
    // Never ask a user to authorize a clipped action.
    if description.len() > 128 * 1024 {
        return false;
    }
    let id = Uuid::new_v4().to_string();
    let (send, receive) = mpsc::sync_channel(1);
    {
        let mut state = run.snapshot.lock().unwrap();
        state.phase = Phase::AwaitingApproval;
        state.approval = Some(ApprovalRequest { id, description });
        state.reply = Some(send);
    }
    let deadline = Instant::now() + Duration::from_secs(120);
    let allowed = loop {
        if *cancel.borrow() || Instant::now() >= deadline {
            break false;
        }
        match receive.recv_timeout(Duration::from_millis(100)) {
            Ok(allowed) => break allowed && !*cancel.borrow(),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break false,
        }
    };
    let mut state = run.snapshot.lock().unwrap();
    state.approval = None;
    state.reply = None;
    state.phase = Phase::Running;
    allowed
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
    let state = run.snapshot.lock().unwrap();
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
}
async fn approval(
    State(shared): State<Arc<Shared>>,
    Json(request): Json<ApprovalReply>,
) -> Response {
    let Some(run) = find_run(&shared, &request.run_id) else {
        return problem(StatusCode::CONFLICT, "This run is no longer current");
    };
    let mut state = run.snapshot.lock().unwrap();
    if state.run_id.as_deref() != Some(&request.run_id)
        || state.approval.as_ref().map(|a| a.id.as_str()) != Some(&request.approval_id)
        || state.cancel.as_ref().is_some_and(|cancel| *cancel.borrow())
    {
        return problem(
            StatusCode::CONFLICT,
            "Approval is stale or the run is paused",
        );
    }
    let Some(reply) = state.reply.take() else {
        return problem(StatusCode::CONFLICT, "Approval already answered");
    };
    match reply.try_send(request.allow) {
        Ok(()) => Json(json!({"accepted":true})).into_response(),
        Err(_) => problem(StatusCode::CONFLICT, "Approval expired"),
    }
}

fn find_run(shared: &Shared, id: &str) -> Option<Arc<Run>> {
    shared
        .registry
        .lock()
        .unwrap()
        .runs
        .values()
        .find(|run| run.snapshot.lock().unwrap().run_id.as_deref() == Some(id))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options_with_approval(approval: ApprovalMode) -> RemoteOptions {
        RemoteOptions {
            home: PathBuf::from("/tmp"),
            config_home: PathBuf::from("/tmp"),
            workspace: PathBuf::from("/tmp"),
            profile: None,
            overrides: builder_core::config::ProfileOverrides::default(),
            approval,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
            started_on: None,
        }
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
            Err(ApprovalError::Unknown("superuser".into()))
        );
    }
}
