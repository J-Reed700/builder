//! Shared path normalization helpers used by both workspace boundary checks
//! and OS sandbox path resolution.

use std::path::{Component, Path, PathBuf};

/// `path` spelled the way [`crate::workspace::Workspace::resolve`] spells what
/// is inside the workspace: made absolute against the current directory, then
/// resolved one component at a time. A component that exists is canonicalized
/// (so `/var` reads as `/private/var` on macOS, and a symlink is followed), one
/// that does not exist yet is kept as written, and `..` goes to the parent of
/// what is resolved so far, which holds no symlink. A directory that is not
/// created yet still compares equal to the paths beneath it once it is.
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
