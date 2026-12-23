//! Deterministic, budget-aware micro-compaction over outbound prompt projections.
//!
//! Never mutates the lossless SQLite journal. Instead, classifies eligible tool
//! results into ordered eviction tiers and sheds tokens oldest-first within
//! each tier until the requested token budget is met:
//!
//! 1. **Superseded reads** (`read_file` results invalidated by a later `Changed`
//!    edit to the same file, or completely covered by a later read of the same
//!    file that returned all of their lines).
//! 2. **Prior-turn bulky outputs** (tool outputs before the active user turn
//!    whose body exceeds `bulky_bytes`, excluding live covers of collapsed reads).
//! 3. **Active-turn bulky non-read outputs** (aged command logs, diffs, or
//!    search dumps outside `recent_rounds` inside the active user turn). Folded
//!    oldest-first ONLY if tiers 1–2 did not meet the token budget, so long
//!    single-message runs (such as subagents or multi-round CI fixes) shed old
//!    command noise before hitting lossy full LLM checkpoint compaction.
//! 4. **Active-turn bulky reads** (`read_file` outputs inside the active user
//!    turn). Protected verbatim under `PreserveActiveTurnReads` so multi-round
//!    reviews and investigations never lose inspected source lines and enter a
//!    re-read loop; only evicted when `ActiveTurnProtection::None` is explicitly
//!    requested. When live active-turn reads themselves outgrow the window, the
//!    outbound request stays above the compaction threshold so full LLM
//!    checkpoint compaction summarizes findings cleanly instead of blindly
//!    truncating source context.
use crate::agent::estimate_tokens;
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role, ToolCall},
};
use builder_tools::Action;
use std::collections::{HashMap, HashSet};

/// Number of most-recent assistant rounds preserved verbatim during
/// deterministic micro-compaction.
pub const MICRO_COMPACT_RECENT_ROUNDS: usize = 4;
/// Byte threshold above which aged tool outputs are folded into a compact
/// head+tail excerpt.
pub const MICRO_COMPACT_BULKY_BYTES: usize = 2 * 1024;
const MICRO_COMPACT_FOLD_HEAD_BYTES: usize = 240;
const MICRO_COMPACT_FOLD_TAIL_BYTES: usize = 200;

/// Opens the marker that [`fold_bulky_tool_output`] leaves in the middle of a
/// folded output.
pub(super) const FOLD_MARKER: &str = "\n[... folded ";

/// How aggressively deterministic micro-compaction sheds tokens from an
/// outbound prompt projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionBudget {
    /// Shed every eligible candidate regardless of size.
    Unbounded,
    /// Shed oldest-first within each eviction tier and stop as soon as at
    /// least this many raw estimated tokens have been freed.
    TargetShedTokens(usize),
}

impl CompactionBudget {
    fn is_met(self, shed_tokens: usize) -> bool {
        match self {
            Self::Unbounded => false,
            Self::TargetShedTokens(goal) => shed_tokens >= goal,
        }
    }
}

/// Protection rule for tool results produced during the active (latest) user
/// turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTurnProtection {
    /// Treat active-turn outputs identically to prior turns once outside
    /// `recent_rounds`.
    None,
    /// Keep non-superseded active-turn `read_file` outputs verbatim so
    /// multi-round reviews and investigations never lose source lines and loop
    /// re-reading. Aged active-turn non-read outputs (command logs, diffs,
    /// large searches outside `recent_rounds`) may still be folded oldest-first
    /// as a last resort before triggering lossy full LLM checkpoint compaction.
    PreserveActiveTurnReads,
}

/// Policy controlling a single deterministic micro-compaction pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicroCompactPolicy {
    /// Most-recent assistant rounds kept verbatim regardless of other rules.
    pub recent_rounds: usize,
    /// Minimum byte length before an un-superseded output is eligible to fold.
    pub bulky_bytes: usize,
    /// Stopping condition for token shedding.
    pub budget: CompactionBudget,
    /// Whether non-superseded reads in the active user turn are protected.
    pub active_turn: ActiveTurnProtection,
}

impl MicroCompactPolicy {
    /// Standard policy for outbound request preparation: shed only enough
    /// tokens oldest-first to restore headroom below the compaction threshold,
    /// while keeping active-turn `read_file` evidence verbatim.
    pub fn outbound(target_shed_tokens: usize) -> Self {
        Self {
            recent_rounds: MICRO_COMPACT_RECENT_ROUNDS,
            bulky_bytes: MICRO_COMPACT_BULKY_BYTES,
            budget: CompactionBudget::TargetShedTokens(target_shed_tokens),
            active_turn: ActiveTurnProtection::PreserveActiveTurnReads,
        }
    }

    /// Legacy unbounded sweep over all eligible aged tool outputs.
    pub fn unbounded(recent_rounds: usize, bulky_bytes: usize) -> Self {
        Self {
            recent_rounds,
            bulky_bytes,
            budget: CompactionBudget::Unbounded,
            active_turn: ActiveTurnProtection::None,
        }
    }
}

/// Summary of what deterministic micro-compaction changed in an outbound prompt
/// projection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MicroCompactStats {
    /// Aged `read_file` results collapsed because a later read returned their
    /// lines or a later edit changed the file.
    pub superseded_reads: usize,
    /// Aged bulky tool outputs folded into a compact head and tail.
    pub folded_outputs: usize,
    /// Estimated tokens in the message list before micro-compaction.
    pub before_tokens: usize,
    /// Estimated tokens in the message list after micro-compaction.
    pub after_tokens: usize,
}

impl MicroCompactStats {
    pub fn changed(&self) -> bool {
        self.superseded_reads > 0 || self.folded_outputs > 0
    }

    #[cfg(test)]
    pub fn saved_tokens(&self) -> usize {
        self.before_tokens.saturating_sub(self.after_tokens)
    }
}

/// Target percentage of the effective context window when committing a discrete
/// watermark batch of outbound observation masks (~45–50% leaves 15+ turns of
/// prefix-stable growth before the next threshold crossing).
pub const OUTBOUND_MASK_TARGET_PERCENT: usize = 45;

/// Target calibrated prompt size after a discrete watermark observation-mask
/// batch. Targets ~45–50% of `effective_context_tokens` (always strictly below
/// `compact_at_percent - 5` and `< threshold`) so subsequent rounds grow
/// append-only with a byte-identical KV prefix until the threshold is crossed
/// again.
pub fn watermark_target_tokens(effective_context_tokens: usize, compact_at_percent: u8) -> usize {
    let trigger_percent = usize::from(compact_at_percent);
    let threshold = effective_context_tokens * trigger_percent / 100;
    let target_percent = OUTBOUND_MASK_TARGET_PERCENT
        .min(trigger_percent.saturating_sub(5))
        .max(25);
    let target = effective_context_tokens * target_percent / 100;
    target.min(threshold.saturating_sub(1))
}

/// KV-cache-safe discrete watermark state for outbound observation masking.
///
/// Instead of mutating a shifting set of historical message indices on every
/// turn above `compact_at_percent` (which invalidates `llama.cpp`/Strata/
/// Anthropic KV prefix caches every round), this struct pins exact replacement
/// text per `tool_call_id` in discrete batches. Between threshold crossings,
/// [`Self::apply`] replays the exact pinned bytes every round so the prefix
/// stays 100% byte-identical.
#[derive(Debug, Default, Clone)]
pub struct MaskWatermark {
    pinned: HashMap<String, String>,
}

impl MaskWatermark {
    /// The tool results the model currently sees shortened.
    pub(super) fn folded_ids(&self) -> HashSet<String> {
        self.pinned.keys().cloned().collect()
    }

    /// Apply all previously pinned masks onto `messages` without mutating
    /// `self.pinned`. Used for read-only size inspection (status line, `/status`).
    pub fn apply_readonly(&self, messages: &mut [Message]) -> usize {
        if self.pinned.is_empty() {
            return 0;
        }
        let mut applied = 0usize;
        for msg in messages.iter_mut() {
            if msg.role != Role::Tool {
                continue;
            }
            if let Some(id) = msg.tool_call_id.as_deref()
                && let Some(replacement) = self.pinned.get(id)
            {
                msg.content = Some(replacement.clone());
                applied += 1;
            }
        }
        applied
    }

    /// Apply all previously pinned masks onto `messages`, pruning any call IDs
    /// that no longer appear in `messages` (e.g. after full checkpoint
    /// compaction or `/undo`). Returns the number of messages masked.
    pub fn apply(&mut self, messages: &mut [Message]) -> usize {
        if self.pinned.is_empty() {
            return 0;
        }
        let mut present = HashSet::with_capacity(self.pinned.len());
        let mut applied = 0usize;
        for msg in messages.iter_mut() {
            if msg.role != Role::Tool {
                continue;
            }
            if let Some(id) = msg.tool_call_id.as_deref()
                && let Some(replacement) = self.pinned.get(id)
            {
                present.insert(id.to_owned());
                msg.content = Some(replacement.clone());
                applied += 1;
            }
        }
        if present.len() < self.pinned.len() {
            self.pinned.retain(|id, _| present.contains(id));
        }
        applied
    }

    /// Commit one discrete batch of new observation masks onto
    /// `outbound_messages` (which should already have [`Self::apply`] called on
    /// it), planning candidates against the **unmasked** `unmasked_messages` so
    /// covering-read line ranges and superseded-read detection stay accurate on
    /// batch 2+. Tool call IDs already pinned are skipped so earlier masked
    /// prefixes remain 100% byte-identical; newly selected masks are pinned and
    /// applied to `outbound_messages`.
    pub fn plan_and_pin_batch(
        &mut self,
        unmasked_messages: &[Message],
        outbound_messages: &mut [Message],
        tool_seqs: &HashMap<String, i64>,
        outcomes: &HashMap<String, ToolOutcome>,
        target_shed_tokens: usize,
    ) -> MicroCompactStats {
        let before_tokens = estimate_tokens(outbound_messages);
        let policy = MicroCompactPolicy::outbound(target_shed_tokens);
        if outbound_messages.is_empty()
            || unmasked_messages.len() != outbound_messages.len()
            || policy.budget.is_met(0)
        {
            return MicroCompactStats {
                before_tokens,
                after_tokens: before_tokens,
                ..MicroCompactStats::default()
            };
        }
        let candidates: Vec<EvictionCandidate> =
            plan_evictions(unmasked_messages, tool_seqs, outcomes, policy)
                .into_iter()
                .filter(|candidate| {
                    outbound_messages[candidate.msg_idx]
                        .tool_call_id
                        .as_deref()
                        .is_some_and(|id| !self.pinned.contains_key(id))
                })
                .collect();

        let mut stats = MicroCompactStats {
            before_tokens,
            ..MicroCompactStats::default()
        };
        let mut shed_tokens = 0usize;
        for candidate in candidates {
            if policy.budget.is_met(shed_tokens) {
                break;
            }
            let msg = &mut outbound_messages[candidate.msg_idx];
            let before_msg = estimate_tokens(std::slice::from_ref(msg));
            if let Some(id) = msg.tool_call_id.clone() {
                self.pinned.insert(id, candidate.replacement.clone());
            }
            msg.content = Some(candidate.replacement);
            let after_msg = estimate_tokens(std::slice::from_ref(msg));
            shed_tokens = shed_tokens.saturating_add(before_msg.saturating_sub(after_msg));
            match candidate.tier {
                EvictionTier::SupersededRead => stats.superseded_reads += 1,
                EvictionTier::PriorTurnBulkyOutput
                | EvictionTier::ActiveTurnBulkyNonRead
                | EvictionTier::ActiveTurnBulkyRead => {
                    stats.folded_outputs += 1;
                }
            }
        }
        stats.after_tokens = estimate_tokens(outbound_messages);
        stats
    }

    pub fn clear(&mut self) {
        self.pinned.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.pinned.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pinned.len()
    }
}

/// Target calibrated prompt size after outbound micro-compaction.
///
/// Aims roughly 15 percentage points below `compact_at_percent`, landing in the
/// 60–70% sweet spot for typical 75–90% thresholds and always strictly below
/// the compaction trigger so micro-compaction restores headroom without wiping
/// recent context unnecessarily.
#[cfg(test)]
pub fn outbound_target_tokens(effective_context_tokens: usize, compact_at_percent: u8) -> usize {
    let trigger_percent = usize::from(compact_at_percent);
    let threshold = effective_context_tokens * trigger_percent / 100;
    let target_percent = trigger_percent
        .saturating_sub(15)
        .clamp(40, 70)
        .min(trigger_percent.saturating_sub(5));
    let target = effective_context_tokens * target_percent / 100;
    target.min(threshold.saturating_sub(1))
}

/// Priority ordering for deterministic eviction. Lower variants are evicted
/// first; within a tier, candidates are evicted strictly oldest-first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EvictionTier {
    SupersededRead,
    PriorTurnBulkyOutput,
    ActiveTurnBulkyNonRead,
    ActiveTurnBulkyRead,
}

struct EvictionCandidate {
    tier: EvictionTier,
    msg_idx: usize,
    replacement: String,
}

#[derive(Debug, Clone)]
pub(super) struct ReadObservation {
    pub(super) msg_idx: usize,
    pub(super) raw_path: String,
    pub(super) norm_path: String,
    /// First and last line number of the result, when it has numbered lines.
    pub(super) returned_range: Option<(usize, usize)>,
}

/// What a tool result's stored outcome says about it, the one thing every
/// rule in compaction that treats a result differently goes by (never its
/// text: a file that quotes an error message is just a file).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResultKind {
    /// It ran and returned its result, or changed a file.
    Normal,
    /// It was denied or its outcome is uncertain: a constraint on what the
    /// model may do next.
    Constraint,
    /// It failed.
    Failed,
    /// Nothing says what happened: rows from before outcomes were stored, a
    /// request cancelled before it ran, a result stored without an outcome.
    Unrecorded,
}

impl ResultKind {
    pub(super) fn of(outcome: Option<&ToolOutcome>) -> Self {
        match outcome {
            Some(ToolOutcome::Succeeded | ToolOutcome::Changed) => Self::Normal,
            Some(ToolOutcome::Denied | ToolOutcome::Uncertain) => Self::Constraint,
            Some(ToolOutcome::Failed) => Self::Failed,
            Some(ToolOutcome::Unknown) | None => Self::Unrecorded,
        }
    }

    /// Whether the result may be shortened. Only one known to be ordinary may:
    /// what failed, was denied or is uncertain must stay readable, and so must
    /// anything whose outcome is not recorded, since nothing says it is safe to
    /// lose.
    pub(super) fn is_compactable(outcome: Option<&ToolOutcome>) -> bool {
        Self::of(outcome) == Self::Normal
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

fn plan_evictions(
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
    let (superseded, covers) = find_superseded_read_indices(&reads, &mutations);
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
                    c.starts_with(super::compaction::working_set::RESTORED_READ_PREFIX)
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

        if let Some((raw_path, returned_range)) = superseded.get(&idx) {
            let tombstone = superseded_read_tombstone(raw_path, *returned_range, seq);
            if tombstone.len() < content.len() {
                candidates.push(EvictionCandidate {
                    tier: EvictionTier::SupersededRead,
                    msg_idx: idx,
                    replacement: tombstone,
                });
            }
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
            .map(|call| call.function.name.as_str());
        let folded = fold_bulky_tool_output(content, tool_name, seq);
        if folded.len() < content.len() {
            candidates.push(EvictionCandidate {
                tier,
                msg_idx: idx,
                replacement: folded,
            });
        }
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
        ..MicroCompactStats::default()
    };
    let mut shed_tokens = 0usize;

    for candidate in candidates {
        if budget.is_met(shed_tokens) {
            break;
        }
        let msg = &mut out[candidate.msg_idx];
        let before_msg = estimate_tokens(std::slice::from_ref(msg));
        msg.content = Some(candidate.replacement);
        let after_msg = estimate_tokens(std::slice::from_ref(msg));
        shed_tokens = shed_tokens.saturating_add(before_msg.saturating_sub(after_msg));
        match candidate.tier {
            EvictionTier::SupersededRead => stats.superseded_reads += 1,
            EvictionTier::PriorTurnBulkyOutput
            | EvictionTier::ActiveTurnBulkyNonRead
            | EvictionTier::ActiveTurnBulkyRead => {
                stats.folded_outputs += 1;
            }
        }
    }

    stats.after_tokens = estimate_tokens(&out);
    (out, stats)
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
    let mut superseded = HashMap::new();
    let mut covers = HashSet::new();
    for (pos, earlier) in reads.iter().enumerate() {
        let later_mutation = mutations
            .iter()
            .any(|(m_idx, path)| *m_idx > earlier.msg_idx && *path == earlier.norm_path);
        let cover = reads[pos + 1..].iter().find(|later| {
            later.norm_path == earlier.norm_path
                && matches!(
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

pub(super) fn normalize_tool_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    replaced
        .strip_prefix("./")
        .unwrap_or(&replaced)
        .trim()
        .to_owned()
}

/// The `Source-SHA256` header line emitted by `read_file`, trusting only line 2
/// (the tool header) and never source content.
pub(super) fn parse_source_hash(content: &str) -> Option<&str> {
    content
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix("Source-SHA256: "))
}

/// The first and last line number a `read_file` result returned, from its
/// `{number:>5}|source`, `{number:>5}:{4-hex}|source`, or redacted
/// `{number:>5}:----|source` body lines. `None` when it has no numbered line.
pub(super) fn parse_returned_line_range(content: &str) -> Option<(usize, usize)> {
    let mut lines = content.lines().filter_map(|line| {
        let (prefix, _) = line.trim_start().split_once('|')?;
        let number = match prefix.split_once(':') {
            Some((num, hash))
                if hash == "----"
                    || ((hash.len() == 4 || hash.len() == 2)
                        && hash.bytes().all(|b| b.is_ascii_hexdigit())) =>
            {
                num
            }
            Some(_) => return None,
            None => prefix,
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        number.parse::<usize>().ok()
    });
    let first = lines.next()?;
    let last = lines.next_back().unwrap_or(first);
    Some((first, last))
}

/// How a model that offers `research` `history_read` gets an original back:
/// the exact call arguments. Without a known message, no tool is promised.
pub(super) fn original_pointer(seq: Option<i64>) -> String {
    match seq {
        Some(seq) => format!(
            "the original is returned by the research tool with request {{\"operation\":\"history_read\",\"seq\":{seq},\"offset\":0}}"
        ),
        None => "the original stays in the saved history".to_owned(),
    }
}

/// The tombstone for a collapsed read. It records the lines the read returned.
fn superseded_read_tombstone(
    path: &str,
    returned_range: Option<(usize, usize)>,
    seq: Option<i64>,
) -> String {
    let lines = returned_range
        .map(|(first, last)| format!(" (lines {first}-{last})"))
        .unwrap_or_default();
    format!(
        "[superseded read of {path}{lines}; a later read or edit replaced it; {}]",
        original_pointer(seq)
    )
}

fn fold_bulky_tool_output(content: &str, tool_name: Option<&str>, seq: Option<i64>) -> String {
    let total_lines = content.lines().count();
    let total_bytes = content.len();
    let label = tool_name.unwrap_or("tool");
    let marker = format!(
        "{FOLD_MARKER}{label} output ({total_lines} lines, {total_bytes} bytes); {} ...]\n",
        original_pointer(seq)
    );

    match builder_core::text::head_and_tail(
        content,
        MICRO_COMPACT_FOLD_HEAD_BYTES,
        MICRO_COMPACT_FOLD_TAIL_BYTES,
    ) {
        Some((head, tail)) => format!("{head}{marker}{tail}"),
        None => content.to_owned(),
    }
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

    fn numbered_range(path: &str, first: usize, last: usize) -> String {
        let mut out = format!(
            "File: \"{path}\" · 4000 bytes\nSource-SHA256: deadbeef\nLine format: number|source.\n"
        );
        for i in first..=last {
            out.push_str(&format!(
                "{i:>5}|fn line_{i}() {{ let value = \"padding-content-{i:04}\"; }}\n"
            ));
        }
        out
    }

    fn result<'a>(messages: &'a [Message], id: &str) -> &'a str {
        messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id))
            .and_then(|m| m.content.as_deref())
            .unwrap()
    }

    fn stored_outcomes(messages: &[Message]) -> HashMap<String, ToolOutcome> {
        messages
            .iter()
            .flat_map(|m| &m.tool_calls)
            .map(|call| {
                let outcome = if call.function.name == "edit_file" {
                    ToolOutcome::Changed
                } else {
                    ToolOutcome::Succeeded
                };
                (call.id.clone(), outcome)
            })
            .collect()
    }

    #[test]
    fn outbound_target_tokens_lands_in_healthy_headroom_band() {
        assert_eq!(outbound_target_tokens(100_000, 90), 70_000);
        assert_eq!(outbound_target_tokens(100_000, 85), 70_000);
        assert_eq!(outbound_target_tokens(100_000, 80), 65_000);
        assert_eq!(outbound_target_tokens(100_000, 75), 60_000);
        assert_eq!(outbound_target_tokens(100_000, 60), 45_000);
        assert_eq!(outbound_target_tokens(100_000, 50), 40_000);
    }

    #[test]
    fn budgeted_micro_compaction_stops_oldest_first_once_target_is_met() {
        let big = "a".repeat(8_000);
        let mut messages = vec![Message::text(Role::User, "turn 1")];
        round(&mut messages, "c1", "run_command", json!({}), big.clone());
        round(&mut messages, "c2", "run_command", json!({}), big.clone());
        round(&mut messages, "c3", "run_command", json!({}), big.clone());
        messages.push(Message::text(Role::User, "turn 2"));
        round(&mut messages, "c4", "run_command", json!({}), "ok".into());
        round(&mut messages, "c5", "run_command", json!({}), "ok".into());

        let outcomes = stored_outcomes(&messages);
        // One 8 KiB output sheds ~3.7k tokens; target 3_000 should fold ONLY c1
        // and leave c2 and c3 completely intact.
        let (out, stats) = micro_compact_messages_with_policy(
            &messages,
            &HashMap::new(),
            &outcomes,
            MicroCompactPolicy {
                recent_rounds: 2,
                bulky_bytes: 1024,
                budget: CompactionBudget::TargetShedTokens(3_000),
                active_turn: ActiveTurnProtection::PreserveActiveTurnReads,
            },
        );
        assert_eq!(stats.folded_outputs, 1);
        assert!(result(&out, "c1").contains(FOLD_MARKER));
        assert_eq!(result(&out, "c2"), big.as_str());
        assert_eq!(result(&out, "c3"), big.as_str());
    }

    #[test]
    fn superseded_reads_evict_before_prior_turn_bulky_outputs() {
        let mut messages = vec![Message::text(Role::User, "turn 1")];
        let big_log = "log-line\n".repeat(1_000);
        round(
            &mut messages,
            "s1",
            "run_command",
            json!({}),
            big_log.clone(),
        );
        round(
            &mut messages,
            "r_old",
            "read_file",
            json!({"path": "src/a.rs"}),
            numbered_range("src/a.rs", 1, 120),
        );
        round(
            &mut messages,
            "r_new",
            "read_file",
            json!({"path": "src/a.rs"}),
            numbered_range("src/a.rs", 1, 140),
        );
        messages.push(Message::text(Role::User, "turn 2"));
        round(
            &mut messages,
            "r_tail",
            "read_file",
            json!({"path": "src/b.rs"}),
            "small".into(),
        );

        let outcomes = stored_outcomes(&messages);
        // Budget is met purely by collapsing r_old; even though s1 is older
        // chronologically, tier 1 (superseded read) runs before tier 2 (bulky output).
        let (out, stats) = micro_compact_messages_with_policy(
            &messages,
            &HashMap::new(),
            &outcomes,
            MicroCompactPolicy {
                recent_rounds: 1,
                bulky_bytes: 1024,
                budget: CompactionBudget::TargetShedTokens(1_500),
                active_turn: ActiveTurnProtection::PreserveActiveTurnReads,
            },
        );
        assert_eq!(stats.superseded_reads, 1);
        assert_eq!(stats.folded_outputs, 0);
        assert!(result(&out, "r_old").starts_with("[superseded read of src/a.rs"));
        assert_eq!(result(&out, "s1"), big_log.as_str());
    }

    #[test]
    fn active_turn_reads_stay_verbatim_while_aged_non_reads_fold_as_last_resort() {
        let mut messages = vec![Message::text(Role::User, "prior turn")];
        let prior_log = "old-output\n".repeat(400);
        round(
            &mut messages,
            "prior",
            "run_command",
            json!({}),
            prior_log.clone(),
        );
        // Active review turn: bulky command output + 6 rounds of read_file calls (> recent_rounds=4).
        messages.push(Message::text(Role::User, "review pls"));
        let diff_out = "+pub fn reviewed_change() {}\n".repeat(300);
        round(
            &mut messages,
            "diff",
            "run_command",
            json!({"command": "git diff"}),
            diff_out.clone(),
        );
        let file_a = numbered_range("src/command_table.rs", 104, 220);
        let file_b = numbered_range("src/overrides.rs", 226, 340);
        round(
            &mut messages,
            "r1",
            "read_file",
            json!({"path": "src/command_table.rs"}),
            file_a.clone(),
        );
        round(
            &mut messages,
            "r2",
            "read_file",
            json!({"path": "src/overrides.rs"}),
            file_b.clone(),
        );
        for n in 3..=7 {
            round(
                &mut messages,
                &format!("r{n}"),
                "read_file",
                json!({"path": format!("src/f{n}.rs")}),
                "small".into(),
            );
        }

        let outcomes = stored_outcomes(&messages);

        // When prior-turn eviction alone satisfies the budget, active-turn diff
        // and reads ALL stay verbatim (tier 2 runs strictly before tier 3).
        let (out_modest, stats_modest) = micro_compact_messages_with_policy(
            &messages,
            &HashMap::new(),
            &outcomes,
            MicroCompactPolicy::outbound(1_500),
        );
        assert_eq!(stats_modest.folded_outputs, 1);
        assert!(result(&out_modest, "prior").contains(FOLD_MARKER));
        assert_eq!(result(&out_modest, "diff"), diff_out.as_str());
        assert_eq!(result(&out_modest, "r1"), file_a.as_str());
        assert_eq!(result(&out_modest, "r2"), file_b.as_str());

        // When a larger budget is needed (as on a long single-message run),
        // tier 3 folds the aged active-turn command/diff output before hitting
        // lossy LLM checkpoint compaction, while active-turn read_file outputs
        // remain 100% verbatim.
        let (out_large, stats_large) = micro_compact_messages_with_policy(
            &messages,
            &HashMap::new(),
            &outcomes,
            MicroCompactPolicy::outbound(50_000),
        );
        assert_eq!(stats_large.folded_outputs, 2);
        assert!(result(&out_large, "prior").contains(FOLD_MARKER));
        assert!(result(&out_large, "diff").contains(FOLD_MARKER));
        assert_eq!(result(&out_large, "r1"), file_a.as_str());
        assert_eq!(result(&out_large, "r2"), file_b.as_str());
    }

    #[test]
    fn active_turn_superseded_read_is_still_collapsed_when_edited_or_covered() {
        let mut messages = vec![Message::text(Role::User, "fix bug")];
        let old_read = numbered_range("src/a.rs", 10, 80);
        let wide_read = numbered_range("src/a.rs", 1, 120);
        round(
            &mut messages,
            "r_narrow",
            "read_file",
            json!({"path": "src/a.rs"}),
            old_read,
        );
        round(
            &mut messages,
            "r_wide",
            "read_file",
            json!({"path": "src/a.rs"}),
            wide_read.clone(),
        );
        for n in 1..=5 {
            round(
                &mut messages,
                &format!("t{n}"),
                "run_command",
                json!({}),
                "ok".into(),
            );
        }

        let outcomes = stored_outcomes(&messages);
        let (out, stats) = micro_compact_messages_with_policy(
            &messages,
            &HashMap::new(),
            &outcomes,
            MicroCompactPolicy::outbound(50_000),
        );
        assert_eq!(stats.superseded_reads, 1);
        assert_eq!(stats.folded_outputs, 0);
        assert!(result(&out, "r_narrow").starts_with("[superseded read of src/a.rs (lines 10-80)"));
        assert_eq!(result(&out, "r_wide"), wide_read.as_str());
    }

    #[test]
    fn mask_watermark_pins_discrete_batch_and_keeps_prefix_byte_identical_across_subsequent_rounds()
    {
        let mut watermark = MaskWatermark::default();
        let big = "line-of-verbose-log-output\n".repeat(400);
        let mut messages = vec![Message::text(Role::User, "turn 1")];
        round(&mut messages, "c1", "run_command", json!({}), big.clone());
        round(&mut messages, "c2", "run_command", json!({}), big.clone());
        round(&mut messages, "c3", "run_command", json!({}), big.clone());
        messages.push(Message::text(Role::User, "turn 2"));
        round(&mut messages, "c4", "run_command", json!({}), "ok".into());
        round(&mut messages, "c5", "run_command", json!({}), "ok".into());

        let outcomes = stored_outcomes(&messages);
        let seqs: HashMap<String, i64> = ["c1", "c2", "c3", "c4", "c5"]
            .into_iter()
            .enumerate()
            .map(|(i, id)| (id.to_owned(), (i as i64) + 1))
            .collect();

        // Cross threshold once: pin a discrete batch shedding ~5_000 tokens.
        let mut batch1 = messages.clone();
        let stats = watermark.plan_and_pin_batch(&messages, &mut batch1, &seqs, &outcomes, 5_000);
        assert!(stats.changed());
        assert!(!watermark.is_empty());
        let pinned_count = watermark.len();

        // Subsequent round appends new messages without crossing the threshold:
        // watermark.apply() must reproduce the exact byte-identical prefix!
        let mut next_round = messages.clone();
        round(
            &mut next_round,
            "c6",
            "run_command",
            json!({}),
            "small".into(),
        );
        let applied_count = watermark.apply(&mut next_round);
        assert_eq!(applied_count, pinned_count);
        assert_eq!(watermark.len(), pinned_count);
        for (idx, prev_msg) in batch1.iter().enumerate() {
            assert_eq!(
                next_round[idx].content, prev_msg.content,
                "prefix message {idx} mutated between rounds, which would break KV prefix cache"
            );
        }
        // Clearing watermark on checkpoint resets all pinned entries.
        watermark.clear();
        assert!(watermark.is_empty());
    }

    #[test]
    fn mask_watermark_second_batch_detects_covering_read_against_unmasked_messages() {
        let mut watermark = MaskWatermark::default();
        let mut messages = vec![Message::text(Role::User, "turn 1")];
        let narrow = numbered_range("src/a.rs", 10, 60);
        let wide = numbered_range("src/a.rs", 1, 100);
        let big_log = "verbose-log-line\n".repeat(400);
        round(&mut messages, "log1", "run_command", json!({}), big_log);
        round(
            &mut messages,
            "r_narrow",
            "read_file",
            json!({"path": "src/a.rs"}),
            narrow.clone(),
        );
        // Batch 1 occurs before `r_wide` exists; `r_narrow` is prior-turn bulky
        // (and could be folded if budget were huge), while `log1` is folded first
        // under a modest budget.
        messages.push(Message::text(Role::User, "turn 2"));
        round(&mut messages, "t1", "run_command", json!({}), "ok".into());
        round(&mut messages, "t2", "run_command", json!({}), "ok".into());
        round(&mut messages, "t3", "run_command", json!({}), "ok".into());
        round(&mut messages, "t4", "run_command", json!({}), "ok".into());
        round(&mut messages, "t5", "run_command", json!({}), "ok".into());

        let outcomes1 = stored_outcomes(&messages);
        let mut out1 = messages.clone();
        // Batch 1 folds `log1` only (modest budget stops before `r_narrow`).
        let stats1 =
            watermark.plan_and_pin_batch(&messages, &mut out1, &HashMap::new(), &outcomes1, 2_000);
        assert_eq!(stats1.folded_outputs, 1);
        assert!(result(&out1, "log1").contains(FOLD_MARKER));
        assert_eq!(result(&out1, "r_narrow"), narrow.as_str());

        // Later, a second read covers `src/a.rs` lines 1..100 and ages past the
        // recent window (so batch 2 crosses threshold again). Even if an earlier
        // read in `out2` were folded, planning against UNMASKED `messages` still
        // sees `r_narrow` (lines 10-60) covered by `r_wide` (lines 1-100) and
        // collapses `r_narrow` as a SupersededRead while keeping `log1` byte-identical!
        round(
            &mut messages,
            "r_wide",
            "read_file",
            json!({"path": "src/a.rs"}),
            wide.clone(),
        );
        for n in 6..=10 {
            round(
                &mut messages,
                &format!("t{n}"),
                "run_command",
                json!({}),
                "ok".into(),
            );
        }
        let outcomes2 = stored_outcomes(&messages);
        let mut out2 = messages.clone();
        watermark.apply(&mut out2);
        let log1_after_batch1 = result(&out1, "log1").to_owned();
        let stats2 =
            watermark.plan_and_pin_batch(&messages, &mut out2, &HashMap::new(), &outcomes2, 2_000);
        assert_eq!(stats2.superseded_reads, 1);
        assert!(
            result(&out2, "r_narrow").starts_with("[superseded read of src/a.rs (lines 10-60)"),
            "{}",
            result(&out2, "r_narrow")
        );
        assert_eq!(result(&out2, "r_wide"), wide.as_str());
        assert_eq!(
            result(&out2, "log1"),
            log1_after_batch1.as_str(),
            "previously pinned mask must remain byte-identical across batch 2"
        );
    }
}
