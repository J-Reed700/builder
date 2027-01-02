//! One configured model endpoint: immutable HTTP transport, request-scoped
//! runtime settings, invalidatable capability probes, and the retry policy.
//! The wire format is delegated to the profile's [`crate::protocol::Protocol`],
//! so every API shares the same guarantees.

mod discovery;
mod execute;
pub(crate) mod failure;
pub(crate) mod gate;
mod local;
pub(crate) mod models;
pub(crate) mod probes;
mod swap;
mod transport;

pub use discovery::discover_profile_models;

use crate::{Event, GateStatus, Provider};
use anyhow::Result;
use builder_config::{Profile, SessionRuntimeConfig};
use builder_core::domain::{
    embedding::{BoxedEmbedding, Embedder},
    protocol::Message,
};
use local::LocalServerBinding;
use probes::{ProbeOutcome, PropsCache};
use serde_json::Value;
use std::sync::{
    Mutex as StdMutex, PoisonError, RwLock as StdRwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use swap::HostModel;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock};
use transport::TransportConfig;

pub struct Endpoint {
    transport: TransportConfig,
    /// Optional managed local `llama-server` lifecycle binding.
    local_server: Option<LocalServerBinding>,
    /// Explicit runtime directory for managed local server state/locks (survives
    /// switching from a remote profile to a managed local profile).
    local_runtime_dir: Option<std::path::PathBuf>,
    /// Request-scoped runtime configuration (model, budgets, sampling, extra_body).
    /// Updated in place without rebuilding `reqwest::Client`.
    runtime: StdRwLock<SessionRuntimeConfig>,
    /// Endpoint+model keyed, bounded, invalidatable server capability cache.
    /// Transient errors and `llama-gate` active-model mismatches are never cached.
    props: AsyncRwLock<PropsCache>,
    /// Monotonic generation bumped on every `invalidate_props()` call so an
    /// in-flight probe cannot write stale results back after invalidation.
    probe_generation: AtomicU64,
    /// Serializes concurrent cache-miss probes so parallel callers fire one HTTP probe.
    probe_lock: AsyncMutex<()>,
    /// Serializes model swaps: each reads which model the host served before
    /// it and leaves what it found for the next.
    swap_lock: AsyncMutex<()>,
    /// Derived requests (memory extraction) that must not spend their small
    /// output budget on hidden reasoning.
    suppress_thinking: bool,
    /// The server rejected `tool_choice`, so requests stop sending it. Reset
    /// when the endpoint is reconfigured to another server or model.
    tool_choice_declined: AtomicBool,
    /// Which model the host serves, as far as swaps through this endpoint
    /// know. Compared with each request's model, so a swap that was dropped or
    /// failed, or a child's model that was never swapped back, makes the next
    /// request check which model the host serves before it runs.
    host: StdMutex<HostModel>,
    /// The server rejected the provider state replayed with the history (a
    /// signature or encrypted reasoning item), so requests stop sending it.
    /// Reset with `tool_choice_declined`.
    state_declined: AtomicBool,
    /// The server has answered a request, so a refused connection means that it
    /// is restarting, not that it was never started. Reset for another server.
    answered: AtomicBool,
}

impl Endpoint {
    /// The same endpoint, with thinking switched off where the protocol or
    /// server exposes the switch. Used for memory extraction, whose JSON
    /// budget hidden reasoning would otherwise consume.
    pub fn without_thinking(mut self) -> Self {
        self.suppress_thinking = true;
        self
    }

    pub fn new(profile: Profile) -> Result<Self> {
        profile.validate_effective()?;
        let transport = TransportConfig::from_profile(&profile)?;
        let local_server = LocalServerBinding::from_profile(&profile);
        let runtime = SessionRuntimeConfig::from_profile(&profile);
        Ok(Self {
            transport,
            local_server,
            local_runtime_dir: None,
            runtime: StdRwLock::new(runtime),
            props: AsyncRwLock::new(PropsCache::default()),
            probe_generation: AtomicU64::new(0),
            probe_lock: AsyncMutex::new(()),
            swap_lock: AsyncMutex::new(()),
            suppress_thinking: false,
            tool_choice_declined: AtomicBool::new(false),
            host: StdMutex::new(HostModel::Unmoved),
            state_declined: AtomicBool::new(false),
            answered: AtomicBool::new(false),
        })
    }

    /// Build an independent endpoint for `profile` that inherits this
    /// endpoint's managed local-server runtime directory, if any.
    pub fn child_for_profile(&self, profile: Profile) -> Result<Self> {
        let mut endpoint = Self::new(profile)?;
        if let Some(dir) = &self.local_runtime_dir {
            endpoint = endpoint.with_local_runtime_dir(dir.clone());
        }
        Ok(endpoint)
    }

    /// Snapshot of the current request-scoped runtime configuration.
    pub fn runtime(&self) -> SessionRuntimeConfig {
        self.runtime
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether `profile` can reuse this endpoint's existing HTTP transport
    /// (`reqwest::Client`, URL, auth, and timeouts) without rebuilding it.
    pub fn can_reuse_transport(&self, profile: &Profile) -> bool {
        let same_local = self.local_server.as_ref().map(|binding| &binding.config)
            == profile.launched_local_server().as_ref();
        same_local && self.transport.is_compatible_with(profile)
    }

    /// Update request-scoped runtime configuration in place without rebuilding
    /// `reqwest::Client`. Note: capability cache is keyed by `(endpoint, model)`,
    /// so a model change automatically looks up or probes that model's capacity.
    pub fn update_runtime(&self, next: SessionRuntimeConfig) {
        let model_changed = {
            let mut guard = self.runtime.write().unwrap_or_else(PoisonError::into_inner);
            let changed = !guard.model.eq_ignore_ascii_case(&next.model);
            *guard = next;
            changed
        };
        // Giving the endpoint another model is choosing it: the host is not
        // swapped to it here, so whatever the last swap left is no longer a
        // swap this endpoint has to undo. An unfinished swap still is.
        if model_changed {
            self.tool_choice_declined.store(false, Ordering::Relaxed);
            self.state_declined.store(false, Ordering::Relaxed);
            let mut host = self.host_lock();
            if matches!(*host, HostModel::Serving(_)) {
                *host = HostModel::Unmoved;
            }
        }
    }

    /// Reconfigure this endpoint from `profile`, reusing the existing HTTP
    /// client whenever transport fields (URL, API, headers, credentials, timeouts)
    /// are unchanged. Returns `Ok(true)` if transport was reused, `Ok(false)` if
    /// rebuilt.
    ///
    /// For code that holds the endpoint and no agent yet: start-up, resolving
    /// a typed `--model` or `--pick-model` before the session is built. Once
    /// an `Agent` owns the endpoint, every change goes through
    /// `Agent::switch_profile`, which reaches this through
    /// [`Provider::switch_profile`] and also updates the agent's profile.
    pub async fn reconfigure_in_place(&mut self, profile: &Profile) -> Result<bool> {
        profile.validate_effective()?;
        let next_runtime = SessionRuntimeConfig::from_profile(profile);
        let prev_model = self.runtime().model;
        let reused = if self.can_reuse_transport(profile) {
            self.update_runtime(next_runtime);
            true
        } else {
            self.transport = TransportConfig::from_profile(profile)?;
            self.local_server = LocalServerBinding::from_profile(profile);
            // A different server: nothing is known of the model it serves.
            *self.host.get_mut().unwrap_or_else(PoisonError::into_inner) = HostModel::Unmoved;
            self.update_runtime(next_runtime);
            false
        };
        if !reused {
            self.invalidate_props().await;
            *self.answered.get_mut() = false;
            *self.tool_choice_declined.get_mut() = false;
            *self.state_declined.get_mut() = false;
        } else if !prev_model.eq_ignore_ascii_case(&profile.model) {
            *self.tool_choice_declined.get_mut() = false;
            *self.state_declined.get_mut() = false;
        }
        Ok(reused)
    }

    pub(super) fn append_segments(url: reqwest::Url, segments: &[&str]) -> Result<reqwest::Url> {
        transport::append_segments(url, segments)
    }

    pub(crate) async fn read_bounded_bytes(
        response: reqwest::Response,
        max_bytes: usize,
        limit_label: &str,
    ) -> Result<Vec<u8>> {
        transport::read_bounded_bytes(response, max_bytes, limit_label).await
    }

    pub(super) async fn read_bounded_json(
        response: reqwest::Response,
        max_bytes: usize,
    ) -> Result<Value> {
        transport::read_bounded_json(response, max_bytes).await
    }

    pub(super) fn request(&self, method: reqwest::Method, suffix: &str) -> reqwest::RequestBuilder {
        self.request_on(&self.transport.client, method, suffix)
    }

    /// [`Self::request`] on `client`, one with other deadlines.
    pub(super) fn request_on(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        suffix: &str,
    ) -> reqwest::RequestBuilder {
        client
            .request(method, self.effective_endpoint(suffix))
            .headers(self.effective_headers())
    }
}

impl Provider for Endpoint {
    fn sync_runtime(&self, runtime: &SessionRuntimeConfig) {
        self.update_runtime(runtime.clone());
    }

    async fn switch_model(&self, model: &str) -> Result<bool> {
        self.switch_host_model(model).await
    }

    async fn switch_profile(&mut self, profile: &Profile) -> Result<()> {
        self.reconfigure_in_place(profile).await?;
        Ok(())
    }

    async fn parallel_capacity(&self) -> Option<usize> {
        let model = self.runtime().model;
        match self.probe_props(&model).await {
            ProbeOutcome::Resolved(props) => props.and_then(|props| props.slots),
            ProbeOutcome::Transient(props) => {
                Some(props.and_then(|props| props.slots).unwrap_or(1))
            }
        }
    }

    fn background_provider(
        &self,
        profile: &Profile,
    ) -> Result<Option<Box<dyn crate::DynProvider + Send + Sync>>> {
        Ok(Some(Box::new(self.child_for_profile(profile.clone())?)))
    }

    async fn gate_status(&self) -> Option<GateStatus> {
        Endpoint::gate_status(self).await
    }

    async fn context_capacity(&self) -> Option<usize> {
        self.props().await.and_then(|props| props.context)
    }

    async fn context_capacity_for(&self, model: &str) -> Option<usize> {
        self.props_for_model(model)
            .await
            .and_then(|props| props.context)
    }

    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        let runtime = self.runtime();
        self.respond(
            &runtime,
            messages,
            tools,
            runtime.max_output_tokens,
            false,
            emit,
        )
        .await
        .map(|reply| reply.message)
    }

    async fn complete_with_budget(
        &self,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        let runtime = self.runtime();
        self.respond(&runtime, messages, tools, max_output_tokens, false, emit)
            .await
            .map(|reply| reply.message)
    }

    async fn complete_with_runtime(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.respond(runtime, messages, tools, max_output_tokens, false, emit)
            .await
            .map(|reply| reply.message)
    }

    async fn complete_json(
        &self,
        messages: &[Message],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        let runtime = self.runtime();
        self.respond(&runtime, messages, &[], max_output_tokens, true, emit)
            .await
            .map(|reply| reply.message)
    }
}

impl Embedder for Endpoint {
    fn embed<'a>(&'a self, text: &'a str) -> BoxedEmbedding<'a, Vec<f32>> {
        Box::pin(Endpoint::embed(self, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_runtime_resets_declined_flags_on_model_change_and_recovers_poisoned_locks() {
        let endpoint = Endpoint::new(Profile::default()).unwrap();
        endpoint.tool_choice_declined.store(true, Ordering::Relaxed);
        endpoint.state_declined.store(true, Ordering::Relaxed);

        // Same model keeps declined flags.
        let same = endpoint.runtime();
        endpoint.update_runtime(same);
        assert!(endpoint.tool_choice_declined.load(Ordering::Relaxed));
        assert!(endpoint.state_declined.load(Ordering::Relaxed));

        // Changing model resets both flags without nested locking.
        let mut next = endpoint.runtime();
        next.model = "other-model".into();
        endpoint.update_runtime(next);
        assert!(!endpoint.tool_choice_declined.load(Ordering::Relaxed));
        assert!(!endpoint.state_declined.load(Ordering::Relaxed));

        // Poison the runtime lock and confirm reads/writes recover cleanly.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = endpoint.runtime.write().unwrap();
            panic!("simulated panic holding runtime lock");
        }));
        assert_eq!(endpoint.runtime().model, "other-model");
    }

    #[tokio::test]
    async fn endpoint_new_and_reconfigure_use_validate_effective_ignoring_unrelated_sibling_models()
    {
        let mut base = Profile {
            context_tokens: Some(128_000),
            max_output_tokens: 4_096,
            ..Profile::default()
        };
        base.models.insert(
            "small".into(),
            builder_config::ModelSettings {
                context_tokens: Some(8_192),
                ..Default::default()
            },
        );
        base.models.insert(
            "large".into(),
            builder_config::ModelSettings {
                context_tokens: Some(128_000),
                ..Default::default()
            },
        );
        let mut overrides = builder_config::ProfileOverrides::default();
        overrides
            .apply_assignments(&["model=large".into(), "max_output_tokens=16384".into()])
            .unwrap();
        let effective = overrides.apply_to(&base).unwrap();
        // Stored Profile::validate() would reject the unrelated `models."small"` sibling,
        // while Endpoint::new and reconfigure_in_place validate the effective profile.
        assert!(effective.validate().is_err());
        let mut endpoint = Endpoint::new(effective.clone()).unwrap();
        assert!(endpoint.reconfigure_in_place(&effective).await.unwrap());
    }

    #[test]
    fn mark_host_model_unknown_forces_next_request_to_verify_host_model() {
        let endpoint = Endpoint::new(Profile {
            model: "impl-model".into(),
            ..Profile::default()
        })
        .unwrap();
        assert!(!endpoint.host_lock().needs_swap_for("impl-model"));
        assert!(!endpoint.has_seen_gate());
        endpoint.mark_host_model_unknown();
        assert!(endpoint.host_lock().needs_swap_for("impl-model"));
        assert!(endpoint.has_seen_gate());
    }

    #[test]
    fn same_gate_host_normalizes_ports_loopback_and_v1_suffix() {
        let make = |url: &str| {
            Endpoint::new(Profile {
                base_url: url.into(),
                model: "m".into(),
                api_key: Some(builder_config::Secret::Literal("test".into())),
                ..Profile::default()
            })
            .unwrap()
        };
        assert!(
            make("https://gate.example.com/v1/")
                .same_gate_host(&make("HTTPS://GATE.EXAMPLE.COM:443/v1"))
        );
        assert!(make("http://127.0.0.1:8080/v1").same_gate_host(&make("http://localhost:8080")));
        assert!(
            !make("https://gate.example.com/v1")
                .same_gate_host(&make("https://api.anthropic.com/v1"))
        );
    }
}
