//! Linux `bwrap` (bubblewrap) sandbox backend.

use super::{
    SandboxBackend, SandboxCommandSpec, SandboxPolicy, canonical_mount_path,
    egress::EgressProxyEndpoint, ensure_workspace_outside_hidden, protected_workspace_paths,
};
use crate::security::env;
use anyhow::{Result, bail};
use std::{ffi::OsString, path::Path};

#[cfg(target_os = "linux")]
use std::path::PathBuf;

/// Linux bubblewrap (`bwrap`) sandbox backend.
#[derive(Debug, Clone, Copy, Default)]
pub struct BwrapBackend;

impl SandboxBackend for BwrapBackend {
    fn name(&self) -> &'static str {
        "bwrap"
    }

    fn is_available(&self) -> bool {
        functional_bwrap().is_some()
    }

    fn prepare_command(
        &self,
        workspace_root: &Path,
        policy: &SandboxPolicy,
        spec: &SandboxCommandSpec<'_>,
        _temp_dir: Option<&Path>,
        _egress: Option<&EgressProxyEndpoint>,
    ) -> Result<tokio::process::Command> {
        let Some(bwrap) = functional_bwrap() else {
            bail!(
                "The shell sandbox is enabled (BUILDOG_SANDBOX), but bubblewrap (`bwrap`) is not installed or cannot create namespaces here, and it is Linux-only. Refusing to run the command unsandboxed; install or fix bwrap, or unset BUILDOG_SANDBOX."
            );
        };
        let args = bwrap_args_for_spec(workspace_root, policy, spec)?;
        let mut process = tokio::process::Command::new(bwrap);
        process.args(args);
        env::apply_scrubbed_env(&mut process);
        process.current_dir(workspace_root);
        Ok(process)
    }
}

/// The `bwrap` executable, when it is installed AND permitted to create
/// namespaces in this kernel/container environment. Probed once per process,
/// in a fresh empty workspace, so the answer does not depend on the working
/// directory or on files an attacker could pre-create in `/tmp`. The commands
/// launch exactly this path, so the probed binary is the one that runs.
#[cfg(target_os = "linux")]
pub(crate) fn functional_bwrap() -> Option<&'static Path> {
    static BWRAP: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BWRAP
        .get_or_init(|| {
            let bwrap = super::find_executable("bwrap")?;
            let workspace = tempfile::tempdir().ok()?;
            // Probe with the real argument set, so a bwrap too old for any
            // hardening flag counts as non-functional instead of failing later.
            let args = bwrap_args(workspace.path(), &SandboxPolicy::strict(), "true").ok()?;
            std::process::Command::new(&bwrap)
                .args(args)
                .env_clear()
                .envs(env::scrubbed_env())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
                .then_some(bwrap)
        })
        .as_deref()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn functional_bwrap() -> Option<&'static Path> {
    None
}

/// Shared `bwrap` mount, namespace, and credential-hiding arguments up to `--`.
fn bwrap_mount_args(workspace_root: &Path, policy: &SandboxPolicy) -> Result<Vec<OsString>> {
    let (hidden_dirs, hidden_files) = policy.hidden_paths();
    let workspace = canonical_mount_path(workspace_root);
    ensure_workspace_outside_hidden(&workspace, &hidden_dirs)?;

    let mut args: Vec<OsString> = [
        "--die-with-parent",
        "--new-session",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        // Mounted inside the new PID namespace, so it shows only the
        // sandbox's own processes and their environments.
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        // The caller's own may name a folder that is not in the sandbox.
        "--setenv",
        "TMPDIR",
        "/tmp",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();

    for path in &policy.extra_ro_binds {
        if path.exists() {
            let canonical = canonical_mount_path(path);
            args.push("--ro-bind".into());
            args.push(canonical.as_os_str().to_owned());
            args.push(canonical.into_os_string());
        }
    }
    for path in &policy.extra_rw_binds {
        if path.exists() {
            let canonical = canonical_mount_path(path);
            args.push("--bind".into());
            args.push(canonical.as_os_str().to_owned());
            args.push(canonical.into_os_string());
        }
    }

    // Bind workspace root read-write after the read-only `/`, then re-bind the
    // paths that later run outside the sandbox read-only on top of it.
    args.push("--bind".into());
    args.push(workspace.as_os_str().to_owned());
    args.push(workspace.as_os_str().to_owned());
    for path in protected_workspace_paths(&workspace) {
        args.push("--ro-bind".into());
        args.push(path.as_os_str().to_owned());
        args.push(path.into_os_string());
    }

    // Hide credentials last: a bind above that covers one (a workspace that is
    // `$HOME`, an extra bind of `/home`) must not bring it back. Directories
    // become empty tmpfs; files become an empty read-only file.
    for path in hidden_dirs {
        args.push("--tmpfs".into());
        args.push(path.into_os_string());
    }
    for path in hidden_files {
        args.push("--ro-bind".into());
        args.push("/dev/null".into());
        args.push(path.into_os_string());
    }

    args.push("--chdir".into());
    args.push(workspace.into_os_string());

    // `allowed_domains` does not keep the network: the egress proxy listens on
    // the host's loopback, which a new network namespace cannot reach, and
    // sharing the host's namespace instead would let any program that ignores
    // `HTTP_PROXY` reach everything. So it means no network here.
    if !policy.allow_network {
        args.push("--unshare-net".into());
    }

    args.push("--".into());
    Ok(args)
}

fn bwrap_args_for_spec(
    workspace_root: &Path,
    policy: &SandboxPolicy,
    spec: &SandboxCommandSpec<'_>,
) -> Result<Vec<OsString>> {
    let mut args = bwrap_mount_args(workspace_root, policy)?;
    match spec {
        SandboxCommandSpec::Shell(command) => {
            args.push("sh".into());
            args.push("-c".into());
            args.push((*command).into());
        }
        SandboxCommandSpec::Program {
            program,
            args: program_args,
        } => {
            args.push((*program).into());
            args.extend(program_args.iter().map(OsString::from));
        }
    }
    Ok(args)
}

/// Build the `bwrap` argument list for running `command` inside `workspace_root`.
///
/// Mounts apply in order, and a later mount covers anything it overlaps, so
/// the order is the security property: the broad binds (extra paths, then the
/// workspace) come first, then the read-only protected workspace paths, and
/// the credential hiding comes last so no bind can re-expose it. A workspace
/// that is inside, or equal to, a hidden directory cannot be sandboxed
/// (hiding would hide the workspace, skipping would expose the credentials),
/// so that is an error. A workspace that is `$HOME` or an ancestor still gets
/// the credential directories hidden.
pub fn bwrap_args(
    workspace_root: &Path,
    policy: &SandboxPolicy,
    command: &str,
) -> Result<Vec<OsString>> {
    bwrap_args_for_spec(workspace_root, policy, &SandboxCommandSpec::Shell(command))
}

/// Build the `bwrap` argument list for running `program` with `program_args`
/// directly (without an intermediate shell) inside `workspace_root`.
pub fn bwrap_program_args(
    workspace_root: &Path,
    policy: &SandboxPolicy,
    program: &str,
    program_args: &[String],
) -> Result<Vec<OsString>> {
    bwrap_args_for_spec(
        workspace_root,
        policy,
        &SandboxCommandSpec::Program {
            program,
            args: program_args,
        },
    )
}
