use super::*;

#[test]
fn config_without_routing_or_permissions_remains_compatible() {
    let legacy = r#"
default_profile = "local"

[profiles.local]
base_url = "http://127.0.0.1:8080/v1"
model = "qwen4-27b"
roles = ["chat"]
"#;
    let parsed: Config = toml::from_str(legacy).expect("legacy config should parse");
    assert!(parsed.permissions.is_empty());
    assert!(parsed.profiles["local"].routing.is_empty());
    parsed.profiles["local"].validate().unwrap();
    let rendered = toml::to_string_pretty(&parsed).unwrap();
    assert!(!rendered.contains("[permissions]"));
    assert!(!rendered.contains(".routing]"));
}

#[test]
fn image_retention_defaults_to_thirty_days_and_zero_keeps_forever() {
    let base = "default_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n";
    let parsed: Config = toml::from_str(base).unwrap();
    assert_eq!(parsed.image_retention_days, 30);
    assert_eq!(Config::default().image_retention_days, 30);
    let forever: Config = toml::from_str(&format!("image_retention_days = 0\n{base}")).unwrap();
    assert_eq!(forever.image_retention_days, 0);
    // It shows in `config show`, which prints the file as it will be saved.
    let rendered = toml::to_string_pretty(&parsed).unwrap();
    assert!(rendered.contains("image_retention_days = 30"), "{rendered}");
    assert!(toml::from_str::<Config>(&format!("image_retention_days = -1\n{base}")).is_err());
}

#[test]
fn trusted_workspaces_round_trip_and_stay_out_of_default_files() {
    let parsed: Config = toml::from_str(
        "trusted_workspaces = [\"/work/repo\"]\ndefault_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n",
    )
    .unwrap();
    assert_eq!(
        parsed.trusted_workspaces,
        [TrustedWorkspace::Path("/work/repo".into())]
    );
    assert!(
        toml::to_string_pretty(&parsed)
            .unwrap()
            .contains("trusted_workspaces")
    );
    assert!(
        !toml::to_string_pretty(&Config::default())
            .unwrap()
            .contains("trusted_workspaces")
    );
}

#[test]
fn routing_and_permissions_toml_round_trip_and_validate() {
    let toml_src = r#"
default_profile = "local"

[permissions]
allow_shell_prefixes = ["cargo test", "git status"]
allow_tools = ["edit_file"]

[profiles.local]
base_url = "http://127.0.0.1:8080/v1"
model = "qwen4-27b"
roles = ["chat"]

[profiles.local.routing]
escalate_on_stall = true

[profiles.local.routing.planner]
model = "qwen4-27b"

[profiles.local.routing.implementer]
model = "qwen4-35b-a3b"

[profiles.local.routing.reviewer]
profile = "claude"

[profiles.claude]
api = "anthropic"
base_url = "https://api.anthropic.com/v1"
model = "claude-sonnet-4-5"
roles = ["chat"]
"#;
    let parsed: Config = toml::from_str(toml_src).expect("routing+permissions should parse");
    assert_eq!(
        parsed.permissions.allow_shell_prefixes,
        vec!["cargo test", "git status"]
    );
    assert_eq!(parsed.permissions.allow_tools, vec!["edit_file"]);
    let routing = &parsed.profiles["local"].routing;
    assert!(routing.escalate_on_stall);
    assert_eq!(
        routing.planner.as_ref().and_then(|t| t.model.as_deref()),
        Some("qwen4-27b")
    );
    assert_eq!(
        routing
            .implementer
            .as_ref()
            .and_then(|t| t.model.as_deref()),
        Some("qwen4-35b-a3b")
    );
    assert_eq!(
        routing.reviewer.as_ref().and_then(|t| t.profile.as_deref()),
        Some("claude")
    );
    parsed.profiles["local"].validate().unwrap();

    // Empty RoleTarget fails validation.
    let mut invalid = parsed.profiles["local"].clone();
    invalid.routing.planner = Some(RoleTarget::default());
    assert!(invalid.validate().is_err());
}

fn config_from(source: &str) -> Config {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), source).unwrap();
    Config::load(home.path()).expect("loading never checks references")
}

#[test]
fn a_dangling_reference_still_loads_so_the_config_commands_can_repair_it() {
    let config = config_from(
        "default_profile = \"local\"\n[memory]\nenabled = true\nextraction_profile = \"nope\"\n[profiles.local]\n[profiles.local.routing.planner]\nprofile = \"clod\"\n",
    );
    assert!(config.check_references("local").is_err());
}

#[test]
fn check_references_names_the_setting_the_profile_and_the_fix() {
    let config = config_from(
        "default_profile = \"local\"\n[profiles.local]\n[profiles.local.routing.planner]\nprofile = \"clod\"\n[profiles.claude]\n",
    );
    let message = format!("{:#}", config.check_references("local").unwrap_err());
    assert!(
        message.contains("profiles.local.routing.planner.profile")
            && message.contains("'clod'")
            && message.contains("buildog config add clod")
            && message.contains("claude, local"),
        "{message}"
    );
    // Only the routing of the profile the run starts on is followed.
    config.check_references("claude").unwrap();
}

#[test]
fn a_run_is_refused_on_a_profile_whose_references_do_not_resolve() {
    let config = config_from(
        "default_profile = \"local\"\n[profiles.local]\n[profiles.local.routing.planner]\nprofile = \"clod\"\n[profiles.claude]\n",
    );
    // The profile itself is fine; what it points at is not.
    let (name, profile) = config.profile(Some("local")).unwrap();
    let message = format!("{:#}", config.check_run(&name, &profile).unwrap_err());
    assert!(message.contains("'clod'"), "{message}");
    let (name, profile) = config.profile(Some("claude")).unwrap();
    config.check_run(&name, &profile).unwrap();
}

#[test]
fn check_references_skips_settings_the_run_never_reads() {
    let memory = |settings: &str| {
        config_from(&format!(
            "default_profile = \"local\"\n[memory]\n{settings}\n[profiles.local]\n"
        ))
    };
    // A leftover embedding profile is unread unless the backend is remote.
    for backend in ["local", "lexical"] {
        memory(&format!(
            "enabled = true\nembedding_backend = \"{backend}\"\nembedding_profile = \"nope\""
        ))
        .check_references("local")
        .unwrap();
    }
    let message = format!(
        "{:#}",
        memory("enabled = true\nembedding_backend = \"remote\"\nembedding_profile = \"nope\"")
            .check_references("local")
            .unwrap_err()
    );
    assert!(
        message.contains("memory.embedding_profile") && message.contains("'nope'"),
        "{message}"
    );

    let message = format!(
        "{:#}",
        memory("enabled = true\nextraction_profile = \"nope\"")
            .check_references("local")
            .unwrap_err()
    );
    assert!(message.contains("memory.extraction_profile"), "{message}");
    // A blank extraction profile means "share the chat profile", as at runtime.
    memory("enabled = true\nextraction_profile = \"  \"")
        .check_references("local")
        .unwrap();
    // Nothing reads memory settings while memory is off.
    memory("extraction_profile = \"nope\"")
        .check_references("local")
        .unwrap();
}

fn saved_default(home: &Path) -> (Config, ConfigBaseline) {
    Config::default().save(home).unwrap();
    Config::load_with_baseline(home).unwrap()
}

#[test]
fn the_baseline_is_the_digest_of_the_bytes_that_were_parsed() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(
        Config::load_with_baseline(home.path()).unwrap().1,
        ConfigBaseline(None)
    );
    let (_, baseline) = saved_default(home.path());
    let bytes = std::fs::read(home.path().join("config.toml")).unwrap();
    assert_eq!(
        baseline.0,
        Some(builder_core::domain::memory::digest(&bytes))
    );
}

#[test]
fn update_saves_the_edit_and_moves_the_baseline_to_the_saved_bytes() {
    let home = tempfile::tempdir().unwrap();
    let (mut config, mut baseline) = saved_default(home.path());
    let ((), warning) = config
        .update(home.path(), Some(&mut baseline), |latest| {
            latest.profiles.get_mut("local").unwrap().model = "qwen4".into();
            Ok(())
        })
        .unwrap();
    assert_eq!(warning, None);
    assert_eq!(config.profiles["local"].model, "qwen4");
    let (reloaded, loaded_baseline) = Config::load_with_baseline(home.path()).unwrap();
    assert_eq!(reloaded.profiles["local"].model, "qwen4");
    assert_eq!(baseline, loaded_baseline);
    // The refreshed baseline lets the next update through.
    config
        .update(home.path(), Some(&mut baseline), |latest| {
            latest.default_profile = "local".into();
            Ok(())
        })
        .unwrap();
}

#[cfg(unix)]
#[test]
fn an_update_whose_directory_cannot_be_flushed_is_still_saved() {
    let home = tempfile::tempdir().unwrap();
    let (mut config, mut baseline) = saved_default(home.path());
    let Some(unflushable) = crate::files::atomic_file::unflushable_directory(home.path()) else {
        return;
    };

    let result = config.update(home.path(), Some(&mut baseline), |latest| {
        latest.profiles.get_mut("local").unwrap().model = "qwen4".into();
        Ok(())
    });

    drop(unflushable);
    let ((), warning) = result.expect("the file was replaced, so the update did not fail");
    let warning = warning.expect("the caller is told the directory was not flushed");
    assert!(warning.contains("could not be flushed"), "{warning}");
    assert!(warning.contains("config.toml"), "{warning}");
    assert_eq!(config.profiles["local"].model, "qwen4");
    let (reloaded, loaded_baseline) = Config::load_with_baseline(home.path()).unwrap();
    assert_eq!(reloaded.profiles["local"].model, "qwen4");
    assert_eq!(baseline, loaded_baseline);
}

#[test]
fn update_refuses_a_file_that_changed_in_any_byte_and_reloads_it() {
    let home = tempfile::tempdir().unwrap();
    let (mut config, mut baseline) = saved_default(home.path());
    let path = home.path().join("config.toml");
    let source = std::fs::read_to_string(&path).unwrap();
    // Same parsed values, different bytes.
    std::fs::write(&path, format!("# edited by hand\n{source}")).unwrap();

    let error = config
        .update(home.path(), Some(&mut baseline), |latest| {
            latest.default_profile = "stale".into();
            Ok(())
        })
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("changed elsewhere"),
        "{error:#}"
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .starts_with("# edited by hand")
    );
    // The conflict is not sticky: the caller now holds what is on disk.
    config
        .update(home.path(), Some(&mut baseline), |latest| {
            latest.profiles.get_mut("local").unwrap().model = "retried".into();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        Config::load(home.path()).unwrap().profiles["local"].model,
        "retried"
    );
}

#[test]
fn a_refused_update_loads_the_current_file_whatever_the_reason() {
    let home = tempfile::tempdir().unwrap();
    let (mut config, _) = saved_default(home.path());
    // Someone else adds a profile; this copy does not know it.
    Config::default()
        .update(home.path(), None, |latest| {
            let extra = latest.profiles["local"].clone();
            latest.profiles.insert("elsewhere".into(), extra);
            Ok(())
        })
        .unwrap();
    assert!(!config.profiles.contains_key("elsewhere"));

    // The caller's own check refuses the edit: what it was based on is
    // gone. It must be able to start again from what is on disk.
    let refused = config.update(home.path(), None, |_| -> Result<()> {
        bail!("settings changed elsewhere; reopen")
    });
    assert!(refused.is_err());
    assert!(config.profiles.contains_key("elsewhere"));
}

#[test]
fn an_update_that_changes_nothing_keeps_a_hand_edited_file_as_it_is() {
    let home = tempfile::tempdir().unwrap();
    let (mut config, _) = saved_default(home.path());
    let path = home.path().join("config.toml");
    let edited = format!("# mine\n{}", std::fs::read_to_string(&path).unwrap());
    std::fs::write(&path, &edited).unwrap();
    let (_, mut baseline_after_edit) = Config::load_with_baseline(home.path()).unwrap();
    config
        .update(home.path(), Some(&mut baseline_after_edit), |_| Ok(()))
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);

    // A missing file is created even by a no-op.
    let empty = tempfile::tempdir().unwrap();
    Config::default()
        .update(empty.path(), None, |_| Ok(()))
        .unwrap();
    assert!(empty.path().join("config.toml").exists());
}

#[test]
fn a_failed_mutation_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let (mut config, mut baseline) = saved_default(home.path());
    let before = std::fs::read(home.path().join("config.toml")).unwrap();
    let result: Result<((), Option<String>)> =
        config.update(home.path(), Some(&mut baseline), |latest| {
            latest.default_profile = "half-applied".into();
            bail!("refused")
        });
    assert!(result.is_err());
    assert_eq!(
        std::fs::read(home.path().join("config.toml")).unwrap(),
        before
    );
    assert_eq!(config.default_profile, "local");
}

#[test]
fn concurrent_updates_cannot_both_read_the_same_config_and_overwrite_each_other() {
    let home = tempfile::tempdir().unwrap();
    let (_, baseline) = saved_default(home.path());
    let (inside_tx, inside_rx) = std::sync::mpsc::channel();

    let first = {
        let path = home.path().to_owned();
        let mut baseline = baseline.clone();
        std::thread::spawn(move || {
            Config::default().update(&path, Some(&mut baseline), |latest| {
                inside_tx.send(()).unwrap();
                // Hold the lock long enough for the second writer to arrive.
                std::thread::sleep(std::time::Duration::from_millis(400));
                latest.profiles.insert("first".into(), Profile::default());
                Ok(())
            })
        })
    };
    inside_rx.recv().unwrap();
    let mut baseline = baseline;
    let second = Config::default().update(home.path(), Some(&mut baseline), |latest| {
        latest.profiles.insert("second".into(), Profile::default());
        Ok(())
    });

    first.join().unwrap().unwrap();
    let error = second.unwrap_err();
    assert!(
        format!("{error:#}").contains("changed elsewhere"),
        "{error:#}"
    );
    let saved = Config::load(home.path()).unwrap();
    assert!(saved.profiles.contains_key("first"));
    assert!(!saved.profiles.contains_key("second"), "no lost update");
}

#[test]
fn writers_without_a_baseline_still_serialize_on_the_lock() {
    let home = tempfile::tempdir().unwrap();
    saved_default(home.path());
    let (inside_tx, inside_rx) = std::sync::mpsc::channel();
    let slow = {
        let path = home.path().to_owned();
        std::thread::spawn(move || {
            Config::default().update(&path, None, |latest| {
                inside_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(300));
                latest.profiles.insert("slow".into(), Profile::default());
                Ok(())
            })
        })
    };
    inside_rx.recv().unwrap();
    Config::default()
        .update(home.path(), None, |latest| {
            latest.profiles.insert("quick".into(), Profile::default());
            Ok(())
        })
        .unwrap();
    slow.join().unwrap().unwrap();
    let saved = Config::load(home.path()).unwrap();
    assert!(saved.profiles.contains_key("slow") && saved.profiles.contains_key("quick"));
}

#[test]
fn permissions_deny_and_ask_round_trip_and_unknown_keys_fail() {
    let config: Config = toml::from_str(
        r#"
default_profile = "local"
[permissions]
deny_tools = ["shell_bg"]
deny_shell_prefixes = ["rm -rf /"]
ask_tools = ["write_file"]
ask_shell_prefixes = ["git push"]
allow_tools = ["edit_file"]
allow_shell_prefixes = ["cargo test"]
[profiles.local]
"#,
    )
    .unwrap();
    assert_eq!(config.permissions.deny_shell_prefixes, ["rm -rf /"]);
    assert_eq!(config.permissions.ask_tools, ["write_file"]);
    config.permissions.validate().unwrap();
    let rendered = toml::to_string_pretty(&config).unwrap();
    assert_eq!(
        toml::from_str::<Config>(&rendered).unwrap().permissions,
        config.permissions
    );
    assert!(toml::from_str::<Config>("[permissions]\nforbid_tools = []\n").is_err());
}

#[test]
fn a_permission_entry_that_can_never_match_is_an_error() {
    for (field, entry, expected) in [
        (
            "deny_shell_prefixes",
            "",
            "blank entry, which never matches",
        ),
        ("ask_tools", "   ", "blank entry"),
        ("allow_shell_prefixes", "", "blank entry"),
        ("allow_tools", "\t", "blank entry"),
        ("deny_tools", "a\nb", "line break"),
        ("deny_shell_prefixes", "*", "not a wildcard"),
        ("deny_shell_prefixes", "rm *", "not a wildcard"),
        ("ask_shell_prefixes", "git push *", "not a wildcard"),
        ("deny_shell_prefixes", "Bash(git push:*)", "not a wildcard"),
        ("deny_shell_prefixes", "rm; ls", "shell syntax"),
        ("deny_shell_prefixes", "git push && x", "shell syntax"),
        ("deny_shell_prefixes", "cat | sh", "shell syntax"),
        ("deny_shell_prefixes", "'rm'", "shell syntax"),
        ("deny_shell_prefixes", "echo $HOME", "shell syntax"),
        ("deny_shell_prefixes", "-rf", "starts with a program"),
        ("deny_shell_prefixes", "FOO=1 rm", "assignment"),
        ("allow_shell_prefixes", "cargo test *", "not a wildcard"),
        ("deny_tools", "*", "not a wildcard"),
        ("ask_tools", "edit file", "no spaces"),
    ] {
        // `[permissions]` is a top-level table, so it comes before any
        // `[profiles.*]` table in the file.
        let source = format!(
            "default_profile = \"local\"\n[permissions]\n{field} = [{entry:?}]\n[profiles.local]\n"
        );
        let config: Config = toml::from_str(&source).unwrap();
        let message = format!("{:#}", config.permissions.validate().unwrap_err());
        assert!(
            message.contains(&format!("permissions.{field}")) && message.contains(expected),
            "{field} {entry:?}: {message}"
        );
        assert!(
            !message.contains("match everything"),
            "a blank entry matches nothing: {message}"
        );
    }
    // What can match is accepted.
    for (field, entry) in [
        ("deny_shell_prefixes", "rm"),
        ("deny_shell_prefixes", "/bin/rm"),
        ("deny_shell_prefixes", "git push"),
        ("deny_shell_prefixes", "git push --force-with-lease"),
        ("ask_shell_prefixes", "kubectl -n prod delete"),
        ("allow_shell_prefixes", "cargo test"),
        ("deny_tools", "mcp__github__create_issue"),
        ("deny_tools", "shell_bg"),
    ] {
        let source = format!(
            "default_profile = \"local\"\n[permissions]\n{field} = [{entry:?}]\n[profiles.local]\n"
        );
        let config: Config = toml::from_str(&source).unwrap();
        config
            .permissions
            .validate()
            .unwrap_or_else(|error| panic!("{entry}: {error:#}"));
    }
}

#[test]
fn sandbox_config_parses_strictly() {
    let config: Config = toml::from_str(
        "default_profile = \"local\"\n[sandbox]\nenabled = true\nallow_network = false\n[profiles.local]\n",
    )
    .unwrap();
    assert_eq!(config.sandbox.enabled, Some(true));
    assert_eq!(config.sandbox.allow_network, Some(false));
    // A string or a typo does not quietly mean "off".
    for bad in [
        "enabled = \"yes\"",
        "enabled = 1",
        "allow-network = true",
        "mode = \"bwrap\"",
    ] {
        let source = format!("default_profile = \"local\"\n[sandbox]\n{bad}\n[profiles.local]\n");
        assert!(toml::from_str::<Config>(&source).is_err(), "{bad}");
    }
    assert!(
        !toml::to_string_pretty(&Config::default())
            .unwrap()
            .contains("sandbox")
    );
}

#[test]
fn role_targets_read_and_write_one_text_form() {
    for (text, profile, model) in [
        ("qwen", None, Some("qwen")),
        ("claude/sonnet", Some("claude"), Some("sonnet")),
        ("claude/", Some("claude"), None),
        (
            "openrouter/meta-llama/llama-3",
            Some("openrouter"),
            Some("meta-llama/llama-3"),
        ),
    ] {
        let target = RoleTarget::parse(text).unwrap();
        assert_eq!(target.profile.as_deref(), profile, "{text}");
        assert_eq!(target.model.as_deref(), model, "{text}");
        assert_eq!(target.to_string(), text);
    }
    for bad in ["", "  ", "/model"] {
        assert!(RoleTarget::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn small_is_a_utility_target_not_a_routing_phase() {
    let mut routing = RoleRouting {
        small: Some(RoleTarget::parse("local/tiny").unwrap()),
        ..RoleRouting::default()
    };
    assert!(!routing.is_empty());
    assert!(!routing.is_configured(), "small alone routes no phase");
    assert_eq!(
        routing.targets().map(|(role, _)| role).collect::<Vec<_>>(),
        ["small"]
    );
    routing.small = Some(RoleTarget::default());
    assert!(
        routing
            .validate()
            .unwrap_err()
            .to_string()
            .contains("routing.small")
    );
}

#[test]
fn aliases_resolve_through_a_bounded_chain() {
    let alias = |pairs: &[(&str, &str)]| Config {
        aliases: pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect(),
        ..Config::default()
    };
    let config = alias(&[
        ("fast", "openai/mini"),
        ("quick", "fast"),
        ("bare", "gpt-x"),
    ]);
    let target = config.resolve_alias("quick").unwrap().unwrap();
    assert_eq!(target, RoleTarget::parse("openai/mini").unwrap());
    assert_eq!(
        config
            .resolve_alias(" bare ")
            .unwrap()
            .unwrap()
            .model
            .as_deref(),
        Some("gpt-x")
    );
    assert_eq!(config.resolve_alias("not-an-alias").unwrap(), None);

    // Four aliases in a row are allowed, five are not.
    let four = alias(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "p/m")]);
    assert_eq!(
        four.resolve_alias("a").unwrap().unwrap().model.as_deref(),
        Some("m")
    );
    let five = alias(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e"), ("e", "p/m")]);
    assert!(format!("{:#}", five.resolve_alias("a").unwrap_err()).contains("more than 4"));

    let cycle = alias(&[("a", "b"), ("b", "a")]);
    assert!(format!("{:#}", cycle.resolve_alias("a").unwrap_err()).contains("cycle"));
    let selfish = alias(&[("a", "a")]);
    assert!(selfish.resolve_alias("a").is_err());
    let empty = alias(&[("a", " ")]);
    assert!(empty.resolve_alias("a").is_err());
}

fn small_profiles() -> (Profile, BTreeMap<String, Profile>) {
    let mut local = Profile::default();
    local.routing.small = Some(RoleTarget {
        profile: Some("tiny".into()),
        model: Some("tiny-model".into()),
    });
    let tiny = Profile {
        model: "tiny-default".into(),
        ..Profile::default()
    };
    let profiles = BTreeMap::from([("local".into(), local.clone()), ("tiny".into(), tiny)]);
    (local, profiles)
}

#[test]
fn the_small_target_resolves_like_any_other_with_its_model_laid_over_its_profile() {
    let (local, profiles) = small_profiles();
    let small = local.resolve_small("local", &profiles).unwrap().unwrap();
    assert_eq!(small.model, "tiny-model");
    assert!(
        Profile::default()
            .resolve_small("local", &profiles)
            .unwrap()
            .is_none()
    );
    // A target without a profile is the profile it is read from, as it runs.
    let mut same = Profile::default();
    same.routing.small = Some(RoleTarget {
        profile: None,
        model: Some("m".into()),
    });
    let small = same.resolve_small("local", &profiles).unwrap().unwrap();
    assert_eq!(small.model, "m");
}

#[test]
fn a_targets_model_runs_with_its_own_settings() {
    let mut home = Profile {
        model: "big".into(),
        context_tokens: Some(196_608),
        ..Profile::default()
    };
    home.models.insert(
        "glimmer".into(),
        ModelSettings {
            context_tokens: Some(262_144),
            max_output_tokens: Some(8192),
            ..ModelSettings::default()
        },
    );
    let target = RoleTarget {
        profile: None,
        model: Some("glimmer".into()),
    };
    let (name, profile) = target.resolve("local", &home, &BTreeMap::new()).unwrap();
    assert_eq!(name, "local");
    assert_eq!(profile.model, "glimmer");
    assert_eq!(profile.context_tokens, Some(262_144));
    assert_eq!(profile.max_output_tokens, 8192);
}

#[test]
fn a_window_left_out_is_the_servers_and_a_window_set_is_a_ceiling() {
    let unset = Profile::default();
    assert_eq!(unset.context_tokens, None);
    assert_eq!(unset.context_window(Some(262_144)), 262_144);
    assert_eq!(unset.context_window(None), DEFAULT_CONTEXT_TOKENS);
    // A report too small to be a real window is not one.
    assert_eq!(unset.context_window(Some(512)), DEFAULT_CONTEXT_TOKENS);
    assert_eq!(unset.known_window(None), None);
    let set = Profile {
        context_tokens: Some(196_608),
        ..Profile::default()
    };
    assert_eq!(set.context_window(Some(262_144)), 196_608);
    assert_eq!(set.context_window(Some(131_072)), 131_072);
    assert_eq!(set.context_window(None), 196_608);
    // An output budget is checked against a window only when one is set.
    let wide_output = Profile {
        max_output_tokens: 100_000,
        ..Profile::default()
    };
    wide_output.validate().unwrap();
    assert!(
        Profile {
            context_tokens: Some(65_536),
            ..wide_output
        }
        .validate()
        .is_err()
    );
    // A saved profile without a window stays without one.
    let text = toml::to_string(&unset).unwrap();
    assert!(!text.contains("context_tokens"), "{text}");
}

#[test]
fn an_unresolvable_small_target_is_an_error_and_never_the_active_profile() {
    let (mut local, mut profiles) = small_profiles();
    profiles.remove("tiny");
    let error = format!("{:#}", local.resolve_small("local", &profiles).unwrap_err());
    assert!(
        error.contains("routing.small") && error.contains("'tiny'"),
        "{error}"
    );
    // Nor does a profile that cannot chat stand in for it.
    profiles.insert(
        "tiny".into(),
        Profile {
            roles: vec![ModelRole::Embed],
            ..Profile::default()
        },
    );
    assert!(local.resolve_small("local", &profiles).is_err());
    // The check an agent makes where it starts refuses it too.
    let config = Config {
        profiles,
        ..Config::default()
    };
    local.routing.small = Some(RoleTarget {
        profile: Some("gone".into()),
        model: None,
    });
    assert!(config.check_profile_references("local", &local).is_err());
}

#[test]
fn fallback_targets_are_validated_and_their_profiles_must_exist() {
    let config = config_from(
        "default_profile = \"local\"\n[profiles.local]\n[[profiles.local.fallback]]\nprofile = \"gone\"\nmodel = \"m\"\n[profiles.claude]\n",
    );
    let message = format!("{:#}", config.check_references("local").unwrap_err());
    assert!(
        message.contains("profiles.local.fallback[0].profile") && message.contains("'gone'"),
        "{message}"
    );
    config.check_references("claude").unwrap();

    let mut profile = Profile::default();
    profile.fallback.push(RoleTarget::default());
    assert!(
        profile
            .validate()
            .unwrap_err()
            .to_string()
            .contains("fallback[0]")
    );
}

#[test]
fn a_default_config_writes_none_of_the_optional_tables() {
    let rendered = toml::to_string_pretty(&Config::default()).unwrap();
    for absent in [
        "aliases",
        "favorites",
        "fallback",
        "models",
        "permissions",
        "sandbox",
    ] {
        assert!(!rendered.contains(absent), "{absent} in:\n{rendered}");
    }
}

#[test]
fn a_profile_is_added_once_and_never_replaced() {
    let mut config = Config::default();
    let hosted = Profile {
        base_url: "https://models.example.test/v1".into(),
        ..Profile::default()
    };
    assert_eq!(
        config
            .add_profile(" hosted ", hosted.clone(), false)
            .unwrap(),
        "hosted"
    );
    assert_eq!(config.default_profile, "local");
    // A second add keeps the first, with what it carries.
    config.profiles.get_mut("hosted").unwrap().api_key = Some(Secret::Literal("kept".into()));
    let error = config
        .add_profile("hosted", Profile::default(), true)
        .unwrap_err();
    assert!(format!("{error:#}").contains("already exists"), "{error:#}");
    assert_eq!(
        config.default_profile, "local",
        "a refused add selects nothing"
    );
    assert!(config.profiles["hosted"].api_key.is_some());

    assert!(config.add_profile("  ", hosted.clone(), false).is_err());
    assert!(config.add_profile("a/b", hosted.clone(), false).is_err());
    let mut invalid = hosted.clone();
    invalid.model.clear();
    assert!(config.add_profile("bad", invalid, false).is_err());
    assert!(!config.profiles.contains_key("bad"));
    config.add_profile("third", hosted, true).unwrap();
    assert_eq!(config.default_profile, "third");
}

#[test]
fn references_to_a_profile_name_every_setting_that_would_dangle() {
    let mut config = config_from(
        "default_profile = \"local\"\n[profiles.local]\n[profiles.local.routing.reviewer]\nprofile = \"claude\"\n[[profiles.local.fallback]]\nprofile = \"claude\"\n[profiles.claude]\n[aliases]\nbig = \"claude/opus\"\nplain = \"opus\"\n",
    );
    config.favorites = vec!["claude/opus".into(), "local/small".into()];
    config.review_panel = vec!["claude/opus".into(), "claude/sonnet".into()];
    config.default_profile = "claude".into();
    assert_eq!(
        config.references_to("claude"),
        [
            "profiles.local.routing.reviewer.profile",
            "profiles.local.fallback[0].profile",
            "aliases.big",
            "favorites",
            "review_panel",
            "default_profile",
        ]
    );
    assert_eq!(config.references_to("local"), ["favorites"]);
    assert!(config.references_to("nobody").is_empty());
}

#[test]
fn references_are_checked_on_the_profile_as_it_will_run() {
    let config = config_from("default_profile = \"local\"\n[profiles.local]\n");
    config.check_references("local").unwrap();
    let mut effective = config.profiles["local"].clone();
    effective.routing.small = Some(RoleTarget::parse("gone/tiny").unwrap());
    let message = format!(
        "{:#}",
        config
            .check_profile_references("local", &effective)
            .unwrap_err()
    );
    assert!(
        message.contains("profiles.local.routing.small.profile"),
        "{message}"
    );
}

#[test]
fn a_redacted_profile_hides_its_key_and_header_values() {
    let mut profile = Profile {
        api_key: Some(Secret::Literal("sk-secret".into())),
        ..Profile::default()
    };
    profile
        .headers
        .insert("X-Org".into(), Secret::Literal("org-secret".into()));
    profile
        .headers
        .insert("X-Env".into(), Secret::Environment { env: "ORG".into() });
    let shown = toml::to_string_pretty(&profile.redacted()).unwrap();
    assert!(!shown.contains("secret"), "{shown}");
    assert!(
        shown.contains("ORG"),
        "a variable name is not a secret: {shown}"
    );
}

#[test]
fn every_display_of_a_profile_hides_its_credentials() {
    use crate::overrides::{describe_override, describe_profile_setting};
    let mut profile = Profile {
        api_key: Some(Secret::Literal("sk-key-secret".into())),
        transport: TransportOptions {
            proxy_url: Some("http://proxyuser:proxy-secret@proxy.test:3128".into()),
            ca_cert_path: None,
        },
        ..Profile::default()
    };
    profile
        .headers
        .insert("x-org".into(), Secret::Literal("org-secret".into()));
    profile
        .env_headers
        .insert("x-team".into(), "TEAM_TOKEN_VAR".into());
    let mut config = Config::default();
    config.profiles.insert("p".into(), profile.clone());
    let mut overrides = ProfileOverrides::default();
    overrides
        .parse_and_apply("headers.x-org=env:ORG_SECRET_VAR")
        .unwrap();
    overrides
        .parse_and_apply("env_headers.x-team=TEAM_TOKEN_VAR")
        .unwrap();
    let effective = overrides.apply_to(&profile).unwrap();

    let shown = [
        // `config show`
        toml::to_string_pretty(&config.redacted()).unwrap(),
        // `config show --effective` and `doctor`
        toml::to_string_pretty(&effective.redacted()).unwrap(),
        // debug output
        format!("{profile:?} {config:?}"),
        // `/set` and `/status` listings, and the settings panel
        overrides
            .iter()
            .map(|(key, action)| describe_override(&key, &action))
            .collect::<Vec<_>>()
            .join(","),
        describe_profile_setting(&effective, "headers.x-org").unwrap(),
        describe_profile_setting(&effective, "env_headers.x-team").unwrap(),
        // errors
        format!(
            "{:#}",
            ProfileOverrides::default()
                .parse_and_apply("env_headers.x-team=org-secret")
                .unwrap_err()
        ),
        {
            let mut bad = profile.clone();
            bad.env_headers
                .insert("x-bad".into(), "sk-key-secret".into());
            format!("{:#}", bad.validate().unwrap_err())
        },
    ]
    .join("\n");
    for secret in ["sk-key-secret", "org-secret", "proxy-secret", "proxyuser"] {
        assert!(!shown.contains(secret), "{secret} shown:\n{shown}");
    }
    // Variable names are not secrets and stay visible.
    assert!(shown.contains("TEAM_TOKEN_VAR"), "{shown}");
}

#[test]
fn typed_model_text_follows_one_grammar() {
    let profile = |base_url: &str, model: &str| Profile {
        base_url: base_url.into(),
        model: model.into(),
        ..Profile::default()
    };
    let mut openrouter = profile("https://openrouter.ai/api/v1", "openai/gpt-4.1");
    openrouter
        .models
        .insert("tuned".into(), ModelSettings::default());
    let mut config = Config {
        default_profile: "openrouter".into(),
        profiles: BTreeMap::from([
            ("openrouter".into(), openrouter),
            (
                "anthropic".into(),
                profile("https://api.anthropic.com/v1", "claude-a"),
            ),
            ("local".into(), profile("http://127.0.0.1:8080/v1", "qwen")),
        ]),
        aliases: BTreeMap::from([
            ("fast".into(), "local/small".into()),
            ("tune".into(), "tuned".into()),
            // Even an alias named like a model id the profile serves is an alias first.
            ("openai/gpt-4.1".into(), "local/".into()),
        ]),
        ..Config::default()
    };
    let choose = |config: &Config, discovered: &[&str], text: &str| {
        let discovered: Vec<String> = discovered.iter().map(|m| (*m).to_owned()).collect();
        let choice = config
            .resolve_model("openrouter", &discovered, text, |_| false)
            .unwrap()
            .choice;
        (choice.profile, choice.model)
    };
    let pair = |profile: &str, model: &str| (profile.to_owned(), model.to_owned());

    // 1. alias, whose target is read like any text; the alias wins over a known id.
    assert_eq!(choose(&config, &[], "fast"), pair("local", "small"));
    assert_eq!(choose(&config, &[], "tune"), pair("openrouter", "tuned"));
    assert_eq!(
        choose(&config, &[], "openai/gpt-4.1"),
        pair("local", "qwen")
    );
    config.aliases.remove("openai/gpt-4.1");
    // 2. a known id, however a slash falls in it, in the case the server uses.
    assert_eq!(
        choose(&config, &[], "openai/gpt-4.1"),
        pair("openrouter", "openai/gpt-4.1")
    );
    assert_eq!(choose(&config, &[], "TUNED"), pair("openrouter", "tuned"));
    assert_eq!(
        choose(
            &config,
            &["anthropic/claude-sonnet-4"],
            "Anthropic/Claude-Sonnet-4"
        ),
        pair("openrouter", "anthropic/claude-sonnet-4"),
        "a discovered id beats a configured profile of the same first word"
    );
    // 3. `<profile>/<model>` and `<profile>/`.
    assert_eq!(choose(&config, &[], "local/other"), pair("local", "other"));
    assert_eq!(
        choose(&config, &[], "local/vendor/m"),
        pair("local", "vendor/m")
    );
    assert_eq!(choose(&config, &[], "local/"), pair("local", "qwen"));
    // 4. anything else is a model id on this profile.
    assert_eq!(
        choose(&config, &[], "anthropic-ish/claude"),
        pair("openrouter", "anthropic-ish/claude")
    );
    assert_eq!(
        choose(&config, &[], "mystery"),
        pair("openrouter", "mystery")
    );
    assert_eq!(
        choose(&config, &[], "meta-llama/llama-3"),
        pair("openrouter", "meta-llama/llama-3"),
        "a vendor prefix that is no profile is part of the id"
    );
    assert!(
        config
            .resolve_model("openrouter", &[], "  ", |_| false)
            .is_err()
    );
    assert!(config.resolve_model("gone", &[], "x", |_| false).is_err());
}

#[test]
fn resolution_cases_that_misroute_are_pinned_and_say_where_text_went() {
    let preset = |name: &str| find_preset(name).unwrap().to_profile();
    let mut openrouter = preset("openrouter");
    openrouter.model = "openai/gpt-4.1".into();
    let config = Config {
        default_profile: "openrouter".into(),
        profiles: BTreeMap::from([
            ("openrouter".into(), openrouter),
            ("openai".into(), preset("openai")),
            ("anthropic".into(), preset("anthropic")),
        ]),
        aliases: BTreeMap::from([("gpt-4.1".into(), "anthropic/claude-sonnet-4-5".into())]),
        ..Config::default()
    };
    let by = |text: &str, project: bool| {
        config
            .resolve_model("openrouter", &[], text, |_| project)
            .unwrap()
    };
    let notice = |resolution: &ModelResolution| {
        resolution.notice("openrouter", |_| "your config".to_owned())
    };

    // A vendor prefix that is also a profile moves the session to that
    // vendor's own profile: the gateway's id for it is the preset's model
    // (known), the vendor's other ids are not. The notice says so.
    let moved = by("openai/gpt-4o", false);
    assert_eq!(
        (moved.choice.profile.as_str(), moved.choice.model.as_str()),
        ("openai", "gpt-4o")
    );
    assert_eq!(notice(&moved).unwrap(), "Using openai/gpt-4o");
    // The gateway's own known id stays on the gateway and needs no notice.
    let own = by("openai/gpt-4.1", false);
    assert_eq!(own.choice.profile, "openrouter");
    assert_eq!(notice(&own), None);
    // An alias named like an id the profile serves: the user's wins, a
    // project's yields.
    let user_alias = by("gpt-4.1", false);
    assert_eq!(user_alias.choice.profile, "anthropic");
    assert_eq!(
        notice(&user_alias).unwrap(),
        "Using anthropic/claude-sonnet-4-5 (alias 'gpt-4.1' from your config)"
    );
    // A plain id on the current profile has no notice.
    assert_eq!(notice(&by("mystery", false)), None);
}

#[test]
fn profiles_named_like_aliases_or_model_words_are_fine_but_such_aliases_are_not() {
    // A profile is only read before a `/`, and an alias only as the whole
    // text, so neither shadows the other: `fast` names the profile for
    // `--profile fast` and `fast/m`, and the alias for `--model fast`.
    let mut config = Config::default();
    config.aliases.insert("fast".into(), "local/small".into());
    for name in ["fast", "reset", "save"] {
        config.add_profile(name, Profile::default(), false).unwrap();
    }
    let by = |text: &str| {
        config
            .resolve_model("local", &[], text, |_| false)
            .unwrap()
            .choice
    };
    assert_eq!(by("fast").model, "small");
    assert_eq!(by("save/x").profile, "save");
    // A config that already names such a profile loads and runs.
    let loaded = config_from("default_profile = \"save\"\n[profiles.save]\n[profiles.reset]\n");
    loaded.check_references("save").unwrap();
    assert_eq!(loaded.profile(Some("reset")).unwrap().0, "reset");
    // `/model reset` and `/model save` are commands, so an alias of that
    // name could never be used: `config validate` says so.
    config.aliases.insert("Reset".into(), "local/x".into());
    let issues = config.validate_all();
    assert!(
        issues
            .iter()
            .any(|issue| issue.scope == "aliases.Reset"
                && issue.message.contains("`/model` takes")),
        "{issues:?}"
    );
}

#[test]
fn known_models_are_the_configured_listed_and_preset_ones_without_repeats() {
    let preset = find_preset("openai").unwrap();
    let mut profile = preset.to_profile();
    profile.model = "gpt-4.1-mini".into();
    profile.models.insert("o3".into(), ModelSettings::default());
    profile
        .models
        .insert("gpt-4.1-mini".into(), ModelSettings::default());
    assert_eq!(profile.known_models(), ["gpt-4.1-mini", "o3", preset.model]);
    assert_eq!(
        Profile::default().known_models(),
        [Profile::default().model]
    );
}

#[test]
fn connecting_a_preset_adds_it_by_id_or_alias_and_never_replaces_a_profile() {
    let mut config = Config::default();
    let (preset, name) = config.connect_preset(" Claude ", None, false).unwrap();
    assert_eq!((preset.id, name.as_str()), ("anthropic", "anthropic"));
    assert_eq!(config.profiles["anthropic"].api, Api::Anthropic);
    assert_eq!(config.default_profile, "local");

    let (_, name) = config.connect_preset("ollama", Some("home"), true).unwrap();
    assert_eq!(name, "home");
    assert_eq!(config.default_profile, "home");

    // A customised profile of that name is not overwritten by preset defaults.
    config.profiles.get_mut("anthropic").unwrap().model = "mine".into();
    let error = config.connect_preset("anthropic", None, false).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    assert_eq!(config.profiles["anthropic"].model, "mine");

    let error = config.connect_preset("nonesuch", None, false).unwrap_err();
    assert!(error.to_string().contains("openai"), "{error}");
    assert!(config.connect_preset("openai", Some("a/b"), false).is_err());
}

#[test]
fn a_key_saved_before_loopback_names_were_unified_still_names_the_server() {
    let config: Config = toml::from_str(
        "default_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:1234/v1\"\nmodel = \"m\"\n",
    )
    .unwrap();
    let profile = &config.profiles["local"];
    assert_eq!(profile.endpoint_key(), "openai http://localhost:1234/v1");
    assert!(profile.is_saved_endpoint(&profile.endpoint_key()));
    assert!(profile.is_saved_endpoint("openai http://127.0.0.1:1234/v1"));
    for other in [
        "anthropic http://127.0.0.1:1234/v1",
        "openai http://127.0.0.1:9999/v1",
        "openai https://example.com/v1",
        "",
    ] {
        assert!(!profile.is_saved_endpoint(other), "{other}");
    }
}
