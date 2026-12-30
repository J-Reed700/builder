//! Which paths the file tools may touch: resolution inside the root, refusing
//! symlink escapes, Builder metadata, secrets and the user's configuration.

use super::{Workspace, policy, spill};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Component, Path, PathBuf};

impl Workspace {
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
            dunce::canonicalize(&path)?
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
            }) && !builder_config::trust::is_gated_path(rel)
                && !builder_config::trust::is_protected_git_path(rel),
            "Buildog metadata and .git internals are protected"
        );
        ensure!(
            !policy::is_sensitive_path(rel),
            "Access denied: '{}' is a protected secret/credential file and cannot be accessed under normal workspace permissions",
            rel.display()
        );
        ensure!(
            !policy::is_user_config_path(&resolved, &self.config_dir),
            "Access denied: '{}' is inside Buildog's configuration directory, which holds credentials and the trusted-workspace list",
            rel.display()
        );
        Ok(resolved)
    }

    /// Whether `path` leads out of the workspace, where [`Self::resolve`]
    /// refuses it and no file tool ever writes.
    pub fn is_outside(&self, path: &str) -> bool {
        !canonicalize_existing_prefix(&self.root.join(path)).starts_with(&self.root)
    }

    /// Whether the workspace-relative `relative` is a secret or credential
    /// file, a trust-gated or protected git metadata path, inside Builder's
    /// configuration directory, or under a `Read(...)` deny of `[permissions]`,
    /// so that whole-tree walks (search, listing, indexing, snapshots) skip it
    /// as `read_file` refuses it.
    pub(crate) fn is_protected(&self, relative: &Path) -> bool {
        policy::is_sensitive_path(relative)
            || policy::is_user_config_path(&self.root.join(relative), &self.config_dir)
            || builder_config::trust::is_gated_path(relative)
            || builder_config::trust::is_protected_git_path(relative)
            || self.permissions.denies_reading(relative)
    }

    /// Like [`Self::resolve`], but additionally permits read-only access to
    /// spilled tool output artifacts under `.builder/tool-outputs/<id>.log`.
    pub(super) fn resolve_for_read(&self, relative: &str) -> Result<PathBuf> {
        if let Some(spill_path) = spill::resolve_spill_read(&self.root, relative)? {
            return Ok(spill_path);
        }
        self.resolve(relative)
    }
}

/// `path` spelled the way [`Workspace::resolve`] spells what is inside the
/// workspace: made absolute against the current directory, then resolved one
/// component at a time. A component that exists is canonicalized (so `/var`
/// reads as `/private/var` on macOS, and a symlink is followed), one that does
/// not exist yet is kept as written, and `..` goes to the parent of what is
/// resolved so far, which holds no symlink. A directory that is not created
/// yet still compares equal to the paths beneath it once it is.
pub(crate) fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let Ok(path) = std::path::absolute(path) else {
        return path.to_owned();
    };
    let mut canonical = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                canonical.pop();
            }
            Component::CurDir => {}
            other => {
                let next = canonical.join(other);
                canonical = dunce::canonicalize(&next).unwrap_or(next);
            }
        }
    }
    canonical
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

    let mut canonical = dunce::canonicalize(&cursor)?;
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

pub(super) fn verify_no_symlink_ancestors(root: &Path, dir: &Path) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_relative_path_is_made_absolute_against_the_current_directory() {
        let cwd = dunce::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert_eq!(
            canonicalize_existing_prefix(Path::new("no-such-dir/inner")),
            cwd.join("no-such-dir/inner")
        );
    }

    #[test]
    fn parent_components_after_the_first_missing_one_are_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        assert_eq!(
            canonicalize_existing_prefix(&dir.path().join("missing/../c")),
            base.join("c")
        );
        assert_eq!(
            canonicalize_existing_prefix(&dir.path().join("a/missing/../../c/./d")),
            base.join("c/d")
        );
        // One that is inside the part that exists is the file system's to
        // resolve.
        std::fs::create_dir(base.join("real")).unwrap();
        assert_eq!(
            canonicalize_existing_prefix(&dir.path().join("real/../c")),
            base.join("c")
        );
        // A `..` that leads back out of the missing part reaches components
        // that exist again, and a symlink among them is still followed.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
            assert_eq!(
                canonicalize_existing_prefix(&dir.path().join("missing/../link/x")),
                base.join("real/x")
            );
        }
    }
}
