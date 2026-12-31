//! What an endpoint learns by asking its server: the llama.cpp `/props` slot
//! and context probe, the `llama-gate` status and model switch, and the
//! bounded endpoint+model cache that keeps transient answers out.

use super::Endpoint;
use crate::endpoint::failure::retryable_status;
use crate::endpoint::gate::{
    GateStatus, GateSwitchResult, SwitchTransport, is_model_mismatch, parse_gate_status,
    switch_model,
};
use anyhow::Result;
use futures_util::StreamExt;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub(super) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const PROBE_BODY_LIMIT: usize = 1024 * 1024;
const PROPS_CACHE_CAPACITY: usize = 16;

/// Public hosted cloud API domains that never expose llama.cpp `/props` or
/// `llama-gate` `/gate/status` extensions. Skipping automatic capability probes
/// keeps secret `Authorization` and custom headers strictly on documented API
/// routes while still allowing localhost, LAN, and custom self-hosted gateways.
const KNOWN_CLOUD_VENDOR_DOMAINS: &[&str] = &[
    "openai.com",
    "anthropic.com",
    "googleapis.com",
    "openrouter.ai",
    "x.ai",
    "deepseek.com",
    "groq.com",
    "mistral.ai",
    "together.xyz",
    "fireworks.ai",
    "perplexity.ai",
    "cohere.com",
    "cerebras.ai",
];

pub(super) fn is_known_cloud_vendor_url(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    KNOWN_CLOUD_VENDOR_DOMAINS.iter().any(|domain| {
        host == *domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

/// What one `/props` / `/gate/status` probe learned about a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ServerProps {
    pub(crate) slots: Option<usize>,
    pub(crate) context: Option<usize>,
}

/// Shared parser for llama.cpp `/props` JSON payloads.
/// Preserves `n_ctx` when `total_slots` is absent, while rejecting payloads
/// whose `total_slots` field is present with an invalid/non-positive value.
pub(crate) fn parse_props_json(value: &Value) -> Option<ServerProps> {
    let slots = match value.get("total_slots") {
        None | Some(Value::Null) => None,
        Some(raw) => {
            let parsed = raw
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n > 0)?;
            Some(parsed)
        }
    };
    let context = value
        .pointer("/default_generation_settings/n_ctx")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0);
    (slots.is_some() || context.is_some()).then_some(ServerProps { slots, context })
}

/// Normalized `(endpoint, model)` key for cached server capability probes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PropsCacheKey {
    endpoint: String,
    model: String,
}

impl PropsCacheKey {
    fn new(endpoint: &str, model: &str) -> Self {
        Self {
            endpoint: endpoint.trim_end_matches('/').to_ascii_lowercase(),
            model: model.to_ascii_lowercase(),
        }
    }

    fn matches(&self, endpoint: &str, model: &str) -> bool {
        self.endpoint
            .eq_ignore_ascii_case(endpoint.trim_end_matches('/'))
            && self.model.eq_ignore_ascii_case(model)
    }
}

struct CachedPropsEntry {
    key: PropsCacheKey,
    props: Option<ServerProps>,
    last_used: AtomicU64,
}

/// Bounded LRU cache of `/props` + `/gate/status` capability probes keyed by
/// normalized `(endpoint, model)`. Multiple models served by one endpoint
/// (e.g. a main session and concurrent subagents) stay cached without evicting
/// each other.
#[derive(Default)]
pub(super) struct PropsCache {
    entries: Vec<CachedPropsEntry>,
    clock: AtomicU64,
}

impl PropsCache {
    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed).saturating_add(1)
    }

    pub(super) fn get(&self, endpoint: &str, model: &str) -> Option<Option<ServerProps>> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.key.matches(endpoint, model))?;
        entry.last_used.store(self.tick(), Ordering::Relaxed);
        Some(entry.props)
    }

    pub(super) fn insert(&mut self, endpoint: &str, model: &str, props: Option<ServerProps>) {
        let tick = self.tick();
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.key.matches(endpoint, model))
        {
            entry.props = props;
            entry.last_used.store(tick, Ordering::Relaxed);
            return;
        }
        let fresh = CachedPropsEntry {
            key: PropsCacheKey::new(endpoint, model),
            props,
            last_used: AtomicU64::new(tick),
        };
        if self.entries.len() < PROPS_CACHE_CAPACITY {
            self.entries.push(fresh);
            return;
        }
        if let Some((evict_idx, _)) = self
            .entries
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
        {
            self.entries[evict_idx] = fresh;
        }
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Outcome of a single HTTP capability probe.
pub(super) enum HttpProbe<T> {
    /// Valid, parsed response.
    Ok(T),
    /// Server responded definitively with an unsupported status or invalid schema.
    Unsupported,
    /// Timeout or transport error; must not be cached permanently.
    Transient,
}

/// Combined outcome of `/props` + `/gate/status` discovery for one model.
#[derive(Clone, Copy)]
pub(super) enum ProbeOutcome {
    /// Authoritative for the probed model; safe to cache under that model key.
    Resolved(Option<ServerProps>),
    /// Transient error or active-model mismatch during a lazy swap; do not cache.
    /// Holds what the half that did answer said about the probed model.
    Transient(Option<ServerProps>),
}

impl Endpoint {
    /// Drop any cached `/props` + `/gate/status` capability snapshot so the next
    /// probe queries the server fresh.
    pub async fn invalidate_props(&self) {
        self.probe_generation.fetch_add(1, Ordering::AcqRel);
        self.props.write().await.clear();
    }

    pub(super) async fn probe_json_status(&self, url: reqwest::Url) -> HttpProbe<Value> {
        let headers = self.effective_headers();
        let result = tokio::time::timeout(PROBE_TIMEOUT, async {
            let response = match self
                .transport
                .client
                .get(url)
                .headers(headers)
                .timeout(PROBE_TIMEOUT)
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(_) => return HttpProbe::Transient,
            };
            if !response.status().is_success() {
                return if retryable_status(response.status().as_u16()) {
                    HttpProbe::Transient
                } else {
                    HttpProbe::Unsupported
                };
            }
            let mut bytes = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let Ok(chunk) = chunk else {
                    return HttpProbe::Transient;
                };
                if bytes.len().saturating_add(chunk.len()) > PROBE_BODY_LIMIT {
                    return HttpProbe::Unsupported;
                }
                bytes.extend_from_slice(&chunk);
            }
            match serde_json::from_slice(&bytes) {
                Ok(value) => HttpProbe::Ok(value),
                Err(_) => HttpProbe::Unsupported,
            }
        })
        .await;
        match result {
            Ok(outcome) => outcome,
            Err(_) => HttpProbe::Transient,
        }
    }

    pub(super) async fn probe_gate_status(&self) -> HttpProbe<GateStatus> {
        if !self.transport.protocol.has_server_extensions() || self.is_managed_local() {
            return HttpProbe::Unsupported;
        }
        let Ok(root) = self.effective_root_url() else {
            return HttpProbe::Unsupported;
        };
        if is_known_cloud_vendor_url(&root) {
            return HttpProbe::Unsupported;
        }
        let Ok(url) = Self::append_segments(root, &["gate", "status"]) else {
            return HttpProbe::Unsupported;
        };
        match self.probe_json_status(url).await {
            HttpProbe::Ok(value) => match parse_gate_status(&value) {
                Some(status) => {
                    self.transport.gate_seen.store(true, Ordering::Relaxed);
                    HttpProbe::Ok(status)
                }
                None => HttpProbe::Unsupported,
            },
            HttpProbe::Unsupported => HttpProbe::Unsupported,
            HttpProbe::Transient => HttpProbe::Transient,
        }
    }

    /// `llama-gate` status (`GET {root}/gate/status`), bounded to 2 seconds.
    pub async fn gate_status(&self) -> Option<GateStatus> {
        match self.probe_gate_status().await {
            HttpProbe::Ok(status) => Some(status),
            HttpProbe::Unsupported | HttpProbe::Transient => None,
        }
    }

    /// Probe `llama-gate` before an explicit model switch, distinguishing a
    /// server without a gate (`Ok(None)`) from a transient probe failure. When
    /// `require_known_gate` is true (or this endpoint already saw a gate), a
    /// transient error is returned as `Err` instead of silently skipping the
    /// swap.
    pub async fn probe_gate_for_switch(
        &self,
        require_known_gate: bool,
    ) -> Result<Option<GateStatus>> {
        match self.probe_gate_status().await {
            HttpProbe::Ok(status) => Ok(Some(status)),
            HttpProbe::Unsupported => Ok(None),
            HttpProbe::Transient
                if require_known_gate || self.transport.gate_seen.load(Ordering::Relaxed) =>
            {
                anyhow::bail!("llama-gate did not report which model it is serving")
            }
            HttpProbe::Transient => Ok(None),
        }
    }

    /// Triggers an explicit model swap on `llama-gate` (`POST {root}/gate/switch`),
    /// retrying transiently on `429`/`502`/`503`/`504` and invalidating cached props
    /// upon completion.
    ///
    /// Returns `Ok(None)` when the endpoint does not expose `/gate/switch` (HTTP 404)
    /// or when the profile uses a protocol without server extensions.
    pub async fn switch_gate_model(&self, model: &str) -> Result<Option<GateSwitchResult>> {
        if !self.transport.protocol.has_server_extensions() || self.is_managed_local() {
            return Ok(None);
        }
        let root = self.effective_root_url()?;
        if is_known_cloud_vendor_url(&root) {
            return Ok(None);
        }
        let url = Self::append_segments(root, &["gate", "switch"])?;
        let runtime = self.runtime();
        let headers = self.effective_headers();
        let transport = SwitchTransport {
            client: self
                .transport
                .swap_client
                .as_ref()
                .unwrap_or(&self.transport.client),
            headers: &headers,
            max_attempts: runtime.max_attempts,
        };
        let result = switch_model(&transport, url, model).await?;
        if result.is_some() {
            self.invalidate_props().await;
        }
        Ok(result)
    }

    pub(super) async fn probe_props_endpoint(&self, model: &str) -> HttpProbe<ServerProps> {
        let Ok(root) = self.effective_root_url() else {
            return HttpProbe::Unsupported;
        };
        if is_known_cloud_vendor_url(&root) {
            return HttpProbe::Unsupported;
        }
        let Ok(mut url) = Self::append_segments(root, &["props"]) else {
            return HttpProbe::Unsupported;
        };
        url.query_pairs_mut().append_pair("model", model);
        let value = match self.probe_json_status(url).await {
            HttpProbe::Ok(v) => v,
            HttpProbe::Unsupported => return HttpProbe::Unsupported,
            HttpProbe::Transient => return HttpProbe::Transient,
        };
        match parse_props_json(&value) {
            Some(props) => HttpProbe::Ok(props),
            None => HttpProbe::Unsupported,
        }
    }

    // Probe server capabilities for `model`. Never cache transient timeouts or
    // `llama-gate` active-model mismatches (a lazy swap has not loaded `model` yet).
    pub(super) async fn discover_props(&self, model: &str) -> ProbeOutcome {
        if !self.transport.protocol.has_server_extensions() {
            return ProbeOutcome::Resolved(None);
        }
        let (raw_props, gate) =
            tokio::join!(self.probe_props_endpoint(model), self.probe_gate_status());
        match gate {
            HttpProbe::Ok(gate) => {
                if is_model_mismatch(&gate, model) {
                    return ProbeOutcome::Transient(None);
                }
                if gate.switching_to.is_some()
                    && gate
                        .active_model
                        .as_deref()
                        .is_none_or(|active| !active.eq_ignore_ascii_case(model))
                {
                    return ProbeOutcome::Transient(None);
                }
                let props_failed = matches!(raw_props, HttpProbe::Transient);
                let (props_slots, props_context) = match raw_props {
                    HttpProbe::Ok(props) => (props.slots, props.context),
                    HttpProbe::Unsupported | HttpProbe::Transient => (None, None),
                };
                let context = match (props_context, gate.per_slot_context) {
                    (Some(p), Some(g)) => Some(p.min(g)),
                    (Some(p), None) => Some(p),
                    (None, Some(g)) => Some(g),
                    (None, None) => None,
                };
                let slots = gate.total_slots.or(props_slots);
                let known = (slots.is_some() || context.is_some())
                    .then_some(ServerProps { slots, context });
                if props_failed {
                    ProbeOutcome::Transient(known)
                } else {
                    ProbeOutcome::Resolved(known)
                }
            }
            HttpProbe::Transient => ProbeOutcome::Transient(None),
            HttpProbe::Unsupported => match raw_props {
                HttpProbe::Ok(props) => ProbeOutcome::Resolved(Some(props)),
                HttpProbe::Unsupported => ProbeOutcome::Resolved(None),
                HttpProbe::Transient => ProbeOutcome::Transient(None),
            },
        }
    }

    /// What is known about the server for `model`, asking it unless an
    /// earlier answer is cached.
    pub(super) async fn probe_props(&self, model: &str) -> ProbeOutcome {
        let endpoint_key = self.effective_base_url_str();
        if let Some(cached) = self.props.read().await.get(&endpoint_key, model) {
            return ProbeOutcome::Resolved(cached);
        }
        let _probe_guard = self.probe_lock.lock().await;
        let endpoint_key = self.effective_base_url_str();
        if let Some(cached) = self.props.read().await.get(&endpoint_key, model) {
            return ProbeOutcome::Resolved(cached);
        }
        if self.ensure_local_ready().await.is_err() {
            return ProbeOutcome::Transient(None);
        }
        let endpoint_key = self.effective_base_url_str();
        let generation = self.probe_generation.load(Ordering::Acquire);
        let outcome = tokio::time::timeout(PROBE_TIMEOUT, self.discover_props(model))
            .await
            .unwrap_or(ProbeOutcome::Transient(None));
        if let ProbeOutcome::Resolved(props) = outcome {
            let mut guard = self.props.write().await;
            if self.probe_generation.load(Ordering::Acquire) == generation {
                guard.insert(&endpoint_key, model, props);
            }
        }
        outcome
    }

    pub(super) async fn props_for_model(&self, model: &str) -> Option<ServerProps> {
        match self.probe_props(model).await {
            ProbeOutcome::Resolved(props) | ProbeOutcome::Transient(props) => props,
        }
    }

    pub(super) async fn props(&self) -> Option<ServerProps> {
        let model = self.runtime().model;
        self.props_for_model(&model).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::Profile;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering as AtomicOrdering},
    };

    #[test]
    fn cloud_vendor_probe_guard_blocks_public_vendors_and_allows_local_and_custom_hosts() {
        for blocked in [
            "https://api.openai.com/v1",
            "https://api.anthropic.com/v1",
            "https://generativelanguage.googleapis.com/v1beta",
            "https://openrouter.ai/api/v1",
            "https://api.x.ai/v1",
            "https://api.deepseek.com/v1",
            "https://api.groq.com/openai/v1",
            "https://api.mistral.ai/v1",
        ] {
            let url = reqwest::Url::parse(blocked).unwrap();
            assert!(is_known_cloud_vendor_url(&url), "should skip {blocked}");
        }
        for allowed in [
            "http://127.0.0.1:8080/v1",
            "http://localhost:11434/v1",
            "https://gate.example.com/v1",
            "https://my-openai.internal.example/v1",
        ] {
            let url = reqwest::Url::parse(allowed).unwrap();
            assert!(!is_known_cloud_vendor_url(&url), "should allow {allowed}");
        }
    }

    #[test]
    fn props_cache_keys_by_endpoint_and_model_and_evicts_lru_past_capacity() {
        let mut cache = PropsCache::default();
        let props = |ctx| {
            Some(ServerProps {
                slots: Some(2),
                context: Some(ctx),
            })
        };

        // Same model on two different endpoints do not collide.
        cache.insert("http://host-a:8080/v1/", "qwen3", props(8192));
        cache.insert("http://host-b:8080/v1", "qwen3", props(32768));
        assert_eq!(
            cache.get("http://host-a:8080/v1", "QWEN3"),
            Some(props(8192))
        );
        assert_eq!(
            cache.get("http://host-b:8080/v1/", "qwen3"),
            Some(props(32768))
        );

        // Fill up to capacity, touch the earliest entry so it stays hot, then
        // insert one more to confirm the true LRU entry is evicted.
        cache.clear();
        for idx in 0..PROPS_CACHE_CAPACITY {
            cache.insert(
                "http://127.0.0.1:8080/v1",
                &format!("m{idx}"),
                props(1000 + idx),
            );
        }
        assert_eq!(cache.len(), PROPS_CACHE_CAPACITY);
        assert_eq!(
            cache.get("http://127.0.0.1:8080/v1", "m0"),
            Some(props(1000))
        );
        cache.insert("http://127.0.0.1:8080/v1", "m_new", props(9999));
        assert_eq!(cache.len(), PROPS_CACHE_CAPACITY);
        assert_eq!(
            cache.get("http://127.0.0.1:8080/v1", "m0"),
            Some(props(1000)),
            "recently read entry must stay cached"
        );
        assert_eq!(
            cache.get("http://127.0.0.1:8080/v1", "m1"),
            None,
            "least recently used entry must be evicted"
        );
        assert_eq!(
            cache.get("http://127.0.0.1:8080/v1", "m_new"),
            Some(props(9999))
        );
    }

    #[tokio::test]
    async fn two_models_on_same_endpoint_coexist_in_props_cache_without_thrashing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let props_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = props_hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(12) {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = if path.starts_with("/props") {
                    hits_clone.fetch_add(1, AtomicOrdering::SeqCst);
                    if path.contains("model=subagent-model") {
                        (
                            "200 OK",
                            r#"{"total_slots":4,"default_generation_settings":{"n_ctx":16384}}"#,
                        )
                    } else {
                        (
                            "200 OK",
                            r#"{"total_slots":2,"default_generation_settings":{"n_ctx":65536}}"#,
                        )
                    }
                } else {
                    ("404 Not Found", "{}")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let mut endpoint = Endpoint::new(Profile {
            base_url: format!("http://{addr}/v1"),
            model: "main-model".into(),
            ..Profile::default()
        })
        .unwrap();

        let main_props = endpoint.props_for_model("main-model").await;
        let sub_props = endpoint.props_for_model("subagent-model").await;
        assert_eq!(
            main_props,
            Some(ServerProps {
                slots: Some(2),
                context: Some(65536),
            })
        );
        assert_eq!(
            sub_props,
            Some(ServerProps {
                slots: Some(4),
                context: Some(16384),
            })
        );
        assert_eq!(props_hits.load(AtomicOrdering::SeqCst), 2);

        // Alternating queries between both models hit the cache with zero extra HTTP probes.
        assert_eq!(endpoint.props_for_model("MAIN-MODEL").await, main_props);
        assert_eq!(endpoint.props_for_model("subagent-model").await, sub_props);
        assert_eq!(endpoint.props_for_model("main-model").await, main_props);
        assert_eq!(props_hits.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(endpoint.props.read().await.len(), 2);

        // Reconfiguring to another model on the SAME endpoint preserves the
        // `(endpoint, model)` cache entries so concurrent subagents don't thrash.
        endpoint
            .reconfigure_in_place(&Profile {
                base_url: format!("http://{addr}/v1"),
                model: "subagent-model".into(),
                ..Profile::default()
            })
            .await
            .unwrap();
        assert_eq!(endpoint.props.read().await.len(), 2);

        // Reconfiguring to a DIFFERENT endpoint (rebuilding transport) clears props.
        endpoint
            .reconfigure_in_place(&Profile {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "other-model".into(),
                ..Profile::default()
            })
            .await
            .unwrap();
        assert!(endpoint.props.read().await.is_empty());
    }

    #[tokio::test]
    async fn transient_props_500_beside_gate_ok_is_not_cached() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let props_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = props_hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(8) {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = if path.starts_with("/gate/status") {
                    (
                        "200 OK",
                        r#"{"backends":[{"up":true,"reported_model":"m1","layout":{"per_slot":32768},"slots":[{},{}]}]}"#,
                    )
                } else if path.starts_with("/props") {
                    let hit = hits_clone.fetch_add(1, AtomicOrdering::SeqCst);
                    if hit == 0 {
                        ("500 Internal Server Error", r#"{"error":"busy"}"#)
                    } else {
                        (
                            "200 OK",
                            r#"{"total_slots":2,"default_generation_settings":{"n_ctx":16384}}"#,
                        )
                    }
                } else {
                    ("404 Not Found", "{}")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let endpoint = Endpoint::new(Profile {
            base_url: format!("http://{addr}/v1"),
            model: "m1".into(),
            ..Profile::default()
        })
        .unwrap();

        // First probe sees /props 500 -> transient: what the gate said is used
        // for now, but the partial result is NOT cached.
        assert_eq!(
            endpoint.props_for_model("m1").await,
            Some(ServerProps {
                slots: Some(2),
                context: Some(32768)
            })
        );
        assert!(endpoint.props.read().await.is_empty());

        // Second probe succeeds and merges min(16384, 32768) = 16384.
        let props = endpoint.props_for_model("m1").await.unwrap();
        assert_eq!(props.context, Some(16384));
        assert_eq!(props.slots, Some(2));
        assert_eq!(props_hits.load(AtomicOrdering::SeqCst), 2);
    }

    #[tokio::test]
    async fn invalidate_props_generation_prevents_stale_write_after_invalidation() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
        std::thread::spawn(move || {
            for stream in listener.incoming().take(4) {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                if path.starts_with("/props") {
                    if let Some(tx) = started_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                        let _ = release_rx.recv();
                    }
                    let body = r#"{"total_slots":4,"default_generation_settings":{"n_ctx":8192}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                }
            }
        });

        let endpoint = Arc::new(
            Endpoint::new(Profile {
                base_url: format!("http://{addr}/v1"),
                model: "m1".into(),
                ..Profile::default()
            })
            .unwrap(),
        );
        let probe_ep = endpoint.clone();
        let probe_task = tokio::spawn(async move { probe_ep.props_for_model("m1").await });
        started_rx.await.unwrap();
        endpoint.invalidate_props().await;
        let _ = release_tx.send(());
        let _ = probe_task.await.unwrap();
        // Because invalidate_props bumped generation while the probe was in flight,
        // the stale probe result must NOT be stored in the cache.
        assert!(endpoint.props.read().await.is_empty());
    }
}
