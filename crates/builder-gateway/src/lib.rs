//! Public relay for Builder's outbound remote-control connection.
mod connection;
mod pairing;
mod proxy;
mod security;
mod storage;

use anyhow::{Context, Result};
use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::HeaderName,
    middleware,
    routing::{any, get, post},
};
use builder_remote_protocol::{GatewayMessage, MAX_REQUEST_BODY};
use connection::{HOST_LIMITS, HostLimits, connect_host};
use pairing::{create_invitation, gateway_status};
use proxy::proxy;
use security::{
    DEFAULT_PROXY_SECRET_HEADER, IpNet, health, security_headers, validate_origin,
    validate_proxy_secret,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use storage::{DeviceRecord, create_private_directory, load_device};
use tokio::sync::{mpsc, oneshot};

const INVITATION_LIFETIME: Duration = Duration::from_secs(10 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_INVITATIONS: usize = 32;
const MAX_PENDING_REQUESTS: usize = 32;

pub struct GatewayOptions {
    pub origin: String,
    pub identity_header: Option<String>,
    /// Optional shared secret required on every browser API request in
    /// `proxy_secret_header` (defaults to `X-Builder-Proxy-Secret`).
    pub proxy_secret: Option<String>,
    /// Optional HTTP header name carrying `proxy_secret`.
    pub proxy_secret_header: Option<String>,
    /// Optional trusted reverse-proxy IPs, CIDRs, or `"loopback"`.
    pub trusted_proxies: Vec<String>,
    pub data: PathBuf,
}

#[derive(Clone)]
pub struct Gateway {
    shared: Arc<Shared>,
}

struct Shared {
    origin: String,
    identity_header: Option<HeaderName>,
    proxy_secret: Option<String>,
    proxy_secret_header: HeaderName,
    trusted_proxies: Vec<IpNet>,
    device_path: PathBuf,
    device: Mutex<Option<DeviceRecord>>,
    invitations: Mutex<HashMap<String, Invitation>>,
    connection: Mutex<Option<Connection>>,
    pending: Mutex<HashMap<String, PendingRequest>>,
    host_limits: HostLimits,
}

struct Invitation {
    owner: String,
    expires: Instant,
    enrollment: Option<CompletedEnrollment>,
}

struct CompletedEnrollment {
    device_id: String,
    token: String,
}

#[derive(Clone)]
struct Connection {
    generation: String,
    device_id: String,
    owner: String,
    outgoing: mpsc::Sender<GatewayMessage>,
}

struct DeviceResponse {
    status: u16,
    body: String,
}

struct PendingRequest {
    generation: String,
    reply: oneshot::Sender<DeviceResponse>,
}

impl Gateway {
    pub fn new(options: GatewayOptions) -> Result<Self> {
        validate_origin(&options.origin)?;
        let identity_header = options
            .identity_header
            .as_deref()
            .map(str::parse)
            .transpose()
            .context("BUILDER_GATEWAY_AUTH_HEADER is not a valid HTTP header name")?;
        if let Some(secret) = options.proxy_secret.as_deref() {
            validate_proxy_secret(secret)?;
        }
        let proxy_secret_header: HeaderName = options
            .proxy_secret_header
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_PROXY_SECRET_HEADER)
            .parse()
            .context("BUILDER_GATEWAY_PROXY_SECRET_HEADER is not a valid HTTP header name")?;
        let trusted_proxies = IpNet::parse_entries(&options.trusted_proxies)?;
        create_private_directory(&options.data)?;
        let device_path = options.data.join("device.json");
        let device = load_device(&device_path)?;
        Ok(Self {
            shared: Arc::new(Shared {
                origin: options.origin,
                identity_header,
                proxy_secret: options.proxy_secret,
                proxy_secret_header,
                trusted_proxies,
                device_path,
                device: Mutex::new(device),
                invitations: Mutex::new(HashMap::new()),
                connection: Mutex::new(None),
                pending: Mutex::new(HashMap::new()),
                host_limits: HOST_LIMITS,
            }),
        })
    }

    /// Returns a startup warning when header-based proxy identity is enabled
    /// without a shared proxy secret or trusted-proxy IP/CIDR allowlist.
    pub fn security_warning(&self) -> Option<String> {
        let header = self.shared.identity_header.as_ref()?;
        if self.shared.proxy_secret.is_none() && self.shared.trusted_proxies.is_empty() {
            Some(format!(
                "WARNING: header-based authentication ({header}) is enabled without BUILDER_GATEWAY_PROXY_SECRET or BUILDER_GATEWAY_TRUSTED_PROXIES. Any peer that can reach this port (including other containers on a shared Docker proxy network) can spoof {header}. Configure BUILDER_GATEWAY_PROXY_SECRET and/or BUILDER_GATEWAY_TRUSTED_PROXIES."
            ))
        } else {
            None
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/healthz", get(health))
            .route("/api/gateway/status", get(gateway_status))
            .route("/api/gateway/invitations", post(create_invitation))
            .route("/api/gateway/connect", get(connect_host))
            .route("/api/{*path}", any(proxy))
            .route(
                "/",
                get(|| async {
                    (
                        [("content-type", "text/html; charset=utf-8")],
                        include_str!("../../../remote/web/index.html"),
                    )
                }),
            )
            .route(
                "/app.js",
                get(|| async {
                    (
                        [("content-type", "text/javascript; charset=utf-8")],
                        include_str!("../../../remote/web/app.js"),
                    )
                }),
            )
            .route(
                "/style.css",
                get(|| async {
                    (
                        [("content-type", "text/css; charset=utf-8")],
                        include_str!("../../../remote/web/style.css"),
                    )
                }),
            )
            .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY))
            .layer(middleware::from_fn(security_headers))
            .with_state(self.shared.clone())
    }
}

#[cfg(test)]
mod tests;
