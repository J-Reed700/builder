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
    http::{
        HeaderMap, HeaderName, HeaderValue, StatusCode,
        header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, ETAG, IF_NONE_MATCH, VARY},
    },
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use builder_remote_protocol::{
    GatewayMessage, MAX_REQUEST_BODY, MAX_RUN_REQUEST_BODY, WEB_ASSETS, WebAsset, accepts_gzip,
    etag_matches,
};
use connection::{HOST_LIMITS, HostLimits, connect_host};
use pairing::{create_invitation, gateway_status};
use proxy::{events_proxy, proxy};
use security::{
    DEFAULT_PROXY_SECRET_HEADER, IpNet, health, security_headers, validate_origin,
    validate_proxy_secret,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicUsize},
    time::{Duration, Instant},
};
use storage::{DeviceRecord, create_private_directory, load_device};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot};

/// The gateway's shared state, read through a poisoned lock: every critical section inserts,
/// removes or replaces whole values, so a panic caught elsewhere leaves
/// nothing half-written and the gateway keeps serving (ARCHITECTURE.md, Ownership
/// and cancellation).
fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const INVITATION_LIFETIME: Duration = Duration::from_secs(10 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
/// `POST /api/run` prepares a chat, stops any idle maintenance, and runs
/// `UserPromptSubmit` hooks before answering `202`. Keep the gateway timeout
/// above the host's 18s limit and below the web client's 25s limit.
const RUN_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_INVITATIONS: usize = 32;
const MAX_PENDING_REQUESTS: usize = 32;
const MAX_PREAUTH_CONNECTIONS: usize = 32;
const MAX_SSE_CLIENTS: usize = 16;
const EVENT_BROADCAST_CAPACITY: usize = 256;

pub struct GatewayOptions {
    pub origin: String,
    pub identity_header: Option<String>,
    /// Optional shared secret required on every browser API request in
    /// `proxy_secret_header` (defaults to `X-Buildog-Proxy-Secret`).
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
    /// Serializes device enrollment so disk persistence runs off-thread without
    /// holding any `std::sync::Mutex`.
    enroll_lock: tokio::sync::Mutex<()>,
    /// The host connections that have not authenticated yet.
    preauth: Mutex<connection::Preauth>,
    connection: Mutex<Option<Connection>>,
    pending: Mutex<HashMap<String, PendingRequest>>,
    sse_clients: Arc<Semaphore>,
    host_limits: HostLimits,
}

#[derive(Clone, Debug)]
struct RelayedEvent {
    id: Option<String>,
    event: String,
    data: String,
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
    token_hash: String,
    outgoing: mpsc::Sender<GatewayMessage>,
    events: broadcast::Sender<RelayedEvent>,
    sse_subscribers: Arc<AtomicUsize>,
}

struct DeviceResponse {
    status: u16,
    body: String,
    content_type: Option<String>,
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
            .context("BUILDOG_GATEWAY_AUTH_HEADER is not a valid HTTP header name")?;
        if let Some(secret) = options.proxy_secret.as_deref() {
            validate_proxy_secret(secret)?;
        }
        let proxy_secret_header: HeaderName = options
            .proxy_secret_header
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_PROXY_SECRET_HEADER)
            .parse()
            .context("BUILDOG_GATEWAY_PROXY_SECRET_HEADER is not a valid HTTP header name")?;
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
                enroll_lock: tokio::sync::Mutex::new(()),
                preauth: Mutex::default(),
                connection: Mutex::new(None),
                pending: Mutex::new(HashMap::new()),
                sse_clients: Arc::new(Semaphore::new(MAX_SSE_CLIENTS)),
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
                "WARNING: header-based authentication ({header}) is enabled without BUILDOG_GATEWAY_PROXY_SECRET or BUILDOG_GATEWAY_TRUSTED_PROXIES. Any peer that can reach this port (including other containers on a shared Docker proxy network) can spoof {header}. Configure BUILDOG_GATEWAY_PROXY_SECRET and/or BUILDOG_GATEWAY_TRUSTED_PROXIES."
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
            .route("/api/events", get(events_proxy))
            .route(
                "/api/run",
                any(proxy).layer(DefaultBodyLimit::max(MAX_RUN_REQUEST_BODY)),
            )
            .route("/api/{*path}", any(proxy))
            .merge(web_client())
            .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY))
            .layer(middleware::from_fn(security_headers))
            .with_state(self.shared.clone())
    }
}

#[cfg(test)]
mod tests;

/// The routes of the web client, one per file of [`WEB_ASSETS`], with `ETag`
/// (`304 Not Modified`) and pre-compressed `gzip` negotiation.
fn web_client<S: Clone + Send + Sync + 'static>() -> Router<S> {
    WEB_ASSETS
        .iter()
        .copied()
        .fold(Router::new(), |router, asset| {
            router.route(
                asset.path,
                get(move |req_headers: HeaderMap| async move {
                    serve_web_asset(asset, &req_headers)
                }),
            )
        })
}

fn serve_web_asset(asset: WebAsset, request_headers: &HeaderMap) -> Response {
    let etag = HeaderValue::from_static(asset.etag);
    if request_headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| etag_matches(value, asset.etag))
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response.headers_mut().insert(ETAG, etag);
        if asset.gzip.is_some() {
            response
                .headers_mut()
                .insert(VARY, HeaderValue::from_static("accept-encoding"));
        }
        return response;
    }

    let use_gzip = asset.gzip.is_some()
        && request_headers
            .get(ACCEPT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .is_some_and(accepts_gzip);
    let body = if use_gzip {
        asset.gzip.unwrap_or(asset.body)
    } else {
        asset.body
    };
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(asset.content_type));
    headers.insert(ETAG, etag);
    if asset.gzip.is_some() {
        headers.insert(VARY, HeaderValue::from_static("accept-encoding"));
    }
    if use_gzip {
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}
