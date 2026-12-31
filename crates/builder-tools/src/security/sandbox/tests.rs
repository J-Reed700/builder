use super::*;
use crate::security::sandbox::egress::{DomainAllowlist, is_blocked_ip};
use base64::Engine;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn args_for(root: &Path, policy: &SandboxPolicy) -> Vec<String> {
    bwrap_args(root, policy, "echo hi")
        .unwrap()
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

fn text(path: &Path) -> String {
    canonical_mount_path(path).to_string_lossy().into_owned()
}

/// Where the mount `flag source dest` appears in `args`.
fn mount_at(args: &[String], flag: &str, source: &str, dest: &str) -> Option<usize> {
    args.windows(3)
        .position(|w| w[0] == flag && w[1] == source && w[2] == dest)
}

/// Where the `--tmpfs path` mount appears in `args`.
fn tmpfs_at(args: &[String], path: &Path) -> Option<usize> {
    let path = text(path);
    args.windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == path)
}

fn policy_with_home(home: &Path) -> SandboxPolicy {
    SandboxPolicy {
        home: Some(home.to_owned()),
        xdg_config_home: None,
        cargo_home: None,
        ..SandboxPolicy::strict()
    }
}

#[test]
fn protected_dirs_exist_before_a_sandboxed_command_can_create_them() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo.path().join(".git")).unwrap();
    create_protected_dirs(repo.path()).unwrap();
    assert!(repo.path().join(".buildog").is_dir());
    assert!(repo.path().join(".git/hooks").is_dir());
    let args = args_for(repo.path(), &SandboxPolicy::strict());
    for relative in [".buildog", ".git/hooks", ".git/info/attributes"] {
        let path = text(&repo.path().join(relative));
        assert!(
            mount_at(&args, "--ro-bind", &path, &path).is_some(),
            "{relative} must be bound read-only"
        );
    }

    // A linked worktree's `.git` is a file pointing outside the workspace.
    let linked = tempfile::tempdir().unwrap();
    std::fs::write(linked.path().join(".git"), "gitdir: /elsewhere\n").unwrap();
    create_protected_dirs(linked.path()).unwrap();
    assert!(linked.path().join(".git").is_file());
    assert!(linked.path().join(".buildog").is_dir());

    let plain = tempfile::tempdir().unwrap();
    create_protected_dirs(plain.path()).unwrap();
    assert!(!plain.path().join(".git").exists());
}

fn fake_module(git: &Path, name: &str) -> PathBuf {
    let module = name
        .split('/')
        .fold(git.join("modules"), |dir, part| dir.join(part));
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(module.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    module
}

#[test]
fn submodule_hooks_and_config_are_protected_too() {
    let repo = tempfile::tempdir().unwrap();
    let git = repo.path().join(".git");
    std::fs::create_dir(&git).unwrap();
    let lib = fake_module(&git, "lib");
    std::fs::write(lib.join("config"), "").unwrap();
    let deep = fake_module(&git, "vendor/deep");
    let inner = fake_module(&lib, "inner");
    std::fs::write(inner.join("config"), "").unwrap();
    std::fs::create_dir_all(git.join("modules/junk/hooks")).unwrap();

    create_protected_dirs(repo.path()).unwrap();
    for module in [&lib, &deep, &inner] {
        assert!(module.join("hooks").is_dir(), "{}", module.display());
    }

    let args = args_for(repo.path(), &SandboxPolicy::strict());
    for protected in [
        lib.join("hooks"),
        lib.join("config"),
        lib.join("info/attributes"),
        deep.join("hooks"),
        deep.join("config"),
        deep.join("info/attributes"),
        inner.join("hooks"),
        inner.join("config"),
        inner.join("info/attributes"),
    ] {
        let path = text(&protected);
        assert!(
            mount_at(&args, "--ro-bind", &path, &path).is_some(),
            "{path} must be bound read-only"
        );
    }
    let junk = text(&git.join("modules/junk/hooks"));
    assert!(!args.contains(&junk));
}

#[test]
fn the_submodule_walk_is_depth_bounded() {
    let repo = tempfile::tempdir().unwrap();
    let git = repo.path().join(".git");
    let mut name = String::from("a");
    for _ in 0..MAX_SUBMODULE_DEPTH {
        name.push_str("/a");
    }
    fake_module(&git, &name);
    fake_module(&git, "shallow");
    let found = submodule_git_dirs(&git);
    assert_eq!(found, vec![git.join("modules/shallow")]);
}

#[test]
fn bwrap_args_enforce_ro_root_rw_workspace_and_network_option() {
    let dir = tempfile::tempdir().unwrap();
    let strict = SandboxPolicy::strict();
    let args = args_for(dir.path(), &strict);
    assert!(args.windows(3).any(|w| w == ["--ro-bind", "/", "/"]));
    assert!(args.windows(2).any(|w| w == ["--tmpfs", "/tmp"]));
    assert!(args.contains(&"--unshare-net".to_owned()));
    let root = text(dir.path());
    assert!(mount_at(&args, "--bind", &root, &root).is_some());
    assert!(args.ends_with(&["--".into(), "sh".into(), "-c".into(), "echo hi".into()]));

    let mut net_ok = SandboxPolicy::strict();
    net_ok.allow_network = true;
    assert!(!args_for(dir.path(), &net_ok).contains(&"--unshare-net".to_owned()));

    // A domain list cannot be enforced here, so it does not open the network.
    let mut listed = SandboxPolicy::strict();
    listed.allowed_domains = vec!["allowed.example".into()];
    assert!(args_for(dir.path(), &listed).contains(&"--unshare-net".to_owned()));
}

#[test]
fn bwrap_args_isolate_processes_drop_capabilities_and_die_with_parent() {
    let dir = tempfile::tempdir().unwrap();
    let args = args_for(dir.path(), &SandboxPolicy::strict());
    for flag in [
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--die-with-parent",
    ] {
        assert!(args.contains(&flag.to_owned()), "missing {flag}");
    }
    assert!(args.windows(2).any(|w| w == ["--cap-drop", "ALL"]));
    let unshare_pid = args.iter().position(|a| a == "--unshare-pid").unwrap();
    let proc_mount = args.iter().position(|a| a == "--proc").unwrap();
    assert!(unshare_pid < proc_mount);
}

#[test]
fn bwrap_args_hide_credential_dirs_and_files_and_protect_workspace_paths() {
    let home = tempfile::tempdir().unwrap();
    for dir in [
        ".ssh",
        ".config/gh",
        ".config/hub",
        ".config/builder",
        ".azure",
        ".terraform.d",
    ] {
        std::fs::create_dir_all(home.path().join(dir)).unwrap();
    }
    for file in [".netrc", ".git-credentials", ".npmrc", ".pypirc"] {
        std::fs::write(home.path().join(file), "secret").unwrap();
    }
    std::fs::create_dir_all(home.path().join(".cargo")).unwrap();
    for file in [".cargo/credentials.toml", ".cargo/credentials"] {
        std::fs::write(home.path().join(file), "secret").unwrap();
    }
    let config_dir = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join(".buildog")).unwrap();
    std::fs::create_dir_all(workspace.path().join(".git/hooks")).unwrap();
    std::fs::write(workspace.path().join(".git/config"), "").unwrap();
    std::fs::write(workspace.path().join(".buildog.toml"), "").unwrap();

    let policy = policy_with_home(home.path()).with_config_dir(config_dir.path().to_owned());
    let args = args_for(workspace.path(), &policy);

    for dir in [
        ".ssh",
        ".config/gh",
        ".config/hub",
        ".config/builder",
        ".azure",
        ".terraform.d",
    ] {
        assert!(
            tmpfs_at(&args, &home.path().join(dir)).is_some(),
            "{dir} is not hidden"
        );
    }
    assert!(
        tmpfs_at(&args, config_dir.path()).is_some(),
        "the resolved config directory is not hidden"
    );
    for file in [
        ".netrc",
        ".git-credentials",
        ".npmrc",
        ".pypirc",
        ".cargo/credentials.toml",
        ".cargo/credentials",
    ] {
        let path = text(&home.path().join(file));
        assert!(
            mount_at(&args, "--ro-bind", "/dev/null", &path).is_some(),
            "{file} is not blanked"
        );
    }
    assert!(!args.contains(&text(&home.path().join(".aws"))));
    assert!(!args.contains(&text(&home.path().join(".kube"))));
    assert!(!args.contains(&text(&home.path().join(".config/buildog"))));

    let bind_at = mount_at(
        &args,
        "--bind",
        &text(workspace.path()),
        &text(workspace.path()),
    )
    .unwrap();
    for relative in [".buildog", ".buildog.toml", ".git/hooks", ".git/config"] {
        let path = text(&workspace.path().join(relative));
        let at = mount_at(&args, "--ro-bind", &path, &path)
            .unwrap_or_else(|| panic!("{relative} is not read-only"));
        assert!(at > bind_at, "{relative} must be bound after the workspace");
    }
}

#[test]
fn the_protected_list_follows_the_gated_files() {
    let protected = protected_relative_paths();
    for file in trust::gated_files() {
        let top = file.split('/').next().unwrap();
        assert!(protected.contains(&top), "{file} is not protected ({top})");
    }
    for git in trust::PROTECTED_GIT_PATHS {
        assert!(protected.contains(git));
    }
    let workspace = tempfile::tempdir().unwrap();
    create_protected_dirs(workspace.path()).unwrap();
    assert!(workspace.path().join(".buildog").is_dir());
    assert!(!workspace.path().join(".buildog.toml").exists());
    assert!(
        !protected_workspace_paths(workspace.path())
            .contains(&workspace.path().join(".buildog.toml"))
    );
}

fn assert_hiding_comes_last(args: &[String]) {
    let last_bind = args
        .windows(3)
        .enumerate()
        .filter(|(_, w)| {
            (w[0] == "--bind" || (w[0] == "--ro-bind" && w[1] != "/dev/null"))
                && w[1] != "/"
                && w[1] == w[2]
        })
        .map(|(at, _)| at)
        .max()
        .expect("the workspace is bound");
    let first_hide = args
        .windows(3)
        .position(|w| (w[0] == "--tmpfs" && w[1] != "/tmp") || w[..2] == ["--ro-bind", "/dev/null"])
        .expect("something is hidden");
    assert!(
        last_bind < first_hide,
        "hiding at {first_hide} must follow the last bind at {last_bind}: {args:?}"
    );
}

#[test]
fn credentials_stay_hidden_when_the_workspace_is_home_or_contains_it() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    std::fs::create_dir_all(home.path().join(".config/buildog")).unwrap();
    std::fs::write(home.path().join(".netrc"), "secret").unwrap();
    std::fs::create_dir_all(home.path().join(".git/hooks")).unwrap();
    let policy = policy_with_home(home.path()).with_config_dir(home.path().join(".config/buildog"));

    let args = args_for(home.path(), &policy);
    assert_hiding_comes_last(&args);
    assert!(tmpfs_at(&args, &home.path().join(".ssh")).is_some());
    assert!(tmpfs_at(&args, &home.path().join(".config/buildog")).is_some());
    assert!(
        mount_at(
            &args,
            "--ro-bind",
            "/dev/null",
            &text(&home.path().join(".netrc"))
        )
        .is_some()
    );

    let parent = home.path().parent().unwrap();
    let mut policy = policy;
    policy.extra_rw_binds.push(parent.to_owned());
    let args = args_for(parent, &policy);
    assert_hiding_comes_last(&args);
    assert!(tmpfs_at(&args, &home.path().join(".ssh")).is_some());
}

#[test]
fn a_workspace_inside_a_hidden_path_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let nested = home.path().join(".docker/project");
    std::fs::create_dir_all(&nested).unwrap();
    let config_dir = home.path().join("cfg");
    std::fs::create_dir_all(config_dir.join("work")).unwrap();
    let policy = policy_with_home(home.path()).with_config_dir(config_dir.clone());
    let tmp = tempfile::tempdir().unwrap();

    for workspace in [
        home.path().join(".docker"),
        nested,
        config_dir.clone(),
        config_dir.join("work"),
    ] {
        let error = bwrap_args(&workspace, &policy, "true").unwrap_err();
        assert!(
            error.to_string().contains("Refusing to run the command"),
            "{error:#}"
        );
        let sbpl_err = seatbelt_profile(&workspace, &policy, tmp.path(), None).unwrap_err();
        assert!(
            sbpl_err.to_string().contains("Refusing to run the command"),
            "{sbpl_err:#}"
        );
        assert!(
            wrap_shell_command(&workspace, "true", &policy).is_err(),
            "{}",
            workspace.display()
        );
    }
    let sibling = home.path().join("project");
    std::fs::create_dir_all(&sibling).unwrap();
    bwrap_args(&sibling, &policy, "true").unwrap();
    seatbelt_profile(&sibling, &policy, tmp.path(), None).unwrap();
}

#[test]
fn sandbox_setting_is_parsed_strictly() {
    let mode = |value: Option<&str>| SandboxMode::resolve(value, None);
    for enabled in ["1", "true", "YES", " On ", "TRUE"] {
        assert_eq!(mode(Some(enabled)), SandboxMode::Enabled);
    }
    for disabled in ["0", "false", "No", "OFF", "", "  "] {
        assert_eq!(mode(Some(disabled)), SandboxMode::Disabled);
    }
    assert_eq!(mode(None), SandboxMode::Disabled);
    for other in ["bwrap", "enabled", "strict", "ture"] {
        assert_eq!(
            mode(Some(other)),
            SandboxMode::Unrecognized(other.to_owned())
        );
    }
}

#[test]
fn a_sandbox_asked_for_under_the_old_name_stays_on() {
    let ask = |set: &[(&str, &str)]| {
        renamed_env("SANDBOX", |name| {
            set.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        })
    };
    assert_eq!(ask(&[]), None);
    assert_eq!(ask(&[("BUILDER_SANDBOX", "1")]).as_deref(), Some("1"));
    assert_eq!(
        ask(&[("BUILDER_SANDBOX", "1"), ("BUILDOG_SANDBOX", " ")]).as_deref(),
        Some("1")
    );
    assert_eq!(
        ask(&[("BUILDER_SANDBOX", "1"), ("BUILDOG_SANDBOX", "0")]).as_deref(),
        Some("0")
    );
}

#[test]
fn a_set_variable_decides_and_otherwise_the_config_does() {
    let config = |enabled, allow_network| SandboxConfig {
        enabled,
        allow_network,
        ..Default::default()
    };
    let policy = |config: &SandboxConfig, sandbox, network| {
        let policy = SandboxPolicy::resolve(config, sandbox, network);
        (policy.mode, policy.allow_network)
    };
    let (enabled, disabled) = (SandboxMode::Enabled, SandboxMode::Disabled);

    assert_eq!(
        policy(&config(None, None), None, None),
        (disabled.clone(), false)
    );
    assert_eq!(
        policy(&config(Some(true), Some(true)), None, None),
        (enabled.clone(), true)
    );
    assert_eq!(
        policy(&config(Some(false), Some(false)), None, None),
        (disabled.clone(), false)
    );
    assert_eq!(
        policy(&config(Some(true), Some(true)), Some("  "), Some("")),
        (enabled.clone(), true)
    );
    assert_eq!(
        policy(&config(Some(false), Some(false)), Some("1"), Some("yes")),
        (enabled.clone(), true)
    );
    for off in ["0", "false", "no", "off"] {
        assert_eq!(
            policy(&config(Some(true), Some(true)), Some(off), Some(off)),
            (disabled.clone(), false),
            "{off}"
        );
    }
    assert_eq!(
        policy(&config(Some(true), None), Some("bwrap"), Some("bwrap")),
        (SandboxMode::Unrecognized("bwrap".into()), false)
    );
}

#[test]
fn config_extra_binds_and_allowed_domains_flow_into_policy() {
    let cfg = SandboxConfig {
        enabled: Some(true),
        allow_network: Some(false),
        extra_ro_binds: vec!["/opt/tools".into()],
        extra_rw_binds: vec!["/var/cache/build".into()],
        allowed_domains: vec!["api.github.com".into(), "*.crates.io".into()],
    };
    let policy = SandboxPolicy::resolve(&cfg, None, None);
    assert_eq!(policy.mode, SandboxMode::Enabled);
    assert!(!policy.allow_network);
    assert!(policy.uses_egress_proxy());
    assert_eq!(policy.extra_ro_binds, vec![PathBuf::from("/opt/tools")]);
    assert_eq!(
        policy.extra_rw_binds,
        vec![PathBuf::from("/var/cache/build")]
    );
    assert_eq!(
        policy.allowed_domains,
        vec!["api.github.com".to_owned(), "*.crates.io".to_owned()]
    );
}

#[test]
fn unavailable_or_missing_backend_fails_closed() {
    struct UnavailableBackend;
    impl SandboxBackend for UnavailableBackend {
        fn name(&self) -> &'static str {
            "mock"
        }
        fn is_available(&self) -> bool {
            false
        }
        fn prepare_command(
            &self,
            _: &Path,
            _: &SandboxPolicy,
            _: &SandboxCommandSpec<'_>,
            _: Option<&Path>,
            _: Option<&EgressProxyEndpoint>,
        ) -> Result<tokio::process::Command> {
            unreachable!()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let spec = SandboxCommandSpec::Shell("echo hi");
    let err_none = prepare_with_backend(
        None,
        dir.path(),
        &SandboxPolicy::strict(),
        &spec,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err_none
            .to_string()
            .contains("Refusing to run the command unsandboxed"),
        "{err_none:#}"
    );
    let err_unavail = prepare_with_backend(
        Some(&UnavailableBackend),
        dir.path(),
        &SandboxPolicy::strict(),
        &spec,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err_unavail
            .to_string()
            .contains("Refusing to run the command unsandboxed"),
        "{err_unavail:#}"
    );
}

#[test]
fn an_unrecognized_sandbox_setting_refuses_shell_commands_and_names_the_value() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy {
        mode: SandboxMode::resolve(Some("strict"), None),
        ..SandboxPolicy::default()
    };
    let error = wrap_shell_command(dir.path(), "echo hi", &policy)
        .map(|_| ())
        .unwrap_err();
    assert!(error.to_string().contains("\"strict\""), "{error:#}");
}

#[test]
fn disabled_policy_falls_back_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let (_cmd, sandboxed) =
        wrap_shell_command(dir.path(), "echo hi", &SandboxPolicy::default()).unwrap();
    assert!(!sandboxed);
}

#[cfg(unix)]
#[test]
fn create_protected_dirs_refuses_symlinks_at_protected_paths() {
    let outside = tempfile::tempdir().unwrap();
    let target_dir = outside.path().join("outside_dir");
    std::fs::create_dir(&target_dir).unwrap();
    let target_file = outside.path().join("outside_file");
    std::fs::write(&target_file, "").unwrap();

    let ws = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(&target_dir, ws.path().join(".buildog")).unwrap();
    let err = create_protected_dirs(ws.path()).unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err:#}");

    let ws2 = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(&target_dir, ws2.path().join(".git")).unwrap();
    let err = create_protected_dirs(ws2.path()).unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err:#}");

    let ws3 = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws3.path().join(".git/info")).unwrap();
    std::os::unix::fs::symlink(&target_file, ws3.path().join(".git/info/attributes")).unwrap();
    let err = create_protected_dirs(ws3.path()).unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err:#}");

    let ws4 = tempfile::tempdir().unwrap();
    let git4 = ws4.path().join(".git");
    std::fs::create_dir(&git4).unwrap();
    let sub = fake_module(&git4, "sub");
    std::os::unix::fs::symlink(&target_dir, sub.join("hooks")).unwrap();
    let err = create_protected_dirs(ws4.path()).unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err:#}");

    let ws5 = tempfile::tempdir().unwrap();
    let git5 = ws5.path().join(".git");
    std::fs::create_dir(&git5).unwrap();
    let outside_sub = outside.path().join("outside_modules/escaped");
    std::fs::create_dir_all(&outside_sub).unwrap();
    std::fs::write(outside_sub.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::os::unix::fs::symlink(outside.path().join("outside_modules"), git5.join("modules"))
        .unwrap();
    assert!(submodule_git_dirs(&git5).is_empty());
    create_protected_dirs(ws5.path()).unwrap();
    assert!(!outside_sub.join("hooks").exists() && !outside_sub.join("config").exists());
}

#[test]
fn create_protected_dirs_handles_concurrent_creation_cleanly() {
    let ws = tempfile::tempdir().unwrap();
    let git = ws.path().join(".git");
    std::fs::create_dir(&git).unwrap();
    let _sub = fake_module(&git, "sub");

    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..8 {
            let root = ws.path().to_path_buf();
            handles.push(scope.spawn(move || create_protected_dirs(&root)));
        }
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
    });

    assert!(ws.path().join(".buildog").is_dir());
    assert!(git.join("hooks").is_dir());
    assert!(git.join("config").is_file());
    assert!(git.join("info/attributes").is_file());
    assert!(git.join("modules/sub/hooks").is_dir());
    assert!(git.join("modules/sub/config").is_file());
    assert!(git.join("modules/sub/info/attributes").is_file());
}

#[test]
fn custom_xdg_config_home_and_cargo_home_credentials_are_hidden() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let cargo = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();

    std::fs::create_dir_all(xdg.path().join("gcloud")).unwrap();
    std::fs::create_dir_all(xdg.path().join("gh")).unwrap();
    std::fs::write(xdg.path().join("hub"), "oauth_token: secret").unwrap();
    std::fs::write(cargo.path().join("credentials.toml"), "token = \"x\"").unwrap();
    std::fs::write(cargo.path().join("credentials"), "token = \"y\"").unwrap();

    let policy = SandboxPolicy {
        xdg_config_home: Some(xdg.path().to_owned()),
        cargo_home: Some(cargo.path().to_owned()),
        ..policy_with_home(home.path())
    };
    let args = args_for(ws.path(), &policy);
    assert!(tmpfs_at(&args, &xdg.path().join("gcloud")).is_some());
    assert!(tmpfs_at(&args, &xdg.path().join("gh")).is_some());
    assert!(
        mount_at(
            &args,
            "--ro-bind",
            "/dev/null",
            &text(&xdg.path().join("hub"))
        )
        .is_some()
    );
    assert!(
        mount_at(
            &args,
            "--ro-bind",
            "/dev/null",
            &text(&cargo.path().join("credentials.toml"))
        )
        .is_some()
    );
    assert!(
        mount_at(
            &args,
            "--ro-bind",
            "/dev/null",
            &text(&cargo.path().join("credentials"))
        )
        .is_some()
    );
}

#[cfg(unix)]
#[test]
fn bwrap_args_canonicalizes_symlinked_workspace_and_program_args_work() {
    let base = tempfile::tempdir().unwrap();
    let real_ws = base.path().join("real_ws");
    std::fs::create_dir(&real_ws).unwrap();
    let link_ws = base.path().join("link_ws");
    std::os::unix::fs::symlink(&real_ws, &link_ws).unwrap();

    let args = bwrap_program_args(
        &link_ws,
        &SandboxPolicy {
            home: None,
            xdg_config_home: None,
            cargo_home: None,
            ..SandboxPolicy::strict()
        },
        "rust-analyzer",
        &["--stdio".into()],
    )
    .unwrap()
    .into_iter()
    .map(|a| a.to_string_lossy().into_owned())
    .collect::<Vec<_>>();
    let canonical_ws = text(&real_ws);
    assert!(mount_at(&args, "--bind", &canonical_ws, &canonical_ws).is_some());
    assert!(args.ends_with(&["--".into(), "rust-analyzer".into(), "--stdio".into()]));
}

// ---------------------------------------------------------------------------
// macOS Seatbelt SBPL generation unit tests (run on every OS where they can)
// ---------------------------------------------------------------------------

/// Compares whole paths, which a profile escapes on Windows.
#[cfg(unix)]
#[test]
fn seatbelt_profile_is_fail_closed_and_orders_denies_after_allows() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let extra_rw = tempfile::tempdir().unwrap();
    let config_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();

    let mut policy = policy_with_home(home.path()).with_config_dir(config_dir.path().to_owned());
    policy.extra_rw_binds.push(extra_rw.path().to_owned());

    let profile = seatbelt_profile(ws.path(), &policy, tmp.path(), None).unwrap();
    assert!(profile.starts_with("(version 1)\n(deny default)\n"));
    assert!(profile.contains("(deny network*)"));
    assert!(!profile.contains("(allow network*)"));

    let ws_allow = format!("(allow file-write* (subpath \"{}\"))", text(ws.path()));
    let tmp_allow = format!("(allow file-write* (subpath \"{}\"))", text(tmp.path()));
    let rw_allow = format!(
        "(allow file-write* (subpath \"{}\"))",
        text(extra_rw.path())
    );
    let builder_deny = format!(
        "(deny file-write* (subpath \"{}\"))",
        text(&ws.path().join(".buildog"))
    );
    let hooks_deny = format!(
        "(deny file-write* (subpath \"{}\"))",
        text(&ws.path().join(".git/hooks"))
    );
    let ssh_deny = format!(
        "(deny file-read* file-write* (subpath \"{}\"))",
        canonicalize_existing_prefix(&home.path().join(".ssh")).display()
    );
    let keychain_deny = format!(
        "(deny file-read* file-write* (subpath \"{}\"))",
        canonicalize_existing_prefix(&home.path().join("Library/Keychains")).display()
    );
    let cfg_deny = format!(
        "(deny file-read* file-write* (subpath \"{}\"))",
        text(config_dir.path())
    );

    let ws_pos = profile.find(&ws_allow).expect("workspace write allow");
    assert!(profile.contains(&tmp_allow), "temp dir write allow");
    assert!(profile.contains(&rw_allow), "extra_rw_binds write allow");
    let builder_pos = profile.find(&builder_deny).expect(".buildog write deny");
    let hooks_pos = profile.find(&hooks_deny).expect(".git/hooks write deny");
    let ssh_pos = profile.find(&ssh_deny).expect(".ssh read/write deny");
    assert!(profile.contains(&keychain_deny), "Keychains deny");
    assert!(profile.contains(&cfg_deny), "config dir deny");

    assert!(
        builder_pos > ws_pos,
        ".buildog deny must follow workspace allow"
    );
    assert!(
        hooks_pos > ws_pos,
        ".git/hooks deny must follow workspace allow"
    );
    assert!(
        ssh_pos > ws_pos,
        "credential deny must follow workspace allow"
    );

    // Egress proxy port mode restricts network strictly to localhost:<port>.
    let proxy_profile = seatbelt_profile(ws.path(), &policy, tmp.path(), Some(45678)).unwrap();
    assert!(proxy_profile.contains("(deny network*)"));
    assert!(proxy_profile.contains("(allow network-outbound (remote ip \"localhost:45678\"))"));
    assert!(!proxy_profile.contains("(allow network*)"));

    // Unrestricted network mode allows network*.
    let mut net_policy = policy;
    net_policy.allow_network = true;
    let net_profile = seatbelt_profile(ws.path(), &net_policy, tmp.path(), None).unwrap();
    assert!(net_profile.contains("(allow network*)"));
}

#[test]
fn seatbelt_profile_rejects_paths_with_newlines_and_escapes_quotes() {
    let ws = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut bad_policy = SandboxPolicy {
        home: None,
        xdg_config_home: None,
        cargo_home: None,
        ..SandboxPolicy::strict()
    };
    bad_policy
        .extra_rw_binds
        .push(PathBuf::from("/tmp/evil\n(allow network*)"));
    let err = seatbelt_profile(ws.path(), &bad_policy, tmp.path(), None).unwrap_err();
    assert!(err.to_string().contains("control characters"), "{err:#}");
}

// ---------------------------------------------------------------------------
// Egress proxy unit & local TCP integration tests
// ---------------------------------------------------------------------------

#[test]
fn egress_domain_allowlist_and_ssrf_ip_filter_are_strict() {
    let allowlist =
        DomainAllowlist::parse(&["api.github.com".into(), "*.crates.io".into()]).unwrap();
    assert!(allowlist.is_allowed("api.github.com"));
    assert!(allowlist.is_allowed("API.GITHUB.COM."));
    assert!(allowlist.is_allowed("index.crates.io"));
    assert!(allowlist.is_allowed("a.b.crates.io"));
    assert!(!allowlist.is_allowed("crates.io"));
    assert!(!allowlist.is_allowed("evil-crates.io"));
    assert!(!allowlist.is_allowed("github.com"));
    assert!(!allowlist.is_allowed("127.0.0.1"));

    for blocked in [
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
        IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V6("fc00::1".parse().unwrap()),
        IpAddr::V6("fe80::1".parse().unwrap()),
        IpAddr::V6("2002:c000:0204::1".parse().unwrap()),
        IpAddr::V6("2001:0000:4136:e378:8000:63bf:3fff:fdd2".parse().unwrap()),
        IpAddr::V6("::ffff:0:127.0.0.1".parse().unwrap()),
        IpAddr::V6("::ffff:0:169.254.169.254".parse().unwrap()),
        IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        IpAddr::V6("::ffff:169.254.169.254".parse().unwrap()),
    ] {
        assert!(is_blocked_ip(blocked), "{blocked} must be blocked");
    }

    for public in [
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        IpAddr::V4(Ipv4Addr::new(140, 82, 121, 3)),
        IpAddr::V6("2606:4700:4700::1111".parse().unwrap()),
    ] {
        assert!(!is_blocked_ip(public), "{public} should be allowed");
    }
}

async fn send_proxy_raw(addr: SocketAddr, request: impl AsRef<[u8]>) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_ref()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

fn basic_auth(token: &str) -> String {
    let creds = base64::engine::general_purpose::STANDARD.encode(format!("builder:{token}"));
    format!("Proxy-Authorization: Basic {creds}\r\n")
}

#[tokio::test]
async fn egress_proxy_enforces_auth_domain_allowlist_and_ssrf_checks() {
    // Resolver that returns a private metadata IP even for an allowlisted domain.
    let ssrf_resolver = Arc::new(|_host: &str, port: u16| {
        Ok(vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            port,
        )])
    });
    let proxy = EgressProxy::start_for_test(&["allowed.example".into()], ssrf_resolver, false)
        .await
        .unwrap();
    let addr = proxy.endpoint().addr;
    let auth = basic_auth(proxy.endpoint().token());

    // 1. Missing auth -> 407.
    let resp = send_proxy_raw(
        addr,
        "CONNECT allowed.example:443 HTTP/1.1\r\nHost: allowed.example:443\r\n\r\n",
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 407"), "{resp}");

    // 2. Wrong auth token -> 407.
    let wrong_auth = basic_auth("wrong-token");
    let resp = send_proxy_raw(
        addr,
        &format!(
            "CONNECT allowed.example:443 HTTP/1.1\r\nHost: allowed.example:443\r\n{wrong_auth}\r\n"
        ),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 407"), "{resp}");

    // 3. Disallowed domain -> 403.
    let resp = send_proxy_raw(
        addr,
        &format!("CONNECT blocked.example:443 HTTP/1.1\r\nHost: blocked.example:443\r\n{auth}\r\n"),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");

    // 4. Allowed domain resolving to metadata IP -> 403 (anti-SSRF!).
    let resp = send_proxy_raw(
        addr,
        &format!("CONNECT allowed.example:443 HTTP/1.1\r\nHost: allowed.example:443\r\n{auth}\r\n"),
    )
    .await;
    assert!(
        resp.starts_with("HTTP/1.1 403") && resp.contains("SSRF"),
        "{resp}"
    );

    // 5. Bare LF header smuggling attempt -> 400 Bad Request.
    let resp = send_proxy_raw(
        addr,
        &format!(
            "GET http://allowed.example/ HTTP/1.1\r\nHost: allowed.example\r\nX-Injected: a\nX-Smuggled: b\r\n{auth}\r\n"
        ),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
}

#[tokio::test]
async fn egress_proxy_tunnels_connect_and_forwards_http_without_leaking_proxy_token() {
    // Local mock upstream HTTP server that echoes back whether it saw Proxy-Authorization.
    let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = upstream.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let leaked = req.to_ascii_lowercase().contains("proxy-authorization");
            let head = req.replace("\r\n", "|");
            let body = format!("ok leaked={leaked} |{head}");
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let resolver = Arc::new(move |_host: &str, _port: u16| Ok(vec![upstream_addr]));
    let proxy = EgressProxy::start_for_test(&["*.example.test".into()], resolver, true)
        .await
        .unwrap();
    let addr = proxy.endpoint().addr;
    let auth = basic_auth(proxy.endpoint().token());

    // 1. Plain HTTP forward proxy strips Proxy-Authorization before hitting upstream,
    //    names the host it checked, and does not let the connection be used again.
    let forward_resp = send_proxy_raw(
        addr,
        &format!(
            "GET http://api.example.test/hello?x=1 HTTP/1.1\r\nHost: blocked.example\r\n{auth}Connection: keep-alive\r\nAccept: */*\r\n\r\n"
        ),
    )
    .await;
    assert!(
        forward_resp.contains("200 OK") && forward_resp.contains("ok leaked=false"),
        "{forward_resp}"
    );
    assert!(
        forward_resp.contains(
            "|GET /hello?x=1 HTTP/1.1|Host: api.example.test|Connection: close|Accept: */*||"
        ),
        "{forward_resp}"
    );

    // 2. HTTPS CONNECT tunnel relays bidirectional bytes once authenticated.
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let connect_req = format!(
        "CONNECT api.example.test:443 HTTP/1.1\r\nHost: api.example.test:443\r\n{auth}\r\n"
    );
    stream.write_all(connect_req.as_bytes()).await.unwrap();
    let mut hdr = vec![0u8; 256];
    let n = stream.read(&mut hdr).await.unwrap();
    let established = String::from_utf8_lossy(&hdr[..n]);
    assert!(established.starts_with("HTTP/1.1 200"), "{established}");
    stream
        .write_all(b"GET /tunneled HTTP/1.1\r\nHost: api.example.test\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut body = Vec::new();
    stream.read_to_end(&mut body).await.unwrap();
    let tunneled = String::from_utf8_lossy(&body);
    assert!(
        tunneled.contains("200 OK") && tunneled.contains("ok leaked=false"),
        "{tunneled}"
    );

    upstream_task.await.unwrap();
}

#[tokio::test]
async fn egress_proxy_says_why_it_refuses_a_request() {
    // A port nothing listens on.
    let closed = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    let resolver = Arc::new(move |host: &str, port: u16| match host {
        "nowhere.example.test" => Ok(vec![]),
        "private.example.test" => Ok(vec![SocketAddr::new(
            Ipv4Addr::new(10, 0, 0, 1).into(),
            port,
        )]),
        _ => Ok(vec![closed_addr]),
    });
    let allowed = ["*.example.test".to_owned()];
    let proxy = EgressProxy::start_for_test(&allowed, resolver, true)
        .await
        .unwrap();
    let addr = proxy.endpoint().addr;
    let token = proxy.endpoint().token();
    let auth = basic_auth(token);
    for (line, headers, status, says) in [
        ("nonsense", "", 400, "Malformed request line"),
        (
            "GET http://a.example.test/ HTTP/2.0",
            "",
            505,
            "Only HTTP/1.x",
        ),
        (
            "GET http://a.example.test/ HTTP/1.1",
            "no colon\r\n",
            400,
            "Malformed header line",
        ),
        (
            "GET http://a.example.test/ HTTP/1.1",
            "b@d: x\r\n",
            400,
            "Invalid header name",
        ),
        (
            "GET http://a.example.test/\n HTTP/1.1",
            "",
            400,
            "forbidden control characters",
        ),
        (
            "CONNECT a.example.test HTTP/1.1",
            "",
            400,
            "Invalid CONNECT authority",
        ),
        (
            "CONNECT a.example.test:0 HTTP/1.1",
            "",
            400,
            "Invalid CONNECT authority",
        ),
        (
            "CONNECT me@a.example.test:443 HTTP/1.1",
            "",
            400,
            "Invalid CONNECT authority",
        ),
        (
            "CONNECT 127.0.0.1:443 HTTP/1.1",
            "",
            403,
            "sandbox.allowed_domains",
        ),
        (
            "CONNECT nowhere.example.test:443 HTTP/1.1",
            "",
            403,
            "no addresses",
        ),
        (
            "CONNECT a.example.test:443 HTTP/1.1",
            "",
            502,
            "Upstream connect failed",
        ),
        ("GET /relative HTTP/1.1", "", 400, "absolute http:// URL"),
        (
            "GET https://a.example.test/ HTTP/1.1",
            "",
            403,
            "use CONNECT for HTTPS",
        ),
        (
            "GET http://blocked.example/ HTTP/1.1",
            "",
            403,
            "sandbox.allowed_domains",
        ),
        ("GET http://private.example.test/ HTTP/1.1", "", 403, "SSRF"),
        (
            "GET http://a.example.test/ HTTP/1.1",
            "",
            502,
            "Upstream connect failed",
        ),
    ] {
        let answer = send_proxy_raw(addr, format!("{line}\r\n{auth}{headers}\r\n")).await;
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status} ")),
            "{line}: {answer}"
        );
        assert!(answer.contains(says), "{line}: {answer}");
    }
    let answer = send_proxy_raw(
        addr,
        b"GET http://a.example.test/ HTTP/1.1\r\nX: \xff\r\n\r\n",
    )
    .await;
    assert!(answer.contains("Invalid UTF-8"), "{answer}");

    // Credentials in any other form are no credentials.
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    for credentials in [
        format!("Bearer {token}"),
        "Basic".into(),
        "Basic !!!".into(),
        format!("Basic {}", encode(token.as_bytes())),
        format!("Basic {}", encode(&[0xff, b':', b'x'])),
    ] {
        let request = format!(
            "CONNECT a.example.test:443 HTTP/1.1\r\nProxy-Authorization: {credentials}\r\n\r\n"
        );
        let answer = send_proxy_raw(addr, request).await;
        assert!(
            answer.starts_with("HTTP/1.1 407"),
            "{credentials}: {answer}"
        );
    }
    let shown = format!("{:?}", proxy.endpoint());
    assert!(!shown.contains(token), "{shown}");
}

#[tokio::test]
async fn egress_proxy_passes_on_the_body_and_a_port_other_than_80() {
    let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"hello") {
            let mut chunk = [0u8; 1024];
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0, "the body never came");
            request.extend_from_slice(&chunk[..n]);
        }
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        String::from_utf8(request).unwrap()
    });
    let resolver = Arc::new(move |_: &str, _: u16| Ok(vec![upstream_addr]));
    let allowed = ["api.example.test".to_owned()];
    let proxy = EgressProxy::start_for_test(&allowed, resolver, true)
        .await
        .unwrap();
    let auth = basic_auth(proxy.endpoint().token());
    let request = format!(
        "POST http://api.example.test:8080 HTTP/1.1\r\n{auth}Content-Length: 5\r\n\r\nhello"
    );
    let answer = send_proxy_raw(proxy.endpoint().addr, request).await;
    assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
    let seen = server.await.unwrap();
    assert!(
        seen.starts_with("POST / HTTP/1.1\r\nHost: api.example.test:8080\r\n"),
        "{seen}"
    );
}

// ---------------------------------------------------------------------------
// Real OS sandbox integration tests (Linux bwrap & macOS Seatbelt)
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn run_sandboxed(workspace: &Path, command: &str, policy: &SandboxPolicy) -> bool {
    let mut prepared = wrap_shell_command_async(workspace, command, policy)
        .await
        .unwrap();
    assert!(prepared.sandboxed);
    prepared.command.status().await.unwrap().success()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn bwrap_sandbox_confines_writes_hides_secrets_and_protects_hook_paths() {
    if linux::functional_bwrap().is_none() {
        eprintln!("skipped: bwrap is not functional in this environment");
        return;
    }
    let base = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    let home = base.path().join("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    let secret = home.join(".ssh/id_test");
    std::fs::write(&secret, "private").unwrap();
    let netrc = home.join(".netrc");
    std::fs::write(&netrc, "machine example password hunter2").unwrap();
    let config_dir = home.join(".config/buildog");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), "trusted_workspaces = []").unwrap();
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let workspace = base.path().join("workspace");
    std::fs::create_dir_all(workspace.join(".buildog")).unwrap();
    std::fs::create_dir_all(workspace.join(".git/hooks")).unwrap();

    let policy = policy_with_home(&home).with_config_dir(config_dir.clone());
    let command = format!(
        "echo ok > inside.txt \
         && ! touch '{outside}/should_fail.txt' 2>/dev/null \
         && ! cat '{secret}' 2>/dev/null \
         && {{ echo pwned > '{secret}'; true; }} \
         && ! cat '{config}/config.toml' 2>/dev/null \
         && [ ! -s '{netrc}' ] \
         && {{ echo pwned > '{netrc}'; true; }} \
         && [ ! -s '{netrc}' ] \
         && ! touch .buildog/hooks.toml 2>/dev/null \
         && ! touch .git/hooks/pre-commit 2>/dev/null \
         && [ \"$(ls /proc | grep -c '^[0-9]')\" -lt 20 ]",
        outside = outside.display(),
        secret = secret.display(),
        config = config_dir.display(),
        netrc = netrc.display(),
    );
    assert!(run_sandboxed(&workspace, &command, &policy).await);
    assert_eq!(
        std::fs::read_to_string(workspace.join("inside.txt")).unwrap(),
        "ok\n"
    );
    assert!(!outside.join("should_fail.txt").exists());
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "private");
    assert_eq!(
        std::fs::read_to_string(&netrc).unwrap(),
        "machine example password hunter2"
    );
    assert!(!workspace.join(".buildog/hooks.toml").exists());

    let command = format!(
        "! cat '{secret}' 2>/dev/null && ! cat '{config}/config.toml' 2>/dev/null",
        secret = secret.display(),
        config = config_dir.display(),
    );
    assert!(run_sandboxed(&home, &command, &policy).await);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_seatbelt_sandbox_confines_writes_hides_credentials_and_blocks_network() {
    assert!(
        macos::functional_seatbelt().is_some(),
        "macOS sandbox-exec must be functional"
    );

    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::create_dir_all(home.join("Library/Keychains")).unwrap();
    let ssh_secret = home.join(".ssh/id_ed25519");
    std::fs::write(&ssh_secret, "PRIVATE-KEY").unwrap();
    let keychain_file = home.join("Library/Keychains/login.keychain-db");
    std::fs::write(&keychain_file, "KEYCHAIN-SECRET").unwrap();
    let netrc = home.join(".netrc");
    std::fs::write(&netrc, "machine example password hunter2").unwrap();
    let config_dir = home.join(".config/buildog");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), "secret = true").unwrap();

    let outside = base.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let extra_rw = base.path().join("extra_rw");
    std::fs::create_dir_all(&extra_rw).unwrap();
    let workspace = base.path().join("workspace");
    std::fs::create_dir_all(workspace.join(".buildog")).unwrap();
    std::fs::create_dir_all(workspace.join(".git/hooks")).unwrap();

    // Start a local TCP listener to prove `(deny network*)` blocks even loopback sockets.
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let blocked_port = listener.local_addr().unwrap().port();

    let mut policy = policy_with_home(&home).with_config_dir(config_dir.clone());
    policy.extra_rw_binds.push(extra_rw.clone());

    let command = format!(
        "echo ok > inside.txt \
         && echo extra > '{extra_rw}/allowed.txt' \
         && echo tmp > \"$TMPDIR/scratch.txt\" \
         && touch .git/index.lock \
         && ! touch '{outside}/blocked.txt' 2>/dev/null \
         && ! touch .buildog/hooks.toml 2>/dev/null \
         && ! touch .buildog.toml 2>/dev/null \
         && ! mv .buildog .buildog.bak 2>/dev/null \
         && ! touch .git/hooks/pre-commit 2>/dev/null \
         && ! mv .git .git.bak 2>/dev/null \
         && ! mv .git/info .git/info.bak 2>/dev/null \
         && ! cat '{ssh_secret}' 2>/dev/null \
         && ! cat '{keychain}' 2>/dev/null \
         && ! cat '{netrc}' 2>/dev/null \
         && ! cat '{config}/config.toml' 2>/dev/null \
         && ! python3 -c \"import socket; s=socket.create_connection(('127.0.0.1', {blocked_port}), 2)\" 2>/dev/null",
        extra_rw = extra_rw.display(),
        outside = outside.display(),
        ssh_secret = ssh_secret.display(),
        keychain = keychain_file.display(),
        netrc = netrc.display(),
        config = config_dir.display(),
    );

    assert!(
        run_sandboxed(&workspace, &command, &policy).await,
        "macOS Seatbelt sandbox should enforce writes, protected dir pinning, credentials, and network isolation"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("inside.txt")).unwrap(),
        "ok\n"
    );
    assert_eq!(
        std::fs::read_to_string(extra_rw.join("allowed.txt")).unwrap(),
        "extra\n"
    );
    assert!(workspace.join(".git/index.lock").exists());
    assert!(!outside.join("blocked.txt").exists());
    assert!(!workspace.join(".buildog/hooks.toml").exists());
    assert!(!workspace.join(".buildog.toml").exists());
    assert!(!workspace.join(".buildog.bak").exists());
    assert!(!workspace.join(".git.bak").exists());
    assert!(!workspace.join(".git/info.bak").exists());
    assert!(!workspace.join(".git/hooks/pre-commit").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_hidden_folder_cannot_be_renamed_into_view_when_the_workspace_is_home() {
    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("home");
    std::fs::create_dir_all(home.join(".config/gh")).unwrap();
    std::fs::write(home.join(".config/gh/hosts.yml"), "token").unwrap();
    std::fs::create_dir_all(home.join(".cargo")).unwrap();
    std::fs::write(home.join(".cargo/credentials.toml"), "token").unwrap();
    std::fs::create_dir_all(home.join("project")).unwrap();
    let policy = policy_with_home(&home);

    let command = "! cat .config/gh/hosts.yml 2>/dev/null \
         && ! mv .config moved 2>/dev/null \
         && ! mv .cargo moved 2>/dev/null \
         && echo x > .config/other.toml \
         && mv .config/other.toml .config/renamed.toml \
         && mv project renamed";
    assert!(run_sandboxed(&home, command, &policy).await);
    assert!(home.join(".config/gh/hosts.yml").exists());
    assert!(home.join(".cargo/credentials.toml").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn sync_wrappers_fail_closed_to_no_network_when_allowed_domains_is_set() {
    let ws = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let blocked_port = listener.local_addr().unwrap().port();
    let mut policy = SandboxPolicy {
        home: None,
        xdg_config_home: None,
        cargo_home: None,
        ..SandboxPolicy::strict()
    };
    policy.allowed_domains = vec!["allowed.example".into()];

    let (mut cmd, sandboxed) = wrap_shell_command(
        ws.path(),
        &format!(
            "test -z \"$HTTP_PROXY\" && ! python3 -c \"import socket; socket.create_connection(('127.0.0.1', {blocked_port}), 2)\" 2>/dev/null"
        ),
        &policy,
    )
    .unwrap();
    assert!(sandboxed);
    assert!(cmd.status().await.unwrap().success());

    let (mut prog, prog_sandboxed) =
        wrap_program_command(ws.path(), "/usr/bin/true", &[], &policy).unwrap();
    assert!(prog_sandboxed);
    assert!(prog.status().await.unwrap().success());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_seatbelt_egress_proxy_mode_allows_only_proxy_port() {
    let ws = tempfile::tempdir().unwrap();
    let other_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let other_port = other_listener.local_addr().unwrap().port();

    let mut policy = SandboxPolicy {
        home: None,
        xdg_config_home: None,
        cargo_home: None,
        ..SandboxPolicy::strict()
    };
    policy.allowed_domains = vec!["allowed.example".into()];

    let mut prepared = wrap_shell_command_async(
        ws.path(),
        &format!(
            "test -n \"$HTTP_PROXY\" && test -n \"$HTTPS_PROXY\" \
             && python3 -c \"import os, urllib.parse, socket; u=urllib.parse.urlparse(os.environ['HTTP_PROXY']); s=socket.create_connection((u.hostname, u.port), 2); s.close()\" \
             && ! python3 -c \"import socket; socket.create_connection(('127.0.0.1', {other_port}), 2)\" 2>/dev/null"
        ),
        &policy,
    )
    .await
    .unwrap();
    assert!(prepared.sandboxed);
    assert!(prepared.egress_endpoint().is_some());
    assert!(
        prepared.command.status().await.unwrap().success(),
        "sandboxed child must reach ONLY the local egress proxy port and be blocked from other ports"
    );
}

#[test]
fn sandbox_binds_normalize_relative_paths_and_dotdot_in_missing_tails() {
    let dir = tempfile::tempdir().unwrap();
    let base = dunce::canonicalize(dir.path()).unwrap();
    let ws = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();

    // Relative non-existent path is resolved against cwd (never left relative).
    let cwd = dunce::canonicalize(std::env::current_dir().unwrap()).unwrap();
    let rel_bind = PathBuf::from("nonexistent-sandbox-bind/sub");
    assert_eq!(
        canonical_mount_path(&rel_bind),
        cwd.join("nonexistent-sandbox-bind/sub")
    );

    // `missing/../target` resolves the `..` component even when `missing` does
    // not exist, instead of emitting a literal `missing/../target` bind path.
    let dotdot_bind = dir.path().join("missing/../target");
    assert_eq!(canonical_mount_path(&dotdot_bind), base.join("target"));

    let mut policy = SandboxPolicy {
        home: None,
        xdg_config_home: None,
        cargo_home: None,
        ..SandboxPolicy::strict()
    };
    policy.extra_rw_binds.push(rel_bind);
    policy.extra_rw_binds.push(dotdot_bind);

    let profile = seatbelt_profile(ws.path(), &policy, tmp.path(), None).unwrap();
    // The profile quotes a path as a string, so Windows separators are doubled.
    let allows_writes = |path: &Path| {
        let quoted = path.display().to_string().replace('\\', "\\\\");
        format!("(allow file-write* (subpath \"{quoted}\"))")
    };
    let expected_rel = allows_writes(&canonical_mount_path(Path::new(
        "nonexistent-sandbox-bind/sub",
    )));
    let expected_target = allows_writes(&base.join("target"));
    assert!(
        profile.contains(&expected_rel),
        "relative bind must be made absolute in Seatbelt profile: {profile}"
    );
    assert!(
        profile.contains(&expected_target),
        "missing/../target bind must collapse `..` in Seatbelt profile: {profile}"
    );
    assert!(
        !profile.contains("missing/../target"),
        "raw `missing/../target` must not appear in Seatbelt profile: {profile}"
    );
}
