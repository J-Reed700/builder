//! Backup lifecycle, mutation metadata, and bounded pruning for `.buildog/backups/`.
//!
//! Every file mutation performed through [`super::Workspace`] captures its
//! pre-change state (`existed`, backup path + SHA-256, or `existed = false` for
//! newly created files) so turn-linked `/undo` and `/rewind` can restore the
//! workspace cleanly while keeping `.buildog/backups/` bounded in count and
//! disk footprint. The caps bound every backup: the oldest go first, except
//! those the caller keeps (the current session's newest turn that changed
//! files), so undo reaches as far back as the caps allow.

use super::managed_dir::{ManagedDir, RetentionCaps};
use anyhow::{Context, Result};
use std::{
    collections::HashSet,
    io::Write,
    path::{Path, PathBuf},
};

/// Relative directory inside the workspace where file backup snapshots live.
pub const BACKUPS_REL_DIR: &str = ".buildog/backups";
/// Default maximum number of backup files retained in `.buildog/backups/`.
pub const DEFAULT_MAX_BACKUP_COUNT: usize = 1024;
/// Default maximum total bytes retained across `.buildog/backups/` (128 MiB).
pub const DEFAULT_MAX_BACKUP_BYTES: u64 = 128 * 1024 * 1024;

const BACKUPS_DIR: ManagedDir = ManagedDir {
    subdir: "backups",
    label: "Backup",
    required_suffix: None,
};

/// Bounded retention caps for `.buildog/backups/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupRetentionPolicy {
    pub max_count: usize,
    pub max_bytes: u64,
}

impl Default for BackupRetentionPolicy {
    fn default() -> Self {
        Self {
            max_count: DEFAULT_MAX_BACKUP_COUNT,
            max_bytes: DEFAULT_MAX_BACKUP_BYTES,
        }
    }
}

/// Summary returned after pruning `.buildog/backups/`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackupPruneStats {
    pub removed_files: usize,
    pub freed_bytes: u64,
    pub remaining_files: usize,
    pub remaining_bytes: u64,
}

/// Pre- and post-mutation metadata recorded for one file written by [`super::Workspace`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMutationRecord {
    /// Workspace-relative normalized path (using `/` separators) of the mutated file.
    pub relative_path: String,
    /// `true` if the file already existed before this mutation; `false` if newly created.
    pub existed: bool,
    /// Workspace-relative backup path (`.buildog/backups/<id>`) when `existed == true`.
    pub backup_path: Option<String>,
    /// SHA-256 hex digest of the file before the mutation (when `existed == true`).
    pub before_sha256: Option<String>,
    /// SHA-256 hex digest of the file after the mutation.
    pub after_sha256: String,
}

/// Ensure `.buildog/backups/` exists without following symlinks.
pub(crate) fn ensure_backups_dir(workspace_root: &Path) -> Result<PathBuf> {
    BACKUPS_DIR.ensure_dir(workspace_root)
}

/// Write `bytes` into a new unique file under `.buildog/backups/` and sync it.
/// Returns `(absolute_backup_path, relative_backup_path)`.
pub(crate) fn create_backup(workspace_root: &Path, bytes: &[u8]) -> Result<(PathBuf, String)> {
    let dir = ensure_backups_dir(workspace_root)?;
    let filename = uuid::Uuid::new_v4().to_string();
    let dest = dir.join(&filename);
    let write_res = (|| -> Result<()> {
        let mut copy = std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(&dest)?;
        copy.write_all(bytes)?;
        copy.sync_all()?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&dest);
    }
    write_res?;
    let rel = format!("{BACKUPS_REL_DIR}/{filename}");
    Ok((dest, rel))
}

/// Validate that `backup_rel` refers strictly to a single file inside
/// `<workspace_root>/.buildog/backups/` without traversal or symlink escapes.
///
/// Returns the validated absolute path inside `.buildog/backups/`. The caller
/// can check `.exists()` on the returned path to distinguish a missing backup
/// from a security violation (which always returns `Err`).
pub fn validate_backup_path(workspace_root: &Path, backup_rel: &str) -> Result<PathBuf> {
    let normalized = backup_rel.replace('\\', "/");
    let filename = BACKUPS_DIR
        .strip_relative_prefix(&normalized)
        .context("Invalid backup path: must be inside .buildog/backups/")?;
    BACKUPS_DIR.resolve_member(workspace_root, filename, false)
}

/// Prune the oldest backup files in `.buildog/backups/` until both
/// `policy.max_count` and `policy.max_bytes` are satisfied.
///
/// Any backup listed in `protected` (either as `.buildog/backups/<name>` or
/// bare `<name>`) is never deleted.
pub fn prune_backups_with_policy(
    workspace_root: &Path,
    policy: BackupRetentionPolicy,
    protected: &HashSet<String>,
) -> Result<BackupPruneStats> {
    let stats = BACKUPS_DIR.prune(
        workspace_root,
        RetentionCaps {
            max_count: policy.max_count,
            max_bytes: policy.max_bytes,
        },
        |name| {
            // The second path is how a chat saved before the rename names it.
            protected.contains(name)
                || [BACKUPS_REL_DIR, ".builder/backups"]
                    .iter()
                    .any(|dir| protected.contains(&format!("{dir}/{name}")))
        },
    )?;
    Ok(BackupPruneStats {
        removed_files: stats.removed_files,
        freed_bytes: stats.freed_bytes,
        remaining_files: stats.remaining_files,
        remaining_bytes: stats.remaining_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fake_backup(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn pruning_respects_count_and_byte_caps_while_keeping_protected_backups() {
        let temp = tempfile::tempdir().unwrap();
        let dir = ensure_backups_dir(temp.path()).unwrap();

        write_fake_backup(&dir, "01-oldest", &[b'a'; 100]);
        write_fake_backup(&dir, "02-protected", &[b'b'; 100]);
        write_fake_backup(&dir, "03-middle", &[b'c'; 100]);
        write_fake_backup(&dir, "04-newer", &[b'd'; 100]);
        write_fake_backup(&dir, "05-newest", &[b'e'; 100]);

        write_fake_backup(&dir, "00-old-chat", &[]);

        let protected = HashSet::from([
            format!("{BACKUPS_REL_DIR}/02-protected"),
            ".builder/backups/00-old-chat".to_owned(),
        ]);
        let stats = prune_backups_with_policy(
            temp.path(),
            BackupRetentionPolicy {
                max_count: 4,
                max_bytes: 350,
            },
            &protected,
        )
        .unwrap();

        assert_eq!(stats.removed_files, 2);
        assert_eq!(stats.freed_bytes, 200);
        assert_eq!(stats.remaining_files, 4);
        assert_eq!(stats.remaining_bytes, 300);
        assert!(dir.join("00-old-chat").exists());

        assert!(!dir.join("01-oldest").exists());
        assert!(dir.join("02-protected").exists(), "protected must survive");
        assert!(!dir.join("03-middle").exists());
        assert!(dir.join("04-newer").exists());
        assert!(dir.join("05-newest").exists());

        // Byte cap alone should prune further unreferenced backups.
        let stats2 = prune_backups_with_policy(
            temp.path(),
            BackupRetentionPolicy {
                max_count: 10,
                max_bytes: 200,
            },
            &protected,
        )
        .unwrap();
        assert_eq!(stats2.removed_files, 1);
        assert_eq!(stats2.remaining_files, 3);
        assert_eq!(stats2.remaining_bytes, 200);
        assert!(dir.join("02-protected").exists());
        assert!(!dir.join("04-newer").exists());
        assert!(dir.join("05-newest").exists());
    }

    #[test]
    fn validate_backup_path_rejects_traversal_and_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let dir = ensure_backups_dir(temp.path()).unwrap();
        let valid = write_fake_backup(&dir, "abc-123", b"hello");

        let resolved = validate_backup_path(temp.path(), ".buildog/backups/abc-123").unwrap();
        assert_eq!(resolved, dunce::canonicalize(&valid).unwrap());
        // As a chat saved before the rename recorded it.
        assert_eq!(
            validate_backup_path(temp.path(), ".builder/backups/abc-123").unwrap(),
            resolved
        );
        assert!(validate_backup_path(temp.path(), ".builder/backups/../write.lock").is_err());

        assert!(validate_backup_path(temp.path(), ".buildog/backups/../write.lock").is_err());
        assert!(validate_backup_path(temp.path(), "/etc/passwd").is_err());
        assert!(validate_backup_path(temp.path(), ".buildog/backups/sub/file").is_err());
        assert!(validate_backup_path(temp.path(), "src/main.rs").is_err());

        #[cfg(unix)]
        {
            let outside = temp.path().join("outside.txt");
            std::fs::write(&outside, "secret").unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("evil-link")).unwrap();
            assert!(validate_backup_path(temp.path(), ".buildog/backups/evil-link").is_err());
        }
    }
}
