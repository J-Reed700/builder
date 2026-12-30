//! Background and foreground subagent lifecycle manager.
//!
//! Owns the live state of running and recently finished subagents, delegates
//! per-endpoint concurrency and `llama-gate` model-switch coordination to
//! [`endpoint::EndpointCoordinator`], delegates permission routing to
//! [`approvals::ApprovalBroker`], delegates delivery queue & recovery to
//! [`delivery`], delegates worker spawning to [`spawn`], delegates terminal
//! finalization to [`lifecycle`], delegates worker execution to [`worker`],
//! promotes foreground subagents to background on Ctrl+B, recovers crashed
//! worker threads via RAII guards, and delivers completion reports to the
//! parent's running turn or, when it is idle, for an automatic follow-up turn.
mod approvals;
mod delivery;
mod endpoint;
mod format;
mod lifecycle;
mod spawn;
#[cfg(test)]
mod spawn_tests;
#[cfg(test)]
mod tests;
mod types;
mod worker;

pub use approvals::SubagentApprovalRequest;
pub use endpoint::{EndpointSwitchDecision, EndpointSwitchPermit, ResolvedSubagentModel};
pub use format::{format_activity, format_completion_prompt};
pub use types::{
    EndpointSlotSummary, FollowupSubagentRequest, ForegroundWaitOutcome, SpawnSubagentRequest,
    SubagentCompletion, SubagentSnapshot,
};

use approvals::{ApprovalBroker, ApprovalRequestMeta};
use endpoint::EndpointCoordinator;
use format::live_snapshot;
use types::{Deliveries, LiveEntry};

use crate::agent::Approval;
use builder_config::Profile;
use builder_core::domain::subagent::{SubagentMode, SubagentStatus};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;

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

    /// Per-endpoint slot utilization summary (`in_use`, `limit`, `queued`).
    pub fn slot_summary(&self) -> Vec<EndpointSlotSummary> {
        self.endpoints.slot_summary()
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

    /// The folders this parent's (or every parent's) worktree subagents are
    /// working in, by subagent session. A subagent's checkout is removed when
    /// it finishes, so only working ones have one.
    pub fn checkouts(&self, parent_id: Option<&str>) -> Vec<(SubagentSnapshot, PathBuf)> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .filter(|e| parent_id.is_none_or(|p| e.snapshot.parent_id == p))
            .filter_map(|e| Some((live_snapshot(e), e.checkout.clone()?)))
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
                SubagentStatus::WaitingForSlot
                | SubagentStatus::Running
                | SubagentStatus::WaitingApproval => true,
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
}
