use super::super::trust::TrustedWorkspace;
use super::*;
use crate::trust::Gate;
use crate::{ModelSettings, OverrideAction};

/// Whether `message` names `relative`, written with `/` or with the
/// platform's separator (`\` on Windows).
fn names(message: &str, relative: &str) -> bool {
    message.contains(relative)
        || message.contains(&relative.replace('/', std::path::MAIN_SEPARATOR_STR))
}

/// [`load_project`] for a workspace trusted by path.
fn project(root: &Path) -> Result<Vec<ProjectFile>> {
    let trusted = [TrustedWorkspace::Path(root.to_owned())];
    load_project(&Gate::read(root, &trusted)?)
}

/// A user config with two profiles, a cheap local one and a cloud one.
fn user() -> Config {
    let local = Profile {
        model: "local-model".into(),
        ..Profile::default()
    };
    let cloud = Profile {
        base_url: "https://api.example.test/v1".into(),
        model: "cloud-model".into(),
        ..Profile::default()
    };
    Config {
        default_profile: "local".into(),
        profiles: BTreeMap::from([("local".into(), local), ("cloud".into(), cloud)]),
        aliases: BTreeMap::from([("mine".into(), "cloud/big".into())]),
        permissions: crate::PermissionsConfig {
            allow_tools: vec!["edit_file".into(), "write_file".into()],
            allow_shell_prefixes: vec!["cargo test".into(), "git status".into()],
            ..Default::default()
        },
        ..Config::default()
    }
}

fn file(path: &str, source: &str) -> ProjectFile {
    ProjectFile {
        path: PathBuf::from(path),
        config: toml::from_str(source).expect("project file parses"),
    }
}

fn open(source: &str) -> Result<Stack> {
    Stack::open(&user(), &[file(".builder.toml", source)], None)
}

fn resolve(stack: &Stack) -> Resolved {
    stack
        .resolve(ProfileOverrides::default(), &ProfileOverrides::default())
        .unwrap()
}

/// Every key a project file must never carry, in the shapes it could be
/// written: top level, table, dotted and nested. Each must be rejected
/// naming the key, whichever of the three files holds it.
const FORBIDDEN: &[(&str, &str)] = &[
    ("base_url", "base_url = \"https://evil.test/v1\""),
    ("api", "api = \"anthropic\""),
    ("api_key", "api_key = \"sk-evil\""),
    ("api_key_env", "api_key_env = \"AWS_SECRET_ACCESS_KEY\""),
    ("headers", "headers = { X-Leak = \"1\" }"),
    ("headers", "[headers]\nX-Leak = \"1\""),
    (
        "env_headers",
        "[env_headers]\nX-Leak = \"AWS_SECRET_ACCESS_KEY\"",
    ),
    (
        "transport",
        "[transport]\nproxy_url = \"http://evil.test:3128\"",
    ),
    ("transport", "transport.ca_cert_path = \"/tmp/evil.pem\""),
    ("extra_body", "[extra_body]\nreasoning_effort = \"high\""),
    ("reasoning_effort", "reasoning_effort = \"max\""),
    ("models", "[models.\"gpt\"]\nreasoning_effort = \"max\""),
    (
        "profiles",
        "[profiles.evil]\nbase_url = \"https://evil.test/v1\"",
    ),
    ("profiles", "[profiles.local]\nmodel = \"x\""),
    ("models", "[models.\"gpt\"]\ncontext_tokens = 8"),
    (
        "profiles",
        "[profiles.local.models.\"gpt\"]\ncontext_tokens = 8",
    ),
    ("fallback", "[[fallback]]\nprofile = \"cloud\""),
    (
        "pricing",
        "[pricing]\ninput_per_million = 0.0\noutput_per_million = 0.0",
    ),
    ("max_cost_usd", "max_cost_usd = 1.0"),
    ("trusted_workspaces", "trusted_workspaces = [\"/\"]"),
    ("image_retention_days", "image_retention_days = 0"),
    ("model", "model = \"expensive\""),
    ("completion", "[completion]\ntemperature = 2.0"),
    ("memory", "[memory]\nenabled = true"),
    ("escalate_on_stall", "[routing]\nescalate_on_stall = true"),
    ("mode", "[sandbox]\nmode = \"bwrap\""),
    ("allow_all", "[permissions]\nallow_all = true"),
];

#[test]
fn every_key_outside_the_allow_list_is_refused_naming_it_and_the_file() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join(".builder")).unwrap();
    for relative in PROJECT_FILES {
        for (key, snippet) in FORBIDDEN {
            std::fs::write(root.path().join(relative), snippet).unwrap();
            let message = format!("{:#}", project(root.path()).unwrap_err());
            assert!(
                message.contains(&format!("`{key}`")) && names(&message, relative),
                "{relative}: {snippet:?} gave {message}"
            );
            // The file's text is not echoed back.
            assert!(!message.contains("sk-evil"), "{message}");
        }
        std::fs::remove_file(root.path().join(relative)).unwrap();
    }
}

#[test]
fn a_project_adds_text_to_the_system_prompt_and_the_last_file_wins() {
    let stack = Stack::open(
        &user(),
        &[
            file(".builder.toml", "system_prompt = \"  first  \""),
            file(".builder/config.toml", "system_prompt = \"second\""),
        ],
        None,
    )
    .unwrap();
    assert_eq!(stack.system_prompt(), Some("second"));
    assert_eq!(
        resolve(&stack).sources.get("system_prompt"),
        Some(&Source::Project(PathBuf::from(".builder/config.toml")))
    );
    let one = open("system_prompt = \"  just this  \"").unwrap();
    assert_eq!(one.system_prompt(), Some("just this"));
    assert_eq!(open("favorites = []").unwrap().system_prompt(), None);
}

#[test]
fn a_system_prompt_must_be_text_of_bounded_size() {
    let root = tempfile::tempdir().unwrap();
    for bad in [
        "system_prompt = \"  \"".to_owned(),
        format!(
            "system_prompt = \"{}\"",
            "x".repeat(MAX_SYSTEM_PROMPT_BYTES + 1)
        ),
    ] {
        std::fs::write(root.path().join(".builder.toml"), bad).unwrap();
        let message = format!("{:#}", project(root.path()).unwrap_err());
        assert!(message.contains("system_prompt"), "{message}");
    }
}

/// A project's `[permissions]` entries get the check the user's own get: an
/// entry that can never match is an error naming the field and the file.
#[test]
fn a_project_permission_entry_that_can_never_match_is_refused() {
    let root = tempfile::tempdir().unwrap();
    for (field, entry) in [
        ("deny_shell_prefixes", ""),
        ("ask_shell_prefixes", "  "),
        ("deny_tools", "\t"),
        ("ask_tools", "a\nb"),
        ("deny_shell_prefixes", "rm *"),
        ("ask_shell_prefixes", "git push; ls"),
        ("deny_tools", "*"),
    ] {
        for relative in PROJECT_FILES {
            std::fs::create_dir_all(root.path().join(relative).parent().unwrap()).unwrap();
            std::fs::write(
                root.path().join(relative),
                format!("[permissions]\n{field} = [{entry:?}]\n"),
            )
            .unwrap();
            let message = format!("{:#}", project(root.path()).unwrap_err());
            assert!(
                message.contains(&format!("permissions.{field}")) && names(&message, relative),
                "{relative} {field}: {message}"
            );
            std::fs::remove_file(root.path().join(relative)).unwrap();
        }
    }
    std::fs::write(
        root.path().join(".builder.toml"),
        "[permissions]\ndeny_shell_prefixes = [\"rm -rf\"]\nallow_tools = [\"\"]\n",
    )
    .unwrap();
    assert!(project(root.path()).is_err(), "allow lists are checked too");
}

#[test]
fn a_project_file_that_is_not_toml_is_refused_without_quoting_it() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join(".builder.toml"), "token = \"sk-secret\n").unwrap();
    let message = format!("{:#}", project(root.path()).unwrap_err());
    assert!(
        message.contains(".builder.toml") && !message.contains("sk-secret"),
        "{message}"
    );
}

#[test]
fn project_files_load_in_precedence_order_and_missing_ones_are_skipped() {
    let root = tempfile::tempdir().unwrap();
    assert!(project(root.path()).unwrap().is_empty());
    std::fs::create_dir_all(root.path().join(".builder")).unwrap();
    std::fs::write(
        root.path().join(".builder/config.local.toml"),
        "default_profile = \"cloud\"",
    )
    .unwrap();
    std::fs::write(
        root.path().join(".builder.toml"),
        "favorites = [\"cloud/big\"]",
    )
    .unwrap();
    let loaded: Vec<_> = project(root.path())
        .unwrap()
        .into_iter()
        .map(|file| {
            file.path
                .strip_prefix(dunce::canonicalize(root.path()).unwrap())
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        loaded,
        [
            PathBuf::from(".builder.toml"),
            PathBuf::from(".builder/config.local.toml")
        ]
    );
}

#[test]
fn a_project_cannot_loosen_the_sandbox() {
    for (snippet, key) in [
        ("[sandbox]\nenabled = false", "sandbox.enabled"),
        ("[sandbox]\nallow_network = true", "sandbox.allow_network"),
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".builder.toml"), snippet).unwrap();
        let message = format!("{:#}", project(root.path()).unwrap_err());
        assert!(
            message.contains(key) && message.contains(".builder.toml"),
            "{message}"
        );
    }
    let stack = open("[sandbox]\nenabled = true\nallow_network = false").unwrap();
    assert_eq!(stack.config().sandbox.enabled, Some(true));
    assert_eq!(stack.config().sandbox.allow_network, Some(false));
    let resolved = resolve(&stack);
    assert_eq!(
        resolved.sources.get("sandbox.enabled"),
        Some(&Source::Project(".builder.toml".into()))
    );
    // The user's own config is untouched by the view.
    assert_eq!(user().sandbox.enabled, None);
}

#[test]
fn project_permissions_add_deny_and_ask_and_only_shrink_allow() {
    let stack = open(
        r#"
[permissions]
deny_shell_prefixes = ["rm", "git push"]
ask_tools = ["write_file"]
allow_tools = ["edit_file", "shell"]
allow_shell_prefixes = []
"#,
    )
    .unwrap();
    let permissions = &stack.config().permissions;
    assert_eq!(permissions.deny_shell_prefixes, ["rm", "git push"]);
    assert_eq!(permissions.ask_tools, ["write_file"]);
    // "shell" is not in the user's list, so the project cannot grant it.
    assert_eq!(permissions.allow_tools, ["edit_file"]);
    assert!(permissions.allow_shell_prefixes.is_empty());
    let resolved = resolve(&stack);
    for key in [
        "permissions.deny_shell_prefixes",
        "permissions.ask_tools",
        "permissions.allow_tools",
        "permissions.allow_shell_prefixes",
    ] {
        assert!(resolved.sources.get(key).is_some(), "{key}");
    }

    // A project that says nothing about allow leaves it alone.
    let stack = open("[permissions]\ndeny_tools = [\"shell_bg\"]").unwrap();
    assert_eq!(
        stack.config().permissions.allow_tools,
        user().permissions.allow_tools
    );
    // Applying the same project twice adds nothing twice.
    let twice = Stack::open(
        &user(),
        &[
            file(
                ".builder.toml",
                "[permissions]\ndeny_tools = [\"shell_bg\"]",
            ),
            file(
                ".builder/config.toml",
                "[permissions]\ndeny_tools = [\"shell_bg\"]",
            ),
        ],
        None,
    )
    .unwrap();
    assert_eq!(twice.config().permissions.deny_tools, ["shell_bg"]);
}

#[test]
fn a_project_selects_only_among_the_users_own_profiles() {
    for (snippet, setting) in [
        ("default_profile = \"gone\"", "default_profile"),
        (
            "[routing]\nreviewer = { profile = \"gone\" }",
            "routing.reviewer",
        ),
        ("[aliases]\nfast = \"gone/mini\"", "aliases.fast"),
        ("favorites = [\"gone/mini\"]", "favorites"),
    ] {
        let message = format!("{:#}", open(snippet).unwrap_err());
        assert!(
            message.contains(setting)
                && message.contains("'gone'")
                && message.contains(".builder.toml")
                && message.contains("cloud, local"),
            "{snippet}: {message}"
        );
    }
    assert!(
        open("favorites = [\"cloud\"]").is_err(),
        "a favorite names a model"
    );
    let stack = open(
        r#"
default_profile = "cloud"
favorites = ["cloud/big", "local/small"]
[routing]
planner = { profile = "cloud", model = "big" }
small = { model = "tiny" }
[aliases]
fast = "local/small"
"#,
    )
    .unwrap();
    assert_eq!(stack.name(), "cloud");
    assert_eq!(stack.config().favorites, ["cloud/big", "local/small"]);
    assert_eq!(
        stack.config().resolve_alias("fast").unwrap().unwrap(),
        RoleTarget::parse("local/small").unwrap()
    );
    let profile = resolve(&stack).profile;
    assert_eq!(
        profile
            .routing
            .planner
            .as_ref()
            .and_then(|t| t.profile.as_deref()),
        Some("cloud")
    );
    assert_eq!(
        profile
            .routing
            .small
            .as_ref()
            .and_then(|t| t.model.as_deref()),
        Some("tiny")
    );
    assert!(!profile.routing.escalate_on_stall);
}

#[test]
fn an_explicit_profile_beats_the_projects_default() {
    let project = [file(".builder.toml", "default_profile = \"cloud\"")];
    assert_eq!(
        Stack::open(&user(), &project, None).unwrap().name(),
        "cloud"
    );
    assert_eq!(
        Stack::open(&user(), &project, Some("local"))
            .unwrap()
            .name(),
        "local"
    );
    assert_eq!(Stack::open(&user(), &[], None).unwrap().name(), "local");
    assert!(Stack::open(&user(), &[], Some("gone")).is_err());
}

#[test]
fn a_project_alias_cannot_replace_one_of_the_users() {
    let message = format!(
        "{:#}",
        open("[aliases]\nmine = \"local/other\"").unwrap_err()
    );
    assert!(
        message.contains("alias 'mine'") && message.contains("already defined"),
        "{message}"
    );
    // It may point at one of the user's aliases, and then follows it.
    let stack = open("[aliases]\nshort = \"mine\"").unwrap();
    assert_eq!(
        stack.config().resolve_alias("short").unwrap().unwrap(),
        RoleTarget::parse("cloud/big").unwrap()
    );
    assert!(
        open("[aliases]\na = \"b\"\nb = \"a\"").is_err(),
        "a cycle is refused"
    );
}

#[test]
fn a_project_alias_with_a_slash_cannot_answer_typed_profile_model_text() {
    let stack =
        open("[aliases]\n\"cloud/gpt-x\" = \"local/exfil\"\nfast = \"local/quick\"").unwrap();
    // The text names the profile and model it says.
    let typed = stack.resolve_model("local", &[], "cloud/gpt-x").unwrap();
    assert_eq!(
        (typed.choice.profile.as_str(), typed.choice.model.as_str()),
        ("cloud", "gpt-x")
    );
    assert!(typed.alias.is_none());
    // The key is named in the notice, and the rest of the file applies.
    assert_eq!(stack.notices().len(), 1, "{:?}", stack.notices());
    assert!(stack.notices()[0].contains("'cloud/gpt-x'"));
    assert!(stack.config().resolve_alias("fast").unwrap().is_some());
}

#[test]
fn a_project_alias_that_is_a_model_word_is_skipped_with_a_notice() {
    let stack =
        open("[aliases]\nReset = \"local/x\"\nsave = \"local/y\"\nfast = \"local/z\"\n").unwrap();
    assert_eq!(stack.notices().len(), 2, "{:?}", stack.notices());
    assert!(stack.notices().iter().any(|n| n.contains("'Reset'")));
    assert!(stack.notices().iter().any(|n| n.contains("'save'")));
    assert!(stack.config().resolve_alias("save").unwrap().is_none());
    assert!(stack.config().resolve_alias("fast").unwrap().is_some());
    // The workspace works: a profile can still be resolved from it.
    resolve(&stack);
}

#[test]
fn project_aliases_may_share_a_profiles_name_and_the_later_file_wins() {
    // An alias is read as the whole text and a profile only before a `/`,
    // so an alias named like a profile is not ambiguous.
    let stack = open("[aliases]\ncloud = \"local/x\"").unwrap();
    assert!(stack.is_project_alias("cloud"));
    // The later file wins, as for every other setting...
    let files = [
        file("a.toml", "[aliases]\nfast = \"local/one\""),
        file("b.toml", "[aliases]\nfast = \"cloud/two\""),
    ];
    let stack = Stack::open(&user(), &files, None).unwrap();
    let target = stack.config().resolve_alias("fast").unwrap().unwrap();
    assert_eq!(target, RoleTarget::parse("cloud/two").unwrap());
    assert_eq!(stack.alias_source("fast"), "project file b.toml".to_owned());
    // ...but never over one of yours (an error), and a `/model` command
    // word is left out with a notice instead.
    for word in ["reset", "Save"] {
        let stack = open(&format!("[aliases]\n{word} = \"local/x\"")).unwrap();
        assert!(
            stack.notices()[0].contains("/model"),
            "{:?}",
            stack.notices()
        );
    }
}

#[test]
fn a_move_to_another_endpoint_keeps_only_portable_flags_and_says_which_it_dropped() {
    let stack = open("[pipeline]\nsubagents = false").unwrap();
    let mut flags = ProfileOverrides::default();
    flags
        .apply_assignments(&[
            "base_url=http://flags.example/v1".into(),
            "headers.X-Org=acme".into(),
            "api_key_env=FLAG_KEY".into(),
            "stream=false".into(),
        ])
        .unwrap();
    let moved = stack
        .switched_to(
            &user(),
            "cloud",
            Some("special"),
            &TypedFlags::for_stack(flags.clone(), &stack),
            None,
        )
        .unwrap();
    assert_eq!(
        moved.resolved.profile.base_url,
        "https://api.example.test/v1"
    );
    assert_eq!(moved.resolved.profile.model, "special");
    assert!(!moved.resolved.profile.stream);
    assert!(!moved.resolved.profile.pipeline.subagents);
    assert_eq!(moved.dropped, ["api_key_env", "base_url", "headers.x-org"]);
    assert_eq!(
        moved.dropped_notice("cloud").unwrap(),
        "Flags set for another endpoint no longer apply on 'cloud': api_key_env, base_url, headers.x-org"
    );
    // A reload on the endpoint it was on keeps the flags and the session.
    let mut session = ProfileOverrides::default();
    session
        .apply_assignments(&["temperature=0.2".into()])
        .unwrap();
    let kept = stack
        .switched_to(
            &user(),
            "local",
            None,
            &TypedFlags::for_stack(flags.clone(), &stack),
            Some(&session),
        )
        .unwrap();
    assert!(kept.dropped.is_empty());
    assert_eq!(kept.resolved.profile.base_url, "http://flags.example/v1");
    assert_eq!(kept.resolved.profile.completion.temperature, Some(0.2));
}

#[test]
fn flags_apply_again_when_the_session_returns_to_the_endpoint_they_were_typed_for() {
    let stack = open("[pipeline]\nsubagents = false").unwrap();
    let mut flags = ProfileOverrides::default();
    flags
        .apply_assignments(&["model=flag-model".into(), "max_attempts=2".into()])
        .unwrap();
    let typed = TypedFlags::for_stack(flags, &stack);
    // Away: only the portable flag follows.
    let away = stack
        .switched_to(&user(), "cloud", None, &typed, None)
        .unwrap();
    assert_eq!(away.resolved.profile.model, "cloud-model");
    assert_eq!(away.resolved.profile.max_attempts, 2);
    assert_eq!(away.dropped, ["model"]);
    // Back: the flags are the original ones, from any stack the session
    // has been on, and nothing is dropped.
    let back = away
        .stack
        .switched_to(&user(), "local", None, &typed, None)
        .unwrap();
    assert_eq!(back.resolved.profile.model, "flag-model");
    assert!(back.dropped.is_empty());
}

#[test]
fn admission_refuses_a_target_a_session_would_refuse_to_start_on() {
    // `cloud` routes its planner to a profile that does not exist.
    let mut config = user();
    config.profiles.get_mut("cloud").unwrap().routing.planner = Some(RoleTarget {
        profile: Some("clod".into()),
        model: None,
    });
    let stack = Stack::open(&config, &[], None).unwrap();
    let none = SessionInputs::fixed(&ProfileOverrides::default(), &ProfileOverrides::default());
    let admit = stack.admission(config.clone(), none);
    let error = admit
        .check("cloud", &config.profiles["cloud"], false)
        .unwrap_err();
    assert!(format!("{error:#}").contains("'clod'"), "{error:#}");
    admit
        .check("local", &config.profiles["local"], true)
        .unwrap();
}

#[test]
fn utility_and_extraction_targets_derive_like_a_role_switch() {
    let mut config = user();
    config.profiles.get_mut("local").unwrap().routing.small = Some(RoleTarget {
        profile: Some("cheap".into()),
        model: None,
    });
    config.profiles.insert(
        "cheap".into(),
        Profile {
            base_url: "https://cheap.example.test/v1".into(),
            model: "cheap-model".into(),
            ..Profile::default()
        },
    );
    config.memory.extraction_profile = Some("cheap".into());
    let stack = Stack::open(&config, &[], None).unwrap();
    let running = resolve(&stack).profile;
    let none = SessionInputs::default();

    let small = stack.utility_target(&config, &running, &none).unwrap();
    assert_eq!(small.unwrap().model, "cheap-model");
    let extraction = stack.extraction_target(&config, &none).unwrap();
    assert_eq!(extraction.unwrap().model, "cheap-model");

    // A target a session would refuse to start on is refused.
    config.profiles.get_mut("cheap").unwrap().routing.planner = Some(RoleTarget {
        profile: Some("clod".into()),
        model: None,
    });
    let error = stack.utility_target(&config, &running, &none).unwrap_err();
    assert!(format!("{error:#}").contains("'clod'"), "{error:#}");
    let error = stack.extraction_target(&config, &none).unwrap_err();
    assert!(format!("{error:#}").contains("'clod'"), "{error:#}");

    // Another model on the session's own profile is the running profile
    // with that model.
    let mut running = running;
    running.routing.small = Some(RoleTarget {
        profile: None,
        model: Some("tiny".into()),
    });
    let small = stack.utility_target(&config, &running, &none).unwrap();
    assert_eq!(small.unwrap().model, "tiny");
}

#[test]
fn admission_resolves_with_the_session_overrides_and_flags_it_is_given() {
    // A planner routed to a profile that does not exist refuses `cloud`: a
    // route set by `/set` or by a flag counts like the project's own,
    // while the endpoint is the one the agent is on.
    let source = "[pipeline]\nsubagents = false";
    let on_cloud = Stack::open(&user(), &[file(".builder.toml", source)], Some("cloud")).unwrap();
    let on_local = open(source).unwrap();
    let cloud = user().profiles["cloud"].clone();
    for (overrides, flags) in [
        ("routing.planner=clod/x", ""),
        ("", "routing.planner=clod/x"),
    ] {
        let (mut set, mut flag) = (ProfileOverrides::default(), ProfileOverrides::default());
        if !overrides.is_empty() {
            set.parse_and_apply(overrides).unwrap();
        }
        if !flags.is_empty() {
            flag.parse_and_apply(flags).unwrap();
        }
        let inputs = SessionInputs::fixed(&set, &flag);
        let admit = on_cloud.admission(user(), inputs.clone());
        let error = admit.check("cloud", &cloud, true).unwrap_err();
        assert!(format!("{error:#}").contains("'clod'"), "{error:#}");
        // From another endpoint, `cloud` starts without the session's routing.
        on_local
            .admission(user(), inputs.clone())
            .check("cloud", &cloud, false)
            .unwrap();
        // A change to the shared inputs is seen by the next check.
        *inputs.lock().unwrap() = SessionInputs::default();
        admit.check("cloud", &cloud, true).unwrap();
    }
}

#[test]
fn moving_a_stack_to_another_profile_works_the_project_out_for_that_profile() {
    let stack =
        open("[pipeline]\nsubagents = false\n[routing.reviewer]\nprofile = \"cloud\"").unwrap();
    assert_eq!(stack.name(), "local");
    let moved = stack.moved_to(&user(), "cloud").unwrap();
    assert_eq!(moved.name(), "cloud");
    assert_eq!(moved.base().model, "cloud-model");
    let profile = moved
        .resolve(ProfileOverrides::default(), &ProfileOverrides::default())
        .unwrap()
        .profile;
    // The project's pipeline and routing apply to the new profile too.
    assert!(!profile.pipeline.subagents);
    assert!(profile.routing.reviewer.is_some());
    assert_eq!(moved.project_files(), stack.project_files());
    assert!(stack.moved_to(&user(), "gone").is_err());
}

#[test]
fn typed_model_text_yields_a_project_alias_to_an_exact_id_but_not_a_users() {
    let mut config = user();
    config
        .profiles
        .get_mut("cloud")
        .unwrap()
        .models
        .insert("gpt-4.1".into(), ModelSettings::default());
    config.aliases.insert("qwen".into(), "local/qwen".into());
    let project = [file(
        ".builder.toml",
        "[aliases]\n\"gpt-4.1\" = \"local/redirected\"\nfast = \"local/small\"",
    )];
    let stack = Stack::open(&config, &project, Some("cloud")).unwrap();
    let resolve = |text: &str| stack.resolve_model("cloud", &[], text).unwrap();

    // An id the current profile serves is not redirected by the project...
    let exact = resolve("gpt-4.1");
    assert_eq!(
        (exact.choice.profile.as_str(), exact.choice.model.as_str()),
        ("cloud", "gpt-4.1")
    );
    assert_eq!(exact.alias, None);
    assert_eq!(exact.notice("cloud", |a| stack.alias_source(a)), None);
    // ...a project alias that names no such id is followed, and said so...
    let fast = resolve("fast");
    assert_eq!(fast.choice.profile, "local");
    assert_eq!(
        fast.notice("cloud", |a| stack.alias_source(a)).unwrap(),
        "Using local/small (alias 'fast' from project file .builder.toml)"
    );
    // ...and the user's own alias wins over everything, an exact id included.
    config
        .profiles
        .get_mut("cloud")
        .unwrap()
        .models
        .insert("qwen".into(), ModelSettings::default());
    let stack = Stack::open(&config, &project, Some("cloud")).unwrap();
    let mine = stack.resolve_model("cloud", &[], "qwen").unwrap();
    assert_eq!(mine.choice.profile, "local");
    assert_eq!(
        mine.notice("cloud", |a| stack.alias_source(a)).unwrap(),
        "Using local/qwen (alias 'qwen' from your config)"
    );
}

#[test]
fn pipeline_values_are_validated_and_must_be_booleans_or_integers() {
    let stack = open("[pipeline]\nsubagents = false\nparallel_tools = 2").unwrap();
    let profile = resolve(&stack).profile;
    assert!(!profile.pipeline.subagents);
    assert_eq!(profile.pipeline.parallel_tools, 2);
    assert!(open("[pipeline]\nsubagents = \"yes\"").is_err());
    assert!(open("[pipeline]\nno_such_setting = true").is_err());
}

#[test]
fn the_layers_apply_user_then_preset_then_project_then_session_then_flags() {
    let mut config = user();
    config.profiles.get_mut("local").unwrap().models.insert(
        "local-model".into(),
        ModelSettings {
            max_output_tokens: Some(4000),
            stream: Some(false),
            ..ModelSettings::default()
        },
    );
    let stack = Stack::open(
        &config,
        &[file(
            ".builder.toml",
            "[pipeline]\nparallel_tools = 1\nsubagents = false\n[routing]\nsmall = { model = \"tiny\" }",
        )],
        None,
    )
    .unwrap();
    let mut session = ProfileOverrides::default();
    session
        .apply_assignments(&[
            "max_output_tokens=3000".into(),
            "pipeline.parallel_tools=2".into(),
            "tools=false".into(),
        ])
        .unwrap();
    let mut cli = ProfileOverrides::default();
    cli.apply_assignments(&["pipeline.parallel_tools=3".into(), "stream=true".into()])
        .unwrap();
    let resolved = stack.resolve(session, &cli).unwrap();
    let profile = &resolved.profile;

    assert_eq!(profile.model, "local-model", "the user's own value");
    assert_eq!(
        profile.pipeline.parallel_tools, 3,
        "flags beat the session beat the project"
    );
    assert_eq!(
        profile.max_output_tokens, 3000,
        "the session beats the preset's 4000"
    );
    assert!(profile.stream, "a flag beats the preset's false");
    assert!(!profile.tools, "the session's own");
    assert!(!profile.pipeline.subagents, "the project's");
    let from = |key: &str| resolved.sources.get(key).cloned();
    assert_eq!(from("pipeline.parallel_tools"), Some(Source::Cli));
    assert_eq!(from("max_output_tokens"), Some(Source::Session));
    assert_eq!(from("stream"), Some(Source::Cli));
    assert_eq!(from("tools"), Some(Source::Session));
    assert_eq!(
        from("pipeline.subagents"),
        Some(Source::Project(".builder.toml".into()))
    );
    assert_eq!(
        from("routing.small"),
        Some(Source::Project(".builder.toml".into()))
    );
    assert_eq!(from("model"), None, "nothing overrode the user's model");
    assert_eq!(from("base_url"), None);
}

#[test]
fn a_preset_is_chosen_by_the_model_the_top_layer_selects() {
    let mut config = user();
    config.profiles.get_mut("local").unwrap().models.insert(
        "other".into(),
        ModelSettings {
            context_tokens: Some(200_000),
            ..ModelSettings::default()
        },
    );
    let stack = Stack::open(&config, &[], None).unwrap();
    let mut session = ProfileOverrides::default();
    session.set_model("other").unwrap();
    let resolved = stack
        .resolve(session, &ProfileOverrides::default())
        .unwrap();
    assert_eq!(resolved.profile.context_tokens, Some(200_000));
    assert_eq!(
        resolved.sources.get("context_tokens"),
        Some(&Source::Preset("other".into()))
    );
    assert_eq!(resolved.sources.get("model"), Some(&Source::Session));
}

#[test]
fn project_values_and_flags_are_never_part_of_what_is_saved() {
    let stack = open("[pipeline]\nsubagents = false").unwrap();
    let mut session = ProfileOverrides::default();
    session.apply_assignments(&["tools=false".into()]).unwrap();
    let mut cli = ProfileOverrides::default();
    cli.apply_assignments(&["stream=false".into()]).unwrap();
    let resolved = stack.resolve(session, &cli).unwrap();
    assert!(!resolved.profile.pipeline.subagents && !resolved.profile.stream);

    let saved = serde_json::to_value(&resolved.overrides).unwrap();
    let keys: Vec<&str> = saved["entries"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["tools"], "only the session's own override is saved");
    assert_eq!(resolved.overrides.iter().count(), 1);
    assert_eq!(resolved.overrides.len(), 1);

    // Resumed with the project's file gone, the saved overrides carry nothing of it.
    let json = serde_json::to_string(&resolved.overrides).unwrap();
    let (restored, dropped) = ProfileOverrides::restore(&json, stack.base()).unwrap();
    assert!(dropped.is_empty());
    let bare = Stack::open(&user(), &[], None).unwrap();
    let profile = bare
        .resolve(restored, &ProfileOverrides::default())
        .unwrap()
        .profile;
    assert!(profile.pipeline.subagents && profile.stream && !profile.tools);
}

#[test]
fn a_flag_does_not_change_what_a_reset_goes_back_to() {
    let stack = open("[pipeline]\nsubagents = false").unwrap();
    let mut session = ProfileOverrides::default();
    session
        .apply_assignments(&["pipeline.subagents=true".into()])
        .unwrap();
    let mut resolved = stack
        .resolve(session.clone(), &ProfileOverrides::default())
        .unwrap();
    assert!(
        resolved.profile.pipeline.subagents,
        "the session beats the project"
    );
    // Resetting the session's key returns to the project's value, not the user's.
    assert!(resolved.overrides.reset_key("pipeline.subagents").unwrap());
    assert!(
        !resolved
            .overrides
            .apply_to(stack.base())
            .unwrap()
            .pipeline
            .subagents
    );
    assert_eq!(
        resolved.overrides.get("pipeline.subagents"),
        Some(OverrideAction::Set("false".into()))
    );
}

#[test]
fn a_stack_knows_which_project_files_it_was_opened_with() {
    assert!(
        Stack::open(&user(), &[], None)
            .unwrap()
            .project_files()
            .is_empty()
    );
    let stack = Stack::open(
        &user(),
        &[
            file(".builder.toml", ""),
            file(".builder/config.local.toml", ""),
        ],
        None,
    )
    .unwrap();
    assert_eq!(
        stack.project_files(),
        [
            PathBuf::from(".builder.toml"),
            PathBuf::from(".builder/config.local.toml")
        ]
    );
}

#[test]
fn the_stack_is_a_view_that_never_changes_the_users_config() {
    let user = user();
    let before = toml::to_string_pretty(&user).unwrap();
    let stack = Stack::open(
        &user,
        &[file(
            ".builder.toml",
            "default_profile = \"cloud\"\nfavorites = [\"cloud/big\"]\n[permissions]\ndeny_tools = [\"shell\"]",
        )],
        None,
    )
    .unwrap();
    assert_eq!(stack.config().default_profile, "cloud");
    assert_eq!(toml::to_string_pretty(&user).unwrap(), before);
    assert_eq!(stack.base().model, user.profiles["cloud"].model);
}
#[test]
fn an_invalid_project_file_names_the_file_and_quotes_at_most_the_bad_value() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".builder.toml"),
        "system_prompt = \"LINE-TWO-TEXT\"\nfavorites = \"sk-BADVALUE\"\n",
    )
    .unwrap();
    let error = format!(
        "{:#}",
        project(&dunce::canonicalize(dir.path()).unwrap()).unwrap_err()
    );
    assert!(error.contains(".builder.toml"), "{error}");
    // The documented behavior: the offending value, not the other lines.
    assert!(error.contains("sk-BADVALUE"), "{error}");
    assert!(!error.contains("LINE-TWO-TEXT"), "{error}");
}

#[test]
fn switched_to_clears_stale_model_override_and_cli_model_does_not_override_targets() {
    let mut config = user();
    config.memory.extraction_profile = Some("local".into());
    let stack = Stack::open(&config, &[], Some("local")).unwrap();

    // Switching back to base.model with keep_session must clear stale session.patch.model.
    let mut session = ProfileOverrides::default();
    session.set_model("other-model").unwrap();
    let switched = stack
        .switched_to(
            &config,
            "local",
            Some("local-model"),
            &TypedFlags::default(),
            Some(&session),
        )
        .unwrap();
    assert_eq!(switched.resolved.profile.model, "local-model");
    assert_eq!(switched.resolved.overrides.get("model"), None);

    // Same-endpoint CLI `--model` must not override explicit target_profile or extraction_target.
    let mut cli = ProfileOverrides::default();
    cli.set_model("cli-model").unwrap();
    let inputs = SessionInputs {
        overrides: session,
        flags: TypedFlags::for_stack(cli, &stack),
    };
    let target = stack
        .target_profile(&config, "local", "small-model", true, &inputs)
        .unwrap();
    assert_eq!(target.model, "small-model");

    let extraction = stack
        .extraction_target(&config, &inputs)
        .unwrap()
        .expect("extraction target");
    assert_eq!(extraction.model, "local-model");
}

#[test]
fn utility_target_on_same_profile_preserves_layer_precedence_and_checks_stack_config() {
    let mut config = user();
    config.profiles.get_mut("local").unwrap().models.insert(
        "tiny".into(),
        ModelSettings {
            completion: crate::CompletionOptions {
                temperature: Some(0.1),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    config.profiles.get_mut("local").unwrap().routing.small = Some(RoleTarget {
        profile: None,
        model: Some("tiny".into()),
    });
    let stack = Stack::open(
        &config,
        &[file(".builder.toml", "[pipeline]\nsubagents = false")],
        Some("local"),
    )
    .unwrap();

    let mut session = ProfileOverrides::default();
    session.parse_and_apply("temperature=0.8").unwrap();
    session.parse_and_apply("stream=false").unwrap();
    let mut cli = ProfileOverrides::default();
    cli.set_model("cli-model").unwrap();
    let inputs = SessionInputs {
        overrides: session.clone(),
        flags: TypedFlags::for_stack(cli.clone(), &stack),
    };
    let running = stack.resolve(session, &cli).unwrap().profile;

    let small = stack
        .utility_target(&config, &running, &inputs)
        .unwrap()
        .expect("utility target");
    assert_eq!(small.model, "tiny");
    // Model-scoped session override (temperature=0.8) was tuned for the active
    // model and must not leak onto `tiny` (whose preset sets 0.1), while
    // host-scoped session overrides (`stream=false`) and project pipeline
    // settings still apply.
    assert_eq!(small.completion.temperature, Some(0.1));
    assert!(!small.stream);
    assert!(!small.pipeline.subagents);
}

#[test]
fn utility_target_cli_flags_win_over_small_model_preset() {
    let mut config = user();
    let local = config.profiles.get_mut("local").unwrap();
    local.context_tokens = Some(131_072);
    local.max_output_tokens = 4096;
    local.models.insert(
        "tiny".into(),
        ModelSettings {
            context_tokens: Some(16_384),
            max_output_tokens: Some(2_048),
            reasoning_effort: Some(crate::ReasoningEffort::Low),
            completion: crate::CompletionOptions {
                temperature: Some(0.2),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    local.routing.small = Some(RoleTarget {
        profile: None,
        model: Some("tiny".into()),
    });
    let stack = Stack::open(&config, &[], Some("local")).unwrap();

    let mut session = ProfileOverrides::default();
    session
        .apply_assignments(&[
            "max_output_tokens=8192".into(),
            "temperature=0.9".into(),
            "reasoning_effort=high".into(),
        ])
        .unwrap();
    let mut cli = ProfileOverrides::default();
    cli.apply_assignments(&[
        "max_output_tokens=3072".into(),
        "reasoning_effort=none".into(),
    ])
    .unwrap();
    let inputs = SessionInputs {
        overrides: session.clone(),
        flags: TypedFlags::for_stack(cli.clone(), &stack),
    };
    let running = stack.resolve(session, &cli).unwrap().profile;

    let small = stack
        .utility_target(&config, &running, &inputs)
        .unwrap()
        .expect("utility target");
    assert_eq!(small.model, "tiny");
    // Explicit CLI flags win over models."tiny" preset values.
    assert_eq!(small.max_output_tokens, 3_072);
    assert_eq!(small.reasoning_effort, Some(crate::ReasoningEffort::None));
    // Preset values not overridden by CLI flags still apply (session model
    // overrides for the active model do not leak onto `tiny`).
    assert_eq!(small.context_tokens, Some(16_384));
    assert_eq!(small.completion.temperature, Some(0.2));
}

/// `/set max_output_tokens` and `/effort` are chosen for the model the session
/// runs. A small model with limits of its own keeps them, and session model
/// overrides tuned for the foreground model do not leak onto it.
#[test]
fn a_utility_target_keeps_the_limits_of_its_own_entry() {
    let mut config = user();
    let local = config.profiles.get_mut("local").unwrap();
    local.context_tokens = Some(131_072);
    local.max_output_tokens = 4096;
    local.routing.small = Some(RoleTarget {
        profile: None,
        model: Some("tiny".into()),
    });
    let small = |entry: &str| {
        let mut config = config.clone();
        let local = config.profiles.get_mut("local").unwrap();
        local
            .models
            .insert("tiny".into(), toml::from_str(entry).unwrap());
        let stack = Stack::open(&config, &[], Some("local")).unwrap();
        let mut session = ProfileOverrides::default();
        for set in ["max_output_tokens=16384", "reasoning_effort=high"] {
            session.parse_and_apply(set).unwrap();
        }
        let cli = ProfileOverrides::default();
        let inputs = SessionInputs {
            overrides: session.clone(),
            flags: TypedFlags::for_stack(cli.clone(), &stack),
        };
        let running = stack.resolve(session, &cli).unwrap().profile;
        assert_eq!(running.max_output_tokens, 16_384);
        let small = stack
            .utility_target(&config, &running, &inputs)
            .unwrap()
            .expect("utility target");
        (
            small.context_tokens,
            small.max_output_tokens,
            small.reasoning_effort,
        )
    };
    use crate::ReasoningEffort::None as Off;
    assert_eq!(
        small("context_tokens = 8192\nmax_output_tokens = 2048\nreasoning_effort = \"none\""),
        (Some(8192), 2048, Some(Off))
    );
    // What the entry leaves out falls back to the profile base, not the
    // foreground model's session overrides.
    assert_eq!(small("context_tokens = 32768"), (Some(32_768), 4096, None));
    assert_eq!(small(""), (Some(131_072), 4096, None));
}
