//! Strict SSRF validation and DNS-pinned HTTP client construction for outbound
//! web requests.
//!
//! Every target URL (and every redirect hop) must use `http` or `https`, carry
//! no embedded credentials, avoid internal/metadata hostnames, and resolve
//! exclusively to globally routable public IP addresses. Resolved socket
//! addresses are pinned into the `reqwest::Client` so a DNS rebinding reply
//! between validation and TCP connect can never reach an internal host.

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
pub(crate) const USER_AGENT: &str = "Builder/0.1 (+https://github.com/J-Reed700/builder)";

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

/// Returns `true` if `ip` is loopback, private, link-local, metadata,
/// multicast, CGNAT, documentation, or otherwise non-globally-routable.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    is_blocked_ip_with_policy(ip, SsrfPolicy::Strict)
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

pub fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // 0.0.0.0/8 ("this network")
        || o[0] == 0
        // 100.64.0.0/10 (RFC 6598 CGNAT / shared address space & cloud metadata 100.100.100.200)
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // 192.0.0.0/24 (IETF protocol assignments)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        // 198.18.0.0/15 (benchmarking)
        || (o[0] == 198 && (o[1] & 0b1111_1110) == 18)
        // 240.0.0.0/4 (reserved for future use)
        || o[0] >= 240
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

pub fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    let seg = ip.segments();
    // Unique Local Addresses: fc00::/7
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Link-Local Addresses: fe80::/10
    if (seg[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // Deprecated Site-Local: fec0::/10
    if (seg[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // Documentation: 2001:db8::/32
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return true;
    }
    // Discard-only: 100::/64
    if seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 {
        return true;
    }
    // IPv4-compatible (deprecated ::a.b.c.d)
    if seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
        let v4 = Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32));
        return is_blocked_ipv4(v4);
    }
    // Well-known NAT64 prefix: 64:ff9b::/96 -> inspect embedded IPv4
    if seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0
    {
        let v4 = Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32));
        return is_blocked_ipv4(v4);
    }
    // Local-use NAT64 prefix: 64:ff9b:1::/48
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001 {
        return true;
    }
    // 6to4 prefix: 2002::/16 -> inspect embedded IPv4
    if seg[0] == 0x2002 {
        let v4 = Ipv4Addr::from(((seg[1] as u32) << 16) | (seg[2] as u32));
        return is_blocked_ipv4(v4);
    }
    // Teredo tunneling: 2001:0000::/32 (can tunnel private IPv4)
    if seg[0] == 0x2001 && seg[1] == 0x0000 {
        return true;
    }
    false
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
    if !normalized.contains('.') {
        return true;
    }
    false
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
