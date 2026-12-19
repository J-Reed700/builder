//! Backup lifecycle, mutation metadata, and bounded pruning for `.builder/backups/`.
//!
//! Every file mutation performed through [`super::Workspace`] captures its
//! pre-change state (`existed`, backup path + SHA-256, or `existed = false` for
//! newly created files) so turn-linked `/undo` and `/rewind` can restore the
//! workspace cleanly while keeping `.builder/backups/` bounded in count and
//! disk footprint. The caps bound every backup: the oldest go first, except
//! those the caller keeps (the current session's newest turn that changed
//! files), so undo reaches as far back as the caps allow.

use anyhow::{Context, Result, ensure};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::SystemTime,
};

/// Relative directory inside the workspace where file backup snapshots live.
pub const BACKUPS_REL_DIR: &str = ".builder/backups";
/// Default maximum number of backup files retained in `.builder/backups/`.
pub const DEFAULT_MAX_BACKUP_COUNT: usize = 1024;
/// Default maximum total bytes retained across `.builder/backups/` (128 MiB).
pub const DEFAULT_MAX_BACKUP_BYTES: u64 = 128 * 1024 * 1024;

/// Bounded retention caps for `.builder/backups/`.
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

/// Summary returned after pruning `.builder/backups/`.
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
    /// Workspace-relative backup path (`.builder/backups/<id>`) when `existed == true`.
    pub backup_path: Option<String>,
    /// SHA-256 hex digest of the file before the mutation (when `existed == true`).
    pub before_sha256: Option<String>,
    /// SHA-256 hex digest of the file after the mutation.
    pub after_sha256: String,
}

/// Ensure `.builder/backups/` exists without following symlinks.
pub(crate) fn ensure_backups_dir(workspace_root: &Path) -> Result<PathBuf> {
    let builder_dir = workspace_root.join(".builder");
    let backups_dir = builder_dir.join("backups");
    for path in [&builder_dir, &backups_dir] {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Backup directory cannot be a symlink"
            );
        }
    }
    std::fs::create_dir_all(&backups_dir)?;
    Ok(backups_dir)
}

/// Copy `source_path` into a new unique file under `.builder/backups/` and sync it.
/// Returns `(absolute_backup_path, relative_backup_path)`.
pub(crate) fn create_backup(
    workspace_root: &Path,
    source_path: &Path,
) -> Result<(PathBuf, String)> {
    let dir = ensure_backups_dir(workspace_root)?;
    let filename = uuid::Uuid::new_v4().to_string();
    let dest = dir.join(&filename);
    let mut source = std::fs::File::open(source_path)?;
    let mut copy = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&dest)?;
    std::io::copy(&mut source, &mut copy)?;
    copy.sync_all()?;
    let rel = format!("{BACKUPS_REL_DIR}/{filename}");
    Ok((dest, rel))
}

/// Validate that `backup_rel` refers strictly to a single file inside
/// `<workspace_root>/.builder/backups/` without traversal or symlink escapes.
///
/// Returns the validated absolute path inside `.builder/backups/`. The caller
/// can check `.exists()` on the returned path to distinguish a missing backup
/// from a security violation (which always returns `Err`).
pub fn validate_backup_path(workspace_root: &Path, backup_rel: &str) -> Result<PathBuf> {
    let normalized = backup_rel.replace('\\', "/");
    let filename = normalized
        .strip_prefix(".builder/backups/")
        .or_else(|| normalized.strip_prefix("./.builder/backups/"))
        .context("Invalid backup path: must be inside .builder/backups/")?;
    ensure!(
        !filename.is_empty()
            && !filename.contains('/')
            && !filename.contains('\\')
            && !filename.contains("..")
            && filename != "."
            && filename
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "Invalid backup filename: {filename:?}"
    );

    let builder_dir = workspace_root.join(".builder");
    let backups_dir = builder_dir.join("backups");
    for path in [&builder_dir, &backups_dir] {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Backup directory cannot be a symlink"
            );
        }
    }
    let candidate = backups_dir.join(filename);
    if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
        ensure!(
            !meta.file_type().is_symlink(),
            "Backup file cannot be a symlink"
        );
        ensure!(meta.is_file(), "Backup path is not a regular file");
        let canonical_dir = dunce::canonicalize(&backups_dir)?;
        let canonical_file = dunce::canonicalize(&candidate)?;
        ensure!(
            canonical_file.starts_with(&canonical_dir),
            "Backup file escapes backup directory"
        );
        return Ok(canonical_file);
    }
    Ok(candidate)
}

/// Prune the oldest backup files in `.builder/backups/` until both
/// `policy.max_count` and `policy.max_bytes` are satisfied.
///
/// Any backup listed in `protected` (either as `.builder/backups/<name>` or
/// bare `<name>`) is never deleted.
pub fn prune_backups_with_policy(
    workspace_root: &Path,
    policy: BackupRetentionPolicy,
    protected: &HashSet<String>,
) -> Result<BackupPruneStats> {
    let builder_dir = workspace_root.join(".builder");
    let backups_dir = builder_dir.join("backups");
    for path in [&builder_dir, &backups_dir] {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Backup directory cannot be a symlink"
            );
        }
    }
    let Ok(entries) = std::fs::read_dir(&backups_dir) else {
        return Ok(BackupPruneStats::default());
    };

    let mut files: Vec<(PathBuf, String, SystemTime, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        files.push((path, name, mtime, meta.len()));
    }

    // Oldest first; tie-break by filename for deterministic pruning.
    files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(&b.1)));

    let mut remaining_files = files.len();
    let mut remaining_bytes: u64 = files.iter().map(|(_, _, _, len)| *len).sum();
    let mut removed_files = 0usize;
    let mut freed_bytes = 0u64;

    for (path, name, _, len) in files {
        if remaining_files <= policy.max_count && remaining_bytes <= policy.max_bytes {
            break;
        }
        let rel = format!("{BACKUPS_REL_DIR}/{name}");
        if protected.contains(&rel) || protected.contains(&name) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed_files += 1;
            freed_bytes += len;
            remaining_files = remaining_files.saturating_sub(1);
            remaining_bytes = remaining_bytes.saturating_sub(len);
        }
    }

    Ok(BackupPruneStats {
        removed_files,
        freed_bytes,
        remaining_files,
        remaining_bytes,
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

        let protected = HashSet::from([format!("{BACKUPS_REL_DIR}/02-protected")]);
        let stats = prune_backups_with_policy(
            temp.path(),
            BackupRetentionPolicy {
                max_count: 3,
                max_bytes: 350,
            },
            &protected,
        )
        .unwrap();

        assert_eq!(stats.removed_files, 2);
        assert_eq!(stats.freed_bytes, 200);
        assert_eq!(stats.remaining_files, 3);
        assert_eq!(stats.remaining_bytes, 300);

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
        assert_eq!(stats2.remaining_files, 2);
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

        let resolved = validate_backup_path(temp.path(), ".builder/backups/abc-123").unwrap();
        assert_eq!(resolved, dunce::canonicalize(&valid).unwrap());

        assert!(validate_backup_path(temp.path(), ".builder/backups/../write.lock").is_err());
        assert!(validate_backup_path(temp.path(), "/etc/passwd").is_err());
        assert!(validate_backup_path(temp.path(), ".builder/backups/sub/file").is_err());
        assert!(validate_backup_path(temp.path(), "src/main.rs").is_err());

        #[cfg(unix)]
        {
            let outside = temp.path().join("outside.txt");
            std::fs::write(&outside, "secret").unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("evil-link")).unwrap();
            assert!(validate_backup_path(temp.path(), ".builder/backups/evil-link").is_err());
        }
    }
}
