//! The output-token allowance of a run and the one-retry policy that grows it.
use super::CONTEXT_HEADROOM;

/// Most tokens a single response may be allowed after recovering from
/// `OutputLimit`.
const MAX_OUTPUT_TOKENS: usize = 65_536;

/// The output budget a window of `context` tokens can carry: `budget`, or a
/// quarter of the window when the budget would leave the prompt no more than
/// [`CONTEXT_HEADROOM`]. The one rule for a server whose window is smaller
/// than the one configured, for the profile and for a run's allowance alike.
pub(super) fn fit_output(context: usize, budget: usize) -> usize {
    if context.saturating_sub(budget) <= CONTEXT_HEADROOM {
        budget.min(context / 4)
    } else {
        budget
    }
}

/// The part of an output budget that every request sets aside in a window of
/// `context` tokens: `budget`, but at most a quarter of the window. A response
/// may still use the whole budget where the window has it to spare
/// ([`OutputAllowance::limit`]). Setting aside all of a budget that is half the
/// window leaves so little for the conversation that reading one file fills it.
pub(super) fn reserve_output(context: usize, budget: usize) -> usize {
    budget.min(context / 4)
}

/// How many tokens the next response may generate, shared by everything that
/// answers for one run: its rounds and, for a subagent, its final report.
///
/// A response cut off at the output limit discards its whole draft, which on a
/// local reasoning model is minutes of generation. So the allowance doubles
/// once per response, and the larger value is kept afterwards: a model that
/// needed the room once usually needs it again.
///
/// What is kept is what a response *may* use when the window has it to spare.
/// It is not set aside on every request: compaction starts by the reserve of
/// the configured budget ([`reserve_output`]), or one long answer would shrink
/// the conversation the window holds for the rest of the turn.
#[derive(Debug)]
pub(super) struct OutputAllowance {
    tokens: usize,
    retried: bool,
    /// The response was cut off with less than `tokens` because the prompt
    /// left no more, so its retry needs this much room made.
    short_of_room: Option<usize>,
}

impl OutputAllowance {
    pub(super) fn new(tokens: usize) -> Self {
        Self {
            tokens,
            retried: false,
            short_of_room: None,
        }
    }

    /// The allowance doubled, at most to the ceiling.
    fn doubled(&self) -> usize {
        self.tokens.saturating_mul(2).min(MAX_OUTPUT_TOKENS)
    }

    /// Tokens the next request may generate.
    pub(super) fn tokens(&self) -> usize {
        self.tokens
    }

    /// The output the next request sets aside when deciding whether the
    /// conversation must be compacted: `least` (see [`reserve_output`]), or the
    /// room requested for the retry of a response the prompt left too little
    /// room.
    pub(super) fn reserve(&self, least: usize) -> usize {
        self.short_of_room.unwrap_or(least).max(least)
    }

    /// The output limit to send with a prompt that leaves `room` tokens of the
    /// window: the allowance as far as it fits, never less than `least`, which
    /// the request was sized for.
    pub(super) fn limit(&self, room: usize, least: usize) -> usize {
        self.tokens
            .min(room.saturating_sub(CONTEXT_HEADROOM))
            .max(least)
    }

    /// The most output the current response may need, for reserving room
    /// before it starts: the allowance, or its one larger retry while that
    /// retry can still happen (not yet spent, allowance below the ceiling).
    /// Ignores the context, which `grow` also checks, so it is an upper bound:
    /// reserve at most half the window for it, or a small one has no room left.
    pub(super) fn largest_output(&self) -> usize {
        if self.retried {
            self.tokens
        } else {
            self.doubled().max(self.tokens)
        }
    }

    /// Lowers the allowance to what a window of `context` tokens can carry
    /// (see [`fit_output`]). It is never raised, and whether this response
    /// has already retried is unchanged.
    pub(super) fn fit_to(&mut self, context: usize) {
        self.tokens = fit_output(context, self.tokens);
    }

    /// After an `OutputLimit`, doubles the allowance, at most to the ceiling
    /// and to `room`, the context the request leaves for output. Returns the
    /// new allowance, or `None` when this response already retried or nothing
    /// larger fits.
    pub(super) fn grow(&mut self, room: usize) -> Option<usize> {
        let larger = self.doubled().min(room);
        if self.retried || larger <= self.tokens {
            return None;
        }
        self.retried = true;
        self.tokens = larger;
        Some(larger)
    }

    /// After an `OutputLimit` on a request that could carry only `sent`
    /// tokens of a larger allowance: the retry reserves up to `max_room` of
    /// the allowance so [`Self::reserve`] makes room for it. Returns the
    /// target budget, or `None` when the request already had that much or this
    /// response already retried.
    pub(super) fn make_room(&mut self, sent: usize, max_room: usize) -> Option<usize> {
        let target = self.tokens.min(max_room);
        if self.retried || sent >= target {
            return None;
        }
        self.retried = true;
        self.short_of_room = Some(target);
        Some(target)
    }

    /// Ends the current response and re-arms its one retry, at the allowance
    /// kept so far. A response spans its retries, which loop back to the
    /// request, so this is called once when a response completes, whether it
    /// is then saved or rejected for another try (or when a new response, such
    /// as a report, begins), never at the top of the retry loop: that would
    /// allow unbounded growth.
    pub(super) fn next_response(&mut self) {
        self.retried = false;
        self.short_of_room = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: usize = 99_000;

    #[test]
    fn growing_doubles_the_allowance() {
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(allowance.grow(ROOM), Some(8192));
        assert_eq!(allowance.tokens(), 8192);
    }

    #[test]
    fn a_response_retries_only_once() {
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(allowance.grow(ROOM), Some(8192));
        assert_eq!(allowance.grow(ROOM), None);
        assert_eq!(allowance.tokens(), 8192);
    }

    #[test]
    fn the_next_response_may_grow_from_the_allowance_kept() {
        let mut allowance = OutputAllowance::new(4096);
        allowance.grow(ROOM);
        allowance.next_response();
        assert_eq!(allowance.tokens(), 8192);
        assert_eq!(allowance.grow(ROOM), Some(16384));
    }

    #[test]
    fn growth_stops_at_the_ceiling() {
        let mut allowance = OutputAllowance::new(40_000);
        assert_eq!(allowance.grow(ROOM), Some(MAX_OUTPUT_TOKENS));
        allowance.next_response();
        assert_eq!(allowance.grow(ROOM), None);
        assert_eq!(allowance.tokens(), MAX_OUTPUT_TOKENS);
    }

    #[test]
    fn repeated_growth_reaches_the_ceiling_one_doubling_per_response() {
        let mut allowance = OutputAllowance::new(4096);
        let mut reached = vec![];
        while let Some(tokens) = allowance.grow(ROOM) {
            reached.push(tokens);
            assert_eq!(allowance.grow(ROOM), None, "once per response");
            allowance.next_response();
        }
        assert_eq!(reached, [8192, 16384, 32768, MAX_OUTPUT_TOKENS]);
    }

    #[test]
    fn fitting_lowers_to_a_quarter_of_a_window_with_no_room_and_keeps_the_retry_state() {
        // A window that leaves more than the headroom is left alone.
        assert_eq!(fit_output(16_384, 8_192), 8_192);
        assert_eq!(fit_output(9_217, 8_192), 8_192);
        // At exactly the headroom, and below it, the budget drops to a quarter.
        assert_eq!(fit_output(9_216, 8_192), 2_304);
        assert_eq!(fit_output(4_096, 8_192), 1_024);
        // Never raised: a budget under a quarter stays.
        assert_eq!(fit_output(8_000, 7_500), 2_000);
        assert_eq!(fit_output(1_500, 100), 100);

        let mut allowance = OutputAllowance::new(8_192);
        allowance.fit_to(16_384);
        assert_eq!(allowance.tokens(), 8_192);
        assert_eq!(allowance.grow(ROOM), Some(16_384));
        allowance.fit_to(8_192);
        assert_eq!(allowance.tokens(), 2_048);
        assert_eq!(allowance.grow(ROOM), None, "the retry was already spent");
    }

    #[test]
    fn a_request_sets_aside_at_most_a_quarter_of_the_window() {
        // The defaults on a 32k window: half of it is not kept from the prompt,
        // but a response may still use it while it is free.
        let least = reserve_output(32_768, 16_384);
        assert_eq!(least, 8_192);
        let mut allowance = OutputAllowance::new(16_384);
        allowance.fit_to(32_768);
        assert_eq!(allowance.reserve(least), 8_192);
        assert_eq!(allowance.limit(32_768 - 6_000, least), 16_384);
        assert_eq!(allowance.limit(12_000, least), 12_000 - CONTEXT_HEADROOM);
        assert_eq!(allowance.limit(8_192, least), 8_192, "what was set aside");
        // A window with the room keeps the whole budget.
        assert_eq!(reserve_output(65_536, 16_384), 16_384);
        assert_eq!(reserve_output(200_000, 32_768), 32_768);
    }

    #[test]
    fn growth_is_bounded_by_the_room() {
        // Exactly enough room to double.
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(allowance.grow(8192), Some(8192));
        // One token less room: the allowance grows only to what fits.
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(allowance.grow(8191), Some(8191));
        // Room for no more than the current allowance: nothing larger fits.
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(allowance.grow(4096), None);
        assert_eq!(allowance.grow(4097), Some(4097));
    }

    #[test]
    fn nothing_larger_that_fits_leaves_the_response_able_to_fail() {
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(allowance.grow(4000), None);
        assert_eq!(allowance.grow(0), None);
        assert_eq!(allowance.tokens(), 4096);
        assert_eq!(allowance.grow(ROOM), Some(8192));
    }

    #[test]
    fn a_grown_allowance_is_used_where_it_fits_and_not_reserved() {
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(allowance.limit(ROOM, 4096), 4096);
        allowance.grow(ROOM);
        allowance.next_response();
        assert_eq!(allowance.reserve(4096), 4096, "a long answer costs no room");
        assert_eq!(allowance.limit(ROOM, 4096), 8192);
        assert_eq!(allowance.limit(6000 + CONTEXT_HEADROOM, 4096), 6000);
        assert_eq!(allowance.limit(4096, 4096), 4096, "never below the budget");
    }

    #[test]
    fn a_response_cut_off_for_lack_of_room_has_it_made_once() {
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(
            allowance.make_room(4096, ROOM),
            None,
            "it had the allowance"
        );
        allowance.grow(ROOM);
        assert_eq!(allowance.make_room(6000, ROOM), None, "already retried");
        allowance.next_response();
        assert_eq!(allowance.make_room(6000, ROOM), Some(8192));
        assert_eq!(allowance.reserve(4096), 8192);
        assert_eq!(allowance.make_room(6000, ROOM), None, "once per response");
        assert_eq!(allowance.grow(ROOM), None, "that was the retry");
        allowance.next_response();
        assert_eq!(allowance.reserve(4096), 4096);
        // Capped to what a compacted window can actually leave free.
        assert_eq!(allowance.make_room(6000, 7000), Some(7000));
        assert_eq!(allowance.reserve(4096), 7000);
        allowance.next_response();
        assert_eq!(allowance.make_room(7000, 7000), None, "already at cap");
    }

    #[test]
    fn huge_values_saturate() {
        let mut allowance = OutputAllowance::new(usize::MAX);
        assert_eq!(allowance.largest_output(), usize::MAX);
        assert_eq!(allowance.grow(usize::MAX), None);
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(allowance.grow(usize::MAX), Some(8192));
    }

    #[test]
    fn a_retry_is_reserved_until_it_is_spent() {
        let mut allowance = OutputAllowance::new(4096);
        assert_eq!(allowance.largest_output(), 8192);
        allowance.grow(ROOM);
        assert_eq!(allowance.largest_output(), 8192);
        allowance.next_response();
        assert_eq!(allowance.largest_output(), 16384);
    }

    #[test]
    fn nothing_extra_is_reserved_at_the_ceiling() {
        let mut allowance = OutputAllowance::new(MAX_OUTPUT_TOKENS);
        assert_eq!(allowance.largest_output(), MAX_OUTPUT_TOKENS);
        assert_eq!(
            OutputAllowance::new(40_000).largest_output(),
            MAX_OUTPUT_TOKENS
        );
        allowance.next_response();
        assert_eq!(allowance.largest_output(), MAX_OUTPUT_TOKENS);
    }
}
