//! Turn-linked file restoration for atomic `/undo` and upgraded `/rewind`.
//!
//! [`UndoManager`] reads durable `turn_file_checkpoints` from [`Store`],
//! collapses multi-turn edits per file to the earliest pre-turn state,
//! validates strict workspace path containment and backup integrity before
//! touching disk, restores modified files / deletes newly created files, warns
//! when a file was modified externally since the undone turn, and prunes newly
//! unreferenced backups.

use anyhow::{Context, Result, bail, ensure};
use builder_core::store::{Store, TurnFileCheckpoint};
use builder_tools::{Workspace, validate_backup_path};
use std::collections::BTreeMap;

/// Summary of filesystem changes performed while restoring to a turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileRestoreReport {
    /// Workspace-relative paths restored from backup to their pre-turn state.
    pub restored: Vec<String>,
    /// Workspace-relative paths deleted because they were newly created in the undone turn(s).
    pub deleted: Vec<String>,
    /// Human-readable warnings (external edits detected, missing backups, already removed files).
    pub warnings: Vec<String>,
}

impl FileRestoreReport {
    pub fn is_empty(&self) -> bool {
        self.restored.is_empty() && self.deleted.is_empty()
    }

    /// Format a concise one-line summary of restored and deleted files.
    pub fn format_summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.restored.is_empty() {
            parts.push(format!(
                "Restored {} file(s) ({})",
                self.restored.len(),
                format_path_list(&self.restored)
            ));
        }
        if !self.deleted.is_empty() {
            parts.push(format!(
                "deleted {} newly created file(s) ({})",
                self.deleted.len(),
                format_path_list(&self.deleted)
            ));
        }
        if parts.is_empty() {
            "No tracked workspace files were modified.".to_owned()
        } else {
            let mut summary = parts.join("; ");
            if let Some(first) = summary.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            summary.push('.');
            summary
        }
    }
}

/// Complete outcome of a turn-linked `/undo` or `/rewind` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoOutcome {
    /// Number of user turns archived.
    pub turns_undone: usize,
    /// Prompt text from the oldest undone turn.
    pub prompt: String,
    /// Interrupted tool calls closed with uncertain outcome.
    pub uncertain: usize,
    /// Filesystem restoration report (empty if `restore_files` was `false`).
    pub files: FileRestoreReport,
}

/// Coordinates turn-linked file checkpoints between [`Workspace`] and [`Store`].
pub struct UndoManager<'a> {
    workspace: &'a Workspace,
}

#[derive(Debug, Clone)]
struct EffectiveCheckpoint {
    path: String,
    existed: bool,
    backup_path: Option<String>,
    before_sha256: Option<String>,
    latest_after_sha256: Option<String>,
    latest_turn_id: i64,
}

impl<'a> UndoManager<'a> {
    pub fn new(workspace: &'a Workspace) -> Self {
        Self { workspace }
    }

    /// Restore all files tracked by `turn_file_checkpoints` for `session_id`
    /// starting at `min_turn_id` back to their pre-turn state.
    ///
    /// Performs full pre-flight containment, symlink, and backup-integrity
    /// validation across all targeted files *before* modifying anything on disk.
    pub fn restore_to_turn(
        &self,
        store: &Store,
        session_id: &str,
        min_turn_id: i64,
    ) -> Result<FileRestoreReport> {
        let raw = store.turn_file_checkpoints_from(session_id, min_turn_id)?;
        if raw.is_empty() {
            return Ok(FileRestoreReport::default());
        }
        let effective = collapse_checkpoints(raw);

        // Phase 1: pre-flight security & integrity validation across all files
        // before mutating any file on disk.
        let mut validated = Vec::with_capacity(effective.len());
        for entry in effective {
            let target_abs = self
                .workspace
                .validate_restore_target(&entry.path)
                .with_context(|| format!("Refusing unsafe restore path '{}'", entry.path))?;
            let backup_abs = if entry.existed {
                match entry.backup_path.as_deref() {
                    Some(rel) => {
                        let abs = validate_backup_path(self.workspace.root(), rel).with_context(
                            || format!("Refusing unsafe backup path '{rel}' for '{}'", entry.path),
                        )?;
                        if abs.exists()
                            && let Some(expected_before) = entry.before_sha256.as_deref()
                        {
                            let bytes = std::fs::read(&abs)?;
                            let actual = builder_core::memory::digest(&bytes);
                            ensure!(
                                actual == expected_before,
                                "Backup integrity check failed for '{}' ({rel}): SHA-256 mismatch",
                                entry.path
                            );
                        }
                        Some((rel.to_owned(), abs))
                    }
                    None => None,
                }
            } else {
                None
            };
            validated.push((entry, target_abs, backup_abs));
        }

        // Phase 2: apply restorations / deletions and report external edits.
        let mut report = FileRestoreReport::default();
        for (entry, target_abs, backup_abs) in validated {
            check_external_modification(&entry, &target_abs, &mut report);
            if entry.existed {
                match backup_abs {
                    Some((_, abs)) if abs.exists() => {
                        let bytes = std::fs::read(&abs)?;
                        self.workspace.restore_file_bytes(&entry.path, &bytes)?;
                        report.restored.push(entry.path);
                    }
                    Some((rel, _)) => {
                        report.warnings.push(format!(
                            "{}: backup file '{}' is missing; file was not restored",
                            entry.path, rel
                        ));
                    }
                    None => {
                        report.warnings.push(format!(
                            "{}: no backup snapshot was recorded; file was not restored",
                            entry.path
                        ));
                    }
                }
            } else if self.workspace.remove_created_file(&entry.path)? {
                report.deleted.push(entry.path);
            } else {
                report.warnings.push(format!(
                    "{}: newly created file was already absent on disk",
                    entry.path
                ));
            }
        }

        Ok(report)
    }

    /// Undo the last `turns` active user turns in `session_id`:
    /// 1. When `restore_files` is `true`, restores modified files from backup
    ///    and deletes files newly created in those turns.
    /// 2. Rewinds the conversation turns and clears their checkpoints in SQLite.
    /// 3. Prunes newly unreferenced backups in `.builder/backups/`.
    pub fn undo_turns(
        &self,
        store: &mut Store,
        session_id: &str,
        turns: usize,
        restore_files: bool,
        save_draft: bool,
    ) -> Result<UndoOutcome> {
        ensure!(turns >= 1, "Must undo at least 1 turn");
        let active_turns = store.active_user_turn_seqs(session_id)?;
        if active_turns.is_empty() {
            bail!("No previous user message to rewind");
        }
        ensure!(
            turns <= active_turns.len(),
            "Cannot undo {turns} turns: only {} active turn(s) exist",
            active_turns.len()
        );
        let min_turn_id = active_turns[active_turns.len() - turns];

        let files = if restore_files {
            self.restore_to_turn(store, session_id, min_turn_id)?
        } else {
            FileRestoreReport::default()
        };

        let restored_any = restore_files && !files.is_empty();
        let rewind = store.rewind_turns(session_id, turns, restored_any, save_draft)?;

        if let Ok(referenced) = store.referenced_backup_paths_for_workspace(self.workspace.root()) {
            self.workspace.set_protected_backups(referenced.clone());
            let _ = self.workspace.prune_backups(&referenced);
        }

        Ok(UndoOutcome {
            turns_undone: rewind.turns_rewound,
            prompt: rewind.prompt,
            uncertain: rewind.uncertain,
            files,
        })
    }
}

/// Convenience helper matching [`UndoManager::restore_to_turn`].
pub fn restore_to_turn(
    workspace: &Workspace,
    store: &Store,
    session_id: &str,
    min_turn_id: i64,
) -> Result<FileRestoreReport> {
    UndoManager::new(workspace).restore_to_turn(store, session_id, min_turn_id)
}

/// Collapse checkpoints across one or more turns per path:
/// - earliest turn gives the true pre-turn state (`existed`, `backup_path`, `before_sha256`),
/// - latest turn gives the expected current disk hash (`after_sha256`) for external-edit detection.
fn collapse_checkpoints(checkpoints: Vec<TurnFileCheckpoint>) -> Vec<EffectiveCheckpoint> {
    let mut by_path: BTreeMap<String, EffectiveCheckpoint> = BTreeMap::new();
    for cp in checkpoints {
        by_path
            .entry(cp.path.clone())
            .and_modify(|existing| {
                if cp.turn_id >= existing.latest_turn_id {
                    existing.latest_after_sha256 = cp.after_sha256.clone();
                    existing.latest_turn_id = cp.turn_id;
                }
            })
            .or_insert_with(|| EffectiveCheckpoint {
                path: cp.path,
                existed: cp.existed,
                backup_path: cp.backup_path,
                before_sha256: cp.before_sha256,
                latest_after_sha256: cp.after_sha256,
                latest_turn_id: cp.turn_id,
            });
    }
    by_path.into_values().collect()
}

fn check_external_modification(
    entry: &EffectiveCheckpoint,
    target_abs: &std::path::Path,
    report: &mut FileRestoreReport,
) {
    let Some(expected_after) = entry.latest_after_sha256.as_deref() else {
        return;
    };
    match std::fs::read(target_abs) {
        Ok(current_bytes) => {
            let current_hash = builder_core::memory::digest(&current_bytes);
            if current_hash != expected_after {
                let action = if entry.existed {
                    "restored to pre-turn backup"
                } else {
                    "deleted as newly created in the undone turn"
                };
                report.warnings.push(format!(
                    "{} was modified externally outside Builder since turn {}; {action}",
                    entry.path, entry.latest_turn_id
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if entry.existed {
                report.warnings.push(format!(
                    "{} was removed externally since turn {}; recreating from pre-turn backup",
                    entry.path, entry.latest_turn_id
                ));
            }
        }
        Err(_) => {}
    }
}

fn format_path_list(paths: &[String]) -> String {
    const LIMIT: usize = 6;
    if paths.len() <= LIMIT {
        paths.join(", ")
    } else {
        format!(
            "{}, +{} more",
            paths[..LIMIT].join(", "),
            paths.len() - LIMIT
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::{
        protocol::{Message, Role},
        store::TurnFileCheckpointInput,
    };
    use builder_tools::Action;

    #[tokio::test]
    async fn undo_restores_modified_and_deletes_created_files_across_turns() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("existing.txt"), "v0\n").unwrap();

        let workspace = Workspace::new(dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("undo", "local", dir.path(), "system").unwrap();

        // Turn 1: edit existing.txt twice (v0 -> v1 -> v2) and create new_a.txt.
        store
            .append(&session, &Message::text(Role::User, "turn 1"))
            .unwrap();
        let turn1 = store.latest_user_seq(&session).unwrap();
        workspace
            .inspect(&Action::ReadFile {
                path: "existing.txt".into(),
                start_line: None,
                end_line: None,
            })
            .unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "existing.txt".into(),
                old: "v0".into(),
                new: "v1".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            assert!(
                store
                    .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                        session_id: &session,
                        turn_id: turn1,
                        path: &rec.relative_path,
                        existed: rec.existed,
                        backup_path: rec.backup_path.as_deref(),
                        before_sha256: rec.before_sha256.as_deref(),
                        after_sha256: Some(&rec.after_sha256),
                    })
                    .unwrap()
            );
        }
        // Second edit to same file in Turn 1 must keep earliest pre-turn state (v0).
        workspace
            .execute(&Action::EditFile {
                path: "existing.txt".into(),
                old: "v1".into(),
                new: "v2".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            assert!(
                !store
                    .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                        session_id: &session,
                        turn_id: turn1,
                        path: &rec.relative_path,
                        existed: rec.existed,
                        backup_path: rec.backup_path.as_deref(),
                        before_sha256: rec.before_sha256.as_deref(),
                        after_sha256: Some(&rec.after_sha256),
                    })
                    .unwrap(),
                "second edit in same turn must not overwrite earliest checkpoint"
            );
        }
        workspace
            .execute(&Action::WriteFile {
                path: "nested/new_a.txt".into(),
                content: "created in turn 1\n".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            assert!(!rec.existed);
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: turn1,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        store
            .append(&session, &Message::text(Role::Assistant, "done 1"))
            .unwrap();

        // Turn 2: edit existing.txt again (v2 -> v3) and edit nested/new_a.txt.
        store
            .append(&session, &Message::text(Role::User, "turn 2"))
            .unwrap();
        let turn2 = store.latest_user_seq(&session).unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "existing.txt".into(),
                old: "v2".into(),
                new: "v3".into(),
            })
            .await
            .unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "nested/new_a.txt".into(),
                old: "created in turn 1".into(),
                new: "edited in turn 2".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: turn2,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        store
            .append(&session, &Message::text(Role::Assistant, "done 2"))
            .unwrap();

        // Undo 1 turn: existing.txt -> v2, nested/new_a.txt -> "created in turn 1\n".
        let outcome1 = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap();
        assert_eq!(outcome1.turns_undone, 1);
        assert_eq!(outcome1.prompt, "turn 2");
        assert_eq!(
            outcome1.files.restored,
            vec!["existing.txt", "nested/new_a.txt"]
        );
        assert!(outcome1.files.deleted.is_empty());
        assert!(outcome1.files.warnings.is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("existing.txt")).unwrap(),
            "v2\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("nested/new_a.txt")).unwrap(),
            "created in turn 1\n"
        );

        // Undo turn 1: existing.txt -> v0 (skipping v1!), nested/new_a.txt deleted.
        let outcome2 = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap();
        assert_eq!(outcome2.turns_undone, 1);
        assert_eq!(outcome2.prompt, "turn 1");
        assert_eq!(outcome2.files.restored, vec!["existing.txt"]);
        assert_eq!(outcome2.files.deleted, vec!["nested/new_a.txt"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("existing.txt")).unwrap(),
            "v0\n"
        );
        assert!(!dir.path().join("nested/new_a.txt").exists());
    }

    #[tokio::test]
    async fn undo_warns_on_external_modification_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.txt"), "before\n").unwrap();

        let workspace = Workspace::new(dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("undo-warn", "local", dir.path(), "system")
            .unwrap();
        store
            .append(&session, &Message::text(Role::User, "edit app"))
            .unwrap();
        let turn1 = store.latest_user_seq(&session).unwrap();
        workspace
            .inspect(&Action::ReadFile {
                path: "app.txt".into(),
                start_line: None,
                end_line: None,
            })
            .unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "app.txt".into(),
                old: "before".into(),
                new: "after".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: turn1,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        // External edit outside Builder.
        std::fs::write(dir.path().join("app.txt"), "externally edited\n").unwrap();

        let outcome = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap();
        assert_eq!(outcome.files.restored, vec!["app.txt"]);
        assert_eq!(outcome.files.warnings.len(), 1);
        assert!(
            outcome.files.warnings[0].contains("modified externally"),
            "{:?}",
            outcome.files.warnings
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("app.txt")).unwrap(),
            "before\n"
        );

        // Traversal checkpoint must be refused before mutating anything.
        store
            .append(&session, &Message::text(Role::User, "bad cp"))
            .unwrap();
        let bad_turn = store.latest_user_seq(&session).unwrap();
        store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &session,
                turn_id: bad_turn,
                path: "../escape.txt",
                existed: false,
                backup_path: None,
                before_sha256: None,
                after_sha256: None,
            })
            .unwrap();
        let err = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unsafe restore path") || err.contains("escapes"),
            "{err}"
        );
    }
}
