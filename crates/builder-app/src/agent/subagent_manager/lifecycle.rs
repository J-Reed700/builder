//! Terminal state transitions, store persistence retries, foreground handoff,
//! and lock-release-before-completion ordering for [`SubagentManager`].

use super::{
    ForegroundWaitOutcome, SubagentCompletion, SubagentManager,
    types::{FinalizePayload, FinalizeResources},
};
use anyhow::Result;
use builder_core::domain::subagent::{
    SavedReport, SubagentFinishMeta, SubagentMode, SubagentRepository, SubagentStatus,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{oneshot, watch};

impl SubagentManager {
    pub(super) fn finalize_entry<S: SubagentRepository>(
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
        let persist_error =
            with_retries(|| child_store.finish_subagent(payload.session_id, &finish_meta))
                .err()
                .map(|error| {
                    format!(
                        "Subagent {} could not be saved as finished: {error:#}",
                        crate::short_id(payload.session_id)
                    )
                });
        drop(resources.session_lock);
        drop(resources.endpoint_run);

        self.close_entry(&payload);
        let session_id = payload.session_id.to_owned();
        if let Some(warning) = persist_error {
            self.update_entry(&session_id, |entry| {
                entry.snapshot.error.get_or_insert(warning);
            });
        }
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

    /// Settle a worker that ended without saying how ([`super::types::ActiveWorkerGuard`]):
    /// its report goes to the waiting call or the queue, and nothing is
    /// written, since it has no store left.
    pub(super) fn finalize_unsaved(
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
            entry.snapshot.slot_in_use = None;
            entry.snapshot.slot_limit = None;
            entry.snapshot.queue_position = None;
            if entry.active_started_at.is_none() {
                entry.snapshot.wait_elapsed_ms = entry.queued_at.elapsed().as_millis() as u64;
            }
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
            entry.checkout = None;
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
}

/// Run a store write, trying again a few times when it fails: a worker's
/// last write must not be lost to a briefly busy database.
pub(super) fn with_retries<T>(mut write: impl FnMut() -> Result<T>) -> Result<T> {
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
