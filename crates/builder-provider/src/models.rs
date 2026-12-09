//! Model catalog parsing and `llama-gate` status integration.
//!
//! Keeps standard `/v1/models` endpoints unchanged while enriching discovery
//! when a `llama-gate` proxy exposes `/gate/status`.
use serde_json::Value;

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

/// One advertised or switchable model entry returned by discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    pub id: String,
    pub owned_by: Option<String>,
    pub active: bool,
    pub switching: bool,
    pub switchable: bool,
    pub context_tokens: Option<usize>,
    pub max_output_tokens: Option<usize>,
}

/// Merged view of `/v1/models` and optional `llama-gate` status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalog {
    pub models: Vec<ModelEntry>,
    pub gate: Option<GateStatus>,
}

/// Result of `POST /gate/switch` on `llama-gate`.
#[derive(Debug, Clone, PartialEq)]
pub struct GateSwitchResult {
    pub status: String,
    pub model: String,
    pub live_id: Option<String>,
    pub elapsed_s: f64,
}

fn non_empty_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn positive_usize(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
}

fn first_positive_usize(value: &Value, pointers: &[&str]) -> Option<usize> {
    pointers
        .iter()
        .find_map(|ptr| value.pointer(ptr).and_then(positive_usize))
}

fn contains_ci(items: &[String], target: &str) -> bool {
    items.iter().any(|item| item.eq_ignore_ascii_case(target))
}

fn push_unique_ci(items: &mut Vec<String>, candidate: String) {
    if !candidate.is_empty() && !contains_ci(items, &candidate) {
        items.push(candidate);
    }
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

fn parse_raw_models(models_json: &Value) -> Vec<ModelEntry> {
    let Some(data) = models_json.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut entries = Vec::with_capacity(data.len());
    for item in data {
        let Some(id) = item.get("id").and_then(non_empty_str) else {
            continue;
        };
        let owned_by = item.get("owned_by").and_then(non_empty_str);
        let active = item
            .pointer("/status/value")
            .and_then(Value::as_str)
            .is_some_and(|v| v == "loaded");
        let context_tokens = first_positive_usize(
            item,
            &[
                "/context_length",
                "/max_context_length",
                "/max_model_len",
                "/limit/context",
                "/meta/n_ctx",
            ],
        );
        let max_output_tokens = first_positive_usize(
            item,
            &["/limit/output", "/meta/llamaswap/max_output_tokens"],
        );
        entries.push(ModelEntry {
            id,
            owned_by,
            active,
            switching: false,
            switchable: false,
            context_tokens,
            max_output_tokens,
        });
    }
    entries
}

fn match_raw_for_switcher<'a>(
    raw: &'a [ModelEntry],
    canonical_id: &str,
    active: bool,
    gate: &GateStatus,
) -> Option<&'a ModelEntry> {
    let is_stub = |entry: &ModelEntry| entry.owned_by.as_deref() == Some("llama-gate");
    if active {
        return raw
            .iter()
            .find(|e| !is_stub(e) && e.id.eq_ignore_ascii_case(canonical_id))
            .or_else(|| {
                raw.iter()
                    .find(|e| !is_stub(e) && contains_ci(&gate.backend_aliases, &e.id))
            })
            .or_else(|| raw.iter().find(|e| !is_stub(e) && e.active))
            .or_else(|| raw.iter().find(|e| e.id.eq_ignore_ascii_case(canonical_id)))
            .or_else(|| {
                raw.iter()
                    .find(|e| contains_ci(&gate.backend_aliases, &e.id))
            });
    }
    raw.iter()
        .find(|e| !is_stub(e) && e.id.eq_ignore_ascii_case(canonical_id))
        .or_else(|| raw.iter().find(|e| e.id.eq_ignore_ascii_case(canonical_id)))
}

/// Merges `/v1/models` JSON with optional [`GateStatus`].
pub fn merge_model_catalog(models_json: &Value, gate: Option<GateStatus>) -> ModelCatalog {
    let raw = parse_raw_models(models_json);

    let Some(gate) = gate else {
        let mut models: Vec<ModelEntry> = Vec::new();
        for entry in raw {
            if !models.iter().any(|seen| seen.id == entry.id) {
                models.push(entry);
            }
        }
        return ModelCatalog { models, gate: None };
    };

    if gate.switcher_models.is_empty() {
        let mut models: Vec<ModelEntry> = Vec::new();
        for mut entry in raw {
            if models.iter().any(|seen| seen.id == entry.id) {
                continue;
            }
            if entry.context_tokens.is_none() {
                entry.context_tokens = gate.per_slot_context;
            }
            models.push(entry);
        }
        return ModelCatalog {
            models,
            gate: Some(gate),
        };
    }

    let mut models: Vec<ModelEntry> = Vec::new();
    for canonical_id in &gate.switcher_models {
        if models
            .iter()
            .any(|seen| seen.id.eq_ignore_ascii_case(canonical_id))
        {
            continue;
        }
        let active = gate
            .active_model
            .as_deref()
            .is_some_and(|active_id| active_id.eq_ignore_ascii_case(canonical_id));
        let switching = gate
            .switching_to
            .as_deref()
            .is_some_and(|target| target.eq_ignore_ascii_case(canonical_id));
        let matched = match_raw_for_switcher(&raw, canonical_id, active, &gate);
        let owned_by = matched
            .and_then(|m| m.owned_by.clone())
            .or_else(|| Some("llama-gate".to_owned()));
        let (context_tokens, max_output_tokens) = if active {
            let raw_ctx = matched.and_then(|m| m.context_tokens);
            let ctx = match (raw_ctx, gate.per_slot_context) {
                (Some(r), Some(g)) => Some(r.min(g)),
                (Some(r), None) => Some(r),
                (None, Some(g)) => Some(g),
                (None, None) => None,
            };
            (ctx, matched.and_then(|m| m.max_output_tokens))
        } else {
            (
                matched.and_then(|m| m.context_tokens),
                matched.and_then(|m| m.max_output_tokens),
            )
        };
        models.push(ModelEntry {
            id: canonical_id.clone(),
            owned_by,
            active,
            switching,
            switchable: true,
            context_tokens,
            max_output_tokens,
        });
    }

    for entry in raw {
        if models
            .iter()
            .any(|seen| seen.id.eq_ignore_ascii_case(&entry.id))
            || contains_ci(&gate.switcher_models, &entry.id)
            || contains_ci(&gate.backend_aliases, &entry.id)
        {
            continue;
        }
        let is_live_duplicate = gate.active_model.is_some()
            && entry.active
            && entry.owned_by.as_deref() != Some("llama-gate");
        if is_live_duplicate {
            continue;
        }
        models.push(entry);
    }

    ModelCatalog {
        models,
        gate: Some(gate),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    #[test]
    fn merge_model_catalog_deduplicates_live_strata_id_and_clamps_to_per_slot() {
        let models_json = json!({
            "object": "list",
            "data": [
                {
                    "id": "qwen3.8-flash-next-unsloth-custom-qwen3-8-flash-next-abliterated-ud-iq3-xx",
                    "object": "model",
                    "owned_by": "strata",
                    "status": {"value": "loaded"},
                    "context_length": 262144,
                    "limit": {"context": 262144, "output": 262136}
                },
                {
                    "id": "qwen4-35b-a3b-ud-q6_k_xl",
                    "object": "model",
                    "owned_by": "llama-gate"
                },
                {
                    "id": "qwen3.8-flash-next",
                    "object": "model",
                    "owned_by": "llama-gate"
                },
                {
                    "id": "nomic-embed-text-v1.5",
                    "object": "model",
                    "owned_by": "llamacpp",
                    "meta": {"n_ctx": 8192}
                }
            ]
        });
        let gate = GateStatus {
            active_model: Some("qwen3.8-flash-next".into()),
            switching_to: Some("qwen4-35b-a3b-ud-q6_k_xl".into()),
            switcher_models: vec![
                "qwen4-35b-a3b-ud-q6_k_xl".into(),
                "QWEN4-35B-A3B-UD-Q6_K_XL".into(),
                "qwen3.8-flash-next".into(),
            ],
            per_slot_context: Some(260096),
            total_slots: Some(3),
            backend_aliases: vec![
                "qwen3.8-flash-next-unsloth-custom-qwen3-8-flash-next-abliterated-ud-iq3-xx".into(),
            ],
        };

        let catalog = merge_model_catalog(&models_json, Some(gate));
        assert_eq!(catalog.models.len(), 3);

        assert_eq!(catalog.models[0].id, "qwen4-35b-a3b-ud-q6_k_xl");
        assert!(!catalog.models[0].active);
        assert!(catalog.models[0].switching);
        assert!(catalog.models[0].switchable);
        assert_eq!(catalog.models[0].context_tokens, None);

        assert_eq!(catalog.models[1].id, "qwen3.8-flash-next");
        assert!(catalog.models[1].active);
        assert!(!catalog.models[1].switching);
        assert!(catalog.models[1].switchable);
        assert_eq!(catalog.models[1].owned_by.as_deref(), Some("strata"));
        assert_eq!(catalog.models[1].context_tokens, Some(260096));
        assert_eq!(catalog.models[1].max_output_tokens, Some(262136));

        assert_eq!(catalog.models[2].id, "nomic-embed-text-v1.5");
        assert!(!catalog.models[2].switchable);
        assert_eq!(catalog.models[2].context_tokens, Some(8192));
    }

    #[test]
    fn merge_model_catalog_without_gate_or_switcher_preserves_and_enriches_entries() {
        let models_json = json!({
            "object": "list",
            "data": [
                {
                    "id": "model-a",
                    "owned_by": "vllm",
                    "max_model_len": 131072,
                    "status": {"value": "loaded"}
                },
                {
                    "id": "model-a",
                    "owned_by": "duplicate"
                },
                {
                    "id": "model-b",
                    "owned_by": "llamaswap",
                    "meta": {"llamaswap": {"max_output_tokens": 16384}}
                }
            ]
        });

        let plain = merge_model_catalog(&models_json, None);
        assert_eq!(plain.models.len(), 2);
        assert_eq!(plain.models[0].context_tokens, Some(131072));
        assert!(plain.models[0].active);
        assert!(!plain.models[0].switchable);
        assert_eq!(plain.models[1].max_output_tokens, Some(16384));
        assert_eq!(plain.models[1].context_tokens, None);

        let no_switcher_gate = GateStatus {
            active_model: None,
            switching_to: None,
            switcher_models: Vec::new(),
            per_slot_context: Some(65536),
            total_slots: Some(2),
            backend_aliases: Vec::new(),
        };
        let enriched = merge_model_catalog(&models_json, Some(no_switcher_gate));
        assert_eq!(enriched.models[0].context_tokens, Some(131072));
        assert_eq!(enriched.models[1].context_tokens, Some(65536));
    }

    #[test]
    fn merge_model_catalog_multi_backend_preserves_non_switcher_models() {
        let gate_json = json!({
            "backends": [
                {
                    "id": 0,
                    "up": true,
                    "reported_model": "qwen3.8-flash-next-gguf",
                    "layout": {"per_slot": 260096},
                    "slots": [{"index": 0}, {"index": 1}]
                },
                {
                    "id": 1,
                    "up": true,
                    "reported_model": "llama-3-70b-instruct",
                    "layout": {"per_slot": 131072},
                    "slots": [{"index": 0}]
                }
            ],
            "models": [
                {
                    "id": 0,
                    "name": "default",
                    "backends": [0],
                    "aliases": ["qwen4-35b-a3b-ud-q6_k_xl", "qwen3.8-flash-next-gguf"]
                },
                {
                    "id": 1,
                    "name": "static",
                    "backends": [1],
                    "aliases": ["llama-3-70b-instruct", "llama3"]
                }
            ],
            "switcher": {
                "active_model": "qwen3.8-flash-next",
                "models": ["qwen4-35b-a3b-ud-q6_k_xl", "qwen3.8-flash-next"],
                "switching_to": null
            }
        });
        let gate = parse_gate_status(&gate_json).unwrap();
        assert!(
            !gate
                .backend_aliases
                .iter()
                .any(|a| a.eq_ignore_ascii_case("llama-3-70b-instruct"))
        );

        let models_json = json!({
            "object": "list",
            "data": [
                {
                    "id": "qwen3.8-flash-next-gguf",
                    "owned_by": "strata",
                    "status": {"value": "loaded"},
                    "context_length": 262144
                },
                {
                    "id": "llama-3-70b-instruct",
                    "owned_by": "llamacpp",
                    "context_length": 131072
                },
                {"id": "qwen4-35b-a3b-ud-q6_k_xl", "owned_by": "llama-gate"},
                {"id": "qwen3.8-flash-next", "owned_by": "llama-gate"}
            ]
        });

        let catalog = merge_model_catalog(&models_json, Some(gate));
        let ids: Vec<&str> = catalog.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "qwen4-35b-a3b-ud-q6_k_xl",
                "qwen3.8-flash-next",
                "llama-3-70b-instruct",
            ]
        );
        assert!(!catalog.models[2].switchable);
    }
}
