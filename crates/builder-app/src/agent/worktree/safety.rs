//! Path safety, symlink confinement, size bounds, and parent drift detection
//! for worktree apply validation.

use super::{IsolatedWorktree, WorktreeError, git::git_command};
use anyhow::Result;
use std::{
    fs,
    path::{Component, Path},
};

impl IsolatedWorktree {
    /// Refuse when the parent has staged changes at `path` or its working-tree
    /// file differs from the baseline commit byte for byte.
    pub(super) fn verify_parent_matches_baseline(
        &self,
        path: &str,
        parent_file: &Path,
    ) -> Result<()> {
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
}

pub(super) fn is_internal_builder_artifact(path: &str) -> bool {
    let normalized = path.trim_start_matches("./");
    normalized == ".builder"
        || normalized.starts_with(".builder/")
        || builder_config::trust::is_gated_path(Path::new(normalized))
}

pub(super) fn validate_safe_relative_path(rel: &str) -> Result<()> {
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
pub(super) fn ensure_within_size_cap(path: &Path, what: &str) -> Result<()> {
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
pub(super) fn validate_worktree_regular_file(worktree: &Path, rel: &str) -> Result<()> {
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

pub(super) fn validate_path_no_symlinks(root: &Path, rel: &str, scope: &str) -> Result<()> {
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
