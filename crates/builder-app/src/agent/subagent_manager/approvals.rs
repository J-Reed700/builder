//! Subagent permission-prompt broker.
//!
//! Guarantees:
//! - **No silent timeout**: a subagent waiting for user approval waits until
//!   the user responds, the subagent is stopped, or the frontend drops the
//!   request.
//! - **No stale prompts**: stopping a subagent, cancelling it, or exiting the
//!   approval wait for any reason (including a worker panic) immediately marks
//!   the request cancelled and removes it from the queue so neither the
//!   terminal nor the remote Web UI ever presents a dead prompt.
use crate::agent::Approval;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};
use tokio::sync::watch;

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
    reply: std_mpsc::SyncSender<bool>,
    cancelled: Arc<AtomicBool>,
}

impl SubagentApprovalRequest {
    /// Whether the requesting subagent was stopped or already finished waiting,
    /// meaning this prompt must no longer be displayed to the user.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Deliver the user's decision back to the waiting subagent. Returns
    /// `false` if the prompt was already cancelled or the subagent is gone.
    pub fn respond(self, allow: bool) -> bool {
        if self.is_cancelled() {
            return false;
        }
        self.reply.send(allow).is_ok()
    }
}

#[derive(Clone, Copy)]
pub(super) struct ApprovalRequestMeta<'a> {
    pub call_id: &'a str,
    pub session_id: &'a str,
    pub parent_id: &'a str,
    pub subagent_description: &'a str,
}

struct ActiveApproval {
    session_id: String,
    cancelled: Arc<AtomicBool>,
}

struct BrokerState {
    queue: VecDeque<SubagentApprovalRequest>,
    /// Tracks every live approval (queued OR already popped by a frontend) so
    /// stopping a subagent immediately marks already-taken prompts stale.
    active: HashMap<String, ActiveApproval>,
}

/// Thread-safe broker for subagent permission prompts.
pub(super) struct ApprovalBroker {
    state: Arc<Mutex<BrokerState>>,
}

impl ApprovalBroker {
    pub(super) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(BrokerState {
                queue: VecDeque::new(),
                active: HashMap::new(),
            })),
        }
    }

    pub(super) fn has_pending(&self, parent_id: Option<&str>) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .queue
            .iter()
            .any(|req| !req.is_cancelled() && parent_id.is_none_or(|p| req.parent_id == p))
    }

    pub(super) fn take_next(&self, parent_id: Option<&str>) -> Option<SubagentApprovalRequest> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.queue.retain(|req| !req.is_cancelled());
        let pos = state
            .queue
            .iter()
            .position(|req| parent_id.is_none_or(|p| req.parent_id == p))?;
        state.queue.remove(pos)
    }

    /// Immediately cancel and purge all pending or in-flight approval requests
    /// belonging to `session_id`. Returns `true` if any approval was affected.
    pub(super) fn cancel_for_session(&self, session_id: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for active in state.active.values() {
            if active.session_id == session_id && !active.cancelled.swap(true, Ordering::AcqRel) {
                changed = true;
            }
        }
        let before = state.queue.len();
        state.queue.retain(|req| req.session_id != session_id);
        changed || state.queue.len() != before
    }

    /// Immediately cancel and purge all pending or in-flight approval requests.
    pub(super) fn cancel_all(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for active in state.active.values() {
            active.cancelled.store(true, Ordering::Release);
        }
        state.queue.clear();
    }

    /// Enqueue a permission request and block until the user answers, the
    /// subagent is cancelled, or the frontend drops the request. Never
    /// silently denies on a wall-clock timeout, and always cleans up the queue
    /// via an RAII guard on exit or panic.
    pub(super) fn request(
        &self,
        meta: ApprovalRequestMeta<'_>,
        approval: &Approval<'_>,
        cancel_rx: &watch::Receiver<bool>,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> bool {
        let id = uuid::Uuid::new_v4().to_string();
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let req = SubagentApprovalRequest {
            id: id.clone(),
            call_id: meta.call_id.to_owned(),
            session_id: meta.session_id.to_owned(),
            parent_id: meta.parent_id.to_owned(),
            subagent_description: meta.subagent_description.to_owned(),
            tool: approval.action.tool_name().to_owned(),
            description: approval.action.description(),
            ask_reason: approval.ask_reason.map(str::to_owned),
            reply: reply_tx,
            cancelled: Arc::clone(&cancelled),
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.active.insert(
                id.clone(),
                ActiveApproval {
                    session_id: meta.session_id.to_owned(),
                    cancelled: Arc::clone(&cancelled),
                },
            );
            state.queue.push_back(req);
        }
        on_change();

        let _cleanup = ApprovalCleanupGuard {
            state: Arc::clone(&self.state),
            id,
            cancelled: Arc::clone(&cancelled),
            on_change: Box::new(on_change),
        };

        loop {
            if *cancel_rx.borrow() || cancelled.load(Ordering::Acquire) {
                return false;
            }
            match reply_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(choice) => return choice,
                Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std_mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        }
    }
}

struct ApprovalCleanupGuard {
    state: Arc<Mutex<BrokerState>>,
    id: String,
    cancelled: Arc<AtomicBool>,
    on_change: Box<dyn Fn() + Send + Sync>,
}

impl Drop for ApprovalCleanupGuard {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.active.remove(&self.id);
            state.queue.retain(|req| req.id != self.id);
        }
        (self.on_change)();
    }
}
