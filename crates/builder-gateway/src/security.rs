use super::Shared;
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    extract::{ConnectInfo, Request},
    http::{Extensions, HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use subtle::ConstantTimeEq;
use uuid::Uuid;

pub(super) const DEFAULT_PROXY_SECRET_HEADER: &str = "x-buildog-proxy-secret";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IpNet {
    V4 { network: u32, mask: u32 },
    V6 { network: u128, mask: u128 },
}

impl IpNet {
    pub(super) fn parse_entries(entries: &[String]) -> Result<Vec<Self>> {
        let mut parsed = Vec::new();
        for raw in entries {
            for token in raw.split(',') {
                let token = token.trim();
                if token.is_empty() {
                    continue;
                }
                if token.eq_ignore_ascii_case("loopback") {
                    parsed.push(Self::parse_single("127.0.0.0/8")?);
                    parsed.push(Self::parse_single("::1/128")?);
                } else {
                    parsed.push(Self::parse_single(token)?);
                }
            }
        }
        Ok(parsed)
    }

    fn parse_single(token: &str) -> Result<Self> {
        if let Some((addr_str, prefix_str)) = token.split_once('/') {
            let addr: IpAddr = addr_str.trim().parse().with_context(|| {
                format!("Invalid IP address in BUILDOG_GATEWAY_TRUSTED_PROXIES: {token:?}")
            })?;
            let prefix: u8 = prefix_str.trim().parse().with_context(|| {
                format!("Invalid CIDR prefix length in BUILDOG_GATEWAY_TRUSTED_PROXIES: {token:?}")
            })?;
            Self::from_ip_prefix(addr, prefix, token)
        } else {
            let addr: IpAddr = token.parse().with_context(|| {
                format!("Invalid IP/CIDR entry in BUILDOG_GATEWAY_TRUSTED_PROXIES: {token:?}")
            })?;
            let prefix = match addr {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            Self::from_ip_prefix(addr, prefix, token)
        }
    }

    fn from_ip_prefix(addr: IpAddr, prefix: u8, raw: &str) -> Result<Self> {
        match addr {
            IpAddr::V4(v4) => {
                ensure!(
                    prefix <= 32,
                    "IPv4 CIDR prefix exceeds /32 in BUILDOG_GATEWAY_TRUSTED_PROXIES: {raw:?}"
                );
                let mask = if prefix == 0 {
                    0u32
                } else {
                    !0u32 << (32 - prefix)
                };
                Ok(Self::V4 {
                    network: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                ensure!(
                    prefix <= 128,
                    "IPv6 CIDR prefix exceeds /128 in BUILDOG_GATEWAY_TRUSTED_PROXIES: {raw:?}"
                );
                let mask = if prefix == 0 {
                    0u128
                } else {
                    !0u128 << (128 - prefix)
                };
                Ok(Self::V6 {
                    network: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    }

    pub(super) fn contains(&self, ip: IpAddr) -> bool {
        let ip = normalize_ip(ip);
        match (*self, ip) {
            (Self::V4 { network, mask }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == network,
            (Self::V6 { network, mask }, IpAddr::V6(v6)) => (u128::from(v6) & mask) == network,
            _ => false,
        }
    }
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

pub(super) fn peer_ip(extensions: &Extensions) -> Option<IpAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
}

/// Shortest proxy secret accepted: guessing it must not be practical for a
/// peer that can reach the gateway port.
const MIN_PROXY_SECRET_BYTES: usize = 16;

pub(super) fn validate_proxy_secret(secret: &str) -> Result<()> {
    ensure!(
        secret.len() >= MIN_PROXY_SECRET_BYTES,
        "BUILDOG_GATEWAY_PROXY_SECRET must be at least {MIN_PROXY_SECRET_BYTES} bytes"
    );
    // Proxies and HTTP stacks trim header values, so a secret with edge
    // whitespace could never match what the proxy actually sends.
    ensure!(
        secret.trim() == secret,
        "BUILDOG_GATEWAY_PROXY_SECRET cannot start or end with whitespace"
    );
    HeaderValue::from_str(secret)
        .context("BUILDOG_GATEWAY_PROXY_SECRET must contain valid HTTP header characters")?;
    Ok(())
}

pub(super) fn validate_origin(origin: &str) -> Result<()> {
    builder_remote_protocol::validate_origin(origin)
        .map_err(|reason| anyhow::anyhow!("BUILDOG_GATEWAY_ORIGIN: {reason}"))?;
    HeaderValue::from_str(origin).context("Invalid BUILDOG_GATEWAY_ORIGIN")?;
    Ok(())
}

pub(super) fn secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

pub(super) fn hash(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

pub(super) fn is_hex_secret(value: &str) -> bool {
    builder_remote_protocol::is_hex_secret(value)
}

pub(super) fn constant_time_equal(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

pub(super) async fn security_headers(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let is_mcp_frame = path == builder_remote_protocol::MCP_FRAME_PATH;
    let is_immutable_asset = builder_remote_protocol::is_immutable_asset_path(&path);
    let mut response = next.run(request).await;
    for &(key, value) in builder_remote_protocol::COMMON_SECURITY_HEADERS {
        response
            .headers_mut()
            .insert(key, HeaderValue::from_static(value));
    }
    if is_immutable_asset && matches!(response.status(), StatusCode::OK | StatusCode::NOT_MODIFIED)
    {
        response.headers_mut().insert(
            "cache-control",
            HeaderValue::from_static(builder_remote_protocol::CACHE_CONTROL_IMMUTABLE),
        );
    }
    let specific = if is_mcp_frame {
        builder_remote_protocol::MCP_FRAME_SECURITY_HEADERS
    } else {
        builder_remote_protocol::DEFAULT_SECURITY_HEADERS
    };
    for &(key, value) in specific {
        response
            .headers_mut()
            .insert(key, HeaderValue::from_static(value));
    }
    response
}

pub(super) async fn health() -> &'static str {
    "ok"
}

pub(super) fn problem(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

enum SingleHeader<'a> {
    Missing,
    Value(&'a str),
    DuplicateOrInvalid,
}

fn single_header<'a>(headers: &'a HeaderMap, name: &HeaderName) -> SingleHeader<'a> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return SingleHeader::Missing;
    };
    if values.next().is_some() {
        return SingleHeader::DuplicateOrInvalid;
    }
    match first.to_str() {
        Ok(value) => SingleHeader::Value(value),
        Err(_) => SingleHeader::DuplicateOrInvalid,
    }
}

pub(super) fn identity(
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    shared: &Shared,
) -> Result<String, Box<Response>> {
    if !shared.trusted_proxies.is_empty() {
        let allowed =
            peer.is_some_and(|ip| shared.trusted_proxies.iter().any(|net| net.contains(ip)));
        if !allowed {
            return Err(Box::new(problem(
                StatusCode::FORBIDDEN,
                "Request did not arrive from a trusted reverse proxy",
            )));
        }
    }
    if let Some(expected_secret) = &shared.proxy_secret {
        let supplied = match single_header(headers, &shared.proxy_secret_header) {
            SingleHeader::Value(value) => value,
            SingleHeader::Missing | SingleHeader::DuplicateOrInvalid => {
                return Err(Box::new(problem(
                    StatusCode::FORBIDDEN,
                    "Missing or invalid reverse-proxy secret",
                )));
            }
        };
        if !constant_time_equal(supplied, expected_secret) {
            return Err(Box::new(problem(
                StatusCode::FORBIDDEN,
                "Missing or invalid reverse-proxy secret",
            )));
        }
    }
    let Some(header) = &shared.identity_header else {
        return Ok("local".into());
    };
    let value = match single_header(headers, header) {
        SingleHeader::Value(value) => value,
        SingleHeader::Missing => {
            return Err(Box::new(problem(
                StatusCode::UNAUTHORIZED,
                "Sign in through the configured gateway before using Buildog",
            )));
        }
        SingleHeader::DuplicateOrInvalid => {
            return Err(Box::new(problem(
                StatusCode::BAD_REQUEST,
                "Duplicate or invalid gateway identity header",
            )));
        }
    };
    if value.is_empty() || value.len() > 256 {
        return Err(Box::new(problem(
            StatusCode::UNAUTHORIZED,
            "Sign in through the configured gateway before using Buildog",
        )));
    }
    Ok(value.into())
}

pub(super) fn require_origin(headers: &HeaderMap, shared: &Shared) -> Result<(), Box<Response>> {
    let origin_header = HeaderName::from_static("origin");
    let matched = matches!(
        single_header(headers, &origin_header),
        SingleHeader::Value(value) if value == shared.origin
    );
    if !matched {
        return Err(Box::new(problem(
            StatusCode::FORBIDDEN,
            "Browser origin does not match the gateway",
        )));
    }
    Ok(())
}

/// For `GET` requests, an `Origin` header is optional, but if one or more are
/// present they must resolve to a single exact match for `shared.origin`.
pub(super) fn check_optional_origin(
    headers: &HeaderMap,
    shared: &Shared,
) -> Result<(), Box<Response>> {
    let origin_header = HeaderName::from_static("origin");
    let allowed = match single_header(headers, &origin_header) {
        SingleHeader::Missing => true,
        SingleHeader::Value(value) => value == shared.origin,
        SingleHeader::DuplicateOrInvalid => false,
    };
    if !allowed {
        return Err(Box::new(problem(
            StatusCode::FORBIDDEN,
            "Browser origin does not match the gateway",
        )));
    }
    Ok(())
}
