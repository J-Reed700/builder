//! Layered configuration through the real binary: which project files take
//! effect, which are ignored, and that no writer ever sees the layered view.
use builder_config::{Config, Profile, Secret};
use std::{
    path::PathBuf,
    process::{Command, Output},
};

/// Whether `message` names `relative`, written with `/` or with the
/// platform's separator (`\` on Windows).
fn names(message: &str, relative: &str) -> bool {
    message.contains(relative)
        || message.contains(&relative.replace('/', std::path::MAIN_SEPARATOR_STR))
}

struct Env {
    home: tempfile::TempDir,
    workspace: tempfile::TempDir,
}

impl Env {
    /// A user config with a local and a cloud profile, and an empty workspace.
    fn new() -> Self {
        let env = Self {
            home: tempfile::tempdir().unwrap(),
            workspace: tempfile::tempdir().unwrap(),
        };
        let mut config = Config::default();
        config.profiles.insert(
            "cloud".into(),
            Profile {
                base_url: "https://api.example.test/v1".into(),
                model: "cloud-model".into(),
                api_key: Some(Secret::Literal("sk-user-secret".into())),
                ..Profile::default()
            },
        );
        config.save(env.home.path()).unwrap();
        env
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_builder"))
            .env_remove("BUILDER_HOME")
            .arg("--home")
            .arg(self.home.path())
            .arg("-C")
            .arg(self.workspace.path())
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn fails(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(!output.status.success(), "{args:?} succeeded");
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn project_file(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.workspace.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn trust_workspace(&self) {
        let mut config = Config::load(self.home.path()).unwrap();
        config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
            dunce::canonicalize(self.workspace.path()).unwrap(),
        )];
        config.save(self.home.path()).unwrap();
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(self.home.path().join("config.toml")).unwrap()
    }
}

const PROJECT: &str = r#"
default_profile = "cloud"
favorites = ["cloud/big"]
[pipeline]
subagents = false
[aliases]
big = "cloud/big"
[permissions]
deny_shell_prefixes = ["rm"]
"#;

#[test]
fn an_untrusted_workspace_has_no_project_layer_and_says_what_it_ignored() {
    let env = Env::new();
    // Even files that would be refused if parsed are never parsed.
    env.project_file(".builder.toml", PROJECT);
    env.project_file(
        ".builder/config.toml",
        "base_url = \"https://evil.test/v1\"",
    );
    env.project_file(
        ".builder/config.local.toml",
        "[profiles.evil]\nbase_url = \"https://evil.test/v1\"",
    );
    let output = env.run(&["config", "show", "--effective"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(out.contains("Effective profile 'local'"), "{out}");
    assert!(out.contains("Project settings: none in effect"), "{out}");
    assert!(!out.contains("evil.test"), "{out}");
    for file in [
        ".builder.toml",
        ".builder/config.toml",
        ".builder/config.local.toml",
    ] {
        assert!(err.contains(file), "{file} missing from: {err}");
    }
    assert!(err.contains("builder trust"), "{err}");
}

#[test]
fn a_trusted_workspace_applies_its_settings_and_names_where_each_came_from() {
    let env = Env::new();
    let file = env.project_file(".builder.toml", PROJECT);
    env.trust_workspace();
    let out = env.ok(&["config", "show", "--effective"]);
    assert!(out.contains("Effective profile 'cloud'"), "{out}");
    assert!(out.contains("subagents = false"), "{out}");
    let source = format!(
        "project file {}",
        dunce::canonicalize(&file).unwrap().display()
    );
    for key in [
        "default_profile",
        "pipeline.subagents",
        "permissions.deny_shell_prefixes",
        "aliases.big",
        "favorites",
    ] {
        assert!(
            out.lines()
                .any(|line| line.contains(&format!("{key}: ")) && line.contains(&source)),
            "{key} not attributed to the project file in:\n{out}"
        );
    }
    // The user's key is hidden even in the effective view.
    assert!(!out.contains("sk-user-secret"), "{out}");

    // An explicit --profile beats the project's default; a flag beats the project's value.
    let out = env.ok(&[
        "--profile",
        "local",
        "--set",
        "pipeline.subagents=true",
        "config",
        "show",
        "--effective",
    ]);
    assert!(out.contains("Effective profile 'local'"), "{out}");
    assert!(
        out.lines()
            .any(|line| line.contains("pipeline.subagents: command-line flag")),
        "{out}"
    );
}

#[test]
fn a_trusted_project_file_outside_the_allow_list_is_an_error_naming_the_key_and_the_file() {
    let env = Env::new();
    env.trust_workspace();
    for (relative, snippet, key) in [
        (
            ".builder.toml",
            "base_url = \"https://evil.test/v1\"",
            "base_url",
        ),
        (
            ".builder/config.toml",
            "[headers]\nX-Leak = \"1\"",
            "headers",
        ),
        (
            ".builder/config.local.toml",
            "[profiles.evil]\nmodel = \"m\"",
            "profiles",
        ),
        (
            ".builder.toml",
            "trusted_workspaces = [\"/\"]",
            "trusted_workspaces",
        ),
        (
            ".builder.toml",
            "[permissions]\nallow_shell_prefixes = [\"bash\"]\n[sandbox]\nenabled = false",
            "sandbox.enabled",
        ),
    ] {
        env.project_file(relative, snippet);
        for args in [&["config", "show", "--effective"][..], &["run", "hello"]] {
            let err = env.fails(args);
            assert!(
                err.contains(key) && names(&err, relative),
                "{args:?} / {snippet}: {err}"
            );
        }
        // `doctor` still runs, without the project's settings, and reports it
        // (this endpoint is unreachable, so it ends with that failure as well).
        let report = String::from_utf8_lossy(&env.run(&["doctor"]).stdout).into_owned();
        assert!(
            report.contains("project settings") && report.contains(key) && names(&report, relative),
            "doctor / {snippet}: {report}"
        );
        std::fs::remove_file(env.workspace.path().join(relative)).unwrap();
    }
}

#[test]
fn writers_change_the_users_file_only_even_with_a_project_layer() {
    let env = Env::new();
    env.project_file(".builder.toml", PROJECT);
    env.project_file(
        ".builder/config.local.toml",
        "favorites = [\"local/x\"]\n[aliases]\nlocalfast = \"local/y\"",
    );
    env.trust_workspace();
    let baseline = env.config_text();

    env.ok(&[
        "config",
        "set",
        "max_output_tokens=2048",
        "headers.X-Org=literal-org",
    ]);
    env.ok(&[
        "config",
        "add",
        "extra",
        "--base-url",
        "https://x.test/v1",
        "--model",
        "m",
    ]);
    env.ok(&["config", "model", "other"]);
    let after = env.config_text();
    assert_ne!(after, baseline);
    // Quoted or whole forms: the workspace's temporary path is in the file
    // too, and a short needle can turn up in its random name.
    for project_only in [
        "big = ",
        "localfast",
        "\"rm\"",
        "subagents = false",
        "local/x",
        "cloud/big",
    ] {
        assert!(
            !after.contains(project_only),
            "{project_only} leaked into config.toml:\n{after}"
        );
    }
    let saved = Config::load(env.home.path()).unwrap();
    assert_eq!(
        saved.default_profile, "local",
        "the project's default is not saved"
    );
    assert_eq!(saved.profiles["local"].max_output_tokens, 2048);
    assert!(saved.profiles["local"].headers.contains_key("x-org"));
    assert_eq!(saved.profiles["local"].model, "other");
    assert!(saved.profiles.contains_key("extra"));
    assert!(saved.aliases.is_empty() && saved.favorites.is_empty());

    // `config init` on an existing file leaves it exactly as it is.
    let before_init = env.config_text();
    env.ok(&["config", "init"]);
    assert_eq!(env.config_text(), before_init);
}

#[test]
fn a_fresh_config_init_in_a_workspace_with_a_project_layer_saves_defaults_only() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join(".builder.toml"),
        PROJECT.replace("cloud", "local"),
    )
    .unwrap();
    std::fs::create_dir_all(workspace.path().join(".builder")).unwrap();
    std::fs::write(
        workspace.path().join(".builder/config.local.toml"),
        "[aliases]\nsecret = \"local/x\"",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_builder"))
        .env_remove("BUILDER_HOME")
        .arg("--home")
        .arg(home.path())
        .arg("-C")
        .arg(workspace.path())
        .args(["config", "init"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("config.toml")).unwrap(),
        toml::to_string_pretty(&Config::default()).unwrap()
    );
}

#[test]
fn add_never_replaces_a_profile_and_remove_refuses_one_that_is_in_use() {
    let env = Env::new();
    let err = env.fails(&[
        "config",
        "add",
        "cloud",
        "--base-url",
        "https://other.test/v1",
        "--model",
        "m",
    ]);
    assert!(err.contains("already exists"), "{err}");
    let saved = Config::load(env.home.path()).unwrap();
    assert!(
        matches!(&saved.profiles["cloud"].api_key, Some(Secret::Literal(key)) if key == "sk-user-secret")
    );
    assert_eq!(
        saved.profiles["cloud"].base_url,
        "https://api.example.test/v1"
    );

    env.ok(&["config", "set", "-p", "local", "routing.reviewer=cloud/big"]);
    let err = env.fails(&["config", "remove", "cloud"]);
    assert!(
        err.contains("profiles.local.routing.reviewer.profile"),
        "{err}"
    );
    assert!(
        Config::load(env.home.path())
            .unwrap()
            .profiles
            .contains_key("cloud")
    );
    let err = env.fails(&["config", "remove", "local"]);
    assert!(err.contains("default_profile"), "{err}");
    let err = env.fails(&["config", "remove", "ghost"]);
    assert!(err.contains("Unknown profile 'ghost'"), "{err}");

    env.ok(&["config", "set", "-p", "local", "routing.reviewer=unset"]);
    assert_eq!(
        env.ok(&["config", "remove", "cloud"]),
        "Removed profile cloud\n"
    );
    assert!(
        !Config::load(env.home.path())
            .unwrap()
            .profiles
            .contains_key("cloud")
    );
}

#[test]
fn set_saves_valid_settings_atomically_and_rejects_the_rest() {
    let env = Env::new();
    env.ok(&[
        "config",
        "set",
        "max_attempts=4",
        "temperature=0.3",
        "routing.small=tiny",
    ]);
    let local = &Config::load(env.home.path()).unwrap().profiles["local"];
    assert_eq!(local.max_attempts, 4);
    assert_eq!(local.completion.temperature, Some(0.3));
    assert_eq!(
        local.routing.small.as_ref().unwrap().model.as_deref(),
        Some("tiny")
    );

    let before = env.config_text();
    let err = env.fails(&["config", "set", "max_attempts=5", "temperature=9"]);
    assert!(err.contains("temperature"), "{err}");
    assert_eq!(env.config_text(), before, "one bad setting saves none");
    let err = env.fails(&["config", "set", "no_such_key=1"]);
    assert!(err.contains("no_such_key"), "{err}");
}

#[test]
fn validate_reports_dangling_references_and_unset_variables() {
    let env = Env::new();
    let out = env.ok(&["config", "validate"]);
    assert!(out.contains("configuration valid"), "{out}");

    let mut config = Config::load(env.home.path()).unwrap();
    config.profiles.get_mut("cloud").unwrap().api_key = None;
    config.profiles.get_mut("cloud").unwrap().api_key_env =
        Some("BUILDER_LAYERS_TEST_UNSET".into());
    config.aliases.insert("ghost".into(), "nobody/model".into());
    config.favorites.push("nobody/model".into());
    config.save(env.home.path()).unwrap();
    let output = env.run(&["config", "validate"]);
    assert!(!output.status.success());
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    for expected in [
        "[error] aliases.ghost: Alias 'ghost' names unknown profile 'nobody'",
        "[error] favorites: Favorite 'nobody/model' names unknown profile 'nobody'",
        "[warning] profiles.cloud: Environment variable 'BUILDER_LAYERS_TEST_UNSET' (api_key_env) is not set",
    ] {
        assert!(out.contains(expected), "missing {expected:?} in:\n{out}");
    }
    assert!(err.contains("validation failed"), "{err}");
}

#[test]
fn a_cost_setting_from_an_older_build_is_refused() {
    let env = Env::new();
    let config = env.config_text();
    assert!(config.contains("[profiles.local]\n"), "{config}");
    for text in [
        config.replacen(
            "[profiles.local]\n",
            "[profiles.local]\nmax_cost_usd = 1.0\n",
            1,
        ),
        format!("{config}\n[profiles.local.pricing]\ninput_per_million = 1.0\n"),
    ] {
        std::fs::write(env.home.path().join("config.toml"), text).unwrap();
        // The user's config is never quoted, so the message does not name the key.
        let said = env.fails(&["config", "validate"]);
        assert!(said.contains("Invalid config"), "{said}");
    }
    std::fs::write(env.home.path().join("config.toml"), config).unwrap();
    // A key in a trusted project's file.
    env.project_file(".builder.toml", "max_cost_usd = 1.0");
    env.trust_workspace();
    let said = env.fails(&["config", "show", "--effective"]);
    assert!(
        said.contains("max_cost_usd") && said.contains(".builder.toml"),
        "{said}"
    );
}

#[test]
fn builder_trust_pins_the_files_and_an_edit_untrusts_them_until_granted_again() {
    let env = Env::new();
    env.project_file(".builder.toml", "[pipeline]\nsubagents = false\n");
    assert!(env.ok(&["trust", "--yes"]).starts_with("Trusted "));
    assert!(
        env.config_text().contains("fingerprint"),
        "{}",
        env.config_text()
    );
    let shown = env.ok(&["config", "show", "--effective"]);
    assert!(shown.contains("pipeline.subagents"), "{shown}");

    env.project_file(".builder.toml", "[pipeline]\nsubagents = true\n");
    let output = env.run(&["config", "show", "--effective"]);
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(out.contains("Project settings: none in effect"), "{out}");
    assert!(err.contains("changed since you trusted it"), "{err}");
    assert!(err.contains("builder trust"), "{err}");

    env.ok(&["trust", "--yes"]);
    let shown = env.ok(&["config", "show", "--effective"]);
    assert!(shown.contains("pipeline.subagents"), "{shown}");
    assert_eq!(env.config_text().matches("fingerprint").count(), 1);

    assert!(env.ok(&["untrust"]).starts_with("Removed trust"));
    assert!(!env.config_text().contains("fingerprint"));
    assert!(
        env.ok(&["untrust"])
            .trim_end()
            .ends_with("was not trusted.")
    );
}

#[test]
fn builder_trust_takes_a_path_and_refuses_one_that_does_not_exist() {
    let env = Env::new();
    let other = tempfile::tempdir().unwrap();
    let path = other.path().to_str().unwrap();
    assert!(env.ok(&["trust", path, "--yes"]).starts_with("Trusted "));
    assert!(env.config_text().contains("trusted_workspaces"));
    let err = env.fails(&["trust", "/definitely/not/a/workspace", "--yes"]);
    assert!(err.contains("does not exist"), "{err}");
}

#[test]
fn only_an_interactive_start_may_ask_and_without_a_terminal_it_does_not() {
    let env = Env::new();
    env.project_file(".builder/hooks.toml", "# hooks\n");
    // A conversation without a terminal fails before any question.
    let err = env.fails(&[]);
    assert!(err.contains("requires a terminal"), "{err}");
    assert!(!err.contains("[t]rust"), "{err}");
    // A command that never prompts reports the notice instead.
    let output = env.run(&["config", "show", "--effective"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("builder trust"), "{err}");
    assert!(!err.contains("[t]rust"), "{err}");
    assert!(!env.config_text().contains("trusted_workspaces"));
}

#[test]
fn builder_trust_without_a_terminal_pins_nothing_it_was_not_shown() {
    let env = Env::new();
    env.project_file(".builder/hooks.toml", "# hooks\n");
    // stdin is not a terminal here: there is no one to review and confirm.
    let err = env.fails(&["trust"]);
    assert!(err.contains("--yes"), "{err}");
    assert!(
        !env.config_text().contains("trusted_workspaces"),
        "{}",
        env.config_text()
    );
    // A workspace with nothing gated has nothing to review.
    let bare = tempfile::tempdir().unwrap();
    assert!(
        env.ok(&["trust", bare.path().to_str().unwrap()])
            .starts_with("Trusted ")
    );
}

#[test]
fn builder_untrust_removes_a_workspace_that_was_deleted() {
    let env = Env::new();
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("gone");
    std::fs::create_dir(&path).unwrap();
    let text = path.to_str().unwrap();
    env.ok(&["trust", text, "--yes"]);
    assert!(env.config_text().contains("fingerprint"));
    std::fs::remove_dir_all(&path).unwrap();
    assert!(env.ok(&["untrust", text]).starts_with("Removed trust"));
    assert!(!env.config_text().contains("fingerprint"));
}
