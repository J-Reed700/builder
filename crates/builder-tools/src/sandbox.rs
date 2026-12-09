//! Optional Linux OS sandbox wrapper (`bwrap` / bubblewrap) for shell commands.
//!
//! When enabled via [`SandboxPolicy`] and `bwrap` is available and functional
//! on Linux, shell commands run inside a bubblewrap namespace with a read-only
//! root filesystem, writable workspace root + ephemeral `/tmp`, and optional
//! network isolation (`--unshare-net`). When disabled or when `bwrap` is
//! unavailable, execution falls back cleanly to standard scrubbed-env shell
//! execution.

use crate::env;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// Policy governing optional OS sandboxing of shell commands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SandboxPolicy {
    /// Whether to attempt OS sandboxing via `bwrap` on Linux.
    pub enabled: bool,
    /// When sandboxed, allow outbound/inbound network access instead of
    /// passing `--unshare-net`.
    pub allow_network: bool,
    /// Additional host paths to bind read-only into the sandbox.
    pub extra_ro_binds: Vec<PathBuf>,
    /// Additional host paths to bind read-write into the sandbox.
    pub extra_rw_binds: Vec<PathBuf>,
}

impl SandboxPolicy {
    /// Strict sandbox policy: enabled, read-only root, writable workspace + `/tmp`, no network.
    pub fn strict() -> Self {
        Self {
            enabled: true,
            allow_network: false,
            extra_ro_binds: Vec::new(),
            extra_rw_binds: Vec::new(),
        }
    }

    /// Construct a policy from process environment variables:
    /// - `BUILDER_SANDBOX=1|true|bwrap` enables the sandbox
    /// - `BUILDER_SANDBOX_NETWORK=1|true` permits network access inside the sandbox
    pub fn from_env() -> Self {
        let enabled = std::env::var("BUILDER_SANDBOX").ok().is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "bwrap" | "yes"
            )
        });
        let allow_network = std::env::var("BUILDER_SANDBOX_NETWORK")
            .ok()
            .is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });
        Self {
            enabled,
            allow_network,
            extra_ro_binds: Vec::new(),
            extra_rw_binds: Vec::new(),
        }
    }
}

/// Returns true if a `bwrap` executable is present on `PATH` (Linux only).
pub fn bwrap_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        find_executable("bwrap").is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Returns true if `bwrap` is installed AND permitted to create namespaces in
/// this kernel/container environment. Cached per process.
pub fn bwrap_functional() -> bool {
    #[cfg(target_os = "linux")]
    {
        static FUNCTIONAL: OnceLock<bool> = OnceLock::new();
        *FUNCTIONAL.get_or_init(|| {
            let Some(bwrap) = find_executable("bwrap") else {
                return false;
            };
            std::process::Command::new(bwrap)
                .args([
                    "--ro-bind",
                    "/",
                    "/",
                    "--dev",
                    "/dev",
                    "--proc",
                    "/proc",
                    "--tmpfs",
                    "/tmp",
                    "--",
                    "true",
                ])
                .env_clear()
                .envs(env::scrubbed_env())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Build the `bwrap` argument list for running `command` inside `workspace_root`.
pub fn bwrap_args(workspace_root: &Path, policy: &SandboxPolicy, command: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--die-with-parent".into(),
        "--new-session".into(),
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--tmpfs".into(),
        "/tmp".into(),
    ];

    for path in &policy.extra_ro_binds {
        if path.exists() {
            args.push("--ro-bind".into());
            args.push(path.as_os_str().to_owned());
            args.push(path.as_os_str().to_owned());
        }
    }
    for path in &policy.extra_rw_binds {
        if path.exists() {
            args.push("--bind".into());
            args.push(path.as_os_str().to_owned());
            args.push(path.as_os_str().to_owned());
        }
    }

    // Bind workspace root read-write last so it overrides read-only `/`.
    args.push("--bind".into());
    args.push(workspace_root.as_os_str().to_owned());
    args.push(workspace_root.as_os_str().to_owned());
    args.push("--chdir".into());
    args.push(workspace_root.as_os_str().to_owned());

    if !policy.allow_network {
        args.push("--unshare-net".into());
    }

    args.push("--".into());
    args.push("sh".into());
    args.push("-c".into());
    args.push(command.into());
    args
}

/// Build a scrubbed-environment [`tokio::process::Command`] for `command`,
/// wrapping it in `bwrap` when `policy.enabled` and `bwrap` is functional.
///
/// Returns `(command, sandboxed)` where `sandboxed` indicates whether `bwrap`
/// isolation is active.
pub fn wrap_shell_command(
    workspace_root: &Path,
    command: &str,
    policy: &SandboxPolicy,
) -> (tokio::process::Command, bool) {
    #[cfg(target_os = "linux")]
    if policy.enabled && bwrap_functional() {
        let mut process = tokio::process::Command::new("bwrap");
        process.args(bwrap_args(workspace_root, policy, command));
        env::apply_scrubbed_env(&mut process);
        process.current_dir(workspace_root);
        return (process, true);
    }

    #[cfg(windows)]
    let mut process = {
        // `cmd /C` parses the rest of its own command line, so hand the
        // command over verbatim: argv quoting would wrap it in quotes and
        // escape every inner quote as `\"`, which cmd does not understand.
        // `/S` makes cmd strip exactly the outer quotes added here, however
        // many quotes the command itself contains.
        let mut process = tokio::process::Command::new("cmd");
        process
            .arg("/S")
            .arg("/C")
            .raw_arg(format!("\"{command}\""));
        process
    };
    #[cfg(not(windows))]
    let mut process = {
        let mut process = tokio::process::Command::new("sh");
        process.arg("-c").arg(command);
        process
    };
    env::apply_scrubbed_env(&mut process);
    process.current_dir(workspace_root);
    (process, false)
}

#[cfg(target_os = "linux")]
pub(crate) fn find_executable(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bwrap_args_enforce_ro_root_rw_workspace_and_network_option() {
        let dir = tempfile::tempdir().unwrap();
        let strict = SandboxPolicy::strict();
        let args: Vec<String> = bwrap_args(dir.path(), &strict, "echo hi")
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(3).any(|w| w == ["--ro-bind", "/", "/"]));
        assert!(args.windows(2).any(|w| w == ["--tmpfs", "/tmp"]));
        assert!(args.contains(&"--unshare-net".to_owned()));
        let root = dir.path().to_string_lossy().into_owned();
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--bind" && w[1] == root && w[2] == root)
        );
        assert!(args.ends_with(&["--".into(), "sh".into(), "-c".into(), "echo hi".into()]));

        let mut net_ok = SandboxPolicy::strict();
        net_ok.allow_network = true;
        let args_net: Vec<String> = bwrap_args(dir.path(), &net_ok, "echo hi")
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args_net.contains(&"--unshare-net".to_owned()));
    }

    #[test]
    fn disabled_policy_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let (_cmd, sandboxed) =
            wrap_shell_command(dir.path(), "echo hi", &SandboxPolicy::default());
        assert!(!sandboxed);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bwrap_sandbox_blocks_writes_outside_workspace_when_available() {
        if !bwrap_functional() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("should_fail.txt");
        let cmd_str = format!(
            "echo ok > inside.txt && ! touch '{}' 2>/dev/null",
            target.display()
        );
        let (mut cmd, sandboxed) =
            wrap_shell_command(dir.path(), &cmd_str, &SandboxPolicy::strict());
        assert!(sandboxed);
        let status = cmd.status().await.unwrap();
        assert!(status.success(), "sandboxed command should succeed");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("inside.txt")).unwrap(),
            "ok\n"
        );
        assert!(!target.exists());
    }
}
