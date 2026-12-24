use crate::{
    Action, Risk,
    extensions::hooks::{HookContext, HookRunner, PreToolDecision},
    security::permission_rules::{PermissionRules, UserApproval, Verdict},
    security::redact,
    security::sandbox::SandboxPolicy,
};
use anyhow::{Context, Result, bail, ensure};
use builder_config::{Config, Gate, Gated, PermissionsConfig, SandboxConfig, trust};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Write,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

mod backups;
mod bg_shell;
pub mod diagnostics;
mod edit;
pub mod hashline;
mod patch;
mod paths;
mod policy;
mod read;
mod shell;
mod spill;

pub use backups::{
    BACKUPS_REL_DIR, BackupPruneStats, BackupRetentionPolicy, DEFAULT_MAX_BACKUP_BYTES,
    DEFAULT_MAX_BACKUP_COUNT, FileMutationRecord, validate_backup_path,
};
pub use bg_shell::{BgJobInfo, BgJobStatus, BgShellManager};
pub use patch::{FileEdit, MAX_PATCH_EDITS};
pub use policy::is_sensitive_path;
pub(crate) use read::{NO_FILES, NO_MATCHES};
#[cfg(unix)]
pub(crate) use shell::ProcessGroup;
pub use shell::{ShellFailure, ShellFailureKind};
pub(crate) use spill::maybe_spill;
pub use spill::{SPILL_THRESHOLD_BYTES, SpilledOutput};

use edit::{format_patch_receipt, replace_with_note};
use paths::verify_no_symlink_ancestors;

/// Largest file the file tools write, edit, back up or restore (reads stream
/// files of any size).
pub const MAX_FILE: u64 = 2 * 1024 * 1024;
const MAX_OUTPUT: usize = 32 * 1024;

#[derive(Clone)]
pub struct Workspace {
    root: PathBuf,
    observed: Arc<Mutex<HashMap<PathBuf, String>>>,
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
    /// [`builder_config::location::directory`]). File tools refuse it
    /// and the sandbox hides it.
    config_dir: PathBuf,
}

/// What an action returned, and the file mutations it made, including those
/// made before it failed: a tool that errors after writing still changed the
/// file. See [`Workspace::execute_recorded`].
pub struct Recorded {
    pub result: Result<String>,
    pub mutations: Vec<FileMutationRecord>,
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
            &builder_config::location::directory(None)?,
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
            &builder_config::location::directory(None)?,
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
        let root = dunce::canonicalize(root).context("Workspace does not exist")?;
        ensure!(root.is_dir(), "Workspace must be a directory");
        ensure!(
            gate.root() == root,
            "The trust gate was read for {}, not for {}",
            gate.root().display(),
            root.display()
        );
        let config_dir = paths::canonicalize_existing_prefix(config_dir);
        let hooks = HookRunner::load_for_workspace(gate.honored(trust::HOOKS_FILE), &config_dir);
        Ok(Self {
            observed: Arc::new(Mutex::new(HashMap::new())),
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
    /// it, for [`crate::extensions::mcp::McpManager::from_paths`]: absent unless trusted.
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

    /// The file contents the model working here has seen: each file it read
    /// or wrote, with the SHA-256 of the contents it saw. A session keeps them
    /// across processes ([`Self::restore_observed`]).
    pub fn observed(&self) -> BTreeMap<PathBuf, String> {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(path, hash)| (path.clone(), hash.clone()))
            .collect()
    }

    /// Replace what counts as seen with `saved`, as [`Self::observed`] gave it
    /// to the session. Paths outside this workspace are dropped. Restoring is
    /// safe: a write still needs the file to hold exactly what was seen, so a
    /// file changed since then is refused until it is read again. A new
    /// conversation restores nothing: its model has seen no file.
    pub fn restore_observed(&self, saved: BTreeMap<PathBuf, String>) {
        let mut observed = self.observed.lock().unwrap_or_else(|e| e.into_inner());
        observed.clear();
        observed.extend(
            saved
                .into_iter()
                .filter(|(path, _)| path.starts_with(&self.root)),
        );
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
        let before_sha256 = builder_core::domain::memory::digest(&bytes);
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
            let canonical_parent = dunce::canonicalize(parent)?;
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
                Ok(builder_config::files::atomic_file::replace_file(&tmp, &resolved)?.map(|error| {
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
        self.remember(&resolved, builder_core::domain::memory::digest(bytes));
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

    /// Run the `PreToolUse` hooks for `action`, failing with the blocking
    /// hook's reason. This is the single hook gate every tool call passes
    /// before it runs, whatever the tool: the application calls it once per
    /// call at dispatch, and [`Self::execute`] calls it for direct callers. It
    /// does not judge the `[permissions]` rules, because the application asks
    /// the user about an ask after the hooks: a shell command meets them where
    /// it runs ([`Self::execute_recorded`]).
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
        self.run_gated(action).await.result
    }

    /// Run an action that already passed [`Self::gate`], and return the file
    /// mutations it made, including those made before it failed: a tool that
    /// errors after writing still changed the file.
    ///
    /// The `[permissions]` rules are judged here, at the one place every
    /// action passes on its way to running, so no caller can skip them: not the
    /// agent, not `research` (verify, candidate_test and candidate_apply run
    /// their commands and edits through here), not a worktree child. A deny
    /// refuses the action. So does an ask, because this caller has not been
    /// answered by anyone; a caller that asked the user and was told yes
    /// passes the [`UserApproval`] (a deny still refuses it).
    pub async fn execute_recorded(
        &self,
        action: &Action,
        approval: Option<UserApproval>,
    ) -> Recorded {
        match self.enforce(action, approval.as_ref()) {
            Ok(()) => self.run_gated(action).await,
            Err(error) => Recorded {
                result: Err(error),
                mutations: Vec::new(),
            },
        }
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

    async fn run_gated(&self, action: &Action) -> Recorded {
        let mut mutations = Vec::new();
        let result = self
            .execute_inner(action, &mut mutations)
            .await
            .map_err(redact_error);
        Recorded { result, mutations }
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

    async fn execute_inner(
        &self,
        action: &Action,
        mutations: &mut Vec<FileMutationRecord>,
    ) -> Result<String> {
        let output = match action {
            Action::ListFiles { .. } | Action::ReadFile { .. } | Action::Search { .. } => {
                return self.inspect_enforced(action);
            }
            Action::Subagent { .. } => bail!("Subagents require the application runtime"),
            Action::ReviewReport { .. } => bail!("review_report requires the application runtime"),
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
                let before_muts = mutations.len();
                let receipt =
                    self.record_write(&resolved, content, expected.as_deref(), mutations)?;
                self.append_post_edit_diagnostics(
                    receipt,
                    &resolved,
                    content,
                    mutations.len() > before_muts,
                )
                .await
            }
            Action::EditFile {
                path,
                old,
                new,
                replace_all,
                start_anchor,
                end_anchor,
            } => {
                let path = self.resolve(path)?;
                let expected = self.observed_hash(&path);
                let content = self.read_bounded(&path, Some(MAX_FILE))?;
                let (updated, match_note) = if start_anchor.is_some() || end_anchor.is_some() {
                    let file_edit = FileEdit {
                        start_anchor: start_anchor.clone(),
                        end_anchor: end_anchor.clone(),
                        old: (!old.is_empty()).then_some(old.clone()),
                        new: new.clone(),
                        replace_all: replace_all.unwrap_or(false),
                        ..FileEdit::default()
                    };
                    (patch::apply_edits(&content, &[file_edit])?.content, None)
                } else {
                    let outcome =
                        replace_with_note(&content, old, new, replace_all.unwrap_or(false))?;
                    (outcome.content, outcome.match_note)
                };
                let before_muts = mutations.len();
                let mut receipt =
                    self.record_write(&path, &updated, expected.as_deref(), mutations)?;
                if mutations.len() > before_muts
                    && let Some(note) = match_note
                {
                    receipt.push_str(&format!(" ({note})"));
                }
                self.append_post_edit_diagnostics(
                    receipt,
                    &path,
                    &updated,
                    mutations.len() > before_muts,
                )
                .await
            }
            Action::MultiEdit { path, edits } => {
                ensure!(
                    (1..=crate::MAX_EDITS).contains(&edits.len()),
                    "multi_edit takes 1–{} edits",
                    crate::MAX_EDITS
                );
                let path = self.resolve(path)?;
                let expected = self.observed_hash(&path);
                let content =
                    patch::apply_edits(&self.read_bounded(&path, Some(MAX_FILE))?, edits)?.content;
                let before_muts = mutations.len();
                let receipt = self.record_write(&path, &content, expected.as_deref(), mutations)?;
                self.append_post_edit_diagnostics(
                    receipt,
                    &path,
                    &content,
                    mutations.len() > before_muts,
                )
                .await
            }
            Action::ApplyPatch { path, patch, edits } => match (patch.as_deref(), edits.as_deref())
            {
                (Some(diff), None) => {
                    let resolved = self.resolve(path)?;
                    let content = self.read_bounded(&resolved, Some(MAX_FILE))?;
                    let outcome = patch::apply_unified_diff(&content, diff)?;
                    let expected = self.observed_hash(&resolved);
                    let before_muts = mutations.len();
                    let receipt = self.record_write(
                        &resolved,
                        &outcome.content,
                        expected.as_deref(),
                        mutations,
                    )?;
                    let receipt = format_patch_receipt(receipt, &outcome);
                    self.append_post_edit_diagnostics(
                        receipt,
                        &resolved,
                        &outcome.content,
                        mutations.len() > before_muts,
                    )
                    .await
                }
                (None, Some(line_edits)) => {
                    let resolved = self.resolve(path)?;
                    let content = self.read_bounded(&resolved, Some(MAX_FILE))?;
                    let outcome = patch::apply_edits(&content, line_edits)?;
                    let expected = self.observed_hash(&resolved);
                    let before_muts = mutations.len();
                    let receipt = self.record_write(
                        &resolved,
                        &outcome.content,
                        expected.as_deref(),
                        mutations,
                    )?;
                    let receipt = format_patch_receipt(receipt, &outcome);
                    self.append_post_edit_diagnostics(
                        receipt,
                        &resolved,
                        &outcome.content,
                        mutations.len() > before_muts,
                    )
                    .await
                }
                (Some(_), Some(_)) => {
                    bail!("apply_patch accepts either `patch` or `edits`, not both")
                }
                (None, None) => {
                    bail!(
                        "apply_patch requires either `patch` (unified diff) or `edits` (by text or by line)"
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
            Action::PhaseHandoff { .. } => {
                bail!("Phase handoff tools require the agent runtime")
            }
        };
        Ok(truncate(output, MAX_OUTPUT))
    }

    async fn append_post_edit_diagnostics(
        &self,
        receipt: String,
        resolved: &Path,
        content: &str,
        changed: bool,
    ) -> String {
        if !changed {
            return receipt;
        }
        match diagnostics::collect_post_edit_diagnostics(&self.root, resolved, content).await {
            Some(diag) => format!("{receipt}\n\n{diag}"),
            None => receipt,
        }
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

fn truncate(text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    builder_core::text::clip_marked(&text, limit, "\n[output truncated]").into_owned()
}
