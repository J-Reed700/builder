//! Cross-platform OS sandbox wrapper (`bwrap` on Linux, Seatbelt `sandbox-exec`
//! on macOS) with optional domain-allowlisted HTTP/HTTPS egress proxying.
//!
//! When enabled via [`SandboxPolicy`], shell commands and language servers run
//! inside the platform's OS sandbox:
//! - **Linux (`bwrap`)**: read-only root filesystem, writable workspace root
//!   and ephemeral `/tmp`, private PID/IPC/UTS namespaces, `--cap-drop ALL`,
//!   `--unshare-net` unless `allow_network`, hidden credential directories/files, and
//!   read-only protected workspace paths (`.buildog`, `.git/hooks`, `.git/config`,
//!   `.git/info/attributes`, and submodule equivalents).
//! - **macOS (`sandbox-exec` / Seatbelt)**: fail-closed SBPL profile allowing
//!   writes only inside the canonical workspace root, explicit `extra_rw_binds`,
//!   and a scoped temp directory; denying reads and writes to sensitive
//!   credential directories (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/gh`,
//!   Keychain, Builder config dir, etc.); denying writes to protected workspace
//!   paths; and denying network access by default unless `allow_network` or a
//!   domain-allowlisted [`egress::EgressProxy`] is enabled.
//!
//! When the sandbox is enabled on an unsupported platform, when the platform's
//! sandbox binary is missing or non-functional, or when `BUILDOG_SANDBOX` holds
//! an unrecognized value, command wrapping fails closed: a requested sandbox
//! never silently degrades to an unsandboxed command.

pub mod egress;
pub mod linux;
pub mod macos;

#[cfg(test)]
mod tests;

pub(crate) use crate::paths::canonicalize_existing_prefix;
pub(crate) use crate::security::credentials::{
    HIDDEN_CARGO_FILES, HIDDEN_HOME_DIRS, HIDDEN_HOME_FILES, HIDDEN_XDG_CONFIG_DIRS,
};
use crate::security::env;
use anyhow::{Context, Result, bail, ensure};
use builder_config::{SandboxConfig, trust};
use std::path::{Path, PathBuf};

pub use egress::{EgressProxy, EgressProxyEndpoint, EgressProxyGuard, is_blocked_ip};
pub use linux::{BwrapBackend, bwrap_args, bwrap_program_args};
pub use macos::{SeatbeltBackend, seatbelt_args, seatbelt_profile, seatbelt_program_args};

/// Every workspace-relative path that stays read-only inside the sandbox.
pub(crate) fn protected_relative_paths() -> Vec<&'static str> {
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
pub(crate) const MAX_SUBMODULE_DEPTH: usize = 8;

/// The git directories of every submodule under `<git>/modules`, nested
/// submodules included. A directory counts when it holds a `HEAD` file.
/// Symlinks are never followed.
pub(crate) fn submodule_git_dirs(git: &Path) -> Vec<PathBuf> {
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

fn protect_git_dir(git_dir: &Path) -> Result<()> {
    ensure_real_dir_under(git_dir, Path::new("hooks"))?;
    // Empty placeholder files, so there is always something to bind
    // read-only: otherwise a sandboxed command could create them itself.
    ensure_real_dir_under(git_dir, Path::new("info"))?;
    ensure_real_file(&git_dir.join("info/attributes"))?;
    ensure_real_file(&git_dir.join("config"))?;
    Ok(())
}

/// Create the protected directories and placeholder files a sandboxed command
/// could otherwise create and fill itself, since only a path that exists can be
/// bound read-only on Linux `bwrap`. Also validates that none of the protected
/// paths are symlinks pointing outside the workspace.
pub(crate) fn create_protected_dirs(workspace_root: &Path) -> Result<()> {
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
        protect_git_dir(&git)?;
        for module in submodule_git_dirs(&git) {
            protect_git_dir(&module)?;
        }
    }
    Ok(())
}

/// Canonicalize `path` when possible so bind arguments and SBPL paths stay
/// consistent with canonical `starts_with` checks.
pub(crate) fn canonical_mount_path(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| canonicalize_existing_prefix(path))
}

/// The existing workspace paths to re-bind read-only on top of the writable workspace.
pub(crate) fn protected_workspace_paths(workspace_root: &Path) -> Vec<PathBuf> {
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
    /// Commands run under the platform OS sandbox and are refused when it cannot run.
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

/// The value of `BUILDOG_<setting>`, or of `BUILDER_<setting>` when that says
/// nothing.
fn renamed_env(setting: &str, read: impl Fn(&str) -> Option<String>) -> Option<String> {
    ["BUILDOG_", "BUILDER_"]
        .iter()
        .filter_map(|prefix| read(&format!("{prefix}{setting}")))
        .find(|value| set_value(Some(value)).is_some())
}

impl SandboxMode {
    /// The mode a `BUILDOG_SANDBOX` value and the `[sandbox] enabled` config
    /// setting ask for. A set variable decides, whichever way it points and
    /// whatever the config says; a value [`parse_flag`] does not know is
    /// [`Self::Unrecognized`] rather than a guess. Unset or blank, the config
    /// decides, and with neither the sandbox is off.
    pub(crate) fn resolve(env: Option<&str>, configured: Option<bool>) -> Self {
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

/// Policy governing optional OS sandboxing of shell commands and subprocesses.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct SandboxPolicy {
    /// Whether commands run under the platform OS sandbox.
    pub mode: SandboxMode,
    /// When sandboxed, allow unrestricted outbound/inbound network access
    /// instead of blocking network (or routing through `allowed_domains`).
    pub allow_network: bool,
    /// Additional host paths to bind/expose read-only into the sandbox.
    pub extra_ro_binds: Vec<PathBuf>,
    /// Additional host paths to bind/expose read-write into the sandbox.
    pub extra_rw_binds: Vec<PathBuf>,
    /// Domain allowlist for the local HTTP/HTTPS CONNECT egress proxy when
    /// `allow_network` is `false`. Only Seatbelt (macOS) can hold a command to
    /// the proxy; under `bwrap` a command gets no network at all.
    pub allowed_domains: Vec<String>,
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
    /// The directory `BUILDER_HOME` still names, which may hold the same.
    pub legacy_home: Option<PathBuf>,
}

impl SandboxPolicy {
    /// Strict sandbox policy: enabled, read-only root, writable workspace + temp dir, no network.
    pub fn strict() -> Self {
        Self {
            mode: SandboxMode::Enabled,
            home: home_dir(),
            xdg_config_home: xdg_config_home_dir(),
            cargo_home: cargo_home_dir(),
            legacy_home: builder_config::legacy_home_override(),
            ..Self::default()
        }
    }

    /// The policy the `[sandbox]` config and the process environment ask for:
    /// - `BUILDOG_SANDBOX` over `enabled` selects the [`SandboxMode`]
    /// - `BUILDOG_SANDBOX_NETWORK` over `allow_network` permits network access
    ///   inside the sandbox; a value that is not a recognized on/off spelling
    ///   leaves it off
    /// - either variable's `BUILDER_` name still counts when the new one is not
    ///   set, so a sandbox asked for before the rename never turns itself off
    /// - `extra_ro_binds`, `extra_rw_binds`, and `allowed_domains` are carried
    ///   over from `[sandbox]`
    pub fn from_config_and_env(config: &SandboxConfig) -> Self {
        Self::resolve(
            config,
            renamed_env("SANDBOX", |name| std::env::var(name).ok()).as_deref(),
            renamed_env("SANDBOX_NETWORK", |name| std::env::var(name).ok()).as_deref(),
        )
    }

    pub(crate) fn resolve(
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
            extra_ro_binds: config.extra_ro_binds.iter().map(PathBuf::from).collect(),
            extra_rw_binds: config.extra_rw_binds.iter().map(PathBuf::from).collect(),
            allowed_domains: config.allowed_domains.clone(),
            home: home_dir(),
            xdg_config_home: xdg_config_home_dir(),
            cargo_home: cargo_home_dir(),
            legacy_home: builder_config::legacy_home_override(),
            ..Self::default()
        }
    }

    /// Hide Builder's user configuration directory `dir` when sandboxed.
    pub fn with_config_dir(mut self, dir: PathBuf) -> Self {
        self.config_dir = Some(dir);
        self
    }

    /// This policy with what `extra` adds for one program: its `allow_network`
    /// decides over this policy's, and its binds and domains come on top of
    /// this policy's. Whether there is a sandbox at all, and what it hides,
    /// stay as they are.
    pub fn with_extra(&self, extra: &SandboxConfig) -> Self {
        let mut policy = self.clone();
        if let Some(allow_network) = extra.allow_network {
            policy.allow_network = allow_network;
        }
        policy
            .extra_ro_binds
            .extend(extra.extra_ro_binds.iter().map(PathBuf::from));
        policy
            .extra_rw_binds
            .extend(extra.extra_rw_binds.iter().map(PathBuf::from));
        policy
            .allowed_domains
            .extend(extra.allowed_domains.iter().cloned());
        policy
    }

    /// Whether this policy asks for domain-allowlisted egress proxying (sandbox
    /// enabled, unrestricted network off, and at least one allowed domain).
    pub fn uses_egress_proxy(&self) -> bool {
        self.mode == SandboxMode::Enabled && !self.allow_network && !self.allowed_domains.is_empty()
    }

    /// Collect candidate credential directories and files derived from `home`,
    /// `xdg_config_home`, `cargo_home`, and `config_dir`.
    pub(crate) fn raw_hidden_paths(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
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
        raw_dirs.extend(self.legacy_home.clone());
        (raw_dirs, raw_files)
    }

    /// The existing credential directories to hide, and the existing
    /// credential files to blank out, canonicalized and deduplicated (used by
    /// Linux `bwrap` which can only mount over existing paths).
    pub(crate) fn hidden_paths(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let (raw_dirs, raw_files) = self.raw_hidden_paths();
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

/// Ensure the canonical workspace root is not inside or equal to any hidden
/// credential directory.
pub(crate) fn ensure_workspace_outside_hidden(
    workspace: &Path,
    hidden_dirs: &[PathBuf],
) -> Result<()> {
    for hidden in hidden_dirs {
        ensure!(
            !workspace.starts_with(hidden),
            "The workspace {} is inside {}, which the shell sandbox hides because it holds credentials or Buildog's configuration. Refusing to run the command; run Buildog from another directory or unset BUILDOG_SANDBOX.",
            workspace.display(),
            hidden.display()
        );
    }
    Ok(())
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

/// What command a [`SandboxBackend`] should execute inside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxCommandSpec<'a> {
    /// Run a POSIX shell command (`sh -c <command>`).
    Shell(&'a str),
    /// Execute a program directly without an intermediate shell.
    Program {
        program: &'a str,
        args: &'a [String],
    },
}

/// Platform-specific OS sandbox backend (`bwrap` on Linux, Seatbelt on macOS).
pub trait SandboxBackend: Send + Sync {
    /// Human-readable backend name (e.g. `"bwrap"`, `"seatbelt"`).
    fn name(&self) -> &'static str;

    /// Whether the sandbox tool is installed and functional on this machine.
    fn is_available(&self) -> bool;

    /// Build a sandboxed [`tokio::process::Command`] for `spec`.
    ///
    /// `temp_dir` is an optional per-run scoped temp directory (used by macOS
    /// Seatbelt to confine temporary file writes). `egress` is the active local
    /// egress proxy endpoint when domain-allowlisted networking is enabled.
    fn prepare_command(
        &self,
        workspace_root: &Path,
        policy: &SandboxPolicy,
        spec: &SandboxCommandSpec<'_>,
        temp_dir: Option<&Path>,
        egress: Option<&EgressProxyEndpoint>,
    ) -> Result<tokio::process::Command>;
}

/// A prepared command plus any per-run sandbox resources (egress proxy guard
/// and scoped temp directory) that must live until the child process exits.
pub struct SandboxedCommand {
    pub command: tokio::process::Command,
    pub sandboxed: bool,
    _egress: Option<EgressProxyGuard>,
    _temp_dir: Option<tempfile::TempDir>,
}

impl SandboxedCommand {
    /// The local egress proxy endpoint, if domain-allowlisted proxying is active.
    pub fn egress_endpoint(&self) -> Option<&EgressProxyEndpoint> {
        self._egress.as_ref().map(EgressProxyGuard::endpoint)
    }

    /// The per-run scoped temp directory path, if one was created for this run.
    pub fn temp_dir_path(&self) -> Option<&Path> {
        self._temp_dir.as_ref().map(tempfile::TempDir::path)
    }
}

/// Return the compiled-in [`SandboxBackend`] for the current operating system,
/// if one is supported.
pub fn platform_backend() -> Option<&'static dyn SandboxBackend> {
    #[cfg(target_os = "linux")]
    {
        static BACKEND: BwrapBackend = BwrapBackend;
        Some(&BACKEND)
    }
    #[cfg(target_os = "macos")]
    {
        static BACKEND: SeatbeltBackend = SeatbeltBackend;
        Some(&BACKEND)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

fn prepare_with_backend(
    backend: Option<&dyn SandboxBackend>,
    workspace_root: &Path,
    policy: &SandboxPolicy,
    spec: &SandboxCommandSpec<'_>,
    temp_dir: Option<&Path>,
    egress: Option<&EgressProxyEndpoint>,
) -> Result<Option<tokio::process::Command>> {
    match &policy.mode {
        SandboxMode::Disabled => Ok(None),
        SandboxMode::Unrecognized(value) => bail!(
            "BUILDOG_SANDBOX={value:?} is not a recognized value (use 1, true, yes or on to enable the sandbox; 0, false, no, off or unset to disable it). Refusing to run the command."
        ),
        SandboxMode::Enabled => {
            let Some(backend) = backend else {
                bail!(
                    "The shell sandbox is enabled (BUILDOG_SANDBOX), but no OS sandbox backend is supported on this platform. Refusing to run the command unsandboxed; unset BUILDOG_SANDBOX to run without sandboxing."
                );
            };
            if !backend.is_available() {
                bail!(
                    "The shell sandbox is enabled (BUILDOG_SANDBOX), but the {} sandbox backend is not installed or cannot run here. Refusing to run the command unsandboxed; install or fix {}, or unset BUILDOG_SANDBOX.",
                    backend.name(),
                    backend.name()
                );
            }
            create_protected_dirs(workspace_root)?;
            let cmd = backend.prepare_command(workspace_root, policy, spec, temp_dir, egress)?;
            Ok(Some(cmd))
        }
    }
}

fn unsandboxed_shell_command(workspace_root: &Path, command: &str) -> tokio::process::Command {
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
    process
}

fn unsandboxed_program_command(
    workspace_root: &Path,
    program: &str,
    program_args: &[String],
) -> tokio::process::Command {
    let mut process = tokio::process::Command::new(program);
    env::apply_scrubbed_env(&mut process);
    process.args(program_args).current_dir(workspace_root);
    process
}

/// Build a scrubbed-environment [`tokio::process::Command`] for `command`,
/// wrapping it in the platform OS sandbox (`bwrap` on Linux, Seatbelt on macOS)
/// when the policy enables the sandbox.
///
/// Synchronous callers (such as background shells) do not own a per-run
/// [`EgressProxyGuard`], so when `policy.allowed_domains` is set without
/// `allow_network`, this wrapper fails closed to no-network isolation (`egress =
/// None`). Use [`wrap_shell_command_async`] to run with the domain-allowlisted
/// egress proxy attached.
pub fn wrap_shell_command(
    workspace_root: &Path,
    command: &str,
    policy: &SandboxPolicy,
) -> Result<(tokio::process::Command, bool)> {
    let spec = SandboxCommandSpec::Shell(command);
    if let Some(process) = prepare_with_backend(
        platform_backend(),
        workspace_root,
        policy,
        &spec,
        None,
        None,
    )? {
        return Ok((process, true));
    }
    Ok((unsandboxed_shell_command(workspace_root, command), false))
}

/// Async version of [`wrap_shell_command`] that also starts a per-run scoped
/// temp directory (on macOS Seatbelt) and a local HTTP/HTTPS CONNECT egress
/// proxy when `policy.allowed_domains` is configured, returning a
/// [`SandboxedCommand`] that cleans up both resources on drop.
pub async fn wrap_shell_command_async(
    workspace_root: &Path,
    command: &str,
    policy: &SandboxPolicy,
) -> Result<SandboxedCommand> {
    let spec = SandboxCommandSpec::Shell(command);
    wrap_command_async(workspace_root, policy, &spec, || {
        unsandboxed_shell_command(workspace_root, command)
    })
    .await
}

/// Build a scrubbed-environment [`tokio::process::Command`] for directly
/// executing `program` with `program_args` (e.g. a language server), wrapping
/// it in the platform OS sandbox when the policy enables the sandbox.
///
/// Synchronous callers fail closed to no-network isolation when
/// `policy.allowed_domains` is set without `allow_network`; use
/// [`wrap_program_command_async`] to attach the egress proxy.
pub fn wrap_program_command(
    workspace_root: &Path,
    program: &str,
    program_args: &[String],
    policy: &SandboxPolicy,
) -> Result<(tokio::process::Command, bool)> {
    let spec = SandboxCommandSpec::Program {
        program,
        args: program_args,
    };
    if let Some(process) = prepare_with_backend(
        platform_backend(),
        workspace_root,
        policy,
        &spec,
        None,
        None,
    )? {
        return Ok((process, true));
    }
    Ok((
        unsandboxed_program_command(workspace_root, program, program_args),
        false,
    ))
}

/// Async version of [`wrap_program_command`] supporting scoped temp dirs and
/// domain-allowlisted egress proxying.
pub async fn wrap_program_command_async(
    workspace_root: &Path,
    program: &str,
    program_args: &[String],
    policy: &SandboxPolicy,
) -> Result<SandboxedCommand> {
    let spec = SandboxCommandSpec::Program {
        program,
        args: program_args,
    };
    wrap_command_async(workspace_root, policy, &spec, || {
        unsandboxed_program_command(workspace_root, program, program_args)
    })
    .await
}

async fn wrap_command_async(
    workspace_root: &Path,
    policy: &SandboxPolicy,
    spec: &SandboxCommandSpec<'_>,
    unsandboxed: impl FnOnce() -> tokio::process::Command,
) -> Result<SandboxedCommand> {
    if policy.mode == SandboxMode::Disabled {
        return Ok(SandboxedCommand {
            command: unsandboxed(),
            sandboxed: false,
            _egress: None,
            _temp_dir: None,
        });
    }
    // Under `bwrap` nothing could reach the proxy (see `bwrap_mount_args`).
    let egress = if cfg!(target_os = "macos") && policy.uses_egress_proxy() {
        Some(EgressProxy::start(&policy.allowed_domains).await?)
    } else {
        None
    };
    let temp_dir = if cfg!(target_os = "macos") && policy.mode == SandboxMode::Enabled {
        Some(
            tokio::task::spawn_blocking(|| {
                tempfile::Builder::new().prefix("builder-sbx-").tempdir()
            })
            .await
            .context("Sandbox tempdir task panicked")??,
        )
    } else {
        None
    };
    let ws_owned = workspace_root.to_path_buf();
    let policy_owned = policy.clone();
    let temp_path = temp_dir.as_ref().map(|dir| dir.path().to_path_buf());
    let egress_ep = egress.as_ref().map(|g| g.endpoint().clone());
    enum OwnedSpec {
        Shell(String),
        Program { program: String, args: Vec<String> },
    }
    let owned_spec = match spec {
        SandboxCommandSpec::Shell(cmd) => OwnedSpec::Shell((*cmd).to_owned()),
        SandboxCommandSpec::Program { program, args } => OwnedSpec::Program {
            program: (*program).to_owned(),
            args: args.to_vec(),
        },
    };
    let process = tokio::task::spawn_blocking(move || {
        let spec_ref = match &owned_spec {
            OwnedSpec::Shell(cmd) => SandboxCommandSpec::Shell(cmd.as_str()),
            OwnedSpec::Program { program, args } => SandboxCommandSpec::Program {
                program: program.as_str(),
                args: args.as_slice(),
            },
        };
        prepare_with_backend(
            platform_backend(),
            &ws_owned,
            &policy_owned,
            &spec_ref,
            temp_path.as_deref(),
            egress_ep.as_ref(),
        )
    })
    .await
    .context("Sandbox prepare task panicked")??;
    match process {
        Some(command) => Ok(SandboxedCommand {
            command,
            sandboxed: true,
            _egress: egress,
            _temp_dir: temp_dir,
        }),
        None => Ok(SandboxedCommand {
            command: unsandboxed(),
            sandboxed: false,
            _egress: None,
            _temp_dir: None,
        }),
    }
}

/// The first `name` on `PATH`. Only absolute `PATH` entries count: a relative
/// one would resolve against the workspace, where a command could plant it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn find_executable(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}
