use super::{
    FieldPatch, OverrideAction, ProfileOverrides, ROUTING_KEYS, ROUTING_ROLES, describe_override,
    describe_profile_setting,
    fields::{FIELD_SPECS, Scope},
    parsers::canonicalize_key,
    supported_keys,
};
use crate::{Api, CompletionOptions, Profile, ReasoningEffort, ReasoningHistory, Secret};
use serde_json::Value;

fn sample_profile() -> Profile {
    Profile {
        base_url: "http://127.0.0.1:11435/v1".into(),
        model: "qwen3.8-flash-next".into(),
        context_tokens: Some(196_608),
        max_output_tokens: 8_192,
        completion: CompletionOptions {
            temperature: Some(0.6),
            top_p: Some(0.85),
            top_k: Some(20),
            min_p: Some(0.0),
            presence_penalty: Some(0.0),
            frequency_penalty: Some(0.0),
            stop: vec!["<|endoftext|>".into()],
        },
        ..Profile::default()
    }
}

#[test]
fn stream_usage_override_round_trips_through_set_get_apply_and_reset() {
    let base = sample_profile();
    assert!(base.stream_usage);
    let mut overrides = ProfileOverrides::default();
    overrides
        .apply_assignments(&["stream-usage=FALSE".into()])
        .unwrap();
    assert_eq!(
        overrides.get("stream_usage"),
        Some(OverrideAction::Set("false".into()))
    );
    let effective = overrides.apply_to(&base).unwrap();
    assert!(!effective.stream_usage);
    assert_eq!(
        describe_profile_setting(&effective, "stream_usage").as_deref(),
        Some("false")
    );
    assert!(overrides.reset_key("stream_usage").unwrap());
    assert!(overrides.apply_to(&base).unwrap().stream_usage);
}

#[test]
fn parses_core_fields_and_applies_without_mutating_base() {
    let base = sample_profile();
    let mut overrides = ProfileOverrides::default();
    assert!(overrides.is_empty());

    overrides
        .apply_assignments(&[
            "model=qwen4-35b-a3b-ud-q6_k_xl".into(),
            "base-url=https://example.test/v1".into(),
            "api=Anthropic".into(),
            "stream=FALSE".into(),
            "tools=false".into(),
            "context_tokens=260096".into(),
            "max_output_tokens=16384".into(),
            "auto_compact=false".into(),
            "compact_at_percent=80".into(),
            "max_attempts=8".into(),
            "connect_timeout_secs=15".into(),
            "idle_timeout_secs=300".into(),
            "request_timeout_secs=1200".into(),
            "reasoning_history=SEND".into(),
        ])
        .unwrap();

    assert_eq!(overrides.len(), 14);
    assert_eq!(
        overrides.get("base_url"),
        Some(OverrideAction::Set("https://example.test/v1".into()))
    );
    assert_eq!(overrides.patch().api, Some(Api::Anthropic));
    assert_eq!(overrides.patch().stream, Some(false));
    assert_eq!(
        overrides.patch().context_tokens,
        Some(FieldPatch::Set(260_096))
    );
    assert_eq!(overrides.patch().max_attempts, Some(8));
    assert_eq!(
        overrides.patch().reasoning_history,
        Some(ReasoningHistory::Send)
    );

    let effective = overrides.apply_to(&base).unwrap();
    assert_eq!(base.model, "qwen3.8-flash-next");
    assert!(base.stream);
    assert_eq!(effective.model, "qwen4-35b-a3b-ud-q6_k_xl");
    assert_eq!(effective.base_url, "https://example.test/v1");
    assert_eq!(effective.api, Api::Anthropic);
    assert!(!effective.stream);
    assert!(!effective.tools);
    assert_eq!(effective.context_tokens, Some(260_096));
    assert_eq!(effective.max_output_tokens, 16_384);
    assert!(!effective.auto_compact);
    assert_eq!(effective.compact_at_percent, 80);
    assert_eq!(effective.max_attempts, 8);
    assert_eq!(effective.connect_timeout_secs, 15);
    assert_eq!(effective.idle_timeout_secs, 300);
    assert_eq!(effective.request_timeout_secs, 1200);
    assert_eq!(effective.reasoning_history, ReasoningHistory::Send);
}

#[test]
fn sampling_aliases_and_completion_auto_clear_pinned_config_values() {
    let base = sample_profile();
    let mut overrides = ProfileOverrides::default();

    let (k, _) = overrides.parse_and_apply("temperature=0.7").unwrap();
    assert_eq!(k, "completion.temperature");
    let (k, _) = overrides.parse_and_apply("top-p=0.9").unwrap();
    assert_eq!(k, "completion.top_p");
    let (k, _) = overrides.parse_and_apply("top_k=40").unwrap();
    assert_eq!(k, "completion.top_k");
    let (k, _) = overrides.parse_and_apply("min_p=0.05").unwrap();
    assert_eq!(k, "completion.min_p");
    let (k, _) = overrides.parse_and_apply("presence_penalty=1.5").unwrap();
    assert_eq!(k, "completion.presence_penalty");
    let (k, _) = overrides.parse_and_apply("frequency_penalty=-0.5").unwrap();
    assert_eq!(k, "completion.frequency_penalty");
    let (k, _) = overrides.parse_and_apply("stop=<|im_end|>, END").unwrap();
    assert_eq!(k, "completion.stop");

    let effective = overrides.apply_to(&base).unwrap();
    assert_eq!(effective.completion.temperature, Some(0.7));
    assert_eq!(effective.completion.top_p, Some(0.9));
    assert_eq!(effective.completion.top_k, Some(40));
    assert_eq!(effective.completion.min_p, Some(0.05));
    assert_eq!(effective.completion.presence_penalty, Some(1.5));
    assert_eq!(effective.completion.frequency_penalty, Some(-0.5));
    assert_eq!(effective.completion.stop, vec!["<|im_end|>", "END"]);

    let (k, action) = overrides.parse_and_apply("completion=auto").unwrap();
    assert_eq!(k, "completion");
    assert_eq!(action, OverrideAction::Unset);
    let cleared = overrides.apply_to(&base).unwrap();
    assert_eq!(cleared.completion.temperature, None);
    assert_eq!(cleared.completion.top_p, None);
    assert_eq!(cleared.completion.top_k, None);
    assert_eq!(cleared.completion.min_p, None);
    assert_eq!(cleared.completion.presence_penalty, None);
    assert_eq!(cleared.completion.frequency_penalty, None);
    assert_eq!(cleared.completion.stop, vec!["<|im_end|>", "END"]);

    overrides
        .parse_and_apply("completion.stop=[\"</s>\",\"<|eot_id|>\"]")
        .unwrap();
    let json_stop = overrides.apply_to(&base).unwrap();
    assert_eq!(json_stop.completion.stop, vec!["</s>", "<|eot_id|>"]);

    overrides.parse_and_apply("stop=none").unwrap();
    let no_stop = overrides.apply_to(&base).unwrap();
    assert!(no_stop.completion.stop.is_empty());
    assert_eq!(
        describe_profile_setting(&no_stop, "completion"),
        Some("auto (server defaults)".into())
    );
}

#[test]
fn extra_body_distinguishes_none_string_from_unset_and_blocks_protocol_fields() {
    let mut base = sample_profile();
    base.extra_body
        .insert("reasoning_effort".into(), Value::String("high".into()));

    let mut overrides = ProfileOverrides::default();
    let (k, _) = overrides
        .parse_and_apply("extra_body.reasoning_effort=none")
        .unwrap();
    assert_eq!(k, "extra_body.reasoning_effort");

    let effective = overrides.apply_to(&base).unwrap();
    assert_eq!(
        effective.extra_body.get("reasoning_effort"),
        Some(&Value::String("none".into()))
    );

    overrides
        .parse_and_apply("extra_body.chat_template_kwargs={\"enable_thinking\":false}")
        .unwrap();
    overrides.parse_and_apply("extra_body.seed=42").unwrap();
    let with_extra = overrides.apply_to(&base).unwrap();
    assert_eq!(
        with_extra.extra_body.get("chat_template_kwargs"),
        Some(&serde_json::json!({"enable_thinking": false}))
    );
    assert_eq!(
        with_extra.extra_body.get("seed"),
        Some(&serde_json::json!(42))
    );

    overrides
        .parse_and_apply("extra_body.reasoning_effort=unset")
        .unwrap();
    let removed = overrides.apply_to(&base).unwrap();
    assert!(!removed.extra_body.contains_key("reasoning_effort"));

    let mut o2 = ProfileOverrides::default();
    let affected = o2.unset_field("extra_body.reasoning_effort").unwrap();
    assert_eq!(affected, vec!["extra_body.reasoning_effort"]);
    assert!(
        !o2.apply_to(&base)
            .unwrap()
            .extra_body
            .contains_key("reasoning_effort")
    );

    assert!(overrides.parse_and_apply("extra_body.=1").is_err());

    for blocked in [
        "extra_body.model=foo",
        "extra_body.messages=[]",
        "extra_body.tools=[]",
        "extra_body.stream=false",
        "extra_body.system=hi",
    ] {
        let mut candidate = ProfileOverrides::default();
        candidate.parse_and_apply(blocked).unwrap();
        assert!(
            candidate.apply_to(&base).is_err(),
            "{blocked} should be rejected for openai API"
        );
    }

    // Keys reserved only on another API (e.g. `store`/`include` on Responses)
    // are accepted for `api = "openai"` and rejected for `api = "openai-responses"`.
    let mut store_ov = ProfileOverrides::default();
    store_ov.parse_and_apply("extra_body.store=false").unwrap();
    store_ov
        .parse_and_apply("extra_body.include=[\"usage\"]")
        .unwrap();
    let openai_effective = store_ov.apply_to(&base).unwrap();
    assert_eq!(
        openai_effective.extra_body.get("store"),
        Some(&serde_json::json!(false))
    );
    let responses_base = Profile {
        api: Api::OpenAiResponses,
        ..base.clone()
    };
    assert!(store_ov.apply_to(&responses_base).is_err());
}

#[test]
fn pipeline_overrides_validate_immediately_and_apply() {
    let base = sample_profile();
    let mut overrides = ProfileOverrides::default();
    overrides
        .apply_pipeline_assignments(&[
            "enabled=false".into(),
            "parallel-tools=4".into(),
            "pipeline.command_timeout_secs=30".into(),
        ])
        .unwrap();

    let effective = overrides.apply_to(&base).unwrap();
    assert!(!effective.pipeline.enabled);
    assert_eq!(effective.pipeline.parallel_tools, 4);
    assert_eq!(effective.pipeline.command_timeout_secs, 30);
    assert_eq!(
        describe_profile_setting(&effective, "pipeline.parallel_tools"),
        Some("4".into())
    );

    assert!(
        overrides
            .parse_and_apply("pipeline.unknown_flag=true")
            .is_err()
    );
    let retired_err = overrides
        .parse_and_apply("pipeline.max_rounds=10")
        .unwrap_err()
        .to_string();
    assert!(
        retired_err.contains("was removed"),
        "expected retired reason, got: {retired_err}"
    );
    assert!(overrides.unset_field("pipeline.enabled").is_err());
}

#[test]
fn rejects_invalid_values_and_preserves_state_on_atomic_batch_error() {
    let base = sample_profile();
    let mut overrides = ProfileOverrides::default();
    overrides.set_model("qwen4-35b-a3b-ud-q6_k_xl").unwrap();

    let err = overrides.apply_assignments(&["stream=false".into(), "compact_at_percent=99".into()]);
    assert!(err.is_err());
    assert_eq!(overrides.len(), 1);
    assert!(overrides.get("stream").is_none());

    for bad in [
        "no_equals",
        "unknown_key=1",
        "model=",
        "model=unset",
        "base_url=unset",
        "base_url=ftp://example.com",
        "base_url=http://user@example.com/v1",
        "base_url=http://example.com/v1?x=1",
        "api=bedrock",
        "stream=maybe",
        "context_tokens=512",
        "max_output_tokens=0",
        "compact_at_percent=49",
        "max_attempts=0",
        "max_attempts=21",
        "idle_timeout_secs=0",
        "reasoning_history=never",
        "temperature=2.5",
        "top_p=-0.1",
        "presence_penalty=3.0",
        "top_k=-1",
        "completion=0.5",
        "completion.stop=a,,b",
        "completion.stop=[\"\"]",
    ] {
        assert!(
            overrides.parse_and_apply(bad).is_err(),
            "expected error for {bad}"
        );
    }

    let mut combined = ProfileOverrides::default();
    combined
        .apply_assignments(&[
            "context_tokens=4096".into(),
            "max_output_tokens=4000".into(),
        ])
        .unwrap();
    assert!(combined.apply_to(&base).is_err());
}

#[test]
fn reset_key_clear_and_helpers_behave_cleanly() {
    let base = sample_profile();
    let mut overrides = ProfileOverrides::default();
    overrides
        .apply_assignments(&[
            "model=qwen4-35b-a3b-ud-q6_k_xl".into(),
            "completion=auto".into(),
            "stop=END".into(),
            "reasoning_effort=low".into(),
            "pipeline.enabled=false".into(),
        ])
        .unwrap();

    assert!(overrides.unset_field("model").is_err());
    assert!(overrides.unset_field("base_url").is_err());
    assert!(overrides.reset_key("completion").unwrap());
    assert!(!overrides.reset_key("completion").unwrap());
    assert!(overrides.get("temperature").is_none());
    assert!(overrides.get("stop").is_none());
    assert!(overrides.get("model").is_some());

    let effective = overrides.apply_to(&base).unwrap();
    assert_eq!(effective.completion.temperature, Some(0.6));
    assert_eq!(effective.completion.stop, vec!["<|endoftext|>"]);

    assert!(overrides.reset_key("reasoning_effort").unwrap());
    assert!(!overrides.reset_key("reasoning_effort").unwrap());
    assert!(overrides.reset_key("unknown_thing").is_err());

    assert!(overrides.len() >= 2);
    assert_eq!(overrides.iter().count(), overrides.len());
    overrides.clear();
    assert!(overrides.is_empty());

    assert!(
        ProfileOverrides::supported_keys()
            .iter()
            .any(|(k, _)| *k == "model")
    );
    assert_eq!(
        ProfileOverrides::describe_profile_setting(&base, "temperature"),
        Some("0.6".into())
    );
    assert_eq!(
        ProfileOverrides::describe_profile_setting(&base, "nonexistent"),
        None
    );
}

#[test]
fn typed_patch_and_legacy_json_wire_format_round_trip_losslessly() {
    let mut overrides = ProfileOverrides::default();
    overrides
        .apply_assignments(&[
            "model=qwen4-35b".into(),
            "api=anthropic".into(),
            "stream=false".into(),
            "context_tokens=131072".into(),
            "temperature=0.3".into(),
            "top_p=auto".into(),
            "stop=END, STOP".into(),
            "reasoning_effort=none".into(),
            "extra_body.seed=42".into(),
            "extra_body.removed=unset".into(),
            "pipeline.subagents=false".into(),
        ])
        .unwrap();

    let json = serde_json::to_string(&overrides).unwrap();
    let value: Value = serde_json::from_str(&json).unwrap();
    assert!(value["entries"].is_object());
    assert_eq!(value["entries"]["model"]["action"], "set");
    assert_eq!(value["entries"]["model"]["value"], "qwen4-35b");
    assert_eq!(value["entries"]["completion.top_p"]["action"], "unset");
    assert_eq!(value["entries"]["reasoning_effort"]["value"], "none");

    let (decoded, dropped) = ProfileOverrides::restore(&json, &sample_profile()).unwrap();
    assert!(dropped.is_empty(), "{dropped:?}");
    assert_eq!(decoded, overrides);
    assert_eq!(decoded.patch().temperature, Some(FieldPatch::Set(0.3)));
    assert_eq!(decoded.patch().top_p, Some(FieldPatch::Unset));
    assert_eq!(
        decoded.patch().stop,
        Some(FieldPatch::Set(vec!["END".into(), "STOP".into()]))
    );
    assert_eq!(
        decoded.patch().reasoning_effort,
        Some(FieldPatch::Set(ReasoningEffort::None))
    );
    assert_eq!(
        decoded.patch().extra_body.get("removed"),
        Some(&FieldPatch::Unset)
    );

    let rebuilt = ProfileOverrides::from_patch(overrides.patch().clone());
    assert_eq!(rebuilt, overrides);
    assert_eq!(
        rebuilt.iter().collect::<Vec<_>>(),
        overrides.iter().collect::<Vec<_>>()
    );
}

#[test]
fn restore_drops_corrupted_values_instead_of_failing() {
    let bad = r#"{"entries":{"compact_at_percent":{"action":"set","value":"999"}}}"#;
    let (restored, dropped) = ProfileOverrides::restore(bad, &sample_profile()).unwrap();
    assert!(restored.is_empty());
    assert!(dropped[0].starts_with("compact_at_percent:"), "{dropped:?}");

    let bad_unset = r#"{"entries":{"model":{"action":"unset"}}}"#;
    let (restored, dropped) = ProfileOverrides::restore(bad_unset, &sample_profile()).unwrap();
    assert!(restored.is_empty());
    assert!(dropped[0].starts_with("model:"), "{dropped:?}");
}

#[test]
fn rows_saved_before_the_entries_were_derived_still_load_and_save_unchanged() {
    // Frozen copy of the stored format: one flat `entries` map.
    let stored = r#"{"entries":{
        "completion.temperature":{"action":"set","value":"0.3"},
        "completion.top_p":{"action":"unset"},
        "extra_body.seed":{"action":"set","value":"42"},
        "model":{"action":"set","value":"qwen4"},
        "pipeline.subagents":{"action":"set","value":"false"}
    }}"#;
    let (loaded, dropped) = ProfileOverrides::restore(stored, &sample_profile()).unwrap();
    assert!(dropped.is_empty(), "{dropped:?}");
    assert_eq!(loaded.len(), 5);
    assert_eq!(
        loaded.get("model"),
        Some(OverrideAction::Set("qwen4".into()))
    );
    assert_eq!(loaded.get("top_p"), Some(OverrideAction::Unset));
    assert_eq!(
        serde_json::to_value(&loaded).unwrap(),
        serde_json::from_str::<Value>(stored).unwrap()
    );
}

#[test]
fn restore_keeps_valid_entries_and_names_each_dropped_one() {
    let stored = r#"{"entries":{
        "retired_setting":{"action":"set","value":"1"},
        "compact_at_percent":{"action":"set","value":"999"},
        "model":{"action":"set","value":"qwen4"},
        "completion.temperature":{"action":"set","value":"0.3"}
    }}"#;
    let (restored, dropped) = ProfileOverrides::restore(stored, &sample_profile()).unwrap();
    assert_eq!(restored.len(), 2);
    assert_eq!(
        restored.get("model"),
        Some(OverrideAction::Set("qwen4".into()))
    );
    assert_eq!(dropped.len(), 2, "{dropped:?}");
    assert!(dropped.iter().any(|d| d.starts_with("retired_setting:")));
    assert!(dropped.iter().any(|d| d.starts_with("compact_at_percent:")));
    assert!(ProfileOverrides::restore("not json", &sample_profile()).is_err());
}

#[test]
fn restore_drops_an_entry_that_only_conflicts_with_the_current_profile() {
    // Valid alone, but the profile it now lands on cannot take it.
    let stored = r#"{"entries":{"max_output_tokens":{"action":"set","value":"900000"}}}"#;
    let mut profile = sample_profile();
    profile.context_tokens = Some(8192);
    let (restored, dropped) = ProfileOverrides::restore(stored, &profile).unwrap();
    assert!(restored.is_empty());
    assert_eq!(dropped.len(), 1, "{dropped:?}");
}

#[test]
fn portable_flags_survive_a_move_to_another_endpoint_and_bound_ones_do_not() {
    let mut flags = ProfileOverrides::default();
    flags
        .apply_assignments(&[
            "base_url=http://flags.example/v1".into(),
            "model=flag-model".into(),
            "reasoning_effort=high".into(),
            "headers.X-Org=acme".into(),
            "extra_body.k=1".into(),
            "temperature=0.2".into(),
            "stream=false".into(),
            "pipeline.subagents=false".into(),
        ])
        .unwrap();
    let dropped = flags.retain_portable().unwrap();
    assert!(dropped.contains(&"base_url".to_owned()) && dropped.contains(&"model".to_owned()));
    let keys: Vec<String> = flags.iter().map(|(key, _)| key).collect();
    assert_eq!(keys, ["pipeline.subagents", "stream"]);
    // Applied to a profile on another endpoint, nothing of the old one's
    // endpoint arrives.
    let cloud = Profile {
        base_url: "https://cloud.example/v1".into(),
        model: "cloud-model".into(),
        ..Profile::default()
    };
    let session = ProfileOverrides::default().with_cli(&flags);
    let profile = session.apply_to(&cloud).unwrap();
    assert_eq!(profile.base_url, "https://cloud.example/v1");
    assert_eq!(profile.model, "cloud-model");
    assert!(!profile.stream);
}

#[test]
fn remote_clients_may_set_model_and_host_keys_but_no_destination_key() {
    let destination = [
        "base_url",
        "api",
        "api_key_env",
        "headers.X-Org",
        "env_headers.X-Org",
        "extra_body.a",
    ];
    for key in destination {
        assert!(!ProfileOverrides::is_remotely_settable(key), "{key}");
        assert!(ProfileOverrides::is_endpoint_bound(key), "{key}");
    }
    for key in [
        "stream",
        "tools",
        "completion",
        "temperature",
        "completion.top_p",
        "reasoning_effort",
        "context_tokens",
        "max_output_tokens",
        "stream_usage",
        "reasoning_history",
        "model",
        "pipeline.enabled",
        "max_attempts",
    ] {
        assert!(ProfileOverrides::is_remotely_settable(key), "{key}");
    }
    assert!(!ProfileOverrides::is_remotely_settable("no_such_setting"));
    // The role routing keys are the one named exception: settable
    // remotely, yet still Destination scope, so still endpoint-bound.
    // One spelling rule: the shared parser's, with `routing_key` its answer.
    for spelled in ["routing .planner", "Routing. Planner", " routing.planner "] {
        assert_eq!(
            ProfileOverrides::routing_key(spelled),
            Some("routing.planner")
        );
        assert!(ProfileOverrides::is_remotely_settable(spelled), "{spelled}");
    }
    assert_eq!(ProfileOverrides::routing_key("temperature"), None);
    assert_eq!(ProfileOverrides::routing_key("routing.nope"), None);
    // The key list and the role list agree.
    let from_roles: Vec<String> = ROUTING_ROLES
        .iter()
        .map(|r| format!("routing.{r}"))
        .collect();
    assert_eq!(from_roles, ROUTING_KEYS[..4]);
    for key in ROUTING_KEYS {
        assert!(ProfileOverrides::is_remotely_settable(key), "{key}");
        assert!(ProfileOverrides::is_endpoint_bound(key), "{key}");
        assert!(ProfileOverrides::scope_of(key) == Some(Scope::Destination));
    }
    // Every other Destination key is still refused remotely.
    for spec in FIELD_SPECS.iter().filter(|s| s.scope == Scope::Destination) {
        assert_eq!(
            ProfileOverrides::is_remotely_settable(spec.key),
            ROUTING_KEYS.contains(&spec.key),
            "{}",
            spec.key
        );
    }
    // Everything but the host-driving keys stays bound to its endpoint.
    for spec in FIELD_SPECS {
        assert_eq!(
            ProfileOverrides::is_endpoint_bound(spec.key),
            spec.scope != Scope::Host,
            "{}",
            spec.key
        );
    }
}

#[test]
fn every_key_declares_whether_it_is_bound_to_an_endpoint() {
    // A new `FieldSpec` fails this test until its scope is decided here.
    let decided: &[(&str, bool)] = &[
        ("model", true),
        ("base_url", true),
        ("api", true),
        ("stream", false),
        ("stream_usage", true),
        ("tools", false),
        ("context_tokens", true),
        ("max_output_tokens", true),
        ("auto_compact", false),
        ("compact_at_percent", false),
        ("max_attempts", false),
        ("connect_timeout_secs", false),
        ("idle_timeout_secs", false),
        ("request_timeout_secs", false),
        ("reasoning_history", true),
        ("reasoning_effort", true),
        ("reasoning_budget_tokens", true),
        ("api_key_env", true),
        ("routing.planner", true),
        ("routing.implementer", true),
        ("routing.reviewer", true),
        ("routing.small", true),
        ("routing.escalate_on_stall", true),
        ("routing.max_review_cycles", true),
        ("completion.temperature", true),
        ("completion.top_p", true),
        ("completion.top_k", true),
        ("completion.min_p", true),
        ("completion.presence_penalty", true),
        ("completion.frequency_penalty", true),
        ("completion.stop", true),
    ];
    let mut specs: Vec<&str> = FIELD_SPECS.iter().map(|s| s.key).collect();
    let mut listed: Vec<&str> = decided.iter().map(|(key, _)| *key).collect();
    specs.sort_unstable();
    listed.sort_unstable();
    assert_eq!(specs, listed);
    for (key, bound) in decided {
        assert_eq!(ProfileOverrides::is_endpoint_bound(key), *bound, "{key}");
    }
    // Aliases and the group shortcut resolve to their spec.
    assert!(ProfileOverrides::is_endpoint_bound("temperature"));
    assert!(ProfileOverrides::is_endpoint_bound("completion"));
    assert!(ProfileOverrides::is_endpoint_bound("extra_body.custom"));
    assert!(ProfileOverrides::is_endpoint_bound("headers.X-Org"));
    assert!(ProfileOverrides::is_endpoint_bound("routing"));
    assert!(ProfileOverrides::is_endpoint_bound("reasoning_effort"));
    assert!(!ProfileOverrides::is_endpoint_bound("pipeline.enabled"));
    // Unknown keys are not applied to other profiles.
    assert!(ProfileOverrides::is_endpoint_bound("no_such_setting"));
}

/// Entries that are valid only together must survive in either key order.
fn pair_stored(first: (&str, &str), second: (&str, &str)) -> String {
    format!(
        r#"{{"entries":{{"{}":{{"action":"set","value":"{}"}},"{}":{{"action":"set","value":"{}"}}}}}}"#,
        first.0, first.1, second.0, second.1
    )
}

#[test]
fn restore_keeps_entries_that_are_only_valid_together_in_either_key_order() {
    // The base has a large context and output budget. A 4096 context alone
    // cannot hold that output budget, but it can hold the 2048 one.
    let mut base = sample_profile();
    base.context_tokens = Some(196_608);
    base.max_output_tokens = 8192;
    let alone = r#"{"entries":{"context_tokens":{"action":"set","value":"4096"}}}"#;
    assert_eq!(ProfileOverrides::restore(alone, &base).unwrap().1.len(), 1);

    for stored in [
        pair_stored(("context_tokens", "4096"), ("max_output_tokens", "2048")),
        pair_stored(("max_output_tokens", "2048"), ("context_tokens", "4096")),
    ] {
        let (restored, dropped) = ProfileOverrides::restore(&stored, &base).unwrap();
        assert!(dropped.is_empty(), "{stored} dropped {dropped:?}");
        let effective = restored.apply_to(&base).unwrap();
        assert_eq!(effective.context_tokens, Some(4096));
        assert_eq!(effective.max_output_tokens, 2048);
    }
}

#[test]
fn restore_drops_only_the_entry_that_cannot_be_valid() {
    let mut base = sample_profile();
    base.context_tokens = Some(196_608);
    base.max_output_tokens = 8192;
    let stored = r#"{"entries":{
        "context_tokens":{"action":"set","value":"4096"},
        "max_output_tokens":{"action":"set","value":"2048"},
        "temperature":{"action":"set","value":"0.3"},
        "max_attempts":{"action":"set","value":"0"}
    }}"#;
    let (restored, dropped) = ProfileOverrides::restore(stored, &base).unwrap();
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert!(dropped[0].starts_with("max_attempts:"), "{dropped:?}");
    let effective = restored.apply_to(&base).unwrap();
    assert_eq!(effective.context_tokens, Some(4096));
    assert_eq!(effective.max_output_tokens, 2048);
    assert_eq!(effective.completion.temperature, Some(0.3));
}

/// Everything the stack and `config set` can say about the settings added
/// with it, in one list of `key=value` assignments.
const STACK_KEYS: &[&str] = &[
    "api_key_env=BUILDOG_TEST_KEY",
    "routing.planner=cloud/big",
    "routing.implementer=small-model",
    "routing.reviewer=cloud/",
    "routing.small=tiny",
    "routing.escalate_on_stall=true",
    "headers.X-Org=env:BUILDOG_TEST_ORG",
    "headers.X-Plain=Bearer ${BUILDOG_TEST_PLAIN}",
];

#[test]
fn key_variable_routing_and_headers_apply_validate_and_clear() {
    let mut base = sample_profile();
    base.api_key = Some(Secret::Literal("stored".into()));
    base.headers
        .insert("x-org".into(), Secret::Literal("old".into()));
    let mut overrides = ProfileOverrides::default();
    overrides
        .apply_assignments(
            &STACK_KEYS
                .iter()
                .map(|k| (*k).into())
                .collect::<Vec<String>>(),
        )
        .unwrap();
    let profile = overrides.apply_to(&base).unwrap();
    assert_eq!(profile.api_key_env.as_deref(), Some("BUILDOG_TEST_KEY"));
    assert!(
        profile.api_key.is_none(),
        "a key variable replaces a stored key"
    );
    assert_eq!(
        profile.routing.planner.as_ref().unwrap().to_string(),
        "cloud/big"
    );
    assert_eq!(
        profile.routing.implementer.as_ref().unwrap().to_string(),
        "small-model"
    );
    assert_eq!(
        profile.routing.reviewer.as_ref().unwrap().to_string(),
        "cloud/"
    );
    assert_eq!(profile.routing.small.as_ref().unwrap().to_string(), "tiny");
    assert!(profile.routing.escalate_on_stall);
    // A header replaces the one it names whatever the case; the others stay.
    assert_eq!(profile.headers.len(), 2);
    assert!(matches!(
        profile.headers.get("x-org"),
        Some(Secret::Literal(v)) if v == "env:BUILDOG_TEST_ORG"
    ));
    assert!(
        matches!(profile.headers.get("x-plain"), Some(Secret::Literal(v)) if v == "Bearer ${BUILDOG_TEST_PLAIN}")
    );

    // Each clears again, and clearing a header removes the stored one.
    for key in [
        "api_key_env",
        "routing.planner",
        "routing.small",
        "headers.X-Org",
    ] {
        overrides.unset_field(key).unwrap();
    }
    let cleared = overrides.apply_to(&base).unwrap();
    assert_eq!(cleared.api_key_env, None);
    assert!(cleared.routing.planner.is_none() && cleared.routing.small.is_none());
    assert!(!cleared.headers.contains_key("x-org"));
    assert!(
        cleared.routing.reviewer.is_some(),
        "only the named keys were cleared"
    );

    // reset_key goes back to the profile's own value; group names reset every member.
    assert!(overrides.reset_key("routing").unwrap());
    assert!(overrides.reset_key("headers").unwrap());
    assert!(!overrides.reset_key("headers").unwrap());
    assert!(overrides.reset_key("api_key_env").unwrap());
    assert!(
        overrides
            .apply_to(&base)
            .unwrap()
            .routing
            .reviewer
            .is_none()
    );
    assert_eq!(overrides.apply_to(&base).unwrap().headers.len(), 1);
}

#[test]
fn the_new_keys_reject_bad_values_and_leave_the_overrides_unchanged() {
    for bad in [
        "api_key_env=not a name",
        "api_key_env=1BAD",
        "routing.planner=",
        "routing.planner=/model",
        "routing.escalate_on_stall=maybe",
        "routing.bogus=x",
        "routing=planner",
        "headers.Host=evil.test",
        "headers.Bad Name=x",
        "headers.X-Ok=two\nlines",
        "headers.X-Ok=",
        "headers=x",
    ] {
        let mut overrides = ProfileOverrides::default();
        assert!(overrides.parse_and_apply(bad).is_err(), "{bad}");
        assert!(overrides.is_empty(), "{bad} left a partial override");
    }
}

#[test]
fn a_header_value_is_never_shown_as_typed() {
    let mut overrides = ProfileOverrides::default();
    let (key, action) = overrides
        .parse_and_apply("headers.Authorization=Bearer ${BUILDOG_TEST_TOKEN}")
        .unwrap();
    assert_eq!(key, "headers.authorization");
    assert_eq!(
        describe_override(&key, &action),
        "headers.authorization=<env:BUILDOG_TEST_TOKEN>"
    );
    let (key, action) = overrides
        .parse_and_apply("headers.X-Org=env:BUILDOG_TEST_ORG")
        .unwrap();
    assert_eq!(
        describe_override(&key, &action),
        "headers.x-org=<env:BUILDOG_TEST_ORG>"
    );
    assert_eq!(
        describe_override("headers.x-org", &OverrideAction::Unset),
        "headers.x-org=unset"
    );
    assert_eq!(
        describe_override("model", &OverrideAction::Set("qwen".into())),
        "model=qwen"
    );

    let profile = overrides.apply_to(&sample_profile()).unwrap();
    for key in [
        "headers.Authorization",
        "headers.x-org",
        "headers.x-missing",
    ] {
        let shown = describe_profile_setting(&profile, key).unwrap();
        assert!(!shown.contains("Bearer"), "{key}: {shown}");
    }
    assert_eq!(
        describe_profile_setting(&profile, "headers.AUTHORIZATION").as_deref(),
        Some("<env:BUILDOG_TEST_TOKEN>")
    );
    assert_eq!(
        describe_profile_setting(&profile, "headers.x-missing").as_deref(),
        Some("unset")
    );
}

#[test]
fn restore_is_a_fixpoint_and_order_free_over_the_new_keys() {
    let mut base = sample_profile();
    base.context_tokens = Some(196_608);
    base.max_output_tokens = 8192;
    let mut every_key: Vec<String> = STACK_KEYS.iter().map(|k| (*k).into()).collect();
    // Keys that are valid only together sit among them.
    every_key.extend([
        "context_tokens=4096".into(),
        "max_output_tokens=2048".into(),
    ]);
    let all = {
        let mut overrides = ProfileOverrides::default();
        overrides.apply_assignments(&every_key).unwrap();
        overrides
    };
    let wire = |overrides: &ProfileOverrides| serde_json::to_string(overrides).unwrap();
    let expected = all.apply_to(&base).unwrap();

    // Whatever order the entries are stored in, all of them survive and
    // the profile is the same.
    for rotation in 0..every_key.len() {
        for reversed in [false, true] {
            let mut order = every_key.clone();
            order.rotate_left(rotation);
            if reversed {
                order.reverse();
            }
            let mut stored = serde_json::Map::new();
            for assignment in &order {
                let (key, value) = assignment.split_once('=').unwrap();
                let canonical = canonicalize_key(key).unwrap();
                stored.insert(
                    canonical,
                    serde_json::json!({"action": "set", "value": value}),
                );
            }
            let json = serde_json::json!({ "entries": stored }).to_string();
            let (restored, dropped) = ProfileOverrides::restore(&json, &base).unwrap();
            assert!(dropped.is_empty(), "{order:?} dropped {dropped:?}");
            assert_eq!(restored.apply_to(&base).unwrap().routing, expected.routing);
            assert_eq!(
                restored.apply_to(&base).unwrap().headers.len(),
                expected.headers.len()
            );
            assert_eq!(restored.apply_to(&base).unwrap().context_tokens, Some(4096));
            // Restoring what restore returned changes nothing.
            let (again, dropped) = ProfileOverrides::restore(&wire(&restored), &base).unwrap();
            assert!(dropped.is_empty());
            assert_eq!(wire(&again), wire(&restored));
            assert_eq!(restored, again);
        }
    }
}

#[test]
fn restore_drops_a_removed_key_and_a_new_key_whose_value_no_longer_validates() {
    let stored = r#"{"entries":{
        "max_cost_usd":{"action":"set","value":"-3"},
        "routing.small":{"action":"set","value":"tiny"},
        "headers.host":{"action":"set","value":"x"},
        "routing.reviewer":{"action":"unset"}
    }}"#;
    let (restored, dropped) = ProfileOverrides::restore(stored, &sample_profile()).unwrap();
    let names: Vec<&str> = dropped
        .iter()
        .map(|d| d.split(':').next().unwrap())
        .collect();
    assert_eq!(names, ["headers.host", "max_cost_usd"]);
    // `max_cost_usd` is a key an earlier build stored and this one no longer has.
    assert!(
        dropped
            .iter()
            .any(|d| d.starts_with("max_cost_usd: ") && d.contains("max_cost_usd")),
        "{dropped:?}"
    );
    let kept: Vec<String> = restored.iter().map(|(key, _)| key).collect();
    assert_eq!(kept, ["routing.reviewer", "routing.small"]);
}

#[test]
fn project_values_and_flags_apply_in_layer_order_and_never_reach_the_saved_form() {
    let base = sample_profile();
    let layer = |assignment: &str| {
        let mut layer = ProfileOverrides::default();
        layer.apply_assignments(&[assignment.into()]).unwrap();
        layer
    };
    let mut session = ProfileOverrides::default();
    session
        .apply_assignments(&["temperature=0.2".into(), "tools=false".into()])
        .unwrap();
    let layered = session
        .clone()
        .with_project(&layer("temperature=0.9"))
        .with_cli(&layer("tools=true"));
    let profile = layered.apply_to(&base).unwrap();
    assert_eq!(
        profile.completion.temperature,
        Some(0.2),
        "the session beats the project"
    );
    assert!(profile.tools, "a flag beats the session");

    // Only the session's own entries are listed, counted and saved.
    assert_eq!(
        layered.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        ["completion.temperature", "tools"]
    );
    assert_eq!(layered.len(), 2);
    assert_eq!(
        serde_json::to_string(&layered).unwrap(),
        serde_json::to_string(&session).unwrap()
    );
    // `get` answers for whichever layer is in force.
    assert_eq!(
        layered.get("tools"),
        Some(OverrideAction::Set("true".into()))
    );
    assert_eq!(
        layered.get("temperature"),
        Some(OverrideAction::Set("0.2".into()))
    );
    // The saved form of a profile has none of the layers or any per-model entry.
    let mut with_entry = base.clone();
    with_entry.models.insert(
        base.model.clone(),
        crate::ModelSettings {
            stream: Some(false),
            ..Default::default()
        },
    );
    assert!(
        !layered.apply_to(&with_entry).unwrap().stream,
        "the preset applies at runtime"
    );
    let stored = layered.apply_to_stored(&with_entry).unwrap();
    assert!(stored.stream, "no per-model entry in a stored profile");
    assert!(!stored.tools, "the session's own value, not the flag's");
    assert_eq!(stored.completion.temperature, Some(0.2));
}

#[test]
fn reasoning_effort_is_a_typed_level_where_none_is_a_level_and_unset_clears() {
    let mut base = sample_profile();
    let mut overrides = ProfileOverrides::default();
    for level in ReasoningEffort::ALL {
        let (key, action) = overrides
            .parse_and_apply(&format!(
                "reasoning_effort={}",
                level.as_str().to_uppercase()
            ))
            .unwrap();
        assert_eq!(
            (key.as_str(), action),
            ("reasoning_effort", OverrideAction::Set(level.to_string()))
        );
        assert_eq!(
            overrides.apply_to(&base).unwrap().reasoning_effort,
            Some(level)
        );
    }
    // `none` turns reasoning off; it is not the way to clear the setting.
    overrides.parse_and_apply("reasoning_effort=none").unwrap();
    base.reasoning_effort = Some(ReasoningEffort::High);
    assert_eq!(
        overrides.apply_to(&base).unwrap().reasoning_effort,
        Some(ReasoningEffort::None)
    );
    for clear in ["unset", "auto"] {
        overrides
            .parse_and_apply(&format!("reasoning_effort={clear}"))
            .unwrap();
        assert_eq!(
            overrides.apply_to(&base).unwrap().reasoning_effort,
            None,
            "{clear}"
        );
    }
    overrides.reset_key("reasoning_effort").unwrap();
    assert_eq!(
        overrides.apply_to(&base).unwrap().reasoning_effort,
        Some(ReasoningEffort::High),
        "reset returns to the profile's own level"
    );
    let mut unset = ProfileOverrides::default();
    assert_eq!(
        unset.unset_field("reasoning_effort").unwrap(),
        ["reasoning_effort"]
    );
    assert_eq!(unset.apply_to(&base).unwrap().reasoning_effort, None);

    let error = overrides
        .parse_and_apply("reasoning_effort=turbo")
        .unwrap_err();
    let message = format!("{error:#}");
    for level in ReasoningEffort::ALL {
        assert!(message.contains(level.as_str()), "{message}");
    }
    // The catalog entry names every level, so `/set` lists what is valid.
    let (_, description) = supported_keys()
        .iter()
        .find(|(key, _)| *key == "reasoning_effort")
        .unwrap();
    for level in ReasoningEffort::ALL {
        assert!(description.contains(level.as_str()), "{description}");
    }
    // It describes one model's request, so it never reaches another endpoint.
    assert!(ProfileOverrides::is_endpoint_bound("reasoning_effort"));
}

#[test]
fn a_session_effort_wins_over_the_models_entry_which_wins_over_the_profile() {
    let mut base = sample_profile();
    base.reasoning_effort = Some(ReasoningEffort::Low);
    base.models.insert(
        "thinker".into(),
        crate::ModelSettings {
            reasoning_effort: Some(ReasoningEffort::High),
            ..Default::default()
        },
    );
    let mut overrides = ProfileOverrides::default();
    assert_eq!(
        overrides.apply_to(&base).unwrap().reasoning_effort,
        Some(ReasoningEffort::Low)
    );
    overrides.set_model("thinker").unwrap();
    assert_eq!(
        overrides.apply_to(&base).unwrap().reasoning_effort,
        Some(ReasoningEffort::High)
    );
    overrides.parse_and_apply("reasoning_effort=none").unwrap();
    assert_eq!(
        overrides.apply_to(&base).unwrap().reasoning_effort,
        Some(ReasoningEffort::None)
    );
}

#[test]
fn env_headers_name_a_variable_and_are_shown_as_one() {
    let mut overrides = ProfileOverrides::default();
    let (key, action) = overrides
        .parse_and_apply("env_headers.X-Org=BUILDOG_TEST_ORG")
        .unwrap();
    assert_eq!(key, "env_headers.x-org");
    assert_eq!(
        describe_override(&key, &action),
        "env_headers.x-org=<env:BUILDOG_TEST_ORG>"
    );
    let profile = overrides.apply_to(&sample_profile()).unwrap();
    assert_eq!(
        profile.env_headers.get("x-org").map(String::as_str),
        Some("BUILDOG_TEST_ORG")
    );
    assert_eq!(
        describe_profile_setting(&profile, "env_headers.X-ORG").as_deref(),
        Some("<env:BUILDOG_TEST_ORG>")
    );
    assert_eq!(
        describe_profile_setting(&profile, "env_headers.x-none").as_deref(),
        Some("unset")
    );

    // A value is not a variable name, and is never repeated back.
    for bad in [
        "env_headers.X-Org=sk-live-secret",
        "env_headers.X-Org=",
        "env_headers.Host=HOME",
        "env_headers=HOME",
    ] {
        let error = ProfileOverrides::default()
            .parse_and_apply(bad)
            .unwrap_err();
        assert!(!format!("{error:#}").contains("sk-live-secret"), "{bad}");
    }

    // Both kinds share one name space: the newer choice replaces the older.
    let mut base = sample_profile();
    base.headers
        .insert("x-org".into(), Secret::Literal("literal".into()));
    let effective = overrides.apply_to(&base).unwrap();
    assert!(effective.headers.is_empty() && effective.env_headers.len() == 1);
    overrides
        .parse_and_apply("headers.x-org=env:BACK_VAR")
        .unwrap();
    assert!(!overrides.iter().any(|(key, _)| key == "env_headers.x-org"));
    let effective = overrides.apply_to(&sample_profile()).unwrap();
    assert!(effective.env_headers.is_empty() && effective.headers.len() == 1);

    // Unset removes its own kind only; reset and the wire form cover it too.
    overrides
        .parse_and_apply("env_headers.X-Org=BUILDOG_TEST_ORG")
        .unwrap();
    overrides.unset_field("env_headers.x-org").unwrap();
    assert_eq!(
        overrides.get("env_headers.x-org"),
        Some(OverrideAction::Unset)
    );
    assert!(overrides.reset_key("env_headers").unwrap());
    overrides
        .parse_and_apply("env_headers.X-Team=TEAM_VAR")
        .unwrap();
    let json = serde_json::to_string(&overrides).unwrap();
    let (restored, dropped) = ProfileOverrides::restore(&json, &sample_profile()).unwrap();
    assert!(dropped.is_empty(), "{dropped:?}");
    assert_eq!(restored, overrides);
    assert!(ProfileOverrides::is_endpoint_bound("env_headers.x-team"));
}

#[test]
fn the_api_description_names_every_protocol() {
    let description = FIELD_SPECS
        .iter()
        .find(|spec| spec.key == "api")
        .unwrap()
        .description;
    for api in Api::ALL {
        assert!(description.contains(api.as_str()), "{description}");
    }
}

/// A recognisable secret inside every malformed typed form never comes
/// back in an error from `/set`.
#[test]
fn set_errors_never_echo_the_rejected_text() {
    for bad in [
        "headers.X-Key=env:sk-live-SECRET123",
        "headers.X-Key=tok-${SECRET 123}",
        "headers.X-Key=tok-${SECRET123",
        "headers.X-Key=\u{7f}SECRET123",
        "headers.X-Key={env:SECRET123}",
        "headers.X-Key=Bearer {env:SECRET123}",
        "env_headers.X-Key=sk-live-SECRET123",
        "api_key_env=sk-live-SECRET123",
        "api_key_env=SECRET 123",
    ] {
        let error = format!(
            "{:#}",
            ProfileOverrides::default()
                .parse_and_apply(bad)
                .expect_err(bad)
        );
        assert!(!error.contains("SECRET"), "{bad} -> {error}");
    }
}

#[test]
fn a_literal_header_value_is_stored_applied_resumed_and_never_shown() {
    const LITERAL: &str = "Bearer plain-secret-123";
    let mut overrides = ProfileOverrides::default();
    overrides
        .parse_and_apply(&format!("headers.Authorization={LITERAL}"))
        .unwrap();

    // Stored like any other override.
    let stored = serde_json::to_string(&overrides).unwrap();
    assert!(stored.contains("headers.authorization"), "{stored}");

    // Applied to the profile that makes the requests.
    let profile = overrides.apply_to(&sample_profile()).unwrap();
    assert_eq!(profile.headers["authorization"].resolve().unwrap(), LITERAL);

    // Survives a resume.
    let (restored, dropped) = ProfileOverrides::restore(&stored, &sample_profile()).unwrap();
    assert!(dropped.is_empty(), "{dropped:?}");
    assert_eq!(restored, overrides);
    let resumed = restored.apply_to(&sample_profile()).unwrap();
    assert_eq!(resumed.headers["authorization"].resolve().unwrap(), LITERAL);

    // Hidden wherever it is shown: the override listing, the profile's
    // own display, `Debug` of the overrides and of the profile.
    let listed: Vec<String> = overrides
        .iter()
        .map(|(key, action)| describe_override(&key, &action))
        .collect();
    let shown = [
        listed.join("\n"),
        ProfileOverrides::describe_profile_setting(&profile, "headers.authorization").unwrap(),
        format!("{overrides:?}"),
        format!("{:?}", profile.redacted()),
        format!("{profile:?}"),
        toml::to_string_pretty(&profile.redacted()).unwrap(),
    ]
    .join("\n");
    assert!(!shown.contains("plain-secret"), "{shown}");
    assert!(shown.contains("headers.authorization"), "{shown}");
}

#[test]
fn a_header_reference_is_listed_as_the_variable_it_reads() {
    let mut overrides = ProfileOverrides::default();
    overrides
        .parse_and_apply("headers.Authorization=Bearer ${BUILDOG_TEST_TOKEN}")
        .unwrap();
    let listed: Vec<String> = overrides
        .iter()
        .map(|(key, action)| describe_override(&key, &action))
        .collect();
    assert_eq!(listed, ["headers.authorization=<env:BUILDOG_TEST_TOKEN>"]);
}

#[test]
fn apply_to_ignores_unrelated_sibling_models_while_profile_validate_stays_strict() {
    let mut base = sample_profile();
    base.context_tokens = Some(128_000);
    base.max_output_tokens = 4_096;
    base.models.insert(
        "small-model".into(),
        crate::ModelSettings {
            context_tokens: Some(8_192),
            ..Default::default()
        },
    );
    base.models.insert(
        "large-model".into(),
        crate::ModelSettings {
            context_tokens: Some(128_000),
            ..Default::default()
        },
    );
    base.validate().unwrap();

    let mut overrides = ProfileOverrides::default();
    overrides
        .apply_assignments(&["model=large-model".into(), "max_output_tokens=16384".into()])
        .unwrap();
    let effective = overrides.apply_to(&base).unwrap();
    assert_eq!(effective.model, "large-model");
    assert_eq!(effective.max_output_tokens, 16_384);
    // Stored profile validation remains strict when writing config.toml.
    assert!(overrides.apply_to_stored(&base).is_err());
}

#[test]
fn patch_merge_from_preserves_header_and_env_header_mutual_exclusion() {
    let mut first = ProfileOverrides::default();
    first.parse_and_apply("headers.X-Org=literal").unwrap();
    let mut second = ProfileOverrides::default();
    second.parse_and_apply("env_headers.X-Org=ORG_VAR").unwrap();

    first.merge_from(&second);
    assert!(first.patch().headers.is_empty());
    assert_eq!(
        first.patch().env_headers.get("x-org"),
        Some(&FieldPatch::Set("ORG_VAR".into()))
    );
    let applied = first.apply_to(&sample_profile()).unwrap();
    assert!(!applied.headers.contains_key("x-org"));
    assert_eq!(
        applied.env_headers.get("x-org").map(String::as_str),
        Some("ORG_VAR")
    );

    let mut third = ProfileOverrides::default();
    third.parse_and_apply("headers.X-Org=override").unwrap();
    first.merge_from(&third);
    assert!(first.patch().env_headers.is_empty());
    assert_eq!(
        first.patch().headers.get("x-org"),
        Some(&FieldPatch::Set("override".into()))
    );
}

#[test]
fn routing_max_review_cycles_and_pipeline_subkeys_and_extra_body_unset_invariants() {
    let mut overrides = ProfileOverrides::default();
    assert!(
        overrides
            .parse_and_apply("routing.max_review_cycles=0")
            .is_err()
    );
    assert!(
        overrides
            .parse_and_apply("routing.max_review_cycles=11")
            .is_err()
    );
    overrides
        .parse_and_apply("routing.max_review_cycles=5")
        .unwrap();

    // Unknown pipeline subkeys are rejected by canonicalize_key.
    assert!(!ProfileOverrides::is_remotely_settable(
        "pipeline.not_a_real_key"
    ));
    assert!(ProfileOverrides::is_endpoint_bound(
        "pipeline.not_a_real_key"
    ));
    assert!(ProfileOverrides::is_remotely_settable("pipeline.enabled"));
    assert!(!ProfileOverrides::is_endpoint_bound("pipeline.enabled"));

    // Keys valid for OpenAI Chat Completions (like `store`, reserved only on Responses)
    // can be described and unset on an OpenAI profile.
    let mut openai = sample_profile();
    openai.api = Api::OpenAi;
    openai
        .extra_body
        .insert("store".into(), serde_json::json!(false));
    assert_eq!(
        describe_profile_setting(&openai, "extra_body.store").as_deref(),
        Some("false")
    );
    assert_eq!(
        describe_profile_setting(&openai, "extra_body.messages"),
        None
    );

    let mut unset_ov = ProfileOverrides::default();
    unset_ov.parse_and_apply("extra_body.store=unset").unwrap();
    let after = unset_ov.apply_to(&openai).unwrap();
    assert!(!after.extra_body.contains_key("store"));

    let mut unset_ov2 = ProfileOverrides::default();
    unset_ov2.unset_field("extra_body.store").unwrap();
    let after2 = unset_ov2.apply_to(&openai).unwrap();
    assert!(!after2.extra_body.contains_key("store"));
}
