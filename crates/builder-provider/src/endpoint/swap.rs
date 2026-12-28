//! Host model-swap state tracking and `llama-gate` swap coordination.

use super::{Endpoint, probes::HttpProbe};
use anyhow::{Result, bail};
use std::sync::{MutexGuard as StdMutexGuard, PoisonError, atomic::Ordering};

/// What this endpoint knows of the model its host serves.
pub(super) enum HostModel {
    /// No swap has moved the host: it serves what it was started with.
    Unmoved,
    /// A swap began and has not been seen to finish: the model is unknown.
    Unknown,
    /// The last swap that finished left the host serving this model, which the
    /// endpoint was not (or is no longer) configured to serve. Ends when the
    /// endpoint is given another model.
    Serving(String),
}

impl HostModel {
    /// Whether a request for `model` must first make sure the host serves it.
    pub(super) fn needs_swap_for(&self, model: &str) -> bool {
        match self {
            Self::Unmoved => false,
            Self::Unknown => true,
            Self::Serving(served) => !served.eq_ignore_ascii_case(model),
        }
    }
}

/// What asking the host to serve a model found.
enum Swap {
    /// The host loaded the model.
    Moved,
    /// The host was already serving it.
    AlreadyServing,
    /// There is no switcher, or it does not offer the model: nothing can move.
    Unavailable,
}

impl Endpoint {
    pub(super) fn host_lock(&self) -> StdMutexGuard<'_, HostModel> {
        self.host.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record that an external swap (for example, an isolated child reviewer
    /// sharing the same `llama-gate` host) may have moved the server onto a
    /// different model. The next request on this endpoint verifies and switches
    /// the host back to its configured model before sending, and treats a
    /// transient `/gate/status` error as a failure rather than silently sending
    /// to whichever model happens to be loaded.
    pub fn mark_host_model_unknown(&self) {
        self.transport.gate_seen.store(true, Ordering::Relaxed);
        *self.host_lock() = HostModel::Unknown;
    }

    /// Whether this endpoint has observed a `llama-gate` on its host.
    pub fn has_seen_gate(&self) -> bool {
        self.transport.gate_seen.load(Ordering::Relaxed)
    }

    /// Canonical key identifying the `llama-gate` host this endpoint talks to
    /// (scheme + loopback-folded host + effective port + root path without
    /// `/v1`). Returns `None` for managed local servers or unparseable URLs.
    pub fn gate_host_key(&self) -> Option<String> {
        if self.is_managed_local() {
            return None;
        }
        let root = self.effective_root_url().ok()?;
        let scheme = root.scheme().to_ascii_lowercase();
        let host = match root.host_str()?.to_ascii_lowercase().as_str() {
            "127.0.0.1" | "::1" | "[::1]" | "localhost" => "localhost".to_owned(),
            other => other.to_owned(),
        };
        let port = root.port_or_known_default().unwrap_or(0);
        let path = root.path().trim_end_matches('/');
        Some(format!("{scheme}://{host}:{port}{path}"))
    }

    /// Whether two endpoints share the same physical `llama-gate` host.
    pub fn same_gate_host(&self, other: &Self) -> bool {
        match (self.gate_host_key(), other.gate_host_key()) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    /// Ask `llama-gate` to serve `model`. A status the gate could not answer is
    /// an error, not "nothing to do": the host's model is then unknown.
    async fn swap_host_model(&self, model: &str) -> Result<Swap> {
        let gate = match self.probe_gate_status().await {
            HttpProbe::Ok(gate) => gate,
            HttpProbe::Unsupported => return Ok(Swap::Unavailable),
            // A server that never answered `/gate/status` may have no gate at
            // all, and a flaky probe must not fail a run it does not concern.
            HttpProbe::Transient if !self.transport.gate_seen.load(Ordering::Relaxed) => {
                return Ok(Swap::Unavailable);
            }
            HttpProbe::Transient => bail!("llama-gate did not report which model it is serving"),
        };
        if gate.serves(model) {
            return Ok(Swap::AlreadyServing);
        }
        if !gate.would_load(model) {
            return Ok(Swap::Unavailable);
        }
        Ok(match self.switch_gate_model(model).await? {
            Some(result) if result.status != "already_active" => Swap::Moved,
            Some(_) => Swap::AlreadyServing,
            None => Swap::Unavailable,
        })
    }

    /// Coordinate a serialized model swap on the host, recording whether the
    /// swap succeeded or left the host state unknown if dropped mid-flight.
    pub(super) async fn switch_host_model(&self, model: &str) -> Result<bool> {
        self.check_served(model)?;
        let _one_swap_at_a_time = self.swap_lock.lock().await;
        // Unknown until the swap has finished: a swap that is dropped or fails
        // leaves it so.
        let before = std::mem::replace(&mut *self.host_lock(), HostModel::Unknown);
        let swap = self.swap_host_model(model).await?;
        *self.host_lock() = match swap {
            Swap::Moved | Swap::AlreadyServing => HostModel::Serving(model.to_owned()),
            // Nothing can move, so the host is where it was. If that was
            // unknown, no later request can learn more by asking again.
            Swap::Unavailable if matches!(before, HostModel::Unknown) => HostModel::Unmoved,
            Swap::Unavailable => before,
        };
        Ok(matches!(swap, Swap::Moved))
    }
}
