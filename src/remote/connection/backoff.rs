//! Reconnect schedule: capped exponential growth with jitter.
//!
//! Each delay is drawn uniformly between the schedule's base and its current
//! ceiling, so the base is also a floor. A server's `Retry-After` is honoured
//! as sent, without jitter: the server chose that moment, and the floor still
//! stops a hint of zero from becoming a redial loop.
//!
//! Jitter matters even for one host: a tunnel restart drops every connector
//! behind it at once, and identical schedules would then reconnect in
//! lockstep against a proxy that is still coming up.
use super::failure::{Disposition, Failure};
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

impl Schedule {
    fn of(disposition: Disposition) -> Self {
        match disposition {
            Disposition::Transient => TRANSIENT,
            Disposition::Misconfigured | Disposition::Rejected | Disposition::Fatal => {
                MISCONFIGURED
            }
        }
    }
}

impl Backoff {
    /// The delay after `failure`: the server's `Retry-After` when it sent one,
    /// otherwise the scheduled delay. Either way the attempt counts, and the
    /// result never drops below the schedule's base, so `Retry-After: 0`
    /// cannot turn the supervisor into a redial loop.
    pub(super) fn after(&mut self, failure: &Failure, random: u64) -> Duration {
        let scheduled = self.next(failure.disposition, random);
        failure.retry_after.map_or(scheduled, |hint| {
            hint.max(Schedule::of(failure.disposition).base)
        })
    }

    /// The delay before the next attempt, drawn uniformly from
    /// `[base, min(cap, base * 2^attempt)]`. The floor keeps a single host
    /// from retrying in a tight loop when the draw lands near zero.
    fn next(&mut self, disposition: Disposition, random: u64) -> Duration {
        let schedule = Schedule::of(disposition);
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
        let widest = (TRANSIENT.cap - TRANSIENT.base).as_millis() as u64;
        let grown = Backoff {
            attempt: backoff.attempt,
        }
        .next(Disposition::Transient, widest);
        assert_eq!(
            grown, TRANSIENT.cap,
            "without a reset the delay keeps growing"
        );
        backoff.reset();
        assert_eq!(
            backoff.next(Disposition::Transient, u64::MAX),
            TRANSIENT.base,
            "the first delay after a reset has no spread"
        );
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
    fn retry_after_replaces_the_schedule_but_never_below_its_base() {
        let hinted = |seconds: Option<u64>| Failure {
            retry_after: seconds.map(Duration::from_secs),
            ..Failure::transient(anyhow::anyhow!("proxy down"))
        };
        let mut backoff = Backoff::default();
        assert_eq!(
            backoff.after(&hinted(Some(0)), 0),
            TRANSIENT.base,
            "Retry-After: 0 must not mean an immediate redial"
        );
        assert_eq!(
            backoff.attempt, 1,
            "a hinted failure still advances the schedule"
        );
        assert_eq!(backoff.after(&hinted(Some(30)), 0), Duration::from_secs(30));
        assert_eq!(backoff.attempt, 2);
        assert!(backoff.after(&hinted(None), 0) >= TRANSIENT.base);
        assert_eq!(backoff.attempt, 3);
    }

    #[test]
    fn random_draws_vary() {
        let draws: std::collections::HashSet<u64> = (0..16).map(|_| random()).collect();
        assert!(draws.len() > 1);
    }
}
