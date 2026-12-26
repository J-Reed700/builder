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
use format::{COMPLETION_SEPARATOR, live_snapshot};
use types::{ActiveWorkerGuard, Deliveries, FinalizePayload, FinalizeResources, LiveEntry};
use worker::{
    FollowupWorkerContext, SpawnWorkerContext, panic_message, run_followup_worker,
    run_spawned_worker,
};

use crate::agent::{
    Approval, ApprovalMode, Repositories,
    subagent::{
        INSPECTION_TOOLS, SYSTEM, WORKTREE_SYSTEM, WORKTREE_TOOLS, validate_subagent_inputs,
    },
};
use anyhow::{Context, Result, ensure};
use builder_config::Profile;
use builder_core::domain::{
    protocol::{Message, Role},
    subagent::{
        SavedReport, SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentRepository,
        SubagentStartMeta, SubagentStatus,
    },
};
use std::{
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

/// Drop the subagents that are over, whose report was handed on, and that the
/// live panel no longer shows. Their records stay in the store, where `/tasks`
/// and [`SubagentManager::recover`] read them, so a host that runs for months
/// keeps only what is running or just ended.
fn forget_finished(entries: &mut Vec<LiveEntry>) {
    let now = Instant::now();
    entries.retain(|entry| {
        !entry.settled
            || entry.snapshot.status.is_active()
            || matches!(
                entry.snapshot.status,
                SubagentStatus::Failed | SubagentStatus::Stopped
            ) && entry
                .finished_at
                .is_some_and(|at| now.saturating_duration_since(at) < FAILED_PANEL_RETENTION)
    });
}

/// Shared coordinator for all foreground and background subagents in a session
/// (or remote host). Thread-safe and cheap to share via `Arc`.
pub struct SubagentManager {
    background_by_default: bool,
    entries: Mutex<Vec<LiveEntry>>,
    deliveries: Mutex<Deliveries>,
    approvals: ApprovalBroker,
    endpoints: EndpointCoordinator,
    version: AtomicU64,
}

impl SubagentManager {
    pub fn new(background_by_default: bool) -> Arc<Self> {
        Arc::new(Self {
            background_by_default,
            entries: Mutex::new(Vec::new()),
            deliveries: Mutex::new(Deliveries::default()),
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

    /// Wait up to `limit` for every subagent to finish. A stopped worktree
    /// subagent removes its worktree before it stops counting as active, so
    /// waiting here after [`Self::stop_all`] keeps an exit from leaving
    /// worktrees behind.
    pub async fn wait_until_idle(&self, limit: Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        while self.active_count(None) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn deliveries(&self) -> std::sync::MutexGuard<'_, Deliveries> {
        self.deliveries.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn has_pending_completions(&self, parent_id: Option<&str>) -> bool {
        self.deliveries()
            .queue
            .iter()
            .any(|c| parent_id.is_none_or(|p| c.parent_id == p))
    }

    /// The parents with reports queued and none in flight: those a delivery
    /// may be started for.
    pub fn parents_awaiting_delivery(&self) -> Vec<String> {
        let deliveries = self.deliveries();
        let mut parents: Vec<String> = Vec::new();
        for item in &deliveries.queue {
            let in_flight = deliveries.in_flight.values().any(|p| p == &item.parent_id);
            if !in_flight && !parents.contains(&item.parent_id) {
                parents.push(item.parent_id.clone());
            }
        }
        parents
    }

    /// Take every queued report (of `parent_id`, or all) for delivery. They
    /// are in flight until [`Self::settle`] or [`Self::requeue`].
    pub fn take_completions(&self, parent_id: Option<&str>) -> Vec<SubagentCompletion> {
        self.take_where(|item, _| parent_id.is_none_or(|p| item.parent_id == p))
    }

    /// Take `parent`'s queued reports for one delivery, oldest first, as
    /// many as fit a prompt of `max_bytes` ([`format_completion_prompt`]),
    /// and always the first. They are in flight until [`Self::settle`] or
    /// [`Self::requeue`].
    pub fn take_batch(&self, parent: &str, max_bytes: usize) -> Vec<SubagentCompletion> {
        let mut bytes = 0;
        self.take_where(|item, taken| {
            if item.parent_id != parent {
                return false;
            }
            let size = format_completion_prompt(std::slice::from_ref(item)).len()
                + if taken == 0 {
                    0
                } else {
                    COMPLETION_SEPARATOR.len()
                };
            if taken > 0 && bytes + size > max_bytes {
                return false;
            }
            bytes += size;
            true
        })
    }

    /// Move the queued reports `pick` accepts, in order, to the caller; it is
    /// told how many it has accepted so far.
    fn take_where(
        &self,
        mut pick: impl FnMut(&SubagentCompletion, usize) -> bool,
    ) -> Vec<SubagentCompletion> {
        let mut deliveries = self.deliveries();
        let mut taken = Vec::new();
        let mut remaining = std::collections::VecDeque::new();
        while let Some(item) = deliveries.queue.pop_front() {
            if pick(&item, taken.len()) {
                taken.push(item);
            } else {
                remaining.push_back(item);
            }
        }
        deliveries.queue = remaining;
        for item in &taken {
            deliveries
                .in_flight
                .insert(item.session_id.clone(), item.parent_id.clone());
        }
        drop(deliveries);
        if !taken.is_empty() {
            self.bump();
        }
        taken
    }

    /// Put taken reports back at the front of the queue, in their order:
    /// their delivery did not happen, and it is tried again later.
    pub fn requeue(&self, items: Vec<SubagentCompletion>) {
        if items.is_empty() {
            return;
        }
        let mut deliveries = self.deliveries();
        for item in items.into_iter().rev() {
            deliveries.in_flight.remove(&item.session_id);
            if !deliveries.holds(&item.session_id) {
                deliveries.queue.push_front(item);
            }
        }
        drop(deliveries);
        self.bump();
    }

    /// End the flight of taken reports: delivered (the store says so), or
    /// left undelivered in the store for the parent's next
    /// [`Self::recover`] to queue again.
    pub fn settle(&self, session_ids: &[String]) {
        let mut deliveries = self.deliveries();
        for id in session_ids {
            deliveries.in_flight.remove(id);
        }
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
        child_store: S,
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
        self.spawn_subagent_with(child_store, req, |name, task| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(task)
                .map(|_| ())
        })
    }

    fn spawn_subagent_with<S, F>(
        self: &Arc<Self>,
        mut child_store: S,
        req: SpawnSubagentRequest,
        spawn_thread: F,
    ) -> Result<(
        String,
        Option<oneshot::Receiver<ForegroundWaitOutcome>>,
        watch::Receiver<bool>,
    )>
    where
        S: Repositories + Send + 'static,
        F: FnOnce(&str, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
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
        // Held while the worker runs: another process finding the subagent
        // recorded as running leaves it alone while this lock stands.
        let held = child_store.lock(&session_id)?;
        let start_meta = SubagentStartMeta {
            description: req.description.trim(),
            model: &profile.model,
            isolation: req.isolation,
            mode: req.mode,
            context_window: profile.context_tokens,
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
            context_window: profile.context_tokens,
            total_tokens: 0,
            elapsed_ms: 0,
            finished_at_epoch_ms: None,
            summary: None,
            error: None,
        };

        {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            forget_finished(&mut entries);
            entries.push(LiveEntry {
                snapshot,
                started_at,
                finished_at: None,
                cancel: cancel_tx,
                detach: detach_tx,
                settled: false,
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
        let store_slot = Arc::new(Mutex::new(Some(child_store)));
        let worker_store = Arc::clone(&store_slot);
        let context_window = profile.context_tokens;

        // Construct `ActiveWorkerGuard` *inside* the spawned thread so a thread
        // spawn failure never drops an armed guard (which would queue a fake
        // crash completion) and lets us recover `child_store` to close the
        // SQLite row cleanly.
        let spawn_result = spawn_thread(
            "builder-subagent",
            Box::new(move || {
                let Some(mut child_store) = worker_store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                else {
                    return;
                };
                let mut guard = ActiveWorkerGuard {
                    manager: Arc::clone(&manager),
                    session_id: session_for_thread.clone(),
                    call_id: req.call_id.clone(),
                    parent_id: req.parent_session.clone(),
                    description: req.description.trim().to_owned(),
                    model: profile.model.clone(),
                    isolation: req.isolation,
                    context_window,
                    started_at,
                    fg_tx,
                    detach_rx: detach_for_thread,
                    session_lock: Some(Box::new(held)),
                    endpoint_run: Some(endpoint_run),
                    disarmed: false,
                };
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
                            cancel_rx,
                        },
                    );
                }));
                if let Err(payload) = panic_result {
                    let msg = format!("Subagent worker crashed: {}", panic_message(&payload));
                    guard.fail(&mut child_store, &msg);
                }
            }),
        );

        if let Err(err) = spawn_result {
            {
                let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                entries.retain(|e| e.snapshot.session_id != session_id);
            }
            if let Some(mut child_store) =
                store_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                let msg = format!("Failed to spawn subagent worker thread: {err}");
                let report = format!("ERROR: {msg}");
                let finish_meta = SubagentFinishMeta {
                    status: SubagentStatus::Failed,
                    actions: 0,
                    context_used: 0,
                    context_window,
                    total_tokens: 0,
                    elapsed_ms: started_at.elapsed().as_millis() as u64,
                    summary: None,
                    error: Some(&msg),
                    report: Some(SavedReport {
                        text: &report,
                        delivered: true,
                    }),
                };
                let _ = with_retries(|| child_store.finish_subagent(&session_id, &finish_meta));
            }
            self.bump();
            return Err(err).context("Failed to spawn subagent worker thread");
        }

        Ok((session_id, fg_rx, detach_rx))
    }

    /// Send a follow-up user message to an existing child subagent session and
    /// run a background turn on it (used from the transcript viewer).
    pub fn send_followup_message<S: Repositories + Send + 'static>(
        self: &Arc<Self>,
        child_store: S,
        req: FollowupSubagentRequest,
    ) -> Result<()> {
        self.send_followup_message_with(child_store, req, |name, task| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(task)
                .map(|_| ())
        })
    }

    fn send_followup_message_with<S, F>(
        self: &Arc<Self>,
        mut child_store: S,
        req: FollowupSubagentRequest,
        spawn_thread: F,
    ) -> Result<()>
    where
        S: Repositories + Send + 'static,
        F: FnOnce(&str, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        ensure!(!req.message.trim().is_empty(), "Message is empty");
        let running = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| e.snapshot.session_id == req.child_session && e.snapshot.status.is_active());
        ensure!(
            !running,
            "This subagent is still running; wait for its report or stop it first"
        );

        let mut child_profile = req.profile.clone();
        child_profile.auto_compact = false;
        child_profile.pipeline.enabled = false;
        child_profile.pipeline.todos = false;
        child_profile.pipeline.subagents = false;

        let endpoint_key = child_profile.endpoint_key();
        let endpoint_run =
            self.endpoints
                .register_run(&endpoint_key, &child_profile.model, req.gate_active)?;

        let held = child_store
            .lock(&req.child_session)
            .context("This subagent is running in another Builder process")?;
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
                existing.settled = false;
            } else {
                forget_finished(&mut entries);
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
                        context_window: child_profile.context_tokens,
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
                    settled: false,
                });
            }
        }
        self.bump();

        let manager = Arc::clone(self);
        let child_session = req.child_session.clone();
        let parent_session = req.parent_session.clone();
        let description = req.description.clone();
        let model_name = child_profile.model.clone();

        // Construct `ActiveWorkerGuard` inside the spawned thread so a spawn
        // failure never drops an armed guard or queues a fake crash report.
        let spawn_result = spawn_thread(
            "builder-subagent-msg",
            Box::new(move || {
                let mut guard = ActiveWorkerGuard {
                    manager: Arc::clone(&manager),
                    session_id: child_session.clone(),
                    call_id: call_id.clone(),
                    parent_id: parent_session.clone(),
                    description: description.clone(),
                    model: model_name,
                    isolation: SubagentIsolation::ReadOnly,
                    // Until the worker measures the window it is what the profile sets.
                    context_window: child_profile.context_tokens,
                    started_at,
                    fg_tx: None,
                    detach_rx,
                    session_lock: Some(Box::new(held)),
                    endpoint_run: Some(endpoint_run),
                    disarmed: false,
                };
                let panic_result = catch_unwind(AssertUnwindSafe(|| {
                    run_followup_worker(
                        &manager,
                        &mut child_store,
                        &mut guard,
                        FollowupWorkerContext {
                            child_session: &child_session,
                            description: &description,
                            child_profile: &child_profile,
                            workspace: &req.workspace,
                            provider: req.provider,
                            endpoint_key: &endpoint_key,
                            slot_budget,
                            cancel_rx,
                        },
                    );
                }));
                if let Err(payload) = panic_result {
                    let msg = format!(
                        "Subagent follow-up worker crashed: {}",
                        panic_message(&payload)
                    );
                    guard.fail(&mut child_store, &msg);
                }
            }),
        );

        if let Err(err) = spawn_result {
            self.update_entry(&req.child_session, |entry| {
                entry.snapshot.status = SubagentStatus::Failed;
                entry.snapshot.error = Some(format!("Failed to spawn worker thread: {err}"));
                entry.snapshot.activity = "failed".to_owned();
                entry.finished_at = Some(Instant::now());
                entry.settled = true;
            });
            return Err(err).context("Failed to spawn subagent follow-up thread");
        }
        Ok(())
    }

    fn finalize_entry<S: Repositories>(
        &self,
        child_store: &mut S,
        payload: FinalizePayload<'_>,
        resources: FinalizeResources,
        detach_rx: &watch::Receiver<bool>,
    ) {
        let detached = *detach_rx.borrow();
        if detached {
            let _ = with_retries(|| {
                child_store.update_subagent_mode(payload.session_id, SubagentMode::Background)
            });
        }
        // One write makes the record final while we still hold the session
        // lock, with the report marked delivered when a live foreground waiter
        // is ready to receive it. Releasing the OS session lock and endpoint
        // slot *before* publishing terminal status or waking any caller
        // ensures an immediate follow-up cannot race against our own lock file.
        let will_hand = !detached && resources.fg_tx.as_ref().is_some_and(|tx| !tx.is_closed());
        let finish_meta = SubagentFinishMeta {
            status: payload.status,
            actions: payload.actions,
            context_used: payload.context_used,
            context_window: payload.context_window,
            total_tokens: payload.total_tokens,
            elapsed_ms: payload.elapsed.as_millis() as u64,
            summary: payload.summary,
            error: payload.error,
            report: Some(SavedReport {
                text: &payload.report,
                delivered: will_hand,
            }),
        };
        if let Err(error) =
            with_retries(|| child_store.finish_subagent(payload.session_id, &finish_meta))
        {
            // The report still reaches the parent from the queue; the record
            // stays as it was, and a later process reports it interrupted.
            eprintln!(
                "  Subagent {} could not be saved as finished: {error:#}",
                crate::short_id(payload.session_id)
            );
        }
        drop(resources.session_lock);
        drop(resources.endpoint_run);

        self.close_entry(&payload);
        let session_id = payload.session_id.to_owned();
        let handed = self.hand_to_foreground(&payload, resources.fg_tx, detach_rx);
        if will_hand && !handed {
            if *detach_rx.borrow() {
                let _ = with_retries(|| {
                    child_store.update_subagent_mode(&session_id, SubagentMode::Background)
                });
            }
            let _ = with_retries(|| {
                child_store.set_subagents_delivered(std::slice::from_ref(&session_id), false)
            });
        }
        if !handed {
            self.queue_completion(payload);
        }
        self.update_entry(&session_id, |entry| {
            if entry.snapshot.status.is_terminal() {
                entry.settled = true;
            }
        });
    }

    /// Settle a worker that ended without saying how ([`ActiveWorkerGuard`]):
    /// its report goes to the waiting call or the queue, and nothing is
    /// written, since it has no store left.
    fn finalize_unsaved(
        &self,
        payload: FinalizePayload<'_>,
        fg_tx: Option<oneshot::Sender<ForegroundWaitOutcome>>,
        detach_rx: &watch::Receiver<bool>,
    ) {
        self.close_entry(&payload);
        let session_id = payload.session_id.to_owned();
        if !self.hand_to_foreground(&payload, fg_tx, detach_rx) {
            self.queue_completion(payload);
        }
        self.update_entry(&session_id, |entry| {
            if entry.snapshot.status.is_terminal() {
                entry.settled = true;
            }
        });
    }

    /// Show the live entry as finished, with what the run ended with.
    fn close_entry(&self, payload: &FinalizePayload<'_>) {
        self.approvals.cancel_for_session(payload.session_id);
        let elapsed_ms = payload.elapsed.as_millis() as u64;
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
    }

    /// Give the report to the foreground call waiting for it, unless the
    /// subagent was sent to the background. Returns whether that call has it.
    fn hand_to_foreground(
        &self,
        payload: &FinalizePayload<'_>,
        fg_tx: Option<oneshot::Sender<ForegroundWaitOutcome>>,
        detach_rx: &watch::Receiver<bool>,
    ) -> bool {
        if *detach_rx.borrow() {
            return false;
        }
        fg_tx.is_some_and(|tx| {
            tx.send(ForegroundWaitOutcome {
                output: payload.report.clone(),
                outcome: payload.tool_outcome,
                detached_to_background: false,
            })
            .is_ok()
        })
    }

    fn queue_completion(&self, payload: FinalizePayload<'_>) {
        self.deliveries().queue.push_back(SubagentCompletion {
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
            elapsed_ms: payload.elapsed.as_millis() as u64,
            report: payload.report,
        });
        self.bump();
    }

    /// Find `parent`'s subagents again: mark those no process runs any more
    /// as interrupted ([`SubagentRepository::interrupt_subagents`]), and queue
    /// every report the parent has not received, a restart's interruption
    /// notices included, that is not queued or in flight already. A subagent
    /// of this process that has not settled is left alone; its report reaches
    /// the queue as it does. The caller must hold the parent's session lock.
    /// Returns how many reports were queued.
    pub fn recover(&self, store: &mut impl SubagentRepository, parent: &str) -> Result<usize> {
        let (known, unsettled): (Vec<String>, Vec<String>) = {
            let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let mine = entries.iter().filter(|e| e.snapshot.parent_id == parent);
            (
                mine.clone()
                    .map(|e| e.snapshot.session_id.clone())
                    .collect(),
                mine.filter(|e| !e.settled)
                    .map(|e| e.snapshot.session_id.clone())
                    .collect(),
            )
        };
        store.interrupt_subagents(parent, &known)?;
        let reports = store.undelivered_reports(parent)?;
        let mut deliveries = self.deliveries();
        let mut queued = 0;
        for saved in reports {
            let record = saved.record;
            if unsettled.contains(&record.session_id) || deliveries.holds(&record.session_id) {
                continue;
            }
            deliveries.queue.push_back(SubagentCompletion {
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
        drop(deliveries);
        if queued > 0 {
            self.bump();
        }
        Ok(queued)
    }
}

/// Run a store write, trying again a few times when it fails: a worker's
/// last write must not be lost to a briefly busy database.
fn with_retries<T>(mut write: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 0;
    loop {
        match write() {
            Ok(value) => return Ok(value),
            Err(error) if attempt >= 4 => return Err(error),
            Err(_) => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(50 << attempt));
            }
        }
    }
}

#[cfg(test)]
mod spawn_failure_tests {
    use super::*;
    use builder_config::Profile;
    use builder_core::domain::session::SessionRepository;
    use builder_provider::{Event, Provider};
    use builder_store::Store;
    use builder_tools::Workspace;
    use serde_json::Value;

    struct DummyProvider;
    impl Provider for DummyProvider {
        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            Ok(Message::text(Role::Assistant, "ok"))
        }
    }

    #[test]
    fn spawn_thread_failure_leaves_no_fake_crash_or_orphaned_running_row() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut parent_store = Store::open(home.path()).unwrap();
        let parent = parent_store
            .create("parent", "local", dir.path(), "sys")
            .unwrap();
        let child_store = Store::open(home.path()).unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let profile = Profile::default();
        let endpoint_key = profile.endpoint_key();

        let manager = SubagentManager::new(false);
        let err = manager
            .spawn_subagent_with(
                child_store,
                SpawnSubagentRequest {
                    parent_session: parent.clone(),
                    call_id: "call-1".into(),
                    description: "inspect".into(),
                    prompt: "check".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    mode: SubagentMode::Background,
                    profile: profile.clone(),
                    requested_model: None,
                    workspace: workspace.clone(),
                    provider: Box::new(DummyProvider),
                    parallel_capacity: None,
                    gate_active: false,
                },
                |_, _| Err(std::io::Error::other("simulated thread exhaustion")),
            )
            .err()
            .expect("spawn failure must propagate");
        assert!(format!("{err:#}").contains("Failed to spawn subagent worker thread"));

        // No fake crash completion queued, no leaked endpoint count, and no
        // orphaned Running SQLite row.
        assert!(manager.take_completions(Some(&parent)).is_empty());
        assert_eq!(manager.active_on_endpoint(&endpoint_key), 0);
        assert!(manager.snapshots_for_parent(&parent).is_empty());
        let records = parent_store.list_subagents(&parent).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, SubagentStatus::Failed);
        assert!(
            parent_store
                .undelivered_reports(&parent)
                .unwrap()
                .is_empty(),
            "spawn error was returned synchronously, so recovery must not queue a duplicate report"
        );

        // Same invariant for follow-up thread spawn failure.
        let followup_store = Store::open(home.path()).unwrap();
        let followup_err = manager
            .send_followup_message_with(
                followup_store,
                FollowupSubagentRequest {
                    parent_session: parent.clone(),
                    child_session: records[0].session_id.clone(),
                    description: "inspect".into(),
                    message: "follow up".into(),
                    profile,
                    workspace,
                    provider: Box::new(DummyProvider),
                    parallel_capacity: None,
                    gate_active: false,
                },
                |_, _| Err(std::io::Error::other("simulated thread exhaustion")),
            )
            .expect_err("followup spawn failure must propagate");
        assert!(format!("{followup_err:#}").contains("Failed to spawn subagent follow-up thread"));
        assert!(manager.take_completions(Some(&parent)).is_empty());
        assert_eq!(manager.active_on_endpoint(&endpoint_key), 0);
    }

    #[test]
    fn finish_releases_session_lock_and_endpoint_before_completion_is_visible() {
        use builder_core::domain::execution::ToolOutcome;
        use builder_core::domain::session::SessionLocks;
        use types::WorkerEnd;

        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut parent_store = Store::open(home.path()).unwrap();
        let parent = parent_store
            .create("parent", "local", dir.path(), "sys")
            .unwrap();
        let mut child_store = Store::open(home.path()).unwrap();
        let child = child_store
            .create_subagent(&parent, "call-lock", "child", "sys")
            .unwrap();
        let profile = Profile::default();
        let endpoint_key = profile.endpoint_key();
        child_store
            .record_subagent_start(
                &child,
                &SubagentStartMeta {
                    description: "inspect",
                    model: &profile.model,
                    isolation: SubagentIsolation::ReadOnly,
                    mode: SubagentMode::Background,
                    context_window: profile.context_tokens,
                },
            )
            .unwrap();

        let manager = SubagentManager::new(false);
        let endpoint_run = manager
            .endpoints
            .register_run(&endpoint_key, &profile.model, false)
            .unwrap();
        let held = child_store.lock(&child).unwrap();
        assert!(
            parent_store.lock(&child).is_err(),
            "session lock must be held while worker is active"
        );
        assert_eq!(manager.active_on_endpoint(&endpoint_key), 1);

        let (_detach_tx, detach_rx) = watch::channel(true);
        let mut guard = ActiveWorkerGuard {
            manager: Arc::clone(&manager),
            session_id: child.clone(),
            call_id: "call-lock".into(),
            parent_id: parent.clone(),
            description: "inspect".into(),
            model: profile.model.clone(),
            isolation: SubagentIsolation::ReadOnly,
            context_window: profile.context_tokens,
            started_at: Instant::now(),
            fg_tx: None,
            detach_rx,
            session_lock: Some(Box::new(held)),
            endpoint_run: Some(endpoint_run),
            disarmed: false,
        };

        guard.finish(
            &mut child_store,
            WorkerEnd {
                status: SubagentStatus::Completed,
                metrics: None,
                summary: Some("done"),
                error: None,
                report: "All good.".into(),
                tool_outcome: ToolOutcome::Succeeded,
            },
        );

        // Even before `guard` itself drops, completion is visible AND both the
        // OS session lock and endpoint slot are already released so an
        // immediate follow-up cannot race on Windows or Unix.
        assert!(manager.has_pending_completions(Some(&parent)));
        assert_eq!(manager.active_on_endpoint(&endpoint_key), 0);
        let relock = parent_store
            .lock(&child)
            .expect("session lock must already be released once completion is visible");
        drop(relock);
        drop(guard);
    }
}
