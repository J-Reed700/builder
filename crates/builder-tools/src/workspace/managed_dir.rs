//! Shared `.buildog/<subdir>` symlink verification, path validation, and
//! mtime/size-bounded pruning for workspace-managed directories (`backups`,
//! `tool-outputs`).

use anyhow::{Result, ensure};
use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

/// Descriptor for a `.buildog/<subdir>` directory managed by [`super::Workspace`].
#[derive(Debug, Clone, Copy)]
pub(super) struct ManagedDir {
    /// Subdirectory name under `.buildog/` (e.g. `"backups"` or `"tool-outputs"`).
    pub(super) subdir: &'static str,
    /// Human-readable label used in error messages (e.g. `"Backup"` or `"Tool output"`).
    pub(super) label: &'static str,
    /// Optional required filename suffix (e.g. `Some(".log")` for spill artifacts).
    pub(super) required_suffix: Option<&'static str>,
}

/// Retention bounds for pruning a [`ManagedDir`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RetentionCaps {
    pub(super) max_count: usize,
    pub(super) max_bytes: u64,
}

/// Summary returned after pruning a [`ManagedDir`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct PruneStats {
    pub(super) removed_files: usize,
    pub(super) freed_bytes: u64,
    pub(super) remaining_files: usize,
    pub(super) remaining_bytes: u64,
}

/// Verify that `path`, if it exists, is not a symlink.
pub(super) fn ensure_not_symlink(path: &Path, message: &str) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        ensure!(!meta.file_type().is_symlink(), "{message}");
    }
    Ok(())
}

impl ManagedDir {
    /// Return `<workspace_root>/.buildog/<subdir>` after verifying that neither
    /// `.buildog` nor `.buildog/<subdir>` is a symlink.
    pub(super) fn verified_dir(&self, workspace_root: &Path) -> Result<PathBuf> {
        let builder_dir = workspace_root.join(".buildog");
        let sub_dir = builder_dir.join(self.subdir);
        let msg = format!("{} directory cannot be a symlink", self.label);
        ensure_not_symlink(&builder_dir, &msg)?;
        ensure_not_symlink(&sub_dir, &msg)?;
        Ok(sub_dir)
    }

    /// Ensure `<workspace_root>/.buildog/<subdir>` exists without following
    /// symlinks.
    pub(super) fn ensure_dir(&self, workspace_root: &Path) -> Result<PathBuf> {
        let dir = self.verified_dir(workspace_root)?;
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Strip `.buildog/<subdir>/` (or `./.buildog/<subdir>/`) from a
    /// slash-normalized relative path, returning the bare filename segment.
    /// A chat saved before the rename names `.builder/`, whose files
    /// `buildog migrate --project` puts in the same place here.
    pub(super) fn strip_relative_prefix<'a>(&self, normalized: &'a str) -> Option<&'a str> {
        let normalized = normalized.strip_prefix("./").unwrap_or(normalized);
        let rest = normalized
            .strip_prefix(".buildog/")
            .or_else(|| normalized.strip_prefix(".builder/"))?;
        rest.strip_prefix(self.subdir)?.strip_prefix('/')
    }

    /// Validate that `filename` is a single safe member name inside this
    /// managed directory and resolve it without symlink or traversal escapes.
    ///
    /// When `must_exist` is `false`, a missing target returns its validated
    /// non-canonical path so the caller can distinguish absence from a security
    /// violation. When `must_exist` is `true`, a missing target returns an
    /// error.
    pub(super) fn resolve_member(
        &self,
        workspace_root: &Path,
        filename: &str,
        must_exist: bool,
    ) -> Result<PathBuf> {
        let suffix_ok = self
            .required_suffix
            .is_none_or(|suffix| filename.ends_with(suffix));
        ensure!(
            !filename.is_empty()
                && !filename.contains('/')
                && !filename.contains('\\')
                && !filename.contains("..")
                && filename != "."
                && suffix_ok
                && filename
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
            "Invalid {} filename: {filename:?}",
            self.label.to_ascii_lowercase()
        );

        let dir = self.verified_dir(workspace_root)?;
        let candidate = dir.join(filename);
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) => {
                ensure!(
                    !meta.file_type().is_symlink(),
                    "{} file cannot be a symlink",
                    self.label
                );
                ensure!(meta.is_file(), "{} path is not a regular file", self.label);
                let canonical_dir = dunce::canonicalize(&dir)?;
                let canonical_file = dunce::canonicalize(&candidate)?;
                ensure!(
                    canonical_file.starts_with(&canonical_dir),
                    "{} file escapes {} directory",
                    self.label,
                    self.label.to_ascii_lowercase()
                );
                Ok(canonical_file)
            }
            Err(error) if !must_exist && error.kind() == std::io::ErrorKind::NotFound => {
                Ok(candidate)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Prune the oldest regular, non-symlink files in this directory until both
    /// `caps.max_count` and `caps.max_bytes` are satisfied, skipping any file
    /// for which `is_protected(filename)` returns `true`.
    pub(super) fn prune(
        &self,
        workspace_root: &Path,
        caps: RetentionCaps,
        mut is_protected: impl FnMut(&str) -> bool,
    ) -> Result<PruneStats> {
        let dir = self.verified_dir(workspace_root)?;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Ok(PruneStats::default());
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
            if remaining_files <= caps.max_count && remaining_bytes <= caps.max_bytes {
                break;
            }
            if is_protected(&name) {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                removed_files += 1;
                freed_bytes += len;
                remaining_files = remaining_files.saturating_sub(1);
                remaining_bytes = remaining_bytes.saturating_sub(len);
            }
        }

        Ok(PruneStats {
            removed_files,
            freed_bytes,
            remaining_files,
            remaining_bytes,
        })
    }
}
