//! Low-level `git` subprocess helpers, owner lock files, and orphan worktree
//! cleanup.

use super::{WORKTREES_REL_DIR, WorktreeError};
use anyhow::Result;
use builder_tools::security::env::scrubbed_env;
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    process::Command,
};

/// The lock on `.builder/worktrees/<id>.lock`, held by the process that owns
/// worktree `<id>` for as long as it lives. The operating system releases it
/// when that process ends, however it ends.
#[derive(Debug)]
pub(super) struct OwnerLock {
    pub(super) file: File,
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
    pub(super) fn hold(path: PathBuf) -> std::io::Result<Self> {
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

    pub(super) fn release(self) {
        drop(self.file);
        let _ = fs::remove_file(&self.path);
    }
}

/// Remove the worktrees under `.builder/worktrees` whose owner lock no live
/// process holds: their process ended without removing them. A worktree with
/// no lock file was made before owners were kept and is left alone, as it may
/// belong to an older Builder that is still running.
pub(super) fn remove_orphans(repo: &Path) {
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

pub(super) fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env_clear()
        .envs(scrubbed_env())
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

pub(super) fn run_git_checked(dir: &Path, args: &[&str], label: &str) -> Result<Vec<u8>> {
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

pub(super) fn validate_git_repo(path: &Path) -> Result<(PathBuf, String)> {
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

pub(super) fn resolve_head(repo_root: &Path) -> Result<String> {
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

pub(super) fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}
