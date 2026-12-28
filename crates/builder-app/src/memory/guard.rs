//! Idle KV-cache and `llama-gate` model-swap guard for background LLM memory extraction.
//!
//! Background 30-second idle extraction must never:
//! 1. Evict an active foreground conversation's KV cache on a server that
//!    advertises a single slot (`llama-gate` slot count, or `/props` on a direct
//!    llama.cpp server). A server that advertises no capacity is assumed able to
//!    run a second request: capacity cannot be told from a multi-slot vLLM,
//!    Ollama or LM Studio server, and deferring would disable extraction on all
//!    of them.
//! 2. Trigger an unintended `llama-gate` model swap when the loaded model disagrees
//!    with the extraction profile's model, or queue behind an in-progress swap.
//!
//! An extraction profile on its own endpoint is never the foreground's KV cache;
//! one that points at the foreground's endpoint is guarded exactly like it.
//!
//! Vector indexing makes no model request and still runs when LLM extraction is
//! deferred.

use anyhow::Result;
use builder_config::Profile;
use builder_provider::{GateStatus, Provider, is_model_mismatch};
use std::net::{Ipv4Addr, Ipv6Addr};
use url::{Host, Url};

/// Inputs evaluated by the pure KV-cache & swap guard policy.
#[derive(Debug, Clone)]
pub struct IdleExtractionGuardInput<'a> {
    pub profile: &'a Profile,
    pub gate: Option<&'a GateStatus>,
    pub probed_slots: Option<usize>,
    /// The profile talks to a different server than the foreground chat
    /// profile, so extraction cannot evict the foreground's KV cache.
    pub separate_endpoint: bool,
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

/// Resolve the profile used for background memory extraction: `named`, the
/// profile `memory.extraction_profile` names as the session derives it
/// ([`builder_config::Stack::extraction_target`]), else `utility`, the
/// profile utility calls run on (`routing.small`, or the foreground's own when
/// none is set).
///
/// Returns `(profile, true)` when that profile is on a different endpoint
/// than `foreground`, and `(profile, false)` when extraction shares the
/// foreground's server.
pub fn resolve_extraction_profile<'a>(
    named: Option<&'a Profile>,
    foreground: &Profile,
    utility: &'a Profile,
) -> Result<(&'a Profile, bool)> {
    let chosen = named.unwrap_or(utility);
    chosen.validate_effective()?;
    Ok((
        chosen,
        !same_endpoint(&chosen.base_url, &foreground.base_url),
    ))
}

/// Whether two base URLs reach the same server: the same scheme, host, port
/// and path once normalized. Scheme and host are case-insensitive, `localhost`,
/// `127.0.0.1` and `::1` are one host, a missing port is the scheme's default,
/// and a trailing slash means nothing. The path is case-sensitive. Text that
/// is not a URL is compared as written, minus a trailing slash.
fn same_endpoint(a: &str, b: &str) -> bool {
    match (endpoint_key(a), endpoint_key(b)) {
        (Some(a_key), Some(b_key)) => a_key == b_key,
        _ => a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/'),
    }
}

fn endpoint_key(raw: &str) -> Option<(String, String, u16, String)> {
    let url = Url::parse(raw.trim()).ok()?;
    let host = match url.host()? {
        Host::Domain("localhost") => "localhost".to_owned(),
        Host::Ipv4(ip) if ip == Ipv4Addr::LOCALHOST => "localhost".to_owned(),
        Host::Ipv6(ip) if ip == Ipv6Addr::LOCALHOST => "localhost".to_owned(),
        other => other.to_string(),
    };
    Some((
        url.scheme().to_owned(),
        host,
        url.port_or_known_default()?,
        url.path().trim_end_matches('/').to_owned(),
    ))
}

/// Pure, unit-testable guard deciding whether background idle LLM extraction
/// is safe to invoke without evicting a single-slot KV cache or triggering a
/// `llama-gate` model swap.
pub fn evaluate_idle_extraction_guard(
    input: &IdleExtractionGuardInput<'_>,
) -> IdleExtractionDecision {
    // 1. Check `llama-gate` status first: even on a dedicated profile, asking
    //    the same `llama-gate` for a model that is not loaded would swap VRAM.
    if let Some(gate_status) = input.gate {
        if let Some(target) = &gate_status.switching_to {
            return IdleExtractionDecision::Defer {
                reason: format!(
                    "llama-gate swap to '{target}' in progress; deferring idle LLM extraction"
                ),
            };
        }
        if is_model_mismatch(gate_status, &input.profile.model) {
            let loaded = gate_status.active_model.as_deref().unwrap_or("unknown");
            return IdleExtractionDecision::Defer {
                reason: format!(
                    "llama-gate active model '{loaded}' differs from extraction model '{}'; skipping idle LLM extraction to prevent unintended swap",
                    input.profile.model
                ),
            };
        }
        let slots = gate_status.total_slots.or(input.probed_slots);
        if !input.separate_endpoint && slots.unwrap_or(1) < 2 {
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

    // 2. A separate endpoint, or a cloud API, never shares the foreground's
    //    local single-slot KV cache.
    if input.separate_endpoint {
        return IdleExtractionDecision::Allow {
            reason: "extraction profile has its own endpoint".into(),
        };
    }
    if !input.profile.api.has_server_extensions() {
        return IdleExtractionDecision::Allow {
            reason: format!(
                "{} API has no local server cache to evict",
                input.profile.api
            ),
        };
    }

    // 3. A server that advertises its slot count (llama.cpp `/props`).
    match input.probed_slots {
        Some(slots) if slots < 2 => IdleExtractionDecision::Defer {
            reason: "single-slot server (1 slot); skipping idle LLM extraction to preserve active KV cache"
                .into(),
        },
        Some(slots) => IdleExtractionDecision::Allow {
            reason: format!("multi-slot server ({slots} slots); idle LLM extraction permitted"),
        },
        None => IdleExtractionDecision::Allow {
            reason: "server advertised no slot limit".into(),
        },
    }
}

/// Probe live `llama-gate` status and server slot capacity for `provider` and
/// evaluate [`evaluate_idle_extraction_guard`].
pub async fn check_idle_extraction_guard<P: Provider>(
    provider: &P,
    profile: &Profile,
    separate_endpoint: bool,
) -> IdleExtractionDecision {
    if !profile.api.has_server_extensions() {
        return evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile,
            gate: None,
            probed_slots: None,
            separate_endpoint,
        });
    }
    let (gate_status, probed_slots) =
        tokio::join!(provider.gate_status(), provider.parallel_capacity());
    evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
        profile,
        gate: gate_status.as_ref(),
        probed_slots,
        separate_endpoint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::Api;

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
            separate_endpoint: false,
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
            separate_endpoint: false,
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
            separate_endpoint: false,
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
            separate_endpoint: false,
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
            separate_endpoint: false,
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
            separate_endpoint: false,
        });
        assert!(decision.should_extract(), "{decision:?}");

        // Cloud Anthropic -> Allow.
        let cloud = Profile {
            api: Api::Anthropic,
            base_url: builder_config::ANTHROPIC_BASE_URL.into(),
            model: "claude-sonnet-4-5".into(),
            ..Default::default()
        };
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &cloud,
            gate: None,
            probed_slots: None,
            separate_endpoint: false,
        });
        assert!(decision.should_extract(), "{decision:?}");

        // Dedicated non-gate local profile (even with 1 slot on its own endpoint) -> Allow.
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &profile,
            gate: None,
            probed_slots: Some(1),
            separate_endpoint: true,
        });
        assert!(decision.should_extract(), "{decision:?}");
    }

    #[test]
    fn every_api_with_no_server_extensions_is_allowed_on_the_same_grounds() {
        for api in [Api::Anthropic, Api::Gemini, Api::OpenAiResponses] {
            let profile = Profile {
                api,
                ..local_profile("any")
            };
            let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
                profile: &profile,
                gate: None,
                probed_slots: None,
                separate_endpoint: false,
            });
            assert_eq!(
                decision.reason(),
                format!("{api} API has no local server cache to evict")
            );
        }
        let local = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &local_profile("any"),
            gate: None,
            probed_slots: None,
            separate_endpoint: false,
        });
        assert!(
            local.reason().contains("advertised no slot limit"),
            "{local:?}"
        );
    }

    #[test]
    fn an_extraction_profile_on_the_foreground_endpoint_is_guarded_like_it() {
        let foreground = local_profile("qwen4-35b-a3b");
        // Same server, spelled differently, with a different model.
        let extractor = Profile {
            base_url: "HTTP://127.0.0.1:8080/v1/".into(),
            ..local_profile("qwen4-8b")
        };
        let elsewhere = Profile {
            base_url: "http://10.0.0.9:8080/v1".into(),
            ..local_profile("qwen4-8b")
        };

        let (shared, separate) =
            resolve_extraction_profile(Some(&extractor), &foreground, &foreground).unwrap();
        assert!(!separate);
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: shared,
            gate: None,
            probed_slots: Some(1),
            separate_endpoint: separate,
        });
        assert!(!decision.should_extract(), "{decision:?}");

        let (other, separate) =
            resolve_extraction_profile(Some(&elsewhere), &foreground, &foreground).unwrap();
        assert!(separate);
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: other,
            gate: None,
            probed_slots: Some(1),
            separate_endpoint: separate,
        });
        assert!(decision.should_extract(), "{decision:?}");
    }

    #[test]
    fn extraction_uses_the_utility_profile_unless_an_extraction_profile_is_named() {
        let foreground = local_profile("qwen4-35b-a3b");
        let utility = Profile {
            base_url: "http://10.0.0.9:8080/v1".into(),
            ..local_profile("qwen4-8b")
        };
        let (chosen, separate) = resolve_extraction_profile(None, &foreground, &utility).unwrap();
        assert_eq!(chosen.model, "qwen4-8b");
        assert!(
            separate,
            "the utility target is guarded as its own endpoint"
        );

        let named = local_profile("named-model");
        let (chosen, _) = resolve_extraction_profile(Some(&named), &foreground, &utility).unwrap();
        assert_eq!(chosen.model, "named-model");
    }

    #[test]
    fn a_gate_that_cannot_swap_models_never_reports_a_mismatch() {
        // No switcher models: the gate has nothing to swap to.
        let gate = GateStatus {
            active_model: Some("qwen4-27b".into()),
            switching_to: None,
            switcher_models: vec![],
            per_slot_context: None,
            total_slots: Some(2),
            backend_aliases: vec![],
        };
        let decision = evaluate_idle_extraction_guard(&IdleExtractionGuardInput {
            profile: &local_profile("qwen4-35b-a3b"),
            gate: Some(&gate),
            probed_slots: None,
            separate_endpoint: false,
        });
        assert!(decision.should_extract(), "{decision:?}");
    }

    #[test]
    fn endpoints_are_compared_by_what_they_resolve_to() {
        for (a, b) in [
            ("http://localhost:8080/v1", "http://127.0.0.1:8080/v1"),
            ("http://[::1]:8080/v1", "http://localhost:8080/v1/"),
            ("HTTP://LocalHost:8080/v1", "http://localhost:8080/v1"),
            ("http://example.com/v1", "http://example.com:80/v1"),
            (
                "https://API.Example.com/v1/",
                "https://api.example.com:443/v1",
            ),
            ("  http://example.com/v1  ", "http://example.com/v1"),
        ] {
            assert!(same_endpoint(a, b), "{a} == {b}");
            assert!(same_endpoint(b, a), "{b} == {a}");
        }
        for (a, b) in [
            ("http://localhost:8080/v1", "http://localhost:8081/v1"),
            ("http://localhost/v1", "https://localhost/v1"),
            ("http://example.com:8080/v1", "http://example.com:80/v1"),
            ("http://example.com/v1", "http://example.org/v1"),
            // Paths are case-sensitive and a different path is another server.
            ("http://example.com/V1", "http://example.com/v1"),
            ("http://example.com/v1", "http://example.com/v1/models"),
            ("http://127.0.0.2:8080/v1", "http://localhost:8080/v1"),
        ] {
            assert!(!same_endpoint(a, b), "{a} != {b}");
        }
        // Text that is not a URL is compared as written.
        assert!(same_endpoint("not a url/", "not a url"));
        assert!(!same_endpoint("not a url", "Not a url"));
    }

    #[test]
    fn resolve_extraction_profile_ignores_invalid_unused_sibling_model() {
        let foreground = local_profile("qwen4-35b-a3b");
        let mut extractor = local_profile("qwen4-8b");
        extractor.models.insert(
            "broken-sibling".into(),
            builder_config::ModelSettings {
                context_tokens: Some(4_096),
                max_output_tokens: Some(8_192),
                ..Default::default()
            },
        );
        assert!(
            extractor.validate().is_err(),
            "whole-profile validate() should reject the broken sibling entry"
        );

        let (chosen, separate) =
            resolve_extraction_profile(Some(&extractor), &foreground, &foreground)
                .expect("runtime extraction resolution must use validate_effective()");
        assert_eq!(chosen.model, "qwen4-8b");
        assert!(!separate);

        // An invalid active profile still fails runtime validation.
        let mut broken_active = extractor.clone();
        broken_active.model = "   ".into();
        assert!(
            resolve_extraction_profile(Some(&broken_active), &foreground, &foreground).is_err()
        );
    }
}
