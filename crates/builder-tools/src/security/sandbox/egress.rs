//! Lightweight local HTTP/HTTPS CONNECT egress proxy bound to `127.0.0.1:0`
//! with a per-run authentication token, strict domain allowlisting, and
//! DNS/IP anti-SSRF verification before every outbound connection.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use builder_config::SandboxConfig;
use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
};

/// Maximum HTTP proxy request header block size accepted from a sandboxed child.
const MAX_REQUEST_HEADER_BYTES: usize = 16 * 1024;
/// Maximum time to read a proxy request header block.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time to resolve DNS and establish an upstream TCP connection.
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum concurrent proxy connections per sandboxed command.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
/// Request headers the proxy writes itself or that are only for the proxy, and
/// so never copies from the client: its own auth token among them.
const NOT_FORWARDED: &[&str] = &[
    "host",
    "connection",
    "keep-alive",
    "proxy-authorization",
    "proxy-connection",
    "upgrade",
];
/// Proxy username paired with the per-run random auth token.
const PROXY_USERNAME: &str = "buildog";

/// Connection details for a running local egress proxy.
#[derive(Clone, PartialEq, Eq)]
pub struct EgressProxyEndpoint {
    pub addr: SocketAddr,
    token: String,
}

impl fmt::Debug for EgressProxyEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EgressProxyEndpoint")
            .field("addr", &self.addr)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl EgressProxyEndpoint {
    /// Local loopback port the proxy is listening on.
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Authenticated proxy URL (`http://builder:<token>@127.0.0.1:<port>`).
    pub fn proxy_url(&self) -> String {
        format!(
            "http://{PROXY_USERNAME}:{}@127.0.0.1:{}",
            self.token,
            self.addr.port()
        )
    }

    /// Apply `HTTP_PROXY`/`HTTPS_PROXY` environment variables to a sandboxed child.
    pub fn apply_env(&self, command: &mut tokio::process::Command) {
        let url = self.proxy_url();
        command
            .env("HTTP_PROXY", &url)
            .env("HTTPS_PROXY", &url)
            .env("http_proxy", &url)
            .env("https_proxy", &url)
            .env("NO_PROXY", "")
            .env("no_proxy", "");
    }

    #[cfg(test)]
    pub(crate) fn token(&self) -> &str {
        &self.token
    }
}

/// Guard owning a running local egress proxy task; shuts the listener down on drop.
pub struct EgressProxyGuard {
    endpoint: EgressProxyEndpoint,
    shutdown_tx: Option<watch::Sender<bool>>,
    _task: tokio::task::JoinHandle<()>,
}

impl EgressProxyGuard {
    /// Access the proxy's local address and auth URL builder.
    pub fn endpoint(&self) -> &EgressProxyEndpoint {
        &self.endpoint
    }
}

impl Drop for EgressProxyGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

/// Validated domain allowlist supporting exact hostnames (`api.github.com`)
/// and leading-wildcard subdomains (`*.crates.io`).
#[derive(Debug, Clone)]
pub(crate) struct DomainAllowlist {
    exact: Vec<String>,
    wildcards: Vec<String>,
}

impl DomainAllowlist {
    pub(crate) fn parse(domains: &[String]) -> Result<Self> {
        ensure!(
            !domains.is_empty(),
            "Egress proxy requires at least one allowed domain"
        );
        let mut exact = Vec::new();
        let mut wildcards = Vec::new();
        for raw in domains {
            let normalized = SandboxConfig::validate_allowed_domain(raw)?;
            if let Some(suffix) = normalized.strip_prefix("*.") {
                wildcards.push(suffix.to_owned());
            } else {
                exact.push(normalized);
            }
        }
        Ok(Self { exact, wildcards })
    }

    /// Returns `true` if `host` matches an exact domain or strict subdomain wildcard.
    pub(crate) fn is_allowed(&self, host: &str) -> bool {
        let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if normalized.is_empty() || normalized.parse::<IpAddr>().is_ok() {
            return false;
        }
        if self.exact.iter().any(|allowed| allowed == &normalized) {
            return true;
        }
        self.wildcards.iter().any(|suffix| {
            normalized
                .strip_suffix(suffix.as_str())
                .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1)
        })
    }
}

/// Returns `true` if `ip` belongs to a non-public, loopback, link-local,
/// private, CGNAT, metadata, multicast, broadcast, or reserved address range
/// that must never be dialed by the egress proxy (anti-SSRF).
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || a == 0 // 0.0.0.0/8 ("this network")
        || (a == 100 && (b & 0xC0) == 64) // 100.64.0.0/10 (CGNAT / Tailscale)
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 (IETF protocol assignments)
        || (a == 192 && b == 0 && c == 2) // 192.0.2.0/24 (TEST-NET-1)
        || (a == 198 && (b & 0xFE) == 18) // 198.18.0.0/15 (benchmarking)
        || (a == 198 && b == 51 && c == 100) // 198.51.100.0/24 (TEST-NET-2)
        || (a == 203 && b == 0 && c == 113) // 203.0.113.0/24 (TEST-NET-3)
        || a >= 240 // 240.0.0.0/4 (reserved / Class E)
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    let segs = ip.segments();
    // Deprecated IPv4-compatible IPv6 addresses (`::a.b.c.d`).
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        let octets = ip.octets();
        let v4 = Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]);
        return is_blocked_ipv4(v4);
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00 // fc00::/7 (Unique Local Addresses)
        || (segs[0] & 0xffc0) == 0xfe80 // fe80::/10 (Link-Local)
        || (segs[0] & 0xffc0) == 0xfec0 // fec0::/10 (Deprecated Site-Local)
        || segs[0] == 0x2002 // 2002::/16 (6to4 tunneling)
        || (segs[0] == 0x2001 && segs[1] == 0x0000) // 2001::/32 (Teredo tunneling)
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // 2001:db8::/32 (Documentation)
        || (segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0) // 100::/64 (Discard)
        || (segs[0] == 0x0064 && segs[1] == 0xff9b) // 64:ff9b::/96 (NAT64)
        || (segs[0..4] == [0, 0, 0, 0] && segs[4] == 0xffff && segs[5] == 0) // ::ffff:0:0/96 (RFC 2765 IPv4-translated)
}

#[cfg(test)]
type CustomResolver = Arc<dyn Fn(&str, u16) -> Result<Vec<SocketAddr>> + Send + Sync + 'static>;

#[derive(Clone)]
struct ProxyState {
    allowlist: Arc<DomainAllowlist>,
    token: Arc<String>,
    limiter: Arc<Semaphore>,
    #[cfg(test)]
    custom_resolver: Option<CustomResolver>,
    #[cfg(test)]
    allow_loopback_in_test: bool,
}

/// Local authenticating HTTP/HTTPS CONNECT egress proxy.
pub struct EgressProxy;

impl EgressProxy {
    /// Start a local egress proxy bound to `127.0.0.1:0` allowing outbound
    /// connections only to `allowed_domains` (with anti-SSRF IP enforcement).
    pub async fn start(allowed_domains: &[String]) -> Result<EgressProxyGuard> {
        let allowlist = Arc::new(DomainAllowlist::parse(allowed_domains)?);
        let state = ProxyState {
            allowlist,
            token: Arc::new(generate_token()),
            limiter: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
            #[cfg(test)]
            custom_resolver: None,
            #[cfg(test)]
            allow_loopback_in_test: false,
        };
        Self::spawn_with_state(state).await
    }

    #[cfg(test)]
    pub(crate) async fn start_for_test(
        allowed_domains: &[String],
        resolver: CustomResolver,
        allow_loopback_in_test: bool,
    ) -> Result<EgressProxyGuard> {
        let allowlist = Arc::new(DomainAllowlist::parse(allowed_domains)?);
        let state = ProxyState {
            allowlist,
            token: Arc::new(generate_token()),
            limiter: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
            custom_resolver: Some(resolver),
            allow_loopback_in_test,
        };
        Self::spawn_with_state(state).await
    }

    async fn spawn_with_state(state: ProxyState) -> Result<EgressProxyGuard> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("Failed to bind local sandbox egress proxy on 127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let endpoint = EgressProxyEndpoint {
            addr,
            token: (*state.token).clone(),
        };
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            break;
                        };
                        let Ok(permit) = state.limiter.clone().try_acquire_owned() else {
                            let mut stream = stream;
                            let _ = write_error_response(&mut stream, "503 Service Unavailable", "Too many concurrent proxy connections").await;
                            continue;
                        };
                        let conn_state = state.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = handle_connection(stream, conn_state).await;
                        });
                    }
                }
            }
        });

        Ok(EgressProxyGuard {
            endpoint,
            shutdown_tx: Some(shutdown_tx),
            _task: task,
        })
    }
}

fn generate_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

async fn handle_connection(mut client: TcpStream, state: ProxyState) -> Result<()> {
    let Some((header_bytes, leftover)) = read_header_block(&mut client).await? else {
        return Ok(());
    };
    let header_text = match std::str::from_utf8(&header_bytes) {
        Ok(text) => text,
        Err(_) => {
            write_error_response(&mut client, "400 Bad Request", "Invalid UTF-8 in headers")
                .await?;
            return Ok(());
        }
    };
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        write_error_response(&mut client, "400 Bad Request", "Empty proxy request").await?;
        return Ok(());
    };
    if request_line.contains(['\r', '\n', '\0']) {
        write_error_response(
            &mut client,
            "400 Bad Request",
            "Request line contains forbidden control characters",
        )
        .await?;
        return Ok(());
    }
    let mut req_parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version), None) = (
        req_parts.next(),
        req_parts.next(),
        req_parts.next(),
        req_parts.next(),
    ) else {
        write_error_response(&mut client, "400 Bad Request", "Malformed request line").await?;
        return Ok(());
    };
    if !version.starts_with("HTTP/1.") {
        write_error_response(
            &mut client,
            "505 HTTP Version Not Supported",
            "Only HTTP/1.x proxy requests are supported",
        )
        .await?;
        return Ok(());
    }

    let mut headers: Vec<(&str, &str)> = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.contains(['\r', '\n', '\0']) {
            write_error_response(
                &mut client,
                "400 Bad Request",
                "Header line contains bare CR/LF or NUL byte",
            )
            .await?;
            return Ok(());
        }
        let Some((name, value)) = line.split_once(':') else {
            write_error_response(&mut client, "400 Bad Request", "Malformed header line").await?;
            return Ok(());
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty()
            || !name.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                    )
            })
        {
            write_error_response(&mut client, "400 Bad Request", "Invalid header name").await?;
            return Ok(());
        }
        headers.push((name, value));
    }

    if !authorize_proxy_request(&headers, &state.token) {
        write_proxy_auth_required(&mut client).await?;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(client, target, &state).await
    } else {
        handle_http_forward(client, method, target, version, &headers, &leftover, &state).await
    }
}

async fn handle_connect(mut client: TcpStream, target: &str, state: &ProxyState) -> Result<()> {
    let Some((host, port)) = parse_connect_authority(target) else {
        write_error_response(&mut client, "400 Bad Request", "Invalid CONNECT authority").await?;
        return Ok(());
    };
    if !state.allowlist.is_allowed(host) {
        write_error_response(
            &mut client,
            "403 Forbidden",
            "Target domain is not in sandbox.allowed_domains",
        )
        .await?;
        return Ok(());
    }
    let upstream_addr = match resolve_verified_addr(host, port, state).await {
        Ok(addr) => addr,
        Err(err) => {
            write_error_response(&mut client, "403 Forbidden", &err.to_string()).await?;
            return Ok(());
        }
    };
    let mut upstream =
        match tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(upstream_addr))
            .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(_)) => {
                write_error_response(&mut client, "502 Bad Gateway", "Upstream connect failed")
                    .await?;
                return Ok(());
            }
            Err(_) => {
                write_error_response(
                    &mut client,
                    "504 Gateway Timeout",
                    "Upstream connect timed out",
                )
                .await?;
                return Ok(());
            }
        };

    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

async fn handle_http_forward(
    mut client: TcpStream,
    method: &str,
    target: &str,
    version: &str,
    headers: &[(&str, &str)],
    leftover: &[u8],
    state: &ProxyState,
) -> Result<()> {
    let Ok(parsed) = url::Url::parse(target) else {
        write_error_response(
            &mut client,
            "400 Bad Request",
            "Proxy requests must use an absolute http:// URL",
        )
        .await?;
        return Ok(());
    };
    if parsed.scheme() != "http" {
        write_error_response(
            &mut client,
            "403 Forbidden",
            "Only http:// forward proxy requests are permitted; use CONNECT for HTTPS",
        )
        .await?;
        return Ok(());
    }
    let Some(host) = parsed.host_str() else {
        write_error_response(&mut client, "400 Bad Request", "Missing target host").await?;
        return Ok(());
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    if !state.allowlist.is_allowed(host) {
        write_error_response(
            &mut client,
            "403 Forbidden",
            "Target domain is not in sandbox.allowed_domains",
        )
        .await?;
        return Ok(());
    }
    let upstream_addr = match resolve_verified_addr(host, port, state).await {
        Ok(addr) => addr,
        Err(err) => {
            write_error_response(&mut client, "403 Forbidden", &err.to_string()).await?;
            return Ok(());
        }
    };

    let mut upstream =
        match tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(upstream_addr))
            .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(_)) => {
                write_error_response(&mut client, "502 Bad Gateway", "Upstream connect failed")
                    .await?;
                return Ok(());
            }
            Err(_) => {
                write_error_response(
                    &mut client,
                    "504 Gateway Timeout",
                    "Upstream connect timed out",
                )
                .await?;
                return Ok(());
            }
        };

    let mut origin_target = parsed.path().to_owned();
    if origin_target.is_empty() {
        origin_target.push('/');
    }
    if let Some(query) = parsed.query() {
        origin_target.push('?');
        origin_target.push_str(query);
    }

    // Only this request was checked, and the bytes after it are relayed as they
    // come. A client that kept the connection for its next request, to any
    // host, would have it sent here unchecked and with the proxy's token, so
    // the connection ends with this response. `Host` names the host that was
    // checked, whatever the client sent.
    let mut forward = format!("{method} {origin_target} {version}\r\n");
    if port == 80 {
        forward.push_str(&format!("Host: {host}\r\n"));
    } else {
        forward.push_str(&format!("Host: {host}:{port}\r\n"));
    }
    forward.push_str("Connection: close\r\n");
    for &(name, value) in headers {
        if NOT_FORWARDED
            .iter()
            .any(|dropped| name.eq_ignore_ascii_case(dropped))
        {
            continue;
        }
        forward.push_str(name);
        forward.push_str(": ");
        forward.push_str(value);
        forward.push_str("\r\n");
    }
    forward.push_str("\r\n");

    upstream.write_all(forward.as_bytes()).await?;
    if !leftover.is_empty() {
        upstream.write_all(leftover).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

/// Resolve `host:port` and verify EVERY returned IP is public (anti-SSRF).
/// Returns the first verified `SocketAddr` so the caller dials the exact
/// verified IP without a second DNS lookup (preventing DNS rebinding).
async fn resolve_verified_addr(host: &str, port: u16, state: &ProxyState) -> Result<SocketAddr> {
    if host.parse::<IpAddr>().is_ok() {
        bail!("Direct IP connections are forbidden by sandbox egress policy");
    }
    let addrs: Vec<SocketAddr> = {
        #[cfg(test)]
        if let Some(resolver) = &state.custom_resolver {
            resolver(host, port)?
        } else {
            tokio::time::timeout(
                UPSTREAM_CONNECT_TIMEOUT,
                tokio::net::lookup_host((host, port)),
            )
            .await
            .context("DNS lookup timed out")??
            .collect()
        }
        #[cfg(not(test))]
        {
            let _ = state;
            tokio::time::timeout(
                UPSTREAM_CONNECT_TIMEOUT,
                tokio::net::lookup_host((host, port)),
            )
            .await
            .context("DNS lookup timed out")??
            .collect()
        }
    };
    if addrs.is_empty() {
        bail!("DNS lookup returned no addresses for {host}");
    }
    #[cfg(test)]
    let bypass_loopback = state.allow_loopback_in_test;
    #[cfg(not(test))]
    let bypass_loopback = false;

    for addr in &addrs {
        if is_blocked_ip(addr.ip()) && !(bypass_loopback && addr.ip().is_loopback()) {
            bail!(
                "Blocked SSRF target: {host} resolved to disallowed IP {}",
                addr.ip()
            );
        }
    }
    Ok(addrs[0])
}

fn parse_connect_authority(target: &str) -> Option<(&str, u16)> {
    let (host, port_str) = target.rsplit_once(':')?;
    if host.is_empty() || host.contains(['/', '@', '[', ']']) {
        return None;
    }
    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some((host, port))
}

fn authorize_proxy_request(headers: &[(&str, &str)], expected_token: &str) -> bool {
    let Some(value) = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("proxy-authorization"))
        .map(|(_, value)| *value)
    else {
        return false;
    };
    let mut parts = value.split_whitespace();
    let (Some(scheme), Some(encoded), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("basic") {
        return false;
    }
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
        return false;
    };
    let Ok(credentials) = std::str::from_utf8(&decoded) else {
        return false;
    };
    let Some((_user, provided_token)) = credentials.split_once(':') else {
        return false;
    };
    bool::from(provided_token.as_bytes().ct_eq(expected_token.as_bytes()))
}

async fn read_header_block(stream: &mut TcpStream) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let read_fut = async {
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Ok::<Option<(Vec<u8>, Vec<u8>)>, anyhow::Error>(None);
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = find_header_end(&buf) {
                let header_bytes = buf[..pos].to_vec();
                let leftover = buf[pos + 4..].to_vec();
                return Ok(Some((header_bytes, leftover)));
            }
            if buf.len() > MAX_REQUEST_HEADER_BYTES {
                bail!("Proxy request headers exceed {MAX_REQUEST_HEADER_BYTES} bytes");
            }
        }
    };
    match tokio::time::timeout(HEADER_READ_TIMEOUT, read_fut).await {
        Ok(res) => res,
        Err(_) => bail!("Timed out reading proxy request headers"),
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn write_proxy_auth_required(stream: &mut TcpStream) -> Result<()> {
    stream
        .write_all(
            b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"builder-sandbox\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await?;
    Ok(())
}

async fn write_error_response(stream: &mut TcpStream, status: &str, body: &str) -> Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}
