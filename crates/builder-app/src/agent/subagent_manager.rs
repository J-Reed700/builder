//! Background and foreground subagent lifecycle manager.
//!
//! Owns the live state of running and recently finished subagents, coordinates
//! `llama-gate` model-switch exclusion and slot reservation, routes subagent
//! permission questions to the active frontend, promotes foreground subagents
//! to background on Ctrl+B, and delivers completion reports for automatic
//! parent follow-up turns.
use crate::agent::{
    Agent, AgentEvent, Approval, ApprovalMode, Repositories, SubagentActivity,
    allowance::OutputAllowance,
    run::BudgetEnd,
    subagent::{
        FOCUS_CALLS, FOCUS_RECOVERY_CALLS, INSPECTION_TOOLS, MAX_REPORT_BYTES,
        MAX_WORKTREE_REPORT_BYTES, Progress, SYSTEM, WORKTREE_SYSTEM, WORKTREE_TOOLS,
        WorktreeReport, apply_worktree_changes, clip, describe_apply, evidence, final_answer,
        validate_subagent_inputs,
    },
    worktree::{ApplyOutcome, IsolatedWorktree},
};
use anyhow::{Context, Result, ensure};
use builder_config::{Profile, SessionRuntimeConfig};
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role},
    subagent::{
        SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentStartMeta, SubagentStatus,
    },
};
use builder_provider::{DynProvider, Event, Provider};
use builder_tools::Workspace;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, Semaphore, oneshot, watch};

/// Failed or stopped subagents remain visible in the live panel for 30 seconds
/// (matching Claude Code's agent panel retention). Succeeded agents disappear
/// from the live panel immediately and remain accessible in `/tasks`.
pub const FAILED_PANEL_RETENTION: Duration = Duration::from_secs(30);
/// Maximum time a subagent waits for the user to answer a permission prompt.
const APPROVAL_WAIT_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum summary excerpt stored on a finished subagent record.
const SUMMARY_EXCERPT_BYTES: usize = 240;

/// Live, serializable view of one subagent for the terminal panel, `/tasks`,
/// and the remote Web UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubagentSnapshot {
    pub call_id: String,
    pub session_id: String,
    pub parent_id: String,
    pub description: String,
    pub model: String,
    pub isolation: SubagentIsolation,
    pub mode: SubagentMode,
    pub status: SubagentStatus,
    pub activity: String,
    pub actions: usize,
    pub round: usize,
    pub reporting: bool,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    pub finished_at_epoch_ms: Option<u64>,
    pub summary: Option<String>,
    pub error: Option<String>,
}

/// Completion payload queued when a background subagent finishes, used to
/// automatically start the main agent's next turn.
#[derive(Debug, Clone)]
pub struct SubagentCompletion {
    pub call_id: String,
    pub session_id: String,
    pub parent_id: String,
    pub description: String,
    pub model: String,
    pub isolation: SubagentIsolation,
    pub status: SubagentStatus,
    pub actions: usize,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    pub report: String,
}

/// Pending permission prompt raised by a running subagent and routed to the
/// user in the terminal or browser UI.
pub struct SubagentApprovalRequest {
    pub id: String,
    pub call_id: String,
    pub session_id: String,
    pub parent_id: String,
    pub subagent_description: String,
    pub tool: String,
    pub description: String,
    pub ask_reason: Option<String>,
    pub reply: std_mpsc::SyncSender<bool>,
}

/// Outcome returned to the parent's tool execution when a subagent was awaited
/// in the foreground (or detached to background via Ctrl+B).
pub struct ForegroundWaitOutcome {
    pub output: String,
    pub outcome: ToolOutcome,
    pub detached_to_background: bool,
}

/// Request parameters for launching a subagent through [`SubagentManager`].
pub struct SpawnSubagentRequest {
    pub parent_session: String,
    pub call_id: String,
    pub description: String,
    pub prompt: String,
    pub isolation: SubagentIsolation,
    pub apply_patch: bool,
    pub mode: SubagentMode,
    pub profile: Profile,
    pub requested_model: Option<String>,
    pub workspace: Workspace,
    pub provider: Box<dyn DynProvider + Send + Sync>,
    pub parallel_capacity: Option<usize>,
}

struct LiveEntry {
    snapshot: SubagentSnapshot,
    endpoint_key: String,
    started_at: Instant,
    finished_at: Option<Instant>,
    cancel: watch::Sender<bool>,
    detach: watch::Sender<bool>,
}

/// Owned, `'static` counterpart to `Delegated<'a>` for subagents running on
/// their own background task/thread.
struct OwnedDelegated {
    model: Box<dyn DynProvider + Send + Sync>,
    child_model: String,
    max_output_tokens: usize,
    allowed_tools: &'static [&'static str],
}

impl OwnedDelegated {
    fn filter_tools(&self, tools: &[Value]) -> Vec<Value> {
        tools
            .iter()
            .filter(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .is_some_and(|name| self.allowed_tools.contains(&name))
            })
            .cloned()
            .collect()
    }
}

impl Provider for OwnedDelegated {
    async fn context_capacity(&self) -> Option<usize> {
        self.model
            .context_capacity_for_boxed(&self.child_model)
            .await
    }

    fn complete_with_runtime(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>> {
        let tools = self.filter_tools(tools);
        async move {
            self.model
                .complete_with_runtime_boxed(runtime, messages, &tools, max_output_tokens, emit)
                .await
        }
    }

    fn complete_with_budget(
        &self,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>> {
        let tools = self.filter_tools(tools);
        async move {
            self.model
                .complete_boxed(messages, &tools, max_output_tokens, emit)
                .await
        }
    }

    async fn complete_json(
        &self,
        messages: &[Message],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.model
            .complete_json_boxed(messages, max_output_tokens, emit)
            .await
    }

    fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>> {
        self.complete_with_budget(messages, tools, self.max_output_tokens, emit)
    }
}

/// Shared coordinator for all foreground and background subagents in a session
/// (or remote host). Thread-safe and cheap to share via `Arc`.
pub struct SubagentManager {
    background_by_default: bool,
    entries: Mutex<Vec<LiveEntry>>,
    completions: Mutex<VecDeque<SubagentCompletion>>,
    approvals: Mutex<VecDeque<SubagentApprovalRequest>>,
    /// Per-endpoint reader-writer locks: running subagents hold a read guard;
    /// same-endpoint model switches (e.g. planner -> implementer on llama-gate)
    /// acquire a write guard so in-flight subagents are never evicted mid-call.
    endpoint_locks: Mutex<HashMap<String, Arc<RwLock<()>>>>,
    /// Per-endpoint concurrency semaphores reserving 1 slot for the main agent
    /// whenever `llama-gate` exposes >= 2 slots.
    endpoint_slots: Mutex<HashMap<String, Arc<Semaphore>>>,
    version: AtomicU64,
}

impl SubagentManager {
    pub fn new(background_by_default: bool) -> Arc<Self> {
        Arc::new(Self {
            background_by_default,
            entries: Mutex::new(Vec::new()),
            completions: Mutex::new(VecDeque::new()),
            approvals: Mutex::new(VecDeque::new()),
            endpoint_locks: Mutex::new(HashMap::new()),
            endpoint_slots: Mutex::new(HashMap::new()),
            version: AtomicU64::new(0),
        })
    }

    pub fn background_by_default(&self) -> bool {
        self.background_by_default
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    fn endpoint_lock(&self, endpoint_key: &str) -> Arc<RwLock<()>> {
        let mut locks = self
            .endpoint_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        locks
            .entry(endpoint_key.to_owned())
            .or_insert_with(|| Arc::new(RwLock::new(())))
            .clone()
    }

    fn slot_semaphore(&self, endpoint_key: &str, budget: usize) -> Arc<Semaphore> {
        let mut slots = self
            .endpoint_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        slots
            .entry(endpoint_key.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(budget.max(1))))
            .clone()
    }

    /// Reserve one slot for the main agent when the server exposes >= 2 slots,
    /// so background subagents never starve the interactive conversation.
    pub fn background_slot_budget(profile: &Profile, capacity: Option<usize>) -> usize {
        let configured = profile.pipeline.subagent_parallel;
        let base = if configured == 0 {
            capacity.unwrap_or(3)
        } else {
            configured
        };
        let server_cap = match capacity {
            Some(slots) if slots >= 2 => slots - 1,
            Some(slots) => slots.max(1),
            None => base,
        };
        base.min(server_cap)
            .min(profile.pipeline.parallel_tools)
            .clamp(1, 8)
    }

    /// Number of currently active subagents running on `endpoint_key`.
    pub fn active_on_endpoint(&self, endpoint_key: &str) -> usize {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .filter(|e| e.snapshot.status.is_active() && e.endpoint_key == endpoint_key)
            .count()
    }

    /// Acquire exclusive model-switch access for `endpoint_key`, waiting for
    /// any in-flight subagents on that endpoint to finish so `llama-gate` does
    /// not reload the model underneath them.
    pub async fn acquire_endpoint_switch_guard(
        &self,
        endpoint_key: &str,
    ) -> OwnedRwLockWriteGuard<()> {
        let lock = self.endpoint_lock(endpoint_key);
        lock.write_owned().await
    }

    async fn acquire_endpoint_read_guard(&self, endpoint_key: &str) -> OwnedRwLockReadGuard<()> {
        let lock = self.endpoint_lock(endpoint_key);
        lock.read_owned().await
    }

    /// All tracked subagents (most recent last), with live elapsed times.
    pub fn snapshots(&self) -> Vec<SubagentSnapshot> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.iter().map(live_snapshot).collect()
    }

    /// Snapshots for a specific parent session.
    pub fn snapshots_for_parent(&self, parent_id: &str) -> Vec<SubagentSnapshot> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .filter(|e| e.snapshot.parent_id == parent_id)
            .map(live_snapshot)
            .collect()
    }

    /// Subagents that should be shown in the live panel below the prompt:
    /// all active agents plus failed/stopped agents within the 30-second
    /// retention window. Succeeded agents disappear immediately.
    pub fn panel_snapshots(&self, parent_id: Option<&str>) -> Vec<SubagentSnapshot> {
        let now = Instant::now();
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .filter(|e| parent_id.is_none_or(|p| e.snapshot.parent_id == p))
            .filter(|e| match e.snapshot.status {
                SubagentStatus::Running | SubagentStatus::WaitingApproval => true,
                SubagentStatus::Failed | SubagentStatus::Stopped => e
                    .finished_at
                    .is_some_and(|at| now.saturating_duration_since(at) < FAILED_PANEL_RETENTION),
                SubagentStatus::Completed => false,
            })
            .map(live_snapshot)
            .collect()
    }

    pub fn active_count(&self, parent_id: Option<&str>) -> usize {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .filter(|e| {
                e.snapshot.status.is_active() && parent_id.is_none_or(|p| e.snapshot.parent_id == p)
            })
            .count()
    }

    pub fn has_foreground(&self) -> bool {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .any(|e| e.snapshot.status.is_active() && e.snapshot.mode == SubagentMode::Foreground)
    }

    /// Move all active foreground subagents to background (triggered by Ctrl+B).
    /// Returns how many subagents were moved.
    pub fn background_all_foreground(&self) -> usize {
        let mut count = 0;
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for entry in entries.iter_mut() {
            if entry.snapshot.status.is_active() && entry.snapshot.mode == SubagentMode::Foreground
            {
                entry.snapshot.mode = SubagentMode::Background;
                let _ = entry.detach.send(true);
                count += 1;
            }
        }
        if count > 0 {
            self.bump();
        }
        count
    }

    /// Stop a single active subagent by its `call_id` or `session_id` (or prefix).
    pub fn stop(&self, id: &str) -> bool {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut stopped = false;
        for entry in entries.iter() {
            if entry.snapshot.status.is_active()
                && (entry.snapshot.call_id == id
                    || entry.snapshot.session_id == id
                    || entry.snapshot.session_id.starts_with(id))
            {
                let _ = entry.cancel.send(true);
                stopped = true;
            }
        }
        if stopped {
            self.bump();
        }
        stopped
    }

    /// Cancel all active subagents (e.g. on process shutdown).
    pub fn stop_all(&self) {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for entry in entries.iter() {
            if entry.snapshot.status.is_active() {
                let _ = entry.cancel.send(true);
            }
        }
        self.bump();
    }

    pub fn has_pending_completions(&self, parent_id: Option<&str>) -> bool {
        let queue = self.completions.lock().unwrap_or_else(|e| e.into_inner());
        queue
            .iter()
            .any(|c| parent_id.is_none_or(|p| c.parent_id == p))
    }

    pub fn take_completions(&self, parent_id: Option<&str>) -> Vec<SubagentCompletion> {
        let mut queue = self.completions.lock().unwrap_or_else(|e| e.into_inner());
        let mut taken = Vec::new();
        let mut remaining = VecDeque::new();
        while let Some(item) = queue.pop_front() {
            if parent_id.is_none_or(|p| item.parent_id == p) {
                taken.push(item);
            } else {
                remaining.push_back(item);
            }
        }
        *queue = remaining;
        if !taken.is_empty() {
            self.bump();
        }
        taken
    }

    pub fn has_pending_approval(&self, parent_id: Option<&str>) -> bool {
        let queue = self.approvals.lock().unwrap_or_else(|e| e.into_inner());
        queue
            .iter()
            .any(|req| parent_id.is_none_or(|p| req.parent_id == p))
    }

    pub fn take_approval(&self, parent_id: Option<&str>) -> Option<SubagentApprovalRequest> {
        let mut queue = self.approvals.lock().unwrap_or_else(|e| e.into_inner());
        let pos = queue
            .iter()
            .position(|req| parent_id.is_none_or(|p| req.parent_id == p))?;
        let req = queue.remove(pos);
        self.bump();
        req
    }

    fn update_entry(&self, session_id: &str, f: impl FnOnce(&mut LiveEntry)) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries
            .iter_mut()
            .find(|e| e.snapshot.session_id == session_id)
        {
            f(entry);
            self.bump();
        }
    }

    fn request_approval(
        &self,
        call_id: &str,
        session_id: &str,
        parent_id: &str,
        subagent_description: &str,
        approval: &Approval<'_>,
        cancel_rx: &watch::Receiver<bool>,
    ) -> bool {
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        let req = SubagentApprovalRequest {
            id: uuid::Uuid::new_v4().to_string(),
            call_id: call_id.to_owned(),
            session_id: session_id.to_owned(),
            parent_id: parent_id.to_owned(),
            subagent_description: subagent_description.to_owned(),
            tool: approval.action.tool_name().to_owned(),
            description: approval.action.description(),
            ask_reason: approval.ask_reason.map(str::to_owned),
            reply: reply_tx,
        };
        self.update_entry(session_id, |entry| {
            entry.snapshot.status = SubagentStatus::WaitingApproval;
            entry.snapshot.activity =
                format!("waiting for approval: {}", approval.action.tool_name());
        });
        {
            let mut queue = self.approvals.lock().unwrap_or_else(|e| e.into_inner());
            queue.push_back(req);
        }
        self.bump();

        let deadline = Instant::now() + APPROVAL_WAIT_TIMEOUT;
        let allowed = loop {
            if *cancel_rx.borrow() {
                break false;
            }
            match reply_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(choice) => break choice,
                Err(std_mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
                Err(_) => break false,
            }
        };

        self.update_entry(session_id, |entry| {
            if entry.snapshot.status == SubagentStatus::WaitingApproval {
                entry.snapshot.status = SubagentStatus::Running;
                entry.snapshot.activity = if allowed {
                    "approved".to_owned()
                } else {
                    "denied".to_owned()
                };
            }
        });
        allowed
    }

    /// Launch a subagent in either background or foreground mode.
    ///
    /// Returns immediately with the child `session_id` and (for foreground
    /// runs) a `oneshot::Receiver<ForegroundWaitOutcome>` plus the `detach`
    /// watch receiver so the caller can await foreground completion OR return
    /// immediately if `Ctrl+B` promotes it to background.
    pub fn spawn_subagent<S: Repositories + Send + 'static>(
        self: &Arc<Self>,
        mut child_store: S,
        req: SpawnSubagentRequest,
    ) -> Result<(
        String,
        Option<oneshot::Receiver<ForegroundWaitOutcome>>,
        watch::Receiver<bool>,
    )> {
        validate_subagent_inputs(&req.description, &req.prompt)?;
        if let Some(raw) = &req.requested_model {
            ensure!(
                !raw.trim().is_empty(),
                "Subagent model override must not be empty"
            );
        }
        let mut profile = match req.requested_model.as_deref().map(str::trim) {
            Some(model) if !model.is_empty() && model != req.profile.model => {
                req.profile.effective_for_model(model)
            }
            _ => req.profile.clone(),
        };
        profile.auto_compact = false;
        profile.pipeline.enabled = false;
        profile.pipeline.todos = false;
        profile.pipeline.subagents = false;
        profile.pipeline.progress_check_calls =
            profile.pipeline.progress_check_calls.max(FOCUS_CALLS);
        profile.pipeline.progress_recovery_rounds = profile
            .pipeline
            .progress_recovery_rounds
            .min(FOCUS_RECOVERY_CALLS);

        let (title, system, tools, approval_mode) = match req.isolation {
            SubagentIsolation::ReadOnly => (
                format!("subagent · {}", req.description.trim()),
                SYSTEM,
                &INSPECTION_TOOLS[..],
                ApprovalMode::ReadOnly,
            ),
            SubagentIsolation::Worktree => (
                format!("subagent [worktree] · {}", req.description.trim()),
                WORKTREE_SYSTEM,
                &WORKTREE_TOOLS[..],
                ApprovalMode::Trust,
            ),
        };

        let session_id =
            child_store.create_subagent(&req.parent_session, &req.call_id, &title, system)?;
        let start_meta = SubagentStartMeta {
            description: req.description.trim(),
            model: &profile.model,
            isolation: req.isolation,
            mode: req.mode,
            context_window: Some(profile.context_tokens),
        };
        let _ = child_store.record_subagent_start(&session_id, &start_meta);
        child_store.append(&session_id, &Message::text(Role::User, &req.prompt))?;

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (detach_tx, detach_rx) = watch::channel(req.mode == SubagentMode::Background);
        let endpoint_key = profile.endpoint_key();
        let slot_budget = Self::background_slot_budget(&req.profile, req.parallel_capacity);

        let snapshot = SubagentSnapshot {
            call_id: req.call_id.clone(),
            session_id: session_id.clone(),
            parent_id: req.parent_session.clone(),
            description: req.description.trim().to_owned(),
            model: profile.model.clone(),
            isolation: req.isolation,
            mode: req.mode,
            status: SubagentStatus::Running,
            activity: "starting".to_owned(),
            actions: 0,
            round: 0,
            reporting: false,
            context_used: 0,
            context_window: Some(profile.context_tokens),
            total_tokens: 0,
            elapsed_ms: 0,
            finished_at_epoch_ms: None,
            summary: None,
            error: None,
        };

        {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries.push(LiveEntry {
                snapshot,
                endpoint_key: endpoint_key.clone(),
                started_at: Instant::now(),
                finished_at: None,
                cancel: cancel_tx,
                detach: detach_tx,
            });
        }
        self.bump();

        let (fg_tx, fg_rx) = if req.mode == SubagentMode::Foreground {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let manager = Arc::clone(self);
        let session_for_thread = session_id.clone();
        let detach_for_thread = detach_rx.clone();
        let started_at = Instant::now();

        std::thread::Builder::new()
            .name("builder-subagent".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let msg = format!("Failed to start subagent runtime: {err:#}");
                        manager.finalize_entry(
                            &mut child_store,
                            &session_for_thread,
                            &req.call_id,
                            &req.parent_session,
                            req.description.trim(),
                            &profile.model,
                            req.isolation,
                            SubagentStatus::Failed,
                            0,
                            0,
                            Some(profile.context_tokens),
                            0,
                            started_at.elapsed(),
                            None,
                            Some(&msg),
                            format!("ERROR: {msg}"),
                            ToolOutcome::Failed,
                            fg_tx,
                            &detach_for_thread,
                        );
                        return;
                    }
                };
                rt.block_on(async move {
                    let sem = manager.slot_semaphore(&endpoint_key, slot_budget);
                    let _slot = sem.acquire_owned().await.ok();
                    let _endpoint_guard = manager.acquire_endpoint_read_guard(&endpoint_key).await;

                    let mut worktree = match req.isolation {
                        SubagentIsolation::ReadOnly => None,
                        SubagentIsolation::Worktree => {
                            match IsolatedWorktree::create(req.workspace.root()) {
                                Ok(wt) => Some(wt),
                                Err(err) => {
                                    let msg = format!("{err:#}");
                                    manager.finalize_entry(
                                        &mut child_store,
                                        &session_for_thread,
                                        &req.call_id,
                                        &req.parent_session,
                                        req.description.trim(),
                                        &profile.model,
                                        req.isolation,
                                        SubagentStatus::Failed,
                                        0,
                                        0,
                                        Some(profile.context_tokens),
                                        0,
                                        started_at.elapsed(),
                                        None,
                                        Some(&msg),
                                        format!("ERROR: {msg}"),
                                        ToolOutcome::Failed,
                                        fg_tx,
                                        &detach_for_thread,
                                    );
                                    return;
                                }
                            }
                        }
                    };

                    let child_workspace = match &worktree {
                        Some(wt) => req.workspace.child_at(&wt.workspace_root()),
                        None => req.workspace.child_at(req.workspace.root()),
                    };
                    let child_workspace = match child_workspace {
                        Ok(ws) => ws,
                        Err(err) => {
                            let msg = format!("{err:#}");
                            manager.finalize_entry(
                                &mut child_store,
                                &session_for_thread,
                                &req.call_id,
                                &req.parent_session,
                                req.description.trim(),
                                &profile.model,
                                req.isolation,
                                SubagentStatus::Failed,
                                0,
                                0,
                                Some(profile.context_tokens),
                                0,
                                started_at.elapsed(),
                                None,
                                Some(&msg),
                                format!("ERROR: {msg}"),
                                ToolOutcome::Failed,
                                fg_tx,
                                &detach_for_thread,
                            );
                            return;
                        }
                    };

                    let child = Agent::new(
                        OwnedDelegated {
                            model: req.provider,
                            child_model: profile.model.clone(),
                            max_output_tokens: profile.max_output_tokens,
                            allowed_tools: tools,
                        },
                        profile.clone(),
                        child_workspace,
                        session_for_thread.clone(),
                        approval_mode,
                        None,
                    );

                    let context_window = child.effective_context().await;
                    manager.update_entry(&session_for_thread, |entry| {
                        entry.snapshot.context_window = Some(context_window);
                    });

                    let mut allowance = OutputAllowance::new(child.profile.max_output_tokens);
                    let mut progress = Progress::new();
                    let mgr_ref = Arc::clone(&manager);
                    let sid_ref = session_for_thread.clone();
                    let mut forward = |event: AgentEvent| {
                        if let Some(activity) = progress.observe(event, Instant::now()) {
                            let act_text = format_activity(&activity);
                            let actions = progress.actions;
                            let rounds = progress.rounds;
                            let ctx = progress.context_used;
                            let tokens = progress.total_tokens;
                            mgr_ref.update_entry(&sid_ref, |entry| {
                                entry.snapshot.actions = actions;
                                entry.snapshot.round = rounds;
                                entry.snapshot.context_used = ctx;
                                entry.snapshot.total_tokens = tokens;
                                entry.snapshot.activity = act_text;
                            });
                        }
                    };

                    let mgr_approve = Arc::clone(&manager);
                    let call_id_app = req.call_id.clone();
                    let sid_app = session_for_thread.clone();
                    let parent_app = req.parent_session.clone();
                    let desc_app = req.description.trim().to_owned();
                    let cancel_app = cancel_rx.clone();
                    let mut approve = |approval: &Approval<'_>| {
                        mgr_approve.request_approval(
                            &call_id_app,
                            &sid_app,
                            &parent_app,
                            &desc_app,
                            approval,
                            &cancel_app,
                        )
                    };

                    let mut cancel_watch = cancel_rx.clone();
                    let run_outcome = {
                        let run_fut: Pin<Box<dyn Future<Output = Result<()>> + '_>> =
                            Box::pin(child.run_until(
                                &mut child_store,
                                &mut forward,
                                &mut approve,
                                BudgetEnd::Report,
                                &mut allowance,
                            ));
                        tokio::select! {
                            res = run_fut => Some(res),
                            _ = wait_cancelled(&mut cancel_watch) => None,
                        }
                    };

                    let was_stopped = run_outcome.is_none() || *cancel_rx.borrow();
                    if was_stopped {
                        if let Some(wt) = worktree.as_mut() {
                            let _ = wt.cleanup();
                        }
                        let msg = "Stopped by user".to_owned();
                        manager.finalize_entry(
                            &mut child_store,
                            &session_for_thread,
                            &req.call_id,
                            &req.parent_session,
                            req.description.trim(),
                            &profile.model,
                            req.isolation,
                            SubagentStatus::Stopped,
                            progress.actions,
                            progress.context_used,
                            Some(context_window),
                            progress.total_tokens,
                            started_at.elapsed(),
                            None,
                            Some(&msg),
                            format!("Subagent stopped by user · {}", req.description.trim()),
                            ToolOutcome::Failed,
                            fg_tx,
                            &detach_for_thread,
                        );
                        return;
                    }

                    manager.update_entry(&session_for_thread, |entry| {
                        entry.snapshot.reporting = true;
                        entry.snapshot.activity = "writing report".to_owned();
                    });

                    let written = match run_outcome.unwrap() {
                        Ok(()) => match final_answer(
                            &child_store.messages(&session_for_thread).unwrap_or_default(),
                        ) {
                            Some(answer) => Ok(answer),
                            None => {
                                child
                                    .report(&mut child_store, &mut forward, &mut allowance)
                                    .await
                            }
                        },
                        Err(stopped) => child
                            .report(&mut child_store, &mut forward, &mut allowance)
                            .await
                            .with_context(|| format!("its run had stopped: {stopped:#}")),
                    };

                    let calls = progress.actions;
                    let ctx_used = progress.context_used;
                    let total_tokens = progress.total_tokens;

                    let (status, report_text, tool_outcome, summary, error_text) = match worktree.as_mut() {
                        None => match written {
                            Ok(report) => {
                                let trimmed = report.trim();
                                let full = format!(
                                    "Subagent report · {} · {calls} tool calls · session {}\n\n{}",
                                    req.description.trim(),
                                    &session_for_thread[..8.min(session_for_thread.len())],
                                    clip(trimmed, MAX_REPORT_BYTES)
                                );
                                (
                                    SubagentStatus::Completed,
                                    full,
                                    ToolOutcome::Succeeded,
                                    Some(excerpt(trimmed)),
                                    None,
                                )
                            }
                            Err(err) if calls > 0 => {
                                let history = child_store
                                    .history_messages(&session_for_thread)
                                    .unwrap_or_default();
                                let body = clip(
                                    &evidence(
                                        req.description.trim(),
                                        &session_for_thread,
                                        calls,
                                        &format!("{err:#}"),
                                        &history,
                                    ),
                                    MAX_REPORT_BYTES,
                                );
                                (
                                    SubagentStatus::Failed,
                                    body,
                                    ToolOutcome::Failed,
                                    None,
                                    Some(format!("{err:#}")),
                                )
                            }
                            Err(err) => {
                                let msg = format!("{err:#}");
                                (
                                    SubagentStatus::Failed,
                                    format!("ERROR: Subagent stopped before reporting: {msg}"),
                                    ToolOutcome::Failed,
                                    None,
                                    Some(msg),
                                )
                            }
                        },
                        Some(wt) => {
                            let changed_files = wt.changed_files().unwrap_or_default();
                            let raw_diff = wt.diff().unwrap_or_default();
                            let redacted_diff =
                                builder_tools::security::redact::redact_secrets(&raw_diff);
                            let finished = written.is_ok();
                            let (prefix, summary_body, err_msg) = match written {
                                Ok(report) => (
                                    "Subagent report",
                                    clip(report.trim(), MAX_REPORT_BYTES),
                                    None,
                                ),
                                Err(err) if calls > 0 || !changed_files.is_empty() => {
                                    let history = child_store
                                        .history_messages(&session_for_thread)
                                        .unwrap_or_default();
                                    (
                                        builder_tools::SUBAGENT_EVIDENCE,
                                        evidence(
                                            req.description.trim(),
                                            &session_for_thread,
                                            calls,
                                            &format!("{err:#}"),
                                            &history,
                                        ),
                                        Some(format!("{err:#}")),
                                    )
                                }
                                Err(err) => {
                                    let _ = wt.cleanup();
                                    let msg = format!("{err:#}");
                                    manager.finalize_entry(
                                        &mut child_store,
                                        &session_for_thread,
                                        &req.call_id,
                                        &req.parent_session,
                                        req.description.trim(),
                                        &profile.model,
                                        req.isolation,
                                        SubagentStatus::Failed,
                                        calls,
                                        ctx_used,
                                        Some(context_window),
                                        total_tokens,
                                        started_at.elapsed(),
                                        None,
                                        Some(&msg),
                                        format!("ERROR: Worktree subagent stopped before reporting: {msg}"),
                                        ToolOutcome::Failed,
                                        fg_tx,
                                        &detach_for_thread,
                                    );
                                    return;
                                }
                            };
                            let apply = if !req.apply_patch || changed_files.is_empty() {
                                ApplyOutcome::default()
                            } else if finished {
                                apply_worktree_changes(
                                    &req.workspace,
                                    &req.parent_session,
                                    &mut child_store,
                                    wt,
                                )
                                .await
                            } else {
                                ApplyOutcome {
                                    error: Some(anyhow::anyhow!(
                                        "the subagent stopped before reporting, so its unfinished changes were not applied"
                                    )),
                                    ..ApplyOutcome::default()
                                }
                            };
                            let mut warnings = apply.warnings.clone();
                            if let Err(error) = wt.cleanup() {
                                warnings.push(format!(
                                    "Worktree cleanup failed ({error:#}); remove {} manually.",
                                    wt.path().display()
                                ));
                            }
                            let outcome = match (&apply.error, apply.applied.is_empty()) {
                                (_, false) => ToolOutcome::Changed,
                                (Some(_), true) => ToolOutcome::Failed,
                                (None, true) => ToolOutcome::Succeeded,
                            };
                            let report = WorktreeReport {
                                header_prefix: prefix,
                                description: req.description.trim(),
                                calls,
                                session: &session_for_thread,
                                summary: &summary_body,
                                changed_files: &changed_files,
                                diff: &redacted_diff,
                                apply: describe_apply(req.apply_patch, &changed_files, &apply),
                                warnings: &warnings,
                            };
                            let rendered = clip(&report.render(), MAX_WORKTREE_REPORT_BYTES);
                            let st = if finished && apply.error.is_none() {
                                SubagentStatus::Completed
                            } else {
                                SubagentStatus::Failed
                            };
                            let err_out = err_msg.or_else(|| apply.error.as_ref().map(|e| format!("{e:#}")));
                            (st, rendered, outcome, Some(excerpt(&summary_body)), err_out)
                        }
                    };

                    manager.finalize_entry(
                        &mut child_store,
                        &session_for_thread,
                        &req.call_id,
                        &req.parent_session,
                        req.description.trim(),
                        &profile.model,
                        req.isolation,
                        status,
                        calls,
                        ctx_used,
                        Some(context_window),
                        total_tokens,
                        started_at.elapsed(),
                        summary.as_deref(),
                        error_text.as_deref(),
                        report_text,
                        tool_outcome,
                        fg_tx,
                        &detach_for_thread,
                    );
                });
            })
            .context("Failed to spawn subagent worker thread")?;

        Ok((session_id, fg_rx, detach_rx))
    }

    /// Send a follow-up user message to an existing child subagent session and
    /// run a background turn on it (used from the transcript viewer).
    #[allow(clippy::too_many_arguments)]
    pub fn send_followup_message<S: Repositories + Send + 'static>(
        self: &Arc<Self>,
        mut child_store: S,
        parent_session: String,
        child_session: String,
        description: String,
        message: String,
        profile: Profile,
        workspace: Workspace,
        provider: Box<dyn DynProvider + Send + Sync>,
    ) -> Result<()> {
        ensure!(!message.trim().is_empty(), "Message is empty");
        child_store.append(&child_session, &Message::text(Role::User, &message))?;

        let mut child_profile = profile.clone();
        child_profile.auto_compact = false;
        child_profile.pipeline.enabled = false;
        child_profile.pipeline.todos = false;
        child_profile.pipeline.subagents = false;

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (detach_tx, detach_rx) = watch::channel(true);
        let endpoint_key = child_profile.endpoint_key();
        let started_at = Instant::now();
        let call_id = format!("followup-{}", &uuid::Uuid::new_v4().to_string()[..8]);

        {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = entries
                .iter_mut()
                .find(|e| e.snapshot.session_id == child_session)
            {
                existing.snapshot.status = SubagentStatus::Running;
                existing.snapshot.mode = SubagentMode::Background;
                existing.snapshot.activity = "answering follow-up".to_owned();
                existing.snapshot.reporting = false;
                existing.snapshot.error = None;
                existing.finished_at = None;
                existing.started_at = started_at;
                existing.cancel = cancel_tx;
                existing.detach = detach_tx;
            } else {
                entries.push(LiveEntry {
                    snapshot: SubagentSnapshot {
                        call_id: call_id.clone(),
                        session_id: child_session.clone(),
                        parent_id: parent_session.clone(),
                        description: description.clone(),
                        model: child_profile.model.clone(),
                        isolation: SubagentIsolation::ReadOnly,
                        mode: SubagentMode::Background,
                        status: SubagentStatus::Running,
                        activity: "answering follow-up".to_owned(),
                        actions: 0,
                        round: 0,
                        reporting: false,
                        context_used: 0,
                        context_window: Some(child_profile.context_tokens),
                        total_tokens: 0,
                        elapsed_ms: 0,
                        finished_at_epoch_ms: None,
                        summary: None,
                        error: None,
                    },
                    endpoint_key: endpoint_key.clone(),
                    started_at,
                    finished_at: None,
                    cancel: cancel_tx,
                    detach: detach_tx,
                });
            }
        }
        self.bump();

        let manager = Arc::clone(self);
        std::thread::Builder::new()
            .name("builder-subagent-msg".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                    let _guard = manager.acquire_endpoint_read_guard(&endpoint_key).await;
                    let child_ws = match workspace.child_at(workspace.root()) {
                        Ok(ws) => ws,
                        Err(_) => return,
                    };
                    let child = Agent::new(
                        OwnedDelegated {
                            model: provider,
                            child_model: child_profile.model.clone(),
                            max_output_tokens: child_profile.max_output_tokens,
                            allowed_tools: &INSPECTION_TOOLS[..],
                        },
                        child_profile.clone(),
                        child_ws,
                        child_session.clone(),
                        ApprovalMode::ReadOnly,
                        None,
                    );
                    let context_window = child.effective_context().await;
                    let mut allowance = OutputAllowance::new(child.profile.max_output_tokens);
                    let mut progress = Progress::new();
                    let mgr_ref = Arc::clone(&manager);
                    let sid_ref = child_session.clone();
                    let mut forward = |event: AgentEvent| {
                        if let Some(activity) = progress.observe(event, Instant::now()) {
                            let act_text = format_activity(&activity);
                            let actions = progress.actions;
                            let rounds = progress.rounds;
                            let ctx = progress.context_used;
                            let tokens = progress.total_tokens;
                            mgr_ref.update_entry(&sid_ref, |entry| {
                                entry.snapshot.actions = actions;
                                entry.snapshot.round = rounds;
                                entry.snapshot.context_used = ctx;
                                entry.snapshot.total_tokens = tokens;
                                entry.snapshot.activity = act_text;
                            });
                        }
                    };
                    let mut nobody = |_: &Approval<'_>| false;
                    let mut cancel_watch = cancel_rx.clone();
                    let outcome = {
                        let run_fut: Pin<Box<dyn Future<Output = Result<()>> + '_>> =
                            Box::pin(child.run_until(
                                &mut child_store,
                                &mut forward,
                                &mut nobody,
                                BudgetEnd::Report,
                                &mut allowance,
                            ));
                        tokio::select! {
                            res = run_fut => Some(res),
                            _ = wait_cancelled(&mut cancel_watch) => None,
                        }
                    };
                    let (status, summary, error, report) = match outcome {
                        None => (
                            SubagentStatus::Stopped,
                            None,
                            Some("Stopped by user".to_owned()),
                            format!("Subagent stopped by user · {description}"),
                        ),
                        Some(Ok(())) => {
                            let answer = final_answer(
                                &child_store.messages(&child_session).unwrap_or_default(),
                            )
                            .unwrap_or_default();
                            (
                                SubagentStatus::Completed,
                                Some(excerpt(&answer)),
                                None,
                                format!(
                                    "Subagent follow-up · {description} · session {}\n\n{}",
                                    &child_session[..8.min(child_session.len())],
                                    clip(answer.trim(), MAX_REPORT_BYTES)
                                ),
                            )
                        }
                        Some(Err(err)) => {
                            let msg = format!("{err:#}");
                            (
                                SubagentStatus::Failed,
                                None,
                                Some(msg.clone()),
                                format!("ERROR: Subagent follow-up failed: {msg}"),
                            )
                        }
                    };
                    manager.finalize_entry(
                        &mut child_store,
                        &child_session,
                        &call_id,
                        &parent_session,
                        &description,
                        &child_profile.model,
                        SubagentIsolation::ReadOnly,
                        status,
                        progress.actions,
                        progress.context_used,
                        Some(context_window),
                        progress.total_tokens,
                        started_at.elapsed(),
                        summary.as_deref(),
                        error.as_deref(),
                        report,
                        if status == SubagentStatus::Completed {
                            ToolOutcome::Succeeded
                        } else {
                            ToolOutcome::Failed
                        },
                        None,
                        &detach_rx,
                    );
                });
            })
            .context("Failed to spawn subagent follow-up thread")?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_entry<S: Repositories>(
        &self,
        child_store: &mut S,
        session_id: &str,
        call_id: &str,
        parent_id: &str,
        description: &str,
        model: &str,
        isolation: SubagentIsolation,
        status: SubagentStatus,
        actions: usize,
        context_used: usize,
        context_window: Option<usize>,
        total_tokens: u64,
        elapsed: Duration,
        summary: Option<&str>,
        error: Option<&str>,
        report: String,
        tool_outcome: ToolOutcome,
        fg_tx: Option<oneshot::Sender<ForegroundWaitOutcome>>,
        detach_rx: &watch::Receiver<bool>,
    ) {
        let elapsed_ms = elapsed.as_millis() as u64;
        let detached = *detach_rx.borrow();
        if detached {
            let _ = child_store.update_subagent_mode(session_id, SubagentMode::Background);
        }
        let finish_meta = SubagentFinishMeta {
            status,
            actions,
            context_used,
            context_window,
            total_tokens,
            elapsed_ms,
            summary,
            error,
        };
        let _ = child_store.finish_subagent(session_id, &finish_meta);

        let now_instant = Instant::now();
        let now_epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        self.update_entry(session_id, |entry| {
            entry.snapshot.status = status;
            entry.snapshot.actions = actions;
            entry.snapshot.context_used = context_used;
            entry.snapshot.context_window = context_window;
            entry.snapshot.total_tokens = total_tokens;
            entry.snapshot.elapsed_ms = elapsed_ms;
            entry.snapshot.finished_at_epoch_ms = Some(now_epoch_ms);
            entry.snapshot.summary = summary.map(str::to_owned);
            entry.snapshot.error = error.map(str::to_owned);
            entry.snapshot.activity = match status {
                SubagentStatus::Completed => "done".to_owned(),
                SubagentStatus::Failed => "failed".to_owned(),
                SubagentStatus::Stopped => "stopped".to_owned(),
                _ => entry.snapshot.activity.clone(),
            };
            entry.finished_at = Some(now_instant);
        });

        let delivered_fg = if !detached {
            if let Some(tx) = fg_tx {
                tx.send(ForegroundWaitOutcome {
                    output: report.clone(),
                    outcome: tool_outcome,
                    detached_to_background: false,
                })
                .is_ok()
            } else {
                false
            }
        } else {
            false
        };

        if !delivered_fg {
            let mut queue = self.completions.lock().unwrap_or_else(|e| e.into_inner());
            queue.push_back(SubagentCompletion {
                call_id: call_id.to_owned(),
                session_id: session_id.to_owned(),
                parent_id: parent_id.to_owned(),
                description: description.to_owned(),
                model: model.to_owned(),
                isolation,
                status,
                actions,
                context_used,
                context_window,
                total_tokens,
                elapsed_ms,
                report,
            });
            self.bump();
        }
    }
}

fn live_snapshot(entry: &LiveEntry) -> SubagentSnapshot {
    let mut snap = entry.snapshot.clone();
    if snap.status.is_active() {
        snap.elapsed_ms = entry.started_at.elapsed().as_millis() as u64;
    }
    snap
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

fn excerpt(text: &str) -> String {
    let one_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if one_line.len() <= SUMMARY_EXCERPT_BYTES {
        one_line.to_owned()
    } else {
        let mut end = SUMMARY_EXCERPT_BYTES;
        while end > 0 && !one_line.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &one_line[..end])
    }
}

/// Human-readable one-line summary of a subagent's current activity.
pub fn format_activity(activity: &SubagentActivity) -> String {
    match activity {
        SubagentActivity::Tool { name, detail } if detail.is_empty() => name.clone(),
        SubagentActivity::Tool { name, detail } => format!("{name} {detail}"),
        SubagentActivity::Waiting => "waiting".to_owned(),
        SubagentActivity::Reading { processed, total } if *total > 0 => {
            format!("reading prompt ({processed}/{total})")
        }
        SubagentActivity::Reading { .. } => "reading prompt".to_owned(),
        SubagentActivity::Thinking => "thinking".to_owned(),
        SubagentActivity::Preparing => "preparing tool".to_owned(),
        SubagentActivity::Writing => "writing".to_owned(),
        SubagentActivity::Compacting { fraction } => {
            format!("compacting {}%", (fraction * 100.0).round() as usize)
        }
    }
}

/// Format one or more completed background subagent reports into the automatic
/// follow-up message delivered to the parent agent.
pub fn format_completion_prompt(completions: &[SubagentCompletion]) -> String {
    let mut out = String::new();
    for (idx, item) in completions.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n---\n\n");
        }
        let secs = item.elapsed_ms / 1000;
        let status = match item.status {
            SubagentStatus::Completed => "completed",
            SubagentStatus::Failed => "failed",
            SubagentStatus::Stopped => "stopped",
            _ => "finished",
        };
        out.push_str(&format!(
            "[Background subagent {status}: {} · session {} · {} actions · {} tokens · {}s]\n\n{}",
            item.description,
            &item.session_id[..8.min(item.session_id.len())],
            item.actions,
            item.total_tokens,
            secs,
            item.report
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_slot_budget_reserves_one_slot_for_main_when_capacity_allows() {
        let profile = Profile::default();
        assert_eq!(
            SubagentManager::background_slot_budget(&profile, Some(4)),
            3
        );
        assert_eq!(
            SubagentManager::background_slot_budget(&profile, Some(2)),
            1
        );
        assert_eq!(
            SubagentManager::background_slot_budget(&profile, Some(1)),
            1
        );
        assert_eq!(SubagentManager::background_slot_budget(&profile, None), 3);
    }

    #[test]
    fn panel_snapshots_hide_completed_and_keep_recent_failures() {
        let manager = SubagentManager::new(true);
        let now = Instant::now();
        {
            let mut entries = manager.entries.lock().unwrap();
            let make = |id: &str, status: SubagentStatus, finished_at: Option<Instant>| {
                let (cancel, _) = watch::channel(false);
                let (detach, _) = watch::channel(true);
                LiveEntry {
                    snapshot: SubagentSnapshot {
                        call_id: id.into(),
                        session_id: format!("sess-{id}"),
                        parent_id: "parent-1".into(),
                        description: format!("task {id}"),
                        model: "test-model".into(),
                        isolation: SubagentIsolation::ReadOnly,
                        mode: SubagentMode::Background,
                        status,
                        activity: "working".into(),
                        actions: 2,
                        round: 1,
                        reporting: false,
                        context_used: 1200,
                        context_window: Some(64000),
                        total_tokens: 1500,
                        elapsed_ms: 1000,
                        finished_at_epoch_ms: None,
                        summary: None,
                        error: None,
                    },
                    endpoint_key: "http://localhost:8080".into(),
                    started_at: now,
                    finished_at,
                    cancel,
                    detach,
                }
            };
            entries.push(make("run", SubagentStatus::Running, None));
            entries.push(make("ok", SubagentStatus::Completed, Some(now)));
            entries.push(make("fail-recent", SubagentStatus::Failed, Some(now)));
            entries.push(make(
                "fail-old",
                SubagentStatus::Stopped,
                now.checked_sub(Duration::from_secs(35)),
            ));
        }
        let panel = manager.panel_snapshots(Some("parent-1"));
        let ids: Vec<_> = panel.iter().map(|s| s.call_id.as_str()).collect();
        assert_eq!(ids, vec!["run", "fail-recent"]);
    }

    #[test]
    fn background_all_foreground_promotes_only_active_foreground_agents() {
        let manager = SubagentManager::new(false);
        let (cancel, _) = watch::channel(false);
        let (detach, detach_rx) = watch::channel(false);
        {
            let mut entries = manager.entries.lock().unwrap();
            entries.push(LiveEntry {
                snapshot: SubagentSnapshot {
                    call_id: "c1".into(),
                    session_id: "s1".into(),
                    parent_id: "p1".into(),
                    description: "explore".into(),
                    model: "m".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    mode: SubagentMode::Foreground,
                    status: SubagentStatus::Running,
                    activity: "reading".into(),
                    actions: 0,
                    round: 1,
                    reporting: false,
                    context_used: 0,
                    context_window: None,
                    total_tokens: 0,
                    elapsed_ms: 0,
                    finished_at_epoch_ms: None,
                    summary: None,
                    error: None,
                },
                endpoint_key: "ep".into(),
                started_at: Instant::now(),
                finished_at: None,
                cancel,
                detach,
            });
        }
        assert!(manager.has_foreground());
        assert_eq!(manager.background_all_foreground(), 1);
        assert!(!manager.has_foreground());
        assert!(*detach_rx.borrow());
    }
}
