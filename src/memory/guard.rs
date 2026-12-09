//! Idle KV-cache and `llama-gate` model-swap guard for background LLM memory extraction.
//!
//! Background 30-second idle extraction must never:
//! 1. Evict an active foreground conversation's KV cache on a single-slot local GPU server.
//! 2. Trigger an unintended `llama-gate` model swap when the loaded model disagrees
//!    with the extraction profile's model, or queue behind an in-progress swap.
//!
//! Deterministic consolidation (`consolidate_memories`) always remains safe to run
//! even when LLM extraction is deferred.

use anyhow::{Context, Result};
use builder_core::config::{Api, Config, Profile};
use builder_provider::{Endpoint, GateStatus, Provider, gate};

/// Inputs evaluated by the pure KV-cache & swap guard policy.
#[derive(Debug, Clone)]
pub struct IdleExtractionGuardInput<'a> {
    pub profile: &'a Profile,
    pub gate: Option<&'a GateStatus>,
    pub probed_slots: Option<usize>,
    pub is_dedicated_profile: bool,
}

/// Outcome of the idle KV-cache & swap guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleExtractionDecision {
    Allow { reason: String },
    Defer { reason: String },
}

impl IdleExtractionDecision {
    pub fn should_extract(&self) -> bool {
        matches!(self, Self::Allow { .. })
    }

    pub fn reason(&self) -> &str {
        match self {
            Self::Allow { reason } | Self::Defer { reason } => reason,
        }
    }
}

/// Resolve the profile used for background memory extraction.
///
/// Returns `(profile, true)` when `config.memory.extraction_profile` selects a
/// dedicated profile, or `(active_profile, false)` when sharing the foreground
/// chat profile.
pub fn resolve_extraction_profile<'a>(
    config: &'a Config,
    active_profile: &'a Profile,
) -> Result<(&'a Profile, bool)> {
    let Some(name) = config
        .memory
        .extraction_profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok((active_profile, false));
    };
    let dedicated = config
        .profiles
        .get(name)
        .with_context(|| format!("Unknown memory.extraction_profile '{name}'"))?;
    dedicated.validate()?;
    Ok((dedicated, true))
}

/// Pure, unit-testable guard deciding whether background idle LLM extraction
/// is safe to invoke without evicting a single-slot KV cache or triggering a
/// `llama-gate` model swap.
pub fn evaluate_idle_extraction_guard(
    input: &IdleExtractionGuardInput<'_>,
) -> IdleExtractionDecision {
    // 1. Check `llama-gate` status first (even on a dedicated profile, hitting
    //    the same `llama-gate` with a mismatched model would still swap VRAM!).
    if let Some(gate_status) = input.gate {
        if let Some(target) = &gate_status.switching_to {
            return IdleExtractionDecision::Defer {
                reason: format!(
                    "llama-gate swap to '{target}' in progress; deferring idle LLM extraction"
                ),
            };
        }
        let explicit_mismatch = gate::is_model_mismatch(gate_status, &input.profile.model)
            || gate_status.active_model.as_deref().is_some_and(|active| {
                !active.eq_ignore_ascii_case(&input.profile.model)
                    && !gate_status
                        .backend_aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(&input.profile.model))
            });
        if explicit_mismatch {
            let loaded = gate_status.active_model.as_deref().unwrap_or("unknown");
            return IdleExtractionDecision::Defer {
                reason: format!(
                    "llama-gate active model '{loaded}' differs from extraction model '{}'; skipping idle LLM extraction to prevent unintended swap",
                    input.profile.model
                ),
            };
        }
        let slots = gate_status.total_slots.or(input.probed_slots);
        if !input.is_dedicated_profile && slots.unwrap_or(1) < 2 {
            return IdleExtractionDecision::Defer {
                reason: format!(
                    "single-slot llama-gate backend ({} slot); skipping idle LLM extraction to preserve active KV cache",
                    slots.unwrap_or(1)
                ),
            };
        }
        return IdleExtractionDecision::Allow {
            reason: format!(
                "llama-gate model matches ({} slot(s)); idle LLM extraction permitted",
                slots.unwrap_or(2)
            ),
        };
    }

    // 2. Cloud APIs and dedicated non-gate extraction profiles never share a
    //    local single-slot foreground KV cache.
    if input.is_dedicated_profile {
        return IdleExtractionDecision::Allow {
            reason: "dedicated memory extraction profile".into(),
        };
    }
    if input.profile.api == Api::Anthropic {
        return IdleExtractionDecision::Allow {
            reason: "cloud Anthropic API endpoint".into(),
        };
    }

    // 3. Direct llama.cpp / server advertising `/props` slot capacity.
    if let Some(slots) = input.probed_slots {
        if slots < 2 {
            return IdleExtractionDecision::Defer {
                reason: "single-slot local server (1 slot); skipping idle LLM extraction to preserve active KV cache"
                    .into(),
            };
        }
        return IdleExtractionDecision::Allow {
            reason: format!("multi-slot server ({slots} slots); idle LLM extraction permitted"),
        };
    }

    // 4. Generic OpenAI-compatible cloud or non-props endpoint.
    if !is_local_endpoint(&input.profile.base_url) {
        return IdleExtractionDecision::Allow {
            reason: "remote/cloud endpoint".into(),
        };
    }
    IdleExtractionDecision::Allow {
        reason: "endpoint advertised no single-slot or llama-gate constraint".into(),
    }
}

/// Probe live `llama-gate` status and server slot capacity for `provider` and
/// evaluate [`evaluate_idle_extraction_guard`].
pub async fn check_idle_extraction_guard(
    provider: &Endpoint,
    profile: &Profile,
    is_dedicated_profile: bool,
) -> IdleExtractionDecision {
    if profile.api == Api::Anthropic {
        return evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile,
            gate: None,
            probed_slots: None,
            is_dedicated_profile,
        });
    }
    let (gate_status, probed_slots) =
        tokio::join!(provider.gate_status(), provider.parallel_capacity());
    evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
        profile,
        gate: gate_status.as_ref(),
        probed_slots,
        is_dedicated_profile,
    })
}

fn is_local_endpoint(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url) else {
        return false;
    };
    match url.host() {
        Some(url::Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost") || host.ends_with(".local")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unique_local(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_profile(model: &str) -> Profile {
        Profile {
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: model.into(),
            ..Default::default()
        }
    }

    #[test]
    fn blocks_single_slot_local_and_mismatched_or_switching_gate() {
        let profile = local_profile("qwen4-35b-a3b");

        // Single-slot llama.cpp `/props` -> Defer.
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &profile,
            gate: None,
            probed_slots: Some(1),
            is_dedicated_profile: false,
        });
        assert!(!decision.should_extract(), "{decision:?}");

        // llama-gate active model mismatch (even with 2 slots!) -> Defer to avoid swap.
        let mismatch_gate = GateStatus {
            active_model: Some("qwen4-27b".into()),
            switching_to: None,
            switcher_models: vec!["qwen4-27b".into(), "qwen4-35b-a3b".into()],
            per_slot_context: Some(65536),
            total_slots: Some(2),
            backend_aliases: vec![],
        };
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &profile,
            gate: Some(&mismatch_gate),
            probed_slots: Some(2),
            is_dedicated_profile: false,
        });
        assert!(!decision.should_extract(), "{decision:?}");

        // llama-gate swap in progress -> Defer.
        let switching_gate = GateStatus {
            active_model: Some("qwen4-35b-a3b".into()),
            switching_to: Some("qwen4-27b".into()),
            switcher_models: vec!["qwen4-27b".into(), "qwen4-35b-a3b".into()],
            per_slot_context: Some(65536),
            total_slots: Some(2),
            backend_aliases: vec![],
        };
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &profile,
            gate: Some(&switching_gate),
            probed_slots: Some(2),
            is_dedicated_profile: false,
        });
        assert!(!decision.should_extract(), "{decision:?}");

        // llama-gate matching model, but single slot -> Defer.
        let single_slot_gate = GateStatus {
            active_model: Some("qwen4-35b-a3b".into()),
            switching_to: None,
            switcher_models: vec!["qwen4-27b".into(), "qwen4-35b-a3b".into()],
            per_slot_context: Some(65536),
            total_slots: Some(1),
            backend_aliases: vec![],
        };
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &profile,
            gate: Some(&single_slot_gate),
            probed_slots: Some(1),
            is_dedicated_profile: false,
        });
        assert!(!decision.should_extract(), "{decision:?}");
    }

    #[test]
    fn allows_multi_slot_matching_gate_cloud_and_dedicated_profile() {
        let profile = local_profile("qwen4-35b-a3b");

        // Multi-slot direct llama.cpp -> Allow.
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &profile,
            gate: None,
            probed_slots: Some(2),
            is_dedicated_profile: false,
        });
        assert!(decision.should_extract(), "{decision:?}");

        // Multi-slot llama-gate with matching loaded model -> Allow.
        let matching_gate = GateStatus {
            active_model: Some("qwen4-35b-a3b".into()),
            switching_to: None,
            switcher_models: vec!["qwen4-27b".into(), "qwen4-35b-a3b".into()],
            per_slot_context: Some(131072),
            total_slots: Some(2),
            backend_aliases: vec![],
        };
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &profile,
            gate: Some(&matching_gate),
            probed_slots: Some(2),
            is_dedicated_profile: false,
        });
        assert!(decision.should_extract(), "{decision:?}");

        // Cloud Anthropic -> Allow.
        let cloud = Profile {
            api: Api::Anthropic,
            base_url: builder_core::config::ANTHROPIC_BASE_URL.into(),
            model: "claude-sonnet-4-5".into(),
            ..Default::default()
        };
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &cloud,
            gate: None,
            probed_slots: None,
            is_dedicated_profile: false,
        });
        assert!(decision.should_extract(), "{decision:?}");

        // Dedicated non-gate local profile (even with 1 slot on its own endpoint) -> Allow.
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &profile,
            gate: None,
            probed_slots: Some(1),
            is_dedicated_profile: true,
        });
        assert!(decision.should_extract(), "{decision:?}");
    }
}
