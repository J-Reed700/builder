//! The one way a file is replaced: write a temporary file beside the target,
//! then rename it over the target.

use std::path::Path;

/// Move `tmp` over `target`. Once the rename has happened the file has
/// changed, so a failure to flush its directory entry afterwards is returned
/// as a warning for the caller to report, never as an error: an error would
/// tell the caller nothing changed when something did. A rename that fails
/// changes nothing and is an error.
pub fn replace_file(tmp: &Path, target: &Path) -> std::io::Result<Option<std::io::Error>> {
    replace_file_flushing(tmp, target, sync_parent_directory)
}

fn replace_file_flushing(
    tmp: &Path,
    target: &Path,
    sync_directory: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<Option<std::io::Error>> {
    std::fs::rename(tmp, target)?;
    Ok(sync_directory(target).err())
}

#[cfg(unix)]
fn sync_parent_directory(file: &Path) -> std::io::Result<()> {
    match file.parent() {
        Some(parent) => std::fs::File::open(parent)?.sync_all(),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn sync_parent_directory(_file: &Path) -> std::io::Result<()> {
    Ok(())
}

/// A directory the current user may write to but not open for reading, so
/// that replacing a file in it succeeds and flushing the directory fails.
/// `None` where the platform cannot do that or permissions are not enforced
/// (running as root), in which case a test of that failure has nothing to
/// exercise.
#[cfg(all(unix, any(test, feature = "test-support")))]
pub fn unflushable_directory(dir: &Path) -> Option<UnflushableDirectory> {
    use std::os::unix::fs::PermissionsExt;
    let original = std::fs::metadata(dir).ok()?.permissions();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o300)).ok()?;
    let guard = UnflushableDirectory {
        dir: dir.to_path_buf(),
        original,
    };
    // Permissions are ignored for root; the guard restores them on return.
    std::fs::File::open(dir).is_err().then_some(guard)
}

/// Restores the directory's permissions when dropped.
#[cfg(all(unix, any(test, feature = "test-support")))]
pub struct UnflushableDirectory {
    dir: std::path::PathBuf,
    original: std::fs::Permissions,
}

#[cfg(all(unix, any(test, feature = "test-support")))]
impl Drop for UnflushableDirectory {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.dir, self.original.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_that_cannot_be_flushed_after_the_rename_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.txt");
        let tmp = dir.path().join("a.tmp");
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&tmp, "new").unwrap();

        let warning = replace_file_flushing(&tmp, &target, |_| {
            Err(std::io::Error::other("flush refused"))
        })
        .expect("the file changed, so this is not an error");

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert!(warning.unwrap().to_string().contains("flush refused"));
    }

    #[test]
    fn a_rename_that_fails_changes_nothing_and_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.txt");
        std::fs::write(&target, "old").unwrap();

        assert!(replace_file(&dir.path().join("missing.tmp"), &target).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    }

    #[cfg(unix)]
    #[test]
    fn the_real_directory_flush_failure_is_reported_as_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.txt");
        let tmp = dir.path().join("a.tmp");
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&tmp, "new").unwrap();
        let Some(_guard) = unflushable_directory(dir.path()) else {
            return;
        };

        let warning = replace_file(&tmp, &target).expect("the rename succeeded");

        assert!(warning.is_some());
        drop(_guard);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    }
}
