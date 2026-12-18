//! RAII git worktree isolation manager for write-capable subagents and
//! concurrent per-session workspace isolation.
//!
//! Each [`IsolatedWorktree`] checks out a detached worktree under
//! `<repo_root>/.builder/worktrees/<uuid>` at the repository's current `HEAD`,
//! never creating branches or touching the parent working tree. All child `git`
//! processes run with a scrubbed environment (`builder_tools::security::env::scrubbed_env`)
//! and `GIT_TERMINAL_PROMPT=0`. Dropping an [`IsolatedWorktree`] guarantees
//! synchronous removal and metadata pruning so zero orphan worktrees leak on
//! error, timeout, cancellation, or panic. A process that ends without
//! dropping one (a crash, a kill) leaves it behind; each worktree holds an
//! owner lock for as long as it lives, and the next worktree made in the
//! repository removes those whose lock nobody holds.

use anyhow::{Context, Result};
use builder_tools::security::env::scrubbed_env;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    path::{Component, Path, PathBuf},
    process::Command,
};
use uuid::Uuid;

/// Relative directory under the repository root where isolated worktrees live.
pub const WORKTREES_REL_DIR: &str = ".builder/worktrees";

/// Structured error returned by git worktree isolation operations.
#[derive(Debug)]
pub enum WorktreeError {
    /// Target workspace is not inside a git work tree.
    NotAGitRepository(PathBuf),
    /// Git repository has no commits yet (`HEAD` cannot be resolved).
    EmptyRepository(PathBuf),
    /// A `git` subprocess failed with a non-zero exit status.
    GitCommandFailed {
        command: String,
        status: Option<i32>,
        stderr: String,
    },
    /// Applying worktree changes back to the parent was refused because the
    /// parent repository or one of the target files drifted since worktree creation.
    ParentDrift { path: String, reason: String },
    /// A changed path in the worktree failed safety validation (e.g. traversal or `.git`).
    UnsafePath { path: String, reason: String },
    /// Validation refused these files, so nothing was written. Every refused
    /// file is listed, each with the reason it alone would have been refused.
    Refused(Vec<(String, anyhow::Error)>),
    /// Filesystem I/O failure.
    Io(std::io::Error),
}

impl fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAGitRepository(path) => write!(
                f,
                "Workspace {} is not inside a git repository; worktree isolation requires a git repository",
                path.display()
            ),
            Self::EmptyRepository(path) => write!(
                f,
                "Git repository {} has no commits (HEAD is unborn); commit at least once before using worktree isolation",
                path.display()
            ),
            Self::GitCommandFailed {
                command,
                status,
                stderr,
            } => write!(
                f,
                "git command `{command}` failed (exit {}): {}",
                status.map_or_else(|| "unknown".into(), |code| code.to_string()),
                stderr.trim()
            ),
            Self::ParentDrift { path, reason } => write!(
                f,
                "Refused to apply worktree changes because parent drifted at `{path}`: {reason}"
            ),
            Self::UnsafePath { path, reason } => {
                write!(f, "Refused unsafe worktree path `{path}`: {reason}")
            }
            Self::Refused(files) => {
                f.write_str("Refused to apply worktree changes; nothing was written. Refused:")?;
                for (path, error) in files {
                    write!(f, "\n- `{path}`: {error:#}")?;
                }
                Ok(())
            }
            Self::Io(err) => write!(f, "Worktree I/O error: {err}"),
        }
    }
}

impl std::error::Error for WorktreeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for WorktreeError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Classification of a file change recorded inside an [`IsolatedWorktree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
}

impl FileChangeKind {
    pub fn short_code(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
        }
    }
}

impl fmt::Display for FileChangeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.short_code())
    }
}

/// One repository-relative file change observed inside an [`IsolatedWorktree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub kind: FileChangeKind,
}

impl fmt::Display for ChangedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.kind.short_code(), self.path)
    }
}

/// Pre- and post-apply checkpoint metadata recorded for one file applied from
/// an isolated worktree into the parent workspace, so `/undo` can revert it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFileCheckpoint {
    pub path: String,
    pub existed: bool,
    pub backup_path: Option<String>,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
}

/// What [`IsolatedWorktree::apply_to_parent`] did, including when it stopped
/// early. A failure never discards what was already applied, so the caller can
/// always report exactly what changed.
#[derive(Debug, Default)]
pub struct ApplyOutcome {
    /// Files fully applied to the parent, in order. Each one's undo record was
    /// handed to the apply's `record` callback before the next file started.
    pub applied: Vec<ChangedFile>,
    /// Things that went wrong with a file that was applied nonetheless.
    pub warnings: Vec<String>,
    /// Why the apply stopped. When set, `applied` lists what happened first:
    /// empty after a refusal, a prefix of the changes after a failure partway
    /// through.
    pub error: Option<anyhow::Error>,
}

/// Factory and maintenance handle for isolated git worktrees in a repository.
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    workspace_rel: PathBuf,
}

impl WorktreeManager {
    /// Validate that `workspace_root` lies inside a git work tree with a valid
    /// `HEAD` commit and return a manager scoped to that repository.
    pub fn new(workspace_root: &Path) -> Result<Self> {
        let canonical = dunce::canonicalize(workspace_root)
            .map_err(WorktreeError::Io)
            .with_context(|| format!("Workspace {} does not exist", workspace_root.display()))?;
        let (repo_root, _) = validate_git_repo(&canonical)?;
        let workspace_rel = canonical
            .strip_prefix(&repo_root)
            .unwrap_or_else(|_| Path::new(""))
            .to_path_buf();
        Ok(Self {
            repo_root,
            workspace_rel,
        })
    }

    /// Canonical root of the parent git repository.
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Create a fresh detached [`IsolatedWorktree`] under `.builder/worktrees/<uuid>`.
    pub fn create(&self) -> Result<IsolatedWorktree> {
        IsolatedWorktree::create_with_rel(&self.repo_root, &self.workspace_rel, None)
    }

    /// Run `git worktree prune` against the repository to clear any stale metadata.
    pub fn prune(&self) -> Result<()> {
        let output = git_command(&self.repo_root)
            .args(["worktree", "prune"])
            .output()
            .map_err(WorktreeError::Io)?;
        if !output.status.success() {
            return Err(WorktreeError::GitCommandFailed {
                command: "git worktree prune".into(),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }
            .into());
        }
        Ok(())
    }
}

/// The lock on `.builder/worktrees/<id>.lock`, held by the process that owns
/// worktree `<id>` for as long as it lives. The operating system releases it
/// when that process ends, however it ends.
#[derive(Debug)]
struct OwnerLock {
    file: File,
    path: PathBuf,
}

impl OwnerLock {
    fn open(path: PathBuf) -> std::io::Result<(File, PathBuf)> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        Ok((file, path))
    }

    /// Hold the lock for a worktree about to be made.
    fn hold(path: PathBuf) -> std::io::Result<Self> {
        let (file, path) = Self::open(path)?;
        file.lock()?;
        Ok(Self { file, path })
    }

    /// The lock, when no live process holds it.
    fn claim(path: PathBuf) -> std::io::Result<Option<Self>> {
        let (file, path) = Self::open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file, path })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    fn release(self) {
        drop(self.file);
        let _ = fs::remove_file(&self.path);
    }
}

/// Remove the worktrees under `.builder/worktrees` whose owner lock no live
/// process holds: their process ended without removing them. A worktree with
/// no lock file was made before owners were kept and is left alone, as it may
/// belong to an older Builder that is still running.
fn remove_orphans(repo: &Path) {
    let dir = repo.join(WORKTREES_REL_DIR);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let ids: BTreeSet<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            Some(
                name.strip_suffix(".lock")
                    .map_or(name.clone(), str::to_owned),
            )
        })
        .collect();
    let mut removed = false;
    for id in ids {
        let lock = dir.join(format!("{id}.lock"));
        if !lock.exists() {
            continue;
        }
        let Ok(Some(owner)) = OwnerLock::claim(lock) else {
            continue;
        };
        let worktree = dir.join(&id);
        if worktree.exists() {
            let _ = git_command(repo)
                .args(["worktree", "remove", "--force"])
                .arg(&worktree)
                .output();
            let _ = fs::remove_dir_all(&worktree);
        }
        owner.release();
        removed = true;
    }
    if removed {
        let _ = git_command(repo).args(["worktree", "prune"]).output();
    }
}

/// An isolated detached git worktree owned with RAII cleanup semantics.
///
/// Created at `<repo_root>/.builder/worktrees/<uuid>` via `git worktree add --detach`.
/// Dropping the guard removes the worktree directory and prunes git's worktree
/// metadata so no orphan worktrees leak on errors, panics, or cancellation.
#[derive(Debug)]
pub struct IsolatedWorktree {
    id: String,
    repo_root: PathBuf,
    worktree_path: PathBuf,
    workspace_rel: PathBuf,
    base_commit: String,
    cleaned_up: bool,
    owner: Option<OwnerLock>,
}

impl IsolatedWorktree {
    /// Validate `workspace_root` is inside a git repository and create a new
    /// detached isolated worktree under `<repo_root>/.builder/worktrees/<uuid>`.
    pub fn create(workspace_root: &Path) -> Result<Self> {
        let manager = WorktreeManager::new(workspace_root)?;
        manager.create()
    }

    /// Like [`Self::create`], but checked out at `commit` (any revision git
    /// resolves to a commit the repository already has) instead of `HEAD`.
    pub fn create_at(workspace_root: &Path, commit: &str) -> Result<Self> {
        let manager = WorktreeManager::new(workspace_root)?;
        Self::create_with_rel(&manager.repo_root, &manager.workspace_rel, Some(commit))
    }

    fn create_with_rel(
        repo_root: &Path,
        workspace_rel: &Path,
        commit: Option<&str>,
    ) -> Result<Self> {
        let (canonical_repo, head) = validate_git_repo(repo_root)?;
        let base_commit = match commit {
            None => head,
            Some(revision) => {
                let spec = format!("{revision}^{{commit}}");
                let out = run_git_checked(
                    &canonical_repo,
                    &["rev-parse", "--verify", "--quiet", &spec],
                    &format!("git rev-parse --verify {spec}"),
                )?;
                String::from_utf8_lossy(&out).trim().to_owned()
            }
        };
        remove_orphans(&canonical_repo);
        let id = Uuid::new_v4().to_string();
        let worktrees_dir = canonical_repo.join(WORKTREES_REL_DIR);
        fs::create_dir_all(&worktrees_dir).map_err(WorktreeError::Io)?;
        let worktree_path = worktrees_dir.join(&id);
        // Held before the worktree exists, so no other process takes it for
        // an orphan.
        let owner =
            OwnerLock::hold(worktrees_dir.join(format!("{id}.lock"))).map_err(WorktreeError::Io)?;

        let output = git_command(&canonical_repo)
            .args(["worktree", "add", "--detach"])
            .arg(&worktree_path)
            .arg(&base_commit)
            .output()
            .map_err(WorktreeError::Io)?;

        if !output.status.success() {
            // Best-effort cleanup of empty worktrees parent directory on failure.
            let _ = fs::remove_dir_all(&worktree_path);
            owner.release();
            let _ = fs::remove_dir(&worktrees_dir);
            return Err(WorktreeError::GitCommandFailed {
                command: format!(
                    "git worktree add --detach {} {}",
                    worktree_path.display(),
                    base_commit
                ),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }
            .into());
        }

        let canonical_worktree =
            dunce::canonicalize(&worktree_path).unwrap_or_else(|_| worktree_path.clone());

        Ok(Self {
            id,
            repo_root: canonical_repo,
            worktree_path: canonical_worktree,
            workspace_rel: workspace_rel.to_path_buf(),
            base_commit,
            cleaned_up: false,
            owner: Some(owner),
        })
    }

    /// Unique identifier for this isolated worktree.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Root directory of the parent git repository.
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Root directory of the detached worktree checkout.
    pub fn path(&self) -> &Path {
        &self.worktree_path
    }

    /// Workspace directory inside the isolated worktree corresponding to the
    /// parent workspace (equal to [`Self::path`] when the workspace is the repo root).
    pub fn workspace_root(&self) -> PathBuf {
        if self.workspace_rel.as_os_str().is_empty() {
            self.worktree_path.clone()
        } else {
            self.worktree_path.join(&self.workspace_rel)
        }
    }

    /// Commit SHA from which this detached worktree was created.
    pub fn base_commit(&self) -> &str {
        &self.base_commit
    }

    /// Capture all files added, modified, or deleted inside this worktree
    /// relative to its baseline commit (including staged, unstaged, committed,
    /// and untracked files, while excluding internal `.builder/` runtime artifacts).
    pub fn changed_files(&self) -> Result<Vec<ChangedFile>> {
        let mut by_path: BTreeMap<String, FileChangeKind> = BTreeMap::new();

        // 1. Tracked changes relative to baseline commit (covers committed,
        //    staged, and unstaged edits/additions/deletions).
        let diff_out = run_git_checked(
            &self.worktree_path,
            &[
                "diff",
                "--no-renames",
                "--name-status",
                "-z",
                &self.base_commit,
            ],
            "git diff --no-renames --name-status -z",
        )?;
        let mut parts = diff_out.split(|&b| b == 0).filter(|part| !part.is_empty());
        while let Some(status_bytes) = parts.next() {
            let Some(path_bytes) = parts.next() else {
                break;
            };
            let status = String::from_utf8_lossy(status_bytes);
            let path = String::from_utf8_lossy(path_bytes).into_owned();
            if is_internal_builder_artifact(&path) {
                continue;
            }
            let kind = match status.chars().next() {
                Some('A') => FileChangeKind::Added,
                Some('D') => FileChangeKind::Deleted,
                _ => FileChangeKind::Modified,
            };
            by_path.insert(path, kind);
        }

        // 2. Untracked files via `git status --porcelain=v1 -z --untracked-files=all`.
        for path in self.untracked_files()? {
            by_path.entry(path).or_insert(FileChangeKind::Added);
        }

        Ok(by_path
            .into_iter()
            .map(|(path, kind)| ChangedFile { path, kind })
            .collect())
    }

    /// Capture a unified diff covering all tracked changes relative to the
    /// baseline commit plus synthetic unified diffs for all untracked files.
    pub fn diff(&self) -> Result<String> {
        let changes = self.changed_files()?;
        if changes.is_empty() {
            return Ok(String::new());
        }

        let untracked: BTreeSet<String> = self.untracked_files()?.into_iter().collect();
        let tracked_paths: Vec<&str> = changes
            .iter()
            .filter(|file| !untracked.contains(&file.path))
            .map(|file| file.path.as_str())
            .collect();

        let mut combined = String::new();
        if !tracked_paths.is_empty() {
            let mut cmd = git_command(&self.worktree_path);
            cmd.args(["diff", "--no-renames", &self.base_commit, "--"]);
            for path in &tracked_paths {
                cmd.arg(path);
            }
            let output = cmd.output().map_err(WorktreeError::Io)?;
            if !output.status.success() {
                return Err(WorktreeError::GitCommandFailed {
                    command: "git diff --no-renames".into(),
                    status: output.status.code(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                }
                .into());
            }
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
        }

        for path in &untracked {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            let full = self.worktree_path.join(path);
            if full.is_file() {
                let bytes = fs::read(&full).map_err(WorktreeError::Io)?;
                let mode = git_file_mode(&fs::metadata(&full).map_err(WorktreeError::Io)?);
                combined.push_str(&format_untracked_file_diff(path, mode, &bytes));
            }
        }

        Ok(combined)
    }

    /// Apply all changes captured in this worktree back to the parent
    /// repository through `workspace`, which must be the parent workspace.
    ///
    /// The apply has two phases. First every touched file is validated, and
    /// nothing is written until all of them pass: drift, path confinement
    /// (symlinks, `..`, absolute and protected paths), the workspace's own
    /// policy and size cap, and the `PreToolUse` hooks, which see each file as
    /// the `write_file` call it amounts to. Any refusal leaves the parent
    /// untouched and the error lists every file refused.
    ///
    /// Then each file is written on its own: its pre-apply backup is taken,
    /// its content is written through temp-and-rename, and its undo record is
    /// passed to `record` before the next file starts, so a crash partway
    /// leaves a record for every file already changed. If a write or `record`
    /// fails the apply stops there; nothing is rolled back.
    pub async fn apply_to_parent(
        &self,
        workspace: &builder_tools::Workspace,
        record: &mut dyn FnMut(&WorktreeFileCheckpoint) -> Result<()>,
    ) -> ApplyOutcome {
        let mut outcome = ApplyOutcome::default();
        let changes = match self.changed_files() {
            Ok(changes) => changes,
            Err(error) => {
                outcome.error = Some(error);
                return outcome;
            }
        };
        if changes.is_empty() {
            return outcome;
        }
        let planned = match self.validate_all(&changes, workspace).await {
            Ok(planned) => planned,
            Err(error) => {
                outcome.error = Some(error);
                return outcome;
            }
        };
        for (file, workspace_path) in changes.into_iter().zip(planned) {
            let checkpoint =
                match self.apply_file(&file, &workspace_path, workspace, &mut outcome.warnings) {
                    Ok(checkpoint) => checkpoint,
                    Err(error) => {
                        outcome.error =
                            Some(error.context(format!("Failed to apply `{}`", file.path)));
                        break;
                    }
                };
            let recorded = record(&checkpoint);
            let path = file.path.clone();
            outcome.applied.push(file);
            if let Err(error) = recorded {
                outcome.error = Some(error.context(format!(
                    "`{path}` was applied but its undo record could not be saved, so /undo will not restore it"
                )));
                break;
            }
        }
        outcome
    }

    /// Check every change before any is applied, and return each file's path
    /// relative to the parent workspace root, which is the path its undo
    /// record uses. A moved parent `HEAD` refuses everything at once; any
    /// other refusal is collected per file so all of them are reported.
    async fn validate_all(
        &self,
        changes: &[ChangedFile],
        workspace: &builder_tools::Workspace,
    ) -> Result<Vec<String>> {
        let parent_head = resolve_head(&self.repo_root)?;
        if parent_head != self.base_commit {
            return Err(WorktreeError::ParentDrift {
                path: "HEAD".into(),
                reason: format!(
                    "parent HEAD moved from {} to {}",
                    short_sha(&self.base_commit),
                    short_sha(&parent_head)
                ),
            }
            .into());
        }

        let mut workspace_paths = Vec::with_capacity(changes.len());
        let mut refused = Vec::new();
        for file in changes {
            match self.validate_file(file, workspace).await {
                Ok(workspace_path) => workspace_paths.push(workspace_path),
                Err(error) => refused.push((file.path.clone(), error)),
            }
        }
        if refused.is_empty() {
            Ok(workspace_paths)
        } else {
            Err(WorktreeError::Refused(refused).into())
        }
    }

    /// Everything that can be known about one change before it is applied.
    /// Returns the file's path relative to the parent workspace root.
    async fn validate_file(
        &self,
        file: &ChangedFile,
        workspace: &builder_tools::Workspace,
    ) -> Result<String> {
        validate_safe_relative_path(&file.path)?;
        validate_path_no_symlinks(&self.repo_root, &file.path, "parent")?;
        let parent_file = self.repo_root.join(&file.path);
        // A change outside the workspace root could not be undone.
        let workspace_path = parent_file
            .strip_prefix(workspace.root())
            .map_err(|_| WorktreeError::UnsafePath {
                path: file.path.clone(),
                reason: "outside the parent workspace, so /undo could not cover it".into(),
            })?
            .to_string_lossy()
            .replace('\\', "/");
        // The workspace's own containment and protected-path policy.
        workspace.validate_restore_target(&workspace_path)?;

        let mut hook_content = String::new();
        match file.kind {
            FileChangeKind::Added => {
                if parent_file.symlink_metadata().is_ok() {
                    return Err(WorktreeError::ParentDrift {
                        path: file.path.clone(),
                        reason: "file already exists in parent workspace".into(),
                    }
                    .into());
                }
            }
            FileChangeKind::Modified | FileChangeKind::Deleted => {
                self.verify_parent_matches_baseline(&file.path, &parent_file)?;
                // The backup that precedes the change is bounded.
                ensure_within_size_cap(&parent_file, "parent file")?;
            }
        }
        if file.kind != FileChangeKind::Deleted {
            validate_worktree_regular_file(&self.worktree_path, &file.path)?;
            let source = self.worktree_path.join(&file.path);
            ensure_within_size_cap(&source, "worktree file")?;
            hook_content = String::from_utf8_lossy(&fs::read(&source).map_err(WorktreeError::Io)?)
                .into_owned();
        }
        // A deletion is gated as the write that empties the file.
        workspace
            .gate(&builder_tools::Action::WriteFile {
                path: workspace_path.clone(),
                content: hook_content,
            })
            .await?;
        Ok(workspace_path)
    }

    /// Refuse when the parent has staged changes at `path` or its working-tree
    /// file differs from the baseline commit byte for byte.
    fn verify_parent_matches_baseline(&self, path: &str, parent_file: &Path) -> Result<()> {
        let staged = git_command(&self.repo_root)
            .args(["diff", "--cached", "--name-only", "--", path])
            .output()
            .map_err(WorktreeError::Io)?;
        if !staged.status.success() {
            return Err(WorktreeError::GitCommandFailed {
                command: format!("git diff --cached -- {path}"),
                status: staged.status.code(),
                stderr: String::from_utf8_lossy(&staged.stderr).into_owned(),
            }
            .into());
        }
        if !String::from_utf8_lossy(&staged.stdout).trim().is_empty() {
            return Err(WorktreeError::ParentDrift {
                path: path.into(),
                reason: "parent has staged changes for this file".into(),
            }
            .into());
        }

        let baseline = git_command(&self.repo_root)
            .args(["show", &format!("{}:{path}", self.base_commit)])
            .output()
            .map_err(WorktreeError::Io)?;
        if !baseline.status.success() {
            return Err(WorktreeError::ParentDrift {
                path: path.into(),
                reason: "baseline blob missing from parent repository".into(),
            }
            .into());
        }
        let parent_bytes = match fs::read(parent_file) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(WorktreeError::ParentDrift {
                    path: path.into(),
                    reason: "file was deleted in parent workspace".into(),
                }
                .into());
            }
            Err(err) => return Err(WorktreeError::Io(err).into()),
        };
        if parent_bytes != baseline.stdout && !self.cleans_to_baseline(path)? {
            return Err(WorktreeError::ParentDrift {
                path: path.into(),
                reason: "parent file has uncommitted modifications".into(),
            }
            .into());
        }
        Ok(())
    }

    /// Whether git, applying the checkout's line-ending and filter settings,
    /// would store the parent file as the baseline blob. Under `core.autocrlf`
    /// a clean Windows checkout holds CRLF while the blob holds LF.
    fn cleans_to_baseline(&self, path: &str) -> Result<bool> {
        let hash = |args: &[&str]| -> Result<Option<String>> {
            let out = git_command(&self.repo_root)
                .args(args)
                .output()
                .map_err(WorktreeError::Io)?;
            Ok(out
                .status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned()))
        };
        let stored = hash(&["hash-object", "--", path])?;
        let baseline = hash(&["rev-parse", &format!("{}:{path}", self.base_commit)])?;
        Ok(stored.is_some() && stored == baseline)
    }

    /// Apply one validated change to the parent and return its undo record.
    /// Fails without changing the file when the backup or the write fails.
    /// Matching the child's file mode is best effort: when it cannot be set the
    /// content is still applied and the failure is added to `warnings`.
    fn apply_file(
        &self,
        file: &ChangedFile,
        workspace_path: &str,
        workspace: &builder_tools::Workspace,
        warnings: &mut Vec<String>,
    ) -> Result<WorktreeFileCheckpoint> {
        // Re-verify parent symlink invariants immediately before mutation.
        validate_path_no_symlinks(&self.repo_root, &file.path, "parent")?;
        let parent_file = self.repo_root.join(&file.path);
        let worktree_file = self.worktree_path.join(&file.path);
        let backup = match file.kind {
            FileChangeKind::Added => None,
            FileChangeKind::Modified | FileChangeKind::Deleted => {
                Some(workspace.create_file_backup(workspace_path)?)
            }
        };
        let after_sha256 = match file.kind {
            FileChangeKind::Added | FileChangeKind::Modified => {
                let bytes = fs::read(&worktree_file).map_err(WorktreeError::Io)?;
                warnings.extend(workspace.restore_file_bytes(workspace_path, &bytes)?);
                let permissions = fs::metadata(&worktree_file).map(|meta| meta.permissions());
                if let Err(error) =
                    permissions.and_then(|mode| fs::set_permissions(&parent_file, mode))
                {
                    warnings.push(format!(
                        "`{}` was applied but its file mode could not be matched to the worktree's: {error}",
                        file.path
                    ));
                }
                Some(builder_core::domain::memory::digest(&bytes))
            }
            FileChangeKind::Deleted => {
                workspace.remove_created_file(workspace_path)?;
                None
            }
        };
        // The parent has not read this content, so it must not count as observed.
        workspace.forget_observed(&parent_file);
        let (backup_path, before_sha256) = match backup {
            Some((path, sha)) => (Some(path), Some(sha)),
            None => (None, None),
        };
        Ok(WorktreeFileCheckpoint {
            path: workspace_path.to_owned(),
            existed: backup_path.is_some(),
            backup_path,
            before_sha256,
            after_sha256,
        })
    }

    /// Explicitly remove the isolated worktree and prune git worktree metadata.
    /// Safe and idempotent to call before `Drop`.
    pub fn cleanup(&mut self) -> Result<()> {
        if self.cleaned_up {
            return Ok(());
        }
        self.cleaned_up = true;

        let remove_out = git_command(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.worktree_path)
            .output();

        // Always guarantee directory removal even if git worktree remove failed.
        let mut fs_err: Option<std::io::Error> = None;
        if self.worktree_path.exists()
            && let Err(err) = fs::remove_dir_all(&self.worktree_path)
        {
            fs_err = Some(err);
        }

        let prune_out = git_command(&self.repo_root)
            .args(["worktree", "prune"])
            .output();
        if let Some(owner) = self.owner.take() {
            owner.release();
        }

        // Remove `.builder/worktrees` only when empty so sibling concurrent
        // worktrees are never disturbed.
        let _ = fs::remove_dir(self.repo_root.join(WORKTREES_REL_DIR));

        if let Some(err) = fs_err {
            return Err(WorktreeError::Io(err).into());
        }
        if let Ok(out) = prune_out
            && !out.status.success()
        {
            return Err(WorktreeError::GitCommandFailed {
                command: "git worktree prune".into(),
                status: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }
            .into());
        }
        if let Ok(out) = remove_out
            && !out.status.success()
            && self.worktree_path.exists()
        {
            return Err(WorktreeError::GitCommandFailed {
                command: format!(
                    "git worktree remove --force {}",
                    self.worktree_path.display()
                ),
                status: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }
            .into());
        }
        Ok(())
    }

    fn untracked_files(&self) -> Result<Vec<String>> {
        let status_out = run_git_checked(
            &self.worktree_path,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
            "git status --porcelain=v1 -z --untracked-files=all",
        )?;
        let mut files = Vec::new();
        let mut iter = status_out
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty());
        while let Some(entry) = iter.next() {
            if entry.len() < 4 {
                continue;
            }
            let code = &entry[..2];
            // Renames/copies in porcelain v1 -z emit an extra NUL-terminated path.
            if matches!(code[0], b'R' | b'C') || matches!(code[1], b'R' | b'C') {
                let _ = iter.next();
            }
            if code == b"??" {
                let path = String::from_utf8_lossy(&entry[3..]).into_owned();
                if !is_internal_builder_artifact(&path) {
                    files.push(path);
                }
            }
        }
        files.sort();
        files.dedup();
        Ok(files)
    }
}

impl Drop for IsolatedWorktree {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env_clear()
        .envs(scrubbed_env())
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

fn run_git_checked(dir: &Path, args: &[&str], label: &str) -> Result<Vec<u8>> {
    let output = git_command(dir)
        .args(args)
        .output()
        .map_err(WorktreeError::Io)?;
    if !output.status.success() {
        return Err(WorktreeError::GitCommandFailed {
            command: label.into(),
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
        .into());
    }
    Ok(output.stdout)
}

fn validate_git_repo(path: &Path) -> Result<(PathBuf, String)> {
    let inside = git_command(path)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map_err(WorktreeError::Io)?;
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        return Err(WorktreeError::NotAGitRepository(path.to_path_buf()).into());
    }

    let toplevel = git_command(path)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(WorktreeError::Io)?;
    if !toplevel.status.success() {
        return Err(WorktreeError::NotAGitRepository(path.to_path_buf()).into());
    }
    let root_str = String::from_utf8_lossy(&toplevel.stdout).trim().to_owned();
    if root_str.is_empty() {
        return Err(WorktreeError::NotAGitRepository(path.to_path_buf()).into());
    }
    let repo_root = dunce::canonicalize(Path::new(&root_str)).map_err(WorktreeError::Io)?;

    let base_commit = resolve_head(&repo_root)?;
    Ok((repo_root, base_commit))
}

fn resolve_head(repo_root: &Path) -> Result<String> {
    let head = git_command(repo_root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .map_err(WorktreeError::Io)?;
    if !head.status.success() {
        return Err(WorktreeError::EmptyRepository(repo_root.to_path_buf()).into());
    }
    let sha = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    if sha.is_empty() {
        return Err(WorktreeError::EmptyRepository(repo_root.to_path_buf()).into());
    }
    Ok(sha)
}

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}

fn is_internal_builder_artifact(path: &str) -> bool {
    let normalized = path.trim_start_matches("./");
    normalized == ".builder"
        || normalized.starts_with(".builder/")
        || builder_config::trust::is_gated_path(Path::new(normalized))
}

fn validate_safe_relative_path(rel: &str) -> Result<()> {
    let path = Path::new(rel);
    if rel.is_empty() || path.is_absolute() {
        return Err(WorktreeError::UnsafePath {
            path: rel.into(),
            reason: "path must be a non-empty relative path".into(),
        }
        .into());
    }
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                if part == ".git" {
                    return Err(WorktreeError::UnsafePath {
                        path: rel.into(),
                        reason: "refusing to modify .git metadata".into(),
                    }
                    .into());
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(WorktreeError::UnsafePath {
                    path: rel.into(),
                    reason: "path traversal is not permitted".into(),
                }
                .into());
            }
            Component::CurDir => {}
        }
    }
    if is_internal_builder_artifact(rel) {
        return Err(WorktreeError::UnsafePath {
            path: rel.into(),
            reason: "internal .builder artifact cannot be applied".into(),
        }
        .into());
    }
    if builder_tools::is_sensitive_path(path) {
        return Err(WorktreeError::UnsafePath {
            path: rel.into(),
            reason: "protected secret/credential path cannot be applied".into(),
        }
        .into());
    }
    Ok(())
}

/// A file the apply reads or backs up must fit the workspace's file size cap,
/// so an oversize one is refused before anything is written.
fn ensure_within_size_cap(path: &Path, what: &str) -> Result<()> {
    let len = fs::metadata(path).map_err(WorktreeError::Io)?.len();
    anyhow::ensure!(
        len <= builder_tools::MAX_FILE,
        "{what} is {len} bytes, over the {} byte file size cap",
        builder_tools::MAX_FILE
    );
    Ok(())
}

/// The worktree-side source of an applied file must be a regular file reached
/// without a symlink.
fn validate_worktree_regular_file(worktree: &Path, rel: &str) -> Result<()> {
    validate_path_no_symlinks(worktree, rel, "worktree")?;
    let meta = fs::symlink_metadata(worktree.join(rel)).map_err(WorktreeError::Io)?;
    if meta.file_type().is_symlink() {
        return Err(WorktreeError::UnsafePath {
            path: rel.into(),
            reason: "refusing to apply symlink from isolated worktree".into(),
        }
        .into());
    }
    Ok(())
}

fn validate_path_no_symlinks(root: &Path, rel: &str, scope: &str) -> Result<()> {
    let mut cursor = root.to_path_buf();
    for component in Path::new(rel).components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(part) => {
                cursor.push(part);
                match fs::symlink_metadata(&cursor) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(WorktreeError::UnsafePath {
                                path: rel.into(),
                                reason: format!(
                                    "{scope} path contains symlink at `{}`",
                                    cursor.strip_prefix(root).unwrap_or(&cursor).display()
                                ),
                            }
                            .into());
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Err(err) => return Err(WorktreeError::Io(err).into()),
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(WorktreeError::UnsafePath {
                    path: rel.into(),
                    reason: "path traversal is not permitted".into(),
                }
                .into());
            }
        }
    }
    Ok(())
}

/// The git mode of a regular file: executable or not.
#[cfg(unix)]
fn git_file_mode(meta: &fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 != 0 {
        "100755"
    } else {
        "100644"
    }
}

#[cfg(not(unix))]
fn git_file_mode(_: &fs::Metadata) -> &'static str {
    "100644"
}

fn format_untracked_file_diff(path: &str, mode: &str, bytes: &[u8]) -> String {
    let mut out = format!(
        "diff --git a/{path} b/{path}\nnew file mode {mode}\n--- /dev/null\n+++ b/{path}\n"
    );
    if bytes.is_empty() {
        return out;
    }
    if bytes.contains(&0) {
        out.push_str(&format!("Binary files /dev/null and b/{path} differ\n"));
        return out;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        out.push_str(&format!("Binary files /dev/null and b/{path} differ\n"));
        return out;
    };
    let lines: Vec<&str> = text.lines().collect();
    out.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
    for line in &lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    if !text.ends_with('\n') {
        out.push_str("\\ No newline at end of file\n");
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_gated_file_is_an_internal_artifact_a_worktree_never_applies() {
        for file in builder_config::trust::gated_files() {
            assert!(super::is_internal_builder_artifact(file), "{file}");
            assert!(super::is_internal_builder_artifact(&format!("./{file}")));
        }
        assert!(!super::is_internal_builder_artifact("src/.builder.toml"));
        assert!(
            validate_safe_relative_path(".builder.toml").is_err(),
            "an apply of the root gated file must be refused"
        );
    }

    use super::*;

    fn init_git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "Builder Test")
                .env("GIT_AUTHOR_EMAIL", "test@builder.local")
                .env("GIT_COMMITTER_NAME", "Builder Test")
                .env("GIT_COMMITTER_EMAIL", "test@builder.local")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init"]);
        fs::write(dir.path().join("hello.txt"), "hello world\n").unwrap();
        fs::write(dir.path().join("keep.txt"), "unchanged\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "initial"]);
        dir
    }

    fn git_worktree_list(repo: &Path) -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn non_git_directory_returns_structured_not_a_git_repo_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = IsolatedWorktree::create(dir.path()).unwrap_err();
        let typed = err
            .downcast_ref::<WorktreeError>()
            .expect("expected typed WorktreeError");
        assert!(matches!(typed, WorktreeError::NotAGitRepository(_)));
        assert!(!dir.path().join(".builder").exists());
    }

    #[test]
    fn empty_git_repo_without_commits_returns_empty_repo_error() {
        let dir = tempfile::tempdir().unwrap();
        let out = Command::new("git")
            .current_dir(dir.path())
            .args(["init"])
            .output()
            .unwrap();
        assert!(out.status.success());

        let err = IsolatedWorktree::create(dir.path()).unwrap_err();
        let typed = err
            .downcast_ref::<WorktreeError>()
            .expect("expected typed WorktreeError");
        assert!(matches!(typed, WorktreeError::EmptyRepository(_)));
        assert!(!dir.path().join(".builder").exists());
    }

    #[test]
    fn a_worktree_whose_process_ended_is_removed_when_the_next_is_made() {
        let repo = init_git_repo();
        let worktrees = dunce::canonicalize(repo.path())
            .unwrap()
            .join(WORKTREES_REL_DIR);
        // A process that ended without removing its worktree: the operating
        // system released its lock, and nothing ran its cleanup.
        let mut orphan = IsolatedWorktree::create(repo.path()).unwrap();
        let orphan_path = orphan.path().to_path_buf();
        drop(orphan.owner.take().unwrap().file);
        std::mem::forget(orphan);
        // One made before owners were kept, which may belong to a live process.
        fs::create_dir_all(worktrees.join("older")).unwrap();
        // One a live process still owns.
        let live = IsolatedWorktree::create(repo.path()).unwrap();

        let next = IsolatedWorktree::create(repo.path()).unwrap();
        assert!(!orphan_path.exists());
        assert!(
            !worktrees
                .join(format!(
                    "{}.lock",
                    orphan_path.file_name().unwrap().to_str().unwrap()
                ))
                .exists()
        );
        assert!(worktrees.join("older").exists());
        assert!(live.path().exists());
        assert!(next.path().exists());
        let listed = String::from_utf8(
            git_command(repo.path())
                .args(["worktree", "list", "--porcelain"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(!listed.contains(orphan_path.to_str().unwrap()), "{listed}");
    }

    #[test]
    fn worktree_isolates_edits_captures_diff_and_cleans_up_on_drop() {
        let repo = init_git_repo();
        let wt_path: PathBuf;

        {
            let wt = IsolatedWorktree::create(repo.path()).unwrap();
            wt_path = wt.path().to_path_buf();
            assert!(wt_path.exists());
            assert!(
                wt_path.starts_with(
                    dunce::canonicalize(repo.path())
                        .unwrap()
                        .join(WORKTREES_REL_DIR)
                )
            );

            // Modify tracked file, add untracked file, delete tracked file,
            // and create an internal `.builder/backups` file that must be ignored.
            fs::write(wt.path().join("hello.txt"), "hello worktree\n").unwrap();
            fs::write(wt.path().join("added.txt"), "brand new\n").unwrap();
            fs::remove_file(wt.path().join("keep.txt")).unwrap();
            fs::create_dir_all(wt.path().join(".builder/backups")).unwrap();
            fs::write(wt.path().join(".builder/backups/internal.bak"), "ignore me").unwrap();

            // Parent repository remains completely untouched.
            assert_eq!(
                fs::read_to_string(repo.path().join("hello.txt")).unwrap(),
                "hello world\n"
            );
            assert!(!repo.path().join("added.txt").exists());
            assert!(repo.path().join("keep.txt").exists());

            let changed = wt.changed_files().unwrap();
            assert_eq!(
                changed,
                vec![
                    ChangedFile {
                        path: "added.txt".into(),
                        kind: FileChangeKind::Added
                    },
                    ChangedFile {
                        path: "hello.txt".into(),
                        kind: FileChangeKind::Modified
                    },
                    ChangedFile {
                        path: "keep.txt".into(),
                        kind: FileChangeKind::Deleted
                    },
                ]
            );

            let diff = wt.diff().unwrap();
            assert!(diff.contains("-hello world"), "{diff}");
            assert!(diff.contains("+hello worktree"), "{diff}");
            assert!(diff.contains("new file mode 100644"), "{diff}");
            assert!(diff.contains("+brand new"), "{diff}");
            assert!(!diff.contains("internal.bak"), "{diff}");
        }

        // After Drop: directory gone and zero orphan worktrees in git metadata.
        assert!(!wt_path.exists());
        let list = git_worktree_list(repo.path());
        assert_eq!(list.matches("worktree ").count(), 1, "{list}");
        assert!(!list.contains(".builder/worktrees"), "{list}");
    }

    fn parent_workspace(repo: &Path) -> builder_tools::Workspace {
        builder_tools::Workspace::unenforced(repo).unwrap()
    }

    /// Apply, collecting the undo records in the order they were handed over.
    async fn apply(
        wt: &IsolatedWorktree,
        workspace: &builder_tools::Workspace,
    ) -> (ApplyOutcome, Vec<WorktreeFileCheckpoint>) {
        let mut records = Vec::new();
        let outcome = wt
            .apply_to_parent(workspace, &mut |checkpoint| {
                records.push(checkpoint.clone());
                Ok(())
            })
            .await;
        (outcome, records)
    }

    /// The files an apply refused, each with the error that refused it.
    fn refusals(error: &anyhow::Error) -> &[(String, anyhow::Error)] {
        match error.downcast_ref::<WorktreeError>() {
            Some(WorktreeError::Refused(files)) => files,
            other => panic!("expected a refusal, got {other:?}: {error:#}"),
        }
    }

    #[tokio::test]
    async fn apply_to_parent_copies_clean_changes_and_refuses_drift_atomically() {
        let repo = init_git_repo();
        let workspace = parent_workspace(repo.path());

        // Clean apply succeeds and hands over one undo record per file.
        {
            let wt = IsolatedWorktree::create(repo.path()).unwrap();
            fs::write(wt.path().join("hello.txt"), "updated cleanly\n").unwrap();
            fs::create_dir_all(wt.path().join("sub")).unwrap();
            fs::write(wt.path().join("sub/new.txt"), "nested file\n").unwrap();
            let (outcome, records) = apply(&wt, &workspace).await;
            assert!(outcome.error.is_none(), "{:?}", outcome.error);
            assert_eq!(outcome.applied.len(), 2);
            let paths: Vec<_> = records.iter().map(|c| c.path.as_str()).collect();
            assert_eq!(paths, ["hello.txt", "sub/new.txt"]);
            assert!(records[0].existed);
            assert!(records[0].backup_path.is_some());
            assert!(!records[1].existed);
        }
        assert_eq!(
            fs::read_to_string(repo.path().join("hello.txt")).unwrap(),
            "updated cleanly\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("sub/new.txt")).unwrap(),
            "nested file\n"
        );

        // Drift in parent causes atomic refusal: even untouched files are NOT written.
        {
            let wt = IsolatedWorktree::create(repo.path()).unwrap();
            fs::write(wt.path().join("hello.txt"), "worktree edit\n").unwrap();
            fs::write(wt.path().join("second.txt"), "must not be applied\n").unwrap();

            // Parent hello.txt already has uncommitted changes vs HEAD!
            let (outcome, records) = apply(&wt, &workspace).await;
            let err = outcome.error.expect("drift must be refused");
            let [(path, reason)] = refusals(&err) else {
                panic!("{err:#}");
            };
            assert_eq!(path, "hello.txt");
            assert!(
                matches!(
                    reason.downcast_ref::<WorktreeError>(),
                    Some(WorktreeError::ParentDrift { .. })
                ),
                "{reason:#}"
            );
            assert!(outcome.applied.is_empty() && records.is_empty());
        }
        assert!(
            !repo.path().join("second.txt").exists(),
            "atomic pre-flight drift check must prevent partial writes"
        );
    }

    #[tokio::test]
    async fn an_oversize_file_refuses_the_whole_apply_before_anything_is_written() {
        let repo = init_git_repo();
        let workspace = parent_workspace(repo.path());
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("a_small.txt"), "fine\n").unwrap();
        // Over the workspace's file size cap.
        fs::write(wt.path().join("z_big.bin"), vec![b'x'; 3 * 1024 * 1024]).unwrap();

        let (outcome, records) = apply(&wt, &workspace).await;

        let err = outcome.error.expect("the oversize file must be refused");
        let [(path, reason)] = refusals(&err) else {
            panic!("{err:#}");
        };
        assert_eq!(path, "z_big.bin");
        assert!(
            format!("{reason:#}").contains("file size cap"),
            "{reason:#}"
        );
        assert!(outcome.applied.is_empty() && records.is_empty());
        assert!(!repo.path().join("a_small.txt").exists());
        assert!(!repo.path().join("z_big.bin").exists());
    }

    #[tokio::test]
    async fn an_oversize_parent_file_is_refused_because_it_cannot_be_backed_up() {
        let repo = init_git_repo();
        let workspace = parent_workspace(repo.path());
        let big = vec![b'x'; 3 * 1024 * 1024];
        fs::write(repo.path().join("hello.txt"), &big).unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .current_dir(repo.path())
                    .args(args)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@t")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t")
                    .status()
                    .unwrap()
                    .success()
            )
        };
        run(&["commit", "-qam", "big"]);
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("hello.txt"), "small now\n").unwrap();

        let (outcome, _) = apply(&wt, &workspace).await;

        let err = outcome.error.expect("an unbackable file must be refused");
        assert!(format!("{err:#}").contains("parent file"), "{err:#}");
        assert_eq!(fs::read(repo.path().join("hello.txt")).unwrap(), big);
    }

    #[tokio::test]
    async fn a_path_the_workspace_policy_refuses_is_refused_before_anything_is_written() {
        let repo = init_git_repo();
        let workspace = parent_workspace(repo.path());
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("a_fine.txt"), "fine\n").unwrap();
        // Only the workspace itself knows a nested `.builder` is reserved.
        fs::create_dir_all(wt.path().join("sub/.builder")).unwrap();
        fs::write(wt.path().join("sub/.builder/x.txt"), "reserved\n").unwrap();

        let (outcome, records) = apply(&wt, &workspace).await;

        let err = outcome.error.expect("the workspace must refuse the path");
        let [(path, _)] = refusals(&err) else {
            panic!("{err:#}");
        };
        assert_eq!(path, "sub/.builder/x.txt");
        assert!(outcome.applied.is_empty() && records.is_empty());
        assert!(!repo.path().join("a_fine.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_that_blocks_one_file_refuses_the_apply_and_names_it() {
        let repo = init_git_repo();
        let hooks = builder_tools::HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "no-blocked-dir"
            tools = ["write_file"]
            path_globs = ["blocked/**"]
            command = 'echo "writes to blocked/ need review" >&2; exit 2'
            "#,
        )
        .unwrap();
        let workspace = parent_workspace(repo.path()).with_hooks(hooks);
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("a_fine.txt"), "fine\n").unwrap();
        fs::create_dir_all(wt.path().join("blocked")).unwrap();
        fs::write(wt.path().join("blocked/x.txt"), "denied\n").unwrap();

        let (outcome, records) = apply(&wt, &workspace).await;

        let err = outcome.error.expect("the hook must refuse");
        let [(path, reason)] = refusals(&err) else {
            panic!("{err:#}");
        };
        assert_eq!(path, "blocked/x.txt");
        let reason = format!("{reason:#}");
        assert!(
            reason.contains("no-blocked-dir") && reason.contains("need review"),
            "{reason}"
        );
        assert!(outcome.applied.is_empty() && records.is_empty());
        assert!(
            !repo.path().join("a_fine.txt").exists(),
            "nothing is written"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_also_gates_the_deletion_of_a_file() {
        let repo = init_git_repo();
        let hooks = builder_tools::HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "keep-keep"
            tools = ["write_file"]
            path_globs = ["keep.txt"]
            command = 'echo "keep.txt is protected" >&2; exit 2'
            "#,
        )
        .unwrap();
        let workspace = parent_workspace(repo.path()).with_hooks(hooks);
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::remove_file(wt.path().join("keep.txt")).unwrap();

        let (outcome, _) = apply(&wt, &workspace).await;

        assert!(format!("{:#}", outcome.error.unwrap()).contains("keep.txt is protected"));
        assert!(repo.path().join("keep.txt").exists());
    }

    #[tokio::test]
    async fn each_undo_record_is_handed_over_before_the_next_file_is_written() {
        let repo = init_git_repo();
        let workspace = parent_workspace(repo.path());
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("a.txt"), "a\n").unwrap();
        fs::write(wt.path().join("b.txt"), "b\n").unwrap();
        fs::write(wt.path().join("c.txt"), "c\n").unwrap();

        let mut seen = Vec::new();
        let outcome = wt
            .apply_to_parent(&workspace, &mut |checkpoint| {
                // What exists on disk at the moment this record is saved.
                let on_disk: Vec<_> = ["a.txt", "b.txt", "c.txt"]
                    .into_iter()
                    .filter(|name| repo.path().join(name).exists())
                    .collect();
                seen.push((checkpoint.path.clone(), on_disk.len()));
                Ok(())
            })
            .await;

        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(
            seen,
            [
                ("a.txt".into(), 1),
                ("b.txt".into(), 2),
                ("c.txt".into(), 3)
            ],
            "a crash after any record must leave no unrecorded file behind"
        );
    }

    #[tokio::test]
    async fn a_record_that_cannot_be_saved_stops_the_apply_and_says_so() {
        let repo = init_git_repo();
        let workspace = parent_workspace(repo.path());
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("a.txt"), "a\n").unwrap();
        fs::write(wt.path().join("b.txt"), "b\n").unwrap();

        let outcome = wt
            .apply_to_parent(&workspace, &mut |_| anyhow::bail!("journal is full"))
            .await;

        let err = format!("{:#}", outcome.error.unwrap());
        assert!(
            err.contains("`a.txt` was applied but its undo record could not be saved")
                && err.contains("journal is full"),
            "{err}"
        );
        // The file that was written is reported as applied; the next is untouched.
        assert_eq!(outcome.applied.len(), 1);
        assert!(repo.path().join("a.txt").exists());
        assert!(!repo.path().join("b.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_io_failure_midway_keeps_the_records_of_the_files_already_written() {
        use std::os::unix::fs::PermissionsExt;
        let repo = init_git_repo();
        fs::create_dir(repo.path().join("sub")).unwrap();
        fs::write(repo.path().join("sub/keep.txt"), "k\n").unwrap();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .current_dir(repo.path())
                    .args(args)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@t")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t")
                    .status()
                    .unwrap()
                    .success()
            )
        };
        git(&["add", "."]);
        git(&["commit", "-qm", "sub"]);
        let workspace = parent_workspace(repo.path());
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("a_first.txt"), "first\n").unwrap();
        fs::write(wt.path().join("sub/z_second.txt"), "second\n").unwrap();
        // Validation cannot see this, and the second write cannot create its temp file.
        let locked = repo.path().join("sub");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(locked.join("probe"), "").is_ok() {
            // Running as a user the permission bits do not bind (root).
            return;
        }

        let (outcome, records) = apply(&wt, &workspace).await;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        let err = format!("{:#}", outcome.error.expect("the second write must fail"));
        assert!(err.contains("sub/z_second.txt"), "{err}");
        assert_eq!(
            outcome.applied,
            vec![ChangedFile {
                path: "a_first.txt".into(),
                kind: FileChangeKind::Added
            }]
        );
        assert_eq!(
            records.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
            ["a_first.txt"],
            "the record of the file already written was handed over"
        );
        assert!(repo.path().join("a_first.txt").exists());
        assert!(!repo.path().join("sub/z_second.txt").exists());
        let stray: Vec<_> = fs::read_dir(&locked)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(stray.is_empty(), "no temp file may be left: {stray:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_that_cannot_be_flushed_is_a_warning_and_the_file_is_still_applied() {
        let repo = init_git_repo();
        let workspace = parent_workspace(repo.path());
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("a.txt"), "a\n").unwrap();
        let Some(_unflushable) =
            builder_config::files::atomic_file::unflushable_directory(repo.path())
        else {
            return;
        };

        let (outcome, records) = apply(&wt, &workspace).await;

        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.applied.len(), 1);
        assert_eq!(
            records.len(),
            1,
            "the applied file must have its undo record"
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("could not be flushed")),
            "{:?}",
            outcome.warnings
        );
        drop(_unflushable);
        assert_eq!(
            fs::read_to_string(repo.path().join("a.txt")).unwrap(),
            "a\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn untracked_file_diff_and_apply_use_the_real_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let repo = init_git_repo();
        let workspace = parent_workspace(repo.path());
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        let script = wt.path().join("run.sh");
        fs::write(&script, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let diff = wt.diff().unwrap();
        assert!(diff.contains("new file mode 100755"), "{diff}");

        let (outcome, _) = apply(&wt, &workspace).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        let mode = fs::metadata(repo.path().join("run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
    }

    #[test]
    fn raii_drop_cleans_up_worktree_even_on_panic() {
        let repo = init_git_repo();
        let repo_path = repo.path().to_path_buf();
        let created_path = std::sync::Arc::new(std::sync::Mutex::new(None::<PathBuf>));
        let slot = created_path.clone();

        let panicked = std::panic::catch_unwind(move || {
            let wt = IsolatedWorktree::create(&repo_path).unwrap();
            *slot.lock().unwrap() = Some(wt.path().to_path_buf());
            panic!("simulated subagent panic");
        });
        assert!(panicked.is_err());

        let wt_path = created_path.lock().unwrap().clone().unwrap();
        assert!(!wt_path.exists());
        let list = git_worktree_list(repo.path());
        assert_eq!(list.matches("worktree ").count(), 1, "{list}");
    }
}
