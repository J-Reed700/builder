//! One configured model endpoint: immutable HTTP transport, request-scoped
//! runtime settings, invalidatable capability probes, and the retry policy.
//! The wire format is delegated to the profile's [`Protocol`], so every API
//! shares the same guarantees.
use crate::endpoint::failure::{
    Failure, describe_transport_error, extract_http_error_detail, parse_retry_after,
    retry_after_delay_ms,
};
use crate::endpoint::gate::{SWITCH_READ_TIMEOUT_SECS, SWITCH_REQUEST_TIMEOUT_SECS};
use crate::local_server::{self, LaunchSpec, Lease, LocalServerManager, RunningServer};
use crate::protocol::reply::Reply;
use crate::protocol::{Options, Protocol};
use crate::{Event, GateStatus, OutputLimit, Provider, TransientFailure};
use anyhow::{Context, Result, bail, ensure};
use builder_config::{
    Api, LocalServerConfig, Profile, ReasoningEffort, Secret, SessionRuntimeConfig, ToolChoice,
    TransportOptions,
};
use builder_core::domain::{
    embedding::{BoxedEmbedding, Embedder},
    markers::RUNTIME_PREFIX,
    protocol::{Message, Role},
};
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::sync::{
    Mutex as StdMutex, MutexGuard as StdMutexGuard, PoisonError, RwLock as StdRwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock};

mod discovery;
pub(crate) mod failure;
pub(crate) mod gate;
pub(crate) mod models;
mod probes;

pub use discovery::discover_profile_models;
use probes::{CachedProps, HttpProbe};

const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// Where a request to a managed local server goes while none is bound: nobody
/// listens there, so it fails and the next attempt starts the server. Never the
/// profile's own `base_url`, which may still name a remote server.
const NO_LOCAL_SERVER: &str = "http://127.0.0.1:1/v1";

/// A profile's proxy and extra root certificate, as the client was built from
/// them: the certificate's bytes, not just its path, so a replaced file forces
/// a rebuild.
#[derive(Debug, PartialEq, Eq)]
struct Network {
    options: TransportOptions,
    ca_pem: Option<Vec<u8>>,
}

/// `path` with a leading `~/` taken as the home directory `home`. Anything
/// else, relative paths included, is left to the process's working directory.
fn expand_home(path: &str, home: Option<&std::path::Path>) -> std::path::PathBuf {
    match (path.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => path.into(),
    }
}

impl Network {
    fn load(options: &TransportOptions) -> Result<Self> {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let ca_pem = options
            .ca_cert_path
            .as_deref()
            .map(|path| {
                std::fs::read(expand_home(path, home.as_deref()))
                    .with_context(|| format!("Failed to read CA certificate at {path}"))
            })
            .transpose()?;
        Ok(Self {
            options: options.clone(),
            ca_pem,
        })
    }

    fn apply(&self, mut builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder> {
        // Neither error names the proxy: its URL may carry a password.
        if let Some(proxy) = &self.options.proxy_url {
            let proxy = reqwest::Proxy::all(proxy).map_err(|_| {
                anyhow::anyhow!("Invalid transport.proxy_url (not shown: it may hold credentials)")
            })?;
            builder = builder.proxy(proxy);
        }
        if let (Some(pem), Some(path)) = (&self.ca_pem, &self.options.ca_cert_path) {
            let certs = reqwest::Certificate::from_pem_bundle(pem)
                .with_context(|| format!("Invalid PEM CA certificate at {path}"))?;
            // A file with no certificate would be trusted as nothing at all.
            ensure!(
                !certs.is_empty(),
                "Invalid PEM CA certificate at {path}: it holds no certificate"
            );
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        Ok(builder)
    }
}

/// Immutable HTTP transport state. Only rebuilt when URL, protocol, auth,
/// proxy, certificate or HTTP timeouts actually change — never on `/model`,
/// `/set`, or `fit_context`.
struct TransportConfig {
    client: reqwest::Client,
    /// The client for a model swap, which loads a model and outlasts the
    /// timeouts of an ordinary request. `None` when `client`'s are long enough.
    swap_client: Option<reqwest::Client>,
    api: Api,
    base_url: String,
    headers: HeaderMap,
    protocol: Protocol,
    network: Network,
    connect_timeout_secs: u64,
    idle_timeout_secs: u64,
    request_timeout_secs: u64,
    /// A `llama-gate` has answered `/gate/status` on this transport. Until it
    /// has, a probe that fails transiently does not show a gate exists.
    gate_seen: AtomicBool,
}

impl TransportConfig {
    /// The request headers and protocol `profile` produces, with every
    /// credential resolved: custom header secrets, headers read from the
    /// environment, the API key, its env var, and any protocol fallback
    /// variables.
    fn resolve_auth(profile: &Profile) -> Result<(HeaderMap, Protocol)> {
        let mut headers = HeaderMap::new();
        let literal = profile
            .headers
            .iter()
            .map(|(name, secret)| (name, secret.clone()));
        let from_env = profile
            .env_headers
            .iter()
            .map(|(name, env)| (name, Secret::Environment { env: env.clone() }));
        for (name, secret) in literal.chain(from_env) {
            let header = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| anyhow::anyhow!("Invalid custom header name"))?;
            ensure!(
                !headers.contains_key(&header),
                "Duplicate custom header (names are case-insensitive)"
            );
            let resolved = secret.resolve().with_context(|| format!("Header {name}"))?;
            let mut value = HeaderValue::from_str(&resolved).map_err(|_| {
                anyhow::anyhow!(
                    "Invalid value for header {name}; expected a single-line HTTP header"
                )
            })?;
            value.set_sensitive(true);
            headers.insert(header, value);
        }
        let protocol = Protocol::connect(profile, &mut headers)?;
        Ok((headers, protocol))
    }

    fn from_profile(profile: &Profile) -> Result<Self> {
        let (headers, protocol) = Self::resolve_auth(profile)?;
        let network = Network::load(&profile.transport)?;
        let client_with = |idle_timeout_secs: u64, request_timeout_secs: u64| {
            let builder = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(profile.connect_timeout_secs))
                .read_timeout(Duration::from_secs(idle_timeout_secs))
                .timeout(Duration::from_secs(request_timeout_secs))
                .redirect(reqwest::redirect::Policy::none());
            // A managed server is on this machine: no proxy, the system's
            // included, stands between.
            let builder = if profile.local_server.is_some() {
                builder.no_proxy()
            } else {
                network.apply(builder)?
            };
            builder.build().map_err(|e| {
                anyhow::anyhow!("Could not build the HTTP client: {}", e.without_url())
            })
        };
        let client = client_with(profile.idle_timeout_secs, profile.request_timeout_secs)?;
        let swap_client = (profile.idle_timeout_secs < SWITCH_READ_TIMEOUT_SECS
            || profile.request_timeout_secs < SWITCH_REQUEST_TIMEOUT_SECS)
            .then(|| {
                client_with(
                    profile.idle_timeout_secs.max(SWITCH_READ_TIMEOUT_SECS),
                    profile
                        .request_timeout_secs
                        .max(SWITCH_REQUEST_TIMEOUT_SECS),
                )
            })
            .transpose()?;
        Ok(Self {
            client,
            swap_client,
            api: profile.api,
            base_url: profile.base_url.clone(),
            headers,
            protocol,
            network,
            connect_timeout_secs: profile.connect_timeout_secs,
            idle_timeout_secs: profile.idle_timeout_secs,
            request_timeout_secs: profile.request_timeout_secs,
            gate_seen: AtomicBool::new(false),
        })
    }

    /// Whether `profile` yields the same transport. Credentials are compared
    /// by their resolved values, held in memory only (the API key, every
    /// custom and env header, and the proxy URL with its password), so a
    /// rotated env var or token file forces a rebuild even though the profile
    /// text is unchanged.
    fn is_compatible_with(&self, profile: &Profile) -> bool {
        let Ok((headers, protocol)) = Self::resolve_auth(profile) else {
            return false;
        };
        self.api == profile.api
            && self.base_url == profile.base_url
            && self.connect_timeout_secs == profile.connect_timeout_secs
            && self.idle_timeout_secs == profile.idle_timeout_secs
            && self.request_timeout_secs == profile.request_timeout_secs
            && self.protocol == protocol
            && self.headers == headers
            && Network::load(&profile.transport).is_ok_and(|network| network == self.network)
    }
}

/// Active loopback binding for a profile backed by a Builder-managed local
/// `llama-server` daemon. `TransportConfig` keeps its immutable HTTP client
/// and timeouts; only the live loopback URL and per-launch bearer token are
/// filled in once the daemon is running.
struct LocalServerBinding {
    profile: Profile,
    /// What the server runs with, whatever a session changes on its profile.
    config: LocalServerConfig,
    live: StdRwLock<Option<LiveLocalTarget>>,
    start_lock: AsyncMutex<()>,
}

#[derive(Clone)]
struct LiveLocalTarget {
    base_url: String,
    auth_header: HeaderValue,
    pid: u32,
    /// Keeps other Builders from replacing the server while it is in use here.
    _lease: Lease,
}

impl LocalServerBinding {
    fn from_profile(profile: &Profile) -> Option<Self> {
        let config = profile.launched_local_server()?;
        Some(Self {
            profile: profile.clone(),
            config,
            live: StdRwLock::new(None),
            start_lock: AsyncMutex::new(()),
        })
    }

    fn live_snapshot(&self) -> Option<LiveLocalTarget> {
        self.live
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_live(&self, target: Option<LiveLocalTarget>) {
        *self.live.write().unwrap_or_else(PoisonError::into_inner) = target;
    }
}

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
    /// Model-keyed, invalidatable server capability cache. Transient errors and
    /// `llama-gate` active-model mismatches are never cached.
    props: AsyncRwLock<Option<CachedProps>>,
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
}

/// What this endpoint knows of the model its host serves.
enum HostModel {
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
    fn needs_swap_for(&self, model: &str) -> bool {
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

/// The server rejected the optional `tool_choice` field; the request is sent
/// again without it.
#[derive(Debug)]
struct ToolChoiceRejected(String);

impl std::fmt::Display for ToolChoiceRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolChoiceRejected {}

/// The server refused the provider state replayed with the history; the
/// request is sent again without it.
#[derive(Debug)]
struct StateRejected(String);

impl std::fmt::Display for StateRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StateRejected {}

/// How one request differs from another: JSON mode, and whether its history
/// carries provider state.
#[derive(Clone, Copy)]
struct Shape {
    json_mode: bool,
    state: StateReplay,
}

/// Whether the history of a request still carries its provider state, so a
/// refusal of it can be answered by sending it again without.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StateReplay {
    Sent,
    Stripped,
}

/// The note a retry ends with after a whole reply that neither answered nor
/// acted. `was` says what the reply was, and `reasoning` is the end of the
/// discarded reasoning, which no other request carries. The note is for this
/// response only and is never saved.
fn carry_on(was: &str, reasoning: &str, tools: bool) -> Message {
    let act = if tools {
        "make the next tool call, or give your answer if the work is done. A tool call written inside the reasoning does not run"
    } else {
        "give your answer"
    };
    let next = if reasoning.is_empty() {
        "Continue now"
    } else {
        "Do not work it out again. Act on what you worked out now"
    };
    let mut text = format!(
        "{RUNTIME_PREFIX}, not a new request] Your last reply was {was}, so it was discarded. {next}: {act}."
    );
    if !reasoning.is_empty() {
        text.push_str("\n\nThe discarded reasoning ended with:\n");
        text.push_str(reasoning);
    }
    Message::text(Role::User, text)
}

/// `messages` with every turn's provider state removed.
fn without_provider_state(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .cloned()
        .map(|mut message| {
            message.provider_state = None;
            message
        })
        .collect()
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
            props: AsyncRwLock::new(None),
            probe_generation: AtomicU64::new(0),
            probe_lock: AsyncMutex::new(()),
            swap_lock: AsyncMutex::new(()),
            suppress_thinking: false,
            tool_choice_declined: AtomicBool::new(false),
            host: StdMutex::new(HostModel::Unmoved),
            state_declined: AtomicBool::new(false),
        })
    }

    /// Override the runtime directory used for managed local `llama-server`
    /// locks, state, and logs (used by CLI `--home` and isolated tests).
    #[must_use]
    pub fn with_local_runtime_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.local_runtime_dir = Some(dir);
        self
    }

    /// Whether this endpoint is backed by a Builder-managed local `llama-server`.
    #[must_use]
    pub fn is_managed_local(&self) -> bool {
        self.local_server.is_some()
    }

    /// Ensure the managed local `llama-server` daemon is running and bound on
    /// this endpoint. Returns `Ok(None)` for remote/external endpoints or when
    /// already bound to a live daemon; returns `Ok(Some(RunningServer))` when
    /// freshly attached or started.
    ///
    /// # Errors
    /// The server cannot start, or a Builder session is using it for another
    /// model ([`LocalServerManager::ensure_running`]).
    pub async fn ensure_local_ready(&self) -> Result<Option<RunningServer>> {
        self.bind_local(async |manager, spec| manager.ensure_running(&spec).await)
            .await
    }

    /// Bind the managed local server only if it is already running: a listing
    /// or a check must not load a model that takes gigabytes and minutes.
    ///
    /// # Errors
    /// This profile's server is not running.
    pub(super) async fn attach_local(&self) -> Result<()> {
        self.bind_local(async |manager, spec| {
            manager.attach(&spec).await.context(
                "This profile's local llama-server is not running. It starts with the next session, or with `builder local start`",
            )
        })
        .await
        .map(drop)
    }

    async fn bind_local(
        &self,
        find: impl AsyncFnOnce(LocalServerManager, LaunchSpec) -> Result<RunningServer>,
    ) -> Result<Option<RunningServer>> {
        let Some(binding) = &self.local_server else {
            return Ok(None);
        };
        let bound = || {
            binding
                .live_snapshot()
                .is_some_and(|live| local_server::process_alive(live.pid))
        };
        if bound() {
            return Ok(None);
        }
        let _guard = binding.start_lock.lock().await;
        if bound() {
            return Ok(None);
        }
        let manager = match &self.local_runtime_dir {
            Some(dir) => LocalServerManager::new(dir.clone()),
            None => LocalServerManager::for_default_home()?,
        };
        let spec = LaunchSpec::from_profile(&binding.profile, Some(manager.runtime_dir()))?;
        let running = find(manager, spec).await?;
        let mut auth_header = HeaderValue::from_str(&format!("Bearer {}", running.api_token))
            .context("Invalid local server bearer token header")?;
        auth_header.set_sensitive(true);
        binding.set_live(Some(LiveLocalTarget {
            base_url: running.endpoint.clone(),
            auth_header,
            pid: running.pid,
            _lease: running.lease.clone(),
        }));
        self.invalidate_props().await;
        Ok(Some(running))
    }

    /// Refuse a request for a model the managed local server does not run: it
    /// would answer with its own, under the other one's name.
    fn check_served(&self, model: &str) -> Result<()> {
        match &self.local_server {
            Some(binding) => binding.profile.check_served(model),
            None => Ok(()),
        }
    }

    fn invalidate_local_live(&self) {
        if let Some(binding) = &self.local_server {
            binding.set_live(None);
        }
    }

    pub(super) fn effective_base_url_str(&self) -> String {
        match &self.local_server {
            Some(binding) => binding
                .live_snapshot()
                .map_or_else(|| NO_LOCAL_SERVER.to_owned(), |live| live.base_url),
            None => self.transport.base_url.clone(),
        }
    }

    pub(super) fn effective_endpoint(&self, suffix: &str) -> String {
        format!(
            "{}/{}",
            self.effective_base_url_str().trim_end_matches('/'),
            suffix
        )
    }

    pub(super) fn effective_base_url(&self) -> Result<reqwest::Url> {
        let base = self.effective_base_url_str();
        reqwest::Url::parse(base.trim_end_matches('/')).context("Invalid profile base_url")
    }

    pub(super) fn effective_root_url(&self) -> Result<reqwest::Url> {
        let base = self.effective_base_url_str();
        let trimmed = base.trim_end_matches('/');
        let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
        reqwest::Url::parse(root).context("Invalid profile base_url")
    }

    pub(super) fn effective_headers(&self) -> HeaderMap {
        let mut headers = self.transport.headers.clone();
        if let Some(live) = self
            .local_server
            .as_ref()
            .and_then(LocalServerBinding::live_snapshot)
        {
            headers.insert(reqwest::header::AUTHORIZATION, live.auth_header);
        }
        headers
    }

    /// Snapshot of the current request-scoped runtime configuration.
    pub fn runtime(&self) -> SessionRuntimeConfig {
        self.runtime
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn host_lock(&self) -> StdMutexGuard<'_, HostModel> {
        self.host.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `profile` can reuse this endpoint's existing HTTP transport
    /// (`reqwest::Client`, URL, auth, and timeouts) without rebuilding it.
    pub fn can_reuse_transport(&self, profile: &Profile) -> bool {
        let same_local = self.local_server.as_ref().map(|binding| &binding.config)
            == profile.launched_local_server().as_ref();
        same_local && self.transport.is_compatible_with(profile)
    }

    /// Update request-scoped runtime configuration in place without rebuilding
    /// `reqwest::Client`. Note: capability cache is keyed by `model`, so a model
    /// change automatically triggers a fresh probe on the next capacity check.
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
        if !reused || !prev_model.eq_ignore_ascii_case(&profile.model) {
            self.invalidate_props().await;
            *self.tool_choice_declined.get_mut() = false;
            *self.state_declined.get_mut() = false;
        }
        Ok(reused)
    }

    fn append_segments(mut url: reqwest::Url, segments: &[&str]) -> Result<reqwest::Url> {
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("Profile base_url cannot contain path segments"))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    pub(crate) async fn read_bounded_bytes(
        response: reqwest::Response,
        max_bytes: usize,
        limit_label: &str,
    ) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| anyhow::anyhow!("Response stream failed"))?;
            ensure!(
                bytes.len().saturating_add(chunk.len()) <= max_bytes,
                "{limit_label}"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn read_bounded_json(response: reqwest::Response, max_bytes: usize) -> Result<Value> {
        let bytes =
            Self::read_bounded_bytes(response, max_bytes, "Response exceeds size limit").await?;
        serde_json::from_slice(&bytes).context("Invalid response JSON")
    }

    fn request(&self, method: reqwest::Method, suffix: &str) -> reqwest::RequestBuilder {
        self.transport
            .client
            .request(method, self.effective_endpoint(suffix))
            .headers(self.effective_headers())
    }

    /// A bounded, read-only embedding request. Never logs response bodies or credentials.
    pub async fn embed(&self, input: &str) -> Result<Vec<f32>> {
        ensure!(
            self.transport.protocol.has_server_extensions(),
            "This profile's API has no embeddings endpoint; use a local or OpenAI-compatible embedding profile"
        );
        ensure!(
            !input.is_empty() && input.len() <= 8192,
            "Embedding input must be 1–8192 bytes"
        );
        self.ensure_local_ready().await?;
        let model = self.runtime().model;
        let response = self
            .request(reqwest::Method::POST, "embeddings")
            .timeout(Duration::from_secs(8))
            .json(&json!({"model": model, "input": input, "encoding_format": "float"}))
            .send()
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Embedding transport: {}",
                    describe_transport_error(
                        e,
                        &self.effective_base_url_str(),
                        self.is_managed_local(),
                    )
                )
            })?;
        ensure!(
            response.status().is_success(),
            "Embedding endpoint returned HTTP {}",
            response.status()
        );
        let bytes =
            Self::read_bounded_bytes(response, 512 * 1024, "Embedding response exceeds 512 KiB")
                .await?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid embedding response JSON"))?;
        let data = value["data"].as_array().context("Missing embedding data")?;
        ensure!(
            data.len() == 1 && data[0]["index"] == 0,
            "Expected exactly one indexed embedding"
        );
        let values = data[0]["embedding"]
            .as_array()
            .context("Embedding must be float values")?;
        let vector = values
            .iter()
            .map(|v| {
                v.as_f64()
                    .map(|f| f as f32)
                    .context("Invalid embedding value")
            })
            .collect::<Result<Vec<_>>>()?;
        builder_core::domain::memory::validate_vector(&vector)?;
        Ok(vector)
    }

    async fn attempt(
        &self,
        path: &str,
        body: &Value,
        stream: bool,
        runtime: &SessionRuntimeConfig,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Reply, Failure> {
        if let Err(error) = self.ensure_local_ready().await {
            return Err(Failure::permanent(format!("{error:#}")));
        }
        let response = self
            .request(reqwest::Method::POST, path)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                let reason = describe_transport_error(
                    e,
                    &self.effective_base_url_str(),
                    self.is_managed_local(),
                );
                if self.is_managed_local() {
                    self.invalidate_local_live();
                }
                Failure::transient(reason)
            })?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|s| s.to_str().ok())
                .and_then(parse_retry_after);
            let detail =
                Self::read_bounded_bytes(response, ERROR_BODY_LIMIT, "error body too large")
                    .await
                    .ok()
                    .and_then(|bytes| extract_http_error_detail(&bytes));
            return Err(Failure::status(status, retry_after, detail));
        }
        emit(Event::Activity(crate::Activity::Connected));
        self.transport
            .protocol
            .decode(response, stream, runtime, emit)
            .await
    }

    /// Send a request, and when the server rejects the optional `tool_choice`
    /// field (400 or 422 naming it), send it again without the field and stop
    /// sending it to this server. The field only asks the model not to call
    /// tools; a server that cannot take it must not lose the whole response,
    /// and a session must not wedge on the same rejection at every retry.
    ///
    /// The second request has a different body, so it is a request of its own,
    /// not another attempt at the first: it announces its own prompt size and
    /// starts again at attempt 1 with the profile's whole attempt budget.
    async fn respond(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        json_mode: bool,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Reply> {
        self.check_served(&runtime.model)?;
        // A swap that never finished or was never swapped back (a cancelled
        // subagent's) may have left the host on another model. Asking for this
        // request's model is a no-op when it is already loaded.
        if self.host_lock().needs_swap_for(&runtime.model) {
            Provider::switch_model(self, &runtime.model)
                .await
                .with_context(|| {
                    format!(
                        "Could not confirm the host is serving model '{}' after an interrupted model swap",
                        runtime.model
                    )
                })?;
        }
        let mut runtime = runtime.clone();
        if self.tool_choice_declined.load(Ordering::Relaxed) {
            runtime.tool_choice = ToolChoice::Auto;
        }
        // The history without the provider state it carries, for a server that
        // has refused it. Built only then.
        let mut stripped: Option<Vec<Message>> = None;
        if self.state_declined.load(Ordering::Relaxed) {
            stripped = Some(without_provider_state(messages));
        }
        loop {
            let history = stripped.as_deref().unwrap_or(messages);
            match self
                .respond_once(
                    &runtime,
                    history,
                    tools,
                    max_output_tokens,
                    Shape {
                        json_mode,
                        state: if stripped.is_none() {
                            StateReplay::Sent
                        } else {
                            StateReplay::Stripped
                        },
                    },
                    emit,
                )
                .await
            {
                Err(error) if stripped.is_none() && error.is::<StateRejected>() => {
                    // The signature or encrypted item was refused: the model or
                    // key changed since it was made, or the history was edited.
                    // It is only an aid to the next request, so send the
                    // history without it, once, and keep doing so.
                    self.state_declined.store(true, Ordering::Relaxed);
                    stripped = Some(without_provider_state(messages));
                    emit(Event::Retry {
                        delay_ms: 0,
                        reason: "The server refused the saved reasoning state; sending the history without it"
                            .into(),
                    });
                }
                Err(error)
                    if runtime.tool_choice == ToolChoice::None
                        && error.is::<ToolChoiceRejected>() =>
                {
                    self.tool_choice_declined.store(true, Ordering::Relaxed);
                    runtime.tool_choice = ToolChoice::Auto;
                }
                result => return result,
            }
        }
    }

    async fn respond_once(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        shape: Shape,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Reply> {
        let Shape { json_mode, state } = shape;
        let mut options = Options {
            max_output_tokens,
            json_mode,
            suppress_thinking: self.suppress_thinking,
            // Probe only when it can change the request: llama.cpp is told to
            // think no more through its chat template, and a stream is asked
            // to report prompt processing.
            llama_cpp: (runtime.stream
                || self.suppress_thinking
                || runtime.reasoning_effort == Some(ReasoningEffort::None))
                && self.props_for_model(&runtime.model).await.is_some(),
        };
        let mut request = self
            .transport
            .protocol
            .encode(runtime, messages, tools, &options)?;
        let path = self.transport.protocol.generate_path(runtime)?;
        emit(Event::Prompt {
            bytes: request.prompt_bytes,
        });
        // Every attempt sends the same body, except after a whole reply that
        // neither answered nor acted. Partial output never enters the durable
        // conversation and can never dispatch a tool.
        let can_call_tools =
            runtime.tools && !tools.is_empty() && runtime.tool_choice != ToolChoice::None;
        let mut last_reasoning = String::new();
        let mut questioned = false;
        let max_attempts = runtime.max_attempts.clamp(1, 20);
        for number in 1..=max_attempts {
            emit(Event::Attempt {
                number,
                maximum: max_attempts,
            });
            let mut outcome = self
                .attempt(&path, &request.body, runtime.stream, runtime, emit)
                .await;
            // Asked about once: a model that says the same again means it, as
            // when the user wants exactly that JSON.
            if !questioned
                && number < max_attempts
                && can_call_tools
                && !json_mode
                && let Ok(reply) = &outcome
                && let Some(failure) = Failure::error_as_answer(&reply.message)
            {
                questioned = true;
                outcome = Err(failure);
            }
            match outcome {
                Ok(reply) => return Ok(reply),
                Err(failure) => {
                    // A refusal of images does not wait out a backoff: the
                    // agent drops the images and asks again.
                    let images = messages.iter().any(|m| !m.images.is_empty());
                    if !failure.retries(images) || number == max_attempts {
                        if failure.output_limit {
                            return Err(OutputLimit.into());
                        }
                        if runtime.tool_choice == ToolChoice::None
                            && failure.rejects_field("tool_choice")
                        {
                            return Err(ToolChoiceRejected(failure.reason).into());
                        }
                        if images && failure.rejects_images() {
                            return Err(crate::ImagesRejected(failure.reason).into());
                        }
                        if state == StateReplay::Sent
                            && failure.rejects_provider_state()
                            && messages.iter().any(|m| m.provider_state.is_some())
                        {
                            return Err(StateRejected(failure.reason).into());
                        }
                        let message = format!(
                            "{} (attempt {number}/{max_attempts}). Conversation saved; resume to retry.",
                            failure.reason
                        );
                        return Err(if failure.retry {
                            TransientFailure(message).into()
                        } else {
                            anyhow::anyhow!(message)
                        });
                    }
                    let ceiling = 500u64.saturating_mul(1u64 << (number - 1)).min(30_000);
                    let jitter = rand::random_range(ceiling / 2..=ceiling);
                    let delay_ms = failure
                        .retry_after
                        .map(|seconds| retry_after_delay_ms(seconds, 300))
                        .unwrap_or(jitter);
                    let mut reason = failure.reason;
                    if let Some(reply) = failure.unusable {
                        // Asked again unchanged, a local model thinks for
                        // minutes and stops the same way. Tell it to act on
                        // what it worked out, and turn thinking off for the
                        // rest of this response where the server has a switch.
                        if !reply.reasoning.is_empty() {
                            last_reasoning = reply.reasoning;
                        }
                        reason.truncate(reason.trim_end_matches('.').len());
                        reason.push_str(". Asking it to carry on from there");
                        options.suppress_thinking = true;
                        options.llama_cpp = options.llama_cpp
                            || self.is_managed_local()
                            || self.props_for_model(&runtime.model).await.is_some();
                        let mut nudged = messages.to_vec();
                        nudged.push(carry_on(&reply.was, &last_reasoning, can_call_tools));
                        request = self
                            .transport
                            .protocol
                            .encode(runtime, &nudged, tools, &options)?;
                        emit(Event::Prompt {
                            bytes: request.prompt_bytes,
                        });
                    }
                    emit(Event::Retry { delay_ms, reason });
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
        unreachable!("profile validates a nonzero attempt count")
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

    /// Execute a completion and return both the validated [`Message`] and
    /// optional server [`builder_core::domain::protocol::Usage`] / timings.
    pub async fn complete_reply(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Reply> {
        self.respond(runtime, messages, tools, max_output_tokens, false, emit)
            .await
    }
}

impl Provider for Endpoint {
    fn sync_runtime(&self, runtime: &SessionRuntimeConfig) {
        self.update_runtime(runtime.clone());
    }

    async fn switch_model(&self, model: &str) -> Result<bool> {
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

    async fn switch_profile(&mut self, profile: &Profile) -> Result<()> {
        self.reconfigure_in_place(profile).await?;
        Ok(())
    }

    async fn parallel_capacity(&self) -> Option<usize> {
        self.props().await.and_then(|props| props.slots)
    }

    fn background_provider(
        &self,
        profile: &Profile,
    ) -> Result<Option<Box<dyn crate::DynProvider + Send + Sync>>> {
        let mut endpoint = Endpoint::new(profile.clone())?;
        if let Some(dir) = &self.local_runtime_dir {
            endpoint = endpoint.with_local_runtime_dir(dir.clone());
        }
        Ok(Some(Box::new(endpoint)))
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
    use std::path::Path;

    #[test]
    fn a_leading_tilde_is_the_home_directory_and_nothing_else_is_rewritten() {
        let home = Path::new("/home/me");
        assert_eq!(
            expand_home("~/certs/corp.pem", Some(home)),
            Path::new("/home/me/certs/corp.pem")
        );
        for path in ["/etc/ssl/corp.pem", "certs/corp.pem", "~corp.pem", "a/~/b"] {
            assert_eq!(expand_home(path, Some(home)), Path::new(path), "{path}");
        }
        // No home to expand to: the path stays as written and fails to open.
        assert_eq!(expand_home("~/a.pem", None), Path::new("~/a.pem"));
    }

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
    async fn respond_once_clamps_zero_and_oversized_max_attempts_without_panicking() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let endpoint = Endpoint::new(Profile {
            base_url: format!("http://{addr}/v1"),
            ..Profile::default()
        })
        .unwrap();
        let mut runtime = endpoint.runtime();
        runtime.max_attempts = 0;
        let mut attempts = 0u32;
        let err = endpoint
            .complete_reply(
                &runtime,
                &[Message::text(Role::User, "hi")],
                &[],
                64,
                &mut |event| {
                    if let Event::Attempt { maximum, .. } = event {
                        attempts = maximum;
                    }
                },
            )
            .await
            .unwrap_err();
        assert_eq!(attempts, 1, "{err:#}");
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
}
