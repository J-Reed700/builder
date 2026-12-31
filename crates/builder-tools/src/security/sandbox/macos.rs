//! Native macOS Seatbelt (`sandbox-exec`) sandbox backend.
//!
//! Generates strict, fail-closed SBPL (Sandbox Profile Language) profiles that:
//! - Default-deny all operations (`(deny default)`).
//! - Allow read access to the host filesystem EXCEPT sensitive credential
//!   directories and files (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/gh`,
//!   `~/Library/Keychains`, `/Library/Keychains`, Builder's `config_dir`, etc.)
//!   which are denied for both reads and writes (even if not yet created).
//! - Allow writes ONLY inside the canonical workspace root, explicit
//!   `extra_rw_binds`, and a scoped per-run temporary directory.
//! - Deny writes to protected workspace paths (`.buildog`, `.buildog.toml`,
//!   `.git/hooks`, `.git/config`, `.git/info/attributes`, and submodule
//!   equivalents) AFTER the workspace write allow so they cannot be tampered
//!   with from inside the sandbox.
//! - Deny all network access by default (`(deny network*)`). When
//!   domain-allowlisted egress proxying is active, allow outbound TCP ONLY to
//!   `localhost:<proxy_port>` so the kernel enforces that every network
//!   connection passes through the local authenticating egress proxy.

use super::{
    SandboxBackend, SandboxCommandSpec, SandboxPolicy, canonical_mount_path,
    canonicalize_existing_prefix, egress::EgressProxyEndpoint, ensure_workspace_outside_hidden,
    submodule_git_dirs,
};
use crate::security::env;
use anyhow::{Result, bail, ensure};
use builder_config::trust;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Additional macOS-specific credential directories under `$HOME`.
const MACOS_HIDDEN_HOME_DIRS: &[&str] = &[
    "Library/Keychains",
    "Library/Application Support/gcloud",
    "Library/Application Support/gh",
    "Library/Cookies",
    "Library/Accounts",
];

/// System-wide macOS credential directories outside `$HOME`.
const MACOS_HIDDEN_SYSTEM_DIRS: &[&str] = &["/Library/Keychains"];

/// Native macOS Seatbelt (`sandbox-exec`) sandbox backend.
#[derive(Debug, Clone, Copy, Default)]
pub struct SeatbeltBackend;

impl SandboxBackend for SeatbeltBackend {
    fn name(&self) -> &'static str {
        "seatbelt"
    }

    fn is_available(&self) -> bool {
        functional_seatbelt().is_some()
    }

    fn prepare_command(
        &self,
        workspace_root: &Path,
        policy: &SandboxPolicy,
        spec: &SandboxCommandSpec<'_>,
        temp_dir: Option<&Path>,
        egress: Option<&EgressProxyEndpoint>,
    ) -> Result<tokio::process::Command> {
        let Some(sandbox_exec) = functional_seatbelt() else {
            bail!(
                "The shell sandbox is enabled (BUILDOG_SANDBOX), but macOS `sandbox-exec` is not installed or cannot run here. Refusing to run the command unsandboxed; unset BUILDOG_SANDBOX to disable."
            );
        };
        let effective_temp = match temp_dir {
            Some(dir) => canonical_mount_path(dir),
            None => default_scoped_temp_dir()?,
        };
        let args = seatbelt_args_for_spec(
            workspace_root,
            policy,
            spec,
            &effective_temp,
            egress.map(EgressProxyEndpoint::port),
        )?;
        let mut process = tokio::process::Command::new(sandbox_exec);
        process.args(args);
        env::apply_scrubbed_env(&mut process);
        process.env("TMPDIR", &effective_temp);
        if let Some(endpoint) = egress {
            endpoint.apply_env(&mut process);
        }
        process.current_dir(workspace_root);
        Ok(process)
    }
}

/// Ensure a scoped fallback temp directory exists when a caller uses the
/// synchronous `wrap_shell_command` API without passing a per-run `TempDir`.
fn default_scoped_temp_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join("builder-sandbox-tmp");
    std::fs::create_dir_all(&dir)?;
    Ok(canonical_mount_path(&dir))
}

/// The `sandbox-exec` executable on macOS, probed once per process with a real
/// strict SBPL profile in a fresh temporary workspace.
#[cfg(target_os = "macos")]
pub(crate) fn functional_seatbelt() -> Option<&'static Path> {
    static SANDBOX_EXEC: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    SANDBOX_EXEC
        .get_or_init(|| {
            let candidate = PathBuf::from("/usr/bin/sandbox-exec");
            let binary = if candidate.is_file() {
                candidate
            } else {
                super::find_executable("sandbox-exec")?
            };
            let workspace = tempfile::tempdir().ok()?;
            let temp_dir = tempfile::tempdir().ok()?;
            let policy = SandboxPolicy {
                home: None,
                xdg_config_home: None,
                cargo_home: None,
                config_dir: None,
                ..SandboxPolicy::strict()
            };
            let profile =
                seatbelt_profile(workspace.path(), &policy, temp_dir.path(), None).ok()?;
            std::process::Command::new(&binary)
                .args(["-p", &profile, "--", "/bin/sh", "-c", "true"])
                .env_clear()
                .envs(env::scrubbed_env())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
                .then_some(binary)
        })
        .as_deref()
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn functional_seatbelt() -> Option<&'static Path> {
    None
}

/// Escape a filesystem path as a quoted SBPL string literal, refusing paths
/// containing NUL bytes or line breaks so SBPL syntax injection is impossible.
fn sbpl_string(path: &Path) -> Result<String> {
    let text = path.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "Sandbox path {} is not valid UTF-8 and cannot be encoded safely in a Seatbelt profile",
            path.display()
        )
    })?;
    ensure!(
        !text.contains(['\0', '\n', '\r']),
        "Sandbox path {:?} contains control characters and cannot be encoded safely in a Seatbelt profile",
        text
    );
    let mut escaped = String::with_capacity(text.len() + 2);
    escaped.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    Ok(escaped)
}

/// Collect all credential directories and files to deny in SBPL (including
/// paths that do not yet exist, canonicalized via their deepest existing prefix).
fn macos_hidden_paths(policy: &SandboxPolicy) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut raw_dirs, raw_files) = policy.raw_hidden_paths();
    if let Some(home) = &policy.home {
        raw_dirs.extend(
            MACOS_HIDDEN_HOME_DIRS
                .iter()
                .map(|relative| home.join(relative)),
        );
    }
    raw_dirs.extend(MACOS_HIDDEN_SYSTEM_DIRS.iter().map(PathBuf::from));

    let mut dirs = Vec::new();
    for path in raw_dirs {
        let canonical = canonicalize_existing_prefix(&path);
        if !dirs.contains(&canonical) {
            dirs.push(canonical);
        }
    }
    let mut files = Vec::new();
    for path in raw_files {
        let canonical = canonicalize_existing_prefix(&path);
        if !files.contains(&canonical) {
            files.push(canonical);
        }
    }
    (dirs, files)
}

/// Protected workspace entries to deny writes to in SBPL, classified as
/// `(path, is_subpath)` so directories deny whole subtrees and files (even
/// absent ones such as `.buildog.toml`) deny creation/modification.
///
/// Also returns `immutable_dirs`: ancestor directories (such as `.git`,
/// `.git/info`, `.git/modules`, and each submodule git dir and its `info`
/// ancestor chain) that must remain writable *inside* (for normal git files
/// like `.git/index.lock`), while denying `file-write-unlink` and
/// `file-write-create` on the directory literal itself so a sandboxed command
/// cannot rename or symlink-swap `.git` or `.git/info` to bypass hooks/config
/// protection.
fn protected_sbpl_write_denies(workspace: &Path) -> (Vec<(PathBuf, bool)>, Vec<PathBuf>) {
    fn push_immutable(out: &mut Vec<PathBuf>, dir: PathBuf) {
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    fn protect_git_tree(
        git_dir: &Path,
        entries: &mut Vec<(PathBuf, bool)>,
        immutable_dirs: &mut Vec<PathBuf>,
    ) {
        push_immutable(immutable_dirs, canonicalize_existing_prefix(git_dir));
        push_immutable(
            immutable_dirs,
            canonicalize_existing_prefix(&git_dir.join("info")),
        );
        entries.push((canonicalize_existing_prefix(&git_dir.join("hooks")), true));
        entries.push((canonicalize_existing_prefix(&git_dir.join("config")), false));
        entries.push((
            canonicalize_existing_prefix(&git_dir.join("info/attributes")),
            false,
        ));
    }

    let mut entries = Vec::new();
    let mut immutable_dirs = Vec::new();
    for (relative, is_dir) in trust::gated_top_level() {
        let path = canonicalize_existing_prefix(&workspace.join(relative));
        entries.push((path, is_dir));
    }
    let git = workspace.join(".git");
    if std::fs::symlink_metadata(&git).is_ok_and(|meta| meta.is_dir()) {
        let canonical_git = canonicalize_existing_prefix(&git);
        protect_git_tree(&git, &mut entries, &mut immutable_dirs);
        let modules_root = canonicalize_existing_prefix(&git.join("modules"));
        if modules_root.exists() {
            push_immutable(&mut immutable_dirs, modules_root);
        }
        for module in submodule_git_dirs(&git) {
            // Pin every intermediate directory between `.git` and the submodule
            // git dir so renaming a parent folder under `.git/modules` cannot
            // replace a nested submodule's hooks/config either.
            let mut ancestor = canonicalize_existing_prefix(&module);
            while ancestor.starts_with(&canonical_git) && ancestor != canonical_git {
                push_immutable(&mut immutable_dirs, ancestor.clone());
                if !ancestor.pop() {
                    break;
                }
            }
            protect_git_tree(&module, &mut entries, &mut immutable_dirs);
        }
    }
    (entries, immutable_dirs)
}

/// Every folder between a writable root and a hidden path inside it.
fn hidden_path_parents<'a>(
    hidden: impl Iterator<Item = &'a PathBuf>,
    writable: &[PathBuf],
) -> Vec<PathBuf> {
    let mut parents = Vec::new();
    for path in hidden {
        for root in writable {
            if path == root || !path.starts_with(root) {
                continue;
            }
            for parent in path.ancestors().skip(1).take_while(|dir| dir != root) {
                if !parents.iter().any(|known| known == parent) {
                    parents.push(parent.to_path_buf());
                }
            }
        }
    }
    parents
}

/// Generate a strict, fail-closed macOS Seatbelt SBPL profile for running
/// sandboxed commands inside `workspace_root`.
///
/// In Seatbelt SBPL, later rules override earlier rules (last-match wins), so
/// the rule ordering is a security invariant:
/// 1. `(deny default)` — fail-closed baseline.
/// 2. Process execution, signals within same sandbox, read-only sysctl, and
///    minimal mach-lookup services required by dyld/libc.
/// 3. Broad `(allow file-read*)` + `/dev/null` / `/dev/tty` device writes.
/// 4. Explicit write allows ONLY for `workspace_root`, `temp_dir`, and
///    `policy.extra_rw_binds`.
/// 5. Explicit write denies for protected workspace paths (`.buildog`,
///    `.buildog.toml`, `.git/hooks`, `.git/config`, `.git/info/attributes`,
///    and submodules) placed AFTER the workspace write allow.
/// 6. Explicit read+write denies for all credential directories and files
///    placed LAST so neither `(allow file-read*)`, nor a `$HOME` workspace,
///    nor `extra_ro_binds`/`extra_rw_binds` can expose them.
/// 7. Network rules: `(deny network*)` by default; `(allow network-outbound
///    (remote ip "localhost:<port>"))` when the local egress proxy is active;
///    or `(allow network*)` when `policy.allow_network` is true.
pub fn seatbelt_profile(
    workspace_root: &Path,
    policy: &SandboxPolicy,
    temp_dir: &Path,
    egress_port: Option<u16>,
) -> Result<String> {
    let workspace = canonical_mount_path(workspace_root);
    let temp = canonical_mount_path(temp_dir);
    let (hidden_dirs, hidden_files) = macos_hidden_paths(policy);
    ensure_workspace_outside_hidden(&workspace, &hidden_dirs)?;

    let mut sbpl = String::with_capacity(2048);
    sbpl.push_str("(version 1)\n");
    sbpl.push_str("(deny default)\n");

    // Process execution & sandbox-local signals/introspection.
    sbpl.push_str("(allow process-exec)\n");
    sbpl.push_str("(allow process-fork)\n");
    sbpl.push_str("(allow signal (target same-sandbox))\n");
    sbpl.push_str("(allow process-info* (target same-sandbox))\n");
    sbpl.push_str("(allow sysctl-read)\n");
    sbpl.push_str("(allow pseudo-tty)\n");

    // Minimal system Mach services required by dyld, libc, and POSIX tools.
    sbpl.push_str(
        "(allow mach-lookup\n  (global-name \"com.apple.system.logger\")\n  (global-name \"com.apple.bsd.dirhelper\")\n  (global-name \"com.apple.system.opendirectoryd.libinfo\")\n  (global-name \"com.apple.system.opendirectoryd.membership\"))\n",
    );

    // Filesystem reads + essential character devices.
    sbpl.push_str("(allow file-read-metadata)\n");
    sbpl.push_str("(allow file-read*)\n");
    sbpl.push_str(
        "(allow file-ioctl\n  (literal \"/dev/null\")\n  (literal \"/dev/tty\")\n  (literal \"/dev/dtracehelper\"))\n",
    );
    sbpl.push_str(
        "(allow file-write*\n  (literal \"/dev/null\")\n  (literal \"/dev/zero\")\n  (literal \"/dev/tty\")\n  (literal \"/dev/dtracehelper\")\n  (regex #\"^/dev/fd/[0-9]+$\"))\n",
    );

    // Extra read-only binds are already covered by broad file-read*, but emit
    // explicit allows before credential denies to document intent and ensure
    // any future read narrowing preserves them.
    for path in &policy.extra_ro_binds {
        let canonical = canonicalize_existing_prefix(path);
        sbpl.push_str(&format!(
            "(allow file-read* (subpath {}))\n",
            sbpl_string(&canonical)?
        ));
    }

    // Fail-closed filesystem writes: ONLY workspace, scoped temp dir, and extra_rw_binds.
    sbpl.push_str(&format!(
        "(allow file-write* (subpath {}))\n",
        sbpl_string(&workspace)?
    ));
    sbpl.push_str(&format!(
        "(allow file-write* (subpath {}))\n",
        sbpl_string(&temp)?
    ));
    for path in &policy.extra_rw_binds {
        let canonical = canonicalize_existing_prefix(path);
        sbpl.push_str(&format!(
            "(allow file-write* (subpath {}))\n",
            sbpl_string(&canonical)?
        ));
    }

    // Protected workspace paths: denied AFTER workspace allow so last-match wins.
    let (write_denies, immutable_dirs) = protected_sbpl_write_denies(&workspace);
    for (protected, is_subpath) in write_denies {
        let matcher = if is_subpath { "subpath" } else { "literal" };
        sbpl.push_str(&format!(
            "(deny file-write* ({matcher} {}))\n",
            sbpl_string(&protected)?
        ));
    }
    // Pin `.git`, `.git/info`, `.git/modules`, and submodule git dir literals
    // against unlink/rename/create so a sandboxed command cannot swap `.git`
    // with a symlinked directory while keeping normal `.git/*` writes working.
    for dir in immutable_dirs {
        let quoted = sbpl_string(&dir)?;
        sbpl.push_str(&format!("(deny file-write-unlink (literal {quoted}))\n"));
        sbpl.push_str(&format!("(deny file-write-create (literal {quoted}))\n"));
    }

    // Pin the folders a hidden path sits in, when a writable root holds them (a
    // workspace that is `$HOME`, say). The denies below go by path, so renaming
    // `~/.config` would bring `~/.config/gh` out from under them.
    let writable: Vec<PathBuf> = [workspace.clone(), temp.clone()]
        .into_iter()
        .chain(
            policy
                .extra_rw_binds
                .iter()
                .map(|path| canonicalize_existing_prefix(path)),
        )
        .collect();
    for dir in hidden_path_parents(hidden_dirs.iter().chain(&hidden_files), &writable) {
        let quoted = sbpl_string(&dir)?;
        sbpl.push_str(&format!("(deny file-write-unlink (literal {quoted}))\n"));
    }

    // Sensitive credential directories & files: denied LAST for both read and write.
    for dir in &hidden_dirs {
        sbpl.push_str(&format!(
            "(deny file-read* file-write* (subpath {}))\n",
            sbpl_string(dir)?
        ));
    }
    for file in &hidden_files {
        sbpl.push_str(&format!(
            "(deny file-read* file-write* (literal {}))\n",
            sbpl_string(file)?
        ));
    }

    // Network isolation: fail-closed by default.
    if policy.allow_network {
        sbpl.push_str("(allow network*)\n");
        sbpl.push_str(
            "(allow mach-lookup\n  (global-name \"com.apple.dnssd.service\")\n  (global-name \"com.apple.SystemConfiguration.configd\")\n  (global-name \"com.apple.SecurityServer\")\n  (global-name \"com.apple.networkd\"))\n",
        );
    } else if let Some(port) = egress_port {
        sbpl.push_str("(deny network*)\n");
        sbpl.push_str(&format!(
            "(allow network-outbound (remote ip \"localhost:{port}\"))\n"
        ));
    } else {
        sbpl.push_str("(deny network*)\n");
    }

    Ok(sbpl)
}

fn seatbelt_args_for_spec(
    workspace_root: &Path,
    policy: &SandboxPolicy,
    spec: &SandboxCommandSpec<'_>,
    temp_dir: &Path,
    egress_port: Option<u16>,
) -> Result<Vec<OsString>> {
    let profile = seatbelt_profile(workspace_root, policy, temp_dir, egress_port)?;
    let mut args: Vec<OsString> = vec!["-p".into(), profile.into(), "--".into()];
    match spec {
        SandboxCommandSpec::Shell(command) => {
            args.push("/bin/sh".into());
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

/// Build the `sandbox-exec` argument list for running `command` inside `workspace_root`.
pub fn seatbelt_args(
    workspace_root: &Path,
    policy: &SandboxPolicy,
    temp_dir: &Path,
    egress_port: Option<u16>,
    command: &str,
) -> Result<Vec<OsString>> {
    seatbelt_args_for_spec(
        workspace_root,
        policy,
        &SandboxCommandSpec::Shell(command),
        temp_dir,
        egress_port,
    )
}

/// Build the `sandbox-exec` argument list for running `program` with
/// `program_args` directly inside `workspace_root`.
pub fn seatbelt_program_args(
    workspace_root: &Path,
    policy: &SandboxPolicy,
    temp_dir: &Path,
    egress_port: Option<u16>,
    program: &str,
    program_args: &[String],
) -> Result<Vec<OsString>> {
    seatbelt_args_for_spec(
        workspace_root,
        policy,
        &SandboxCommandSpec::Program {
            program,
            args: program_args,
        },
        temp_dir,
        egress_port,
    )
}
