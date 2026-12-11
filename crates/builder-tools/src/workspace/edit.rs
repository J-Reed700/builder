//! Editing: the one atomic, backed-up, optimistic-concurrency write every
//! mutating tool goes through, and the exact-text replacement behind
//! `edit_file` and `multi_edit`.

use super::{
    FileMutationRecord, MAX_FILE, Workspace, backups, patch, paths::verify_no_symlink_ancestors,
    truncate,
};
use anyhow::{Result, bail, ensure};
use fs2::FileExt;
use std::{
    io::Write,
    path::{Path, PathBuf},
};

impl Workspace {
    pub(crate) fn write(
        &self,
        path: &Path,
        content: &str,
        expected: Option<&str>,
    ) -> Result<(String, Option<FileMutationRecord>)> {
        ensure!(content.len() as u64 <= MAX_FILE, "Write exceeds 2 MiB");
        if path.exists() {
            ensure!(path.is_file(), "Not a regular file");
            ensure!(
                std::fs::metadata(path)?.len() <= MAX_FILE,
                "Existing file exceeds 2 MiB; refusing an unbounded read or backup"
            );
        }
        // Lock-free fast path: identical content needs neither the write lock
        // (which creates `.builder/`) nor a prior read of the file.
        if path.exists() && std::fs::read(path)? == content.as_bytes() {
            self.remember(
                path,
                builder_core::domain::memory::digest(content.as_bytes()),
            );
            return Ok((
                format!(
                    "UNCHANGED: {} already has the requested contents; no file was written",
                    path.display()
                ),
                None,
            ));
        }
        ensure!(
            !path.exists() || expected.is_some(),
            "Existing file has not been read in this workspace; refusing to overwrite it. Read the current file and retry."
        );
        let _lock = self.write_lock()?;
        let mut backup: Option<(PathBuf, String)> = None;
        let mut before_sha256: Option<String> = None;
        let existed = path.exists();
        if existed {
            ensure!(path.is_file(), "Not a regular file");
            ensure!(
                std::fs::metadata(path)?.len() <= MAX_FILE,
                "Existing file exceeds 2 MiB; refusing an unbounded backup"
            );
            let current = std::fs::read(path)?;
            let current_hash = builder_core::domain::memory::digest(&current);
            ensure!(
                expected.is_some_and(|hash| hash == current_hash),
                "File changed since it was read (or has not been read in this workspace); refusing to overwrite newer contents. Read the current file and retry."
            );
            before_sha256 = Some(current_hash);
            backup = Some(backups::create_backup(&self.root, path)?);
        }
        if !existed {
            ensure!(
                expected.is_none(),
                "File was removed since it was read; refusing to recreate it"
            );
            // Auto-create missing parent directories strictly inside workspace root.
            if let Some(parent) = path.parent()
                && !parent.exists()
            {
                ensure!(
                    parent.starts_with(&self.root),
                    "Parent directory escapes the workspace"
                );
                verify_no_symlink_ancestors(&self.root, parent)?;
                std::fs::create_dir_all(parent)?;
                let canonical_parent = dunce::canonicalize(parent)?;
                ensure!(
                    canonical_parent.starts_with(&self.root),
                    "Created parent directory escapes the workspace"
                );
            }
        }
        let tmp = path.with_file_name(format!(".builder-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> Result<Option<std::io::Error>> {
            let mut file = std::fs::File::options()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            if path.exists() {
                file.set_permissions(std::fs::metadata(path)?.permissions())?;
            }
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            if path.exists() {
                let now = std::fs::read(path)?;
                ensure!(
                    expected.is_some_and(|hash| hash == builder_core::domain::memory::digest(&now)),
                    "File changed during write; refusing to overwrite newer contents"
                );
            } else {
                ensure!(
                    expected.is_none(),
                    "File was removed during write; refusing to recreate it"
                );
            }
            Ok(builder_config::files::atomic_file::replace_file(
                &tmp, path,
            )?)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
            if let Some((backup_abs, _)) = &backup {
                let _ = std::fs::remove_file(backup_abs);
            }
        }
        let flush_warning = result?;
        let after_sha256 = builder_core::domain::memory::digest(content.as_bytes());
        self.remember(path, after_sha256.clone());
        let backup_rel = backup.as_ref().map(|(_, rel)| rel.clone());
        let mutation = path
            .strip_prefix(&self.root)
            .ok()
            .map(|rel| FileMutationRecord {
                relative_path: rel.to_string_lossy().replace('\\', "/"),
                existed,
                backup_path: backup_rel.clone(),
                before_sha256,
                after_sha256,
            });
        if backup_rel.is_some() {
            let mut protected = self
                .protected_backups
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(rel) = &backup_rel {
                protected.insert(rel.clone());
            }
            let _ = backups::prune_backups_with_policy(&self.root, self.backup_policy, &protected);
        }
        let receipt = format!(
            "Wrote {} bytes to {}.{}{}",
            content.len(),
            path.display(),
            backup
                .map(|(p, _)| format!(" Backup: {}", p.display()))
                .unwrap_or_default(),
            flush_warning
                .map(|error| format!(
                    " Warning: the directory entry could not be flushed to disk, so the write may not survive a crash: {error}"
                ))
                .unwrap_or_default()
        );
        Ok((receipt, mutation))
    }

    /// [`Self::write`], keeping the record of the mutation it made for the
    /// caller that is running the action.
    pub(super) fn record_write(
        &self,
        path: &Path,
        content: &str,
        expected: Option<&str>,
        mutations: &mut Vec<FileMutationRecord>,
    ) -> Result<String> {
        let (receipt, mutation) = self.write(path, content, expected)?;
        mutations.extend(mutation);
        Ok(receipt)
    }

    pub(super) fn remember(&self, path: &Path, hash: String) {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), hash);
    }

    pub(super) fn observed_hash(&self, path: &Path) -> Option<String> {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .cloned()
    }

    pub(super) fn write_lock(&self) -> Result<std::fs::File> {
        let metadata = self.root.join(".builder");
        if let Ok(meta) = std::fs::symlink_metadata(&metadata) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Builder metadata cannot be a symlink"
            );
        }
        std::fs::create_dir_all(&metadata)?;
        let lock_path = metadata.join("write.lock");
        if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Write lock cannot be a symlink"
            );
        }
        // Advisory lock shared by Builder processes; unrelated editors do not
        // participate, so the destination is also rechecked before rename.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        file.lock_exclusive()?;
        Ok(file)
    }
}

/// Replace exact text: once and uniquely, or every occurrence when `all`.
/// A failed match returns a diagnostic anchor, never a fuzzy replacement.
pub(super) fn replace(content: &str, old: &str, new: &str, all: bool) -> Result<String> {
    ensure!(!old.is_empty(), "Old text cannot be empty");
    ensure!(
        old != new,
        "Old and new text are identical; file unchanged. Propose an actual change or report the existing result."
    );
    let matches = content.matches(old).count();
    if all && matches > 0 {
        return Ok(content.replace(old, new));
    }
    if matches == 1 {
        return Ok(content.replacen(old, new, 1));
    }
    let mut hint = String::new();
    if matches == 0
        && let Some(anchor) = old.lines().find(|line| !line.trim().is_empty())
    {
        let mut candidates = content
            .lines()
            .enumerate()
            .filter(|(_, line)| line.trim() == anchor.trim());
        if let Some((index, _)) = candidates.next()
            && candidates.next().is_none()
        {
            let snippet = content
                .lines()
                .skip(index)
                .take(8)
                .map(str::to_owned)
                .collect::<Vec<_>>()
                .join("\n");
            hint = format!(
                " A possible first-line anchor is at line {}. Current source, without line-number prefixes:\n{}",
                index + 1,
                truncate(snippet, 2048)
            );
        }
    }
    let expectation = if all {
        "Old text must match at least once"
    } else {
        "Old text must match exactly once"
    };
    let uniqueness = if matches > 1 {
        " Add surrounding lines to make it unique, or set replace_all when every occurrence should change."
    } else {
        ""
    };
    bail!(
        "{expectation}; found {matches} matches. File unchanged. Preserve source indentation and actual newlines in old/new; do not copy line-number prefixes. Use a unique exact block.{uniqueness}{hint}"
    )
}

pub(super) fn format_patch_receipt(receipt: String, outcome: &patch::PatchOutcome) -> String {
    if outcome.fuzzy_hunks > 0 {
        format!(
            "{receipt} (applied {} hunk(s), {} with fuzzy offset)",
            outcome.hunks_applied, outcome.fuzzy_hunks
        )
    } else {
        format!("{receipt} (applied {} hunk(s))", outcome.hunks_applied)
    }
}
