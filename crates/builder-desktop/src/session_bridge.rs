//! Direct `builder_app::session::Session` actor bridge for the native desktop UI.
//!
//! A dedicated actor owns the `!Sync` `Store`, `SessionGuard`, `Session`, and
//! `Agent<Endpoint>` sequentially over an `mpsc` command channel, while pending
//! tool approvals live in an external `Arc<Mutex<HashMap<...>>>` so
//! `respond_approval` never deadlocks while `Agent::run_with_options` awaits a
//! decision.

use anyhow::{Context, Result, anyhow, bail, ensure};
use builder_app::agent::{
    Agent, AgentEvent, Approval, ApprovalMode, EndpointSlotSummary, RunOptions, SubagentManager,
    SubagentSnapshot,
    permissions::{ApprovalChoice, PolicyDecision, shell_grant},
};
use builder_app::bootstrap::startup::{open_stack, resumed_overrides, system_prompt};
use builder_app::session::Session;
use builder_config::{Config, Gate, ProfileOverrides, TypedFlags};
use builder_core::domain::{
    execution::ExecutionRepository,
    image::ImageRef,
    protocol::{Message, Role},
    session::{
        ChatListRepository, JournalRepository, SessionLocks, SessionRepository,
        SessionStateRepository,
    },
    subagent::{SubagentRecord, SubagentRepository, SubagentStatus},
};
use builder_provider::{Endpoint, Event as ProviderEvent};
use builder_remote_protocol::PROTOCOL_VERSION;
use builder_store::{SessionGuard, Store};
use builder_tools::{Action, Workspace, WorkspacePolicy};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot, watch},
};
use uuid::Uuid;

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

pub trait DesktopEventSink: Send + Sync + 'static {
    fn emit(&self, event: DesktopEvent);
}

pub struct ChannelEventSink {
    tx: mpsc::UnboundedSender<DesktopEvent>,
}

impl ChannelEventSink {
    pub fn new(tx: mpsc::UnboundedSender<DesktopEvent>) -> Self {
        Self { tx }
    }
}

impl DesktopEventSink for ChannelEventSink {
    fn emit(&self, event: DesktopEvent) {
        let _ = self.tx.send(event);
    }
}

pub struct NoopEventSink;

impl DesktopEventSink for NoopEventSink {
    fn emit(&self, _event: DesktopEvent) {}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub profile: String,
    pub workspace: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptItem {
    pub seq: i64,
    pub role: String,
    pub text: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveAgentView {
    pub call_id: String,
    pub session_id: String,
    pub parent_id: String,
    pub description: String,
    pub model: String,
    pub status: String,
    pub activity: String,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    pub wait_elapsed_ms: u64,
    pub slot_in_use: Option<usize>,
    pub slot_limit: Option<usize>,
    pub queue_position: Option<usize>,
    pub summary: Option<String>,
    pub error: Option<String>,
}

pub fn map_agent_status(status: SubagentStatus) -> &'static str {
    match status {
        SubagentStatus::Running => "working",
        SubagentStatus::WaitingForSlot => "waiting_for_slot",
        SubagentStatus::WaitingApproval => "needs_approval",
        SubagentStatus::Completed => "done",
        SubagentStatus::Failed => "failed",
        SubagentStatus::Stopped => "cancelled",
    }
}

impl ActiveAgentView {
    pub fn from_snapshot(snap: &SubagentSnapshot) -> Self {
        Self {
            call_id: snap.call_id.clone(),
            session_id: snap.session_id.clone(),
            parent_id: snap.parent_id.clone(),
            description: snap.description.clone(),
            model: snap.model.clone(),
            status: map_agent_status(snap.status).to_owned(),
            activity: snap.activity.clone(),
            total_tokens: snap.total_tokens,
            elapsed_ms: snap.elapsed_ms,
            wait_elapsed_ms: snap.wait_elapsed_ms,
            slot_in_use: snap.slot_in_use,
            slot_limit: snap.slot_limit,
            queue_position: snap.queue_position,
            summary: snap.summary.clone(),
            error: snap.error.clone(),
        }
    }

    pub fn from_record(rec: &SubagentRecord) -> Self {
        let activity = match rec.status {
            SubagentStatus::WaitingForSlot => "waiting for slot",
            SubagentStatus::Running => "working",
            SubagentStatus::WaitingApproval => "waiting for approval",
            SubagentStatus::Completed => "done",
            SubagentStatus::Failed => "failed",
            SubagentStatus::Stopped => "cancelled",
        }
        .to_owned();
        Self {
            call_id: rec.call_id.clone(),
            session_id: rec.session_id.clone(),
            parent_id: rec.parent_id.clone(),
            description: rec.description.clone(),
            model: rec.model.clone(),
            status: map_agent_status(rec.status).to_owned(),
            activity,
            total_tokens: rec.total_tokens,
            elapsed_ms: rec.elapsed_ms,
            wait_elapsed_ms: 0,
            slot_in_use: None,
            slot_limit: None,
            queue_position: None,
            summary: rec.summary.clone(),
            error: rec.error.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveAgentsState {
    pub session_id: Option<String>,
    pub agents: Vec<ActiveAgentView>,
    pub slot_summary: Vec<EndpointSlotSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopSubagentResult {
    pub stopped: bool,
    pub session_id: Option<String>,
    pub agents: Vec<ActiveAgentView>,
    pub slot_summary: Vec<EndpointSlotSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentTranscriptDetail {
    pub agent: ActiveAgentView,
    pub messages: Vec<TranscriptItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    pub workspace: Option<String>,
    pub session_id: Option<String>,
    pub session_title: Option<String>,
    pub profile: String,
    pub model: String,
    pub approval_mode: ApprovalMode,
    pub trusted: bool,
    pub running: bool,
    pub pending_approval_count: usize,
    pub sessions: Vec<SessionSummary>,
    pub messages: Vec<TranscriptItem>,
    pub notices: Vec<String>,
    #[serde(default)]
    pub active_agents: Vec<ActiveAgentView>,
    #[serde(default)]
    pub slot_summary: Vec<EndpointSlotSummary>,
}

impl Default for WorkspaceSnapshot {
    fn default() -> Self {
        Self {
            workspace: None,
            session_id: None,
            session_title: None,
            profile: "local".into(),
            model: String::new(),
            approval_mode: ApprovalMode::Ask,
            trusted: false,
            running: false,
            pending_approval_count: 0,
            sessions: Vec::new(),
            messages: Vec::new(),
            notices: Vec::new(),
            active_agents: Vec::new(),
            slot_summary: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayStatus {
    pub protocol_version: u16,
    pub paired: bool,
    pub gateway_url: Option<String>,
    pub device_name: Option<String>,
    pub paired_devices_count: usize,
    pub pending_approvals: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Once,
    Always,
    Prefix,
    Deny,
}

impl From<ApprovalDecision> for ApprovalChoice {
    fn from(value: ApprovalDecision) -> Self {
        match value {
            ApprovalDecision::Once => Self::Yes,
            ApprovalDecision::Always => Self::Always,
            ApprovalDecision::Prefix => Self::Prefix,
            ApprovalDecision::Deny => Self::No,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenSessionRequest {
    pub workspace: PathBuf,
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub session_id: Option<String>,
    pub title: Option<String>,
    pub profile: Option<String>,
    pub approval: ApprovalMode,
    pub max_rounds: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DesktopEvent {
    SessionOpened {
        session_id: String,
        title: String,
        workspace: String,
        profile: String,
        model: String,
        approval_mode: ApprovalMode,
        trusted: bool,
        notices: Vec<String>,
    },
    SessionClosed {
        session_id: String,
    },
    TurnStarted {
        session_id: String,
        prompt: String,
    },
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolStarted {
        name: String,
        detail: String,
    },
    ToolFinished {
        name: String,
        detail: String,
        note: Option<String>,
        failed: bool,
    },
    PhaseRouted {
        phase: String,
        profile: String,
        model: String,
    },
    TodosUpdated {
        summary: String,
    },
    ApprovalRequested {
        approval_id: String,
        session_id: String,
        tool: String,
        description: String,
        grant_label: Option<String>,
        can_always: bool,
        can_prefix: bool,
    },
    ApprovalResolved {
        approval_id: String,
        decision: ApprovalDecision,
    },
    TurnFinished {
        session_id: String,
        summary: String,
        snapshot: WorkspaceSnapshot,
    },
    TurnFailed {
        session_id: String,
        error: String,
    },
    AgentsUpdated {
        session_id: String,
        agents: Vec<ActiveAgentView>,
        slot_summary: Vec<EndpointSlotSummary>,
    },
    Notice {
        message: String,
    },
}

type PendingApprovals = Arc<Mutex<HashMap<String, oneshot::Sender<ApprovalChoice>>>>;

enum HostCommand {
    OpenSession {
        req: OpenSessionRequest,
        reply: oneshot::Sender<Result<WorkspaceSnapshot>>,
    },
    SendPrompt {
        prompt: String,
        images: Vec<ImageRef>,
        reply: oneshot::Sender<Result<WorkspaceSnapshot>>,
    },
    GetSnapshot {
        home: PathBuf,
        config_home: PathBuf,
        workspace: Option<PathBuf>,
        reply: oneshot::Sender<Result<WorkspaceSnapshot>>,
    },
    GetActiveAgents {
        reply: oneshot::Sender<Result<ActiveAgentsState>>,
    },
    InspectSubagent {
        session_id: String,
        reply: oneshot::Sender<Result<SubagentTranscriptDetail>>,
    },
    CloseSession {
        reply: oneshot::Sender<Result<()>>,
    },
}

struct ActiveSession {
    session_id: String,
    title: String,
    store: Store,
    _guard: SessionGuard,
    session: Session,
    agent: Agent<Endpoint>,
    trusted: bool,
    notices: Vec<String>,
}

/// Non-blocking desktop session host owning `Store`, `Session`, `Agent`, and
/// `SessionGuard` inside a dedicated actor task.
pub struct DesktopSessionHost {
    cmd_tx: mpsc::UnboundedSender<HostCommand>,
    pending_approvals: PendingApprovals,
    subagents: Arc<SubagentManager>,
    active_session: Arc<Mutex<Option<(String, PathBuf)>>>,
    cancel_tx: watch::Sender<bool>,
    sink: Arc<dyn DesktopEventSink>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl DesktopSessionHost {
    pub fn spawn(sink: Arc<dyn DesktopEventSink>) -> Self {
        Self::spawn_with_subagents(sink, SubagentManager::new(true))
    }

    pub fn spawn_with_subagents(
        sink: Arc<dyn DesktopEventSink>,
        subagents: Arc<SubagentManager>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<HostCommand>();
        let pending_approvals: PendingApprovals = Arc::new(Mutex::new(HashMap::new()));
        let active_session: Arc<Mutex<Option<(String, PathBuf)>>> = Arc::new(Mutex::new(None));
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let actor_approvals = Arc::clone(&pending_approvals);
        let actor_subagents = Arc::clone(&subagents);
        let actor_active_session = Arc::clone(&active_session);
        let actor_sink = Arc::clone(&sink);
        let actor_cancel_tx = cancel_tx.clone();
        let handle = std::thread::Builder::new()
            .name("builder-desktop-session".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("failed to build desktop session runtime");
                runtime.block_on(run_actor(
                    cmd_rx,
                    actor_approvals,
                    actor_subagents,
                    actor_active_session,
                    actor_cancel_tx,
                    cancel_rx,
                    actor_sink,
                ));
                runtime.shutdown_background();
            })
            .expect("failed to spawn desktop session actor thread");

        Self {
            cmd_tx,
            pending_approvals,
            subagents,
            active_session,
            cancel_tx,
            sink,
            thread: Mutex::new(Some(handle)),
        }
    }

    pub fn subagents(&self) -> Arc<SubagentManager> {
        Arc::clone(&self.subagents)
    }

    pub async fn get_active_agents(&self) -> Result<ActiveAgentsState> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(HostCommand::GetActiveAgents { reply: reply_tx })
            .is_ok()
            && let Ok(Ok(res)) = tokio::time::timeout(Duration::from_millis(60), reply_rx).await
        {
            return res;
        }
        let active = self
            .active_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let session_id = active.as_ref().map(|(id, _)| id.clone());
        let (agents, slot_summary) =
            collect_merged_agents(&self.subagents, None, session_id.as_deref());
        Ok(ActiveAgentsState {
            session_id,
            agents,
            slot_summary,
        })
    }

    pub async fn stop_subagent(&self, subagent_id: &str) -> Result<StopSubagentResult> {
        let trimmed = subagent_id.trim();
        ensure!(!trimmed.is_empty(), "Subagent ID cannot be empty");
        let active = self
            .active_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some((parent_id, _)) = active else {
            bail!("No active session; open a workspace session first");
        };
        let stopped = self.subagents.stop(&parent_id, trimmed);
        let (agents, slot_summary) = collect_merged_agents(&self.subagents, None, Some(&parent_id));
        self.sink.emit(DesktopEvent::AgentsUpdated {
            session_id: parent_id.clone(),
            agents: agents.clone(),
            slot_summary: slot_summary.clone(),
        });
        Ok(StopSubagentResult {
            stopped,
            session_id: Some(parent_id),
            agents,
            slot_summary,
        })
    }

    pub async fn inspect_subagent(&self, session_id: &str) -> Result<SubagentTranscriptDetail> {
        let trimmed = session_id.trim();
        ensure!(!trimmed.is_empty(), "Subagent session ID cannot be empty");
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(HostCommand::InspectSubagent {
                session_id: trimmed.to_owned(),
                reply: reply_tx,
            })
            .is_ok()
            && let Ok(res) = tokio::time::timeout(Duration::from_millis(80), reply_rx).await
        {
            return res.context("Desktop session actor dropped inspect_subagent reply")?;
        }

        let active = self
            .active_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some((parent_id, home)) = active else {
            bail!("No active session; open a workspace session first");
        };
        let store = Store::open(&home)?;
        inspect_subagent_in_store(&self.subagents, &store, &parent_id, trimmed)
    }

    pub async fn open_session(&self, req: OpenSessionRequest) -> Result<WorkspaceSnapshot> {
        self.cancel_active_turn();
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(HostCommand::OpenSession {
                req,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("Desktop session actor stopped"))?;
        reply_rx
            .await
            .context("Desktop session actor dropped open_session reply")?
    }

    pub async fn send_prompt(
        &self,
        prompt: String,
        images: Vec<ImageRef>,
    ) -> Result<WorkspaceSnapshot> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(HostCommand::SendPrompt {
                prompt,
                images,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("Desktop session actor stopped"))?;
        reply_rx
            .await
            .context("Desktop session actor dropped send_prompt reply")?
    }

    pub async fn snapshot(
        &self,
        home: PathBuf,
        config_home: PathBuf,
        workspace: Option<PathBuf>,
    ) -> Result<WorkspaceSnapshot> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(HostCommand::GetSnapshot {
                home,
                config_home,
                workspace,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("Desktop session actor stopped"))?;
        reply_rx
            .await
            .context("Desktop session actor dropped snapshot reply")?
    }

    pub async fn close_session(&self) -> Result<()> {
        let _ = self.cancel_tx.send(true);
        self.clear_pending_approvals();
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(HostCommand::CloseSession { reply: reply_tx })
            .map_err(|_| anyhow!("Desktop session actor stopped"))?;
        reply_rx
            .await
            .context("Desktop session actor dropped close_session reply")?
    }

    pub fn respond_approval(&self, approval_id: &str, decision: ApprovalDecision) -> Result<()> {
        let sender = {
            let mut guard = self
                .pending_approvals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(approval_id)
        };
        let Some(tx) = sender else {
            bail!("Approval '{approval_id}' is no longer pending");
        };
        tx.send(ApprovalChoice::from(decision))
            .map_err(|_| anyhow!("Approval '{approval_id}' receiver already closed"))?;
        self.sink.emit(DesktopEvent::ApprovalResolved {
            approval_id: approval_id.to_owned(),
            decision,
        });
        Ok(())
    }

    pub fn pending_approval_count(&self) -> usize {
        self.pending_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn cancel_active_turn(&self) {
        let _ = self.cancel_tx.send(true);
        self.clear_pending_approvals();
    }

    fn clear_pending_approvals(&self) {
        let mut guard = self
            .pending_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, tx) in guard.drain() {
            let _ = tx.send(ApprovalChoice::No);
        }
    }

    pub fn shutdown(&self) {
        let _ = self.cancel_tx.send(true);
        self.clear_pending_approvals();
        // Send close if still alive; dropping `self` also drops `cmd_tx`.
        let (tx, _rx) = oneshot::channel();
        let _ = self.cmd_tx.send(HostCommand::CloseSession { reply: tx });
    }
}

impl Drop for DesktopSessionHost {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
        self.clear_pending_approvals();
        let (tx, _rx) = oneshot::channel();
        let _ = self.cmd_tx.send(HostCommand::CloseSession { reply: tx });
        // Drop cmd_tx by replacing with a closed sender so the actor loop exits.
        let (dead_tx, _) = mpsc::unbounded_channel();
        self.cmd_tx = dead_tx;
        if let Some(handle) = self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }
}

async fn run_actor(
    mut cmd_rx: mpsc::UnboundedReceiver<HostCommand>,
    pending_approvals: PendingApprovals,
    subagents: Arc<SubagentManager>,
    active_session: Arc<Mutex<Option<(String, PathBuf)>>>,
    cancel_tx: watch::Sender<bool>,
    cancel_rx: watch::Receiver<bool>,
    sink: Arc<dyn DesktopEventSink>,
) {
    let mut active: Option<ActiveSession> = None;
    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            HostCommand::OpenSession { req, reply } => {
                close_active(&mut active, &active_session, &sink).await;
                let _ = cancel_tx.send(false);
                let res = open_active_session(req, &subagents, &pending_approvals, &sink).await;
                let out = match res {
                    Ok(opened) => {
                        *active_session
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some((opened.session_id.clone(), opened.session.home.clone()));
                        let snap =
                            build_active_snapshot(&opened, &subagents, &pending_approvals, false);
                        active = Some(opened);
                        Ok(snap)
                    }
                    Err(err) => Err(err),
                };
                let _ = reply.send(out);
            }
            HostCommand::SendPrompt {
                prompt,
                images,
                reply,
            } => {
                let res = match active.as_mut() {
                    Some(session) => {
                        run_prompt_turn(
                            session,
                            prompt,
                            images,
                            &subagents,
                            &pending_approvals,
                            &cancel_rx,
                            &sink,
                        )
                        .await
                    }
                    None => Err(anyhow!("No active session; open a workspace session first")),
                };
                let _ = cancel_tx.send(false);
                let _ = reply.send(res);
            }
            HostCommand::GetSnapshot {
                home,
                config_home,
                workspace,
                reply,
            } => {
                let res = match active.as_ref() {
                    Some(session) => Ok(build_active_snapshot(
                        session,
                        &subagents,
                        &pending_approvals,
                        false,
                    )),
                    None => build_idle_snapshot(
                        &home,
                        &config_home,
                        workspace.as_deref(),
                        &subagents,
                        &pending_approvals,
                    ),
                };
                let _ = reply.send(res);
            }
            HostCommand::GetActiveAgents { reply } => {
                let res = match active.as_ref() {
                    Some(session) => {
                        let (agents, slot_summary) = collect_merged_agents(
                            &subagents,
                            Some(&session.store),
                            Some(&session.session_id),
                        );
                        Ok(ActiveAgentsState {
                            session_id: Some(session.session_id.clone()),
                            agents,
                            slot_summary,
                        })
                    }
                    None => {
                        let (agents, slot_summary) = collect_merged_agents(&subagents, None, None);
                        Ok(ActiveAgentsState {
                            session_id: None,
                            agents,
                            slot_summary,
                        })
                    }
                };
                let _ = reply.send(res);
            }
            HostCommand::InspectSubagent { session_id, reply } => {
                let res = match active.as_ref() {
                    Some(session) => inspect_subagent_in_store(
                        &subagents,
                        &session.store,
                        &session.session_id,
                        &session_id,
                    ),
                    None => Err(anyhow!("No active session; open a workspace session first")),
                };
                let _ = reply.send(res);
            }
            HostCommand::CloseSession { reply } => {
                close_active(&mut active, &active_session, &sink).await;
                let _ = cancel_tx.send(false);
                let _ = reply.send(Ok(()));
            }
        }
    }
    close_active(&mut active, &active_session, &sink).await;
}

async fn close_active(
    active: &mut Option<ActiveSession>,
    active_session: &Arc<Mutex<Option<(String, PathBuf)>>>,
    sink: &Arc<dyn DesktopEventSink>,
) {
    *active_session
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    if let Some(session) = active.take() {
        let id = session.session_id.clone();
        if let Some(extensions) = &session.agent.extensions {
            extensions.shutdown().await;
        }
        drop(session);
        sink.emit(DesktopEvent::SessionClosed { session_id: id });
    }
}

async fn open_active_session(
    req: OpenSessionRequest,
    subagents: &Arc<SubagentManager>,
    _pending_approvals: &PendingApprovals,
    sink: &Arc<dyn DesktopEventSink>,
) -> Result<ActiveSession> {
    let config = Config::load(&req.config_home)?;
    let gate = Gate::read(&req.workspace, &config.trusted_workspaces)?;
    let trusted = gate.is_trusted();
    let (stack, stack_notice) = open_stack(&config, &gate, req.profile.as_deref())?;
    let mut store = Store::open(&req.home)?;

    let (session_id, title, guard, overrides, mut notices) = match req.session_id {
        Some(id) => {
            let record = store.session(&id)?;
            let guard = store.lock(&id)?;
            let _ = subagents.recover(&mut store, &id);
            let (overrides, warnings) = resumed_overrides(&mut store, &id, &stack)?;
            (id, record.title, guard, overrides, warnings)
        }
        None => {
            let resolved =
                stack.resolve(ProfileOverrides::default(), &ProfileOverrides::default())?;
            stack.config().check_run(stack.name(), &resolved.profile)?;
            let title = req
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("Desktop Session")
                .to_owned();
            let sys = system_prompt(&stack, gate.root(), &req.config_home, None);
            let id = store.create(&title, stack.name(), gate.root(), &sys)?;
            let guard = store.lock(&id)?;
            (id, title, guard, ProfileOverrides::default(), Vec::new())
        }
    };

    if let Some(notice) = stack_notice {
        notices.push(notice);
    }

    let resolved = stack.resolve(overrides.clone(), &ProfileOverrides::default())?;
    stack.config().check_run(stack.name(), &resolved.profile)?;
    let typed = TypedFlags::for_stack(ProfileOverrides::default(), &stack);
    let approval_locked = store
        .approval(&session_id)?
        .is_some_and(|saved| saved.locked);
    let effective_approval = if approval_locked {
        ApprovalMode::ReadOnly
    } else {
        req.approval
    };

    let mut session = Session::new(
        req.home.clone(),
        req.config_home.clone(),
        config.clone(),
        stack,
        typed,
        overrides,
        &resolved.profile,
    )
    .locked_read_only(approval_locked);
    session.load_routing(&store, &session_id)?;

    let small = session.utility_for(&resolved.profile)?;
    let workspace = Workspace::open(
        gate.root(),
        &gate,
        &req.config_home,
        WorkspacePolicy::of(session.stack.config()),
    )?;
    notices.extend(workspace.notices());

    let (agent, ext_err) = Agent::new(
        Endpoint::new(resolved.profile.clone())?,
        resolved.profile.clone(),
        workspace,
        session_id.clone(),
        effective_approval,
        req.max_rounds,
    )
    .equip(&config, &req.config_home, small)?;
    if let Some(error) = ext_err {
        notices.push(format!("Extensions unavailable: {error:#}"));
    }

    session.resume_state(&store, &agent)?;
    sink.emit(DesktopEvent::SessionOpened {
        session_id: session_id.clone(),
        title: title.clone(),
        workspace: agent.workspace.root().display().to_string(),
        profile: session.profile_name.clone(),
        model: agent.profile.model.clone(),
        approval_mode: agent.approval,
        trusted,
        notices: notices.clone(),
    });
    for notice in &notices {
        sink.emit(DesktopEvent::Notice {
            message: notice.clone(),
        });
    }

    Ok(ActiveSession {
        session_id,
        title,
        store,
        _guard: guard,
        session,
        agent,
        trusted,
        notices,
    })
}

async fn run_prompt_turn(
    active: &mut ActiveSession,
    prompt: String,
    images: Vec<ImageRef>,
    subagents: &Arc<SubagentManager>,
    pending_approvals: &PendingApprovals,
    cancel_rx: &watch::Receiver<bool>,
    sink: &Arc<dyn DesktopEventSink>,
) -> Result<WorkspaceSnapshot> {
    ensure!(!prompt.trim().is_empty(), "Prompt is empty");

    let hook_context = active.agent.run_user_prompt_hooks(&prompt).await?;
    active.agent.submit_with_images_and_context(
        &mut active.store,
        &prompt,
        images,
        hook_context.as_deref(),
    )?;

    sink.emit(DesktopEvent::TurnStarted {
        session_id: active.session_id.clone(),
        prompt: prompt.clone(),
    });

    let switches_before = active.session.router.profile_switches();
    let session_id = active.session_id.clone();
    let approval_mode = active.agent.approval;

    let poller_subagents = Arc::clone(subagents);
    let poller_sink = Arc::clone(sink);
    let poller_session = session_id.clone();
    let (poll_done_tx, mut poll_done_rx) = oneshot::channel::<()>();
    let poller = tokio::spawn(async move {
        let mut last_version = poller_subagents.version();
        let mut tick = tokio::time::interval(Duration::from_millis(150));
        loop {
            tokio::select! {
                _ = &mut poll_done_rx => break,
                _ = tick.tick() => {
                    let ver = poller_subagents.version();
                    let has_active = poller_subagents.active_count(Some(&poller_session)) > 0;
                    if ver != last_version || has_active {
                        last_version = ver;
                        let (agents, slot_summary) =
                            collect_merged_agents(&poller_subagents, None, Some(&poller_session));
                        poller_sink.emit(DesktopEvent::AgentsUpdated {
                            session_id: poller_session.clone(),
                            agents,
                            slot_summary,
                        });
                    }
                }
            }
        }
    });

    let ActiveSession {
        store,
        session,
        agent,
        ..
    } = active;

    let router = &mut session.router;
    let policy = std::cell::RefCell::new(&mut session.permissions);

    let mut emit = |event: AgentEvent| {
        policy.borrow_mut().end_grants_on(&event);
        forward_agent_event(sink.as_ref(), subagents, &session_id, event);
    };

    let mut approve = |asked: &Approval<'_>| {
        if asked.ask_reason.is_none() {
            match policy.borrow().evaluate(approval_mode, asked.action) {
                PolicyDecision::Allow => return true,
                PolicyDecision::Deny => return false,
                PolicyDecision::Prompt => {}
            }
        }
        let is_shell = matches!(asked.action, Action::Shell { .. } | Action::ShellBg { .. });
        let grant = match asked.action {
            Action::Shell { command, .. } | Action::ShellBg { command } => shell_grant(command),
            _ => None,
        };
        let approval_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel::<ApprovalChoice>();
        {
            let mut map = pending_approvals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(approval_id.clone(), tx);
        }
        sink.emit(DesktopEvent::ApprovalRequested {
            approval_id: approval_id.clone(),
            session_id: session_id.clone(),
            tool: asked.action.tool_name().to_owned(),
            description: asked.action.description(),
            grant_label: grant.as_ref().map(|g| g.label()),
            can_always: !is_shell,
            can_prefix: is_shell && grant.is_some(),
        });

        let mut cancel = cancel_rx.clone();
        let choice = tokio::task::block_in_place(|| {
            Handle::current().block_on(wait_for_approval(rx, &mut cancel, APPROVAL_TIMEOUT))
        });

        {
            let mut map = pending_approvals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.remove(&approval_id);
        }

        let allowed = policy.borrow_mut().ask_with(asked.action, |_, _| choice);
        if !allowed {
            asked.explain_refusal("Denied from Builder Desktop".to_owned());
        }
        allowed
    };

    let mut turn_cancel = cancel_rx.clone();
    let run_result = tokio::select! {
        biased;
        _ = wait_cancelled(&mut turn_cancel) => Err(anyhow!("Turn cancelled")),
        result = agent.run_with_options(
            store,
            &mut emit,
            &mut approve,
            RunOptions {
                router: Some(router),
                subagents: Some(Arc::clone(subagents)),
            },
        ) => result,
    };

    let _ = poll_done_tx.send(());
    let _ = poller.await;

    let _ = store.interrupt_attempts(&session_id);
    session.sync_after_run(agent, store, switches_before).await;
    session.save_state(store, agent)?;

    match run_result {
        Ok(()) => {
            let snap = build_active_snapshot(active, subagents, pending_approvals, false);
            let summary = snap
                .messages
                .last()
                .map(|m| m.text.clone())
                .unwrap_or_default();
            sink.emit(DesktopEvent::TurnFinished {
                session_id,
                summary,
                snapshot: snap.clone(),
            });
            Ok(snap)
        }
        Err(err) => {
            let msg = format!("{err:#}");
            sink.emit(DesktopEvent::TurnFailed {
                session_id,
                error: msg,
            });
            Err(err)
        }
    }
}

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
        _ = wait_cancelled(cancel) => ApprovalChoice::No,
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

async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

fn forward_agent_event(
    sink: &dyn DesktopEventSink,
    subagents: &SubagentManager,
    session_id: &str,
    event: AgentEvent,
) {
    match event {
        AgentEvent::Model(ProviderEvent::Delta(text)) => {
            sink.emit(DesktopEvent::TextDelta { text });
        }
        AgentEvent::Model(ProviderEvent::Reasoning(text)) => {
            sink.emit(DesktopEvent::ReasoningDelta { text });
        }
        AgentEvent::ToolStarted { name, detail } => {
            sink.emit(DesktopEvent::ToolStarted { name, detail });
        }
        AgentEvent::ToolFinished {
            name,
            detail,
            note,
            failed,
        } => {
            sink.emit(DesktopEvent::ToolFinished {
                name,
                detail,
                note,
                failed,
            });
        }
        AgentEvent::PhaseRouted {
            phase,
            profile,
            model,
            ..
        } => {
            sink.emit(DesktopEvent::PhaseRouted {
                phase: format!("{phase:?}"),
                profile,
                model,
            });
        }
        AgentEvent::TodosUpdated(list) => {
            sink.emit(DesktopEvent::TodosUpdated {
                summary: format!("{} todos", list.items.len()),
            });
        }
        AgentEvent::SubagentProgress { .. } => {
            let (agents, slot_summary) = collect_merged_agents(subagents, None, Some(session_id));
            sink.emit(DesktopEvent::AgentsUpdated {
                session_id: session_id.to_owned(),
                agents,
                slot_summary,
            });
        }
        AgentEvent::SubagentNotice(msg) => {
            sink.emit(DesktopEvent::Notice { message: msg });
            let (agents, slot_summary) = collect_merged_agents(subagents, None, Some(session_id));
            sink.emit(DesktopEvent::AgentsUpdated {
                session_id: session_id.to_owned(),
                agents,
                slot_summary,
            });
        }
        AgentEvent::MemoryNotice(msg) => {
            sink.emit(DesktopEvent::Notice { message: msg });
        }
        AgentEvent::Model(_)
        | AgentEvent::PromptSize { .. }
        | AgentEvent::AutoCompact { .. }
        | AgentEvent::ContextTrimmed { .. }
        | AgentEvent::Compacting { .. }
        | AgentEvent::Compacted { .. }
        | AgentEvent::CompactionProgress { .. }
        | AgentEvent::OutputRecovery { .. }
        | AgentEvent::SummaryRecovery { .. }
        | AgentEvent::ExplorationRecovery { .. }
        | AgentEvent::RepetitionNotice { .. }
        | AgentEvent::ModelLoading { .. }
        | AgentEvent::WorkflowStageChanged { .. } => {}
    }
}

pub fn collect_merged_agents(
    subagents: &SubagentManager,
    store: Option<&Store>,
    parent_session_id: Option<&str>,
) -> (Vec<ActiveAgentView>, Vec<EndpointSlotSummary>) {
    let live = match parent_session_id {
        Some(parent) => subagents.snapshots_for_parent(parent),
        None => subagents.snapshots(),
    };
    let mut seen = std::collections::HashSet::with_capacity(live.len());
    let mut views: Vec<ActiveAgentView> = live
        .iter()
        .map(|snap| {
            seen.insert(snap.session_id.clone());
            ActiveAgentView::from_snapshot(snap)
        })
        .collect();
    if let (Some(store), Some(parent)) = (store, parent_session_id)
        && let Ok(records) = store.list_subagents(parent)
    {
        for rec in records.into_iter().take(50) {
            if seen.insert(rec.session_id.clone()) {
                views.push(ActiveAgentView::from_record(&rec));
            }
        }
    }
    views.sort_by_key(|v| match v.status.as_str() {
        "working" => 0u8,
        "needs_approval" => 1,
        "waiting_for_slot" => 2,
        "failed" => 3,
        "cancelled" => 4,
        _ => 5,
    });
    (views, subagents.slot_summary())
}

fn inspect_subagent_in_store(
    subagents: &SubagentManager,
    store: &Store,
    parent_id: &str,
    session_id: &str,
) -> Result<SubagentTranscriptDetail> {
    let live = subagents
        .snapshots_for_parent(parent_id)
        .into_iter()
        .find(|s| s.session_id == session_id)
        .map(|s| ActiveAgentView::from_snapshot(&s));
    let agent = match live {
        Some(view) => view,
        None => {
            let rec = store
                .subagent(session_id)?
                .with_context(|| format!("Subagent session '{session_id}' not found"))?;
            ensure!(
                rec.parent_id == parent_id,
                "Subagent session '{session_id}' does not belong to the active session"
            );
            ActiveAgentView::from_record(&rec)
        }
    };
    let messages = transcript_items(store, session_id);
    Ok(SubagentTranscriptDetail { agent, messages })
}

fn build_active_snapshot(
    active: &ActiveSession,
    subagents: &SubagentManager,
    pending_approvals: &PendingApprovals,
    running: bool,
) -> WorkspaceSnapshot {
    let ws = active.agent.workspace.root();
    let sessions = active
        .store
        .chat_sessions_within(ws, 0, false, "")
        .unwrap_or_default()
        .into_iter()
        .map(|entry| SessionSummary {
            id: entry.session.id,
            title: entry.session.title,
            profile: entry.session.profile,
            workspace: entry.session.workspace.display().to_string(),
            updated_at: entry.session.updated_at,
        })
        .collect();
    let messages = transcript_items(&active.store, &active.session_id);
    let (active_agents, slot_summary) =
        collect_merged_agents(subagents, Some(&active.store), Some(&active.session_id));
    WorkspaceSnapshot {
        workspace: Some(ws.display().to_string()),
        session_id: Some(active.session_id.clone()),
        session_title: Some(active.title.clone()),
        profile: active.session.profile_name.clone(),
        model: active.agent.profile.model.clone(),
        approval_mode: active.agent.approval,
        trusted: active.trusted,
        running,
        pending_approval_count: pending_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        sessions,
        messages,
        notices: active.notices.clone(),
        active_agents,
        slot_summary,
    }
}

fn build_idle_snapshot(
    home: &Path,
    config_home: &Path,
    workspace: Option<&Path>,
    subagents: &SubagentManager,
    pending_approvals: &PendingApprovals,
) -> Result<WorkspaceSnapshot> {
    let config = Config::load(config_home).unwrap_or_default();
    let (profile_name, model) = config
        .profile(None)
        .map(|(n, p)| (n, p.model))
        .unwrap_or_else(|_| (config.default_profile.clone(), String::new()));

    let mut trusted = false;
    let mut sessions = Vec::new();
    let ws_display = workspace.map(|p| {
        dunce::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .display()
            .to_string()
    });
    if let Some(ws) = workspace {
        if let Ok(gate) = Gate::read(ws, &config.trusted_workspaces) {
            trusted = gate.is_trusted();
        }
        if let Ok(store) = Store::open(home) {
            sessions = store
                .chat_sessions_within(ws, 0, false, "")
                .unwrap_or_default()
                .into_iter()
                .map(|entry| SessionSummary {
                    id: entry.session.id,
                    title: entry.session.title,
                    profile: entry.session.profile,
                    workspace: entry.session.workspace.display().to_string(),
                    updated_at: entry.session.updated_at,
                })
                .collect();
        }
    }

    let (active_agents, slot_summary) = collect_merged_agents(subagents, None, None);

    Ok(WorkspaceSnapshot {
        workspace: ws_display,
        session_id: None,
        session_title: None,
        profile: profile_name,
        model,
        approval_mode: ApprovalMode::Ask,
        trusted,
        running: false,
        pending_approval_count: pending_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        sessions,
        messages: Vec::new(),
        notices: Vec::new(),
        active_agents,
        slot_summary,
    })
}

fn transcript_items(store: &Store, session_id: &str) -> Vec<TranscriptItem> {
    let Ok(page) = store.history_page(session_id, i64::MAX, false) else {
        return Vec::new();
    };
    let mut items: Vec<TranscriptItem> = page
        .entries
        .into_iter()
        .filter(|entry| entry.message.role != Role::System)
        .map(|entry| to_transcript_item(entry.seq, entry.message))
        .collect();
    items.sort_by_key(|item| item.seq);
    items
}

fn to_transcript_item(seq: i64, msg: Message) -> TranscriptItem {
    let role = match msg.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
    .to_owned();
    let tool_calls = msg
        .tool_calls
        .into_iter()
        .map(|tc| tc.function.name)
        .collect();
    TranscriptItem {
        seq,
        role,
        text: msg.content.unwrap_or_default(),
        reasoning: msg.reasoning,
        tool_calls,
    }
}

/// Inspect paired gateway credentials under `home/remote-gateways` without
/// returning secrets.
pub fn read_gateway_status(home: &Path, pending_approvals: usize) -> GatewayStatus {
    let dir = home.join("remote-gateways");
    let mut paired_devices_count = 0usize;
    let mut gateway_url = None;
    let mut device_name = None;

    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_json = path.extension().and_then(|e| e.to_str()) == Some("json");
            if !is_json {
                continue;
            }
            if let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                && val.get("gateway").and_then(|v| v.as_str()).is_some()
                && val.get("token").and_then(|v| v.as_str()).is_some()
            {
                paired_devices_count += 1;
                if gateway_url.is_none() {
                    gateway_url = val
                        .get("gateway")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    device_name = val
                        .get("device_name")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                }
            }
        }
    }

    GatewayStatus {
        protocol_version: PROTOCOL_VERSION,
        paired: paired_devices_count > 0,
        gateway_url,
        device_name,
        paired_devices_count,
        pending_approvals,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use builder_config::{Profile, TrustedWorkspace};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    async fn start_mock_openai_server(
        responses: Vec<Value>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_cloned = Arc::clone(&counter);
        let responses = Arc::new(responses);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let idx = counter_cloned.fetch_add(1, Ordering::SeqCst);
                let resp = responses
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| responses.last().cloned().unwrap());
                async move { Json(resp) }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (
            format!("http://127.0.0.1:{}/v1", addr.port()),
            counter,
            handle,
        )
    }

    fn write_test_config(config_home: &Path, base_url: &str, trusted_ws: Option<&Path>) {
        let mut config = Config::default();
        let profile = Profile {
            base_url: base_url.to_owned(),
            model: "test-model".to_owned(),
            stream: false,
            tools: true,
            ..Profile::default()
        };
        config.profiles.insert("local".to_owned(), profile);
        if let Some(ws) = trusted_ws {
            let canonical = dunce::canonicalize(ws).unwrap();
            config
                .trusted_workspaces
                .push(TrustedWorkspace::Path(canonical));
        }
        config.save(config_home).unwrap();
    }

    #[tokio::test]
    async fn session_host_runs_turn_and_resolves_approval_without_deadlock() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let config_home = tmp.path().join("config");
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&config_home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let (base_url, calls, server_handle) = start_mock_openai_server(vec![
            json!({
                "id": "c1",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "write_file",
                                "arguments": "{\"path\":\"hello.txt\",\"content\":\"desktop ok\"}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
            json!({
                "id": "c2",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Wrote hello.txt."
                    },
                    "finish_reason": "stop"
                }]
            }),
        ])
        .await;

        write_test_config(&config_home, &base_url, Some(&ws));

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let host = Arc::new(DesktopSessionHost::spawn(Arc::new(ChannelEventSink::new(
            ev_tx,
        ))));

        let snap = host
            .open_session(OpenSessionRequest {
                workspace: ws.clone(),
                home: home.clone(),
                config_home: config_home.clone(),
                session_id: None,
                title: Some("Desktop Test".into()),
                profile: None,
                approval: ApprovalMode::Ask,
                max_rounds: Some(4),
            })
            .await
            .unwrap();
        assert!(snap.trusted);
        let session_id = snap.session_id.clone().unwrap();

        let host_for_turn = Arc::clone(&host);
        let turn_task = tokio::spawn(async move {
            host_for_turn
                .send_prompt("Create hello.txt".into(), Vec::new())
                .await
        });

        let mut approval_id = None;
        while let Some(ev) = tokio::time::timeout(Duration::from_secs(10), ev_rx.recv())
            .await
            .unwrap()
        {
            if let DesktopEvent::ApprovalRequested {
                approval_id: id,
                tool,
                ..
            } = ev
            {
                assert_eq!(tool, "write_file");
                approval_id = Some(id);
                break;
            }
        }
        let approval_id = approval_id.expect("expected ApprovalRequested event");
        assert_eq!(host.pending_approval_count(), 1);
        host.respond_approval(&approval_id, ApprovalDecision::Once)
            .unwrap();

        let finished = turn_task.await.unwrap().unwrap();
        assert_eq!(finished.session_id.as_deref(), Some(session_id.as_str()));
        assert_eq!(
            std::fs::read_to_string(ws.join("hello.txt")).unwrap(),
            "desktop ok"
        );
        assert!(calls.load(Ordering::SeqCst) >= 2);

        host.close_session().await.unwrap();
        server_handle.abort();
    }

    #[tokio::test]
    async fn session_guard_releases_on_switch_and_enforces_workspace_trust_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let config_home = tmp.path().join("config");
        let ws = tmp.path().join("untrusted-ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&config_home).unwrap();
        std::fs::create_dir_all(ws.join(".builder")).unwrap();
        std::fs::write(
            ws.join(".builder/config.toml"),
            "profile = \"nonexistent-project-profile\"\n",
        )
        .unwrap();

        write_test_config(&config_home, "http://127.0.0.1:9999/v1", None);

        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let host = DesktopSessionHost::spawn(Arc::new(ChannelEventSink::new(ev_tx)));

        // Untrusted workspace must ignore `.builder/settings.toml` and emit a notice.
        let snap_a = host
            .open_session(OpenSessionRequest {
                workspace: ws.clone(),
                home: home.clone(),
                config_home: config_home.clone(),
                session_id: None,
                title: Some("Session A".into()),
                profile: None,
                approval: ApprovalMode::Ask,
                max_rounds: None,
            })
            .await
            .unwrap();
        assert!(!snap_a.trusted);
        assert!(snap_a.notices.iter().any(|n| n.contains("Ignoring")));
        let id_a = snap_a.session_id.unwrap();

        // While Session A is open in the desktop host, another Store cannot lock it.
        let external_store = Store::open(&home).unwrap();
        assert!(external_store.lock(&id_a).is_err());

        // Switching to Session B releases Session A's SessionGuard cleanly.
        let snap_b = host
            .open_session(OpenSessionRequest {
                workspace: ws.clone(),
                home: home.clone(),
                config_home: config_home.clone(),
                session_id: None,
                title: Some("Session B".into()),
                profile: None,
                approval: ApprovalMode::Ask,
                max_rounds: None,
            })
            .await
            .unwrap();
        let id_b = snap_b.session_id.unwrap();
        assert_ne!(id_a, id_b);

        let guard_a = external_store
            .lock(&id_a)
            .expect("Session A guard must be released after switching to Session B");
        drop(guard_a);

        // Closing Session B releases Session B's guard too.
        host.close_session().await.unwrap();
        let guard_b = external_store
            .lock(&id_b)
            .expect("Session B guard must be released on close_session");
        drop(guard_b);
    }

    #[tokio::test]
    async fn open_session_cancels_pending_approval_and_switches_promptly() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let config_home = tmp.path().join("config");
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&config_home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let (base_url, _calls, server_handle) = start_mock_openai_server(vec![
            json!({
                "id": "c1",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "write_file",
                                "arguments": "{\"path\":\"blocked.txt\",\"content\":\"never\"}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
            json!({
                "id": "c2",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Denied."
                    },
                    "finish_reason": "stop"
                }]
            }),
        ])
        .await;

        write_test_config(&config_home, &base_url, Some(&ws));

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let host = Arc::new(DesktopSessionHost::spawn(Arc::new(ChannelEventSink::new(
            ev_tx,
        ))));

        let snap_1 = host
            .open_session(OpenSessionRequest {
                workspace: ws.clone(),
                home: home.clone(),
                config_home: config_home.clone(),
                session_id: None,
                title: Some("Session 1".into()),
                profile: None,
                approval: ApprovalMode::Ask,
                max_rounds: Some(4),
            })
            .await
            .unwrap();
        let id_1 = snap_1.session_id.unwrap();

        let host_for_turn = Arc::clone(&host);
        let turn_task = tokio::spawn(async move {
            host_for_turn
                .send_prompt("Write blocked.txt".into(), Vec::new())
                .await
        });

        // Wait until S1 is blocked on ApprovalRequested.
        let mut saw_approval = false;
        while let Some(ev) = tokio::time::timeout(Duration::from_secs(10), ev_rx.recv())
            .await
            .unwrap()
        {
            if matches!(ev, DesktopEvent::ApprovalRequested { .. }) {
                saw_approval = true;
                break;
            }
        }
        assert!(saw_approval, "expected S1 to emit ApprovalRequested");
        assert_eq!(host.pending_approval_count(), 1);

        // Call open_session for S2 directly without calling cancel_active_turn() first.
        // It must cancel S1's approval wait and complete well under 1s instead of stalling 120s.
        let snap_2 = tokio::time::timeout(
            Duration::from_secs(2),
            host.open_session(OpenSessionRequest {
                workspace: ws.clone(),
                home: home.clone(),
                config_home: config_home.clone(),
                session_id: None,
                title: Some("Session 2".into()),
                profile: None,
                approval: ApprovalMode::Ask,
                max_rounds: Some(4),
            }),
        )
        .await
        .expect("open_session deadlocked while S1 awaited approval")
        .unwrap();
        let id_2 = snap_2.session_id.unwrap();
        assert_ne!(id_1, id_2);
        assert_eq!(host.pending_approval_count(), 0);

        let turn_res = tokio::time::timeout(Duration::from_secs(2), turn_task)
            .await
            .expect("cancelled S1 turn task should finish promptly")
            .unwrap();
        assert!(turn_res.is_err());
        assert!(!ws.join("blocked.txt").exists());

        host.close_session().await.unwrap();
        server_handle.abort();
    }

    #[test]
    fn active_agent_view_maps_waiting_for_slot_and_working_statuses_accurately() {
        use builder_core::domain::subagent::{SubagentIsolation, SubagentMode};

        assert_eq!(map_agent_status(SubagentStatus::Running), "working");
        assert_eq!(
            map_agent_status(SubagentStatus::WaitingForSlot),
            "waiting_for_slot"
        );
        assert_eq!(
            map_agent_status(SubagentStatus::WaitingApproval),
            "needs_approval"
        );
        assert_eq!(map_agent_status(SubagentStatus::Completed), "done");
        assert_eq!(map_agent_status(SubagentStatus::Failed), "failed");
        assert_eq!(map_agent_status(SubagentStatus::Stopped), "cancelled");

        let waiting_snap = SubagentSnapshot {
            call_id: "call_wait".into(),
            session_id: "sa_wait".into(),
            parent_id: "parent_1".into(),
            description: "Analyze auth tests".into(),
            model: "test-model".into(),
            isolation: SubagentIsolation::ReadOnly,
            mode: SubagentMode::Background,
            status: SubagentStatus::WaitingForSlot,
            activity: "waiting for slot (#1, 1/1 busy)".into(),
            actions: 0,
            round: 0,
            reporting: false,
            context_used: 0,
            context_window: Some(32_768),
            total_tokens: 0,
            elapsed_ms: 0,
            slot_in_use: Some(1),
            slot_limit: Some(1),
            queue_position: Some(1),
            wait_elapsed_ms: 420,
            finished_at_epoch_ms: None,
            summary: None,
            error: None,
        };
        let waiting_view = ActiveAgentView::from_snapshot(&waiting_snap);
        assert_eq!(waiting_view.status, "waiting_for_slot");
        assert_eq!(waiting_view.wait_elapsed_ms, 420);
        assert_eq!(waiting_view.elapsed_ms, 0);
        assert_eq!(waiting_view.slot_in_use, Some(1));
        assert_eq!(waiting_view.slot_limit, Some(1));
        assert_eq!(waiting_view.queue_position, Some(1));

        let working_snap = SubagentSnapshot {
            status: SubagentStatus::Running,
            activity: "reading auth.rs".into(),
            total_tokens: 1840,
            elapsed_ms: 950,
            wait_elapsed_ms: 0,
            slot_in_use: None,
            slot_limit: None,
            queue_position: None,
            ..waiting_snap
        };
        let working_view = ActiveAgentView::from_snapshot(&working_snap);
        assert_eq!(working_view.status, "working");
        assert_eq!(working_view.total_tokens, 1840);
        assert_eq!(working_view.elapsed_ms, 950);
    }

    #[tokio::test]
    async fn host_tracks_waiting_for_slot_working_stop_and_inspect_subagent() {
        use builder_app::agent::subagent_manager::SpawnSubagentRequest;
        use builder_core::domain::subagent::{SubagentIsolation, SubagentMode};
        use tokio::sync::Notify;

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let config_home = tmp.path().join("config");
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&config_home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let entered_srv = Arc::clone(&entered);
        let release_srv = Arc::clone(&release);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let entered_req = Arc::clone(&entered_srv);
                let release_req = Arc::clone(&release_srv);
                async move {
                    entered_req.notify_one();
                    release_req.notified().await;
                    Json(json!({
                        "id": "sa_1",
                        "usage": {
                            "prompt_tokens": 120,
                            "completion_tokens": 45,
                            "total_tokens": 165
                        },
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "Subagent finished check."
                            },
                            "finish_reason": "stop"
                        }]
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base_url = format!("http://127.0.0.1:{}/v1", addr.port());

        write_test_config(&config_home, &base_url, Some(&ws));

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let host = DesktopSessionHost::spawn(Arc::new(ChannelEventSink::new(ev_tx)));
        let snap = host
            .open_session(OpenSessionRequest {
                workspace: ws.clone(),
                home: home.clone(),
                config_home: config_home.clone(),
                session_id: None,
                title: Some("Parent Session".into()),
                profile: None,
                approval: ApprovalMode::Ask,
                max_rounds: Some(4),
            })
            .await
            .unwrap();
        let parent_id = snap.session_id.unwrap();

        let profile = Profile {
            base_url: base_url.clone(),
            model: "test-model".into(),
            stream: false,
            tools: true,
            ..Profile::default()
        };
        let gate = Gate::read(
            &ws,
            &[TrustedWorkspace::Path(dunce::canonicalize(&ws).unwrap())],
        )
        .unwrap();
        let workspace_1 =
            Workspace::open(&ws, &gate, &config_home, WorkspacePolicy::unenforced()).unwrap();
        let workspace_2 =
            Workspace::open(&ws, &gate, &config_home, WorkspacePolicy::unenforced()).unwrap();

        let subagents = host.subagents();
        let store_1 = Store::open(&home).unwrap();
        let (sid1, _fg1, _det1) = subagents
            .spawn_subagent(
                store_1,
                SpawnSubagentRequest {
                    parent_session: parent_id.clone(),
                    call_id: "call_sa_1".into(),
                    description: "Inspect auth module".into(),
                    prompt: "Check auth".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    mode: SubagentMode::Background,
                    profile: profile.clone(),
                    requested_model: None,
                    workspace: workspace_1,
                    tool_filter: None,
                    provider: Box::new(Endpoint::new(profile.clone()).unwrap()),
                    parallel_capacity: Some(1),
                    gate_active: false,
                },
            )
            .unwrap();

        // Wait until subagent 1 is inside the model request (slot 1/1 occupied).
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();

        let store_2 = Store::open(&home).unwrap();
        let (sid2, _fg2, _det2) = subagents
            .spawn_subagent(
                store_2,
                SpawnSubagentRequest {
                    parent_session: parent_id.clone(),
                    call_id: "call_sa_2".into(),
                    description: "Inspect UI styles".into(),
                    prompt: "Check styles".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    mode: SubagentMode::Background,
                    profile: profile.clone(),
                    requested_model: None,
                    workspace: workspace_2,
                    tool_filter: None,
                    provider: Box::new(Endpoint::new(profile).unwrap()),
                    parallel_capacity: Some(1),
                    gate_active: false,
                },
            )
            .unwrap();

        let mut observed_both = None;
        for _ in 0..40 {
            let state = host.get_active_agents().await.unwrap();
            let a1 = state.agents.iter().find(|a| a.session_id == sid1);
            let a2 = state.agents.iter().find(|a| a.session_id == sid2);
            if let (Some(a1), Some(a2)) = (a1, a2)
                && a1.status == "working"
                && a2.status == "waiting_for_slot"
                && a2.queue_position.is_some()
            {
                observed_both = Some(state);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let state = observed_both.expect("expected 1 working agent and 1 waiting_for_slot agent");
        let a2 = state.agents.iter().find(|a| a.session_id == sid2).unwrap();
        assert_eq!(a2.queue_position, Some(1));
        assert_eq!(a2.slot_in_use, Some(1));
        assert_eq!(a2.slot_limit, Some(1));
        assert_eq!(state.slot_summary.len(), 1);
        assert_eq!(state.slot_summary[0].in_use, 1);
        assert_eq!(state.slot_summary[0].limit, 1);
        assert_eq!(state.slot_summary[0].queued, 1);

        // Stop queued subagent 2 and verify AgentsUpdated event is emitted.
        let stop_res = host.stop_subagent(&sid2).await.unwrap();
        assert!(stop_res.stopped);
        let mut saw_agents_updated = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, DesktopEvent::AgentsUpdated { .. }) {
                saw_agents_updated = true;
            }
        }
        assert!(saw_agents_updated, "stop_subagent must emit AgentsUpdated");

        // Release subagent 1 and wait for completion so total_tokens & transcript are saved.
        release.notify_one();
        let mut finished = false;
        for _ in 0..80 {
            let state = host.get_active_agents().await.unwrap();
            if let Some(a1) = state.agents.iter().find(|a| a.session_id == sid1)
                && a1.status == "done"
            {
                assert_eq!(a1.total_tokens, 165);
                finished = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(finished, "subagent 1 did not transition to done");

        let detail = host.inspect_subagent(&sid1).await.unwrap();
        assert_eq!(detail.agent.session_id, sid1);
        assert_eq!(detail.agent.status, "done");
        assert!(
            detail
                .messages
                .iter()
                .any(|m| m.text.contains("Subagent finished check")),
            "expected inspect_subagent to return subagent transcript"
        );

        host.close_session().await.unwrap();
        server_handle.abort();
    }
}
