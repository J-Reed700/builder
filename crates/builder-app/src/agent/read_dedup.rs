//! Pure in-context deduplication for redundant `read_file` results within the
//! active user turn.
//!
//! Because outbound micro-compaction protects non-superseded active-turn reads
//! (`ActiveTurnProtection::PreserveActiveTurnReads`), any earlier read in the
//! active turn that has not been superseded or invalidated by a mutation is
//! guaranteed to remain verbatim in the outbound prompt. When a fresh disk read
//! returns lines that are already verbatim in the active turn for the exact
//! same file content (`Source-SHA256` match, or exact byte match when no header
//! hash is present), replacing the redundant body with a short pointer stops
//! re-read loops and avoids duplicating kilobytes into context.
//!
//! [`TurnReadIndex`] builds a lightweight per-path index once from the messages
//! already loaded for a tool batch and updates incrementally as reads and edits
//! commit, avoiding repeated SQLite history queries on every `read_file`.
use super::micro_compact::{
    normalize_tool_path, original_pointer, parse_returned_line_range, parse_source_hash,
};
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role, ToolCall},
};
use builder_tools::Action;
use std::collections::HashMap;

/// Minimum fresh `read_file` response size eligible for in-context
/// deduplication. Avoids replacing tiny snippets where the pointer would be as
/// large as the content itself.
pub(super) const READ_DEDUP_MIN_BYTES: usize = 1024;

/// Compact metadata for one live verbatim `read_file` result in the active turn.
#[derive(Debug, Clone)]
struct IndexedRead {
    call_id: String,
    source_hash: Option<String>,
    returned_range: Option<(usize, usize)>,
    has_midline_cut: bool,
    /// Only retained when `source_hash` is absent (non-standard or synthetic
    /// read output), so normal hashed reads hold zero copies of file text.
    fallback_content: Option<String>,
}

impl IndexedRead {
    fn from_output(call_id: &str, content: &str) -> Self {
        let source_hash = parse_source_hash(content).map(str::to_owned);
        let returned_range = parse_returned_line_range(content);
        let has_midline_cut = content.contains("was cut at …");
        let fallback_content = source_hash.is_none().then(|| content.to_owned());
        Self {
            call_id: call_id.to_owned(),
            source_hash,
            returned_range,
            has_midline_cut,
            fallback_content,
        }
    }

    fn covers(
        &self,
        fresh_content: &str,
        fresh_hash: Option<&str>,
        fresh_range: Option<(usize, usize)>,
    ) -> bool {
        if let Some(fallback) = self.fallback_content.as_deref() {
            return fallback == fresh_content;
        }
        let (Some(earlier_hash), Some(fresh_hash), Some((fresh_start, fresh_end))) =
            (self.source_hash.as_deref(), fresh_hash, fresh_range)
        else {
            return false;
        };
        if earlier_hash != fresh_hash || self.has_midline_cut {
            return false;
        }
        matches!(
            self.returned_range,
            Some((earlier_start, earlier_end))
                if earlier_start <= fresh_start && earlier_end >= fresh_end
        )
    }
}

/// A verified earlier read in the active user turn that already holds every
/// line of a freshly read file slice verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DuplicateRead {
    pub(super) path: String,
    pub(super) requested_range: Option<(usize, usize)>,
    pub(super) earlier_range: Option<(usize, usize)>,
    pub(super) earlier_call_id: String,
}

impl DuplicateRead {
    /// Format a concise pointer instructing the model to use the verbatim lines
    /// already present earlier in the active turn.
    pub(super) fn format_pointer(&self, earlier_seq: Option<i64>) -> String {
        let range_note = match (self.requested_range, self.earlier_range) {
            (Some((rs, re)), Some((es, ee))) if es == rs && ee == re => {
                format!(" (lines {rs}-{re})")
            }
            (Some((rs, re)), Some((es, ee))) => {
                format!(" (lines {rs}-{re}, covered by lines {es}-{ee})")
            }
            (Some((rs, re)), None) => format!(" (lines {rs}-{re})"),
            (None, Some((es, ee))) => format!(" (lines {es}-{ee})"),
            (None, None) => String::new(),
        };
        let retrieval = match earlier_seq {
            Some(seq) => format!(
                " Use the verbatim lines already above in this turn (or {}); do not re-read unchanged lines.",
                original_pointer(Some(seq))
            ),
            None => {
                " Use the verbatim lines already above in this turn; do not re-read unchanged lines."
                    .to_owned()
            }
        };
        format!(
            "[Already in context: {}{} is unchanged since an earlier read in this turn.{}]",
            self.path, range_note, retrieval
        )
    }
}

/// Per-path index of live verbatim `read_file` results in the active user turn.
///
/// Safety guarantees:
/// - Never indexes reads from **prior** user turns (which micro-compaction may
///   fold in the outbound prompt).
/// - Clears all indexed reads for a path on any `Changed` file mutation
///   targeting that path.
/// - Compares the freshly read `Source-SHA256` from disk against the indexed
///   `Source-SHA256` so external changes (e.g. via shell commands or an outside
///   editor) always miss and return the fresh text verbatim.
/// - Matches newest-first per path so if an earlier narrow read was superseded
///   by a wider read in the same turn, the pointer always references the newest
///   live copy.
#[derive(Debug, Default)]
pub(super) struct TurnReadIndex {
    by_path: HashMap<String, Vec<IndexedRead>>,
}

impl TurnReadIndex {
    /// Build the index once from the already-loaded active session messages and
    /// tool outcomes.
    pub(super) fn from_messages(
        messages: &[Message],
        outcomes: &HashMap<String, ToolOutcome>,
    ) -> Self {
        let current_turn_start = messages
            .iter()
            .rposition(|m| m.role == Role::User)
            .unwrap_or(0);
        let turn_messages = &messages[current_turn_start..];
        let calls: HashMap<&str, &ToolCall> = turn_messages
            .iter()
            .flat_map(|m| &m.tool_calls)
            .map(|c| (c.id.as_str(), c))
            .collect();

        let mut index = Self::default();
        for msg in turn_messages {
            if msg.role != Role::Tool {
                continue;
            }
            let Some(call_id) = msg.tool_call_id.as_deref() else {
                continue;
            };
            let Some(call) = calls.get(call_id) else {
                continue;
            };
            let Ok(action) = Action::from_call(call) else {
                continue;
            };

            if action.is_file_mutation()
                && outcomes.get(call_id) == Some(&ToolOutcome::Changed)
                && let Some(path) = action.target_path()
            {
                index.record_mutation(path);
                continue;
            }

            if let Action::ReadFile { path, .. } = action
                && outcomes.get(call_id) == Some(&ToolOutcome::Succeeded)
                && let Some(content) = msg.content.as_deref()
            {
                index.record_read(call_id, &path, content);
            }
        }
        index
    }

    /// Record a freshly returned verbatim `read_file` output in the active turn.
    pub(super) fn record_read(&mut self, call_id: &str, path: &str, content: &str) {
        self.by_path
            .entry(normalize_tool_path(path))
            .or_default()
            .push(IndexedRead::from_output(call_id, content));
    }

    /// Invalidate all indexed reads for `path` after a `Changed` file mutation.
    pub(super) fn record_mutation(&mut self, path: &str) {
        self.by_path.remove(&normalize_tool_path(path));
    }

    /// Look up the newest active-turn verbatim read covering `fresh_content`.
    pub(super) fn find_duplicate(&self, path: &str, fresh_content: &str) -> Option<DuplicateRead> {
        if fresh_content.len() < READ_DEDUP_MIN_BYTES {
            return None;
        }
        let entries = self.by_path.get(&normalize_tool_path(path))?;
        let fresh_hash = parse_source_hash(fresh_content);
        let fresh_range = parse_returned_line_range(fresh_content);

        // Scan newest-first so a later wider read takes precedence over an
        // older narrow read that micro-compaction might collapse as superseded.
        for entry in entries.iter().rev() {
            if entry.covers(fresh_content, fresh_hash, fresh_range) {
                return Some(DuplicateRead {
                    path: path.to_owned(),
                    requested_range: fresh_range,
                    earlier_range: entry.returned_range,
                    earlier_call_id: entry.call_id.clone(),
                });
            }
        }
        None
    }
}

/// One-shot convenience wrapper used in tests.
#[cfg(test)]
fn deduplicate_current_turn_read(
    messages: &[Message],
    outcomes: &HashMap<String, ToolOutcome>,
    tool_seqs: &HashMap<String, i64>,
    path: &str,
    fresh_content: &str,
) -> Option<String> {
    let index = TurnReadIndex::from_messages(messages, outcomes);
    let duplicate = index.find_duplicate(path, fresh_content)?;
    let pointer = duplicate.format_pointer(tool_seqs.get(&duplicate.earlier_call_id).copied());
    (pointer.len() < fresh_content.len()).then_some(pointer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::Function;
    use serde_json::json;

    fn tool_call_msg(id: &str, name: &str, args: serde_json::Value) -> Message {
        let mut msg = Message::text(Role::Assistant, "");
        msg.tool_calls.push(ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: args.to_string(),
            },
        });
        msg
    }

    fn round(
        messages: &mut Vec<Message>,
        id: &str,
        name: &str,
        args: serde_json::Value,
        result: String,
    ) {
        messages.push(tool_call_msg(id, name, args));
        messages.push(Message::tool(id, result));
    }

    fn numbered_file(path: &str, hash: &str, first: usize, last: usize) -> String {
        let mut out = format!(
            "File: \"{path}\" · 8000 bytes\nSource-SHA256: {hash}\nLine format: number|source.\n"
        );
        for i in first..=last {
            out.push_str(&format!(
                "{i:>5}|pub fn handler_{i}() -> usize {{ /* padding-content-{i:04} */ {i} }}\n"
            ));
        }
        out
    }

    fn outcomes_for(messages: &[Message]) -> HashMap<String, ToolOutcome> {
        messages
            .iter()
            .flat_map(|m| &m.tool_calls)
            .map(|c| {
                let outcome = if c.function.name == "edit_file" {
                    ToolOutcome::Changed
                } else {
                    ToolOutcome::Succeeded
                };
                (c.id.clone(), outcome)
            })
            .collect()
    }

    #[test]
    fn deduplicates_exact_and_subrange_rereads_in_the_current_turn() {
        let mut messages = vec![Message::text(Role::User, "review pls")];
        let wide = numbered_file("src/overrides.rs", "hash-v1", 226, 430);
        round(
            &mut messages,
            "r1",
            "read_file",
            json!({"path": "src/overrides.rs", "start_line": 226, "end_line": 430}),
            wide.clone(),
        );
        let outcomes = outcomes_for(&messages);
        let seqs = HashMap::from([("r1".to_owned(), 42i64)]);

        // Exact re-read.
        let exact_ptr =
            deduplicate_current_turn_read(&messages, &outcomes, &seqs, "src/overrides.rs", &wide)
                .expect("exact re-read should deduplicate");
        assert!(exact_ptr.contains("Already in context: src/overrides.rs (lines 226-430)"));
        assert!(exact_ptr.contains("\"seq\":42"));

        // Sub-range re-read (like overrides.rs:328-426 after overrides.rs:226-430).
        let sub = numbered_file("src/overrides.rs", "hash-v1", 328, 426);
        let sub_ptr =
            deduplicate_current_turn_read(&messages, &outcomes, &seqs, "./src/overrides.rs", &sub)
                .expect("sub-range re-read should deduplicate");
        assert!(sub_ptr.contains("(lines 328-426, covered by lines 226-430)"));
        assert!(sub_ptr.len() < sub.len());
    }

    #[test]
    fn does_not_deduplicate_when_file_changed_on_disk_or_was_edited() {
        let mut messages = vec![Message::text(Role::User, "fix bug")];
        let v1 = numbered_file("src/a.rs", "hash-v1", 1, 80);
        round(
            &mut messages,
            "r1",
            "read_file",
            json!({"path": "src/a.rs"}),
            v1.clone(),
        );
        let outcomes = outcomes_for(&messages);

        // External disk change (hash changed without edit_file).
        let v2 = numbered_file("src/a.rs", "hash-v2", 1, 80);
        assert!(
            deduplicate_current_turn_read(&messages, &outcomes, &HashMap::new(), "src/a.rs", &v2)
                .is_none()
        );

        // Explicit edit_file mutation invalidates earlier read even if reverted to same hash.
        round(
            &mut messages,
            "e1",
            "edit_file",
            json!({"path": "src/a.rs", "old": "x", "new": "y"}),
            "Wrote src/a.rs".into(),
        );
        let outcomes = outcomes_for(&messages);
        assert!(
            deduplicate_current_turn_read(&messages, &outcomes, &HashMap::new(), "src/a.rs", &v1)
                .is_none()
        );
    }

    #[test]
    fn never_deduplicates_against_a_prior_turn_read() {
        let mut messages = vec![Message::text(Role::User, "turn 1")];
        let content = numbered_file("src/a.rs", "hash-v1", 1, 80);
        round(
            &mut messages,
            "r1",
            "read_file",
            json!({"path": "src/a.rs"}),
            content.clone(),
        );
        messages.push(Message::text(Role::User, "turn 2"));
        let outcomes = outcomes_for(&messages);
        // Prior-turn reads can be folded by micro-compaction, so turn 2 gets a
        // fresh verbatim copy (which in turn supersedes turn 1's copy).
        assert!(
            deduplicate_current_turn_read(
                &messages,
                &outcomes,
                &HashMap::new(),
                "src/a.rs",
                &content
            )
            .is_none()
        );
    }

    #[test]
    fn prefers_newest_covering_read_over_earlier_superseded_narrow_read() {
        let mut messages = vec![Message::text(Role::User, "review")];
        round(
            &mut messages,
            "r_narrow",
            "read_file",
            json!({"path": "src/a.rs"}),
            numbered_file("src/a.rs", "hash-v1", 10, 60),
        );
        round(
            &mut messages,
            "r_wide",
            "read_file",
            json!({"path": "src/a.rs"}),
            numbered_file("src/a.rs", "hash-v1", 1, 120),
        );
        let outcomes = outcomes_for(&messages);
        let index = TurnReadIndex::from_messages(&messages, &outcomes);
        let sub = numbered_file("src/a.rs", "hash-v1", 15, 55);
        let dup = index
            .find_duplicate("src/a.rs", &sub)
            .expect("should match");
        assert_eq!(dup.earlier_call_id, "r_wide");
        assert_eq!(dup.earlier_range, Some((1, 120)));
        assert!(dup.format_pointer(Some(20)).contains("\"seq\":20"));
    }

    #[test]
    fn incremental_index_tracks_same_batch_reads_and_invalidates_on_mutation() {
        let messages = vec![Message::text(Role::User, "inspect")];
        let mut index = TurnReadIndex::from_messages(&messages, &HashMap::new());
        let wide = numbered_file("src/a.rs", "hash-v1", 1, 100);
        let sub = numbered_file("src/a.rs", "hash-v1", 20, 60);

        assert!(index.find_duplicate("src/a.rs", &wide).is_none());
        index.record_read("batch-r1", "src/a.rs", &wide);

        let dup = index
            .find_duplicate("./src/a.rs", &sub)
            .expect("second read in same batch should match first");
        assert_eq!(dup.earlier_call_id, "batch-r1");
        assert_eq!(dup.earlier_range, Some((1, 100)));

        index.record_mutation("src/a.rs");
        assert!(
            index.find_duplicate("src/a.rs", &sub).is_none(),
            "mutation must clear prior indexed reads for that path"
        );
    }
}
