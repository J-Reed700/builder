//! Reconnect schedule: capped exponential growth with full jitter.
//!
//! Jitter matters even for one host: a tunnel restart drops every connector
//! behind it at once, and identical schedules would then reconnect in
//! lockstep against a proxy that is still coming up.
use super::failure::Disposition;
use std::{
    hash::{BuildHasher, RandomState},
    time::Duration,
};

/// The delay range for one class of failure.
#[derive(Debug, Clone, Copy)]
pub(super) struct Schedule {
    /// Shortest delay, and the first ceiling.
    pub(super) base: Duration,
    /// Longest delay. Growth stops here, never further.
    pub(super) cap: Duration,
}

pub(super) const TRANSIENT: Schedule = Schedule {
    base: Duration::from_secs(1),
    cap: Duration::from_secs(60),
};

/// Configuration problems are fixed by a person at the proxy; checking every
/// few minutes picks the fix up without hammering a login page meanwhile.
pub(super) const MISCONFIGURED: Schedule = Schedule {
    base: Duration::from_secs(15),
    cap: Duration::from_secs(5 * 60),
};

#[derive(Debug, Default)]
pub(super) struct Backoff {
    attempt: u32,
}

impl Backoff {
    /// The delay before the next attempt, drawn uniformly from
    /// `[base, min(cap, base * 2^attempt)]`. The floor keeps a single host
    /// from retrying in a tight loop when the draw lands near zero.
    pub(super) fn next(&mut self, disposition: Disposition, random: u64) -> Duration {
        let schedule = match disposition {
            Disposition::Transient => TRANSIENT,
            Disposition::Misconfigured | Disposition::Rejected | Disposition::Fatal => {
                MISCONFIGURED
            }
        };
        let ceiling = schedule
            .base
            .saturating_mul(1u32 << self.attempt.min(20))
            .min(schedule.cap);
        self.attempt = self.attempt.saturating_add(1);
        let spread = ceiling.saturating_sub(schedule.base).as_millis() as u64;
        let jitter = if spread == 0 {
            0
        } else {
            random % (spread + 1)
        };
        schedule.base + Duration::from_millis(jitter)
    }

    /// Called once a connection has proven itself, so the next drop starts
    /// from the shortest delay instead of inheriting yesterday's growth.
    pub(super) fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// Process-random bits from std's keyed hasher: enough for jitter, never for
/// secrets, and free of an extra dependency.
pub(super) fn random() -> u64 {
    RandomState::new().hash_one(std::time::Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_grow_to_the_cap_and_stay_within_their_range() {
        let mut backoff = Backoff::default();
        for attempt in 0..12u32 {
            let ceiling = (TRANSIENT.base * 2u32.pow(attempt)).min(TRANSIENT.cap);
            let spread = (ceiling - TRANSIENT.base).as_millis() as u64;
            let lowest = Backoff { attempt }.next(Disposition::Transient, 0);
            let highest = Backoff { attempt }.next(Disposition::Transient, spread);
            let drawn = backoff.next(Disposition::Transient, random());
            assert_eq!(lowest, TRANSIENT.base, "the floor is the base delay");
            assert_eq!(highest, ceiling, "attempt {attempt} reaches its ceiling");
            assert!(
                drawn >= lowest && drawn <= highest,
                "attempt {attempt}: {drawn:?}"
            );
        }
        assert!(
            Backoff { attempt: 40 }.next(Disposition::Transient, u64::MAX) <= TRANSIENT.cap,
            "growth never passes the cap, however many attempts"
        );
    }

    #[test]
    fn reset_returns_to_the_shortest_schedule() {
        let mut backoff = Backoff::default();
        for _ in 0..8 {
            backoff.next(Disposition::Transient, 0);
        }
        backoff.reset();
        let spread = TRANSIENT.base.as_millis() as u64;
        assert!(backoff.next(Disposition::Transient, spread) <= TRANSIENT.base * 2);
    }

    #[test]
    fn configuration_problems_wait_longer_than_outages() {
        let first = Backoff::default().next(Disposition::Misconfigured, 0);
        assert_eq!(first, MISCONFIGURED.base);
        assert!(first > TRANSIENT.base);
        let mut backoff = Backoff::default();
        for _ in 0..30 {
            assert!(backoff.next(Disposition::Misconfigured, u64::MAX) <= MISCONFIGURED.cap);
        }
    }

    #[test]
    fn random_draws_vary() {
        let draws: std::collections::HashSet<u64> = (0..16).map(|_| random()).collect();
        assert!(draws.len() > 1);
    }
}
