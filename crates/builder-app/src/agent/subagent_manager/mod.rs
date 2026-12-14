//! Background and foreground subagent lifecycle manager.
//!
//! Owns the live state of running and recently finished subagents, delegates
//! per-endpoint concurrency and `llama-gate` model-switch coordination to
//! [`endpoint::EndpointCoordinator`], delegates permission routing to
//! [`approvals::ApprovalBroker`], delegates worker execution to [`worker`],
//! promotes foreground subagents to background on Ctrl+B, recovers crashed
//! worker threads via RAII guards, and delivers completion reports for
//! automatic parent follow-up turns.
mod approvals;
mod endpoint;
mod format;
#[cfg(test)]
mod tests;
mod types;
mod worker;

pub use approvals::SubagentApprovalRequest;
pub use endpoint::{EndpointSwitchDecision, EndpointSwitchPermit, ResolvedSubagentModel};
pub use format::{format_activity, format_completion_prompt};
pub use types::{
    FollowupSubagentRequest, ForegroundWaitOutcome, SpawnSubagentRequest, SubagentCompletion,
    SubagentSnapshot,
};

use approvals::{ApprovalBroker, ApprovalRequestMeta};
use endpoint::EndpointCoordinator;
use format::live_snapshot;
use types::{ActiveWorkerGuard, FinalizePayload, LiveEntry};
use worker::{
    FollowupWorkerContext, SpawnWorkerContext, panic_message, run_followup_worker,
    run_spawned_worker,
};

use crate::agent::{
    Approval, ApprovalMode, Repositories,
    subagent::{
        FOCUS_CALLS, FOCUS_RECOVERY_CALLS, INSPECTION_TOOLS, SYSTEM, WORKTREE_SYSTEM,
        WORKTREE_TOOLS, validate_subagent_inputs,
    },
};
use anyhow::{Context, Result, ensure};
use builder_config::Profile;
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role},
    subagent::{
        SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentRepository, SubagentStartMeta,
        SubagentStatus,
    },
};
use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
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
