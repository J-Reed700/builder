//! One configured model endpoint: HTTP transport, resolved credentials,
//! capability probes, and the retry policy. The wire format is delegated to
//! the profile's [`Protocol`], so every API shares the same guarantees.
use crate::models::{
    GateStatus, GateSwitchResult, ModelCatalog, merge_model_catalog, parse_gate_status,
};
use crate::protocol::{Options, Protocol};
use crate::{Event, OutputLimit, Provider, failure::Failure};
use anyhow::{Context, Result, bail, ensure};
use builder_core::{config::Profile, protocol::Message};
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_BODY_LIMIT: usize = 1024 * 1024;
const SWITCH_READ_TIMEOUT_SECS: u64 = 300;
const SWITCH_REQUEST_TIMEOUT_SECS: u64 = 330;

/// What one `/props` / `/gate/status` probe learned about a server.
#[derive(Clone, Copy, Debug)]
struct ServerProps {
    slots: Option<usize>,
    context: Option<usize>,
}

pub struct Endpoint {
    client: reqwest::Client,
    profile: Profile,
    headers: HeaderMap,
    protocol: Protocol,
    props: tokio::sync::OnceCell<Option<ServerProps>>,
    /// Derived requests (memory extraction) that must not spend their small
    /// output budget on hidden reasoning.
    suppress_thinking: bool,
}

impl Endpoint {
    /// The same endpoint, with thinking switched off where the protocol or
    /// server exposes the switch. Used for memory extraction, whose JSON
    /// budget hidden reasoning would otherwise consume.
    pub fn without_thinking(mut self) -> Self {
        self.suppress_thinking = true;
        self
    }
    pub fn new(profile: Profile) -> Result<Self> {
        profile.validate()?;
        let mut headers = HeaderMap::new();
        for (name, secret) in &profile.headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| anyhow::anyhow!("Invalid custom header name"))?;
            ensure!(
                !headers.contains_key(&name),
                "Duplicate custom header (names are case-insensitive)"
            );
            let mut value = HeaderValue::from_str(&secret.resolve()?).map_err(|_| {
                anyhow::anyhow!("Invalid custom header value; expected a single-line HTTP header")
            })?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        let protocol = Protocol::connect(&profile, &mut headers)?;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(profile.connect_timeout_secs))
            .read_timeout(Duration::from_secs(profile.idle_timeout_secs))
            .timeout(Duration::from_secs(profile.request_timeout_secs))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            profile,
            headers,
            protocol,
            props: tokio::sync::OnceCell::new(),
            suppress_thinking: false,
        })
    }
    pub fn profile(&self) -> &Profile {
        &self.profile
    }
    fn base_url(&self) -> Result<reqwest::Url> {
        let base = self.profile.base_url.trim_end_matches('/');
        reqwest::Url::parse(base).context("Invalid profile base_url")
    }
    fn root_url(&self) -> Result<reqwest::Url> {
        let base = self.profile.base_url.trim_end_matches('/');
        let root = base.strip_suffix("/v1").unwrap_or(base);
        reqwest::Url::parse(root).context("Invalid profile base_url")
    }
    fn append_segments(mut url: reqwest::Url, segments: &[&str]) -> Result<reqwest::Url> {
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("Profile base_url cannot contain path segments"))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }
    async fn read_bounded_bytes(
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
    async fn read_bounded_json(response: reqwest::Response, max_bytes: usize) -> Result<Value> {
        let bytes =
            Self::read_bounded_bytes(response, max_bytes, "Response exceeds size limit").await?;
        serde_json::from_slice(&bytes).context("Invalid response JSON")
    }
    fn request(&self, method: reqwest::Method, suffix: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, self.profile.endpoint(suffix))
            .headers(self.headers.clone())
    }
    /// The endpoint's model list (`GET /models`; both protocols serve it).
    pub async fn models(&self) -> Result<Value> {
        Ok(self
            .request(reqwest::Method::GET, "models")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
    async fn probe_json(&self, url: reqwest::Url) -> Option<Value> {
        tokio::time::timeout(PROBE_TIMEOUT, async {
            let response = self
                .client
                .get(url)
                .headers(self.headers.clone())
                .timeout(PROBE_TIMEOUT)
                .send()
                .await
                .ok()?
                .error_for_status()
                .ok()?;
            Self::read_bounded_json(response, PROBE_BODY_LIMIT)
                .await
                .ok()
        })
        .await
        .ok()?
    }
    /// `llama-gate` status (`GET {root}/gate/status`), bounded to 2 seconds.
    pub async fn gate_status(&self) -> Option<GateStatus> {
        if !self.protocol.has_server_extensions() {
            return None;
        }
        let url = Self::append_segments(self.root_url().ok()?, &["gate", "status"]).ok()?;
        let value = self.probe_json(url).await?;
        parse_gate_status(&value)
    }
    /// Fetches `/v1/models` and optional `/gate/status` concurrently and merges them.
    pub async fn discover_models(&self) -> Result<ModelCatalog> {
        let (models_result, gate) = tokio::join!(self.models(), self.gate_status());
        let raw_models = models_result?;
        Ok(merge_model_catalog(&raw_models, gate))
    }
    /// Resolves a model ID or alias via `GET {base_url}/models/{query}` (OpenAI-compatible only).
    pub async fn resolve_model(&self, query: &str) -> Option<String> {
        if !self.protocol.has_server_extensions() {
            return None;
        }
        let query = query.trim();
        if query.is_empty() || query == "." || query == ".." {
            return None;
        }
        let url = Self::append_segments(self.base_url().ok()?, &["models", query]).ok()?;
        let value = self.probe_json(url).await?;
        value
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }
    /// Triggers an explicit model swap on `llama-gate` (`POST {root}/gate/switch`).
    ///
    /// Returns `Ok(None)` when the endpoint does not expose `/gate/switch` (HTTP 404)
    /// or when the profile uses a protocol without server extensions.
    pub async fn switch_gate_model(&self, model: &str) -> Result<Option<GateSwitchResult>> {
        if !self.protocol.has_server_extensions() {
            return Ok(None);
        }
        let model = model.trim();
        ensure!(!model.is_empty(), "Model name cannot be empty");
        let url = Self::append_segments(self.root_url()?, &["gate", "switch"])?;
        let swap_client;
        let client = if self.profile.idle_timeout_secs < SWITCH_READ_TIMEOUT_SECS
            || self.profile.request_timeout_secs < SWITCH_REQUEST_TIMEOUT_SECS
        {
            swap_client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(self.profile.connect_timeout_secs))
                .read_timeout(Duration::from_secs(
                    self.profile.idle_timeout_secs.max(SWITCH_READ_TIMEOUT_SECS),
                ))
                .timeout(Duration::from_secs(
                    self.profile
                        .request_timeout_secs
                        .max(SWITCH_REQUEST_TIMEOUT_SECS),
                ))
                .redirect(reqwest::redirect::Policy::none())
                .build()?;
            &swap_client
        } else {
            &self.client
        };
        let response = client
            .post(url)
            .headers(self.headers.clone())
            .json(&json!({ "model": model }))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Gate switch request failed: {}", e.without_url()))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let bytes = Self::read_bounded_bytes(
            response,
            PROBE_BODY_LIMIT,
            "Gate switch response exceeds 1 MiB",
        )
        .await?;
        let parsed_json: Option<Value> = serde_json::from_slice(&bytes).ok();
        if !status.is_success() {
            let detail = parsed_json
                .as_ref()
                .and_then(|v| {
                    v.pointer("/error/message")
                        .and_then(Value::as_str)
                        .or_else(|| v.get("error").and_then(Value::as_str))
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("HTTP {status}"));
            let retry_hint = match (status, retry_after) {
                (reqwest::StatusCode::SERVICE_UNAVAILABLE, Some(ra)) => {
                    format!(" (retry after {ra}s)")
                }
                _ => String::new(),
            };
            bail!("Gate switch failed ({status}): {detail}{retry_hint}");
        }
        let value = parsed_json.context("Invalid JSON in gate switch response")?;
        let switch_status = value
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("Missing status in gate switch response")?
            .to_owned();
        let resolved_model = value
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("Missing model in gate switch response")?
            .to_owned();
        let live_id = value
            .get("live_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let elapsed_s = value
            .get("elapsed_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        Ok(Some(GateSwitchResult {
            status: switch_status,
            model: resolved_model,
            live_id,
            elapsed_s,
        }))
    }
    async fn probe_props_endpoint(&self) -> Option<(usize, Option<usize>)> {
        let mut url = Self::append_segments(self.root_url().ok()?, &["props"]).ok()?;
        url.query_pairs_mut()
            .append_pair("model", &self.profile.model);
        let response = self
            .client
            .get(url)
            .headers(self.headers.clone())
            .timeout(PROBE_TIMEOUT)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let value = Self::read_bounded_json(response, PROBE_BODY_LIMIT)
            .await
            .ok()?;
        let slots = usize::try_from(value.get("total_slots")?.as_u64()?).ok()?;
        if slots == 0 {
            return None;
        }
        let context = value
            .get("default_generation_settings")
            .and_then(|settings| settings.get("n_ctx"))
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n > 0);
        Some((slots, context))
    }
    // Probe once per connection, including unsupported/error responses. Strip only
    // the compatibility API suffix so reverse-proxy path prefixes are preserved.
    async fn discover_props(&self) -> Option<ServerProps> {
        if !self.protocol.has_server_extensions() {
            return None;
        }
        let (raw_props, gate) = tokio::join!(self.probe_props_endpoint(), self.gate_status());
        let (props_slots, props_context) = match raw_props {
            Some((slots, context)) => (Some(slots), context),
            None => (None, None),
        };
        if let Some(gate) = gate {
            let mismatch = !gate.switcher_models.is_empty()
                && gate.active_model.as_deref().is_some_and(|active| {
                    !self.profile.model.eq_ignore_ascii_case(active)
                        && (gate
                            .switcher_models
                            .iter()
                            .any(|m| m.eq_ignore_ascii_case(&self.profile.model))
                            || !gate
                                .backend_aliases
                                .iter()
                                .any(|alias| alias.eq_ignore_ascii_case(&self.profile.model)))
                });
            if mismatch {
                return gate.per_slot_context.map(|context| ServerProps {
                    slots: None,
                    context: Some(context),
                });
            }
            let context = match (props_context, gate.per_slot_context) {
                (Some(p), Some(g)) => Some(p.min(g)),
                (Some(p), None) => Some(p),
                (None, Some(g)) => Some(g),
                (None, None) => None,
            };
            let slots = gate.total_slots.or(props_slots);
            if slots.is_none() && context.is_none() {
                return None;
            }
            return Some(ServerProps { slots, context });
        }
        let slots = props_slots?;
        Some(ServerProps {
            slots: Some(slots),
            context: props_context,
        })
    }
    async fn props(&self) -> Option<ServerProps> {
        *self
            .props
            .get_or_init(|| async {
                tokio::time::timeout(PROBE_TIMEOUT, self.discover_props())
                    .await
                    .unwrap_or(None)
            })
            .await
    }
    /// A bounded, read-only embedding request. Never logs response bodies or credentials.
    pub async fn embed(&self, input: &str) -> Result<Vec<f32>> {
        ensure!(
            self.protocol.has_server_extensions(),
            "This profile's API has no embeddings endpoint; use a local or OpenAI-compatible embedding profile"
        );
        ensure!(
            !input.is_empty() && input.len() <= 8192,
            "Embedding input must be 1–8192 bytes"
        );
        let response = self
            .request(reqwest::Method::POST, "embeddings")
            .timeout(Duration::from_secs(8))
            .json(&json!({"model":self.profile.model,"input":input,"encoding_format":"float"}))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Embedding transport: {}", e.without_url()))?;
        ensure!(
            response.status().is_success(),
            "Embedding endpoint returned HTTP {}",
            response.status()
        );
        let bytes =
            Self::read_bounded_bytes(response, 512 * 1024, "Embedding response exceeds 512 KiB")
                .await?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid embedding response JSON"))?;
        let data = value["data"].as_array().context("Missing embedding data")?;
        ensure!(
            data.len() == 1 && data[0]["index"] == 0,
            "Expected exactly one indexed embedding"
        );
        let values = data[0]["embedding"]
            .as_array()
            .context("Embedding must be float values")?;
        let vector = values
            .iter()
            .map(|v| {
                v.as_f64()
                    .map(|f| f as f32)
                    .context("Invalid embedding value")
            })
            .collect::<Result<Vec<_>>>()?;
        builder_core::memory::validate_vector(&vector)?;
        Ok(vector)
    }
    async fn attempt(
        &self,
        body: &Value,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Message, Failure> {
        let response = self
            .request(reqwest::Method::POST, self.protocol.generate_path())
            .json(body)
            .send()
            .await
            .map_err(|e| Failure::transient(e.without_url().to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|s| s.to_str().ok())
                .and_then(|s| s.parse().ok());
            return Err(Failure::status(status, retry_after));
        }
        emit(Event::Activity(crate::Activity::Connected));
        self.protocol
            .decode(response, self.profile.stream, emit)
            .await
    }
    async fn respond(
        &self,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        json_mode: bool,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        let options = Options {
            max_output_tokens,
            json_mode,
            suppress_thinking: self.suppress_thinking,
            // Probe only when it can change the request.
            llama_cpp: self.suppress_thinking && self.props().await.is_some(),
        };
        let request = self
            .protocol
            .encode(&self.profile, messages, tools, &options)?;
        emit(Event::Prompt {
            bytes: request.prompt_bytes,
        });
        // Identical immutable request body on every attempt. Partial output never
        // enters the durable conversation and can never dispatch a tool.
        for number in 1..=self.profile.max_attempts {
            emit(Event::Attempt {
                number,
                maximum: self.profile.max_attempts,
            });
            match self.attempt(&request.body, emit).await {
                Ok(message) => return Ok(message),
                Err(failure) => {
                    if !failure.retry || number == self.profile.max_attempts {
                        if failure.output_limit {
                            return Err(OutputLimit.into());
                        }
                        bail!(
                            "{} (attempt {number}/{}). Conversation saved; resume to retry.",
                            failure.reason,
                            self.profile.max_attempts
                        );
                    }
                    let ceiling = (500u64 * 2u64.pow(number - 1)).min(30_000);
                    let jitter = rand::random_range(ceiling / 2..=ceiling);
                    let delay_ms = failure
                        .retry_after
                        .map(|s| s.saturating_mul(1000).min(300_000))
                        .unwrap_or(jitter);
                    emit(Event::Retry {
                        delay_ms,
                        reason: failure.reason,
                    });
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
        unreachable!("profile validates a nonzero attempt count")
    }
}

impl Provider for Endpoint {
    async fn parallel_capacity(&self) -> Option<usize> {
        self.props().await.and_then(|props| props.slots)
    }
    async fn context_capacity(&self) -> Option<usize> {
        self.props().await.and_then(|props| props.context)
    }
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.complete_with_budget(messages, tools, self.profile.max_output_tokens, emit)
            .await
    }
    async fn complete_with_budget(
        &self,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.respond(messages, tools, max_output_tokens, false, emit)
            .await
    }
    async fn complete_json(
        &self,
        messages: &[Message],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.respond(messages, &[], max_output_tokens, true, emit)
            .await
    }
}
