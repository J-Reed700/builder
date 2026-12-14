//! Public DTOs and internal lifecycle types for [`super::SubagentManager`].

use super::{SubagentManager, endpoint::EndpointRunGuard};
use builder_config::Profile;
use builder_core::domain::{
    execution::ToolOutcome,
    subagent::{SubagentIsolation, SubagentMode, SubagentStatus},
};
use builder_provider::DynProvider;
use builder_tools::Workspace;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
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

pub(super) struct LiveEntry {
    pub snapshot: SubagentSnapshot,
    pub started_at: Instant,
    pub finished_at: Option<Instant>,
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

/// Point-in-time usage counters captured when finalizing an interrupted worker.
#[derive(Debug, Clone, Copy)]
pub(super) struct WorkerMetrics {
    pub actions: usize,
    pub context_used: usize,
    pub context_window: usize,
    pub total_tokens: u64,
}

/// RAII guard installed on every subagent worker thread. Guarantees that even
/// on an unexpected panic or early return, the live entry transitions to
/// `SubagentStatus::Failed`, pending approvals are purged, endpoint run
/// tracking is released, and either the foreground caller or the background
/// completion queue receives an explicit failure report.
pub(super) struct ActiveWorkerGuard {
    pub manager: Arc<SubagentManager>,
    pub session_id: String,
    pub call_id: String,
    pub parent_id: String,
    pub description: String,
    pub model: String,
    pub isolation: SubagentIsolation,
    pub context_window: Option<usize>,
    pub started_at: Instant,
    pub fg_tx: Option<oneshot::Sender<ForegroundWaitOutcome>>,
    pub detach_rx: watch::Receiver<bool>,
    pub _endpoint_run: EndpointRunGuard,
    pub disarmed: bool,
}

impl ActiveWorkerGuard {
    pub(super) fn take_fg_tx(&mut self) -> Option<oneshot::Sender<ForegroundWaitOutcome>> {
        self.fg_tx.take()
    }

    pub(super) fn disarm(&mut self) {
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
        self.manager.finalize_unsaved(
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
