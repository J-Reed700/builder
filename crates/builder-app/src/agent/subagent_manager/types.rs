//! Public DTOs and internal lifecycle types for [`super::SubagentManager`].

use super::{SubagentManager, endpoint::EndpointRunGuard};
use crate::agent::{Repositories, ToolFilter};
use builder_config::Profile;
use builder_core::domain::{
    execution::ToolOutcome,
    subagent::{SubagentIsolation, SubagentMode, SubagentStatus},
};
use builder_provider::DynProvider;
use builder_tools::Workspace;
use serde::{Deserialize, Serialize};
use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, watch};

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
    #[serde(default)]
    pub slot_in_use: Option<usize>,
    #[serde(default)]
    pub slot_limit: Option<usize>,
    #[serde(default)]
    pub queue_position: Option<usize>,
    #[serde(default)]
    pub wait_elapsed_ms: u64,
    pub finished_at_epoch_ms: Option<u64>,
    pub summary: Option<String>,
    pub error: Option<String>,
}

/// Per-endpoint slot utilization summary for the active agents control center.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EndpointSlotSummary {
    pub endpoint_key: String,
    pub in_use: usize,
    pub limit: usize,
    pub queued: usize,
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
    /// The parent's own tool filter, which the subagent stays within.
    pub tool_filter: Option<ToolFilter>,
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
    /// The parent's own tool filter, which the follow-up turn stays within.
    pub tool_filter: Option<ToolFilter>,
    pub provider: Box<dyn DynProvider + Send + Sync>,
    pub gate_active: bool,
}

pub(super) struct LiveEntry {
    pub snapshot: SubagentSnapshot,
    pub queued_at: Instant,
    pub active_started_at: Option<Instant>,
    pub started_at: Instant,
    pub finished_at: Option<Instant>,
    /// The folder a worktree subagent works in, for as long as it exists.
    pub checkout: Option<PathBuf>,
    pub cancel: watch::Sender<bool>,
    pub detach: watch::Sender<bool>,
    /// The last run of this subagent is over, and its report is saved and
    /// handed on (to the foreground call, or to the queue). Until then
    /// [`SubagentManager::recover`] leaves the subagent's record alone.
    pub settled: bool,
}

/// Reports on their way to parent sessions. A report is either queued or in
/// flight, never both, and never twice: [`SubagentManager::recover`] reads
/// the store's undelivered reports against this.
#[derive(Default)]
pub(super) struct Deliveries {
    /// Reports waiting to be delivered, oldest first.
    pub queue: VecDeque<SubagentCompletion>,
    /// Subagent sessions whose report was taken for delivery and has been
    /// neither settled ([`SubagentManager::settle`]) nor put back
    /// ([`SubagentManager::requeue`]), with their parent's.
    pub in_flight: HashMap<String, String>,
}

impl Deliveries {
    pub fn holds(&self, session_id: &str) -> bool {
        self.in_flight.contains_key(session_id)
            || self.queue.iter().any(|item| item.session_id == session_id)
    }
}

pub(super) struct FinalizePayload<'a> {
    pub session_id: &'a str,
    pub call_id: &'a str,
    pub parent_id: &'a str,
    pub description: &'a str,
    pub model: &'a str,
    pub isolation: SubagentIsolation,
    pub status: SubagentStatus,
    pub actions: usize,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub total_tokens: u64,
    pub elapsed: Duration,
    pub summary: Option<&'a str>,
    pub error: Option<&'a str>,
    pub report: String,
    pub tool_outcome: ToolOutcome,
}

/// Point-in-time usage counters captured when finalizing a worker.
#[derive(Debug, Clone, Copy)]
pub(super) struct WorkerMetrics {
    pub actions: usize,
    pub context_used: usize,
    pub context_window: usize,
    pub total_tokens: u64,
}

pub(super) struct FinalizeResources {
    pub fg_tx: Option<oneshot::Sender<ForegroundWaitOutcome>>,
    pub session_lock: Option<Box<dyn Any + Send>>,
    pub endpoint_run: Option<EndpointRunGuard>,
}

/// RAII guard installed on every subagent worker thread. Guarantees that even
/// on an unexpected panic or early return, the live entry transitions to
/// `SubagentStatus::Failed`, pending approvals are purged, endpoint run
/// tracking and session lock are released, and either the foreground caller or
/// the background completion queue receives an explicit failure report.
pub(super) struct ActiveWorkerGuard {
    pub manager: Arc<SubagentManager>,
    pub session_id: String,
    pub call_id: String,
    pub parent_id: String,
    pub description: String,
    pub model: String,
    pub isolation: SubagentIsolation,
    pub context_window: Option<usize>,
    pub active_started_at: Option<Instant>,
    pub fg_tx: Option<oneshot::Sender<ForegroundWaitOutcome>>,
    pub detach_rx: watch::Receiver<bool>,
    pub session_lock: Option<Box<dyn Any + Send>>,
    pub endpoint_run: Option<EndpointRunGuard>,
    pub disarmed: bool,
}

/// How a worker ended, as its completion reports it; who the worker was is
/// its guard's to say.
pub(super) struct WorkerEnd<'a> {
    pub status: SubagentStatus,
    /// What the worker used; `None` when it ended before doing any work.
    pub metrics: Option<WorkerMetrics>,
    pub summary: Option<&'a str>,
    pub error: Option<&'a str>,
    pub report: String,
    pub tool_outcome: ToolOutcome,
}

impl ActiveWorkerGuard {
    /// Record how the worker ended and hand its report to whoever waits for
    /// it; the guard has nothing left to do when it drops.
    pub(super) fn finish<S: Repositories>(&mut self, store: &mut S, end: WorkerEnd<'_>) {
        let resources = FinalizeResources {
            fg_tx: self.fg_tx.take(),
            session_lock: self.session_lock.take(),
            endpoint_run: self.endpoint_run.take(),
        };
        self.disarmed = true;
        self.manager
            .finalize_entry(store, self.payload(end), resources, &self.detach_rx);
    }

    /// The worker failed before it did any work.
    pub(super) fn fail<S: Repositories>(&mut self, store: &mut S, error: &str) {
        self.finish(
            store,
            WorkerEnd {
                status: SubagentStatus::Failed,
                metrics: None,
                summary: None,
                error: Some(error),
                report: format!("ERROR: {error}"),
                tool_outcome: ToolOutcome::Failed,
            },
        );
    }

    /// The person stopped the worker after it used `metrics`.
    pub(super) fn stop<S: Repositories>(&mut self, store: &mut S, metrics: Option<WorkerMetrics>) {
        let report = format!("Subagent stopped by user · {}", self.description);
        self.finish(
            store,
            WorkerEnd {
                status: SubagentStatus::Stopped,
                metrics,
                summary: None,
                error: Some("Stopped by user"),
                report,
                tool_outcome: ToolOutcome::Failed,
            },
        );
    }

    fn payload<'s>(&'s self, end: WorkerEnd<'s>) -> FinalizePayload<'s> {
        let (actions, context_used, context_window, total_tokens) = match end.metrics {
            Some(used) => (
                used.actions,
                used.context_used,
                Some(used.context_window),
                used.total_tokens,
            ),
            None => (0, 0, self.context_window, 0),
        };
        FinalizePayload {
            session_id: &self.session_id,
            call_id: &self.call_id,
            parent_id: &self.parent_id,
            description: &self.description,
            model: &self.model,
            isolation: self.isolation,
            status: end.status,
            actions,
            context_used,
            context_window,
            total_tokens,
            elapsed: self
                .active_started_at
                .map_or(Duration::ZERO, |started| started.elapsed()),
            summary: end.summary,
            error: end.error,
            report: end.report,
            tool_outcome: end.tool_outcome,
        }
    }
}

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        drop(self.session_lock.take());
        drop(self.endpoint_run.take());
        let msg = "Subagent worker crashed unexpectedly";
        let report = format!("ERROR: {msg} · {}", self.description);
        let fg_tx = self.fg_tx.take();
        let end = WorkerEnd {
            status: SubagentStatus::Failed,
            metrics: None,
            summary: None,
            error: Some(msg),
            report,
            tool_outcome: ToolOutcome::Failed,
        };
        self.manager
            .finalize_unsaved(self.payload(end), fg_tx, &self.detach_rx);
    }
}
