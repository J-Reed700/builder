//! What an endpoint learns by asking its server: the llama.cpp `/props` slot
//! and context probe, the `llama-gate` status and model switch, and the
//! model-keyed cache that keeps transient answers out.

use super::Endpoint;
use crate::endpoint::gate::{
    GateStatus, GateSwitchResult, SwitchTransport, is_model_mismatch, parse_gate_status,
    switch_model,
};
use anyhow::Result;
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::time::Duration;

pub(super) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_BODY_LIMIT: usize = 1024 * 1024;

/// What one `/props` / `/gate/status` probe learned about a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ServerProps {
    pub(super) slots: Option<usize>,
    pub(super) context: Option<usize>,
}

/// Model-keyed cached probe result.
#[derive(Clone, Debug)]
pub(super) struct CachedProps {
    pub(super) model: String,
    pub(super) props: Option<ServerProps>,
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
pub(super) enum ProbeOutcome {
    /// Authoritative for the probed model; safe to cache under that model key.
    Resolved(Option<ServerProps>),
    /// Transient error or active-model mismatch during a lazy swap; do not cache.
    Transient,
}

impl Endpoint {
    /// Drop any cached `/props` + `/gate/status` capability snapshot so the next
    /// probe queries the server fresh.
    pub async fn invalidate_props(&self) {
        *self.props.write().await = None;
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
                return if matches!(response.status().as_u16(), 408 | 429 | 502 | 503 | 504) {
                    HttpProbe::Transient
                } else {
                    HttpProbe::Unsupported
                };
            }
            match Self::read_bounded_json(response, PROBE_BODY_LIMIT).await {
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
        let url = Self::append_segments(self.effective_root_url()?, &["gate", "switch"])?;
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

    pub(super) async fn probe_props_endpoint(
        &self,
        model: &str,
    ) -> HttpProbe<(usize, Option<usize>)> {
        let Ok(root) = self.effective_root_url() else {
            return HttpProbe::Unsupported;
        };
        let Ok(mut url) = Self::append_segments(root, &["props"]) else {
            return HttpProbe::Unsupported;
        };
        url.query_pairs_mut().append_pair("model", model);
        let value = match self.probe_json_status(url).await {
            HttpProbe::Ok(v) => v,
            HttpProbe::Unsupported => return HttpProbe::Unsupported,
            HttpProbe::Transient => return HttpProbe::Transient,
        };
        let Some(slots) = value
            .get("total_slots")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n > 0)
        else {
            return HttpProbe::Unsupported;
        };
        let context = value
            .get("default_generation_settings")
            .and_then(|settings| settings.get("n_ctx"))
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n > 0);
        HttpProbe::Ok((slots, context))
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
                    return ProbeOutcome::Transient;
                }
                if gate.switching_to.is_some()
                    && gate
                        .active_model
                        .as_deref()
                        .is_none_or(|active| !active.eq_ignore_ascii_case(model))
                {
                    return ProbeOutcome::Transient;
                }
                let (props_slots, props_context) = match raw_props {
                    HttpProbe::Ok((slots, context)) => (Some(slots), context),
                    HttpProbe::Unsupported | HttpProbe::Transient => (None, None),
                };
                let context = match (props_context, gate.per_slot_context) {
                    (Some(p), Some(g)) => Some(p.min(g)),
                    (Some(p), None) => Some(p),
                    (None, Some(g)) => Some(g),
                    (None, None) => None,
                };
                let slots = gate.total_slots.or(props_slots);
                if slots.is_none() && context.is_none() {
                    return ProbeOutcome::Resolved(None);
                }
                ProbeOutcome::Resolved(Some(ServerProps { slots, context }))
            }
            HttpProbe::Transient => ProbeOutcome::Transient,
            HttpProbe::Unsupported => match raw_props {
                HttpProbe::Ok((slots, context)) => ProbeOutcome::Resolved(Some(ServerProps {
                    slots: Some(slots),
                    context,
                })),
                HttpProbe::Unsupported => ProbeOutcome::Resolved(None),
                HttpProbe::Transient => ProbeOutcome::Transient,
            },
        }
    }

    pub(super) async fn props_for_model(&self, model: &str) -> Option<ServerProps> {
        {
            let guard = self.props.read().await;
            if let Some(cached) = guard.as_ref()
                && cached.model.eq_ignore_ascii_case(model)
            {
                return cached.props;
            }
        }
        let _probe_guard = self.probe_lock.lock().await;
        {
            let guard = self.props.read().await;
            if let Some(cached) = guard.as_ref()
                && cached.model.eq_ignore_ascii_case(model)
            {
                return cached.props;
            }
        }
        if self.ensure_local_ready().await.is_err() {
            return None;
        }
        let outcome = tokio::time::timeout(PROBE_TIMEOUT, self.discover_props(model))
            .await
            .unwrap_or(ProbeOutcome::Transient);
        match outcome {
            ProbeOutcome::Resolved(props) => {
                *self.props.write().await = Some(CachedProps {
                    model: model.to_owned(),
                    props,
                });
                props
            }
            ProbeOutcome::Transient => None,
        }
    }

    pub(super) async fn props(&self) -> Option<ServerProps> {
        let model = self.runtime().model;
        self.props_for_model(&model).await
    }
}
