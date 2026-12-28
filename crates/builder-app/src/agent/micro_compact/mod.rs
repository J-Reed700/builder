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

mod parsing;
mod planner;
mod watermark;

#[cfg(test)]
mod tests;

use builder_core::domain::execution::ToolOutcome;

pub(super) use parsing::{
    normalize_tool_path, original_pointer, parse_returned_line_range, parse_source_hash,
};
#[cfg(test)]
pub use planner::micro_compact_messages;
pub use planner::{micro_compact_messages_with_policy, micro_compact_messages_with_seqs};
#[cfg(test)]
pub use watermark::outbound_target_tokens;
pub use watermark::{MaskWatermark, watermark_target_tokens};

/// Number of most-recent assistant rounds preserved verbatim during
/// deterministic micro-compaction.
pub const MICRO_COMPACT_RECENT_ROUNDS: usize = 4;
/// Byte threshold above which aged tool outputs are folded into a compact
/// head+tail excerpt.
pub const MICRO_COMPACT_BULKY_BYTES: usize = 2 * 1024;
/// Target percentage of the effective context window when committing a discrete
/// watermark batch of outbound observation masks (~45–50% leaves 15+ turns of
/// prefix-stable growth before the next threshold crossing).
pub const OUTBOUND_MASK_TARGET_PERCENT: usize = 45;

/// Opens the marker that folding leaves in the middle of a folded output.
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
