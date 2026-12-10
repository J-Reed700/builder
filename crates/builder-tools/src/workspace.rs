use crate::{
    Action, Risk,
    hooks::{HookContext, HookRunner, PreToolDecision},
    permission_rules::{PermissionRules, UserApproval, Verdict},
    redact,
    sandbox::SandboxPolicy,
    text::truncate_bytes,
};
use anyhow::{Context, Result, bail, ensure};
use builder_core::config::{Config, Gate, Gated, PermissionsConfig, SandboxConfig, trust};
use fs2::FileExt;
use globset::Glob;
use ignore::WalkBuilder;
use regex::RegexBuilder;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io::Write,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

mod backups;
mod bg_shell;
mod patch;
mod policy;
mod shell;
mod spill;

pub use backups::{
    BACKUPS_REL_DIR, BackupPruneStats, BackupRetentionPolicy, DEFAULT_MAX_BACKUP_BYTES,
    DEFAULT_MAX_BACKUP_COUNT, FileMutationRecord, validate_backup_path,
};
pub use bg_shell::{BgJobInfo, BgJobStatus, BgShellManager};
pub use patch::{LineEdit, MAX_PATCH_EDITS};
pub use policy::is_sensitive_path;
#[cfg(unix)]
pub(crate) use shell::ProcessGroup;
pub use shell::{ShellFailure, ShellFailureKind};
pub(crate) use spill::maybe_spill;
pub use spill::{SPILL_THRESHOLD_BYTES, SpilledOutput};

/// Largest file the file tools read, write, back up or restore.
pub const MAX_FILE: u64 = 2 * 1024 * 1024;
/// Most files [`Workspace::files`] visits.
const MAX_WALKED_FILES: usize = 20_000;
const MAX_OUTPUT: usize = 32 * 1024;
const WHOLE_FILE_LINES: usize = 200;
const MAX_READ_LINES: usize = 500;
const MAX_READ_OUTPUT: usize = 12 * 1024;
const MAX_SEARCH_OUTPUT: usize = 8 * 1024;
const MAX_SEARCH_MATCHES: usize = 30;
const MAX_SEARCH_SPILL_MATCHES: usize = 500;
const MAX_SEARCH_CONTEXT_LINES: usize = 10;
/// Room kept for range notes after the numbered lines.
const READ_NOTE_RESERVE: usize = 640;
const OUTLINE_ENTRIES: usize = 80;
const OUTLINE_BYTES: usize = 3 * 1024;

#[derive(Clone)]
pub struct Workspace {
    root: PathBuf,
    observed: Arc<Mutex<HashMap<PathBuf, String>>>,
    recent_mutations: Arc<Mutex<Vec<FileMutationRecord>>>,
    protected_backups: Arc<Mutex<HashSet<String>>>,
    backup_policy: BackupRetentionPolicy,
    sandbox: SandboxPolicy,
    bg_shells: Arc<BgShellManager>,
    hooks: HookRunner,
    /// The workspace's `.builder/mcp.json` as the trust gate honored it: nothing
    /// unless the workspace is trusted.
    mcp: Gated,
    /// The notice for gated files an untrusted workspace has, from the gate.
    trust_notice: Option<String>,
    permissions: PermissionRules,
    /// A view that only reads: [`Self::execute`] refuses every action that is
    /// not a read, shell commands included. See [`Self::read_only`].
    read_only: bool,
    /// Builder's user configuration directory, as resolved by the caller (see
    /// [`builder_core::config::location::directory`]). File tools refuse it
    /// and the sandbox hides it.
    config_dir: PathBuf,
}

/// What every tool call in a workspace is held to besides the workspace's own
/// files: the `[permissions]` deny and ask lists and the `[sandbox]` in effect.
/// [`Workspace::open`] requires one, so a caller cannot open a workspace that
/// enforces nothing by forgetting a builder call. Take it from the resolved
/// stack's config ([`Self::of`]), so a trusted project's tightenings are in it.
#[derive(Debug, Clone)]
pub struct WorkspacePolicy {
    pub permissions: PermissionsConfig,
    pub sandbox: SandboxConfig,
}

impl WorkspacePolicy {
    /// No deny or ask rules, the sandbox off unless `BUILDER_SANDBOX` turns it
    /// on. Only for a view that cannot execute ([`Workspace::read_only`]) and
    /// for a child that overwrites it with its parent's.
    fn none() -> Self {
        Self {
            permissions: PermissionsConfig::default(),
            sandbox: SandboxConfig::default(),
        }
    }

    /// A policy that enforces nothing, for tests. It exists only under the
    /// `test-support` feature (and in this crate's own tests), so no
    /// production code can run tool calls without the stack's policy.
    #[cfg(any(test, feature = "test-support"))]
    pub fn unenforced() -> Self {
        Self::none()
    }

    /// The policy `config` sets.
    pub fn of(config: &Config) -> Self {
        Self {
            permissions: config.permissions.clone(),
            sandbox: config.sandbox.clone(),
        }
    }
}

impl Workspace {
    /// A view of `root` that can only read: [`Self::execute`] refuses every
    /// mutating action and every shell command, so nothing that holds one can
    /// change the workspace or run a command through it. It honors none of the
    /// workspace's own `.builder` configuration and loads the user's own hooks
    /// from the default configuration directory. For what only reads and
    /// indexes (the memory commands and worker, folder resolution); anything
    /// that runs tool calls opens with [`Self::open`] and the stack's policy.
    pub fn read_only(root: &Path) -> Result<Self> {
        let mut view = Self::build(
            root,
            &Gate::unread(root)?,
            &builder_core::config::location::directory(None)?,
            WorkspacePolicy::none(),
        )?;
        view.read_only = true;
        Ok(view)
    }

    /// A workspace that enforces nothing, honoring none of its own `.builder`
    /// configuration, for tests. Only available under the `test-support`
    /// feature, so a production caller has to choose [`Self::read_only`] or
    /// [`Self::open`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn unenforced(root: &Path) -> Result<Self> {
        Self::build(
            root,
            &Gate::unread(root)?,
            &builder_core::config::location::directory(None)?,
            WorkspacePolicy::none(),
        )
    }

    /// Open a workspace. `gate` holds the workspace's gated files as read once
    /// at the start (see [`trust::Gate`]); its hooks and MCP servers are
    /// honored only when it found the workspace trusted, and they are the
    /// bytes it holds, not a second read. `config_dir` is Builder's user
    /// configuration directory as resolved once by the application: user
    /// hooks load from it, file tools refuse to touch it, and the sandbox
    /// hides it. `policy` is the `[permissions]` and `[sandbox]` config in
    /// effect; the `BUILDER_SANDBOX*` variables still win over the sandbox.
    pub fn open(
        root: &Path,
        gate: &Gate,
        config_dir: &Path,
        policy: WorkspacePolicy,
    ) -> Result<Self> {
        Self::build(root, gate, config_dir, policy)
    }

    fn build(root: &Path, gate: &Gate, config_dir: &Path, policy: WorkspacePolicy) -> Result<Self> {
        let root = root.canonicalize().context("Workspace does not exist")?;
        ensure!(root.is_dir(), "Workspace must be a directory");
        ensure!(
            gate.root() == root,
            "The trust gate was read for {}, not for {}",
            gate.root().display(),
            root.display()
        );
        let config_dir = config_dir
            .canonicalize()
            .unwrap_or_else(|_| config_dir.to_owned());
        let hooks = HookRunner::load_for_workspace(gate.honored(trust::HOOKS_FILE), &config_dir);
        Ok(Self {
            observed: Arc::new(Mutex::new(HashMap::new())),
            recent_mutations: Arc::new(Mutex::new(Vec::new())),
            protected_backups: Arc::new(Mutex::new(HashSet::new())),
            backup_policy: BackupRetentionPolicy::default(),
            sandbox: SandboxPolicy::from_config_and_env(&policy.sandbox)
                .with_config_dir(config_dir.clone()),
            bg_shells: Arc::new(BgShellManager::new()),
            hooks,
            mcp: gate.honored(trust::MCP_FILE).clone(),
            trust_notice: gate.notice(),
            permissions: PermissionRules::new(&policy.permissions),
            read_only: false,
            config_dir,
            root,
        })
    }

    /// A workspace rooted at `root` (a worktree or scratch copy) that runs
    /// under this workspace's rules: the same hooks, permission rules, sandbox
    /// policy and user configuration directory. Its observed-file and undo state is its own,
    /// and its own `.builder` configuration is never honored, so only what
    /// this workspace already enforces applies.
    pub fn child_at(&self, root: &Path) -> Result<Self> {
        let mut child = Self::build(
            root,
            &Gate::unread(root)?,
            &self.config_dir,
            WorkspacePolicy::none(),
        )?
        .with_hooks(self.hooks.clone())
        .with_permission_rules(self.permissions.clone())
        .with_sandbox(self.sandbox.clone());
        child.read_only = self.read_only;
        Ok(child)
    }

    /// Builder's user configuration directory.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// The workspace's `.builder/mcp.json` as the trust gate read and honored
    /// it, for [`crate::mcp::McpManager::from_paths`]: absent unless trusted.
    pub fn honored_mcp(&self) -> &Gated {
        &self.mcp
    }

    /// Startup notices for the user: ignored untrusted configuration, and a
    /// hooks file that failed to load (which blocks every tool call).
    pub fn notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        if let Some(notice) = &self.trust_notice {
            notices.push(notice.clone());
        }
        if let Some(error) = self.hooks.load_error() {
            notices.push(format!(
                "Hooks configuration is invalid, so every tool call is refused until it is fixed: {error}"
            ));
        }
        notices
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Configure the bounded retention policy for `.builder/backups/`.
    pub fn with_backup_policy(mut self, policy: BackupRetentionPolicy) -> Self {
        self.backup_policy = policy;
        self
    }

    /// Drain and return file mutations captured since the previous call.
    pub fn take_mutations(&self) -> Vec<FileMutationRecord> {
        let mut guard = self
            .recent_mutations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    /// Update the set of backup paths currently referenced by durable turn
    /// checkpoints so automatic pruning never evicts them.
    pub fn set_protected_backups(&self, protected: HashSet<String>) {
        *self
            .protected_backups
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = protected;
    }

    /// Prune oldest unreferenced backups under `.builder/backups/` using the
    /// workspace's configured retention policy.
    pub fn prune_backups(&self, protected: &HashSet<String>) -> Result<BackupPruneStats> {
        self.prune_backups_with_policy(self.backup_policy, protected)
    }

    /// Prune oldest unreferenced backups under `.builder/backups/` using an
    /// explicit retention policy.
    pub fn prune_backups_with_policy(
        &self,
        policy: BackupRetentionPolicy,
        protected: &HashSet<String>,
    ) -> Result<BackupPruneStats> {
        backups::prune_backups_with_policy(&self.root, policy, protected)
    }

    /// Remove a path from the in-memory observed SHA-256 cache (e.g. after undo).
    pub fn forget_observed(&self, path: &Path) {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
    }

    /// Create a pre-change backup snapshot of an existing workspace-relative file
    /// under `.builder/backups/` and return `(relative_backup_path, before_sha256)`.
    /// Enforces workspace containment, symlink safety, sensitive-path policy, and
    /// the 2 MiB file size bound.
    pub fn create_file_backup(&self, relative_path: &str) -> Result<(String, String)> {
        let resolved = self.validate_restore_target(relative_path)?;
        let _lock = self.write_lock()?;
        let meta = std::fs::symlink_metadata(&resolved)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "Refusing to back up a symlink: {relative_path}"
        );
        ensure!(meta.is_file(), "Not a regular file: {relative_path}");
        ensure!(
            meta.len() <= MAX_FILE,
            "Existing file exceeds 2 MiB; refusing an unbounded backup"
        );
        let bytes = std::fs::read(&resolved)?;
        let before_sha256 = builder_core::memory::digest(&bytes);
        let (_, backup_rel) = backups::create_backup(&self.root, &resolved)?;
        Ok((backup_rel, before_sha256))
    }

    /// Validate that a workspace-relative path for restoration/deletion stays
    /// strictly within `self.root` with no traversal, protected metadata,
    /// sensitive path, or symlink escape anywhere in the path or its target.
    pub fn validate_restore_target(&self, relative_path: &str) -> Result<PathBuf> {
        ensure!(
            !relative_path.is_empty(),
            "Restore target path cannot be empty"
        );
        let rel_path = Path::new(relative_path);
        ensure!(
            !rel_path.is_absolute(),
            "Restore target path must be relative to the workspace: {relative_path}"
        );
        for component in rel_path.components() {
            match component {
                Component::Normal(_) | Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!("Restore target path escapes the workspace: {relative_path}");
                }
            }
        }
        let joined = self.root.join(rel_path);
        verify_no_symlink_ancestors(&self.root, &joined)?;
        let resolved = self.resolve(relative_path)?;
        ensure!(
            resolved.starts_with(&self.root),
            "Restore target escapes the workspace: {relative_path}"
        );
        Ok(resolved)
    }

    /// Atomically restore `relative_path` to exact `bytes` under the workspace
    /// write lock without creating a new backup or recording a forward mutation.
    ///
    /// Returns a warning when the file was replaced but the directory entry
    /// could not be flushed to disk: the content is applied, so it is not an
    /// error, which would leave a changed file the caller never recorded.
    pub fn restore_file_bytes(&self, relative_path: &str, bytes: &[u8]) -> Result<Option<String>> {
        ensure!(bytes.len() as u64 <= MAX_FILE, "Restore exceeds 2 MiB");
        let resolved = self.validate_restore_target(relative_path)?;
        let _lock = self.write_lock()?;
        if let Some(parent) = resolved.parent()
            && !parent.exists()
        {
            ensure!(
                parent.starts_with(&self.root),
                "Parent directory escapes the workspace"
            );
            verify_no_symlink_ancestors(&self.root, parent)?;
            std::fs::create_dir_all(parent)?;
            let canonical_parent = parent.canonicalize()?;
            ensure!(
                canonical_parent.starts_with(&self.root),
                "Created parent directory escapes the workspace"
            );
        }
        let tmp = resolved.with_file_name(format!(".builder-undo-{}.tmp", uuid::Uuid::new_v4()));
        let write_res =
            (|| -> Result<Option<String>> {
                let mut file = std::fs::File::options()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)?;
                if resolved.exists() {
                    let meta = std::fs::symlink_metadata(&resolved)?;
                    ensure!(
                        !meta.file_type().is_symlink(),
                        "Refusing to restore over a symlink"
                    );
                    file.set_permissions(meta.permissions())?;
                }
                file.write_all(bytes)?;
                file.sync_all()?;
                Ok(builder_core::atomic_file::replace_file(&tmp, &resolved)?.map(|error| {
                format!(
                    "`{}` was restored but its directory could not be flushed to disk: {error}",
                    resolved.display()
                )
            }))
            })();
        if write_res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        let warning = write_res?;
        self.remember(&resolved, builder_core::memory::digest(bytes));
        Ok(warning)
    }

    /// Delete a file that was newly created during an undone turn. Returns
    /// `Ok(true)` if the file was deleted, or `Ok(false)` if it was already absent.
    pub fn remove_created_file(&self, relative_path: &str) -> Result<bool> {
        let resolved = self.validate_restore_target(relative_path)?;
        let _lock = self.write_lock()?;
        match std::fs::symlink_metadata(&resolved) {
            Ok(meta) => {
                ensure!(
                    !meta.file_type().is_symlink(),
                    "Refusing to delete a symlink during undo"
                );
                ensure!(
                    meta.is_file(),
                    "Refusing to delete non-file path during undo: {relative_path}"
                );
                std::fs::remove_file(&resolved)?;
                self.forget_observed(&resolved);
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.forget_observed(&resolved);
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Configure the optional OS sandbox policy used for `shell` and `shell_bg`.
    pub fn with_sandbox(mut self, policy: SandboxPolicy) -> Self {
        self.sandbox = policy;
        self
    }

    pub fn sandbox(&self) -> &SandboxPolicy {
        &self.sandbox
    }

    /// Configure the `PreToolUse` / `PostToolUse` hook runner for this workspace.
    pub fn with_hooks(mut self, hooks: HookRunner) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn hooks(&self) -> &HookRunner {
        &self.hooks
    }

    /// Enforce rules that were already built, as for a workspace that runs
    /// under another's.
    pub fn with_permission_rules(mut self, rules: PermissionRules) -> Self {
        self.permissions = rules;
        self
    }

    /// The deny and ask rules every tool call in this workspace answers to.
    pub fn permissions(&self) -> &PermissionRules {
        &self.permissions
    }

    /// Access the workspace's bounded background shell manager.
    pub fn bg_shells(&self) -> &BgShellManager {
        &self.bg_shells
    }

    /// Resolve a workspace-relative path for normal workspace read/write access.
    ///
    /// Supports non-existent intermediate parent directories (for `write_file`
    /// auto-`mkdir`) while enforcing:
    /// - no symlink escape or dangling symlinks anywhere in the chain,
    /// - no escape outside `self.root`,
    /// - no access to `.git` or `.builder` internals,
    /// - no access to sensitive secret/credential files (`.env`, private keys, etc.).
    pub fn resolve(&self, relative: &str) -> Result<PathBuf> {
        let path = self.root.join(relative);
        let resolved = if path.exists() {
            path.canonicalize()?
        } else {
            // Do not permit a dangling symlink to redirect a future write.
            ensure!(
                std::fs::symlink_metadata(&path).is_err(),
                "Dangling symlink is not allowed"
            );
            resolve_nonexistent_path(&self.root, &path)?
        };
        ensure!(
            resolved.starts_with(&self.root),
            "Path escapes the workspace"
        );
        let rel = resolved.strip_prefix(&self.root)?;
        ensure!(
            !rel.components().any(|c| {
                c.as_os_str().to_str().is_some_and(|name| {
                    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".builder")
                })
            }) && !builder_core::config::trust::is_gated_path(rel)
                && !builder_core::config::trust::is_protected_git_path(rel),
            "Builder metadata and .git internals are protected"
        );
        ensure!(
            !policy::is_sensitive_path(rel),
            "Access denied: '{}' is a protected secret/credential file and cannot be accessed under normal workspace permissions",
            rel.display()
        );
        ensure!(
            !policy::is_user_config_path(&resolved, &self.config_dir),
            "Access denied: '{}' is inside Builder's configuration directory, which holds credentials and the trusted-workspace list",
            rel.display()
        );
        Ok(resolved)
    }

    /// Whether the workspace-relative `relative` is a secret or credential
    /// file, or inside Builder's configuration directory, so that whole-tree
    /// walks (search, listing, indexing, snapshots) skip it as [`Self::resolve`]
    /// refuses it.
    pub(crate) fn is_protected(&self, relative: &Path) -> bool {
        policy::is_sensitive_path(relative)
            || policy::is_user_config_path(&self.root.join(relative), &self.config_dir)
    }

    /// Like [`Self::resolve`], but additionally permits read-only access to
    /// spilled tool output artifacts under `.builder/tool-outputs/<id>.log`.
    fn resolve_for_read(&self, relative: &str) -> Result<PathBuf> {
        if let Some(spill_path) = spill::resolve_spill_read(&self.root, relative)? {
            return Ok(spill_path);
        }
        self.resolve(relative)
    }

    pub fn source_hash(&self, path: &str) -> Result<String> {
        Ok(builder_core::memory::digest(
            self.read(&self.resolve(path)?)?.as_bytes(),
        ))
    }

    pub(crate) fn files(&self, glob: Option<&str>) -> Result<Vec<PathBuf>> {
        let matcher = glob
            .map(|s| Glob::new(s).map(|g| g.compile_matcher()))
            .transpose()?;
        let mut files = vec![];
        for entry in WalkBuilder::new(&self.root)
            .hidden(true)
            .require_git(false)
            .follow_links(false)
            // Sorted entries make the file cap below keep the same files every run.
            .sort_by_file_path(|a, b| a.cmp(b))
            .build()
        {
            let entry = entry?;
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let relative = entry.path().strip_prefix(&self.root)?;
            if self.is_protected(relative) {
                continue;
            }
            if matcher.as_ref().is_none_or(|m| m.is_match(relative)) {
                files.push(relative.to_path_buf());
            }
            if files.len() >= MAX_WALKED_FILES {
                break;
            }
        }
        files.sort();
        Ok(files)
    }

    pub(crate) fn read(&self, path: &Path) -> Result<String> {
        ensure!(path.is_file(), "Not a regular file");
        // Judged by content, before the size limit, so a large screenshot is
        // told apart from a large text file.
        let mut file = std::fs::File::open(path).context("Cannot open source file")?;
        // A single read may return fewer bytes than there are, so read to the
        // end of what tells an image from text, or to the end of the file.
        let mut head = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(&mut file, builder_core::image::SNIFF_BYTES),
            &mut head,
        )
        .context("Cannot open source file")?;
        if let Some(media_type) = builder_core::image::media_type(&head) {
            let kind = media_type.trim_start_matches("image/").to_ascii_uppercase();
            anyhow::bail!(
                "This file is a {kind} image (a PNG, JPEG, GIF or WebP image), which cannot be read as text. The user can attach it to their message so you can see it."
            );
        }
        ensure!(file.metadata()?.len() <= MAX_FILE, "File exceeds 2 MiB");
        // The same handle, with the bytes already read put back in front.
        let rest = std::io::Read::chain(&head[..], file);
        let mut content = String::new();
        std::io::Read::read_to_string(&mut std::io::Read::take(rest, MAX_FILE + 1), &mut content)
            .context("Cannot read file as UTF-8")?;
        ensure!(content.len() as u64 <= MAX_FILE, "File exceeds 2 MiB");
        Ok(content)
    }

    pub(crate) fn write(
        &self,
        path: &Path,
        content: &str,
        expected: Option<&str>,
    ) -> Result<String> {
        ensure!(content.len() as u64 <= MAX_FILE, "Write exceeds 2 MiB");
        if path.exists() {
            ensure!(path.is_file(), "Not a regular file");
            ensure!(
                std::fs::metadata(path)?.len() <= MAX_FILE,
                "Existing file exceeds 2 MiB; refusing an unbounded read or backup"
            );
        }
        // Lock-free fast path: identical content needs neither the write lock
        // (which creates `.builder/`) nor a prior read of the file.
        if path.exists() && std::fs::read(path)? == content.as_bytes() {
            self.remember(path, builder_core::memory::digest(content.as_bytes()));
            return Ok(format!(
                "UNCHANGED: {} already has the requested contents; no file was written",
                path.display()
            ));
        }
        ensure!(
            !path.exists() || expected.is_some(),
            "Existing file has not been read in this workspace; refusing to overwrite it. Read the current file and retry."
        );
        let _lock = self.write_lock()?;
        let mut backup: Option<(PathBuf, String)> = None;
        let mut before_sha256: Option<String> = None;
        let existed = path.exists();
        if existed {
            ensure!(path.is_file(), "Not a regular file");
            ensure!(
                std::fs::metadata(path)?.len() <= MAX_FILE,
                "Existing file exceeds 2 MiB; refusing an unbounded backup"
            );
            let current = std::fs::read(path)?;
            let current_hash = builder_core::memory::digest(&current);
            ensure!(
                expected.is_some_and(|hash| hash == current_hash),
                "File changed since it was read (or has not been read in this workspace); refusing to overwrite newer contents. Read the current file and retry."
            );
            before_sha256 = Some(current_hash);
            backup = Some(backups::create_backup(&self.root, path)?);
        }
        if !existed {
            ensure!(
                expected.is_none(),
                "File was removed since it was read; refusing to recreate it"
            );
            // Auto-create missing parent directories strictly inside workspace root.
            if let Some(parent) = path.parent()
                && !parent.exists()
            {
                ensure!(
                    parent.starts_with(&self.root),
                    "Parent directory escapes the workspace"
                );
                verify_no_symlink_ancestors(&self.root, parent)?;
                std::fs::create_dir_all(parent)?;
                let canonical_parent = parent.canonicalize()?;
                ensure!(
                    canonical_parent.starts_with(&self.root),
                    "Created parent directory escapes the workspace"
                );
            }
        }
        let tmp = path.with_file_name(format!(".builder-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> Result<Option<std::io::Error>> {
            let mut file = std::fs::File::options()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            if path.exists() {
                file.set_permissions(std::fs::metadata(path)?.permissions())?;
            }
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            if path.exists() {
                let now = std::fs::read(path)?;
                ensure!(
                    expected.is_some_and(|hash| hash == builder_core::memory::digest(&now)),
                    "File changed during write; refusing to overwrite newer contents"
                );
            } else {
                ensure!(
                    expected.is_none(),
                    "File was removed during write; refusing to recreate it"
                );
            }
            Ok(builder_core::atomic_file::replace_file(&tmp, path)?)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
            if let Some((backup_abs, _)) = &backup {
                let _ = std::fs::remove_file(backup_abs);
            }
        }
        let flush_warning = result?;
        let after_sha256 = builder_core::memory::digest(content.as_bytes());
        self.remember(path, after_sha256.clone());
        let backup_rel = backup.as_ref().map(|(_, rel)| rel.clone());
        if let Ok(rel) = path.strip_prefix(&self.root) {
            let relative_path = rel.to_string_lossy().replace('\\', "/");
            self.recent_mutations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(FileMutationRecord {
                    relative_path,
                    existed,
                    backup_path: backup_rel.clone(),
                    before_sha256,
                    after_sha256,
                });
        }
        if backup_rel.is_some() {
            let mut protected = self
                .protected_backups
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(rel) = &backup_rel {
                protected.insert(rel.clone());
            }
            let _ = backups::prune_backups_with_policy(&self.root, self.backup_policy, &protected);
        }
        Ok(format!(
            "Wrote {} bytes to {}.{}{}",
            content.len(),
            path.display(),
            backup
                .map(|(p, _)| format!(" Backup: {}", p.display()))
                .unwrap_or_default(),
            flush_warning
                .map(|error| format!(
                    " Warning: the directory entry could not be flushed to disk, so the write may not survive a crash: {error}"
                ))
                .unwrap_or_default()
        ))
    }

    fn remember(&self, path: &Path, hash: String) {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), hash);
    }

    fn observed_hash(&self, path: &Path) -> Option<String> {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .cloned()
    }

    fn write_lock(&self) -> Result<std::fs::File> {
        let metadata = self.root.join(".builder");
        if let Ok(meta) = std::fs::symlink_metadata(&metadata) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Builder metadata cannot be a symlink"
            );
        }
        std::fs::create_dir_all(&metadata)?;
        let lock_path = metadata.join("write.lock");
        if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Write lock cannot be a symlink"
            );
        }
        // Advisory lock shared by Builder processes; unrelated editors do not
        // participate, so the destination is also rechecked before rename.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        file.lock_exclusive()?;
        Ok(file)
    }

    /// A bounded, numbered range. Limits shape the result instead of
    /// rejecting it: a model that asks for too much still gets the part that
    /// fits and the exact next range, never an empty retry round.
    fn read_range(
        &self,
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<String> {
        let resolved = self.resolve_for_read(path)?;
        let content = self.read(&resolved)?;
        self.remember(&resolved, builder_core::memory::digest(content.as_bytes()));
        // Redact the whole text before splitting it into lines, so a secret
        // spanning lines (a PEM block) cannot slip through. Redaction keeps
        // the line count, so numbers stay truthful for later edits.
        let shown_content = redact::redact_secrets(&content);
        let total_lines = content.lines().count();
        // One approximate location is enough to begin: a lone start_line
        // reads forward from it, a lone end_line reads the chunk ending at
        // it, and out-of-range ends clamp to the file.
        let start = match (start_line, end_line) {
            (Some(start), _) => start,
            (None, Some(end)) => end.saturating_sub(MAX_READ_LINES - 1).max(1),
            (None, None) => 1,
        };
        ensure!(
            start > 0,
            "Invalid line range: start_line must be at least 1"
        );
        if let Some(end) = end_line {
            ensure!(
                end >= start,
                "Invalid line range: end_line {end} is before start_line {start}"
            );
        }
        let mut header = format!(
            "File: {} · {total_lines} total lines · {} bytes\nSource-SHA256: {}\nLine format: number|source. Everything after the first | is exact source indentation; omit the number and | when editing.",
            serde_json::to_string(path)?,
            content.len(),
            builder_core::memory::digest(content.as_bytes())
        );
        if total_lines == 0 {
            return Ok(format!("{header}\n[empty file]"));
        }
        if start > total_lines {
            return Ok(format!(
                "{header}\n[start_line {start} is beyond the last line {total_lines}; no lines returned. Use a start_line between 1 and {total_lines}]"
            ));
        }
        let mut end = end_line.unwrap_or(total_lines).min(total_lines);
        let mut notes: Vec<String> = Vec::new();
        let whole_request = start_line.is_none() && end_line.is_none();
        if whole_request && (total_lines > WHOLE_FILE_LINES || content.len() > MAX_READ_OUTPUT) {
            header.push_str(&outline(path, &shown_content));
            end = end.min(WHOLE_FILE_LINES);
            notes.push(
                "large file: this whole-file request returns only its opening lines; choose the next range from the outline, code_search, or search instead of paging through the file"
                    .to_owned(),
            );
        }
        if start > 1 {
            notes.push(format!("lines 1–{} precede this range", start - 1));
        }
        if end - start + 1 > MAX_READ_LINES {
            end = start + MAX_READ_LINES - 1;
            notes.push(format!(
                "requested range exceeds {MAX_READ_LINES} lines; showing {start}–{end}"
            ));
        }
        // Fill the byte budget line by line; notes are short and reserved.
        let budget = MAX_READ_OUTPUT.saturating_sub(header.len() + READ_NOTE_RESERVE);
        let mut body = String::new();
        let mut shown = start - 1;
        for (index, line) in shown_content
            .lines()
            .enumerate()
            .skip(start - 1)
            .take(end - start + 1)
        {
            let numbered = format!("{:>5}|{line}", index + 1);
            let cost = numbered.len() + usize::from(!body.is_empty());
            if body.len() + cost > budget {
                if shown < start {
                    // A single minified or generated line: show its head.
                    body.push_str(&truncate_bytes(&numbered, budget.saturating_sub(1)));
                    shown = index + 1;
                    notes.push(format!(
                        "line {shown} exceeds the {MAX_READ_OUTPUT}-byte output budget and was cut at …; that line is not exact source, so use search to locate the needed part"
                    ));
                } else {
                    notes.push(format!(
                        "{MAX_READ_OUTPUT}-byte output budget reached; showing {start}–{shown}"
                    ));
                }
                break;
            }
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&numbered);
            shown = index + 1;
        }
        if shown < total_lines {
            notes.push(format!(
                "lines {}–{total_lines} remain; continue with start_line={}",
                shown + 1,
                shown + 1
            ));
        }
        let mut output = header;
        output.push('\n');
        output.push_str(&body);
        if !notes.is_empty() {
            output.push_str(&format!("\n[{}]", notes.join("; ")));
        }
        Ok(output)
    }

    fn search_files(
        &self,
        query: &str,
        glob: Option<&str>,
        is_regex: bool,
        case_insensitive: bool,
        context_lines: usize,
    ) -> Result<String> {
        ensure!(!query.is_empty(), "Search query cannot be empty");
        ensure!(
            context_lines <= MAX_SEARCH_CONTEXT_LINES,
            "context_lines must be at most {MAX_SEARCH_CONTEXT_LINES}"
        );

        let matcher = if is_regex {
            Some(
                RegexBuilder::new(query)
                    .case_insensitive(case_insensitive)
                    .size_limit(1 << 20)
                    .build()
                    .context("Invalid search regex")?,
            )
        } else if case_insensitive {
            Some(
                RegexBuilder::new(&regex::escape(query))
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .build()
                    .context("Invalid search query")?,
            )
        } else {
            None
        };

        let mut all_rows: Vec<String> = Vec::new();
        let mut inline_rows: Vec<String> = Vec::new();
        let mut match_count = 0usize;
        let mut hit_spill_cap = false;

        'files: for relative in self.files(glob)? {
            let Ok(content) = self.read(&self.root.join(&relative)) else {
                continue;
            };
            // Match against what the model may see: a pattern can neither find
            // text inside a redacted secret nor reveal that it exists.
            let content = redact::redact_secrets(&content);
            let lines: Vec<&str> = content.lines().collect();
            let mut matched_indices: Vec<usize> = Vec::new();
            for (idx, line) in lines.iter().enumerate() {
                let is_match = match &matcher {
                    Some(re) => re.is_match(line),
                    None => line.contains(query),
                };
                if is_match {
                    matched_indices.push(idx);
                    match_count += 1;
                    if match_count >= MAX_SEARCH_SPILL_MATCHES {
                        hit_spill_cap = true;
                        break;
                    }
                }
            }
            if matched_indices.is_empty() {
                continue;
            }

            let rel_disp = relative.display();
            if context_lines == 0 {
                for idx in matched_indices {
                    let row = format!(
                        "{rel_disp}:{}: {}",
                        idx + 1,
                        truncate(lines[idx].to_owned(), 1000)
                    );
                    if inline_rows.len() < MAX_SEARCH_MATCHES {
                        inline_rows.push(row.clone());
                    }
                    all_rows.push(row);
                }
            } else {
                let match_set: BTreeSet<usize> = matched_indices.iter().copied().collect();
                let mut included: BTreeSet<usize> = BTreeSet::new();
                for &m in &matched_indices {
                    let lo = m.saturating_sub(context_lines);
                    let hi = (m + context_lines).min(lines.len().saturating_sub(1));
                    for i in lo..=hi {
                        included.insert(i);
                    }
                }
                let mut prev: Option<usize> = None;
                let mut matches_in_inline =
                    inline_rows.iter().filter(|r| !r.starts_with("--")).count();
                for idx in included {
                    if let Some(p) = prev
                        && idx > p + 1
                    {
                        all_rows.push("--".to_owned());
                        if matches_in_inline < MAX_SEARCH_MATCHES * (2 * context_lines + 1) {
                            inline_rows.push("--".to_owned());
                        }
                    }
                    let sep = if match_set.contains(&idx) { ':' } else { '-' };
                    let row = format!(
                        "{rel_disp}{sep}{}{sep} {}",
                        idx + 1,
                        truncate(lines[idx].to_owned(), 1000)
                    );
                    all_rows.push(row.clone());
                    if matches_in_inline < MAX_SEARCH_MATCHES * (2 * context_lines + 1) {
                        inline_rows.push(row);
                        matches_in_inline += 1;
                    }
                    prev = Some(idx);
                }
            }

            if hit_spill_cap {
                all_rows.push(format!(
                    "[capped at {MAX_SEARCH_SPILL_MATCHES} matches; narrow the query or glob]"
                ));
                break 'files;
            }
        }

        let full_joined = all_rows.join("\n");
        if full_joined.len() > SPILL_THRESHOLD_BYTES
            && let Ok(Some(spilled)) = spill::maybe_spill(
                &self.root,
                "search",
                &full_joined,
                SPILL_THRESHOLD_BYTES,
                MAX_SEARCH_OUTPUT,
            )
        {
            return Ok(spilled.excerpt);
        }

        if match_count > MAX_SEARCH_MATCHES {
            inline_rows.push(format!(
                "[limited to {MAX_SEARCH_MATCHES} matches ({match_count} found); narrow the query or glob]"
            ));
        }
        Ok(truncate(inline_rows.join("\n"), MAX_SEARCH_OUTPUT))
    }

    /// Side-effect-free inspection, judged against the `[permissions]` rules
    /// like every other entry to the workspace. Synchronous and
    /// self-contained, so several may run at once on blocking threads.
    pub fn inspect(&self, action: &Action) -> Result<String> {
        self.enforce(action, None)?;
        self.inspect_enforced(action)
    }

    /// [`Self::inspect`] for an action [`Self::enforce`] has already judged.
    fn inspect_enforced(&self, action: &Action) -> Result<String> {
        let output = match action {
            Action::ListFiles { glob } => {
                let files = self.files(glob.as_deref())?;
                let mut out = files
                    .iter()
                    .take(1000)
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                if files.len() > 1000 {
                    out.push_str("\n[limited to 1000 files; narrow the glob]");
                }
                out
            }
            Action::ReadFile {
                path,
                start_line,
                end_line,
            } => self.read_range(path, *start_line, *end_line)?,
            Action::Search {
                query,
                glob,
                regex,
                case_insensitive,
                context_lines,
            } => self.search_files(
                query,
                glob.as_deref(),
                *regex,
                *case_insensitive,
                *context_lines,
            )?,
            _ => bail!("Not a workspace inspection"),
        };
        Ok(truncate(output, MAX_OUTPUT))
    }

    /// Run the `PreToolUse` hooks for `action`, failing with the blocking
    /// hook's reason. This is the single hook gate every tool call passes
    /// before it runs, whatever the tool: the application calls it once per
    /// call at dispatch, and [`Self::execute`] calls it for direct callers. It
    /// does not judge the `[permissions]` rules, because the application asks
    /// the user about an ask after the hooks: a shell command meets them where
    /// it runs ([`Self::execute_gated`]).
    pub async fn gate(&self, action: &Action) -> Result<()> {
        if self.hooks.is_empty() {
            return Ok(());
        }
        let ctx = self.hook_context(action);
        if let PreToolDecision::Block { hook, reason } =
            self.hooks.run_pre_tool_use(&self.root, &ctx).await
        {
            bail!("Blocked by PreToolUse hook '{hook}': {reason}");
        }
        Ok(())
    }

    /// Enforce the `[permissions]` rules on `action`, gate it, then run it. An
    /// action that is denied, or that needs asking about, is refused: a direct
    /// caller has nobody to ask. No `PostToolUse` hook runs here; the
    /// application runs them once per call ([`Self::post_tool_use`]).
    pub async fn execute(&self, action: &Action) -> Result<String> {
        self.enforce(action, None)?;
        self.gate(action).await?;
        self.run_gated(action).await
    }

    /// Run an action that already passed [`Self::gate`].
    ///
    /// The `[permissions]` rules are judged here, at the one place every
    /// action passes on its way to running, so no caller can skip them: not the
    /// agent, not `research` (verify, candidate_test and candidate_apply run
    /// their commands and edits through here), not a worktree child. A deny
    /// refuses the action. So does an ask, because this caller has not been
    /// answered by anyone; a caller that asked the user and was told yes uses
    /// [`Self::execute_approved`].
    pub async fn execute_gated(&self, action: &Action) -> Result<String> {
        self.enforce(action, None)?;
        self.run_gated(action).await
    }

    /// [`Self::execute_gated`] for a call the user was asked about and
    /// approved ([`UserApproval`]). A deny still refuses it.
    pub async fn execute_approved(
        &self,
        action: &Action,
        approval: UserApproval,
    ) -> Result<String> {
        self.enforce(action, Some(&approval))?;
        self.run_gated(action).await
    }

    /// Judge `action` against `[permissions]`: the tool rules for every action
    /// and the command rules for a shell command. Reading is never put to the
    /// user, so an ask about a read is not one (`config validate` warns about
    /// such an entry), though a deny refuses it.
    fn enforce(&self, action: &Action, approval: Option<&UserApproval>) -> Result<()> {
        if self.read_only && action.risk() != Risk::Read {
            bail!(
                "This workspace view is read-only; {} was not run",
                action.tool_name()
            );
        }
        match self.permissions.verdict(action) {
            Verdict::Pass => Ok(()),
            Verdict::Ask(_) if approval.is_some() || action.risk() == Risk::Read => Ok(()),
            Verdict::Ask(reason) => bail!(
                "NEEDS APPROVAL: {reason}. It is running where nobody can be asked, so it was not run. Do not retry it or work around it; choose a different action or ask the user."
            ),
            Verdict::Deny(reason) => bail!(
                "DENIED: {reason}. The user's configuration refuses this in every approval mode. Do not retry it or work around it."
            ),
        }
    }

    async fn run_gated(&self, action: &Action) -> Result<String> {
        self.execute_inner(action).await.map_err(redact_error)
    }

    /// Run the `PostToolUse` hooks for a call that ran, and return the feedback
    /// to append to its result, if any hook spoke. `succeeded` says whether the
    /// call worked: a hook without `run_on_error` is skipped when it did not. This is the
    /// other half of [`Self::gate`]: the application calls it once per call,
    /// whatever the tool, so no tool family is left without it.
    pub async fn post_tool_use(
        &self,
        action: &Action,
        succeeded: bool,
        output: &str,
    ) -> Option<String> {
        if self.hooks.is_empty() {
            return None;
        }
        let ctx = self.hook_context(action);
        let post = self
            .hooks
            .run_post_tool_use(&self.root, &ctx, succeeded, output)
            .await;
        HookRunner::format_post_feedback(&post)
    }

    /// `output` followed by the `feedback` of [`Self::post_tool_use`]. The
    /// output is shortened to make room, so the feedback the model must act on
    /// is never cut and the whole stays within the output limit.
    pub fn with_post_feedback(output: String, feedback: &str) -> String {
        let feedback = truncate(feedback.to_owned(), MAX_OUTPUT / 2);
        let room = MAX_OUTPUT.saturating_sub(feedback.len() + 2);
        format!("{}\n\n{feedback}", truncate(output, room))
    }

    /// Hook metadata for `action`, with its target path in the normalized
    /// workspace-relative form that `path_globs` match.
    fn hook_context(&self, action: &Action) -> HookContext {
        let arguments = serde_json::to_value(action)
            .ok()
            .and_then(|v| v.get("arguments").cloned())
            .unwrap_or(serde_json::Value::Null);
        HookContext {
            tool_name: action.tool_name().to_owned(),
            path: action.target_path().map(|path| self.hook_path(path)),
            arguments,
        }
    }

    /// `path` as [`Self::resolve`] sees it (symlinks followed, `.` and `..`
    /// folded), relative to the root. A path `resolve` refuses (the call will
    /// fail anyway, or it is a spill artifact) is folded lexically instead.
    fn hook_path(&self, path: &str) -> String {
        let relative = match self.resolve(path) {
            Ok(resolved) => resolved,
            Err(_) => {
                // An absolute `path` replaces the root in `join`.
                let mut folded = PathBuf::new();
                for component in self.root.join(path).components() {
                    match component {
                        Component::CurDir => {}
                        Component::ParentDir => {
                            folded.pop();
                        }
                        other => folded.push(other.as_os_str()),
                    }
                }
                folded
            }
        };
        let relative = relative.strip_prefix(&self.root).unwrap_or(&relative);
        relative.to_string_lossy().replace('\\', "/")
    }

    async fn execute_inner(&self, action: &Action) -> Result<String> {
        let output = match action {
            Action::ListFiles { .. } | Action::ReadFile { .. } | Action::Search { .. } => {
                return self.inspect_enforced(action);
            }
            Action::Subagent { .. } => bail!("Subagents require the application runtime"),
            Action::Research { .. }
            | Action::CodeSearch { .. }
            | Action::MemorySearch { .. }
            | Action::MemoryGet { .. }
            | Action::MemoryUpsert { .. }
            | Action::MemoryForget { .. } => {
                bail!("Memory actions require the application memory runtime")
            }
            Action::TodoWrite { todos } => {
                todos.validate()?;
                todos.receipt()
            }
            Action::WriteFile { path, content } => {
                let resolved = self.resolve(path)?;
                let expected = self.observed_hash(&resolved);
                self.write(&resolved, content, expected.as_deref())?
            }
            Action::EditFile { path, old, new } => {
                let path = self.resolve(path)?;
                let expected = self.observed_hash(&path);
                let content = self.read(&path)?;
                self.write(
                    &path,
                    &replace(&content, old, new, false)?,
                    expected.as_deref(),
                )?
            }
            Action::MultiEdit { path, edits } => {
                ensure!(
                    (1..=crate::MAX_EDITS).contains(&edits.len()),
                    "multi_edit takes 1–{} edits",
                    crate::MAX_EDITS
                );
                let path = self.resolve(path)?;
                let expected = self.observed_hash(&path);
                let mut content = self.read(&path)?;
                for (index, edit) in edits.iter().enumerate() {
                    content = replace(&content, &edit.old, &edit.new, edit.replace_all).map_err(
                        |error| {
                            anyhow::anyhow!(
                                "Edit {} of {} failed, so none were applied: {error:#}",
                                index + 1,
                                edits.len()
                            )
                        },
                    )?;
                }
                self.write(&path, &content, expected.as_deref())?
            }
            Action::ApplyPatch { path, patch, edits } => match (patch.as_deref(), edits.as_deref())
            {
                (Some(diff), None) => {
                    let resolved = self.resolve(path)?;
                    let content = self.read(&resolved)?;
                    let outcome = patch::apply_unified_diff(&content, diff)?;
                    let expected = self.observed_hash(&resolved);
                    let receipt = self.write(&resolved, &outcome.content, expected.as_deref())?;
                    format_patch_receipt(receipt, &outcome)
                }
                (None, Some(line_edits)) => {
                    let resolved = self.resolve(path)?;
                    let content = self.read(&resolved)?;
                    let outcome = patch::apply_line_edits(&content, line_edits)?;
                    let expected = self.observed_hash(&resolved);
                    let receipt = self.write(&resolved, &outcome.content, expected.as_deref())?;
                    format_patch_receipt(receipt, &outcome)
                }
                (Some(_), Some(_)) => {
                    bail!("apply_patch accepts either `patch` or `edits`, not both")
                }
                (None, None) => {
                    bail!(
                        "apply_patch requires either `patch` (unified diff) or `edits` (line-anchored edits)"
                    )
                }
            },
            Action::Shell {
                command,
                timeout_secs,
            } => shell::run(&self.root, command, *timeout_secs, &self.sandbox).await?,
            Action::ShellBg { command } => {
                let info = self.bg_shells.start(&self.root, command, &self.sandbox)?;
                format!(
                    "Started background job {} (pid: {}, command: {}). Use shell_logs(id=\"{}\") to inspect output and shell_stop(id=\"{}\") to terminate it.",
                    info.id,
                    info.pid.map_or_else(|| "unknown".into(), |p| p.to_string()),
                    redact::redact_secrets(&info.command),
                    info.id,
                    info.id,
                )
            }
            Action::ShellLogs { id, tail_lines } => self.bg_shells.logs(id, *tail_lines)?,
            Action::ShellStop { id } => self.bg_shells.stop(id).await?,
            Action::ReadSkill { .. } | Action::McpTool { .. } => {
                bail!("Extension tools require the application runtime")
            }
        };
        Ok(truncate(output, MAX_OUTPUT))
    }
}

/// Error text can quote file content (an edit hint, a patch mismatch preview,
/// line-edit verification), so it is redacted like any other output. Typed
/// shell failures already carry redacted output and keep their type.
fn redact_error(error: anyhow::Error) -> anyhow::Error {
    if error.downcast_ref::<ShellFailure>().is_some() {
        return error;
    }
    match redact::redact_secrets(&format!("{error:#}")) {
        std::borrow::Cow::Borrowed(_) => error,
        std::borrow::Cow::Owned(text) => anyhow::anyhow!(text),
    }
}

fn format_patch_receipt(receipt: String, outcome: &patch::PatchOutcome) -> String {
    if outcome.fuzzy_hunks > 0 {
        format!(
            "{receipt} (applied {} hunk(s), {} with fuzzy offset)",
            outcome.hunks_applied, outcome.fuzzy_hunks
        )
    } else {
        format!("{receipt} (applied {} hunk(s))", outcome.hunks_applied)
    }
}

/// Resolve a non-existent path inside `root` by walking up to the deepest
/// existing ancestor (rejecting any dangling symlink along the way),
/// canonicalizing that ancestor, and re-attaching the remaining normal
/// components (rejecting `..` or absolute/prefix components in the tail).
fn resolve_nonexistent_path(root: &Path, path: &Path) -> Result<PathBuf> {
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path.to_path_buf();
    while !cursor.exists() {
        ensure!(
            std::fs::symlink_metadata(&cursor).is_err(),
            "Dangling symlink is not allowed"
        );
        let name = cursor
            .file_name()
            .context("Missing filename or invalid path")?
            .to_os_string();
        missing_tail.push(name);
        cursor = cursor
            .parent()
            .context("Path escapes the workspace")?
            .to_path_buf();
    }

    let mut canonical = cursor.canonicalize()?;
    ensure!(canonical.starts_with(root), "Path escapes the workspace");

    for part in missing_tail.into_iter().rev() {
        let p = Path::new(&part);
        let mut comps = p.components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(normal)), None) => canonical.push(normal),
            _ => bail!("Invalid path component"),
        }
    }
    Ok(canonical)
}

fn verify_no_symlink_ancestors(root: &Path, dir: &Path) -> Result<()> {
    let mut cursor = dir.to_path_buf();
    while cursor != root {
        if let Ok(meta) = std::fs::symlink_metadata(&cursor) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Symlink ancestor is not allowed when creating directories"
            );
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent.to_path_buf();
    }
    Ok(())
}

/// Replace exact text: once and uniquely, or every occurrence when `all`.
/// A failed match returns a diagnostic anchor, never a fuzzy replacement.
fn replace(content: &str, old: &str, new: &str, all: bool) -> Result<String> {
    ensure!(!old.is_empty(), "Old text cannot be empty");
    ensure!(
        old != new,
        "Old and new text are identical; file unchanged. Propose an actual change or report the existing result."
    );
    let matches = content.matches(old).count();
    if all && matches > 0 {
        return Ok(content.replace(old, new));
    }
    if matches == 1 {
        return Ok(content.replacen(old, new, 1));
    }
    let mut hint = String::new();
    if matches == 0
        && let Some(anchor) = old.lines().find(|line| !line.trim().is_empty())
    {
        let mut candidates = content
            .lines()
            .enumerate()
            .filter(|(_, line)| line.trim() == anchor.trim());
        if let Some((index, _)) = candidates.next()
            && candidates.next().is_none()
        {
            let snippet = content
                .lines()
                .skip(index)
                .take(8)
                .map(str::to_owned)
                .collect::<Vec<_>>()
                .join("\n");
            hint = format!(
                " A possible first-line anchor is at line {}. Current source, without line-number prefixes:\n{}",
                index + 1,
                truncate(snippet, 2048)
            );
        }
    }
    let expectation = if all {
        "Old text must match at least once"
    } else {
        "Old text must match exactly once"
    };
    let uniqueness = if matches > 1 {
        " Add surrounding lines to make it unique, or set replace_all when every occurrence should change."
    } else {
        ""
    };
    bail!(
        "{expectation}; found {matches} matches. File unchanged. Preserve source indentation and actual newlines in old/new; do not copy line-number prefixes. Use a unique exact block.{uniqueness}{hint}"
    )
}

/// Declarations with line numbers for a file too large to read whole. Rows
/// use `L<line> <name>` so they are never mistaken for numbered source.
fn outline(path: &str, content: &str) -> String {
    let entries = crate::code_index::outline(Path::new(path), content);
    if entries.is_empty() {
        return String::new();
    }
    let mut text = String::from("\nOutline (line and declaration; read a range with start_line):");
    let mut shown = 0;
    for (line, symbol) in &entries {
        let row = format!("\n L{line} {symbol}");
        if shown == OUTLINE_ENTRIES || text.len() + row.len() > OUTLINE_BYTES {
            break;
        }
        text.push_str(&row);
        shown += 1;
    }
    if shown < entries.len() {
        text.push_str(&format!(
            "\n [outline shows {shown} of {} declarations; use search for others]",
            entries.len()
        ));
    }
    text
}

fn truncate(mut text: String, limit: usize) -> String {
    if text.len() > limit {
        let marker = "\n[output truncated]";
        text.truncate(text.floor_char_boundary(limit.saturating_sub(marker.len())));
        text.push_str(marker);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_cap_keeps_the_first_files_in_path_order() {
        let temp = tempfile::tempdir().unwrap();
        // Directory order is arbitrary on most filesystems, so a walk that is not
        // sorted keeps an arbitrary subset of these.
        let total = MAX_WALKED_FILES + 50;
        for i in 0..total {
            std::fs::write(temp.path().join(format!("f{i:05}.txt")), "").unwrap();
        }
        let files = Workspace::unenforced(temp.path())
            .unwrap()
            .files(None)
            .unwrap();
        let expected: Vec<PathBuf> = (0..MAX_WALKED_FILES)
            .map(|i| PathBuf::from(format!("f{i:05}.txt")))
            .collect();
        assert_eq!(files, expected);
    }

    #[test]
    fn a_file_shorter_than_a_signature_is_read_whole_and_an_image_is_named() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(temp.path()).unwrap();
        std::fs::write(temp.path().join("tiny.txt"), "hi\n").unwrap();
        assert_eq!(
            workspace.read(&temp.path().join("tiny.txt")).unwrap(),
            "hi\n"
        );
        // A WebP gives its size 30 bytes in, past what one short read may return.
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0".to_vec();
        webp.extend([0; 4]);
        webp.extend([9, 0, 0, 19, 0, 0]);
        std::fs::write(temp.path().join("w.dat"), webp).unwrap();
        let error = workspace.read(&temp.path().join("w.dat")).unwrap_err();
        assert!(error.to_string().contains("WEBP image"), "{error}");
        // Text that merely begins like a GIF is read as text.
        std::fs::write(temp.path().join("t.txt"), "GIF89a is a format\n").unwrap();
        assert_eq!(
            workspace.read(&temp.path().join("t.txt")).unwrap(),
            "GIF89a is a format\n"
        );
    }
}
