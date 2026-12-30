//! Checkpoint reconciliation and read-only restore planning.

use super::UndoManager;
use anyhow::{Context, Result, ensure};
use builder_core::domain::{
    memory::digest,
    session::{FileCheckpointRepository, TurnFileCheckpoint, TurnRepository},
};
use builder_tools::validate_backup_path;
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub(super) struct EffectiveCheckpoint {
    pub(super) path: String,
    pub(super) existed: bool,
    pub(super) backup_path: Option<String>,
    pub(super) before_sha256: Option<String>,
    /// What Builder last left on disk at this path.
    pub(super) after: AfterState,
    pub(super) latest_turn_id: i64,
}

/// The state Builder last left a file in, which external-edit detection
/// compares the disk against. A missing hash in a checkpoint means the turn
/// deleted the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AfterState {
    Absent,
    Hash(String),
}

impl AfterState {
    fn from_checkpoint(after_sha256: Option<String>) -> Self {
        after_sha256.map_or(Self::Absent, Self::Hash)
    }
}

/// What undo will do to one file.
pub(super) enum RestoreAction {
    /// Write the pre-turn bytes.
    Restore(Vec<u8>),
    /// Delete the file created during the undone turn(s).
    Delete,
    /// Leave the file alone: it already holds its pre-turn content.
    Keep,
}

pub(super) struct PlannedRestore {
    pub(super) entry: EffectiveCheckpoint,
    pub(super) action: RestoreAction,
    /// The file exists and differs from what Builder last wrote.
    pub(super) diverged: bool,
    pub(super) removed_externally: bool,
}

impl PlannedRestore {
    pub(super) fn external_change_warning(&self) -> Option<String> {
        let entry = &self.entry;
        if self.diverged {
            let action = if entry.existed {
                "restored to pre-turn backup"
            } else {
                "deleted as newly created in the undone turn"
            };
            let turn = entry.latest_turn_id;
            let change = match entry.after {
                AfterState::Absent => {
                    format!("recreated outside Buildog after turn {turn} deleted it")
                }
                AfterState::Hash(_) => {
                    format!("modified externally outside Buildog since turn {turn}")
                }
            };
            Some(format!(
                "{} was {change}; {action} (current content saved first)",
                entry.path
            ))
        } else if self.removed_externally
            && entry.existed
            && matches!(entry.after, AfterState::Hash(_))
            && matches!(self.action, RestoreAction::Restore(_))
        {
            Some(format!(
                "{} was removed externally since turn {}; recreating from pre-turn backup",
                entry.path, entry.latest_turn_id
            ))
        } else {
            None
        }
    }
}

impl UndoManager<'_> {
    /// The files undoing the last `turns` turns with `restore_files` would
    /// change or delete, by Builder's edits or by its shell commands: each
    /// recorded state compared with what is on disk now, reading only. A file already in its pre-turn state is not listed.
    ///
    /// # Errors
    /// Those of [`Self::undo_turns`] for a file that cannot be restored safely.
    pub fn files_to_restore(
        &self,
        store: &(impl FileCheckpointRepository + TurnRepository),
        session_id: &str,
        turns: usize,
    ) -> Result<Vec<String>> {
        let min_turn_id = store.rewind_cutoff_seq(session_id, turns)?;
        let raw = store.turn_file_checkpoints_from(session_id, min_turn_id)?;
        let (shell, raw) = super::git_shadow::plan(self.workspace, session_id, min_turn_id, raw);
        let mut files: Vec<String> = shell.changes().map(str::to_owned).collect();
        for entry in collapse_checkpoints(raw) {
            let planned = self.plan_entry(entry)?;
            if !matches!(planned.action, RestoreAction::Keep) {
                files.push(planned.entry.path);
            }
        }
        files.sort();
        Ok(files)
    }

    pub(super) fn plan_all(
        &self,
        checkpoints: Vec<TurnFileCheckpoint>,
    ) -> Result<Vec<PlannedRestore>> {
        let mut plan = Vec::new();
        for entry in collapse_checkpoints(checkpoints) {
            plan.push(self.plan_entry(entry)?);
        }
        Ok(plan)
    }

    /// Decide what undo does to one file, reading only. Fails when the file
    /// cannot be restored without losing data.
    fn plan_entry(&self, entry: EffectiveCheckpoint) -> Result<PlannedRestore> {
        let path = entry.path.clone();
        let target = self
            .workspace
            .validate_restore_target(&path)
            .with_context(|| format!("Refusing unsafe restore path '{path}'"))?;
        let current = match std::fs::read(&target) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("Cannot read '{path}' before undo"));
            }
        };
        let current_hash = current.as_deref().map(digest);
        // A file already in its pre-turn state was restored by an earlier
        // attempt: writing it again would only fake an external edit.
        let already_restored = if entry.existed {
            current_hash.is_some() && current_hash == entry.before_sha256
        } else {
            current_hash.is_none()
        };

        let action = if already_restored {
            RestoreAction::Keep
        } else if !entry.existed {
            RestoreAction::Delete
        } else {
            match self.read_backup(&entry)? {
                Some(bytes) => RestoreAction::Restore(bytes),
                None => anyhow::bail!(
                    "Cannot undo '{path}': its pre-turn backup {} and the file no longer matches its pre-turn content. Use /rewind --keep-files to archive the turn without restoring files.",
                    match entry.backup_path.as_deref() {
                        Some(rel) => format!("'{rel}' is missing"),
                        None => "was never recorded".to_owned(),
                    }
                ),
            }
        };
        let diverged = match (&current_hash, &entry.after) {
            (Some(now), AfterState::Hash(after)) => now != after,
            // The turn deleted it, so any content here is the user's.
            (Some(_), AfterState::Absent) => true,
            (None, _) => false,
        } && !matches!(action, RestoreAction::Keep);
        Ok(PlannedRestore {
            entry,
            action,
            diverged,
            removed_externally: current.is_none(),
        })
    }

    /// Read and integrity-check the pre-turn backup. `Ok(None)` means no
    /// backup exists; a backup that is unsafe or corrupt is an error.
    fn read_backup(&self, entry: &EffectiveCheckpoint) -> Result<Option<Vec<u8>>> {
        let Some(rel) = entry.backup_path.as_deref() else {
            return Ok(None);
        };
        let abs = validate_backup_path(self.workspace.root(), rel)
            .with_context(|| format!("Refusing unsafe backup path '{rel}' for '{}'", entry.path))?;
        if !abs.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&abs)
            .with_context(|| format!("Cannot read backup '{rel}' for '{}'", entry.path))?;
        if let Some(expected) = entry.before_sha256.as_deref() {
            ensure!(
                digest(&bytes) == expected,
                "Backup integrity check failed for '{}' ({rel}): SHA-256 mismatch",
                entry.path
            );
        }
        Ok(Some(bytes))
    }
}

/// Collapse checkpoints across one or more turns per path:
/// - earliest turn gives the true pre-turn state (`existed`, `backup_path`, `before_sha256`),
/// - latest turn gives the expected current disk state for external-edit detection.
pub(super) fn collapse_checkpoints(
    checkpoints: Vec<TurnFileCheckpoint>,
) -> Vec<EffectiveCheckpoint> {
    let mut by_path: BTreeMap<String, EffectiveCheckpoint> = BTreeMap::new();
    for cp in checkpoints {
        by_path
            .entry(cp.path.clone())
            .and_modify(|existing| {
                if cp.turn_id >= existing.latest_turn_id {
                    existing.after = AfterState::from_checkpoint(cp.after_sha256.clone());
                    existing.latest_turn_id = cp.turn_id;
                }
            })
            .or_insert_with(|| EffectiveCheckpoint {
                path: cp.path,
                existed: cp.existed,
                backup_path: cp.backup_path,
                before_sha256: cp.before_sha256,
                after: AfterState::from_checkpoint(cp.after_sha256),
                latest_turn_id: cp.turn_id,
            });
    }
    by_path.into_values().collect()
}
