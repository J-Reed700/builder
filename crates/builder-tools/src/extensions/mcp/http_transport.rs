//! Remote MCP transports:
//! - **Streamable HTTP** (`2025-03-26`): POST JSON-RPC 2.0 requests with
//!   `Accept: application/json, text/event-stream`, tracking `Mcp-Session-Id`
//!   and `MCP-Protocol-Version`, handling both direct JSON responses and
//!   streamed SSE responses (including interleaved server-initiated requests).
//! - **Legacy SSE** (`2024-11-05`): GET SSE stream delivering `event: endpoint`
//!   followed by JSON-RPC messages over `event: message`, paired with POST
//!   requests to the discovered endpoint URL.

use super::{config::McpServerConfig, oauth::OAuthTokenManager};
use crate::security::redact;
use anyhow::{Context, Result, anyhow, bail, ensure};
use builder_config::Secret;
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use tokio::sync::{mpsc, oneshot};
use url::Url;

/// Maximum single JSON-RPC / SSE frame size accepted from a remote server (4 MiB).
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum interleaved messages read per request before failing.
const MAX_INTERLEAVED_MESSAGES: usize = 256;
/// Header name defined by MCP Streamable HTTP (`2025-03-26`).
const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";
/// Protocol version header defined by MCP Streamable HTTP (`2025-03-26`).
const MCP_PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";
/// Maximum error response body bytes read for diagnostics (64 KiB).
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Bounded SSE inbound message queue capacity for Legacy SSE transport.
const SSE_CHANNEL_CAPACITY: usize = 128;

/// Incremental Server-Sent Events (SSE) parser supporting `\n` and `\r\n`,
/// multi-line `data:` concatenation, `event:` names, arbitrary chunk splits
/// across multi-byte UTF-8 sequences, and bounded frame sizes.
#[derive(Default)]
pub(super) struct SseParser {
    buffer: Vec<u8>,
    event_name: Option<String>,
    data_lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SseEvent {
    pub(super) event: Option<String>,
    pub(super) data: String,
}

impl SseParser {
    pub(super) fn push_bytes(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>> {
        ensure!(
            self.buffer.len().saturating_add(bytes.len()) <= MAX_FRAME_BYTES,
            "Remote MCP SSE frame exceeded {MAX_FRAME_BYTES} byte limit"
        );
        self.buffer.extend_from_slice(bytes);

        let mut events = Vec::new();
        while let Some(pos) = self.buffer.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.buffer.drain(..=pos).collect();
            // Pop trailing '\n', then optional '\r'.
            line_bytes.pop();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = std::str::from_utf8(&line_bytes)
                .map_err(|_| anyhow!("Remote MCP SSE stream contained invalid UTF-8"))?;
            if let Some(ev) = self.process_line(line)? {
                events.push(ev);
            }
        }
        Ok(events)
    }

    pub(super) fn finish(&mut self) -> Result<Option<SseEvent>> {
        if !self.buffer.is_empty() {
            let mut tail = std::mem::take(&mut self.buffer);
            if tail.last() == Some(&b'\r') {
                tail.pop();
            }
            let line = std::str::from_utf8(&tail)
                .map_err(|_| anyhow!("Remote MCP SSE stream contained invalid UTF-8"))?;
            if let Some(ev) = self.process_line(line)? {
                return Ok(Some(ev));
            }
        }
        Ok(self.flush_event())
    }

    fn process_line(&mut self, line: &str) -> Result<Option<SseEvent>> {
        if line.is_empty() {
            return Ok(self.flush_event());
        }
        if line.starts_with(':') {
            // SSE comment / keepalive.
            return Ok(None);
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event_name = Some(value.to_owned()),
            "data" => {
                self.data_lines.push(value.to_owned());
                let total: usize = self.data_lines.iter().map(String::len).sum();
                ensure!(
                    total <= MAX_FRAME_BYTES,
                    "Remote MCP SSE event exceeded {MAX_FRAME_BYTES} byte limit"
                );
            }
            _ => {}
        }
        Ok(None)
    }

    fn flush_event(&mut self) -> Option<SseEvent> {
        if self.data_lines.is_empty() {
            self.event_name = None;
            return None;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        let event = self.event_name.take();
        Some(SseEvent { event, data })
    }
}

/// Resolve configured headers (`Secret` env expansion) into a `HeaderMap`
/// without exposing any secret values in errors.
fn resolve_headers(
    server_name: &str,
    headers: &BTreeMap<String, Secret>,
    bearer: Option<&str>,
) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (raw_name, secret) in headers {
        let name = HeaderName::from_bytes(raw_name.as_bytes()).map_err(|_| {
            anyhow!("MCP server '{server_name}' has invalid header name '{raw_name}'")
        })?;
        let value = secret.resolve().with_context(|| {
            format!("MCP server '{server_name}' failed to resolve header '{raw_name}'")
        })?;
        let header_val = HeaderValue::from_str(&value).map_err(|_| {
            anyhow!(
                "MCP server '{server_name}' resolved header '{raw_name}' contains invalid HTTP header bytes"
            )
        })?;
        map.insert(name, header_val);
    }
    if let Some(bearer_value) = bearer {
        let header_val = HeaderValue::from_str(bearer_value).map_err(|_| {
            anyhow!(
                "MCP server '{server_name}' resolved OAuth bearer token contains invalid HTTP header bytes"
            )
        })?;
        map.insert(AUTHORIZATION, header_val);
    }
    Ok(map)
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("Failed to initialize HTTP client for remote MCP server")
}

/// Streamable HTTP transport (`2025-03-26`).
pub(super) struct StreamableHttpTransport {
    server_name: String,
    url: String,
    http: reqwest::Client,
    headers: BTreeMap<String, Secret>,
    oauth: Option<OAuthTokenManager>,
    session_id: Option<String>,
    /// The server answered 404 to a request that named `session_id`: it has
    /// ended the session and did not run the request.
    session_ended: bool,
    protocol_version: Option<String>,
    timeout: Duration,
}

impl StreamableHttpTransport {
    pub(super) fn new(server_name: &str, config: &McpServerConfig) -> Result<Self> {
        let url = config
            .url
            .clone()
            .ok_or_else(|| anyhow!("MCP server '{server_name}' missing 'url'"))?;
        let timeout = config.timeout();
        let http = build_http_client(timeout)?;
        let oauth = config
            .oauth
            .clone()
            .map(|cfg| OAuthTokenManager::new(server_name.to_owned(), cfg, http.clone(), timeout));
        Ok(Self {
            server_name: server_name.to_owned(),
            url,
            http,
            headers: config.headers.clone(),
            oauth,
            session_id: None,
            session_ended: false,
            protocol_version: None,
            timeout,
        })
    }

    pub(super) fn set_protocol_version(&mut self, version: String) {
        self.protocol_version = Some(version);
    }

    pub(super) fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub(super) fn session_ended(&self) -> bool {
        self.session_ended
    }

    async fn build_request_headers(&mut self) -> Result<HeaderMap> {
        let bearer = match &mut self.oauth {
            Some(mgr) => Some(mgr.bearer_header().await?),
            None => None,
        };
        let mut map = resolve_headers(&self.server_name, &self.headers, bearer.as_deref())?;
        map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        map.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        if let Some(session_id) = &self.session_id
            && let Ok(val) = HeaderValue::from_str(session_id)
        {
            map.insert(HeaderName::from_static(MCP_SESSION_ID_HEADER), val);
        }
        if let Some(version) = &self.protocol_version
            && let Ok(val) = HeaderValue::from_str(version)
        {
            map.insert(HeaderName::from_static(MCP_PROTOCOL_VERSION_HEADER), val);
        }
        Ok(map)
    }

    async fn post_with_auth_retry(&mut self, payload: &Value) -> Result<reqwest::Response> {
        for attempt in 0..2 {
            let headers = self.build_request_headers().await?;
            let response = tokio::time::timeout(
                self.timeout,
                self.http
                    .post(&self.url)
                    .headers(headers)
                    .json(payload)
                    .send(),
            )
            .await
            .with_context(|| {
                format!(
                    "MCP server '{}' HTTP POST timed out after {}s",
                    self.server_name,
                    self.timeout.as_secs()
                )
            })?
            .map_err(|err| {
                anyhow!(
                    "MCP server '{}' HTTP request failed: {}",
                    self.server_name,
                    redact::redact_secrets(&err.without_url().to_string())
                )
            })?;

            if response.status() == reqwest::StatusCode::UNAUTHORIZED
                && attempt == 0
                && self
                    .oauth
                    .as_ref()
                    .is_some_and(OAuthTokenManager::can_refresh)
            {
                if let Some(mgr) = &mut self.oauth {
                    mgr.invalidate();
                }
                continue;
            }
            return Ok(response);
        }
        unreachable!("loop runs at most twice and returns on second iteration")
    }

    pub(super) async fn notify(&mut self, payload: &Value) -> Result<()> {
        let response = self.post_with_auth_retry(payload).await?;
        if let Some(sid) = response
            .headers()
            .get(MCP_SESSION_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
        {
            self.session_id = Some(sid.to_owned());
        }
        let status = response.status();
        if !status.is_success() {
            let body = read_bounded_error_text(response, self.timeout).await;
            let safe = redact::redact_secrets(&body);
            bail!(
                "MCP server '{}' notification failed with HTTP {}: {}",
                self.server_name,
                status.as_u16(),
                safe.chars().take(256).collect::<String>()
            );
        }
        Ok(())
    }

    pub(super) async fn request<F>(
        &mut self,
        id: u64,
        method: &str,
        payload: &Value,
        handle_server_request: F,
    ) -> Result<Value>
    where
        F: Fn(&str, &Value) -> Value,
    {
        let in_session = self.session_id.is_some();
        let response = self.post_with_auth_retry(payload).await?;
        self.session_ended = in_session && response.status() == reqwest::StatusCode::NOT_FOUND;
        if let Some(sid) = response
            .headers()
            .get(MCP_SESSION_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
        {
            self.session_id = Some(sid.to_owned());
        }

        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if !status.is_success() {
            let bytes = read_bounded_bytes(response, self.timeout).await?;
            let body_text = String::from_utf8_lossy(&bytes);
            if let Ok(json_err) = serde_json::from_str::<Value>(&body_text)
                && let Some(err_obj) = json_err.get("error").filter(|v| !v.is_null())
            {
                return Err(format_jsonrpc_error(&self.server_name, method, err_obj));
            }
            let safe = redact::redact_secrets(&body_text);
            bail!(
                "MCP server '{}' HTTP {} on '{}': {}",
                self.server_name,
                status.as_u16(),
                method,
                safe.chars().take(256).collect::<String>()
            );
        }

        if content_type.contains("text/event-stream") {
            let mut stream = response.bytes_stream();
            let mut parser = SseParser::default();
            let mut seen = 0usize;
            let mut replies_to_send: Vec<Value> = Vec::new();

            let outcome = tokio::time::timeout(self.timeout, async {
                while let Some(item) = stream.next().await {
                    let chunk = item.map_err(|err| {
                        anyhow!(
                            "MCP server '{}' SSE read error: {}",
                            self.server_name,
                            redact::redact_secrets(&err.without_url().to_string())
                        )
                    })?;
                    for ev in parser.push_bytes(&chunk)? {
                        let matched = process_sse_message(
                            &self.server_name,
                            method,
                            id,
                            &ev.data,
                            &handle_server_request,
                            &mut replies_to_send,
                            &mut seen,
                        )?;
                        // Flush any server-initiated request replies (e.g. ping,
                        // roots/list) immediately, even if the response arrived
                        // in the same chunk.
                        for reply in replies_to_send.drain(..) {
                            let _ = self.notify(&reply).await;
                        }
                        if let Some(val) = matched {
                            return Ok(val);
                        }
                    }
                }
                if let Some(ev) = parser.finish()? {
                    let matched = process_sse_message(
                        &self.server_name,
                        method,
                        id,
                        &ev.data,
                        &handle_server_request,
                        &mut replies_to_send,
                        &mut seen,
                    )?;
                    for reply in replies_to_send.drain(..) {
                        let _ = self.notify(&reply).await;
                    }
                    if let Some(val) = matched {
                        return Ok(val);
                    }
                }
                bail!(
                    "MCP server '{}' SSE stream ended before replying to '{method}'",
                    self.server_name
                )
            })
            .await
            .with_context(|| {
                format!(
                    "MCP server '{}' timed out after {}s on '{}'",
                    self.server_name,
                    self.timeout.as_secs(),
                    method
                )
            })??;
            return Ok(outcome);
        }

        // Standard application/json response.
        let bytes = read_bounded_bytes(response, self.timeout).await?;
        let message: Value = serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "MCP server '{}' returned invalid JSON for '{}'",
                self.server_name, method
            )
        })?;
        extract_jsonrpc_result(&self.server_name, method, &message)
    }

    pub(super) async fn shutdown(mut self) {
        if self.session_id.is_some()
            && let Ok(headers) = self.build_request_headers().await
        {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                self.http.delete(&self.url).headers(headers).send(),
            )
            .await;
        }
    }
}

/// Legacy MCP HTTP+SSE transport (`2024-11-05`).
pub(super) struct LegacySseTransport {
    server_name: String,
    post_url: String,
    http: reqwest::Client,
    headers: BTreeMap<String, Secret>,
    oauth: Option<OAuthTokenManager>,
    incoming: mpsc::Receiver<Result<Value>>,
    reader_task: tokio::task::JoinHandle<()>,
    timeout: Duration,
}

impl LegacySseTransport {
    pub(super) async fn connect(server_name: &str, config: &McpServerConfig) -> Result<Self> {
        let base_url_str = config
            .url
            .clone()
            .ok_or_else(|| anyhow!("MCP server '{server_name}' missing 'url'"))?;
        let base_url = Url::parse(&base_url_str)
            .with_context(|| format!("MCP server '{server_name}' has invalid SSE url"))?;
        let timeout = config.timeout();
        let http = build_http_client(timeout)?;
        let mut oauth = config
            .oauth
            .clone()
            .map(|cfg| OAuthTokenManager::new(server_name.to_owned(), cfg, http.clone(), timeout));

        let response = {
            let mut resp_opt = None;
            for attempt in 0..2 {
                let bearer = match &mut oauth {
                    Some(mgr) => Some(mgr.bearer_header().await?),
                    None => None,
                };
                let mut headers = resolve_headers(server_name, &config.headers, bearer.as_deref())?;
                headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
                let resp =
                    tokio::time::timeout(timeout, http.get(&base_url_str).headers(headers).send())
                        .await
                        .with_context(|| {
                            format!(
                                "MCP SSE server '{server_name}' connect timed out after {}s",
                                timeout.as_secs()
                            )
                        })?
                        .map_err(|err| {
                            anyhow!(
                                "MCP SSE server '{server_name}' connect failed: {}",
                                redact::redact_secrets(&err.without_url().to_string())
                            )
                        })?;
                if resp.status() == reqwest::StatusCode::UNAUTHORIZED
                    && attempt == 0
                    && oauth.as_ref().is_some_and(OAuthTokenManager::can_refresh)
                {
                    if let Some(mgr) = &mut oauth {
                        mgr.invalidate();
                    }
                    continue;
                }
                resp_opt = Some(resp);
                break;
            }
            resp_opt.expect("SSE connect loop must yield a response")
        };

        let status = response.status();
        if !status.is_success() {
            let body = read_bounded_error_text(response, timeout).await;
            bail!(
                "MCP SSE server '{server_name}' returned HTTP {}: {}",
                status.as_u16(),
                redact::redact_secrets(&body)
                    .chars()
                    .take(256)
                    .collect::<String>()
            );
        }

        let (endpoint_tx, endpoint_rx) = oneshot::channel::<Result<String>>();
        let (msg_tx, msg_rx) = mpsc::channel::<Result<Value>>(SSE_CHANNEL_CAPACITY);
        let task_server_name = server_name.to_owned();
        let mut stream = response.bytes_stream();

        let reader_task = tokio::spawn(async move {
            let mut parser = SseParser::default();
            let mut endpoint_tx = Some(endpoint_tx);
            while let Some(item) = stream.next().await {
                let bytes = match item {
                    Ok(b) => b,
                    Err(err) => {
                        let e = anyhow!(
                            "MCP SSE server '{task_server_name}' stream error: {}",
                            redact::redact_secrets(&err.without_url().to_string())
                        );
                        if let Some(tx) = endpoint_tx.take() {
                            let _ = tx.send(Err(e));
                        } else {
                            let _ = msg_tx.send(Err(e)).await;
                        }
                        return;
                    }
                };
                let events = match parser.push_bytes(&bytes) {
                    Ok(events) => events,
                    Err(err) => {
                        if let Some(tx) = endpoint_tx.take() {
                            let _ = tx.send(Err(err));
                        } else {
                            let _ = msg_tx.send(Err(err)).await;
                        }
                        return;
                    }
                };
                for ev in events {
                    if ev.event.as_deref() == Some("endpoint") {
                        let resolved = resolve_sse_endpoint(&base_url, ev.data.trim());
                        if let Some(tx) = endpoint_tx.take() {
                            let _ = tx.send(resolved);
                        }
                        continue;
                    }
                    let data = ev.data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    let parsed = serde_json::from_str::<Value>(data).with_context(|| {
                        format!("MCP SSE server '{task_server_name}' emitted invalid JSON")
                    });
                    if msg_tx.send(parsed).await.is_err() {
                        return;
                    }
                }
            }
            if let Some(tx) = endpoint_tx.take() {
                let _ = tx.send(Err(anyhow!(
                    "MCP SSE server '{task_server_name}' closed before sending endpoint event"
                )));
            }
        });

        let post_url = tokio::time::timeout(timeout, endpoint_rx)
            .await
            .with_context(|| {
                format!("MCP SSE server '{server_name}' timed out waiting for endpoint event")
            })?
            .map_err(|_| {
                anyhow!("MCP SSE server '{server_name}' reader exited before delivering endpoint")
            })??;

        Ok(Self {
            server_name: server_name.to_owned(),
            post_url,
            http,
            headers: config.headers.clone(),
            oauth,
            incoming: msg_rx,
            reader_task,
            timeout,
        })
    }

    pub(super) fn is_alive(&self) -> bool {
        !self.reader_task.is_finished()
    }

    async fn post_json(&mut self, payload: &Value) -> Result<()> {
        for attempt in 0..2 {
            let bearer = match &mut self.oauth {
                Some(mgr) => Some(mgr.bearer_header().await?),
                None => None,
            };
            let mut headers = resolve_headers(&self.server_name, &self.headers, bearer.as_deref())?;
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

            let response = tokio::time::timeout(
                self.timeout,
                self.http
                    .post(&self.post_url)
                    .headers(headers)
                    .json(payload)
                    .send(),
            )
            .await
            .with_context(|| {
                format!(
                    "MCP SSE server '{}' POST timed out after {}s",
                    self.server_name,
                    self.timeout.as_secs()
                )
            })?
            .map_err(|err| {
                anyhow!(
                    "MCP SSE server '{}' POST failed: {}",
                    self.server_name,
                    redact::redact_secrets(&err.without_url().to_string())
                )
            })?;

            if response.status() == reqwest::StatusCode::UNAUTHORIZED
                && attempt == 0
                && self
                    .oauth
                    .as_ref()
                    .is_some_and(OAuthTokenManager::can_refresh)
            {
                if let Some(mgr) = &mut self.oauth {
                    mgr.invalidate();
                }
                continue;
            }
            if !response.status().is_success() {
                let status = response.status();
                let body = read_bounded_error_text(response, self.timeout).await;
                bail!(
                    "MCP SSE server '{}' POST returned HTTP {}: {}",
                    self.server_name,
                    status.as_u16(),
                    redact::redact_secrets(&body)
                        .chars()
                        .take(256)
                        .collect::<String>()
                );
            }
            return Ok(());
        }
        unreachable!("loop runs at most twice and returns on second iteration")
    }

    pub(super) async fn notify(&mut self, payload: &Value) -> Result<()> {
        self.post_json(payload).await
    }

    pub(super) async fn request<F>(
        &mut self,
        id: u64,
        method: &str,
        payload: &Value,
        handle_server_request: F,
    ) -> Result<Value>
    where
        F: Fn(&str, &Value) -> Value,
    {
        self.post_json(payload).await?;
        let timeout = self.timeout;
        let server_name = self.server_name.clone();
        tokio::time::timeout(timeout, async {
            for _ in 0..MAX_INTERLEAVED_MESSAGES {
                let message = match self.incoming.recv().await {
                    Some(Ok(val)) => val,
                    Some(Err(err)) => return Err(err),
                    None => {
                        bail!("MCP SSE server '{server_name}' stream closed before replying to '{method}'")
                    }
                };
                if message.get("method").is_none() && message.get("id") == Some(&json!(id)) {
                    return extract_jsonrpc_result(&server_name, method, &message);
                }
                if let Some(req_method) = message.get("method").and_then(Value::as_str)
                    && let Some(req_id) = message.get("id")
                {
                    let reply = handle_server_request(req_method, req_id);
                    self.post_json(&reply).await?;
                }
            }
            bail!(
                "MCP SSE server '{server_name}' exceeded {MAX_INTERLEAVED_MESSAGES} messages without replying to '{method}'"
            )
        })
        .await
        .with_context(|| {
            format!(
                "MCP SSE server '{}' timed out after {}s on '{}'",
                self.server_name,
                timeout.as_secs(),
                method
            )
        })?
    }

    pub(super) async fn shutdown(self) {
        self.reader_task.abort();
    }
}

impl Drop for LegacySseTransport {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

fn resolve_sse_endpoint(base_url: &Url, raw_endpoint: &str) -> Result<String> {
    ensure!(
        !raw_endpoint.is_empty() && raw_endpoint.len() <= 2048,
        "MCP SSE endpoint event is empty or exceeds length bound"
    );
    let resolved = base_url
        .join(raw_endpoint)
        .context("MCP SSE endpoint event is not a valid URL")?;
    ensure!(
        matches!(resolved.scheme(), "http" | "https"),
        "MCP SSE endpoint must use http:// or https://"
    );
    // Reject cross-origin redirects from an SSE server so a compromised stream
    // cannot steer authenticated POST requests to an arbitrary third-party origin.
    ensure!(
        resolved.origin() == base_url.origin(),
        "MCP SSE endpoint origin must match the configured SSE server origin"
    );
    Ok(resolved.into())
}

async fn read_bounded_bytes(response: reqwest::Response, timeout: Duration) -> Result<Vec<u8>> {
    read_bounded_bytes_limit(response, timeout, MAX_FRAME_BYTES).await
}

async fn read_bounded_bytes_limit(
    response: reqwest::Response,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut buf = Vec::new();
    tokio::time::timeout(timeout, async {
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|err| {
                anyhow!(
                    "Failed reading MCP HTTP response body: {}",
                    redact::redact_secrets(&err.without_url().to_string())
                )
            })?;
            ensure!(
                buf.len().saturating_add(bytes.len()) <= max_bytes,
                "MCP HTTP response exceeded {max_bytes} byte limit"
            );
            buf.extend_from_slice(&bytes);
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Timed out reading MCP HTTP response body")??;
    Ok(buf)
}

async fn read_bounded_error_text(response: reqwest::Response, timeout: Duration) -> String {
    let mut stream = response.bytes_stream();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(timeout, async {
        while let Some(Ok(bytes)) = stream.next().await {
            let room = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
            if room == 0 {
                break;
            }
            let take = room.min(bytes.len());
            buf.extend_from_slice(&bytes[..take]);
            if buf.len() >= MAX_ERROR_BODY_BYTES {
                break;
            }
        }
    })
    .await;
    String::from_utf8_lossy(&buf).into_owned()
}

fn process_sse_message<F>(
    server_name: &str,
    method: &str,
    id: u64,
    data: &str,
    handle_server_request: &F,
    replies_to_send: &mut Vec<Value>,
    seen: &mut usize,
) -> Result<Option<Value>>
where
    F: Fn(&str, &Value) -> Value,
{
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    *seen += 1;
    ensure!(
        *seen <= MAX_INTERLEAVED_MESSAGES,
        "MCP server '{server_name}' exceeded {MAX_INTERLEAVED_MESSAGES} SSE events without replying to '{method}'"
    );
    let message: Value = serde_json::from_str(trimmed).with_context(|| {
        format!("MCP server '{server_name}' emitted invalid JSON-RPC event on '{method}'")
    })?;
    if message.get("method").is_none() && message.get("id") == Some(&json!(id)) {
        return Ok(Some(extract_jsonrpc_result(server_name, method, &message)?));
    }
    if let Some(req_method) = message.get("method").and_then(Value::as_str)
        && let Some(req_id) = message.get("id")
    {
        replies_to_send.push(handle_server_request(req_method, req_id));
    }
    Ok(None)
}

fn extract_jsonrpc_result(server_name: &str, method: &str, message: &Value) -> Result<Value> {
    if let Some(error) = message.get("error").filter(|v| !v.is_null()) {
        return Err(format_jsonrpc_error(server_name, method, error));
    }
    Ok(message.get("result").cloned().unwrap_or(Value::Null))
}

fn format_jsonrpc_error(server_name: &str, method: &str, error: &Value) -> anyhow::Error {
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32000);
    let msg = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown MCP error");
    let safe_msg = redact::redact_secrets(msg);
    anyhow!("MCP server '{server_name}' error on '{method}' (code {code}): {safe_msg}")
}
