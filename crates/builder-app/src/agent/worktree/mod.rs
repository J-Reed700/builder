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

mod apply;
mod diff;
mod git;
mod safety;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use git::{OwnerLock, git_command, remove_orphans, run_git_checked, validate_git_repo};
use std::{
    fmt, fs,
    path::{Path, PathBuf},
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

/// An isolated detached git worktree owned with RAII cleanup semantics.
///
/// Created at `<repo_root>/.builder/worktrees/<uuid>` via `git worktree add --detach`.
/// Dropping the guard removes the worktree directory and prunes git's worktree
/// metadata so no orphan worktrees leak on errors, panics, or cancellation.
#[derive(Debug)]
pub struct IsolatedWorktree {
    id: String,
    pub(super) repo_root: PathBuf,
    pub(super) worktree_path: PathBuf,
    workspace_rel: PathBuf,
    pub(super) base_commit: String,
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
}

impl Drop for IsolatedWorktree {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}
