//! HTTP transport configuration: resolved credentials, proxy/CA TLS settings,
//! client builders, and bounded response readers.

use crate::endpoint::failure::TimedOut;
use crate::endpoint::gate::{SWITCH_READ_TIMEOUT_SECS, SWITCH_REQUEST_TIMEOUT_SECS};
use crate::protocol::Protocol;
use anyhow::{Context, Result, ensure};
use builder_config::{Api, Profile, Secret, TransportOptions};
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// The longest a retry waits to connect, unless the profile waits longer.
const LONGEST_CONNECT_SECS: u64 = 60;
/// The longest a retry waits for a whole reply, unless twice the profile's own
/// limit is longer.
const LONGEST_REPLY_SECS: u64 = 3600;

/// How long one attempt may take, in seconds. A client is built with them, so
/// an attempt with others needs a client of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Deadlines {
    pub(super) connect: u64,
    /// The longest silence, before the reply and within it.
    pub(super) idle: u64,
    /// The whole attempt.
    pub(super) total: u64,
}

impl Deadlines {
    fn of(profile: &Profile) -> Self {
        Self {
            connect: profile.connect_timeout_secs,
            idle: profile.idle_timeout_secs,
            total: profile.request_timeout_secs,
        }
    }

    /// The deadlines for the attempt after one that ran out of these, twice as
    /// long, where `profile` holds the first attempt's. Connecting stops
    /// growing at a cap and is still worth another try: the request never
    /// reached the server, which may come back. `None` when a reply has been
    /// given all the time it gets, since the same wait would end the same way.
    pub(super) fn after(self, timed_out: TimedOut, profile: Self) -> Option<Self> {
        match timed_out {
            TimedOut::Connecting => Some(Self {
                connect: self
                    .connect
                    .saturating_mul(2)
                    .min(LONGEST_CONNECT_SECS.max(profile.connect)),
                ..self
            }),
            TimedOut::Replying => {
                let total = self.total.saturating_mul(2);
                (total <= LONGEST_REPLY_SECS.max(profile.total.saturating_mul(2))).then(|| Self {
                    idle: self.idle.saturating_mul(2),
                    total,
                    ..self
                })
            }
        }
    }

    /// What ran out in an attempt that took `elapsed`. `None` when that is less
    /// than the deadline: the system's own network timeout ended it.
    pub(super) fn ran_out(self, timed_out: TimedOut, elapsed: Duration) -> Option<String> {
        let reached = |secs| elapsed >= Duration::from_secs(secs);
        match timed_out {
            TimedOut::Connecting => reached(self.connect).then(|| {
                format!(
                    "Connection timed out: the server did not answer within {}s",
                    self.connect
                )
            }),
            TimedOut::Replying if reached(self.total) => Some(format!(
                "Timed out: the reply was not complete after {}s",
                self.total
            )),
            TimedOut::Replying => reached(self.idle)
                .then(|| format!("Timed out: the server sent nothing for {}s", self.idle)),
        }
    }
}

/// A profile's proxy and extra root certificate, as the client was built from
/// them: the certificate's bytes, not just its path, so a replaced file forces
/// a rebuild.
#[derive(Debug, PartialEq, Eq)]
struct Network {
    options: TransportOptions,
    ca_pem: Option<Vec<u8>>,
}

/// An HTTP client for `profile`'s server, reached over `network`, or directly
/// when `direct`: a managed server is on this machine, so no proxy, the
/// system's included, stands between.
fn build_client(network: &Network, direct: bool, deadlines: Deadlines) -> Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(deadlines.connect))
        .read_timeout(Duration::from_secs(deadlines.idle))
        .timeout(Duration::from_secs(deadlines.total))
        .redirect(reqwest::redirect::Policy::none());
    let builder = if direct {
        builder.no_proxy()
    } else {
        network.apply(builder)?
    };
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("Could not build the HTTP client: {}", e.without_url()))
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
    direct: bool,
    /// The profile's, which `client` was built with.
    pub(super) deadlines: Deadlines,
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
        let direct = profile.local_server.is_some();
        let deadlines = Deadlines::of(profile);
        let client = build_client(&network, direct, deadlines)?;
        let swap = Deadlines {
            idle: deadlines.idle.max(SWITCH_READ_TIMEOUT_SECS),
            total: deadlines.total.max(SWITCH_REQUEST_TIMEOUT_SECS),
            ..deadlines
        };
        let swap_client = (swap != deadlines)
            .then(|| build_client(&network, direct, swap))
            .transpose()?;
        Ok(Self {
            client,
            swap_client,
            api: profile.api,
            base_url: profile.base_url.clone(),
            headers,
            protocol,
            network,
            direct,
            deadlines,
            gate_seen: AtomicBool::new(false),
        })
    }

    /// A client like [`Self::client`] with other deadlines, for a retry.
    pub(super) fn client_with(&self, deadlines: Deadlines) -> Result<reqwest::Client> {
        build_client(&self.network, self.direct, deadlines)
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
            && self.deadlines == Deadlines::of(profile)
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

    fn deadlines(connect: u64, idle: u64, total: u64) -> Deadlines {
        Deadlines {
            connect,
            idle,
            total,
        }
    }

    #[test]
    fn each_connection_that_timed_out_is_given_longer_up_to_a_minute() {
        for (first, expected) in [(10, [20, 40, 60, 60]), (90, [90, 90, 90, 90])] {
            let profile = deadlines(first, 300, 900);
            let mut now = profile;
            for connect in expected {
                now = now.after(TimedOut::Connecting, profile).unwrap();
                assert_eq!(now, deadlines(connect, 300, 900));
            }
        }
    }

    #[test]
    fn a_reply_that_timed_out_is_given_longer_until_it_has_had_enough() {
        for (profile, expected) in [
            (
                deadlines(10, 300, 900),
                vec![deadlines(10, 600, 1800), deadlines(10, 1200, 3600)],
            ),
            // Already long: twice as long, once.
            (deadlines(10, 1800, 7200), vec![deadlines(10, 3600, 14_400)]),
        ] {
            let grown: Vec<_> =
                std::iter::successors(Some(profile), |now| now.after(TimedOut::Replying, profile))
                    .skip(1)
                    .collect();
            assert_eq!(grown, expected);
        }
    }

    #[test]
    fn the_deadline_that_ran_out_is_named() {
        let limits = deadlines(10, 300, 900);
        let after = |timed_out, secs| limits.ran_out(timed_out, Duration::from_secs(secs));
        for (timed_out, secs, expected) in [
            (TimedOut::Connecting, 10, "did not answer within 10s"),
            (TimedOut::Replying, 420, "sent nothing for 300s"),
            (TimedOut::Replying, 900, "not complete after 900s"),
        ] {
            let reason = after(timed_out, secs).unwrap();
            assert!(reason.contains(expected), "{reason}");
        }
        // The system gave up first: none of these limits is to blame.
        assert_eq!(after(TimedOut::Connecting, 3), None);
        assert_eq!(after(TimedOut::Replying, 75), None);
    }
}
