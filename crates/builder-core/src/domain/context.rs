//! Canonical, immutable context-window accounting shared by the agent loop,
//! compaction, terminal TUI/CLI surfaces, `/status`, and the remote API / web
//! inspector.
//!
//! ## Single occupancy scale
//!
//! Every surface reports occupancy on the same scale that triggers automatic
//! compaction:
//!
//! - `history() = conversation + images`
//!   Calibrated conversation text (plus replayed reasoning) and unscaled image
//!   tokens. Images are never scaled by text-density calibration.
//! - `prompt() = history() + overhead`
//!   Total input tokens sent in a model request (history plus calibrated tool
//!   schemas, runtime context block, and notices).
//! - `budget_used() = prompt() + reserved_output`
//!   Total context window committed by the request, including the policy output
//!   reservation.
//! - `compact_threshold() = window * compact_at_percent / 100`
//!   Auto-compaction triggers when `budget_used() >= compact_threshold()`.
//! - `budget_percent() = budget_used() * 100 / window` (0 when `window == 0`)
//!   The single occupancy percentage shown in meters, `/status`, `AutoCompact`,
//!   and compaction banners so two surfaces can never disagree.
//! - `prompt_percent() = prompt() * 100 / window` (0 when `window == 0`)
//!   Input-only share of the window, when a surface specifically inspects the
//!   prompt apart from the output reservation.

use serde::{Deserialize, Serialize};

/// Semantic occupancy severity derived relative to `compact_at_percent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextLevel {
    /// Comfortable headroom below the warning band.
    Ok,
    /// Approaching the auto-compaction threshold (within 15 percentage points).
    Warn,
    /// At or above the auto-compaction threshold.
    Critical,
}

/// Immutable snapshot of a session's or request's context-window accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextAccounting {
    /// Calibrated conversation text and sent reasoning tokens.
    pub conversation: usize,
    /// Unscaled image tokens (always outside text-density calibration).
    pub images: usize,
    /// Calibrated tool schemas, runtime context block, and notices.
    pub overhead: usize,
    /// Output tokens reserved by policy for the next response.
    pub reserved_output: usize,
    /// Effective context window in tokens.
    pub window: usize,
    /// Auto-compaction trigger percentage (e.g. `80` for 80%).
    pub compact_at_percent: u8,
    /// Whether `conversation` and `overhead` are anchored to a server usage sample.
    pub calibrated: bool,
}

impl ContextAccounting {
    /// Calibrated conversation text plus unscaled image tokens.
    #[must_use]
    pub const fn history(&self) -> usize {
        self.conversation.saturating_add(self.images)
    }

    /// Total input prompt tokens (`conversation + images + overhead`).
    #[must_use]
    pub const fn prompt(&self) -> usize {
        self.history().saturating_add(self.overhead)
    }

    /// Total context window budget committed (`prompt + reserved_output`).
    #[must_use]
    pub const fn budget_used(&self) -> usize {
        self.prompt().saturating_add(self.reserved_output)
    }

    /// Token threshold at which automatic compaction triggers:
    /// `window * compact_at_percent / 100`.
    #[must_use]
    pub const fn compact_threshold(&self) -> usize {
        self.window.saturating_mul(self.compact_at_percent as usize) / 100
    }

    /// Input prompt occupancy as a whole percentage of `window`.
    #[must_use]
    pub const fn prompt_percent(&self) -> usize {
        match self.prompt().saturating_mul(100).checked_div(self.window) {
            Some(pct) => pct,
            None => 0,
        }
    }

    /// Canonical budget occupancy (`budget_used * 100 / window`) used by every
    /// meter, `/status`, auto-compaction trigger, and compaction notice.
    #[must_use]
    pub const fn budget_percent(&self) -> usize {
        match self
            .budget_used()
            .saturating_mul(100)
            .checked_div(self.window)
        {
            Some(pct) => pct,
            None => 0,
        }
    }

    /// Severity level derived from `budget_used` relative to `compact_at_percent`:
    /// - [`ContextLevel::Critical`]: `budget_used() >= compact_threshold()`
    /// - [`ContextLevel::Warn`]: `budget_percent() >= compact_at_percent - 15`
    /// - [`ContextLevel::Ok`]: below the warning band (or when `window == 0`)
    #[must_use]
    pub const fn level(&self) -> ContextLevel {
        if self.window == 0 {
            return ContextLevel::Ok;
        }
        let threshold = self.compact_threshold();
        if threshold > 0 && self.budget_used() >= threshold {
            return ContextLevel::Critical;
        }
        let warn_percent = self.compact_at_percent.saturating_sub(15) as usize;
        if self.budget_percent() >= warn_percent {
            ContextLevel::Warn
        } else {
            ContextLevel::Ok
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(conversation: usize, images: usize, overhead: usize) -> ContextAccounting {
        ContextAccounting {
            conversation,
            images,
            overhead,
            reserved_output: 8_000,
            window: 100_000,
            compact_at_percent: 80,
            calibrated: true,
        }
    }

    #[test]
    fn sums_and_percentages_follow_canonical_formula() {
        let ctx = sample(50_000, 2_000, 10_000);
        assert_eq!(ctx.history(), 52_000);
        assert_eq!(ctx.prompt(), 62_000);
        assert_eq!(ctx.budget_used(), 70_000);
        assert_eq!(ctx.compact_threshold(), 80_000);
        assert_eq!(ctx.prompt_percent(), 62);
        assert_eq!(ctx.budget_percent(), 70);
        assert_eq!(ctx.level(), ContextLevel::Warn);
    }

    #[test]
    fn level_tracks_compact_at_percent_boundaries() {
        // compact_at_percent = 80 -> warn starts at 65%, critical at 80% (80_000).
        let ok = sample(46_000, 0, 10_000); // budget_used = 64_000 (64%)
        assert_eq!(ok.budget_percent(), 64);
        assert_eq!(ok.level(), ContextLevel::Ok);

        let warn = sample(47_000, 0, 10_000); // budget_used = 65_000 (65%)
        assert_eq!(warn.budget_percent(), 65);
        assert_eq!(warn.level(), ContextLevel::Warn);

        let just_below = sample(61_999, 0, 10_000); // budget_used = 79_999
        assert_eq!(just_below.level(), ContextLevel::Warn);

        let critical = sample(62_000, 0, 10_000); // budget_used = 80_000
        assert_eq!(critical.budget_percent(), 80);
        assert_eq!(critical.level(), ContextLevel::Critical);
    }

    #[test]
    fn zero_window_does_not_divide_by_zero() {
        let ctx = ContextAccounting {
            window: 0,
            ..sample(1_000, 500, 200)
        };
        assert_eq!(ctx.prompt_percent(), 0);
        assert_eq!(ctx.budget_percent(), 0);
        assert_eq!(ctx.compact_threshold(), 0);
        assert_eq!(ctx.level(), ContextLevel::Ok);
    }

    #[test]
    fn serde_round_trip_preserves_all_fields() {
        let ctx = sample(12_345, 1_600, 4_200);
        let json = serde_json::to_string(&ctx).unwrap();
        let restored: ContextAccounting = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, ctx);
    }
}
