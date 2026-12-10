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

/// How many tokens the next response may generate, shared by everything that
/// answers for one run: its rounds and, for a subagent, its final report.
///
/// A response cut off at the output limit discards its whole draft, which on a
/// local reasoning model is minutes of generation. So the allowance doubles
/// once per response, and the larger value is kept afterwards: a model that
/// needed the room once usually needs it again.
#[derive(Debug)]
pub(super) struct OutputAllowance {
    tokens: usize,
    retried: bool,
}

impl OutputAllowance {
    pub(super) fn new(tokens: usize) -> Self {
        Self {
            tokens,
            retried: false,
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

    /// The most output the current response may need, for reserving room
    /// before it starts: the allowance, or its one larger retry while that
    /// retry can still happen (not yet spent, allowance below the ceiling).
    /// Ignores the context, which `grow` also checks, so it is an upper bound.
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

    /// Ends the current response and re-arms its one retry, at the allowance
    /// kept so far. A response spans its retries, which loop back to the
    /// request, so this is called once when a response completes, whether it
    /// is then saved or rejected for another try (or when a new response, such
    /// as a report, begins), never at the top of the retry loop: that would
    /// allow unbounded growth.
    pub(super) fn next_response(&mut self) {
        self.retried = false;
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
