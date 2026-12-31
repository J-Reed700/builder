//! Strict SSRF validation and DNS-pinned HTTP client construction for outbound
//! web requests.
//!
//! Every target URL (and every redirect hop) must use `http` or `https`, carry
//! no embedded credentials, avoid internal/metadata hostnames, and resolve
//! exclusively to globally routable public IP addresses. Resolved socket
//! addresses are pinned into the `reqwest::Client` so a DNS rebinding reply
//! between validation and TCP connect can never reach an internal host.

pub use crate::security::net::{is_blocked_ip, is_blocked_ipv4, is_blocked_ipv6};
use anyhow::{Context, Result, bail, ensure};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};
use url::{Host, Url};

/// Maximum URL length accepted by `web_fetch` and `web_search`.
pub const MAX_URL_BYTES: usize = 2048;
/// Maximum HTTP redirect hops followed per fetch.
pub const MAX_REDIRECTS: usize = 5;
/// Timeout for DNS resolution before failing closed.
const DNS_TIMEOUT: Duration = Duration::from_secs(5);
/// TCP + TLS connect timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Explicit User-Agent sent by built-in web tools.
pub(crate) const USER_AGENT: &str = "Buildog/0.1 (+https://github.com/J-Reed700/buildog)";

/// Controls whether loopback addresses are permitted (test-only for local mock
/// HTTP servers). Production code always uses [`SsrfPolicy::Strict`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SsrfPolicy {
    Strict,
    #[cfg(test)]
    AllowLoopbackForTest,
}

/// Validate that `raw` is a safe public `http://` or `https://` URL before any
/// network I/O occurs.
pub fn parse_and_validate_url(raw: &str) -> Result<Url> {
    parse_and_validate_url_with_policy(raw, SsrfPolicy::Strict)
}

pub(crate) fn parse_and_validate_url_with_policy(raw: &str, policy: SsrfPolicy) -> Result<Url> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "URL must not be empty");
    ensure!(
        trimmed.len() <= MAX_URL_BYTES,
        "URL exceeds maximum length of {MAX_URL_BYTES} bytes"
    );
    ensure!(
        !trimmed.chars().any(char::is_control),
        "URL must not contain control characters"
    );

    let url = Url::parse(trimmed).with_context(|| format!("Invalid URL: {trimmed}"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => bail!("Unsupported URL scheme `{other}`; only http and https are allowed"),
    }
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "URLs with embedded credentials (user:pass@host) are not allowed"
    );

    let host = url.host().context("URL must contain a host")?;
    match host {
        Host::Ipv4(ip) => {
            if is_blocked_ipv4_with_policy(ip, policy) {
                bail!("Blocked SSRF target IPv4 address: {ip}");
            }
        }
        Host::Ipv6(ip) => {
            if is_blocked_ipv6_with_policy(ip, policy) {
                bail!("Blocked SSRF target IPv6 address: {ip}");
            }
        }
        Host::Domain(domain) => {
            ensure!(
                !is_blocked_hostname_with_policy(domain, policy),
                "Blocked SSRF target hostname: {domain}"
            );
        }
    }

    Ok(url)
}

pub(crate) fn is_blocked_ip_with_policy(ip: IpAddr, policy: SsrfPolicy) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4_with_policy(v4, policy),
        IpAddr::V6(v6) => is_blocked_ipv6_with_policy(v6, policy),
    }
}

fn is_blocked_ipv4_with_policy(ip: Ipv4Addr, policy: SsrfPolicy) -> bool {
    #[cfg(test)]
    if policy == SsrfPolicy::AllowLoopbackForTest && ip.is_loopback() {
        return false;
    }
    let _ = policy;
    is_blocked_ipv4(ip)
}

fn is_blocked_ipv6_with_policy(ip: Ipv6Addr, policy: SsrfPolicy) -> bool {
    #[cfg(test)]
    if policy == SsrfPolicy::AllowLoopbackForTest && ip.is_loopback() {
        return false;
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4_with_policy(v4, policy);
    }
    let _ = policy;
    is_blocked_ipv6(ip)
}

/// Returns `true` if `host` is a forbidden internal/local/metadata hostname.
pub fn is_blocked_hostname(host: &str) -> bool {
    is_blocked_hostname_with_policy(host, SsrfPolicy::Strict)
}

fn is_blocked_hostname_with_policy(host: &str, policy: SsrfPolicy) -> bool {
    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() {
        return true;
    }
    #[cfg(test)]
    if policy == SsrfPolicy::AllowLoopbackForTest && normalized == "localhost" {
        return false;
    }
    let _ = policy;

    if matches!(
        normalized.as_str(),
        "localhost"
            | "ip6-localhost"
            | "ip6-loopback"
            | "metadata"
            | "metadata.goog"
            | "metadata.google.internal"
            | "instance-data"
    ) {
        return true;
    }
    for suffix in [
        ".localhost",
        ".local",
        ".localdomain",
        ".internal",
        ".home.arpa",
        ".corp",
        ".lan",
        ".home",
        ".intranet",
    ] {
        if normalized.ends_with(suffix) {
            return true;
        }
    }
    // Reject single-label hostnames (no dot), which only ever resolve on local
    // search domains or `/etc/hosts` (e.g. `redis`, `postgres`, `metadata`).
    !normalized.contains('.')
}

/// Resolve `url`'s host via DNS, validate every resolved IP against `policy`,
/// and build a single-hop `reqwest::Client` pinned to those validated socket
/// addresses with automatic redirects and ambient proxies disabled.
pub(crate) async fn build_pinned_client(
    url: &Url,
    timeout: Duration,
    policy: SsrfPolicy,
) -> Result<reqwest::Client> {
    let port = url
        .port_or_known_default()
        .context("URL has no known port for scheme")?;
    let host = url.host().context("URL must have a host")?;

    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .user_agent(USER_AGENT);

    match host {
        Host::Ipv4(ip) => {
            ensure!(
                !is_blocked_ipv4_with_policy(ip, policy),
                "Blocked SSRF target IPv4 address: {ip}"
            );
        }
        Host::Ipv6(ip) => {
            ensure!(
                !is_blocked_ipv6_with_policy(ip, policy),
                "Blocked SSRF target IPv6 address: {ip}"
            );
        }
        Host::Domain(domain) => {
            ensure!(
                !is_blocked_hostname_with_policy(domain, policy),
                "Blocked SSRF target hostname: {domain}"
            );
            let addrs: Vec<SocketAddr> =
                tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((domain, port)))
                    .await
                    .with_context(|| format!("DNS lookup timed out for `{domain}`"))?
                    .with_context(|| format!("DNS lookup failed for `{domain}`"))?
                    .collect();
            ensure!(
                !addrs.is_empty(),
                "DNS lookup returned no addresses for `{domain}`"
            );
            for addr in &addrs {
                if is_blocked_ip_with_policy(addr.ip(), policy) {
                    bail!(
                        "Blocked SSRF target `{domain}`: resolved to non-public address {}",
                        addr.ip()
                    );
                }
            }
            builder = builder.resolve_to_addrs(domain, &addrs);
        }
    }

    builder.build().context("Failed to construct HTTP client")
}
