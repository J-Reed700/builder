//! Tiered eviction planning and lazy application for outbound micro-compaction.

use super::{
    ActiveTurnProtection, CompactionBudget, MicroCompactPolicy, MicroCompactStats, ResultKind,
    parsing::{
        ReadObservation, fold_bulky_tool_output, normalize_tool_path, parse_returned_line_range,
        superseded_read_tombstone,
    },
};
use crate::agent::estimate_tokens;
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role, ToolCall},
};
use builder_tools::Action;
use std::collections::{HashMap, HashSet};

/// Priority ordering for deterministic eviction. Lower variants are evicted
/// first; within a tier, candidates are evicted strictly oldest-first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum EvictionTier {
    SupersededRead,
    PriorTurnBulkyOutput,
    ActiveTurnBulkyNonRead,
    ActiveTurnBulkyRead,
}

/// Deferred replacement payload so tombstones and folded excerpts are only
/// formatted for candidates that are actually applied within budget.
pub(super) enum EvictionKind {
    SupersededRead {
        raw_path: String,
        returned_range: Option<(usize, usize)>,
        seq: Option<i64>,
    },
    BulkyOutput {
        tool_name: Option<String>,
        seq: Option<i64>,
    },
}

pub(super) struct EvictionCandidate {
    pub(super) tier: EvictionTier,
    pub(super) msg_idx: usize,
    pub(super) kind: EvictionKind,
}

impl EvictionCandidate {
    /// Materialize the replacement string only if it strictly shrinks `content`.
    pub(super) fn materialize(&self, content: &str) -> Option<String> {
        let replacement = match &self.kind {
            EvictionKind::SupersededRead {
                raw_path,
                returned_range,
                seq,
            } => superseded_read_tombstone(raw_path, *returned_range, *seq),
            EvictionKind::BulkyOutput { tool_name, seq } => {
                fold_bulky_tool_output(content, tool_name.as_deref(), *seq)
            }
        };
        (replacement.len() < content.len()).then_some(replacement)
    }
}

/// Fast, zero-LLM deterministic micro-compaction over an outbound message
/// projection using an explicit [`MicroCompactPolicy`].
///
/// System prompts, user messages, pins, recent rounds, and non-normal tool
/// outcomes (`Failed`, `Denied`, `Uncertain`, or unrecorded) are never
/// modified. Each tombstone and fold names `history_read` only when `tool_seqs`
/// provides a sequence number for that tool result.
pub fn micro_compact_messages_with_policy(
    messages: &[Message],
    tool_seqs: &HashMap<String, i64>,
    outcomes: &HashMap<String, ToolOutcome>,
    policy: MicroCompactPolicy,
) -> (Vec<Message>, MicroCompactStats) {
    let before_tokens = estimate_tokens(messages);
    if messages.is_empty() || policy.budget.is_met(0) {
        return (
            messages.to_vec(),
            MicroCompactStats {
                before_tokens,
                after_tokens: before_tokens,
                ..MicroCompactStats::default()
            },
        );
    }

    let candidates = plan_evictions(messages, tool_seqs, outcomes, policy);
    apply_evictions(messages, before_tokens, candidates, policy.budget)
}

/// Unbounded micro-compaction with optional `history_read` sequence pointers.
pub fn micro_compact_messages_with_seqs(
    messages: &[Message],
    tool_seqs: &HashMap<String, i64>,
    outcomes: &HashMap<String, ToolOutcome>,
    recent_rounds: usize,
    bulky_bytes: usize,
) -> (Vec<Message>, MicroCompactStats) {
    micro_compact_messages_with_policy(
        messages,
        tool_seqs,
        outcomes,
        MicroCompactPolicy::unbounded(recent_rounds, bulky_bytes),
    )
}

#[cfg(test)]
pub fn micro_compact_messages(
    messages: &[Message],
    outcomes: &HashMap<String, ToolOutcome>,
    recent_rounds: usize,
    bulky_bytes: usize,
) -> (Vec<Message>, MicroCompactStats) {
    micro_compact_messages_with_seqs(
        messages,
        &HashMap::new(),
        outcomes,
        recent_rounds,
        bulky_bytes,
    )
}

pub(super) fn plan_evictions(
    messages: &[Message],
    tool_seqs: &HashMap<String, i64>,
    outcomes: &HashMap<String, ToolOutcome>,
    policy: MicroCompactPolicy,
) -> Vec<EvictionCandidate> {
    let calls: HashMap<&str, &ToolCall> = messages
        .iter()
        .flat_map(|m| &m.tool_calls)
        .map(|c| (c.id.as_str(), c))
        .collect();

    let (reads, mutations) = collect_read_and_mutation_events(messages, &calls, outcomes);
    let read_indices: HashSet<usize> = reads.iter().map(|r| r.msg_idx).collect();
    let (mut superseded, covers) = find_superseded_read_indices(&reads, &mutations);
    let (round_of, total_rounds) = assign_assistant_rounds(messages);
    let current_turn_start = messages
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    // Compaction places hash-verified restored working reads right before the
    // latest user message (`CheckpointParts::assemble`). Protect them verbatim
    // under `PreserveActiveTurnReads` just like active-turn reads so
    // micro-compaction never folds them back into stubs and triggers re-reads.
    let restored_call_ids: HashSet<&str> = messages[..current_turn_start]
        .iter()
        .filter(|m| {
            m.role == Role::Assistant
                && m.content.as_deref().is_some_and(|c| {
                    c.starts_with(crate::agent::compaction::working_set::RESTORED_READ_PREFIX)
                })
        })
        .flat_map(|m| m.tool_calls.iter().map(|c| c.id.as_str()))
        .collect();

    let mut candidates = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        if msg.role != Role::Tool {
            continue;
        }
        // The recent window comes before every rule below.
        if !(round_of[idx] > 0 && round_of[idx] + policy.recent_rounds <= total_rounds) {
            continue;
        }
        let Some(content) = msg.content.as_deref() else {
            continue;
        };
        let call_id = msg.tool_call_id.as_deref();
        if !ResultKind::is_compactable(call_id.and_then(|id| outcomes.get(id))) {
            continue;
        }
        let seq = call_id.and_then(|id| tool_seqs.get(id).copied());

        if let Some((raw_path, returned_range)) = superseded.remove(&idx) {
            candidates.push(EvictionCandidate {
                tier: EvictionTier::SupersededRead,
                msg_idx: idx,
                kind: EvictionKind::SupersededRead {
                    raw_path,
                    returned_range,
                    seq,
                },
            });
            continue;
        }

        if content.len() <= policy.bulky_bytes || covers.contains(&idx) {
            continue;
        }

        let in_active_turn =
            idx >= current_turn_start || call_id.is_some_and(|id| restored_call_ids.contains(id));
        let is_read = read_indices.contains(&idx);
        let tier = if in_active_turn {
            match (policy.active_turn, is_read) {
                (ActiveTurnProtection::PreserveActiveTurnReads, true) => continue,
                (ActiveTurnProtection::PreserveActiveTurnReads, false) => {
                    EvictionTier::ActiveTurnBulkyNonRead
                }
                (ActiveTurnProtection::None, false) => EvictionTier::ActiveTurnBulkyNonRead,
                (ActiveTurnProtection::None, true) => EvictionTier::ActiveTurnBulkyRead,
            }
        } else {
            EvictionTier::PriorTurnBulkyOutput
        };

        let tool_name = call_id
            .and_then(|id| calls.get(id))
            .map(|call| call.function.name.clone());
        candidates.push(EvictionCandidate {
            tier,
            msg_idx: idx,
            kind: EvictionKind::BulkyOutput { tool_name, seq },
        });
    }

    candidates.sort_by_key(|candidate| (candidate.tier, candidate.msg_idx));
    candidates
}

fn apply_evictions(
    messages: &[Message],
    before_tokens: usize,
    candidates: Vec<EvictionCandidate>,
    budget: CompactionBudget,
) -> (Vec<Message>, MicroCompactStats) {
    let mut out = messages.to_vec();
    let mut stats = MicroCompactStats {
        before_tokens,
        after_tokens: before_tokens,
        ..MicroCompactStats::default()
    };
    let mut shed_tokens = 0usize;

    for candidate in candidates {
        if budget.is_met(shed_tokens) {
            break;
        }
        let msg = &mut out[candidate.msg_idx];
        let Some(content) = msg.content.as_deref() else {
            continue;
        };
        let Some(replacement) = candidate.materialize(content) else {
            continue;
        };
        let before_msg = estimate_tokens(std::slice::from_ref(msg));
        msg.content = Some(replacement);
        let after_msg = estimate_tokens(std::slice::from_ref(msg));
        shed_tokens = shed_tokens.saturating_add(before_msg.saturating_sub(after_msg));
        stats.after_tokens = stats
            .after_tokens
            .saturating_sub(before_msg)
            .saturating_add(after_msg);
        record_tier_stat(&mut stats, candidate.tier);
    }

    (out, stats)
}

pub(super) fn record_tier_stat(stats: &mut MicroCompactStats, tier: EvictionTier) {
    match tier {
        EvictionTier::SupersededRead => stats.superseded_reads += 1,
        EvictionTier::PriorTurnBulkyOutput
        | EvictionTier::ActiveTurnBulkyNonRead
        | EvictionTier::ActiveTurnBulkyRead => {
            stats.folded_outputs += 1;
        }
    }
}

fn collect_read_and_mutation_events(
    messages: &[Message],
    calls: &HashMap<&str, &ToolCall>,
    outcomes: &HashMap<String, ToolOutcome>,
) -> (Vec<ReadObservation>, Vec<(usize, String)>) {
    let mut reads = Vec::new();
    let mut mutations = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        if msg.role != Role::Tool {
            continue;
        }
        let Some(content) = msg.content.as_deref() else {
            continue;
        };
        let Some(call) = msg.tool_call_id.as_deref().and_then(|id| calls.get(id)) else {
            continue;
        };
        if !ResultKind::is_compactable(outcomes.get(&call.id)) {
            continue;
        }
        let Ok(action) = Action::from_call(call) else {
            continue;
        };
        if let Action::ReadFile { path, .. } = &action {
            reads.push(ReadObservation {
                msg_idx: idx,
                norm_path: normalize_tool_path(path),
                raw_path: path.clone(),
                returned_range: parse_returned_line_range(content),
            });
        } else if action.is_file_mutation()
            && outcomes.get(&call.id) == Some(&ToolOutcome::Changed)
            && let Some(path) = action.target_path()
        {
            mutations.push((idx, normalize_tool_path(path)));
        }
    }
    (reads, mutations)
}

/// A collapsed read's path and the lines it returned.
type Superseded = (String, Option<(usize, usize)>);

/// Reads whose content a later message makes redundant: an edit of the same
/// file after the read, or a later read of the file that returned every line
/// the earlier one returned. Whether the later read *asked for* those lines
/// does not matter, because a read can return less than it asked for. Also
/// returns the reads that stand in for a collapsed one, which must keep their
/// text.
///
/// An edit invalidates every earlier read of the file, not only the lines it
/// touched, because it shifts the numbering of everything after it.
fn find_superseded_read_indices(
    reads: &[ReadObservation],
    mutations: &[(usize, String)],
) -> (HashMap<usize, Superseded>, HashSet<usize>) {
    let mut latest_mutation: HashMap<&str, usize> = HashMap::new();
    for (m_idx, path) in mutations {
        latest_mutation
            .entry(path.as_str())
            .and_modify(|latest| {
                if *m_idx > *latest {
                    *latest = *m_idx;
                }
            })
            .or_insert(*m_idx);
    }

    let mut reads_by_path: HashMap<&str, Vec<&ReadObservation>> = HashMap::new();
    for read in reads {
        reads_by_path
            .entry(read.norm_path.as_str())
            .or_default()
            .push(read);
    }

    let mut superseded = HashMap::new();
    let mut covers = HashSet::new();
    for (path, path_reads) in reads_by_path {
        let max_mutation_idx = latest_mutation.get(path).copied();
        for (pos, earlier) in path_reads.iter().enumerate() {
            let later_mutation = max_mutation_idx.is_some_and(|m_idx| m_idx > earlier.msg_idx);
            let cover = path_reads[pos + 1..].iter().find(|later| {
                matches!(
                    (later.returned_range, earlier.returned_range),
                    (Some((ls, le)), Some((es, ee))) if ls <= es && le >= ee
                )
            });
            if later_mutation || cover.is_some() {
                superseded.insert(
                    earlier.msg_idx,
                    (earlier.raw_path.clone(), earlier.returned_range),
                );
                if !later_mutation && let Some(cover) = cover {
                    covers.insert(cover.msg_idx);
                }
            }
        }
    }
    (superseded, covers)
}

fn assign_assistant_rounds(messages: &[Message]) -> (Vec<usize>, usize) {
    let mut round_of = Vec::with_capacity(messages.len());
    let mut current = 0usize;
    for msg in messages {
        if msg.role == Role::Assistant {
            current += 1;
        }
        round_of.push(current);
    }
    (round_of, current)
}
