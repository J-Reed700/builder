//! KV-cache-safe discrete watermark state for outbound observation masking.

use super::{
    MicroCompactPolicy, MicroCompactStats, OUTBOUND_MASK_TARGET_PERCENT,
    planner::{plan_evictions, record_tier_stat},
};
use crate::agent::estimate_tokens;
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role},
};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Target calibrated budget (`conversation + images + overhead + reserved`)
/// after a discrete watermark observation-mask batch. Targets ~45% of
/// `effective_context_tokens` when fixed overhead + reserve is small, while
/// always preserving at least half of the usable conversation headroom below
/// `compact_threshold` when `fixed_tokens` (`overhead + images + reserved`)
/// occupies a large fraction of the window. Always stays strictly below
/// `threshold` so subsequent rounds grow append-only with a byte-identical KV
/// prefix until the threshold is crossed again.
pub fn watermark_target_tokens(
    effective_context_tokens: usize,
    compact_at_percent: u8,
    fixed_tokens: usize,
) -> usize {
    let trigger_percent = usize::from(compact_at_percent);
    let threshold = effective_context_tokens * trigger_percent / 100;
    let target_percent = OUTBOUND_MASK_TARGET_PERCENT
        .min(trigger_percent.saturating_sub(5))
        .max(25);
    let base_target = effective_context_tokens * target_percent / 100;
    let usable_headroom = threshold.saturating_sub(fixed_tokens);
    let headroom_target = fixed_tokens.saturating_add(usable_headroom / 2);
    base_target
        .max(headroom_target)
        .min(threshold.saturating_sub(1))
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
    pub(in crate::agent) fn folded_ids(&self) -> HashSet<String> {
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
        // Check presence using borrowed &str references (zero String clones).
        let present: HashSet<&str> = messages
            .iter()
            .filter(|msg| msg.role == Role::Tool)
            .filter_map(|msg| msg.tool_call_id.as_deref())
            .filter(|id| self.pinned.contains_key(*id))
            .collect();
        if present.len() < self.pinned.len() {
            self.pinned.retain(|id, _| present.contains(id.as_str()));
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

        let candidates = plan_evictions(unmasked_messages, tool_seqs, outcomes, policy);
        let mut stats = MicroCompactStats {
            before_tokens,
            after_tokens: before_tokens,
            ..MicroCompactStats::default()
        };
        let mut shed_tokens = 0usize;

        for candidate in candidates {
            if policy.budget.is_met(shed_tokens) {
                break;
            }
            let msg = &mut outbound_messages[candidate.msg_idx];
            let Some(call_id) = msg.tool_call_id.as_deref() else {
                continue;
            };
            if self.pinned.contains_key(call_id) {
                continue;
            }
            let Some(content) = msg.content.as_deref() else {
                continue;
            };
            let Some(replacement) = candidate.materialize(content) else {
                continue;
            };
            let before_msg = estimate_tokens(std::slice::from_ref(msg));
            self.pinned.insert(call_id.to_owned(), replacement.clone());
            msg.content = Some(replacement);
            let after_msg = estimate_tokens(std::slice::from_ref(msg));
            shed_tokens = shed_tokens.saturating_add(before_msg.saturating_sub(after_msg));
            stats.after_tokens = stats
                .after_tokens
                .saturating_sub(before_msg)
                .saturating_add(after_msg);
            record_tier_stat(&mut stats, candidate.tier);
        }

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

    /// Snapshot pinned masks in deterministic key order for durable storage.
    pub fn to_map(&self) -> BTreeMap<String, String> {
        self.pinned
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Replace all pinned masks from durable storage.
    pub fn replace_from_map(&mut self, pinned: BTreeMap<String, String>) {
        self.pinned = pinned.into_iter().collect();
    }
}
