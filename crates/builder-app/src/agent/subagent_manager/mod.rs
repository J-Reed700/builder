//! Background and foreground subagent lifecycle manager.
//!
//! Owns the live state of running and recently finished subagents, delegates
//! per-endpoint concurrency and `llama-gate` model-switch coordination to
//! [`endpoint::EndpointCoordinator`], delegates permission routing to
//! [`approvals::ApprovalBroker`], promotes foreground subagents to background
//! on Ctrl+B, recovers crashed worker threads via RAII guards, and delivers
//! completion reports for automatic parent follow-up turns.
mod approvals;
mod endpoint;

pub use approvals::SubagentApprovalRequest;
pub use endpoint::{EndpointSwitchDecision, EndpointSwitchPermit, ResolvedSubagentModel};

use approvals::{ApprovalBroker, ApprovalRequestMeta};
use endpoint::{EndpointCoordinator, EndpointRunGuard};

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
        SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentRepository, SubagentStartMeta,
        SubagentStatus,
    },
};
use builder_provider::{DynProvider, Event, Provider};
use builder_tools::Workspace;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    any::Any,
    collections::VecDeque,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{oneshot, watch};

/// Failed or stopped subagents remain visible in the live panel for 30 seconds
/// (matching Claude Code's agent panel retention). Succeeded agents disappear
/// from the live panel immediately and remain accessible in `/tasks`.
pub const FAILED_PANEL_RETENTION: Duration = Duration::from_secs(30);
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
    pub gate_active: bool,
}

/// Request parameters for sending a follow-up message to an existing subagent
/// child session.
pub struct FollowupSubagentRequest {
    pub parent_session: String,
    pub child_session: String,
    pub description: String,
    pub message: String,
    pub profile: Profile,
    pub workspace: Workspace,
    pub provider: Box<dyn DynProvider + Send + Sync>,
    pub parallel_capacity: Option<usize>,
    pub gate_active: bool,
}

struct LiveEntry {
    snapshot: SubagentSnapshot,
    started_at: Instant,
    finished_at: Option<Instant>,
    cancel: watch::Sender<bool>,
    detach: watch::Sender<bool>,
}

struct FinalizePayload<'a> {
    session_id: &'a str,
    call_id: &'a str,
    parent_id: &'a str,
    description: &'a str,
    model: &'a str,
    isolation: SubagentIsolation,
    status: SubagentStatus,
    actions: usize,
    context_used: usize,
    context_window: Option<usize>,
    total_tokens: u64,
    elapsed: Duration,
    summary: Option<&'a str>,
    error: Option<&'a str>,
    report: String,
    tool_outcome: ToolOutcome,
}

/// RAII guard installed on every subagent worker thread. Guarantees that even
/// on an unexpected panic or early return, the live entry transitions to
/// `SubagentStatus::Failed`, pending approvals are purged, endpoint run
/// tracking is released, and either the foreground caller or the background
/// completion queue receives an explicit failure report.
struct ActiveWorkerGuard {
    manager: Arc<SubagentManager>,
    session_id: String,
    call_id: String,
    parent_id: String,
    description: String,
    model: String,
    isolation: SubagentIsolation,
    context_window: Option<usize>,
    started_at: Instant,
    fg_tx: Option<oneshot::Sender<ForegroundWaitOutcome>>,
    detach_rx: watch::Receiver<bool>,
    _endpoint_run: EndpointRunGuard,
    disarmed: bool,
}

impl ActiveWorkerGuard {
    fn take_fg_tx(&mut self) -> Option<oneshot::Sender<ForegroundWaitOutcome>> {
        self.fg_tx.take()
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let msg = "Subagent worker crashed unexpectedly";
        let report = format!("ERROR: {msg} · {}", self.description);
        self.manager.finalize_in_memory(
            FinalizePayload {
                session_id: &self.session_id,
                call_id: &self.call_id,
                parent_id: &self.parent_id,
                description: &self.description,
                model: &self.model,
                isolation: self.isolation,
                status: SubagentStatus::Failed,
                actions: 0,
                context_used: 0,
                context_window: self.context_window,
                total_tokens: 0,
                elapsed: self.started_at.elapsed(),
                summary: None,
                error: Some(msg),
                report,
                tool_outcome: ToolOutcome::Failed,
            },
            self.fg_tx.take(),
            &self.detach_rx,
        );
    }
}

/// Owned, `'static` counterpart to `Delegated<'a>` for subagents running on
/// their own background thread.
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
    approvals: ApprovalBroker,
    endpoints: EndpointCoordinator,
    version: AtomicU64,
}

impl SubagentManager {
    pub fn new(background_by_default: bool) -> Arc<Self> {
        Arc::new(Self {
            background_by_default,
            entries: Mutex::new(Vec::new()),
            completions: Mutex::new(VecDeque::new()),
            approvals: ApprovalBroker::new(),
            endpoints: EndpointCoordinator::new(),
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
        self.endpoints.active_on_endpoint(endpoint_key)
    }

    /// Whether `endpoint_key` has been observed as a single-model `llama-gate`
    /// endpoint.
    pub fn is_endpoint_gate_managed(&self, endpoint_key: &str) -> bool {
        self.endpoints.is_gate_managed(endpoint_key)
    }

    /// Resolve which model a background subagent should use on `endpoint_key`
    /// without swapping a `llama-gate` server away from its loaded model.
    pub fn resolve_subagent_model(
        &self,
        endpoint_key: &str,
        requested_model: &str,
        gate_active: bool,
        gate_loaded_model: Option<&str>,
    ) -> ResolvedSubagentModel {
        self.endpoints.resolve_subagent_model(
            endpoint_key,
            requested_model,
            gate_active,
            gate_loaded_model,
        )
    }

    /// Non-blocking check before a same-endpoint routed model switch. Defers
    /// cleanly instead of hanging when a `llama-gate` endpoint has active
    /// subagents running on another model.
    pub fn try_begin_endpoint_switch(
        &self,
        endpoint_key: &str,
        to_model: &str,
        gate_active: bool,
        gate_loaded_model: Option<&str>,
    ) -> EndpointSwitchDecision {
        self.endpoints
            .try_begin_switch(endpoint_key, to_model, gate_active, gate_loaded_model)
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

    /// Stop a single active subagent belonging to `parent_id` by exact
    /// `session_id` or `call_id` match. Never matches across chats and never
    /// matches prefixes. Immediately purges any pending approval for that
    /// subagent so no stale prompt can be shown.
    pub fn stop(&self, parent_id: &str, id: &str) -> bool {
        if parent_id.is_empty() || id.is_empty() {
            return false;
        }
        let target_session = {
            let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries
                .iter()
                .find(|entry| {
                    entry.snapshot.status.is_active()
                        && entry.snapshot.parent_id == parent_id
                        && (entry.snapshot.session_id == id || entry.snapshot.call_id == id)
                })
                .map(|entry| {
                    let _ = entry.cancel.send(true);
                    entry.snapshot.session_id.clone()
                })
        };
        if let Some(session_id) = target_session {
            self.approvals.cancel_for_session(&session_id);
            self.bump();
            true
        } else {
            false
        }
    }

    /// Cancel all active subagents (e.g. on process shutdown) and purge all
    /// pending approval prompts.
    pub fn stop_all(&self) {
        {
            let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            for entry in entries.iter() {
                if entry.snapshot.status.is_active() {
                    let _ = entry.cancel.send(true);
                }
            }
        }
        self.approvals.cancel_all();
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

    /// Put taken completions back at the front of the queue, in their order:
    /// their delivery failed, and they are tried again later.
    pub fn requeue(&self, items: Vec<SubagentCompletion>) {
        if items.is_empty() {
            return;
        }
        let mut queue = self.completions.lock().unwrap_or_else(|e| e.into_inner());
        for item in items.into_iter().rev() {
            queue.push_front(item);
        }
        drop(queue);
        self.bump();
    }

    pub fn has_pending_approval(&self, parent_id: Option<&str>) -> bool {
        self.approvals.has_pending(parent_id)
    }

    pub fn take_approval(&self, parent_id: Option<&str>) -> Option<SubagentApprovalRequest> {
        let req = self.approvals.take_next(parent_id)?;
        self.bump();
        Some(req)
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
        self: &Arc<Self>,
        meta: ApprovalRequestMeta<'_>,
        approval: &Approval<'_>,
        cancel_rx: &watch::Receiver<bool>,
    ) -> bool {
        self.update_entry(meta.session_id, |entry| {
            entry.snapshot.status = SubagentStatus::WaitingApproval;
            entry.snapshot.activity =
                format!("waiting for approval: {}", approval.action.tool_name());
        });
        let mgr_bump = Arc::clone(self);
        let allowed = self
            .approvals
            .request(meta, approval, cancel_rx, move || mgr_bump.bump());
        self.update_entry(meta.session_id, |entry| {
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

        let endpoint_key = profile.endpoint_key();
        let endpoint_run =
            self.endpoints
                .register_run(&endpoint_key, &profile.model, req.gate_active)?;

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
        let slot_budget = Self::background_slot_budget(&req.profile, req.parallel_capacity);
        let started_at = Instant::now();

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
                started_at,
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
        let guard = ActiveWorkerGuard {
            manager: Arc::clone(self),
            session_id: session_id.clone(),
            call_id: req.call_id.clone(),
            parent_id: req.parent_session.clone(),
            description: req.description.trim().to_owned(),
            model: profile.model.clone(),
            isolation: req.isolation,
            context_window: Some(profile.context_tokens),
            started_at,
            fg_tx,
            detach_rx: detach_for_thread.clone(),
            _endpoint_run: endpoint_run,
            disarmed: false,
        };

        let spawn_result = std::thread::Builder::new()
            .name("builder-subagent".into())
            .spawn(move || {
                let mut guard = guard;
                let panic_result = catch_unwind(AssertUnwindSafe(|| {
                    run_spawned_worker(
                        &manager,
                        &mut child_store,
                        &mut guard,
                        req.provider,
                        SpawnWorkerContext {
                            session_id: &session_for_thread,
                            call_id: &req.call_id,
                            parent_session: &req.parent_session,
                            description: req.description.trim(),
                            isolation: req.isolation,
                            apply_patch: req.apply_patch,
                            profile: &profile,
                            workspace: &req.workspace,
                            tools,
                            approval_mode,
                            endpoint_key: &endpoint_key,
                            slot_budget,
                            started_at,
                            cancel_rx,
                            detach_rx: &detach_for_thread,
                        },
                    );
                }));
                if let Err(payload) = panic_result {
                    let msg = format!("Subagent worker crashed: {}", panic_message(&payload));
                    let fg_tx = guard.take_fg_tx();
                    guard.disarm();
                    manager.finalize_entry(
                        &mut child_store,
                        FinalizePayload {
                            session_id: &session_for_thread,
                            call_id: &req.call_id,
                            parent_id: &req.parent_session,
                            description: req.description.trim(),
                            model: &profile.model,
                            isolation: req.isolation,
                            status: SubagentStatus::Failed,
                            actions: 0,
                            context_used: 0,
                            context_window: Some(profile.context_tokens),
                            total_tokens: 0,
                            elapsed: started_at.elapsed(),
                            summary: None,
                            error: Some(&msg),
                            report: format!("ERROR: {msg}"),
                            tool_outcome: ToolOutcome::Failed,
                        },
                        fg_tx,
                        &detach_for_thread,
                    );
                }
            });

        if let Err(err) = spawn_result {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries.retain(|e| e.snapshot.session_id != session_id);
            self.bump();
            return Err(err).context("Failed to spawn subagent worker thread");
        }

        Ok((session_id, fg_rx, detach_rx))
    }

    /// Send a follow-up user message to an existing child subagent session and
    /// run a background turn on it (used from the transcript viewer).
    pub fn send_followup_message<S: Repositories + Send + 'static>(
        self: &Arc<Self>,
        mut child_store: S,
        req: FollowupSubagentRequest,
    ) -> Result<()> {
        ensure!(!req.message.trim().is_empty(), "Message is empty");

        let mut child_profile = req.profile.clone();
        child_profile.auto_compact = false;
        child_profile.pipeline.enabled = false;
        child_profile.pipeline.todos = false;
        child_profile.pipeline.subagents = false;

        let endpoint_key = child_profile.endpoint_key();
        let endpoint_run =
            self.endpoints
                .register_run(&endpoint_key, &child_profile.model, req.gate_active)?;

        child_store.append(&req.child_session, &Message::text(Role::User, &req.message))?;

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (detach_tx, detach_rx) = watch::channel(true);
        let started_at = Instant::now();
        let call_id = format!("followup-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let slot_budget = Self::background_slot_budget(&req.profile, req.parallel_capacity);

        {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = entries
                .iter_mut()
                .find(|e| e.snapshot.session_id == req.child_session)
            {
                existing.snapshot.status = SubagentStatus::Running;
                existing.snapshot.mode = SubagentMode::Background;
                existing.snapshot.model = child_profile.model.clone();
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
                        session_id: req.child_session.clone(),
                        parent_id: req.parent_session.clone(),
                        description: req.description.clone(),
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
                    started_at,
                    finished_at: None,
                    cancel: cancel_tx,
                    detach: detach_tx,
                });
            }
        }
        self.bump();

        let manager = Arc::clone(self);
        let child_session = req.child_session.clone();
        let parent_session = req.parent_session.clone();
        let description = req.description.clone();
        let model_name = child_profile.model.clone();
        let context_tokens = child_profile.context_tokens;
        let guard = ActiveWorkerGuard {
            manager: Arc::clone(self),
            session_id: child_session.clone(),
            call_id: call_id.clone(),
            parent_id: parent_session.clone(),
            description: description.clone(),
            model: model_name.clone(),
            isolation: SubagentIsolation::ReadOnly,
            context_window: Some(context_tokens),
            started_at,
            fg_tx: None,
            detach_rx: detach_rx.clone(),
            _endpoint_run: endpoint_run,
            disarmed: false,
        };

        let spawn_result = std::thread::Builder::new()
            .name("builder-subagent-msg".into())
            .spawn(move || {
                let mut guard = guard;
                let panic_result = catch_unwind(AssertUnwindSafe(|| {
                    run_followup_worker(
                        &manager,
                        &mut child_store,
                        &mut guard,
                        FollowupWorkerContext {
                            child_session: &child_session,
                            call_id: &call_id,
                            parent_session: &parent_session,
                            description: &description,
                            child_profile: &child_profile,
                            workspace: &req.workspace,
                            provider: req.provider,
                            endpoint_key: &endpoint_key,
                            slot_budget,
                            started_at,
                            cancel_rx,
                            detach_rx: &detach_rx,
                        },
                    );
                }));
                if let Err(payload) = panic_result {
                    let msg = format!(
                        "Subagent follow-up worker crashed: {}",
                        panic_message(&payload)
                    );
                    guard.disarm();
                    manager.finalize_entry(
                        &mut child_store,
                        FinalizePayload {
                            session_id: &child_session,
                            call_id: &call_id,
                            parent_id: &parent_session,
                            description: &description,
                            model: &model_name,
                            isolation: SubagentIsolation::ReadOnly,
                            status: SubagentStatus::Failed,
                            actions: 0,
                            context_used: 0,
                            context_window: Some(context_tokens),
                            total_tokens: 0,
                            elapsed: started_at.elapsed(),
                            summary: None,
                            error: Some(&msg),
                            report: format!("ERROR: {msg}"),
                            tool_outcome: ToolOutcome::Failed,
                        },
                        None,
                        &detach_rx,
                    );
                }
            });

        if let Err(err) = spawn_result {
            self.update_entry(&req.child_session, |entry| {
                entry.snapshot.status = SubagentStatus::Failed;
                entry.snapshot.error = Some(format!("Failed to spawn worker thread: {err}"));
                entry.snapshot.activity = "failed".to_owned();
                entry.finished_at = Some(Instant::now());
            });
            return Err(err).context("Failed to spawn subagent follow-up thread");
        }
        Ok(())
    }

    fn finalize_entry<S: Repositories>(
        &self,
        child_store: &mut S,
        payload: FinalizePayload<'_>,
        fg_tx: Option<oneshot::Sender<ForegroundWaitOutcome>>,
        detach_rx: &watch::Receiver<bool>,
    ) {
        let elapsed_ms = payload.elapsed.as_millis() as u64;
        if *detach_rx.borrow() {
            let _ = child_store.update_subagent_mode(payload.session_id, SubagentMode::Background);
        }
        let finish_meta = SubagentFinishMeta {
            status: payload.status,
            actions: payload.actions,
            context_used: payload.context_used,
            context_window: payload.context_window,
            total_tokens: payload.total_tokens,
            elapsed_ms,
            summary: payload.summary,
            error: payload.error,
            report: Some(&payload.report),
        };
        // Saved undelivered: a report queued for the parent stays so until
        // it is in the parent's journal, so a restart finds it again.
        let _ = child_store.finish_subagent(payload.session_id, &finish_meta);
        let session_id = payload.session_id.to_owned();
        if !self.finalize_in_memory(payload, fg_tx, detach_rx) {
            // Handed to the foreground call waiting for it.
            let _ = child_store.set_subagents_delivered(&[session_id], true);
        }
    }

    /// Settle the live entry and hand the report over: to the waiting
    /// foreground call, or else to the completion queue. Returns whether the
    /// report was queued.
    fn finalize_in_memory(
        &self,
        payload: FinalizePayload<'_>,
        fg_tx: Option<oneshot::Sender<ForegroundWaitOutcome>>,
        detach_rx: &watch::Receiver<bool>,
    ) -> bool {
        self.approvals.cancel_for_session(payload.session_id);
        let elapsed_ms = payload.elapsed.as_millis() as u64;
        let detached = *detach_rx.borrow();
        let now_instant = Instant::now();
        let now_epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        self.update_entry(payload.session_id, |entry| {
            entry.snapshot.status = payload.status;
            entry.snapshot.actions = payload.actions;
            entry.snapshot.context_used = payload.context_used;
            entry.snapshot.context_window = payload.context_window;
            entry.snapshot.total_tokens = payload.total_tokens;
            entry.snapshot.elapsed_ms = elapsed_ms;
            entry.snapshot.finished_at_epoch_ms = Some(now_epoch_ms);
            entry.snapshot.summary = payload.summary.map(str::to_owned);
            entry.snapshot.error = payload.error.map(str::to_owned);
            entry.snapshot.activity = match payload.status {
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
                    output: payload.report.clone(),
                    outcome: payload.tool_outcome,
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
                call_id: payload.call_id.to_owned(),
                session_id: payload.session_id.to_owned(),
                parent_id: payload.parent_id.to_owned(),
                description: payload.description.to_owned(),
                model: payload.model.to_owned(),
                isolation: payload.isolation,
                status: payload.status,
                actions: payload.actions,
                context_used: payload.context_used,
                context_window: payload.context_window,
                total_tokens: payload.total_tokens,
                elapsed_ms,
                report: payload.report,
            });
            self.bump();
        }
        !delivered_fg
    }

    /// Find `parent`'s subagents again after a restart: mark those no process
    /// runs any more as interrupted, and queue every report the parent has not
    /// received, a restart's interruption notices included. Subagents this
    /// process started are left alone; their reports reach the queue as they
    /// finish. The caller must hold the parent's session lock, so no other
    /// process runs them. Returns how many reports were queued.
    pub fn recover(&self, store: &mut impl SubagentRepository, parent: &str) -> Result<usize> {
        let known: Vec<String> = {
            let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries
                .iter()
                .filter(|e| e.snapshot.parent_id == parent)
                .map(|e| e.snapshot.session_id.clone())
                .collect()
        };
        store.interrupt_subagents(parent, &known)?;
        let reports = store.undelivered_reports(parent)?;
        let mut queue = self.completions.lock().unwrap_or_else(|e| e.into_inner());
        let mut queued = 0;
        for saved in reports {
            let record = saved.record;
            if known.contains(&record.session_id)
                || queue.iter().any(|c| c.session_id == record.session_id)
            {
                continue;
            }
            queue.push_back(SubagentCompletion {
                call_id: record.call_id,
                session_id: record.session_id,
                parent_id: record.parent_id,
                description: record.description,
                model: record.model,
                isolation: record.isolation,
                status: record.status,
                actions: record.actions,
                context_used: record.context_used,
                context_window: record.context_window,
                total_tokens: record.total_tokens,
                elapsed_ms: record.elapsed_ms,
                report: if saved.report.is_empty() {
                    record
                        .error
                        .or(record.summary)
                        .unwrap_or_else(|| "(no report was saved)".to_owned())
                } else {
                    saved.report
                },
            });
            queued += 1;
        }
        drop(queue);
        if queued > 0 {
            self.bump();
        }
        Ok(queued)
    }
}

struct SpawnWorkerContext<'a> {
    session_id: &'a str,
    call_id: &'a str,
    parent_session: &'a str,
    description: &'a str,
    isolation: SubagentIsolation,
    apply_patch: bool,
    profile: &'a Profile,
    workspace: &'a Workspace,
    tools: &'static [&'static str],
    approval_mode: ApprovalMode,
    endpoint_key: &'a str,
    slot_budget: usize,
    started_at: Instant,
    cancel_rx: watch::Receiver<bool>,
    detach_rx: &'a watch::Receiver<bool>,
}

fn run_spawned_worker<S: Repositories>(
    manager: &Arc<SubagentManager>,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
    provider: Box<dyn DynProvider + Send + Sync>,
    mut ctx: SpawnWorkerContext<'_>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let msg = format!("Failed to start subagent runtime: {err:#}");
            let fg_tx = guard.take_fg_tx();
            guard.disarm();
            manager.finalize_entry(
                child_store,
                FinalizePayload {
                    session_id: ctx.session_id,
                    call_id: ctx.call_id,
                    parent_id: ctx.parent_session,
                    description: ctx.description,
                    model: &ctx.profile.model,
                    isolation: ctx.isolation,
                    status: SubagentStatus::Failed,
                    actions: 0,
                    context_used: 0,
                    context_window: Some(ctx.profile.context_tokens),
                    total_tokens: 0,
                    elapsed: ctx.started_at.elapsed(),
                    summary: None,
                    error: Some(&msg),
                    report: format!("ERROR: {msg}"),
                    tool_outcome: ToolOutcome::Failed,
                },
                fg_tx,
                ctx.detach_rx,
            );
            return;
        }
    };

    rt.block_on(async move {
        let Some(_slot) = manager
            .endpoints
            .acquire_slot(ctx.endpoint_key, ctx.slot_budget, &mut ctx.cancel_rx)
            .await
        else {
            finalize_stopped(
                manager,
                child_store,
                guard,
                &ctx,
                0,
                0,
                ctx.profile.context_tokens,
                0,
            );
            return;
        };
        if !manager
            .endpoints
            .wait_for_inflight_switch(ctx.endpoint_key, &mut ctx.cancel_rx)
            .await
        {
            finalize_stopped(
                manager,
                child_store,
                guard,
                &ctx,
                0,
                0,
                ctx.profile.context_tokens,
                0,
            );
            return;
        }

        let mut worktree = match ctx.isolation {
            SubagentIsolation::ReadOnly => None,
            SubagentIsolation::Worktree => match IsolatedWorktree::create(ctx.workspace.root()) {
                Ok(wt) => Some(wt),
                Err(err) => {
                    let msg = format!("{err:#}");
                    let fg_tx = guard.take_fg_tx();
                    guard.disarm();
                    manager.finalize_entry(
                        child_store,
                        FinalizePayload {
                            session_id: ctx.session_id,
                            call_id: ctx.call_id,
                            parent_id: ctx.parent_session,
                            description: ctx.description,
                            model: &ctx.profile.model,
                            isolation: ctx.isolation,
                            status: SubagentStatus::Failed,
                            actions: 0,
                            context_used: 0,
                            context_window: Some(ctx.profile.context_tokens),
                            total_tokens: 0,
                            elapsed: ctx.started_at.elapsed(),
                            summary: None,
                            error: Some(&msg),
                            report: format!("ERROR: {msg}"),
                            tool_outcome: ToolOutcome::Failed,
                        },
                        fg_tx,
                        ctx.detach_rx,
                    );
                    return;
                }
            },
        };

        let child_workspace = match &worktree {
            Some(wt) => ctx.workspace.child_at(&wt.workspace_root()),
            None => ctx.workspace.child_at(ctx.workspace.root()),
        };
        let child_workspace = match child_workspace {
            Ok(ws) => ws,
            Err(err) => {
                if let Some(wt) = worktree.as_mut() {
                    let _ = wt.cleanup();
                }
                let msg = format!("{err:#}");
                let fg_tx = guard.take_fg_tx();
                guard.disarm();
                manager.finalize_entry(
                    child_store,
                    FinalizePayload {
                        session_id: ctx.session_id,
                        call_id: ctx.call_id,
                        parent_id: ctx.parent_session,
                        description: ctx.description,
                        model: &ctx.profile.model,
                        isolation: ctx.isolation,
                        status: SubagentStatus::Failed,
                        actions: 0,
                        context_used: 0,
                        context_window: Some(ctx.profile.context_tokens),
                        total_tokens: 0,
                        elapsed: ctx.started_at.elapsed(),
                        summary: None,
                        error: Some(&msg),
                        report: format!("ERROR: {msg}"),
                        tool_outcome: ToolOutcome::Failed,
                    },
                    fg_tx,
                    ctx.detach_rx,
                );
                return;
            }
        };

        let child = Agent::new(
            OwnedDelegated {
                model: provider,
                child_model: ctx.profile.model.clone(),
                max_output_tokens: ctx.profile.max_output_tokens,
                allowed_tools: ctx.tools,
            },
            ctx.profile.clone(),
            child_workspace,
            ctx.session_id.to_owned(),
            ctx.approval_mode,
            None,
        );

        let context_window = child.effective_context().await;
        manager.update_entry(ctx.session_id, |entry| {
            entry.snapshot.context_window = Some(context_window);
        });

        let mut allowance = OutputAllowance::new(child.profile.max_output_tokens);
        let mut progress = Progress::new();
        let mgr_ref = Arc::clone(manager);
        let sid_ref = ctx.session_id.to_owned();
        let mut forward = |event: AgentEvent| {
            if let Some(activity) = progress.observe(event, Instant::now()) {
                let act_text = format_activity(&activity);
                let actions = progress.actions;
                let rounds = progress.rounds;
                let ctx_used = progress.context_used;
                let tokens = progress.total_tokens;
                mgr_ref.update_entry(&sid_ref, |entry| {
                    entry.snapshot.actions = actions;
                    entry.snapshot.round = rounds;
                    entry.snapshot.context_used = ctx_used;
                    entry.snapshot.total_tokens = tokens;
                    entry.snapshot.activity = act_text;
                });
            }
        };

        let mgr_approve = Arc::clone(manager);
        let call_id_app = ctx.call_id.to_owned();
        let sid_app = ctx.session_id.to_owned();
        let parent_app = ctx.parent_session.to_owned();
        let desc_app = ctx.description.to_owned();
        let cancel_app = ctx.cancel_rx.clone();
        let mut approve = |approval: &Approval<'_>| {
            mgr_approve.request_approval(
                ApprovalRequestMeta {
                    call_id: &call_id_app,
                    session_id: &sid_app,
                    parent_id: &parent_app,
                    subagent_description: &desc_app,
                },
                approval,
                &cancel_app,
            )
        };

        let mut cancel_watch = ctx.cancel_rx.clone();
        let run_outcome = {
            let run_fut: Pin<Box<dyn Future<Output = Result<()>> + '_>> = Box::pin(
                child.run_until(
                    child_store,
                    &mut forward,
                    &mut approve,
                    BudgetEnd::Report,
                    &mut allowance,
                ),
            );
            tokio::select! {
                res = run_fut => Some(res),
                _ = wait_cancelled(&mut cancel_watch) => None,
            }
        };

        let was_stopped = run_outcome.is_none() || *ctx.cancel_rx.borrow();
        if was_stopped {
            if let Some(wt) = worktree.as_mut() {
                let _ = wt.cleanup();
            }
            finalize_stopped(
                manager,
                child_store,
                guard,
                &ctx,
                progress.actions,
                progress.context_used,
                context_window,
                progress.total_tokens,
            );
            return;
        }

        manager.update_entry(ctx.session_id, |entry| {
            entry.snapshot.reporting = true;
            entry.snapshot.activity = "writing report".to_owned();
        });

        let written = match run_outcome.unwrap() {
            Ok(()) => match final_answer(&child_store.messages(ctx.session_id).unwrap_or_default())
            {
                Some(answer) => Ok(answer),
                None => child.report(child_store, &mut forward, &mut allowance).await,
            },
            Err(stopped) => child
                .report(child_store, &mut forward, &mut allowance)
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
                        ctx.description,
                        &ctx.session_id[..8.min(ctx.session_id.len())],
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
                        .history_messages(ctx.session_id)
                        .unwrap_or_default();
                    let body = clip(
                        &evidence(
                            ctx.description,
                            ctx.session_id,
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
                let redacted_diff = builder_tools::security::redact::redact_secrets(&raw_diff);
                let finished = written.is_ok();
                let (prefix, summary_body, err_msg) = match written {
                    Ok(report) => ("Subagent report", clip(report.trim(), MAX_REPORT_BYTES), None),
                    Err(err) if calls > 0 || !changed_files.is_empty() => {
                        let history = child_store
                            .history_messages(ctx.session_id)
                            .unwrap_or_default();
                        (
                            builder_tools::SUBAGENT_EVIDENCE,
                            evidence(
                                ctx.description,
                                ctx.session_id,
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
                        let fg_tx = guard.take_fg_tx();
                        guard.disarm();
                        manager.finalize_entry(
                            child_store,
                            FinalizePayload {
                                session_id: ctx.session_id,
                                call_id: ctx.call_id,
                                parent_id: ctx.parent_session,
                                description: ctx.description,
                                model: &ctx.profile.model,
                                isolation: ctx.isolation,
                                status: SubagentStatus::Failed,
                                actions: calls,
                                context_used: ctx_used,
                                context_window: Some(context_window),
                                total_tokens,
                                elapsed: ctx.started_at.elapsed(),
                                summary: None,
                                error: Some(&msg),
                                report: format!("ERROR: Worktree subagent stopped before reporting: {msg}"),
                                tool_outcome: ToolOutcome::Failed,
                            },
                            fg_tx,
                            ctx.detach_rx,
                        );
                        return;
                    }
                };
                let apply = if !ctx.apply_patch || changed_files.is_empty() {
                    ApplyOutcome::default()
                } else if finished {
                    apply_worktree_changes(ctx.workspace, ctx.parent_session, child_store, wt).await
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
                    description: ctx.description,
                    calls,
                    session: ctx.session_id,
                    summary: &summary_body,
                    changed_files: &changed_files,
                    diff: &redacted_diff,
                    apply: describe_apply(ctx.apply_patch, &changed_files, &apply),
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

        let fg_tx = guard.take_fg_tx();
        guard.disarm();
        manager.finalize_entry(
            child_store,
            FinalizePayload {
                session_id: ctx.session_id,
                call_id: ctx.call_id,
                parent_id: ctx.parent_session,
                description: ctx.description,
                model: &ctx.profile.model,
                isolation: ctx.isolation,
                status,
                actions: calls,
                context_used: ctx_used,
                context_window: Some(context_window),
                total_tokens,
                elapsed: ctx.started_at.elapsed(),
                summary: summary.as_deref(),
                error: error_text.as_deref(),
                report: report_text,
                tool_outcome,
            },
            fg_tx,
            ctx.detach_rx,
        );
    });
}

#[allow(clippy::too_many_arguments)]
fn finalize_stopped<S: Repositories>(
    manager: &SubagentManager,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
    ctx: &SpawnWorkerContext<'_>,
    actions: usize,
    context_used: usize,
    context_window: usize,
    total_tokens: u64,
) {
    let msg = "Stopped by user";
    let fg_tx = guard.take_fg_tx();
    guard.disarm();
    manager.finalize_entry(
        child_store,
        FinalizePayload {
            session_id: ctx.session_id,
            call_id: ctx.call_id,
            parent_id: ctx.parent_session,
            description: ctx.description,
            model: &ctx.profile.model,
            isolation: ctx.isolation,
            status: SubagentStatus::Stopped,
            actions,
            context_used,
            context_window: Some(context_window),
            total_tokens,
            elapsed: ctx.started_at.elapsed(),
            summary: None,
            error: Some(msg),
            report: format!("Subagent stopped by user · {}", ctx.description),
            tool_outcome: ToolOutcome::Failed,
        },
        fg_tx,
        ctx.detach_rx,
    );
}

struct FollowupWorkerContext<'a> {
    child_session: &'a str,
    call_id: &'a str,
    parent_session: &'a str,
    description: &'a str,
    child_profile: &'a Profile,
    workspace: &'a Workspace,
    provider: Box<dyn DynProvider + Send + Sync>,
    endpoint_key: &'a str,
    slot_budget: usize,
    started_at: Instant,
    cancel_rx: watch::Receiver<bool>,
    detach_rx: &'a watch::Receiver<bool>,
}

fn run_followup_worker<S: Repositories>(
    manager: &Arc<SubagentManager>,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
    mut ctx: FollowupWorkerContext<'_>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let msg = format!("Failed to start follow-up runtime: {err:#}");
            guard.disarm();
            manager.finalize_entry(
                child_store,
                FinalizePayload {
                    session_id: ctx.child_session,
                    call_id: ctx.call_id,
                    parent_id: ctx.parent_session,
                    description: ctx.description,
                    model: &ctx.child_profile.model,
                    isolation: SubagentIsolation::ReadOnly,
                    status: SubagentStatus::Failed,
                    actions: 0,
                    context_used: 0,
                    context_window: Some(ctx.child_profile.context_tokens),
                    total_tokens: 0,
                    elapsed: ctx.started_at.elapsed(),
                    summary: None,
                    error: Some(&msg),
                    report: format!("ERROR: {msg}"),
                    tool_outcome: ToolOutcome::Failed,
                },
                None,
                ctx.detach_rx,
            );
            return;
        }
    };

    rt.block_on(async move {
        let Some(_slot) = manager
            .endpoints
            .acquire_slot(ctx.endpoint_key, ctx.slot_budget, &mut ctx.cancel_rx)
            .await
        else {
            guard.disarm();
            manager.finalize_entry(
                child_store,
                FinalizePayload {
                    session_id: ctx.child_session,
                    call_id: ctx.call_id,
                    parent_id: ctx.parent_session,
                    description: ctx.description,
                    model: &ctx.child_profile.model,
                    isolation: SubagentIsolation::ReadOnly,
                    status: SubagentStatus::Stopped,
                    actions: 0,
                    context_used: 0,
                    context_window: Some(ctx.child_profile.context_tokens),
                    total_tokens: 0,
                    elapsed: ctx.started_at.elapsed(),
                    summary: None,
                    error: Some("Stopped by user"),
                    report: format!("Subagent stopped by user · {}", ctx.description),
                    tool_outcome: ToolOutcome::Failed,
                },
                None,
                ctx.detach_rx,
            );
            return;
        };
        if !manager
            .endpoints
            .wait_for_inflight_switch(ctx.endpoint_key, &mut ctx.cancel_rx)
            .await
        {
            guard.disarm();
            manager.finalize_entry(
                child_store,
                FinalizePayload {
                    session_id: ctx.child_session,
                    call_id: ctx.call_id,
                    parent_id: ctx.parent_session,
                    description: ctx.description,
                    model: &ctx.child_profile.model,
                    isolation: SubagentIsolation::ReadOnly,
                    status: SubagentStatus::Stopped,
                    actions: 0,
                    context_used: 0,
                    context_window: Some(ctx.child_profile.context_tokens),
                    total_tokens: 0,
                    elapsed: ctx.started_at.elapsed(),
                    summary: None,
                    error: Some("Stopped by user"),
                    report: format!("Subagent stopped by user · {}", ctx.description),
                    tool_outcome: ToolOutcome::Failed,
                },
                None,
                ctx.detach_rx,
            );
            return;
        }

        let child_ws = match ctx.workspace.child_at(ctx.workspace.root()) {
            Ok(ws) => ws,
            Err(err) => {
                let msg = format!("{err:#}");
                guard.disarm();
                manager.finalize_entry(
                    child_store,
                    FinalizePayload {
                        session_id: ctx.child_session,
                        call_id: ctx.call_id,
                        parent_id: ctx.parent_session,
                        description: ctx.description,
                        model: &ctx.child_profile.model,
                        isolation: SubagentIsolation::ReadOnly,
                        status: SubagentStatus::Failed,
                        actions: 0,
                        context_used: 0,
                        context_window: Some(ctx.child_profile.context_tokens),
                        total_tokens: 0,
                        elapsed: ctx.started_at.elapsed(),
                        summary: None,
                        error: Some(&msg),
                        report: format!("ERROR: {msg}"),
                        tool_outcome: ToolOutcome::Failed,
                    },
                    None,
                    ctx.detach_rx,
                );
                return;
            }
        };

        let child = Agent::new(
            OwnedDelegated {
                model: ctx.provider,
                child_model: ctx.child_profile.model.clone(),
                max_output_tokens: ctx.child_profile.max_output_tokens,
                allowed_tools: &INSPECTION_TOOLS[..],
            },
            ctx.child_profile.clone(),
            child_ws,
            ctx.child_session.to_owned(),
            ApprovalMode::ReadOnly,
            None,
        );
        let context_window = child.effective_context().await;
        let mut allowance = OutputAllowance::new(child.profile.max_output_tokens);
        let mut progress = Progress::new();
        let mgr_ref = Arc::clone(manager);
        let sid_ref = ctx.child_session.to_owned();
        let mut forward = |event: AgentEvent| {
            if let Some(activity) = progress.observe(event, Instant::now()) {
                let act_text = format_activity(&activity);
                let actions = progress.actions;
                let rounds = progress.rounds;
                let ctx_used = progress.context_used;
                let tokens = progress.total_tokens;
                mgr_ref.update_entry(&sid_ref, |entry| {
                    entry.snapshot.actions = actions;
                    entry.snapshot.round = rounds;
                    entry.snapshot.context_used = ctx_used;
                    entry.snapshot.total_tokens = tokens;
                    entry.snapshot.activity = act_text;
                });
            }
        };
        let mut nobody = |_: &Approval<'_>| false;
        let mut cancel_watch = ctx.cancel_rx.clone();
        let outcome = {
            let run_fut: Pin<Box<dyn Future<Output = Result<()>> + '_>> =
                Box::pin(child.run_until(
                    child_store,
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
                format!("Subagent stopped by user · {}", ctx.description),
            ),
            Some(Ok(())) => {
                let answer = match final_answer(
                    &child_store.messages(ctx.child_session).unwrap_or_default(),
                ) {
                    Some(text) => Ok(text),
                    None => {
                        child
                            .report(child_store, &mut forward, &mut allowance)
                            .await
                    }
                };
                match answer {
                    Ok(answer) => (
                        SubagentStatus::Completed,
                        Some(excerpt(&answer)),
                        None,
                        format!(
                            "Subagent follow-up · {} · session {}\n\n{}",
                            ctx.description,
                            &ctx.child_session[..8.min(ctx.child_session.len())],
                            clip(answer.trim(), MAX_REPORT_BYTES)
                        ),
                    ),
                    Err(err) => {
                        let msg = format!("{err:#}");
                        (
                            SubagentStatus::Failed,
                            None,
                            Some(msg.clone()),
                            format!("ERROR: Subagent follow-up failed: {msg}"),
                        )
                    }
                }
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
        guard.disarm();
        manager.finalize_entry(
            child_store,
            FinalizePayload {
                session_id: ctx.child_session,
                call_id: ctx.call_id,
                parent_id: ctx.parent_session,
                description: ctx.description,
                model: &ctx.child_profile.model,
                isolation: SubagentIsolation::ReadOnly,
                status,
                actions: progress.actions,
                context_used: progress.context_used,
                context_window: Some(context_window),
                total_tokens: progress.total_tokens,
                elapsed: ctx.started_at.elapsed(),
                summary: summary.as_deref(),
                error: error.as_deref(),
                report,
                tool_outcome: if status == SubagentStatus::Completed {
                    ToolOutcome::Succeeded
                } else {
                    ToolOutcome::Failed
                },
            },
            None,
            ctx.detach_rx,
        );
    });
}

fn panic_message(payload: &Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_owned()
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
    use builder_core::domain::{
        protocol::Usage,
        session::{JournalRepository, Reopen, SessionRepository},
        subagent::SubagentRepository,
    };
    use builder_provider::{DynProvider, Event, Provider};
    use builder_store::Store;
    use std::sync::{Barrier, Mutex as StdMutex};

    type ScriptStep = Box<dyn Fn(&[Message]) -> Result<Message> + Send + Sync>;

    struct ScriptedDynProvider {
        steps: StdMutex<VecDeque<ScriptStep>>,
    }

    impl ScriptedDynProvider {
        fn boxed(steps: Vec<ScriptStep>) -> Box<dyn DynProvider + Send + Sync> {
            Box::new(Self {
                steps: StdMutex::new(steps.into()),
            })
        }

        fn reply(text: impl Into<String>) -> Box<dyn DynProvider + Send + Sync> {
            let text = text.into();
            Self::boxed(vec![Box::new(move |_| {
                Ok(Message::text(Role::Assistant, text.clone()))
            })])
        }

        fn panicking(msg: &'static str) -> Box<dyn DynProvider + Send + Sync> {
            Self::boxed(vec![Box::new(move |_| panic!("{msg}"))])
        }
    }

    impl Provider for ScriptedDynProvider {
        async fn context_capacity_for(&self, _model: &str) -> Option<usize> {
            Some(131_072)
        }

        async fn complete(
            &self,
            messages: &[Message],
            _tools: &[Value],
            emit: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            emit(Event::Usage(Usage {
                prompt_tokens: Some(120),
                completion_tokens: Some(40),
                ..Usage::default()
            }));
            let step = self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Box::new(|_| Ok(Message::text(Role::Assistant, "done"))));
            step(messages)
        }
    }

    struct HangingProvider {
        entered: Arc<Barrier>,
    }

    impl Provider for HangingProvider {
        async fn context_capacity_for(&self, _model: &str) -> Option<usize> {
            Some(131_072)
        }

        async fn complete(
            &self,
            _messages: &[Message],
            _tools: &[Value],
            _emit: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            self.entered.wait();
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(Message::text(Role::Assistant, "late"))
        }
    }

    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cond()
    }

    fn test_env() -> (tempfile::TempDir, Store, String, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let parent = store
            .create("local", "parent chat", dir.path(), "system")
            .unwrap();
        let ws = Workspace::unenforced(dir.path()).unwrap();
        (dir, store, parent, ws)
    }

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

    #[test]
    fn spawn_background_subagent_runs_persists_and_queues_completion() {
        let (_dir, store, parent, ws) = test_env();
        let manager = SubagentManager::new(true);
        let (sid, fg_rx, _) = manager
            .spawn_subagent(
                store.reopen().unwrap(),
                SpawnSubagentRequest {
                    parent_session: parent.clone(),
                    call_id: "call-bg-1".into(),
                    description: "inspect auth".into(),
                    prompt: "check auth".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    mode: SubagentMode::Background,
                    profile: Profile::default(),
                    requested_model: None,
                    workspace: ws,
                    provider: ScriptedDynProvider::reply("Auth is verified."),
                    parallel_capacity: Some(4),
                    gate_active: false,
                },
            )
            .unwrap();
        assert!(fg_rx.is_none());
        assert!(wait_until(Duration::from_secs(5), || {
            manager.has_pending_completions(Some(&parent))
        }));

        let completions = manager.take_completions(Some(&parent));
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].session_id, sid);
        assert_eq!(completions[0].status, SubagentStatus::Completed);
        assert!(completions[0].report.contains("Auth is verified."));
        assert_eq!(manager.active_count(Some(&parent)), 0);
        assert!(manager.panel_snapshots(Some(&parent)).is_empty());

        let persisted = store.list_subagents(&parent).unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].status, SubagentStatus::Completed);
        assert_eq!(persisted[0].summary.as_deref(), Some("Auth is verified."));
    }

    #[test]
    fn stop_requires_exact_parent_and_exact_id_no_prefix_or_cross_chat() {
        let (_dir, mut store, parent_a, ws) = test_env();
        let parent_b = store
            .create("local", "other chat", ws.root(), "system")
            .unwrap();
        let manager = SubagentManager::new(true);
        let entered = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered);

        let blocking_provider: Box<dyn DynProvider + Send + Sync> = Box::new(HangingProvider {
            entered: entered_clone,
        });

        let (sid_a, _, _) = manager
            .spawn_subagent(
                store.reopen().unwrap(),
                SpawnSubagentRequest {
                    parent_session: parent_a.clone(),
                    call_id: "call-alpha".into(),
                    description: "task a".into(),
                    prompt: "work".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    mode: SubagentMode::Background,
                    profile: Profile::default(),
                    requested_model: None,
                    workspace: ws,
                    provider: blocking_provider,
                    parallel_capacity: Some(4),
                    gate_active: false,
                },
            )
            .unwrap();

        entered.wait();

        // Prefix match must be refused.
        let prefix = &sid_a[..1];
        assert!(!manager.stop(&parent_a, prefix));
        assert!(!manager.stop(&parent_a, "call-"));
        assert!(!manager.stop(&parent_a, ""));

        // Wrong parent chat must be refused even with exact session_id/call_id.
        assert!(!manager.stop(&parent_b, &sid_a));
        assert!(!manager.stop(&parent_b, "call-alpha"));
        assert_eq!(manager.active_count(Some(&parent_a)), 1);

        // Exact parent + exact ID stops ONLY that subagent.
        assert!(manager.stop(&parent_a, &sid_a));
        assert!(wait_until(Duration::from_secs(5), || {
            manager.active_count(Some(&parent_a)) == 0
        }));
        let snap = manager.snapshots_for_parent(&parent_a);
        assert_eq!(snap[0].status, SubagentStatus::Stopped);
    }

    #[test]
    fn crashed_worker_marks_failed_and_notifies_background_and_foreground() {
        let (_dir, store, parent, ws) = test_env();
        let manager = SubagentManager::new(true);

        // 1. Background crash must transition to Failed and deliver completion.
        let (bg_sid, _, _) = manager
            .spawn_subagent(
                store.reopen().unwrap(),
                SpawnSubagentRequest {
                    parent_session: parent.clone(),
                    call_id: "call-crash-bg".into(),
                    description: "boom bg".into(),
                    prompt: "crash".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    mode: SubagentMode::Background,
                    profile: Profile::default(),
                    requested_model: None,
                    workspace: ws.clone(),
                    provider: ScriptedDynProvider::panicking("simulated worker panic"),
                    parallel_capacity: Some(4),
                    gate_active: false,
                },
            )
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            manager.has_pending_completions(Some(&parent))
        }));
        let completions = manager.take_completions(Some(&parent));
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].session_id, bg_sid);
        assert_eq!(completions[0].status, SubagentStatus::Failed);
        assert!(completions[0].report.contains("simulated worker panic"));
        assert_eq!(manager.active_count(Some(&parent)), 0);
        assert_eq!(
            manager.active_on_endpoint(&Profile::default().endpoint_key()),
            0
        );

        // 2. Foreground crash must resolve fg_rx with ToolOutcome::Failed, NOT "moved to background".
        let (_fg_sid, fg_rx, _) = manager
            .spawn_subagent(
                store.reopen().unwrap(),
                SpawnSubagentRequest {
                    parent_session: parent.clone(),
                    call_id: "call-crash-fg".into(),
                    description: "boom fg".into(),
                    prompt: "crash".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    mode: SubagentMode::Foreground,
                    profile: Profile::default(),
                    requested_model: None,
                    workspace: ws,
                    provider: ScriptedDynProvider::panicking("foreground panic"),
                    parallel_capacity: Some(4),
                    gate_active: false,
                },
            )
            .unwrap();
        let fg_outcome = fg_rx.unwrap().blocking_recv().unwrap();
        assert_eq!(fg_outcome.outcome, ToolOutcome::Failed);
        assert!(!fg_outcome.detached_to_background);
        assert!(fg_outcome.output.contains("foreground panic"));
    }

    #[test]
    fn stopping_subagent_purges_queued_and_marks_taken_approval_cancelled() {
        let manager = SubagentManager::new(true);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (detach_tx, _) = watch::channel(true);
        {
            let mut entries = manager.entries.lock().unwrap();
            entries.push(LiveEntry {
                snapshot: SubagentSnapshot {
                    call_id: "c-app".into(),
                    session_id: "s-app".into(),
                    parent_id: "p-app".into(),
                    description: "worktree task".into(),
                    model: "m".into(),
                    isolation: SubagentIsolation::Worktree,
                    mode: SubagentMode::Background,
                    status: SubagentStatus::Running,
                    activity: "working".into(),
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
                started_at: Instant::now(),
                finished_at: None,
                cancel: cancel_tx,
                detach: detach_tx,
            });
        }

        let mgr_thread = Arc::clone(&manager);
        let handle = std::thread::spawn(move || {
            let action = builder_tools::Action::Shell {
                command: "cargo test".into(),
                timeout_secs: None,
            };
            let approval = Approval {
                action: &action,
                ask_reason: Some("needs approval"),
            };
            mgr_thread.request_approval(
                ApprovalRequestMeta {
                    call_id: "c-app",
                    session_id: "s-app",
                    parent_id: "p-app",
                    subagent_description: "worktree task",
                },
                &approval,
                &cancel_rx,
            )
        });

        assert!(wait_until(Duration::from_secs(2), || {
            manager.has_pending_approval(Some("p-app"))
        }));

        // Stopping before the approval is popped purges it immediately.
        assert!(manager.stop("p-app", "s-app"));
        assert!(!manager.has_pending_approval(Some("p-app")));
        assert!(manager.take_approval(Some("p-app")).is_none());
        assert!(!handle.join().unwrap());

        // Also test an already-taken approval being marked cancelled on stop.
        let (cancel_tx2, cancel_rx2) = watch::channel(false);
        let (detach_tx2, _) = watch::channel(true);
        {
            let mut entries = manager.entries.lock().unwrap();
            entries[0].snapshot.status = SubagentStatus::Running;
            entries[0].cancel = cancel_tx2;
            entries[0].detach = detach_tx2;
        }
        let mgr_thread2 = Arc::clone(&manager);
        let handle2 = std::thread::spawn(move || {
            let action = builder_tools::Action::Shell {
                command: "cargo build".into(),
                timeout_secs: None,
            };
            let approval = Approval {
                action: &action,
                ask_reason: None,
            };
            mgr_thread2.request_approval(
                ApprovalRequestMeta {
                    call_id: "c-app",
                    session_id: "s-app",
                    parent_id: "p-app",
                    subagent_description: "worktree task",
                },
                &approval,
                &cancel_rx2,
            )
        });
        assert!(wait_until(Duration::from_secs(2), || {
            manager.has_pending_approval(Some("p-app"))
        }));
        let taken = manager.take_approval(Some("p-app")).unwrap();
        assert!(!taken.is_cancelled());
        assert!(manager.stop("p-app", "s-app"));
        assert!(taken.is_cancelled());
        assert!(!taken.respond(true));
        assert!(!handle2.join().unwrap());
    }

    #[test]
    fn gate_switch_defers_without_stalling_and_pins_new_subagents_after_switch() {
        let manager = SubagentManager::new(true);
        let ep = "http://localhost:8080";

        // Register an active subagent on planner-model on a llama-gate endpoint.
        let run_guard = manager
            .endpoints
            .register_run(ep, "planner-model", true)
            .unwrap();

        // Routed switch to implementer-model MUST defer immediately (never block).
        match manager.try_begin_endpoint_switch(
            ep,
            "implementer-model",
            true,
            Some("planner-model"),
        ) {
            EndpointSwitchDecision::Deferred { active_count } => assert_eq!(active_count, 1),
            EndpointSwitchDecision::Proceed(_) => panic!("expected deferral while subagent runs"),
        }

        // Once the planner subagent finishes, the switch proceeds and pins implementer-model.
        drop(run_guard);
        let permit = match manager.try_begin_endpoint_switch(
            ep,
            "implementer-model",
            true,
            Some("planner-model"),
        ) {
            EndpointSwitchDecision::Proceed(p) => p,
            EndpointSwitchDecision::Deferred { .. } => panic!("expected switch to proceed"),
        };
        permit.commit("implementer-model", true);

        // Any newly requested subagent for planner-model is pinned to implementer-model.
        let resolved =
            manager.resolve_subagent_model(ep, "planner-model", true, Some("implementer-model"));
        assert_eq!(resolved.model, "implementer-model");
        assert_eq!(resolved.pinned_from.as_deref(), Some("planner-model"));

        // Direct raced registration for planner-model is rejected.
        assert!(
            manager
                .endpoints
                .register_run(ep, "planner-model", true)
                .is_err()
        );
        // Registration on the pinned model succeeds.
        let _ok = manager
            .endpoints
            .register_run(ep, "implementer-model", true)
            .unwrap();
    }

    #[test]
    fn dynamic_endpoint_concurrency_limit_updates_for_later_profiles() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let manager = SubagentManager::new(true);
            let ep = "http://localhost:8081";
            let (_tx, mut rx1) = watch::channel(false);
            let (_tx2, mut rx2) = watch::channel(false);

            // First profile sets limit = 1.
            let p1 = manager
                .endpoints
                .acquire_slot(ep, 1, &mut rx1)
                .await
                .unwrap();

            // Second profile raises limit to 2; it must acquire immediately without waiting on p1!
            let p2 = tokio::time::timeout(
                Duration::from_millis(200),
                manager.endpoints.acquire_slot(ep, 2, &mut rx2),
            )
            .await
            .expect("raising limit to 2 must not stall")
            .unwrap();

            // Lowering limit back to 1 blocks a third caller until both p1 and p2 drop.
            let (_tx3, mut rx3) = watch::channel(false);
            let third_blocked = tokio::time::timeout(
                Duration::from_millis(50),
                manager.endpoints.acquire_slot(ep, 1, &mut rx3),
            )
            .await
            .is_err();
            assert!(third_blocked);

            drop(p1);
            drop(p2);
            let _p3 = tokio::time::timeout(
                Duration::from_millis(200),
                manager.endpoints.acquire_slot(ep, 1, &mut rx3),
            )
            .await
            .expect("slot should be available once earlier permits drop")
            .unwrap();
        });
    }

    #[test]
    fn followup_message_runs_in_background_and_delivers_report() {
        let (_dir, store, parent, ws) = test_env();
        let manager = SubagentManager::new(true);
        let (sid, _, _) = manager
            .spawn_subagent(
                store.reopen().unwrap(),
                SpawnSubagentRequest {
                    parent_session: parent.clone(),
                    call_id: "call-f1".into(),
                    description: "explore".into(),
                    prompt: "first question".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    mode: SubagentMode::Background,
                    profile: Profile::default(),
                    requested_model: None,
                    workspace: ws.clone(),
                    provider: ScriptedDynProvider::reply("First answer."),
                    parallel_capacity: Some(4),
                    gate_active: false,
                },
            )
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            manager.has_pending_completions(Some(&parent))
        }));
        let _ = manager.take_completions(Some(&parent));

        manager
            .send_followup_message(
                store.reopen().unwrap(),
                FollowupSubagentRequest {
                    parent_session: parent.clone(),
                    child_session: sid.clone(),
                    description: "explore".into(),
                    message: "follow up question".into(),
                    profile: Profile::default(),
                    workspace: ws,
                    provider: ScriptedDynProvider::reply("Follow-up answer."),
                    parallel_capacity: Some(4),
                    gate_active: false,
                },
            )
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            manager.has_pending_completions(Some(&parent))
        }));
        let completions = manager.take_completions(Some(&parent));
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].session_id, sid);
        assert_eq!(completions[0].status, SubagentStatus::Completed);
        assert!(
            completions[0].report.contains("Follow-up answer."),
            "unexpected report: {:?}; messages: {:?}",
            completions[0].report,
            store.history_messages(&sid).unwrap()
        );
    }

    #[test]
    fn foreground_detach_via_ctrl_b_delivers_report_as_background_completion() {
        let (_dir, store, parent, ws) = test_env();
        let manager = SubagentManager::new(false);
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let started_c = Arc::clone(&started);
        let release_c = Arc::clone(&release);

        let provider = ScriptedDynProvider::boxed(vec![Box::new(move |_| {
            started_c.wait();
            release_c.wait();
            Ok(Message::text(Role::Assistant, "Detached report ready."))
        })]);

        let (sid, _fg_rx, detach_rx) = manager
            .spawn_subagent(
                store.reopen().unwrap(),
                SpawnSubagentRequest {
                    parent_session: parent.clone(),
                    call_id: "call-detach".into(),
                    description: "slow task".into(),
                    prompt: "go".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    mode: SubagentMode::Foreground,
                    profile: Profile::default(),
                    requested_model: None,
                    workspace: ws,
                    provider,
                    parallel_capacity: Some(4),
                    gate_active: false,
                },
            )
            .unwrap();

        started.wait();
        assert_eq!(manager.background_all_foreground(), 1);
        assert!(*detach_rx.borrow());
        release.wait();

        assert!(wait_until(Duration::from_secs(5), || {
            manager.has_pending_completions(Some(&parent))
        }));
        let completions = manager.take_completions(Some(&parent));
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].session_id, sid);
        assert!(completions[0].report.contains("Detached report ready."));
    }

    #[test]
    fn recovery_queues_unreceived_reports_once_and_interrupts_what_no_one_runs() {
        use builder_core::domain::subagent::{INTERRUPTED_REPORT, SubagentFinishMeta};

        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let parent = store
            .create("parent", "local", home.path(), "system")
            .unwrap();
        let finished = store
            .create_subagent(&parent, "a", "finished", "system")
            .unwrap();
        let cut = store
            .create_subagent(&parent, "b", "cut short", "system")
            .unwrap();
        store
            .finish_subagent(
                &finished,
                &SubagentFinishMeta {
                    status: SubagentStatus::Completed,
                    actions: 1,
                    context_used: 0,
                    context_window: None,
                    total_tokens: 0,
                    elapsed_ms: 0,
                    summary: Some("summary"),
                    error: None,
                    report: Some("what it found"),
                },
            )
            .unwrap();

        // A new process: nothing runs these any more.
        let manager = SubagentManager::new(true);
        assert_eq!(manager.recover(&mut store, &parent).unwrap(), 2);
        // Recovering again (another start, a remote list) queues nothing twice.
        assert_eq!(manager.recover(&mut store, &parent).unwrap(), 0);
        let completions = manager.take_completions(Some(&parent));
        let got: Vec<(&str, &str)> = completions
            .iter()
            .map(|c| (c.session_id.as_str(), c.report.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (finished.as_str(), "what it found"),
                (cut.as_str(), INTERRUPTED_REPORT)
            ]
        );
        assert_eq!(completions[1].status, SubagentStatus::Failed);

        // Taken but not delivered (a failed submit puts them back): still
        // recoverable after a restart until marked delivered.
        let restarted = SubagentManager::new(true);
        assert_eq!(restarted.recover(&mut store, &parent).unwrap(), 2);
        store
            .set_subagents_delivered(&[finished.clone(), cut.clone()], true)
            .unwrap();
        assert_eq!(
            SubagentManager::new(true)
                .recover(&mut store, &parent)
                .unwrap(),
            0
        );
    }
}
