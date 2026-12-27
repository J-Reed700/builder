//! Lazy, zero-extra-history-load read and query deduplication scoped to a
//! single `recover_tools` pass.

use super::Admitted;
use crate::agent::read_dedup;
use builder_core::domain::{execution::ToolOutcome, protocol::Message, session::JournalRepository};
use builder_tools::Action;
use std::collections::{HashMap, HashSet};

/// Lazy, zero-extra-history-load deduplicator scoped to a single `recover_tools`
/// pass. Reuses the `messages` already loaded at entry and the `outcomes`
/// already loaded by `admit`, indexing the active turn at most once and
/// querying `tool_result_seqs` only if a duplicate is actually hit.
pub(super) struct BatchReadDeduper<'a> {
    messages: &'a [Message],
    /// Results the model saw shortened in the request it is answering.
    folded: HashSet<String>,
    index: Option<read_dedup::TurnReadIndex>,
    pending_mutations: Vec<String>,
    pending_clear_queries: bool,
    tool_seqs: Option<HashMap<String, i64>>,
    offers_history_read: bool,
}

impl<'a> BatchReadDeduper<'a> {
    pub(super) fn new(
        messages: &'a [Message],
        folded: HashSet<String>,
        offers_history_read: bool,
    ) -> Self {
        Self {
            messages,
            folded,
            index: None,
            pending_mutations: Vec::new(),
            pending_clear_queries: false,
            tool_seqs: None,
            offers_history_read,
        }
    }

    pub(super) fn record_mutation(&mut self, path: &str) {
        if let Some(index) = self.index.as_mut() {
            index.record_mutation(path);
        } else {
            self.pending_mutations.push(path.to_owned());
            self.pending_clear_queries = true;
        }
    }

    pub(super) fn clear_queries(&mut self) {
        if let Some(index) = self.index.as_mut() {
            index.clear_queries();
        } else {
            self.pending_clear_queries = true;
        }
    }

    pub(super) fn apply_to_batch(
        &mut self,
        store: &impl JournalRepository,
        session: &str,
        outcomes: &HashMap<String, ToolOutcome>,
        admitted: &[Admitted<'_>],
        results: &mut [(String, ToolOutcome)],
    ) {
        let has_dedupable = admitted
            .iter()
            .zip(results.iter())
            .any(|(entry, (_, outcome))| {
                entry.refusal.is_none()
                    && *outcome == ToolOutcome::Succeeded
                    && (matches!(&entry.action, Ok(Action::ReadFile { .. }))
                        || read_dedup::is_dedupable_query_tool(&entry.call.function.name))
            });
        if !has_dedupable {
            return;
        }

        if self.index.is_none() {
            let mut idx =
                read_dedup::TurnReadIndex::from_messages(self.messages, outcomes, &self.folded);
            for path in self.pending_mutations.drain(..) {
                idx.record_mutation(&path);
            }
            if self.pending_clear_queries {
                idx.clear_queries();
                self.pending_clear_queries = false;
            }
            self.index = Some(idx);
        }

        for (entry, (result, outcome)) in admitted.iter().zip(results.iter_mut()) {
            if entry.refusal.is_some() || *outcome != ToolOutcome::Succeeded {
                continue;
            }
            if let Ok(Action::ReadFile { path, .. }) = &entry.action {
                self.dedup_read_file(store, session, &entry.call.id, path, result);
            } else if read_dedup::is_dedupable_query_tool(&entry.call.function.name) {
                self.dedup_query_tool(
                    store,
                    session,
                    &entry.call.id,
                    &entry.call.function.name,
                    &entry.call.function.arguments,
                    result,
                );
            }
        }
    }

    fn dedup_read_file(
        &mut self,
        store: &impl JournalRepository,
        session: &str,
        call_id: &str,
        path: &str,
        result: &mut String,
    ) {
        let hit = if result.len() >= read_dedup::READ_DEDUP_MIN_BYTES {
            self.index
                .as_ref()
                .and_then(|index| index.find_duplicate(path, result))
        } else {
            None
        };
        if let Some(hit) = hit {
            let earlier_seq = self.lookup_earlier_seq(store, session, &hit.earlier_call_id);
            let pointer = hit.format_pointer(earlier_seq);
            if pointer.len() < result.len() {
                *result = pointer;
                return;
            }
        }
        if let Some(index) = self.index.as_mut() {
            index.record_read(call_id, path, result);
        }
    }

    fn dedup_query_tool(
        &mut self,
        store: &impl JournalRepository,
        session: &str,
        call_id: &str,
        tool_name: &str,
        raw_args: &str,
        result: &mut String,
    ) {
        let hit = if result.len() >= read_dedup::QUERY_DEDUP_MIN_BYTES {
            self.index
                .as_ref()
                .and_then(|index| index.find_duplicate_query(tool_name, raw_args, result))
        } else {
            None
        };
        if let Some(hit) = hit {
            let earlier_seq = self.lookup_earlier_seq(store, session, &hit.earlier_call_id);
            let pointer = hit.format_pointer(earlier_seq);
            if pointer.len() < result.len() {
                *result = pointer;
                return;
            }
        }
        if let Some(index) = self.index.as_mut() {
            index.record_query(call_id, tool_name, raw_args, result);
        }
    }

    fn lookup_earlier_seq(
        &mut self,
        store: &impl JournalRepository,
        session: &str,
        earlier_call_id: &str,
    ) -> Option<i64> {
        if !self.offers_history_read {
            return None;
        }
        let seqs = self
            .tool_seqs
            .get_or_insert_with(|| store.tool_result_seqs(session).unwrap_or_default());
        seqs.get(earlier_call_id).copied()
    }
}
