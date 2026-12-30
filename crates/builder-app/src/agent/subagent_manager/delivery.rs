//! Completion delivery queue and crash recovery for [`SubagentManager`].

use super::{
    SubagentCompletion, SubagentManager,
    format::{COMPLETION_SEPARATOR, format_completion_prompt, format_turn_note},
    types::Deliveries,
};
use anyhow::Result;
use builder_core::domain::{
    protocol::{Message, Role},
    session::JournalRepository,
    subagent::SubagentRepository,
};
use std::collections::VecDeque;

impl SubagentManager {
    pub(super) fn deliveries(&self) -> std::sync::MutexGuard<'_, Deliveries> {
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

    /// Add `parent`'s queued reports, as many as [`Self::take_batch`] gives
    /// for `max_bytes`, to its journal as a note to the turn it is running.
    /// Returns the descriptions of the subagents they came from.
    pub(in crate::agent) fn deliver_to_turn(
        &self,
        store: &mut (impl JournalRepository + SubagentRepository),
        parent: &str,
        max_bytes: usize,
    ) -> Result<Vec<String>> {
        let items = self.take_batch(parent, max_bytes);
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let note = Message::text(Role::User, format_turn_note(&items));
        if let Err(error) = store.append(parent, &note) {
            self.requeue(items);
            return Err(error);
        }
        let (ids, descriptions): (Vec<_>, Vec<_>) = items
            .into_iter()
            .map(|item| (item.session_id, item.description))
            .unzip();
        // In the journal now: delivered, whether or not it can be marked so.
        let marked = store.set_subagents_delivered(&ids, true);
        self.settle(&ids);
        marked?;
        Ok(descriptions)
    }

    /// Move the queued reports `pick` accepts, in order, to the caller; it is
    /// told how many it has accepted so far.
    fn take_where(
        &self,
        mut pick: impl FnMut(&SubagentCompletion, usize) -> bool,
    ) -> Vec<SubagentCompletion> {
        let mut deliveries = self.deliveries();
        let mut taken = Vec::new();
        let mut remaining = VecDeque::new();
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
