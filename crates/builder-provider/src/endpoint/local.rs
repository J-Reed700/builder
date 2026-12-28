//! Managed local `llama-server` daemon binding and effective endpoint URL /
//! header resolution.

use super::Endpoint;
use crate::local_server::{self, LaunchSpec, Lease, LocalServerManager, RunningServer};
use anyhow::{Context, Result};
use builder_config::{LocalServerConfig, Profile};
use reqwest::header::{HeaderMap, HeaderValue};
use std::sync::{PoisonError, RwLock as StdRwLock};
use tokio::sync::Mutex as AsyncMutex;

/// Where a request to a managed local server goes while none is bound: nobody
/// listens there, so it fails and the next attempt starts the server. Never the
/// profile's own `base_url`, which may still name a remote server.
const NO_LOCAL_SERVER: &str = "http://127.0.0.1:1/v1";

/// Active loopback binding for a profile backed by a Builder-managed local
/// `llama-server` daemon. `TransportConfig` keeps its immutable HTTP client
/// and timeouts; only the live loopback URL and per-launch bearer token are
/// filled in once the daemon is running.
pub(super) struct LocalServerBinding {
    pub(super) profile: Profile,
    /// What the server runs with, whatever a session changes on its profile.
    pub(super) config: LocalServerConfig,
    live: StdRwLock<Option<LiveLocalTarget>>,
    start_lock: AsyncMutex<()>,
}

#[derive(Clone)]
pub(super) struct LiveLocalTarget {
    pub(super) base_url: String,
    pub(super) auth_header: HeaderValue,
    pub(super) pid: u32,
    /// Keeps other Builders from replacing the server while it is in use here.
    _lease: Lease,
}

impl LocalServerBinding {
    pub(super) fn from_profile(profile: &Profile) -> Option<Self> {
        let config = profile.launched_local_server()?;
        Some(Self {
            profile: profile.clone(),
            config,
            live: StdRwLock::new(None),
            start_lock: AsyncMutex::new(()),
        })
    }

    pub(super) fn live_snapshot(&self) -> Option<LiveLocalTarget> {
        self.live
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn set_live(&self, target: Option<LiveLocalTarget>) {
        *self.live.write().unwrap_or_else(PoisonError::into_inner) = target;
    }
}

impl Endpoint {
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
    pub(super) fn check_served(&self, model: &str) -> Result<()> {
        match &self.local_server {
            Some(binding) => binding.profile.check_served(model),
            None => Ok(()),
        }
    }

    pub(super) fn invalidate_local_live(&self) {
        if let Some(binding) = &self.local_server {
            binding.set_live(None);
        }
    }

    pub(crate) fn effective_base_url_str(&self) -> String {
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
}
