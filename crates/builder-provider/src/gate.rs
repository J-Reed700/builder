//! Dedicated `llama-gate` wire protocol, status parsing, and `/gate/switch`
//! transport with typed errors and bounded retry/backoff.
use crate::failure::{extract_http_error_detail, parse_retry_after};
use anyhow::{Context, Result, ensure};
use reqwest::{StatusCode, header::HeaderMap};
use serde_json::{Value, json};
use std::time::Duration;

const SWITCH_READ_TIMEOUT_SECS: u64 = 300;
const SWITCH_REQUEST_TIMEOUT_SECS: u64 = 330;
const SWITCH_BODY_LIMIT: usize = 1024 * 1024;
const MAX_SWITCH_ATTEMPTS: u32 = 3;
const MAX_SWITCH_RETRY_DELAY_SECS: u64 = 60;

/// Snapshot of `llama-gate` capacity and switcher state from `GET /gate/status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateStatus {
    pub active_model: Option<String>,
    pub switching_to: Option<String>,
    pub switcher_models: Vec<String>,
    pub per_slot_context: Option<usize>,
    pub total_slots: Option<usize>,
    pub backend_aliases: Vec<String>,
}

impl GateStatus {
    /// Whether a swap to `model` would load it: the switcher offers it and it
    /// is not already the active model. The one decision behind a swap, so a
    /// caller that announces a swap and the swap itself cannot disagree.
    pub fn would_load(&self, model: &str) -> bool {
        let is = |candidate: &str| candidate.eq_ignore_ascii_case(model);
        !self.serves(model) && self.switcher_models.iter().any(|candidate| is(candidate))
    }

    /// Whether `model` is the one the switcher is serving now.
    pub fn serves(&self, model: &str) -> bool {
        self.active_model
            .as_deref()
            .is_some_and(|active| active.eq_ignore_ascii_case(model))
    }
}

/// Result of `POST /gate/switch` on `llama-gate`.
#[derive(Debug, Clone, PartialEq)]
pub struct GateSwitchResult {
    pub status: String,
    pub model: String,
    pub live_id: Option<String>,
    pub elapsed_s: f64,
}

/// Typed failure from `POST /gate/switch` so callers never string-match status codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateSwitchError {
    /// HTTP 400 — unknown or invalid model name rejected by `llama-gate`.
    InvalidModel { detail: String },
    /// Transient backend/gate unavailability (429/502/503/504) after retries.
    Unavailable {
        status: u16,
        detail: String,
        retry_after_secs: Option<u64>,
    },
    /// Non-retryable HTTP error status.
    Http { status: u16, detail: String },
    /// Network / transport failure.
    Transport { detail: String },
    /// Invalid or oversized response payload.
    Protocol { detail: String },
}

impl std::fmt::Display for GateSwitchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidModel { detail } => {
                write!(f, "Gate switch failed (400 Bad Request): {detail}")
            }
            Self::Unavailable {
                status,
                detail,
                retry_after_secs,
            } => {
                let retry_hint = retry_after_secs
                    .map(|ra| format!(" (retry after {ra}s)"))
                    .unwrap_or_default();
                write!(
                    f,
                    "Gate switch failed (HTTP {status}): {detail}{retry_hint}"
                )
            }
            Self::Http { status, detail } => {
                write!(f, "Gate switch failed (HTTP {status}): {detail}")
            }
            Self::Transport { detail } => write!(f, "Gate switch request failed: {detail}"),
            Self::Protocol { detail } => write!(f, "{detail}"),
        }
    }
}

impl std::error::Error for GateSwitchError {}

pub(crate) fn non_empty_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn positive_usize(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
}

pub(crate) fn contains_ci(items: &[String], target: &str) -> bool {
    items.iter().any(|item| item.eq_ignore_ascii_case(target))
}

fn push_unique_ci(items: &mut Vec<String>, candidate: String) {
    if !candidate.is_empty() && !contains_ci(items, &candidate) {
        items.push(candidate);
    }
}

/// Whether `target_model` disagrees with `gate.active_model` when `llama-gate`
/// manages a switcher. When true, the currently loaded backend's `per_slot_context`
/// and `total_slots` belong to a different model and must not be cached for `target_model`.
pub fn is_model_mismatch(gate: &GateStatus, target_model: &str) -> bool {
    !gate.switcher_models.is_empty()
        && gate.active_model.as_deref().is_some_and(|active| {
            !target_model.eq_ignore_ascii_case(active)
                && (contains_ci(&gate.switcher_models, target_model)
                    || !contains_ci(&gate.backend_aliases, target_model))
        })
}

/// Parses `GET /gate/status` JSON into [`GateStatus`].
///
/// Requires a `backends` array or `switcher` object so unrelated JSON objects
/// do not falsely match.
pub fn parse_gate_status(value: &Value) -> Option<GateStatus> {
    let backends = value.get("backends").and_then(Value::as_array);
    let switcher = value.get("switcher").and_then(Value::as_object);
    if backends.is_none() && switcher.is_none() {
        return None;
    }

    let active_model = switcher
        .and_then(|s| s.get("active_model"))
        .and_then(non_empty_str);
    let switching_to = switcher
        .and_then(|s| s.get("switching_to"))
        .and_then(non_empty_str);

    let mut switcher_models = Vec::new();
    if let Some(items) = switcher
        .and_then(|s| s.get("models"))
        .and_then(Value::as_array)
    {
        for item in items {
            if let Some(id) = non_empty_str(item) {
                push_unique_ci(&mut switcher_models, id);
            }
        }
    }

    let has_switcher = !switcher_models.is_empty() || active_model.is_some();
    let mut per_slot_context: Option<usize> = None;
    let mut slot_sum = 0usize;
    let mut backend_aliases = Vec::new();
    let mut switcher_backend_ids: Vec<u64> = Vec::new();

    if has_switcher && let Some(models) = value.get("models").and_then(Value::as_array) {
        for model in models {
            let aliases: Vec<String> = model
                .get("aliases")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(non_empty_str).collect())
                .unwrap_or_default();
            let matches_switcher = aliases.iter().any(|alias| {
                contains_ci(&switcher_models, alias)
                    || active_model
                        .as_deref()
                        .is_some_and(|active| active.eq_ignore_ascii_case(alias))
            });
            if matches_switcher {
                for alias in aliases {
                    push_unique_ci(&mut backend_aliases, alias);
                }
                if let Some(bids) = model.get("backends").and_then(Value::as_array) {
                    for bid in bids.iter().filter_map(Value::as_u64) {
                        if !switcher_backend_ids.contains(&bid) {
                            switcher_backend_ids.push(bid);
                        }
                    }
                }
            }
        }
    }

    if let Some(backends) = backends {
        let single_backend = backends.len() == 1;
        for backend in backends {
            if let Some(reported) = backend.get("reported_model").and_then(non_empty_str) {
                let backend_serves_switcher = !has_switcher
                    || single_backend
                    || backend
                        .get("id")
                        .and_then(Value::as_u64)
                        .is_some_and(|id| switcher_backend_ids.contains(&id))
                    || contains_ci(&switcher_models, &reported)
                    || active_model
                        .as_deref()
                        .is_some_and(|active| active.eq_ignore_ascii_case(&reported))
                    || contains_ci(&backend_aliases, &reported);
                if backend_serves_switcher {
                    push_unique_ci(&mut backend_aliases, reported);
                }
            }

            let is_up = backend.get("up").and_then(Value::as_bool) != Some(false);
            if !is_up {
                continue;
            }

            let slots_len = backend
                .get("slots")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            slot_sum = slot_sum.saturating_add(slots_len);

            let backend_per_slot = backend
                .pointer("/layout/per_slot")
                .and_then(positive_usize)
                .or_else(|| {
                    (slots_len == 1)
                        .then(|| backend.get("capacity").and_then(positive_usize))
                        .flatten()
                });
            if let Some(ctx) = backend_per_slot {
                per_slot_context = Some(per_slot_context.map_or(ctx, |min_ctx| min_ctx.min(ctx)));
            }
        }
    }

    if let Some(models) = value.get("models").and_then(Value::as_array) {
        for model in models {
            let Some(aliases) = model.get("aliases").and_then(Value::as_array) else {
                continue;
            };
            let collected: Vec<String> = aliases.iter().filter_map(non_empty_str).collect();
            let relevant = !has_switcher
                || collected.iter().any(|alias| {
                    contains_ci(&switcher_models, alias)
                        || active_model
                            .as_deref()
                            .is_some_and(|active| active.eq_ignore_ascii_case(alias))
                        || contains_ci(&backend_aliases, alias)
                });
            if relevant {
                for alias in collected {
                    push_unique_ci(&mut backend_aliases, alias);
                }
            }
        }
    }

    let total_slots = (slot_sum > 0).then_some(slot_sum);

    Some(GateStatus {
        active_model,
        switching_to,
        switcher_models,
        per_slot_context,
        total_slots,
        backend_aliases,
    })
}

pub(crate) struct SwitchTransport<'a> {
    pub client: &'a reqwest::Client,
    pub headers: &'a HeaderMap,
    pub connect_timeout_secs: u64,
    pub idle_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub max_attempts: u32,
}

/// Execute `POST {url}` for `llama-gate` model switching with bounded retry on
/// `429`/`502`/`503`/`504` honoring both delta-seconds and HTTP-date `Retry-After`.
pub(crate) async fn switch_model(
    transport: &SwitchTransport<'_>,
    url: reqwest::Url,
    model: &str,
) -> Result<Option<GateSwitchResult>> {
    let model = model.trim();
    ensure!(!model.is_empty(), "Model name cannot be empty");

    let swap_client;
    let client = if transport.idle_timeout_secs < SWITCH_READ_TIMEOUT_SECS
        || transport.request_timeout_secs < SWITCH_REQUEST_TIMEOUT_SECS
    {
        swap_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(transport.connect_timeout_secs))
            .read_timeout(Duration::from_secs(
                transport.idle_timeout_secs.max(SWITCH_READ_TIMEOUT_SECS),
            ))
            .timeout(Duration::from_secs(
                transport
                    .request_timeout_secs
                    .max(SWITCH_REQUEST_TIMEOUT_SECS),
            ))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        &swap_client
    } else {
        transport.client
    };

    let attempts = transport.max_attempts.clamp(1, MAX_SWITCH_ATTEMPTS);
    for attempt in 1..=attempts {
        let response = match client
            .post(url.clone())
            .headers(transport.headers.clone())
            .json(&json!({ "model": model }))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                if attempt < attempts {
                    let delay_ms = backoff_delay_ms(attempt, None);
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    continue;
                }
                return Err(GateSwitchError::Transport {
                    detail: err.without_url().to_string(),
                }
                .into());
            }
        };

        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }

        let retry_after_secs = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after);

        let bytes = read_bounded_bytes(response, SWITCH_BODY_LIMIT)
            .await
            .map_err(|err| GateSwitchError::Protocol {
                detail: err.to_string(),
            })?;

        if !status.is_success() {
            let detail =
                extract_http_error_detail(&bytes).unwrap_or_else(|| format!("HTTP {status}"));
            let retryable = matches!(status.as_u16(), 429 | 502 | 503 | 504);
            if retryable && attempt < attempts {
                let delay_ms = backoff_delay_ms(attempt, retry_after_secs);
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                continue;
            }
            if status == StatusCode::BAD_REQUEST {
                return Err(GateSwitchError::InvalidModel { detail }.into());
            }
            if retryable {
                return Err(GateSwitchError::Unavailable {
                    status: status.as_u16(),
                    detail,
                    retry_after_secs,
                }
                .into());
            }
            return Err(GateSwitchError::Http {
                status: status.as_u16(),
                detail,
            }
            .into());
        }

        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| GateSwitchError::Protocol {
                detail: "Invalid JSON in gate switch response".into(),
            })?;
        let switch_status = value
            .get("status")
            .and_then(non_empty_str)
            .context("Missing status in gate switch response")?;
        let resolved_model = value
            .get("model")
            .and_then(non_empty_str)
            .context("Missing model in gate switch response")?;
        let live_id = value.get("live_id").and_then(non_empty_str);
        let elapsed_s = value
            .get("elapsed_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);

        return Ok(Some(GateSwitchResult {
            status: switch_status,
            model: resolved_model,
            live_id,
            elapsed_s,
        }));
    }

    unreachable!("attempts is clamped to >= 1")
}

fn backoff_delay_ms(attempt: u32, retry_after_secs: Option<u64>) -> u64 {
    if let Some(secs) = retry_after_secs {
        return secs.min(MAX_SWITCH_RETRY_DELAY_SECS).saturating_mul(1000);
    }
    let ceiling = (500u64 * 2u64.pow(attempt.saturating_sub(1))).min(15_000);
    rand::random_range(ceiling / 2..=ceiling)
}

async fn read_bounded_bytes(response: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    use futures_util::StreamExt;
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| anyhow::anyhow!("Gate switch response stream failed"))?;
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= max_bytes,
            "Gate switch response exceeds 1 MiB"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_swap_would_load_only_an_offered_model_that_is_not_already_active() {
        let gate = GateStatus {
            active_model: Some("Parent".into()),
            switching_to: None,
            switcher_models: vec!["parent".into(), "child".into()],
            per_slot_context: None,
            total_slots: None,
            backend_aliases: vec![],
        };
        assert!(gate.would_load("CHILD"));
        assert!(!gate.would_load("parent"), "already active");
        assert!(!gate.would_load("other"), "not offered");
    }

    #[test]
    fn parse_gate_status_rejects_unrelated_json() {
        assert_eq!(parse_gate_status(&json!({})), None);
        assert_eq!(parse_gate_status(&json!({"status": "ok"})), None);
    }

    #[test]
    fn parse_gate_status_reads_live_llama_gate_payload() {
        let payload = json!({
            "backends": [{
                "build": "Strata 0.1.73",
                "capacity": 780288,
                "id": 0,
                "layout": {"kind": "split", "per_slot": 260096},
                "model": "default",
                "name": "default",
                "reported_model": "/mnt/nvme/strata-data/models/abliterated-UD-IQ3_XXS/Qwen3.8-Flash-Next-abliterated-UD-IQ3_XXS-00001-of-00004.gguf",
                "slots": [{"index": 0}, {"index": 1}, {"index": 2}],
                "up": true
            }],
            "models": [{
                "id": 0,
                "name": "default",
                "aliases": [
                    "qwen4-35b-a3b-ud-q6_k_xl",
                    "qwen3.8-flash-next-unsloth-custom-qwen3-8-flash-next-abliterated-ud-iq3-xx"
                ]
            }],
            "switcher": {
                "active_model": "qwen3.8-flash-next",
                "models": ["qwen4-35b-a3b-ud-q6_k_xl", "qwen3.8-flash-next"],
                "switching_to": null
            }
        });

        let parsed = parse_gate_status(&payload).expect("valid gate status");
        assert_eq!(parsed.active_model.as_deref(), Some("qwen3.8-flash-next"));
        assert_eq!(parsed.switching_to, None);
        assert_eq!(
            parsed.switcher_models,
            vec!["qwen4-35b-a3b-ud-q6_k_xl", "qwen3.8-flash-next"]
        );
        assert_eq!(parsed.per_slot_context, Some(260096));
        assert_eq!(parsed.total_slots, Some(3));
        assert!(
            parsed.backend_aliases.iter().any(|a| a
                == "qwen3.8-flash-next-unsloth-custom-qwen3-8-flash-next-abliterated-ud-iq3-xx")
        );
        assert!(!is_model_mismatch(&parsed, "qwen3.8-flash-next"));
        assert!(is_model_mismatch(&parsed, "qwen4-35b-a3b-ud-q6_k_xl"));
    }

    #[test]
    fn parse_gate_status_uses_minimum_per_slot_across_up_backends_and_single_slot_capacity_fallback()
     {
        let payload = json!({
            "backends": [
                {
                    "up": false,
                    "layout": {"per_slot": 1024},
                    "slots": [{"index": 0}]
                },
                {
                    "up": true,
                    "capacity": 65536,
                    "slots": [{"index": 0}],
                    "reported_model": "model-a"
                },
                {
                    "up": true,
                    "layout": {"per_slot": 131072},
                    "slots": [{"index": 0}, {"index": 1}],
                    "reported_model": "model-b"
                }
            ]
        });
        let parsed = parse_gate_status(&payload).unwrap();
        assert_eq!(parsed.per_slot_context, Some(65536));
        assert_eq!(parsed.total_slots, Some(3));
        assert_eq!(parsed.backend_aliases, vec!["model-a", "model-b"]);
    }
}
