//! HTTP transport configuration: resolved credentials, proxy/CA TLS settings,
//! client builders, and bounded response readers.

use crate::endpoint::gate::{SWITCH_READ_TIMEOUT_SECS, SWITCH_REQUEST_TIMEOUT_SECS};
use crate::protocol::Protocol;
use anyhow::{Context, Result, ensure};
use builder_config::{Api, Profile, Secret, TransportOptions};
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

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
pub(super) struct TransportConfig {
    pub(super) client: reqwest::Client,
    /// The client for a model swap, which loads a model and outlasts the
    /// timeouts of an ordinary request. `None` when `client`'s are long enough.
    pub(super) swap_client: Option<reqwest::Client>,
    pub(super) api: Api,
    pub(super) base_url: String,
    pub(super) headers: HeaderMap,
    pub(super) protocol: Protocol,
    network: Network,
    connect_timeout_secs: u64,
    idle_timeout_secs: u64,
    request_timeout_secs: u64,
    /// A `llama-gate` has answered `/gate/status` on this transport. Until it
    /// has, a probe that fails transiently does not show a gate exists.
    pub(super) gate_seen: AtomicBool,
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

    pub(super) fn from_profile(profile: &Profile) -> Result<Self> {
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
    pub(super) fn is_compatible_with(&self, profile: &Profile) -> bool {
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

pub(super) fn append_segments(mut url: reqwest::Url, segments: &[&str]) -> Result<reqwest::Url> {
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("Profile base_url cannot contain path segments"))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

pub(super) async fn read_bounded_bytes(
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

pub(super) async fn read_bounded_json(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Value> {
    let bytes = read_bounded_bytes(response, max_bytes, "Response exceeds size limit").await?;
    serde_json::from_slice(&bytes).context("Invalid response JSON")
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
}
