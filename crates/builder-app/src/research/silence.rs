//! A deadline on a model call that measures silence, not duration.
use anyhow::{Result, bail};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::time::Instant;

/// Gives up on a call once the model has sent nothing for `limit`. Anything
/// the provider reports counts as a sign of life (prefill progress, reasoning,
/// text), so a slow model is never cut off while it works, and one that has
/// stopped is.
pub(super) struct Silence {
    limit: Duration,
    origin: Instant,
    /// When the model was last heard from, in milliseconds after `origin`.
    heard: AtomicU64,
}

impl Silence {
    pub(super) fn new(limit: Duration) -> Self {
        Self {
            limit,
            origin: Instant::now(),
            heard: AtomicU64::new(0),
        }
    }

    /// Records a sign of life.
    pub(super) fn heard(&self) {
        let millis = u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.heard.store(millis, Ordering::Relaxed);
    }

    /// Awaits `call`, the `what` call, unless the model falls silent first.
    /// The call reports to [`Silence::heard`] through its event sink.
    pub(super) async fn within<T>(
        &self,
        what: &str,
        call: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::select! {
            result = call => result,
            () = self.elapsed() => bail!(
                "{what} deadline exceeded: no reply from the model for {}s",
                self.limit.as_secs()
            ),
        }
    }

    /// Resolves once `limit` has passed without a sign of life.
    async fn elapsed(&self) {
        loop {
            let heard = Duration::from_millis(self.heard.load(Ordering::Relaxed));
            let quiet_until = self.origin + heard + self.limit;
            if Instant::now() >= quiet_until {
                return;
            }
            tokio::time::sleep_until(quiet_until).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_call_that_keeps_reporting_outlives_the_limit() {
        let silence = Silence::new(Duration::from_secs(10));
        let call = async {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_secs(8)).await;
                silence.heard();
            }
            Ok("answered")
        };
        assert_eq!(silence.within("Review", call).await.unwrap(), "answered");
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_call_is_abandoned_after_the_limit() {
        let silence = Silence::new(Duration::from_secs(10));
        let started = Instant::now();
        let call = async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        };
        let error = silence.within("Review", call).await.unwrap_err();
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert_eq!(
            error.to_string(),
            "Review deadline exceeded: no reply from the model for 10s"
        );
    }
}
