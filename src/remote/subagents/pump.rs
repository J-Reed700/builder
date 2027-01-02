//! Background subagent coordinator: approval draining, completion delivery
//! scheduling, and panic-safe delivery slot management.

use crate::remote::{Shared, auth::problem, error::Transient, execution, locked};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use builder_app::agent::{SubagentApprovalRequest, format_subagent_completion_prompt};
use builder_core::domain::session::{ChatListRepository, JournalRepository, SessionRepository};
use builder_remote_protocol::ApprovalAcceptedResponse;
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

/// How long a chat that could not take its subagents' reports is left alone.
/// Another process can free the chat without this host hearing of it, so the
/// chat is asked again, and each time opens the store.
pub(super) const DELIVERY_RETRY: Duration = Duration::from_secs(2);

/// Pending permission request raised by a running subagent, exposed in
/// `GET /api/status` and answered via `POST /api/approval`.
pub(crate) struct SubagentApprovalPending {
    pub request: SubagentApprovalRequest,
}

#[derive(Serialize)]
pub(crate) struct SubagentApprovalView<'a> {
    pub id: &'a str,
    pub session_id: &'a str,
    pub subagent_description: &'a str,
    pub tool: &'a str,
    pub description: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_reason: Option<&'a str>,
}

/// Start the host's single background coordinator for subagent approvals and
/// completion deliveries, if a Tokio runtime is active and the host is open.
/// Running this off the HTTP `GET /api/status` path keeps `GET` strictly
/// read-only and ensures completions deliver even without an active poller.
pub(crate) fn ensure_background_pump(shared: &Arc<Shared>) {
    if shared.closing.load(Ordering::Acquire) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if shared
        .subagent_pump_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let shared = Arc::clone(shared);
    let mut shutdown = shared.shutdown_tx.subscribe();
    handle.spawn(async move {
        let mut last_version = shared.subagents.version();
        loop {
            if shared.closing.load(Ordering::Acquire) || *shutdown.borrow() {
                break;
            }
            let approvals_changed = drain_approvals(&shared);
            dispatch_completions(&shared);
            let version = shared.subagents.version();
            if approvals_changed || version != last_version {
                last_version = version;
                shared.publish_subagents();
            }
            // Reports waiting for their chat need no faster turn: a run that
            // ends wakes this loop, and any other wait has its own delay.
            let active = !shared.subagents.panel_snapshots(None).is_empty()
                || !locked(&shared.subagent_approvals).is_empty();
            let delay = if active {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(250)
            };
            tokio::select! {
                biased;
                _ = execution::worker::cancelled(&mut shutdown) => break,
                _ = shared.subagent_wake.notified() => {},
                _ = tokio::time::sleep(delay) => {},
            }
        }
    });
}

/// Prune cancelled subagent approvals and move newly arrived requests into
/// `shared.subagent_approvals` so live prompts stay visible across `/api/status`
/// polls until answered or cancelled.
pub(crate) fn drain_approvals(shared: &Shared) -> bool {
    let mut map = locked(&shared.subagent_approvals);
    let before = map.len();
    map.retain(|_, pending| !pending.request.is_cancelled());
    let mut changed = map.len() != before;
    while let Some(request) = shared.subagents.take_approval(None) {
        if !request.is_cancelled() {
            map.insert(request.id.clone(), SubagentApprovalPending { request });
            changed = true;
        }
    }
    changed
}

/// Answer a pending subagent approval if `approval_id` belongs to one.
pub(crate) fn try_answer_approval(
    shared: &Shared,
    approval_id: &str,
    allow: bool,
) -> Option<Response> {
    let pending = {
        let mut map = locked(&shared.subagent_approvals);
        map.remove(approval_id)?
    };
    shared.publish_subagents();
    Some(if pending.request.respond(allow) {
        Json(ApprovalAcceptedResponse {
            accepted: true,
            status: None,
            result: None,
        })
        .into_response()
    } else {
        problem(StatusCode::CONFLICT, "Approval expired")
    })
}

/// Deliver finished background subagents' reports to their chats, each
/// batch as a follow-up turn the host starts. A chat that is running,
/// archived or paused on a turn keeps its reports queued: a report is not the
/// instruction a paused turn waits for from the person. One delivery per chat
/// at a time, and none for [`DELIVERY_RETRY`] after one the chat could not
/// take.
pub(super) fn dispatch_completions(shared: &Arc<Shared>) {
    if shared.closing.load(Ordering::Acquire) {
        return;
    }
    let busy: Vec<String> = {
        let registry = locked(&shared.registry);
        registry
            .runs
            .iter()
            .filter(|(_, run)| !run.done.load(Ordering::Acquire))
            .map(|(id, _)| id.clone())
            .collect()
    };
    let awaiting = shared.subagents.parents_awaiting_delivery();
    let now = Instant::now();
    locked(&shared.delivering).forget_all_but(&awaiting);
    for parent in awaiting {
        if busy.contains(&parent) || !locked(&shared.delivering).begin(&parent, now) {
            continue;
        }
        let mut delivery = Delivery {
            shared: Arc::clone(shared),
            parent,
            in_flight: Vec::new(),
            refused: false,
        };
        tokio::spawn(async move { deliver_reports(&mut delivery).await });
    }
}

/// The chats a delivery of subagent reports is under way for, and when those
/// that could not take one are tried again.
#[derive(Default)]
pub(crate) struct DeliverySlots {
    under_way: HashSet<String>,
    retry_at: HashMap<String, Instant>,
}

impl DeliverySlots {
    /// Take `parent`'s slot, unless a delivery holds it or its retry is not
    /// due at `now`.
    pub(super) fn begin(&mut self, parent: &str, now: Instant) -> bool {
        if self.retry_at.get(parent).is_some_and(|at| now < *at) {
            return false;
        }
        self.retry_at.remove(parent);
        self.under_way.insert(parent.to_owned())
    }

    /// Free `parent`'s slot, for a delivery from `retry_at` on if given.
    pub(super) fn end(&mut self, parent: &str, retry_at: Option<Instant>) {
        self.under_way.remove(parent);
        if let Some(at) = retry_at {
            self.retry_at.insert(parent.to_owned(), at);
        }
    }

    /// Drop the retries of chats whose reports no longer wait: a run of the
    /// chat may have taken them.
    pub(super) fn forget_all_but(&mut self, awaiting: &[String]) {
        self.retry_at.retain(|parent, _| awaiting.contains(parent));
    }

    #[cfg(test)]
    pub(super) fn under_way_is_empty(&self) -> bool {
        self.under_way.is_empty()
    }

    #[cfg(test)]
    pub(super) fn contains_under_way(&self, parent: &str) -> bool {
        self.under_way.contains(parent)
    }

    #[cfg(test)]
    pub(super) fn retry_at_for(&self, parent: &str) -> Option<Instant> {
        self.retry_at.get(parent).copied()
    }
}

/// One chat's delivery. However it ends, a panic included, it releases the
/// reports it took and did not settle, and the chat is free for the next
/// delivery: the store still holds those reports as undelivered, and the
/// chat's next run queues them again ([`SubagentManager::recover`]).
///
/// [`SubagentManager::recover`]: builder_app::agent::SubagentManager::recover
pub(super) struct Delivery {
    shared: Arc<Shared>,
    parent: String,
    /// The sessions of the reports taken for this delivery and not settled.
    in_flight: Vec<String>,
    /// The chat could not take its reports for now; they are still queued.
    refused: bool,
}

impl Delivery {
    #[cfg(test)]
    pub(super) fn for_test(shared: Arc<Shared>, parent: &str, in_flight: Vec<String>) -> Self {
        Self {
            shared,
            parent: parent.to_owned(),
            in_flight,
            refused: false,
        }
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        self.shared.subagents.settle(&self.in_flight);
        let retry_at = self.refused.then(|| Instant::now() + DELIVERY_RETRY);
        locked(&self.shared.delivering).end(&self.parent, retry_at);
    }
}

/// Whether a chat can take its subagents' reports now.
enum Readiness {
    Ready,
    /// Archived, or paused on a turn: the reports wait, queued.
    Waiting,
    /// The chat is gone: so are its reports.
    Gone,
}

async fn deliver_reports(delivery: &mut Delivery) {
    let shared = Arc::clone(&delivery.shared);
    let parent = delivery.parent.clone();
    let parent_check = parent.clone();
    let readiness = shared
        .with_store(move |_shared, store| {
            if store.session(&parent_check).is_err() {
                return Ok(Readiness::Gone);
            }
            Ok(
                if store.chat_archived(&parent_check)? || store.chat_pending(&parent_check)? {
                    Readiness::Waiting
                } else {
                    Readiness::Ready
                },
            )
        })
        .await;
    match readiness {
        Ok(Readiness::Ready) => {}
        Ok(Readiness::Gone) => {
            let gone = shared.subagents.take_completions(Some(&parent));
            shared.subagents.settle(&session_ids(&gone));
            return;
        }
        _ => {
            delivery.refused = true;
            return;
        }
    }
    let items = shared
        .subagents
        .take_batch(&parent, execution::MAX_PROMPT_BYTES);
    if items.is_empty() {
        return;
    }
    let ids = session_ids(&items);
    delivery.in_flight.clone_from(&ids);
    let prompt = format_subagent_completion_prompt(&items);
    let response =
        execution::trigger_background_followup(Arc::clone(&shared), parent, prompt, ids.clone())
            .await;
    let transient = response.status() == StatusCode::SERVICE_UNAVAILABLE
        || response.extensions().get::<Transient>().is_some();
    if response.status() == StatusCode::ACCEPTED {
        // The run saved the message and marked the reports delivered with it.
        shared.subagents.settle(&ids);
    } else if transient {
        // Busy for now (a run, another process, the host's run limit), or
        // paused or archived since it was checked: tried again later.
        shared.subagents.requeue(items);
        delivery.refused = true;
    } else {
        // Refused for good (an unrunnable profile, a run that could not
        // start): the store keeps them undelivered, and the chat's next run
        // finds them ([`SubagentManager::recover`]).
        shared.subagents.settle(&ids);
    }
    delivery.in_flight.clear();
}

fn session_ids(items: &[builder_app::agent::SubagentCompletion]) -> Vec<String> {
    items.iter().map(|item| item.session_id.clone()).collect()
}
