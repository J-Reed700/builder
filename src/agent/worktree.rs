//! RAII git worktree isolation manager for write-capable subagents and
//! concurrent per-session workspace isolation.
//!
//! Each [`IsolatedWorktree`] checks out a detached worktree under
//! `<repo_root>/.builder/worktrees/<uuid>` at the repository's current `HEAD`,
//! never creating branches or touching the parent working tree. All child `git`
//! processes run with a scrubbed environment (`builder_tools::env::scrubbed_env`)
//! and `GIT_TERMINAL_PROMPT=0`. Dropping an [`IsolatedWorktree`] guarantees
//! synchronous removal and metadata pruning so zero orphan worktrees leak on
//! error, timeout, cancellation, or panic.

use anyhow::{Context, Result};
use builder_tools::env::scrubbed_env;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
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

/// Outcome of cleanly applying an [`IsolatedWorktree`]'s changes to its parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    pub applied_files: Vec<ChangedFile>,
}

/// Pre- and post-apply checkpoint metadata recorded for one file applied from
/// an isolated worktree into the parent workspace, enabling atomic `/undo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFileCheckpoint {
    pub path: String,
    pub existed: bool,
    pub backup_path: Option<String>,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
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
        let canonical = workspace_root
            .canonicalize()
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
        IsolatedWorktree::create_with_rel(&self.repo_root, &self.workspace_rel)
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
}

impl IsolatedWorktree {
    /// Validate `workspace_root` is inside a git repository and create a new
    /// detached isolated worktree under `<repo_root>/.builder/worktrees/<uuid>`.
    pub fn create(workspace_root: &Path) -> Result<Self> {
        let manager = WorktreeManager::new(workspace_root)?;
        manager.create()
    }

    fn create_with_rel(repo_root: &Path, workspace_rel: &Path) -> Result<Self> {
        let (canonical_repo, base_commit) = validate_git_repo(repo_root)?;
        let id = Uuid::new_v4().to_string();
        let worktrees_dir = canonical_repo.join(WORKTREES_REL_DIR);
        fs::create_dir_all(&worktrees_dir).map_err(WorktreeError::Io)?;
        let worktree_path = worktrees_dir.join(&id);

        let output = git_command(&canonical_repo)
            .args(["worktree", "add", "--detach"])
            .arg(&worktree_path)
            .arg(&base_commit)
            .output()
            .map_err(WorktreeError::Io)?;

        if !output.status.success() {
            // Best-effort cleanup of empty worktrees parent directory on failure.
            let _ = fs::remove_dir_all(&worktree_path);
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

        let canonical_worktree = worktree_path
            .canonicalize()
            .unwrap_or_else(|_| worktree_path.clone());

        Ok(Self {
            id,
            repo_root: canonical_repo,
            worktree_path: canonical_worktree,
            workspace_rel: workspace_rel.to_path_buf(),
            base_commit,
            cleaned_up: false,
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
                combined.push_str(&format_untracked_file_diff(path, &bytes));
            }
        }

        Ok(combined)
    }

    /// Cleanly apply all changes captured in this worktree back to the parent
    /// repository after verifying that neither parent `HEAD` nor any touched
    /// parent file has drifted since worktree creation.
    ///
    /// Drift validation completes across *all* touched files before any parent
    /// file is modified, so a drift refusal leaves the parent workspace 100%
    /// untouched.
    pub fn apply_to_parent(&self) -> Result<ApplyReport> {
        self.apply_to_parent_inner(None).map(|(report, _)| report)
    }

    /// Like [`Self::apply_to_parent`], additionally capturing pre-apply backups
    /// and SHA-256 checkpoints inside `workspace` for every touched file within
    /// `workspace.root()` so `/undo` and `/rewind` can cleanly revert them.
    pub fn apply_to_parent_with_checkpoints(
        &self,
        workspace: &builder_tools::Workspace,
    ) -> Result<(ApplyReport, Vec<WorktreeFileCheckpoint>)> {
        self.apply_to_parent_inner(Some(workspace))
    }

    fn apply_to_parent_inner(
        &self,
        backup_workspace: Option<&builder_tools::Workspace>,
    ) -> Result<(ApplyReport, Vec<WorktreeFileCheckpoint>)> {
        let changes = self.changed_files()?;
        if changes.is_empty() {
            return Ok((
                ApplyReport {
                    applied_files: Vec::new(),
                },
                Vec::new(),
            ));
        }

        // Verify parent HEAD has not moved since worktree creation.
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

        // Atomic pre-flight drift & safety check over every touched path.
        for file in &changes {
            validate_safe_relative_path(&file.path)?;
            validate_path_no_symlinks(&self.repo_root, &file.path, "parent")?;
            let parent_file = self.repo_root.join(&file.path);
            let worktree_file = self.worktree_path.join(&file.path);

            match file.kind {
                FileChangeKind::Added => {
                    if parent_file.symlink_metadata().is_ok() {
                        return Err(WorktreeError::ParentDrift {
                            path: file.path.clone(),
                            reason: "file already exists in parent workspace".into(),
                        }
                        .into());
                    }
                    validate_path_no_symlinks(&self.worktree_path, &file.path, "worktree")?;
                    let meta = fs::symlink_metadata(&worktree_file).map_err(WorktreeError::Io)?;
                    if meta.file_type().is_symlink() {
                        return Err(WorktreeError::UnsafePath {
                            path: file.path.clone(),
                            reason: "refusing to apply symlink from isolated worktree".into(),
                        }
                        .into());
                    }
                }
                FileChangeKind::Modified | FileChangeKind::Deleted => {
                    if file.kind == FileChangeKind::Modified {
                        validate_path_no_symlinks(&self.worktree_path, &file.path, "worktree")?;
                        let meta =
                            fs::symlink_metadata(&worktree_file).map_err(WorktreeError::Io)?;
                        if meta.file_type().is_symlink() {
                            return Err(WorktreeError::UnsafePath {
                                path: file.path.clone(),
                                reason: "refusing to apply symlink from isolated worktree".into(),
                            }
                            .into());
                        }
                    }
                    // Ensure parent has no staged changes on this path.
                    let staged = git_command(&self.repo_root)
                        .args(["diff", "--cached", "--name-only", "--", &file.path])
                        .output()
                        .map_err(WorktreeError::Io)?;
                    if !staged.status.success() {
                        return Err(WorktreeError::GitCommandFailed {
                            command: format!("git diff --cached -- {}", file.path),
                            status: staged.status.code(),
                            stderr: String::from_utf8_lossy(&staged.stderr).into_owned(),
                        }
                        .into());
                    }
                    if !String::from_utf8_lossy(&staged.stdout).trim().is_empty() {
                        return Err(WorktreeError::ParentDrift {
                            path: file.path.clone(),
                            reason: "parent has staged changes for this file".into(),
                        }
                        .into());
                    }

                    // Verify parent working-tree file matches baseline commit byte-for-byte.
                    let baseline = git_command(&self.repo_root)
                        .args(["show", &format!("{}:{}", self.base_commit, file.path)])
                        .output()
                        .map_err(WorktreeError::Io)?;
                    if !baseline.status.success() {
                        return Err(WorktreeError::ParentDrift {
                            path: file.path.clone(),
                            reason: "baseline blob missing from parent repository".into(),
                        }
                        .into());
                    }
                    let parent_bytes = match fs::read(&parent_file) {
                        Ok(bytes) => bytes,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            return Err(WorktreeError::ParentDrift {
                                path: file.path.clone(),
                                reason: "file was deleted in parent workspace".into(),
                            }
                            .into());
                        }
                        Err(err) => return Err(WorktreeError::Io(err).into()),
                    };
                    if parent_bytes != baseline.stdout {
                        return Err(WorktreeError::ParentDrift {
                            path: file.path.clone(),
                            reason: "parent file has uncommitted modifications".into(),
                        }
                        .into());
                    }
                }
            }
        }

        // Apply verified changes cleanly, recording pre-apply undo checkpoints
        // when a parent Workspace is provided.
        let mut checkpoints = Vec::new();
        for file in &changes {
            // Re-verify parent symlink invariants immediately before mutation.
            validate_path_no_symlinks(&self.repo_root, &file.path, "parent")?;
            let parent_file = self.repo_root.join(&file.path);
            let worktree_file = self.worktree_path.join(&file.path);
            let ws_rel = backup_workspace.and_then(|ws| {
                parent_file
                    .strip_prefix(ws.root())
                    .ok()
                    .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            });
            match file.kind {
                FileChangeKind::Added => {
                    if let Some(dir) = parent_file.parent() {
                        fs::create_dir_all(dir).map_err(WorktreeError::Io)?;
                        let canonical_dir = dir.canonicalize().map_err(WorktreeError::Io)?;
                        if !canonical_dir.starts_with(&self.repo_root) {
                            return Err(WorktreeError::UnsafePath {
                                path: file.path.clone(),
                                reason: "parent directory escapes repository root".into(),
                            }
                            .into());
                        }
                    }
                    let bytes = fs::read(&worktree_file).map_err(WorktreeError::Io)?;
                    let after_sha256 = builder_core::memory::digest(&bytes);
                    fs::write(&parent_file, &bytes).map_err(WorktreeError::Io)?;
                    if let Ok(meta) = fs::metadata(&worktree_file) {
                        let _ = fs::set_permissions(&parent_file, meta.permissions());
                    }
                    if let (Some(ws), Some(rel)) = (backup_workspace, ws_rel) {
                        ws.forget_observed(&parent_file);
                        checkpoints.push(WorktreeFileCheckpoint {
                            path: rel,
                            existed: false,
                            backup_path: None,
                            before_sha256: None,
                            after_sha256: Some(after_sha256),
                        });
                    }
                }
                FileChangeKind::Modified => {
                    let backup = match (backup_workspace, ws_rel.as_deref()) {
                        (Some(ws), Some(rel)) => Some(ws.create_file_backup(rel)?),
                        _ => None,
                    };
                    if let Some(dir) = parent_file.parent() {
                        fs::create_dir_all(dir).map_err(WorktreeError::Io)?;
                        let canonical_dir = dir.canonicalize().map_err(WorktreeError::Io)?;
                        if !canonical_dir.starts_with(&self.repo_root) {
                            return Err(WorktreeError::UnsafePath {
                                path: file.path.clone(),
                                reason: "parent directory escapes repository root".into(),
                            }
                            .into());
                        }
                    }
                    let bytes = fs::read(&worktree_file).map_err(WorktreeError::Io)?;
                    let after_sha256 = builder_core::memory::digest(&bytes);
                    fs::write(&parent_file, &bytes).map_err(WorktreeError::Io)?;
                    if let Ok(meta) = fs::metadata(&worktree_file) {
                        let _ = fs::set_permissions(&parent_file, meta.permissions());
                    }
                    if let (Some(ws), Some(rel), Some((backup_path, before_sha256))) =
                        (backup_workspace, ws_rel, backup)
                    {
                        ws.forget_observed(&parent_file);
                        checkpoints.push(WorktreeFileCheckpoint {
                            path: rel,
                            existed: true,
                            backup_path: Some(backup_path),
                            before_sha256: Some(before_sha256),
                            after_sha256: Some(after_sha256),
                        });
                    }
                }
                FileChangeKind::Deleted => {
                    if parent_file.exists() {
                        let backup = match (backup_workspace, ws_rel.as_deref()) {
                            (Some(ws), Some(rel)) => Some(ws.create_file_backup(rel)?),
                            _ => None,
                        };
                        fs::remove_file(&parent_file).map_err(WorktreeError::Io)?;
                        if let (Some(ws), Some(rel), Some((backup_path, before_sha256))) =
                            (backup_workspace, ws_rel, backup)
                        {
                            ws.forget_observed(&parent_file);
                            checkpoints.push(WorktreeFileCheckpoint {
                                path: rel,
                                existed: true,
                                backup_path: Some(backup_path),
                                before_sha256: Some(before_sha256),
                                after_sha256: None,
                            });
                        }
                    }
                }
            }
        }

        Ok((
            ApplyReport {
                applied_files: changes,
            },
            checkpoints,
        ))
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
    let repo_root = PathBuf::from(root_str)
        .canonicalize()
        .map_err(WorktreeError::Io)?;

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
    normalized == ".builder" || normalized.starts_with(".builder/")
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

fn format_untracked_file_diff(path: &str, bytes: &[u8]) -> String {
    let mut out = format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n"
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
    fn worktree_isolates_edits_captures_diff_and_cleans_up_on_drop() {
        let repo = init_git_repo();
        let wt_path: PathBuf;

        {
            let wt = IsolatedWorktree::create(repo.path()).unwrap();
            wt_path = wt.path().to_path_buf();
            assert!(wt_path.exists());
            assert!(
                wt_path.starts_with(repo.path().canonicalize().unwrap().join(WORKTREES_REL_DIR))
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

    #[test]
    fn apply_to_parent_copies_clean_changes_and_refuses_drift_atomically() {
        let repo = init_git_repo();

        // Clean apply succeeds.
        {
            let wt = IsolatedWorktree::create(repo.path()).unwrap();
            fs::write(wt.path().join("hello.txt"), "updated cleanly\n").unwrap();
            fs::write(wt.path().join("sub/new.txt"), "nested file\n").ok();
            fs::create_dir_all(wt.path().join("sub")).unwrap();
            fs::write(wt.path().join("sub/new.txt"), "nested file\n").unwrap();
            let report = wt.apply_to_parent().unwrap();
            assert_eq!(report.applied_files.len(), 2);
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
            let err = wt.apply_to_parent().unwrap_err();
            let typed = err.downcast_ref::<WorktreeError>().unwrap();
            assert!(
                matches!(typed, WorktreeError::ParentDrift { .. }),
                "{err:#}"
            );
        }
        assert!(
            !repo.path().join("second.txt").exists(),
            "atomic pre-flight drift check must prevent partial writes"
        );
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
