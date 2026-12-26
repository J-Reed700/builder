use builder_config::{
    Config, Profile, Secret,
    import::{self, Format},
};

const CONTINUE: &str = r#"
name: Local Assistant
version: 1.0.0
schema: v1
models:
  - name: Qwen
    provider: openai
    model: old-model.gguf
    apiBase: https://models.example.test/v1
    apiKey: dummy-key
    capabilities: [tool_use]
    roles: [chat, edit, apply]
    defaultCompletionOptions:
      maxTokens: 8192
      contextLength: 163840
      temperature: 0.6
      topP: 0.85
      topK: 20
      minP: 0.0
      presencePenalty: 0.0
      frequencyPenalty: 0.0
    requestOptions:
      timeout: 1800000
      headers:
        Authorization: Basic test-credential
  - name: Nomic
    provider: openai
    model: nomic-embed-text-v1.5
    apiBase: https://embed.example.test/v1
    roles: [embed]
"#;

#[test]
fn continue_import_preserves_real_world_settings_and_embedding_roles() {
    let result = import::parse(CONTINUE, Format::Continue).unwrap();
    assert!(result.warnings.is_empty());
    assert_eq!(result.config.default_profile, "Qwen");
    let p = &result.config.profiles["Qwen"];
    assert_eq!(p.context_tokens, Some(163840));
    assert_eq!(p.max_output_tokens, 8192);
    assert_eq!(p.request_timeout_secs, 1800);
    assert_eq!(p.idle_timeout_secs, 1800);
    assert_eq!(p.completion.top_p, Some(0.85));
    assert_eq!(p.completion.top_k, Some(20));
    assert_eq!(p.completion.min_p, Some(0.0));
    assert_eq!(
        p.headers["Authorization"].resolve().unwrap(),
        "Basic test-credential"
    );
    assert!(!result.config.profiles["Nomic"].supports_chat());
    assert!(!result.config.profiles["Nomic"].tools);
}

#[test]
fn credentials_survive_private_roundtrip_but_never_show_or_debug() {
    let config = import::parse(CONTINUE, Format::Continue).unwrap().config;
    let home = tempfile::tempdir().unwrap();
    config.save(home.path()).unwrap();
    let loaded = Config::load(home.path()).unwrap();
    assert_eq!(
        loaded.profiles["Qwen"]
            .api_key
            .as_ref()
            .unwrap()
            .resolve()
            .unwrap(),
        "dummy-key"
    );
    for output in [
        toml::to_string(&loaded.redacted()).unwrap(),
        format!("{loaded:?}"),
    ] {
        assert!(!output.contains("test-credential"));
        assert!(!output.contains("dummy-key"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(home.path().join("config.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        // Replacing an older broad-permission file creates a private inode.
        std::fs::set_permissions(
            home.path().join("config.toml"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        config.save(home.path()).unwrap();
        assert_eq!(
            std::fs::metadata(home.path().join("config.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn malformed_credentials_are_not_quoted_by_parser_errors() {
    let bad = CONTINUE.replace("apiKey: dummy-key", "apiKey: [credential-never-print");
    assert!(
        !format!("{:#}", import::parse(&bad, Format::Continue).err().unwrap())
            .contains("credential-never-print")
    );
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "api_key = 'credential-never-print\n",
    )
    .unwrap();
    assert!(
        !format!("{:#}", Config::load(home.path()).unwrap_err()).contains("credential-never-print")
    );
}

#[test]
fn imports_refuse_collisions_atomically_unless_replacement_is_explicit() {
    let mut target = import::parse(CONTINUE, Format::Continue).unwrap().config;
    let original = toml::to_string(&target).unwrap();
    let update = CONTINUE.replace("old-model.gguf", "new-model.gguf");
    assert!(
        import::parse(&update, Format::Continue)
            .unwrap()
            .merge(&mut target, false, true)
            .is_err()
    );
    assert_eq!(toml::to_string(&target).unwrap(), original);
    import::parse(&update, Format::Continue)
        .unwrap()
        .merge(&mut target, true, true)
        .unwrap();
    assert_eq!(target.profiles["Qwen"].model, "new-model.gguf");
}

#[test]
fn opencode_custom_provider_jsonc_maps_auth_limits_and_selected_model() {
    let source = r#"{
      // JSONC comments and trailing commas are accepted.
      "$schema": "https://opencode.ai/config.json",
      "model": "private/qwen",
      "provider": {
        "private": {
          "npm": "@ai-sdk/openai-compatible",
          "options": {
            "baseURL": "https://models.example.test/v1",
            "apiKey": "{env:PRIVATE_MODEL_KEY}",
            "headers": {"Authorization": "Basic test-credential"},
            "timeout": 1800000,
            "maxRetries": 4,
          },
          "models": {
            "qwen": {"id": "Qwen3.8.gguf", "name": "Qwen 3.8", "limit": {"context": 163840, "output": 8192}}
          }
        }
      }
    }"#;
    let imported = import::parse(source, Format::OpenCode).unwrap();
    assert!(imported.warnings.is_empty());
    let p = &imported.config.profiles["private-qwen"];
    assert_eq!(imported.config.default_profile, "private-qwen");
    assert!(
        imported
            .config
            .profiles
            .keys()
            .all(|name| !name.contains('/'))
    );
    assert_eq!(p.model, "Qwen3.8.gguf");
    assert_eq!(p.max_attempts, 5);
    assert!(matches!(&p.api_key, Some(Secret::Environment { env }) if env == "PRIVATE_MODEL_KEY"));
}

#[test]
fn a_profile_can_turn_off_stream_usage_in_toml() {
    assert!(toml::from_str::<Profile>("").unwrap().stream_usage);
    let profile: Profile = toml::from_str("stream_usage = false").unwrap();
    assert!(!profile.stream_usage);
    profile.validate().unwrap();
}

#[test]
fn incompatible_protocols_templates_and_request_overrides_fail_explicitly() {
    assert!(
        import::parse(
            &CONTINUE.replace("provider: openai", "provider: anthropic"),
            Format::Continue
        )
        .is_err()
    );
    assert!(
        import::parse(
            &CONTINUE.replace("timeout: 1800000", "verifySsl: false"),
            Format::Continue
        )
        .is_err()
    );
    assert!(Secret::imported("Bearer {env:KEY}".into()).is_err());
    assert!(Secret::imported("{file:somewhere}".into()).is_err());
    assert!(matches!(
        Secret::imported("${{ secrets.MY_KEY }}".into()).unwrap(),
        Secret::Environment { .. }
    ));
    let mut p = Profile::default();
    p.extra_body
        .insert("messages".into(), serde_json::json!([]));
    assert!(p.validate().is_err());
    p.extra_body.clear();
    p.completion.top_p = Some(2.0);
    assert!(p.validate().is_err());
}

#[test]
fn oversized_save_keeps_the_previous_readable_config() {
    let home = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.save(home.path()).unwrap();
    let before = std::fs::read(home.path().join("config.toml")).unwrap();
    config.profiles.get_mut("local").unwrap().model = "x".repeat(1024 * 1024);
    assert!(config.save(home.path()).is_err());
    assert_eq!(
        std::fs::read(home.path().join("config.toml")).unwrap(),
        before
    );
    assert!(Config::load(home.path()).is_ok());
}

#[test]
fn opencode_provider_sampling_and_basic_auth_import_together() {
    let source = r#"{"model":"remote/qwen","provider":{"remote":{"npm":"@ai-sdk/openai-compatible","options":{"baseURL":"https://example.test/v1","headers":{"Authorization":"Basic fixture"},"temperature":0.6,"topP":0.85,"topK":20},"models":{"qwen":{"limit":{"context":32768,"output":4096}}}}}}"#;
    let imported = import::parse(source, Format::OpenCode).unwrap();
    let profile = &imported.config.profiles["remote-qwen"];
    assert_eq!(profile.completion.temperature, Some(0.6));
    assert_eq!(profile.completion.top_p, Some(0.85));
    assert_eq!(profile.completion.top_k, Some(20));
    assert_eq!(
        profile.headers["Authorization"].resolve().unwrap(),
        "Basic fixture"
    );
    assert!(
        import::parse(
            &source.replace("\"topK\":20", "\"unknownTransportOption\":20"),
            Format::OpenCode
        )
        .is_err()
    );
}

fn load(source: &str) -> anyhow::Result<Config> {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), source).unwrap();
    Config::load(home.path())
}

const NEW_APIS: &str = r#"
default_profile = "gem"

[profiles.gem]
api = "gemini"
base_url = "https://generativelanguage.googleapis.com/v1beta"
model = "gemini-2.5-pro"
reasoning_effort = "xhigh"

[profiles.gem.env_headers]
X-Tenant = "TENANT_ID"

[profiles.gem.transport]
proxy_url = "http://user:s3cret-pw@proxy.example.com:3128"
ca_cert_path = "/etc/ssl/corp.pem"

[profiles.resp]
api = "openai-responses"
base_url = "https://api.openai.com/v1"
model = "o3"
"#;

#[test]
fn the_new_apis_effort_env_headers_and_transport_round_trip_through_the_file() {
    use builder_config::{Api, ReasoningEffort};
    let config = load(NEW_APIS).unwrap();
    let gem = &config.profiles["gem"];
    assert_eq!(gem.api, Api::Gemini);
    assert_eq!(gem.reasoning_effort, Some(ReasoningEffort::Xhigh));
    assert_eq!(gem.env_headers["X-Tenant"], "TENANT_ID");
    assert_eq!(
        gem.transport.ca_cert_path.as_deref(),
        Some("/etc/ssl/corp.pem")
    );
    assert_eq!(config.profiles["resp"].api, Api::OpenAiResponses);

    let home = tempfile::tempdir().unwrap();
    config.save(home.path()).unwrap();
    let again = Config::load(home.path()).unwrap();
    assert_eq!(again.profiles["gem"].transport, gem.transport);
    assert_eq!(again.profiles["gem"].env_headers, gem.env_headers);
    let text = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    assert!(
        text.contains("api = \"openai-responses\"") && text.contains("api = \"gemini\""),
        "{text}"
    );
    // A default profile writes none of the new fields.
    let plain = toml::to_string(&Profile::default()).unwrap();
    assert!(
        !plain.contains("reasoning_effort")
            && !plain.contains("env_headers")
            && !plain.contains("transport"),
        "{plain}"
    );
}

#[test]
fn api_and_effort_names_parse_in_one_way_and_list_what_is_valid() {
    use builder_config::{Api, ReasoningEffort};
    for api in Api::ALL {
        assert_eq!(api.as_str().parse::<Api>().unwrap(), api);
        assert_eq!(api.as_str().to_uppercase().parse::<Api>().unwrap(), api);
    }
    for effort in ReasoningEffort::ALL {
        assert_eq!(
            effort.to_string().parse::<ReasoningEffort>().unwrap(),
            effort
        );
    }
    let error = "bedrock".parse::<Api>().unwrap_err().to_string();
    assert!(
        error.contains("openai-responses") && error.contains("gemini"),
        "{error}"
    );
    let error = "lots".parse::<ReasoningEffort>().unwrap_err().to_string();
    assert!(error.contains("xhigh") && error.contains("max"), "{error}");
}

#[test]
fn a_profile_with_a_bad_header_variable_proxy_or_extra_body_key_is_refused() {
    let profile = |extra: &str| {
        let config = load(&format!("default_profile = \"p\"\n[profiles.p]\napi = \"gemini\"\nbase_url = \"https://h.example.com/v1\"\n{extra}")).unwrap();
        config.profiles["p"].validate()
    };
    assert!(profile("").is_ok());
    for (extra, message) in [
        (
            "[profiles.p.env_headers]\nX-A = \"not a var\"",
            "env_headers.X-A",
        ),
        (
            "[profiles.p.env_headers]\nHost = \"HOME\"",
            "routing or framing",
        ),
        (
            "[profiles.p.headers]\nx-a = \"1\"\n[profiles.p.env_headers]\nX-A = \"HOME\"",
            "Duplicate",
        ),
        (
            "[profiles.p.transport]\nproxy_url = \"socks5://127.0.0.1:1080\"",
            "proxy_url",
        ),
        (
            "[profiles.p.transport]\nproxy_url = \"not a url\"",
            "proxy_url",
        ),
        (
            "[profiles.p.transport]\nca_cert_path = \" \"",
            "ca_cert_path",
        ),
        (
            "[profiles.p.extra_body]\ngenerationConfig = {}",
            "generationConfig",
        ),
        ("[profiles.p.headers]\nX-A = \"Bearer ${1BAD}\"", "${...}"),
    ] {
        let error = profile(extra).unwrap_err().to_string();
        assert!(error.contains(message), "{extra}: {error}");
    }
    // Each API names its own reserved keys; a key that is another API's is free.
    let reserved = |api: &str, key: &str| {
        let config = load(&format!("default_profile = \"p\"\n[profiles.p]\napi = \"{api}\"\n[profiles.p.extra_body]\n{key} = 1")).unwrap();
        config.profiles["p"].validate().is_err()
    };
    assert!(reserved("openai", "messages") && !reserved("openai", "contents"));
    assert!(reserved("openai-responses", "store") && !reserved("openai-responses", "messages"));
    assert!(reserved("anthropic", "max_tokens") && !reserved("anthropic", "thinking"));
    assert!(reserved("gemini", "toolConfig") && !reserved("gemini", "safetySettings"));
}

/// A recognisable secret inside each malformed form is absent from the
/// `Profile::validate` error, whatever the form and the field.
#[test]
fn profile_validation_never_echoes_a_malformed_secret() {
    let validate = |extra: &str| {
        let config = load(&format!("default_profile = \"p\"\n[profiles.p]\n{extra}")).unwrap();
        format!("{:#}", config.profiles["p"].validate().unwrap_err())
    };
    for extra in [
        "api_key = \"sk-${live SECRET}tail\"",
        "api_key = \"env:sk-live-SECRET123\"",
        "api_key = \"tok-${SECRET\"",
        "api_key_env = \"sk-live-SECRET123\"",
        "api_key_env = \"SECRET 1234567890abcdef\"",
        "[profiles.p.headers]\nX-A = \"tok-${abc def SECRET}\"",
        "[profiles.p.headers]\nX-A = { env = \"sk-live-SECRET123\" }",
        "[profiles.p.env_headers]\nX-A = \"sk-live-SECRET123\"",
        "[profiles.p.headers]\nX-A = \"{env:SECRET123}\"",
    ] {
        let error = validate(extra);
        assert!(!error.contains("SECRET"), "{extra}: {error}");
    }
}

/// A key written where a variable name belongs is valid (so no legitimate
/// name can ever invalidate a config) but is masked in every display.
#[test]
fn a_key_shaped_variable_name_is_masked_everywhere_it_is_shown() {
    let config = load(
        "default_profile = \"p\"\n[profiles.p]\napi_key_env = \"sk_live_SECRETabc123\"\n[profiles.p.env_headers]\nX-A = \"ghp_SECRET0123456789abcdefABCDEF0123456789\"",
    )
    .unwrap();
    let profile = &config.profiles["p"];
    profile.validate().unwrap();
    let shown = [
        toml::to_string_pretty(&config.redacted()).unwrap(),
        format!("{:?}", profile.redacted()),
        builder_config::ProfileOverrides::describe_profile_setting(profile, "api_key_env").unwrap(),
        builder_config::ProfileOverrides::describe_profile_setting(profile, "env_headers.x-a")
            .unwrap(),
    ]
    .join("\n");
    assert!(!shown.contains("SECRET"), "{shown}");
    assert!(
        shown.contains("sk_l…") && shown.contains("looks like a key"),
        "{shown}"
    );
    // The ordinary names stay readable.
    let ordinary =
        load("default_profile = \"p\"\n[profiles.p]\napi_key_env = \"HF_HUB_ENABLE_HF_TRANSFER\"")
            .unwrap();
    ordinary.profiles["p"].validate().unwrap();
    assert!(
        toml::to_string_pretty(&ordinary.redacted())
            .unwrap()
            .contains("HF_HUB_ENABLE_HF_TRANSFER")
    );
}

#[test]
fn redaction_hides_header_references_and_proxy_credentials_everywhere() {
    let mut config = load(NEW_APIS).unwrap();
    let gem = config.profiles.get_mut("gem").unwrap();
    gem.headers.insert(
        "X-Key".into(),
        Secret::Literal("Bearer ${TOKEN_VAR}".into()),
    );
    gem.headers.insert(
        "X-Plain".into(),
        Secret::Literal("plain-secret-value".into()),
    );
    let redacted = config.redacted();
    for output in [
        toml::to_string(&redacted).unwrap(),
        format!("{:?}", config.profiles["gem"]),
        format!("{:?}", redacted),
    ] {
        assert!(
            !output.contains("s3cret-pw") && !output.contains("plain-secret-value"),
            "{output}"
        );
    }
    let shown = toml::to_string(&redacted).unwrap();
    assert!(
        shown.contains("<env:TOKEN_VAR>") && shown.contains("redacted@proxy.example.com"),
        "{shown}"
    );
    // The file keeps the real values for the user's own transport.
    assert!(toml::to_string(&config).unwrap().contains("s3cret-pw"));
}

#[test]
fn local_endpoints_are_classified_by_one_function_for_urls_profiles_and_presets() {
    use builder_config::{all_presets, host::is_local_url};
    let profile = |url: &str| Profile {
        base_url: url.into(),
        ..Profile::default()
    };
    for (url, local) in [
        ("http://127.0.0.1:8080/v1", true),
        ("https://api.openai.com/v1", false),
    ] {
        assert_eq!(profile(url).is_local(), local);
        assert_eq!(is_local_url(url), local);
    }
    for preset in all_presets() {
        assert_eq!(
            preset.is_local(),
            preset.to_profile().is_local(),
            "{}",
            preset.id
        );
    }
}

#[test]
fn validate_all_warns_on_missing_env_headers_and_literal_secret_env_refs() {
    let mut config = Config::default();
    let profile = config.profiles.get_mut("local").unwrap();
    profile.api_key = Some(Secret::Literal("env:BUILDER_MISSING_API_KEY_TEST".into()));
    profile.headers.insert(
        "Authorization".into(),
        Secret::Literal("Bearer ${BUILDER_MISSING_HEADER_REF_TEST}".into()),
    );
    profile
        .env_headers
        .insert("X-Tenant".into(), "BUILDER_MISSING_ENV_HEADER_TEST".into());

    let issues = config.validate_all();
    let messages: Vec<&str> = issues.iter().map(|i| i.message.as_str()).collect();
    for var in [
        "BUILDER_MISSING_API_KEY_TEST",
        "BUILDER_MISSING_HEADER_REF_TEST",
        "BUILDER_MISSING_ENV_HEADER_TEST",
    ] {
        assert!(
            messages.iter().any(|m| m.contains(var)),
            "expected warning for {var}, got: {messages:?}"
        );
    }
}
