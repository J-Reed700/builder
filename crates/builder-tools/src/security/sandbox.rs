//! Optional Linux OS sandbox wrapper (`bwrap` / bubblewrap) for shell commands.
//!
//! When enabled via [`SandboxPolicy`], shell commands run inside a bubblewrap
//! namespace with a read-only root filesystem, a writable workspace root and
//! ephemeral `/tmp`, private PID/IPC/UTS namespaces, no capabilities, optional
//! network isolation (`--unshare-net`), credential files and directories under
//! `$HOME` and Builder's own configuration directory hidden, and the
//! workspace's `.builder`, `.git/hooks`, `.git/config` and every submodule's
//! `hooks` and `config` read-only so a command cannot plant code that runs
//! outside the sandbox. Builder's own protected paths are derived from the
//! files the trust gate controls (`builder_config::trust::gated_files`):
//! the top-level entry of each, so `.builder` and an existing `.builder.toml`.
//! A path can be bound only if it exists, so a root-level gated file that is
//! absent (`.builder.toml`) cannot be protected from a sandboxed command
//! creating it. Under a pinned trust entry that is harmless (the new file
//! changes the fingerprint and is untrusted); under trust by path it takes
//! effect at the next start.
//!
//! The whole host filesystem stays readable (`/etc`, other users' homes) and
//! sockets such as `/run/docker.sock` stay connectable: the sandbox protects
//! the credentials it names and the paths later executed outside it, not
//! everything on the machine.
//!
//! When the sandbox is not enabled, commands run as standard scrubbed-env shell
//! commands. When it is enabled but `bwrap` is missing or cannot create
//! namespaces (and on every non-Linux platform), or `BUILDER_SANDBOX` holds an
//! unrecognized value, [`wrap_shell_command`] fails: a requested sandbox never
//! silently degrades to an unsandboxed command.

use crate::security::env;
use anyhow::{Result, bail, ensure};
use builder_config::{SandboxConfig, trust};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Credential directories under `$HOME` that sandboxed commands must not read.
const HIDDEN_HOME_DIRS: &[&str] = &[
    ".ssh",
    ".aws",
    ".config/gcloud",
    ".config/gh",
    ".config/hub",
    ".kube",
    ".docker",
    ".gnupg",
    ".azure",
    ".terraform.d",
];

/// Credential directories under `$XDG_CONFIG_HOME` when set outside `$HOME/.config`.
const HIDDEN_XDG_CONFIG_DIRS: &[&str] = &["gcloud", "gh", "hub"];

/// Credential files under `$CARGO_HOME` when set outside `$HOME/.cargo`.
const HIDDEN_CARGO_FILES: &[&str] = &["credentials.toml", "credentials"];

/// Credential files under `$HOME`, replaced by an empty read-only file.
const HIDDEN_HOME_FILES: &[&str] = &[
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".config/hub",
    ".cargo/credentials.toml",
    ".cargo/credentials",
];

/// Every workspace-relative path that stays read-only inside the sandbox.
fn protected_relative_paths() -> Vec<&'static str> {
    trust::gated_top_level()
        .into_iter()
        .map(|(entry, _)| entry)
        .chain(trust::PROTECTED_GIT_PATHS.iter().copied())
        .collect()
}

/// How many directory levels below `.git/modules` are searched for submodule
/// git directories. A module name may contain `/`, and a submodule may have
/// submodules of its own, so one level is not enough; a fixed bound keeps a
/// hostile tree from making the walk unbounded.
const MAX_SUBMODULE_DEPTH: usize = 8;

/// The git directories of every submodule under `<git>/modules`, nested
/// submodules included. A directory counts when it holds a `HEAD` file.
/// Symlinks are never followed.
fn submodule_git_dirs(git: &Path) -> Vec<PathBuf> {
    fn collect(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
        if depth == 0 {
            return;
        }
        if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = entry.path();
            if std::fs::symlink_metadata(path.join("HEAD")).is_ok_and(|meta| meta.is_file()) {
                collect(&path.join("modules"), depth - 1, found);
                found.push(path);
            } else {
                collect(&path, depth - 1, found);
            }
        }
    }
    let mut found = Vec::new();
    collect(&git.join("modules"), MAX_SUBMODULE_DEPTH, &mut found);
    found
}

fn verify_real_dir(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    ensure!(
        !meta.file_type().is_symlink(),
        "Refusing to traverse symlink at protected path {}",
        path.display()
    );
    ensure!(
        meta.is_dir(),
        "Expected directory at protected path {}",
        path.display()
    );
    Ok(())
}

/// Ensure `base.join(relative)` exists as a real (non-symlink) directory,
/// checking every path component with `symlink_metadata` so a planted symlink
/// can never redirect directory creation outside the workspace.
fn ensure_real_dir_under(base: &Path, relative: &Path) -> Result<()> {
    let mut current = base.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(_) => verify_real_dir(&current)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        verify_real_dir(&current)?;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn verify_real_file(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    ensure!(
        !meta.file_type().is_symlink(),
        "Refusing symlink at protected path {}",
        path.display()
    );
    ensure!(
        meta.is_file(),
        "Expected regular file at protected path {}",
        path.display()
    );
    Ok(())
}

/// Ensure `path` exists as a real (non-symlink) regular file, creating an
/// empty one if absent and refusing symlinks or non-file entries.
fn ensure_real_file(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => verify_real_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(_) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    verify_real_file(path)
                }
                Err(err) => Err(err.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

/// Create the protected directories and placeholder files a sandboxed command
/// could otherwise create and fill itself, since only a path that exists can be
/// bound read-only: the directories of the gated files (`.builder`) always, and
/// `hooks`, `config`, and `info/attributes` in `.git` and in each submodule's
/// git directory when `.git` is a repository directory. A `.git` file (a linked
/// worktree) points outside the workspace, which the read-only root already
/// covers. A workspace with no `.git` at all stays unprotected: a sandboxed
/// `git init` can create one, so do not run git there outside the sandbox on a
/// repository you did not create.
fn create_protected_dirs(workspace_root: &Path) -> Result<()> {
    for (entry, is_dir) in trust::gated_top_level() {
        if is_dir {
            ensure_real_dir_under(workspace_root, Path::new(entry))?;
        }
    }
    let git = workspace_root.join(".git");
    let git_meta = match std::fs::symlink_metadata(&git) {
        Ok(meta) => {
            ensure!(
                !meta.file_type().is_symlink(),
                "Refusing symlink at protected path {}",
                git.display()
            );
            Some(meta)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if git_meta.is_some_and(|meta| meta.is_dir()) {
        ensure_real_dir_under(&git, Path::new("hooks"))?;
        // Empty placeholder files, so there is always something to bind
        // read-only: otherwise a sandboxed command could create them itself.
        ensure_real_dir_under(&git, Path::new("info"))?;
        ensure_real_file(&git.join("info/attributes"))?;
        ensure_real_file(&git.join("config"))?;
        for module in submodule_git_dirs(&git) {
            ensure_real_dir_under(&module, Path::new("hooks"))?;
            ensure_real_dir_under(&module, Path::new("info"))?;
            ensure_real_file(&module.join("info/attributes"))?;
            ensure_real_file(&module.join("config"))?;
        }
    }
    Ok(())
}

/// Canonicalize `path` when possible so bind arguments stay consistent with
/// canonical `starts_with` checks.
fn canonical_mount_path(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The workspace paths to re-bind read-only on top of the writable workspace.
fn protected_workspace_paths(workspace_root: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = protected_relative_paths()
        .into_iter()
        .map(|relative| workspace_root.join(relative))
        .filter(|path| {
            std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.file_type().is_symlink())
        })
        .map(|path| canonical_mount_path(&path))
        .collect();
    let git = workspace_root.join(".git");
    if std::fs::symlink_metadata(&git).is_ok_and(|meta| meta.is_dir()) {
        for module in submodule_git_dirs(&git) {
            let hooks = module.join("hooks");
            if std::fs::symlink_metadata(&hooks).is_ok_and(|meta| meta.is_dir()) {
                paths.push(canonical_mount_path(&hooks));
            }
            let config = module.join("config");
            if std::fs::symlink_metadata(&config).is_ok_and(|meta| meta.is_file()) {
                paths.push(canonical_mount_path(&config));
            }
            let attributes = module.join("info/attributes");
            if std::fs::symlink_metadata(&attributes).is_ok_and(|meta| meta.is_file()) {
                paths.push(canonical_mount_path(&attributes));
            }
        }
    }
    paths
}

/// Whether, and how, shell commands are sandboxed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum SandboxMode {
    /// Commands run as ordinary scrubbed-environment shell commands.
    #[default]
    Disabled,
    /// Commands run under `bwrap` and are refused when it cannot run.
    Enabled,
    /// The setting was not understood. Shell commands are refused rather than
    /// guessing whether the user wanted a sandbox.
    Unrecognized(String),
}

/// The one table of spellings an on/off environment variable accepts, read
/// case-insensitively: `1`, `true`, `yes` and `on` are on; `0`, `false`, `no`
/// and `off` are off. `None` when `value` is neither.
fn parse_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// An environment value that says something: not unset and not blank.
fn set_value(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

impl SandboxMode {
    /// The mode a `BUILDER_SANDBOX` value and the `[sandbox] enabled` config
    /// setting ask for. A set variable decides, whichever way it points and
    /// whatever the config says; a value [`parse_flag`] does not know is
    /// [`Self::Unrecognized`] rather than a guess. Unset or blank, the config
    /// decides, and with neither the sandbox is off.
    fn resolve(env: Option<&str>, configured: Option<bool>) -> Self {
        match set_value(env) {
            Some(value) => match parse_flag(value) {
                Some(true) => Self::Enabled,
                Some(false) => Self::Disabled,
                None => Self::Unrecognized(value.to_owned()),
            },
            None if configured == Some(true) => Self::Enabled,
            None => Self::Disabled,
        }
    }
}

/// Policy governing optional OS sandboxing of shell commands.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct SandboxPolicy {
    /// Whether shell commands run under `bwrap` (Linux only).
    pub mode: SandboxMode,
    /// When sandboxed, allow outbound/inbound network access instead of
    /// passing `--unshare-net`.
    pub allow_network: bool,
    /// Additional host paths to bind read-only into the sandbox.
    pub extra_ro_binds: Vec<PathBuf>,
    /// Additional host paths to bind read-write into the sandbox.
    pub extra_rw_binds: Vec<PathBuf>,
    /// The user's home directory; its [`HIDDEN_HOME_DIRS`] and
    /// [`HIDDEN_HOME_FILES`] are hidden when sandboxed. `None` hides nothing
    /// under it.
    pub home: Option<PathBuf>,
    /// Custom `XDG_CONFIG_HOME` directory whose credential subdirectories
    /// (`gcloud`, `gh`, `hub`) are also hidden when sandboxed.
    pub xdg_config_home: Option<PathBuf>,
    /// Custom `CARGO_HOME` directory whose credential files
    /// (`credentials.toml`, `credentials`) are also hidden when sandboxed.
    pub cargo_home: Option<PathBuf>,
    /// Builder's user configuration directory (provider keys, the trusted
    /// workspace list, user hooks and MCP servers), hidden when sandboxed
    /// wherever it lives. `None` hides nothing.
    pub config_dir: Option<PathBuf>,
}

impl SandboxPolicy {
    /// Strict sandbox policy: enabled, read-only root, writable workspace + `/tmp`, no network.
    pub fn strict() -> Self {
        Self {
            mode: SandboxMode::Enabled,
            home: home_dir(),
            xdg_config_home: xdg_config_home_dir(),
            cargo_home: cargo_home_dir(),
            ..Self::default()
        }
    }

    /// The policy the `[sandbox]` config and the process environment ask for:
    /// - `BUILDER_SANDBOX` over `enabled` selects the [`SandboxMode`]
    /// - `BUILDER_SANDBOX_NETWORK` over `allow_network` permits network access
    ///   inside the sandbox; a value that is not a recognized on/off spelling
    ///   leaves it off
    ///
    /// A config that enables the sandbox where none can run is not a policy
    /// of its own: shell commands are refused exactly as for the variable.
    pub fn from_config_and_env(config: &SandboxConfig) -> Self {
        Self::resolve(
            config,
            std::env::var("BUILDER_SANDBOX").ok().as_deref(),
            std::env::var("BUILDER_SANDBOX_NETWORK").ok().as_deref(),
        )
    }

    fn resolve(
        config: &SandboxConfig,
        sandbox_env: Option<&str>,
        network_env: Option<&str>,
    ) -> Self {
        let allow_network = match set_value(network_env) {
            Some(value) => parse_flag(value).unwrap_or(false),
            None => config.allow_network.unwrap_or(false),
        };
        Self {
            mode: SandboxMode::resolve(sandbox_env, config.enabled),
            allow_network,
            home: home_dir(),
            xdg_config_home: xdg_config_home_dir(),
            cargo_home: cargo_home_dir(),
            ..Self::default()
        }
    }

    /// Hide Builder's user configuration directory `dir` when sandboxed.
    pub fn with_config_dir(mut self, dir: PathBuf) -> Self {
        self.config_dir = Some(dir);
        self
    }

    /// The existing credential directories to hide, and the existing
    /// credential files to blank out, canonicalized and deduplicated.
    fn hidden_paths(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut raw_dirs = Vec::new();
        let mut raw_files = Vec::new();
        if let Some(home) = &self.home {
            raw_dirs.extend(HIDDEN_HOME_DIRS.iter().map(|relative| home.join(relative)));
            raw_files.extend(HIDDEN_HOME_FILES.iter().map(|relative| home.join(relative)));
        }
        if let Some(xdg) = &self.xdg_config_home {
            raw_dirs.extend(
                HIDDEN_XDG_CONFIG_DIRS
                    .iter()
                    .map(|relative| xdg.join(relative)),
            );
            raw_files.push(xdg.join("hub"));
        }
        if let Some(cargo) = &self.cargo_home {
            raw_files.extend(
                HIDDEN_CARGO_FILES
                    .iter()
                    .map(|relative| cargo.join(relative)),
            );
        }
        raw_dirs.extend(self.config_dir.clone());

        let mut dirs = Vec::new();
        for path in raw_dirs {
            if path.is_dir() {
                let canonical = canonical_mount_path(&path);
                if !dirs.contains(&canonical) {
                    dirs.push(canonical);
                }
            }
        }
        let mut files = Vec::new();
        for path in raw_files {
            if path.is_file() {
                let canonical = canonical_mount_path(&path);
                if !files.contains(&canonical) {
                    files.push(canonical);
                }
            }
        }
        (dirs, files)
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn xdg_config_home_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

fn cargo_home_dir() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// The `bwrap` executable, when it is installed AND permitted to create
/// namespaces in this kernel/container environment. Probed once per process,
/// in a fresh empty workspace, so the answer does not depend on the working
/// directory or on files an attacker could pre-create in `/tmp`. The commands
/// launch exactly this path, so the probed binary is the one that runs.
#[cfg(target_os = "linux")]
fn functional_bwrap() -> Option<&'static Path> {
    static BWRAP: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BWRAP
        .get_or_init(|| {
            let bwrap = find_executable("bwrap")?;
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
fn functional_bwrap() -> Option<&'static Path> {
    None
}

/// Shared `bwrap` mount, namespace, and credential-hiding arguments up to `--`.
fn bwrap_mount_args(workspace_root: &Path, policy: &SandboxPolicy) -> Result<Vec<OsString>> {
    let (hidden_dirs, hidden_files) = policy.hidden_paths();
    let workspace = canonical_mount_path(workspace_root);
    for hidden in &hidden_dirs {
        ensure!(
            !workspace.starts_with(hidden),
            "The workspace {} is inside {}, which the shell sandbox hides because it holds credentials or Builder's configuration. Refusing to run the command; run Builder from another directory or unset BUILDER_SANDBOX.",
            workspace.display(),
            hidden.display()
        );
    }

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

    if !policy.allow_network {
        args.push("--unshare-net".into());
    }

    args.push("--".into());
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
    let mut args = bwrap_mount_args(workspace_root, policy)?;
    args.push("sh".into());
    args.push("-c".into());
    args.push(command.into());
    Ok(args)
}

/// Build the `bwrap` argument list for running `program` with `program_args`
/// directly (without an intermediate shell) inside `workspace_root`.
pub fn bwrap_program_args(
    workspace_root: &Path,
    policy: &SandboxPolicy,
    program: &str,
    program_args: &[String],
) -> Result<Vec<OsString>> {
    let mut args = bwrap_mount_args(workspace_root, policy)?;
    args.push(program.into());
    args.extend(program_args.iter().map(OsString::from));
    Ok(args)
}

/// Build a scrubbed-environment [`tokio::process::Command`] for `command`,
/// wrapping it in `bwrap` when the policy enables the sandbox.
///
/// Returns `(command, sandboxed)` where `sandboxed` indicates whether `bwrap`
/// isolation is active. Fails when the sandbox is enabled but `bwrap` is not
/// functional, when the workspace cannot be sandboxed (see [`bwrap_args`]), or
/// when the policy came from an unrecognized `BUILDER_SANDBOX` value: the
/// command is never run unsandboxed on a guess.
pub fn wrap_shell_command(
    workspace_root: &Path,
    command: &str,
    policy: &SandboxPolicy,
) -> Result<(tokio::process::Command, bool)> {
    match &policy.mode {
        SandboxMode::Disabled => {}
        SandboxMode::Unrecognized(value) => bail!(
            "BUILDER_SANDBOX={value:?} is not a recognized value (use 1, true, yes or on to enable the sandbox; 0, false, no, off or unset to disable it). Refusing to run the command."
        ),
        SandboxMode::Enabled => {
            let Some(bwrap) = functional_bwrap() else {
                bail!(
                    "The shell sandbox is enabled (BUILDER_SANDBOX), but bubblewrap (`bwrap`) is not installed or cannot create namespaces here, and it is Linux-only. Refusing to run the command unsandboxed; install or fix bwrap, or unset BUILDER_SANDBOX."
                );
            };
            create_protected_dirs(workspace_root)?;
            let mut process = tokio::process::Command::new(bwrap);
            process.args(bwrap_args(workspace_root, policy, command)?);
            env::apply_scrubbed_env(&mut process);
            process.current_dir(workspace_root);
            return Ok((process, true));
        }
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
    Ok((process, false))
}

/// Build a scrubbed-environment [`tokio::process::Command`] for directly
/// executing `program` with `program_args` (e.g. a language server), wrapping
/// it in `bwrap` when the policy enables the sandbox.
pub fn wrap_program_command(
    workspace_root: &Path,
    program: &str,
    program_args: &[String],
    policy: &SandboxPolicy,
) -> Result<(tokio::process::Command, bool)> {
    match &policy.mode {
        SandboxMode::Disabled => {}
        SandboxMode::Unrecognized(value) => bail!(
            "BUILDER_SANDBOX={value:?} is not a recognized value (use 1, true, yes or on to enable the sandbox; 0, false, no, off or unset to disable it). Refusing to run the command."
        ),
        SandboxMode::Enabled => {
            let Some(bwrap) = functional_bwrap() else {
                bail!(
                    "The shell sandbox is enabled (BUILDER_SANDBOX), but bubblewrap (`bwrap`) is not installed or cannot create namespaces here, and it is Linux-only. Refusing to run the command unsandboxed; install or fix bwrap, or unset BUILDER_SANDBOX."
                );
            };
            create_protected_dirs(workspace_root)?;
            let mut process = tokio::process::Command::new(bwrap);
            process.args(bwrap_program_args(
                workspace_root,
                policy,
                program,
                program_args,
            )?);
            env::apply_scrubbed_env(&mut process);
            process.current_dir(workspace_root);
            return Ok((process, true));
        }
    }

    let mut process = tokio::process::Command::new(program);
    env::apply_scrubbed_env(&mut process);
    process.args(program_args).current_dir(workspace_root);
    Ok((process, false))
}

/// The first `name` on `PATH`. Only absolute `PATH` entries count: a relative
/// one would resolve against the workspace, where a command could plant it.
#[cfg(target_os = "linux")]
fn find_executable(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(repo.path().join(".builder").is_dir());
        assert!(repo.path().join(".git/hooks").is_dir());
        let args = args_for(repo.path(), &SandboxPolicy::strict());
        for relative in [".builder", ".git/hooks", ".git/info/attributes"] {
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
        assert!(linked.path().join(".builder").is_dir());

        let plain = tempfile::tempdir().unwrap();
        create_protected_dirs(plain.path()).unwrap();
        assert!(!plain.path().join(".git").exists());
    }

    fn fake_module(git: &Path, name: &str) -> PathBuf {
        // Joined part by part, so a slash in `name` is the platform's separator.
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
        // A name with a slash, and a submodule of a submodule.
        let deep = fake_module(&git, "vendor/deep");
        let inner = fake_module(&lib, "inner");
        std::fs::write(inner.join("config"), "").unwrap();
        // Not a git directory: no HEAD.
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
        // `/proc` is mounted after the PID namespace is requested, so it
        // cannot expose the host's processes.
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
        std::fs::create_dir_all(workspace.path().join(".builder")).unwrap();
        std::fs::create_dir_all(workspace.path().join(".git/hooks")).unwrap();
        std::fs::write(workspace.path().join(".git/config"), "").unwrap();
        std::fs::write(workspace.path().join(".builder.toml"), "").unwrap();

        let policy = policy_with_home(home.path()).with_config_dir(config_dir.path().to_owned());
        let args = args_for(workspace.path(), &policy);

        for dir in [
            ".ssh",
            ".config/gh",
            ".config/hub",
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
        // Absent entries are skipped: a mount point cannot be created under
        // the read-only root.
        assert!(!args.contains(&text(&home.path().join(".aws"))));
        assert!(!args.contains(&text(&home.path().join(".kube"))));
        // The hard-coded default location is not special any more.
        assert!(!args.contains(&text(&home.path().join(".config/builder"))));

        let bind_at = mount_at(
            &args,
            "--bind",
            &text(workspace.path()),
            &text(workspace.path()),
        )
        .unwrap();
        for relative in [".builder", ".builder.toml", ".git/hooks", ".git/config"] {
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
        // An absent root-level gated file is not bound: only existing paths can be.
        let workspace = tempfile::tempdir().unwrap();
        create_protected_dirs(workspace.path()).unwrap();
        assert!(workspace.path().join(".builder").is_dir());
        assert!(!workspace.path().join(".builder.toml").exists());
        assert!(
            !protected_workspace_paths(workspace.path())
                .contains(&workspace.path().join(".builder.toml"))
        );
    }

    /// Every hiding mount comes after every bind that could cover it.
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
            .position(|w| {
                (w[0] == "--tmpfs" && w[1] != "/tmp") || w[..2] == ["--ro-bind", "/dev/null"]
            })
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
        std::fs::create_dir_all(home.path().join(".config/builder")).unwrap();
        std::fs::write(home.path().join(".netrc"), "secret").unwrap();
        std::fs::create_dir_all(home.path().join(".git/hooks")).unwrap();
        let policy =
            policy_with_home(home.path()).with_config_dir(home.path().join(".config/builder"));

        // The workspace is `$HOME` itself.
        let args = args_for(home.path(), &policy);
        assert_hiding_comes_last(&args);
        assert!(tmpfs_at(&args, &home.path().join(".ssh")).is_some());
        assert!(tmpfs_at(&args, &home.path().join(".config/builder")).is_some());
        assert!(
            mount_at(
                &args,
                "--ro-bind",
                "/dev/null",
                &text(&home.path().join(".netrc"))
            )
            .is_some()
        );

        // The workspace is an ancestor of `$HOME`, and an extra rw bind is too.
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
            assert!(
                wrap_shell_command(&workspace, "true", &policy).is_err(),
                "{}",
                workspace.display()
            );
        }
        // A sibling of the hidden directories is fine.
        let sibling = home.path().join("project");
        std::fs::create_dir_all(&sibling).unwrap();
        bwrap_args(&sibling, &policy, "true").unwrap();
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
    fn a_set_variable_decides_and_otherwise_the_config_does() {
        let config = |enabled, allow_network| SandboxConfig {
            enabled,
            allow_network,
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
        // The config alone.
        assert_eq!(
            policy(&config(Some(true), Some(true)), None, None),
            (enabled.clone(), true)
        );
        assert_eq!(
            policy(&config(Some(false), Some(false)), None, None),
            (disabled.clone(), false)
        );
        // A blank variable is not a decision.
        assert_eq!(
            policy(&config(Some(true), Some(true)), Some("  "), Some("")),
            (enabled.clone(), true)
        );
        // A set variable wins in both directions.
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
        // "bwrap" is not a spelling of either variable.
        assert_eq!(
            policy(&config(Some(true), None), Some("bwrap"), Some("bwrap")),
            (SandboxMode::Unrecognized("bwrap".into()), false)
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_config_that_enables_the_sandbox_where_none_can_run_refuses_commands() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::resolve(
            &SandboxConfig {
                enabled: Some(true),
                allow_network: None,
            },
            None,
            None,
        );
        assert_eq!(policy.mode, SandboxMode::Enabled);
        let error = wrap_shell_command(dir.path(), "echo hi", &policy)
            .map(|_| ())
            .unwrap_err();
        assert!(error.to_string().contains("Refusing to run"), "{error:#}");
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

    #[test]
    fn enabled_policy_without_a_functional_bwrap_refuses_instead_of_running_unsandboxed() {
        if functional_bwrap().is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let error = wrap_shell_command(dir.path(), "echo hi", &SandboxPolicy::strict())
            .map(|_| ())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Refusing to run the command unsandboxed"),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_protected_dirs_refuses_symlinks_at_protected_paths() {
        let outside = tempfile::tempdir().unwrap();
        let target_dir = outside.path().join("outside_dir");
        std::fs::create_dir(&target_dir).unwrap();
        let target_file = outside.path().join("outside_file");
        std::fs::write(&target_file, "").unwrap();

        // Symlinked `.builder`
        let ws = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&target_dir, ws.path().join(".builder")).unwrap();
        let err = create_protected_dirs(ws.path()).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err:#}");

        // Symlinked `.git`
        let ws2 = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&target_dir, ws2.path().join(".git")).unwrap();
        let err = create_protected_dirs(ws2.path()).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err:#}");

        // Symlinked `.git/info/attributes`
        let ws3 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws3.path().join(".git/info")).unwrap();
        std::os::unix::fs::symlink(&target_file, ws3.path().join(".git/info/attributes")).unwrap();
        let err = create_protected_dirs(ws3.path()).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err:#}");

        // Symlinked submodule `hooks`
        let ws4 = tempfile::tempdir().unwrap();
        let git4 = ws4.path().join(".git");
        std::fs::create_dir(&git4).unwrap();
        let sub = fake_module(&git4, "sub");
        std::os::unix::fs::symlink(&target_dir, sub.join("hooks")).unwrap();
        let err = create_protected_dirs(ws4.path()).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err:#}");

        // Symlinked `.git/modules -> outside` must never be traversed by `submodule_git_dirs`
        // or written into by `create_protected_dirs`.
        let ws5 = tempfile::tempdir().unwrap();
        let git5 = ws5.path().join(".git");
        std::fs::create_dir(&git5).unwrap();
        let outside_sub = outside.path().join("outside_modules/escaped");
        std::fs::create_dir_all(&outside_sub).unwrap();
        std::fs::write(outside_sub.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::os::unix::fs::symlink(outside.path().join("outside_modules"), git5.join("modules"))
            .unwrap();
        assert!(
            submodule_git_dirs(&git5).is_empty(),
            "symlinked .git/modules must not be traversed"
        );
        create_protected_dirs(ws5.path()).unwrap();
        assert!(
            !outside_sub.join("hooks").exists() && !outside_sub.join("config").exists(),
            "create_protected_dirs must not create files through symlinked .git/modules"
        );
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

        assert!(ws.path().join(".builder").is_dir());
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

    /// Runs `command` sandboxed in `workspace` with `policy`, returning whether
    /// it exited successfully.
    #[cfg(target_os = "linux")]
    async fn run_sandboxed(workspace: &Path, command: &str, policy: &SandboxPolicy) -> bool {
        let (mut process, sandboxed) = wrap_shell_command(workspace, command, policy).unwrap();
        assert!(sandboxed);
        process.status().await.unwrap().success()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bwrap_sandbox_confines_writes_hides_secrets_and_protects_hook_paths() {
        if functional_bwrap().is_none() {
            eprintln!("skipped: bwrap is not functional in this environment");
            return;
        }
        // Nothing here is under /tmp, which the sandbox replaces with an empty
        // tmpfs: a path would then be missing for the wrong reason.
        let base = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let home = base.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let secret = home.join(".ssh/id_test");
        std::fs::write(&secret, "private").unwrap();
        let netrc = home.join(".netrc");
        std::fs::write(&netrc, "machine example password hunter2").unwrap();
        let config_dir = home.join(".config/builder");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("config.toml"), "trusted_workspaces = []").unwrap();
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let workspace = base.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".builder")).unwrap();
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
             && ! touch .builder/hooks.toml 2>/dev/null \
             && ! touch .git/hooks/pre-commit 2>/dev/null \
             && [ \"$(ls /proc | grep -c '^[0-9]')\" -lt 20 ]",
            outside = outside.display(),
            secret = secret.display(),
            config = config_dir.display(),
            netrc = netrc.display(),
        );
        assert!(
            run_sandboxed(&workspace, &command, &policy).await,
            "sandboxed command should succeed"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("inside.txt")).unwrap(),
            "ok\n"
        );
        assert!(!outside.join("should_fail.txt").exists());
        // The sandbox's writes went to its private tmpfs or into `/dev/null`,
        // never to the host files.
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "private");
        assert_eq!(
            std::fs::read_to_string(&netrc).unwrap(),
            "machine example password hunter2"
        );
        assert!(!workspace.join(".builder/hooks.toml").exists());

        // A workspace that is `$HOME` itself still cannot see the credentials.
        let command = format!(
            "! cat '{secret}' 2>/dev/null && ! cat '{config}/config.toml' 2>/dev/null",
            secret = secret.display(),
            config = config_dir.display(),
        );
        assert!(
            run_sandboxed(&home, &command, &policy).await,
            "credentials must stay hidden in a workspace of $HOME"
        );
    }
}
