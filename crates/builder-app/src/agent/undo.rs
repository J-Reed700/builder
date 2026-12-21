//! Turn-linked file restoration for `/undo` and `/rewind`.
//!
//! [`UndoManager`] reads durable `turn_file_checkpoints` from the
//! [`SessionRepository`], collapses multi-turn edits per file to the earliest
//! pre-turn state, and validates strict workspace path containment and backup
//! integrity for every file before touching disk. A missing or pruned backup
//! aborts the whole undo unless the file is provably unchanged since before the
//! turn. Content that was edited outside Builder since the undone turn is
//! copied to a fresh backup before it is overwritten or deleted, and each copy
//! is reported. A file that already holds its pre-turn state (an undo being
//! retried) is left alone and never reported as an external edit.
//!
//! Undo restores file *content*, not mode: checkpoints do not record
//! permissions, so a restored or recreated file keeps the mode it has now (or
//! the default for a recreated one).
//!
//! The undo is all-or-nothing in its *validation*, not transactional across
//! the filesystem and the journal: files are restored one at a time (each write
//! is temp-and-rename), then the journal is rewound in a single SQLite
//! transaction. If a write fails midway, the files already restored stay
//! restored and the journal is not rewound, so the turn's checkpoints remain
//! and a retry converges. Partial restores are deliberately not offered: they
//! would leave the workspace in a mix of pre- and post-turn states that no
//! checkpoint describes, so the error names the offending file instead.

use anyhow::{Context, Result, ensure};
use builder_core::{
    domain::memory::digest,
    domain::session::{
        FileCheckpointRepository, JournalRepository, TurnFileCheckpoint, TurnRepository,
    },
};
use builder_tools::{Workspace, validate_backup_path};
use std::collections::BTreeMap;

/// Summary of filesystem changes performed while restoring to a turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileRestoreReport {
    /// Workspace-relative paths restored from backup to their pre-turn state.
    pub restored: Vec<String>,
    /// Workspace-relative paths deleted because they were newly created in the undone turn(s).
    pub deleted: Vec<String>,
    /// Workspace-relative paths that already held their pre-turn state, so
    /// nothing was written (an undo that is being retried).
    pub unchanged: Vec<String>,
    /// `(path, backup)` pairs: content found on disk that Builder did not write
    /// was copied to the workspace-relative `backup` before being overwritten
    /// or deleted.
    pub external_backups: Vec<(String, String)>,
    /// Human-readable warnings (external edits detected, already removed files).
    pub warnings: Vec<String>,
}

impl FileRestoreReport {
    pub fn is_empty(&self) -> bool {
        self.restored.is_empty() && self.deleted.is_empty()
    }

    /// Whether undo found tracked files at all, including ones that already
    /// held their pre-turn state.
    pub fn touched_tracked_files(&self) -> bool {
        !self.is_empty() || !self.unchanged.is_empty()
    }

    /// Format a concise summary of restored and deleted files and any backups
    /// of externally edited content. Warnings are listed separately by callers.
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
                "Deleted {} newly created file(s) ({})",
                self.deleted.len(),
                format_path_list(&self.deleted)
            ));
        }
        if !self.external_backups.is_empty() {
            let saved: Vec<String> = self
                .external_backups
                .iter()
                .map(|(path, backup)| format!("{path} -> {backup}"))
                .collect();
            parts.push(format!(
                "Saved {} externally edited version(s) first ({})",
                saved.len(),
                format_path_list(&saved)
            ));
        }
        if parts.is_empty() {
            if self.warnings.is_empty() {
                "No tracked workspace files were modified.".to_owned()
            } else {
                "No tracked workspace files were changed; see the warnings.".to_owned()
            }
        } else {
            format!("{}.", parts.join("; "))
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
    /// The pictures on every user message that was archived, oldest first.
    /// A rewound draft is text, so these are named for the user to re-attach.
    pub pictures: Vec<String>,
}

/// Coordinates turn-linked file checkpoints between [`Workspace`] and the
/// [`SessionRepository`].
pub struct UndoManager<'a> {
    workspace: &'a Workspace,
}

impl<'a> UndoManager<'a> {
    pub fn new(workspace: &'a Workspace) -> Self {
        Self { workspace }
    }

    /// Restore all files tracked by `turn_file_checkpoints` for `session_id`
    /// starting at `min_turn_id` back to their pre-turn state.
    ///
    /// Plans every file (containment, symlink and backup-integrity checks, and
    /// a read of its current content) and saves externally edited content
    /// *before* modifying anything. Any file that cannot be restored safely
    /// fails the whole call with an error naming it.
    pub fn restore_to_turn(
        &self,
        store: &dyn FileCheckpointRepository,
        session_id: &str,
        min_turn_id: i64,
    ) -> Result<FileRestoreReport> {
        let raw = store.turn_file_checkpoints_from(session_id, min_turn_id)?;
        if raw.is_empty() {
            return Ok(FileRestoreReport::default());
        }
        let mut plan = Vec::new();
        for entry in collapse_checkpoints(raw) {
            plan.push(self.plan_entry(entry)?);
        }

        let mut report = FileRestoreReport::default();
        for planned in &plan {
            if let Some(warning) = planned.external_change_warning() {
                report.warnings.push(warning);
            }
            if planned.diverged {
                let (backup, _) = self
                    .workspace
                    .create_file_backup(&planned.entry.path)
                    .with_context(|| {
                        format!(
                            "'{}' was edited outside Builder and its current content could not be saved before undo",
                            planned.entry.path
                        )
                    })?;
                report
                    .external_backups
                    .push((planned.entry.path.clone(), backup));
            }
        }

        for planned in plan {
            let path = planned.entry.path;
            match planned.action {
                RestoreAction::Restore(bytes) => {
                    let warning = self
                        .workspace
                        .restore_file_bytes(&path, &bytes)
                        .with_context(|| format!("Failed to restore '{path}'"))?;
                    report.warnings.extend(warning);
                    report.restored.push(path);
                }
                RestoreAction::Delete => {
                    self.workspace
                        .remove_created_file(&path)
                        .with_context(|| format!("Failed to delete '{path}'"))?;
                    report.deleted.push(path);
                }
                RestoreAction::Keep => report.unchanged.push(path),
            }
        }
        Ok(report)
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

    /// The files undoing the last `turns` turns with `restore_files` would
    /// change or delete: each checkpoint compared with what is on disk now,
    /// reading only. A file already in its pre-turn state is not listed.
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
        let mut files = Vec::new();
        for entry in collapse_checkpoints(raw) {
            let planned = self.plan_entry(entry)?;
            if !matches!(planned.action, RestoreAction::Keep) {
                files.push(planned.entry.path);
            }
        }
        files.sort();
        Ok(files)
    }

    /// Undo the last `turns` active user turns in `session_id`:
    /// 1. When `restore_files` is `true`, restores modified files from backup
    ///    and deletes files newly created in those turns (see the module docs
    ///    for what is and is not atomic).
    /// 2. Rewinds the conversation turns and clears their checkpoints in SQLite.
    /// 3. Prunes newly unreferenced backups in `.builder/backups/`.
    pub fn undo_turns(
        &self,
        store: &mut (impl JournalRepository + TurnRepository + FileCheckpointRepository),
        session_id: &str,
        turns: usize,
        restore_files: bool,
        save_draft: bool,
    ) -> Result<UndoOutcome> {
        let min_turn_id = store.rewind_cutoff_seq(session_id, turns)?;
        let before = store.messages(session_id)?;

        let files = if restore_files {
            self.restore_to_turn(store, session_id, min_turn_id)?
        } else {
            FileRestoreReport::default()
        };

        let restored_any = restore_files && files.touched_tracked_files();
        let rewind = store
            .rewind_turns(session_id, turns, restored_any, save_draft)
            .context(
                "Files were restored but the conversation could not be rewound; run the undo again",
            )?;

        if let Ok(mut protected) = store.backups_to_keep(session_id) {
            // Saved copies of external edits have no checkpoint, so protect them
            // explicitly; afterwards they age out under the normal retention caps.
            protected.extend(files.external_backups.iter().map(|(_, b)| b.clone()));
            self.workspace.set_protected_backups(protected.clone());
            let _ = self.workspace.prune_backups(&protected);
        }

        // What the rewind took off the end of the conversation.
        let kept = store.messages(session_id)?.len();
        let pictures = before
            .iter()
            .skip(kept)
            .flat_map(|message| message.images.iter().map(|image| image.name.clone()))
            .collect();
        Ok(UndoOutcome {
            pictures,
            turns_undone: rewind.turns_rewound,
            prompt: rewind.prompt,
            uncertain: rewind.uncertain,
            files,
        })
    }
}

#[derive(Debug, Clone)]
struct EffectiveCheckpoint {
    path: String,
    existed: bool,
    backup_path: Option<String>,
    before_sha256: Option<String>,
    /// What Builder last left on disk at this path.
    after: AfterState,
    latest_turn_id: i64,
}

/// The state Builder last left a file in, which external-edit detection
/// compares the disk against. A missing hash in a checkpoint means the turn
/// deleted the file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AfterState {
    Absent,
    Hash(String),
}

impl AfterState {
    fn from_checkpoint(after_sha256: Option<String>) -> Self {
        after_sha256.map_or(Self::Absent, Self::Hash)
    }
}

/// What undo will do to one file.
enum RestoreAction {
    /// Write the pre-turn bytes.
    Restore(Vec<u8>),
    /// Delete the file created during the undone turn(s).
    Delete,
    /// Leave the file alone: it already holds its pre-turn content.
    Keep,
}

struct PlannedRestore {
    entry: EffectiveCheckpoint,
    action: RestoreAction,
    /// The file exists and differs from what Builder last wrote.
    diverged: bool,
    removed_externally: bool,
}

impl PlannedRestore {
    fn external_change_warning(&self) -> Option<String> {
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
                    format!("recreated outside Builder after turn {turn} deleted it")
                }
                AfterState::Hash(_) => {
                    format!("modified externally outside Builder since turn {turn}")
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

/// Collapse checkpoints across one or more turns per path:
/// - earliest turn gives the true pre-turn state (`existed`, `backup_path`, `before_sha256`),
/// - latest turn gives the expected current disk state for external-edit detection.
fn collapse_checkpoints(checkpoints: Vec<TurnFileCheckpoint>) -> Vec<EffectiveCheckpoint> {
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
    use builder_core::domain::{
        image::ImageRepository,
        protocol::{Function, Message, Role, ToolCall},
        session::SessionRepository,
    };
    use builder_store::Store;
    use builder_store::TurnFileCheckpointInput;
    use builder_tools::Action;

    #[tokio::test]
    async fn a_rewind_names_the_pictures_of_every_message_it_goes_back_past() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("undo", "local", dir.path(), "system").unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend([0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]);
        let turn = |store: &mut Store, text: &str, pictures: &[&str]| {
            let images = pictures
                .iter()
                .enumerate()
                .map(|(n, name)| {
                    let mut data = png.clone();
                    data.push(n as u8);
                    builder_core::domain::image::ImageRef::attach(name, &data).unwrap()
                })
                .collect();
            store
                .append(
                    &session,
                    &Message::text(Role::User, text).with_images(images),
                )
                .unwrap();
            store
                .append(&session, &Message::text(Role::Assistant, "ok"))
                .unwrap();
        };
        turn(&mut store, "one", &["a.png"]);
        turn(&mut store, "two", &["b.png", "c.png"]);
        // The last user message is a synthetic one with no pictures.
        turn(&mut store, "continue", &[]);
        let outcome = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 3, true, false)
            .unwrap();
        assert_eq!(outcome.turns_undone, 3);
        assert_eq!(outcome.pictures, ["a.png", "b.png", "c.png"]);
        // One turn back names only that turn's.
        turn(&mut store, "again", &["d.png"]);
        turn(&mut store, "more", &["e.png"]);
        let outcome = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap();
        assert_eq!(outcome.pictures, ["e.png"]);
    }

    #[tokio::test]
    async fn a_rewind_works_when_the_pictures_have_expired() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("undo", "local", dir.path(), "system").unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend([0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]);
        let picture = builder_core::domain::image::ImageRef::attach("gone.png", &png).unwrap();
        store
            .append(
                &session,
                &Message::text(Role::User, "look").with_images(vec![picture.clone()]),
            )
            .unwrap();
        store
            .append(&session, &Message::text(Role::Assistant, "ok"))
            .unwrap();
        // Expired: the store drops it.
        assert_eq!(store.expire_images_unused_since(i64::MAX).unwrap(), 1);
        assert_eq!(store.image_data(&picture).unwrap(), None);
        let outcome = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap();
        assert_eq!(outcome.turns_undone, 1);
        assert_eq!(outcome.pictures, ["gone.png"]);
    }

    #[tokio::test]
    async fn undo_restores_modified_and_deletes_created_files_across_turns() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("existing.txt"), "v0\n").unwrap();

        let workspace = Workspace::unenforced(dir.path()).unwrap();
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
                hashline: false,
            })
            .unwrap();
        let recorded = workspace
            .execute_recorded(
                &Action::EditFile {
                    path: "existing.txt".into(),
                    old: "v0".into(),
                    new: "v1".into(),
                    replace_all: None,
                    start_anchor: None,
                    end_anchor: None,
                },
                None,
            )
            .await;
        recorded.result.unwrap();
        for rec in recorded.mutations {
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
        let recorded = workspace
            .execute_recorded(
                &Action::EditFile {
                    path: "existing.txt".into(),
                    old: "v1".into(),
                    new: "v2".into(),
                    replace_all: None,
                    start_anchor: None,
                    end_anchor: None,
                },
                None,
            )
            .await;
        recorded.result.unwrap();
        for rec in recorded.mutations {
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
        let recorded = workspace
            .execute_recorded(
                &Action::WriteFile {
                    path: "nested/new_a.txt".into(),
                    content: "created in turn 1\n".into(),
                },
                None,
            )
            .await;
        recorded.result.unwrap();
        for rec in recorded.mutations {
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
        let mut mutations = Vec::new();
        for edit in [
            Action::EditFile {
                path: "existing.txt".into(),
                old: "v2".into(),
                new: "v3".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
            Action::EditFile {
                path: "nested/new_a.txt".into(),
                old: "created in turn 1".into(),
                new: "edited in turn 2".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
        ] {
            let recorded = workspace.execute_recorded(&edit, None).await;
            recorded.result.unwrap();
            mutations.extend(recorded.mutations);
        }
        for rec in mutations {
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

        let workspace = Workspace::unenforced(dir.path()).unwrap();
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
                hashline: false,
            })
            .unwrap();
        let recorded = workspace
            .execute_recorded(
                &Action::EditFile {
                    path: "app.txt".into(),
                    old: "before".into(),
                    new: "after".into(),
                    replace_all: None,
                    start_anchor: None,
                    end_anchor: None,
                },
                None,
            )
            .await;
        recorded.result.unwrap();
        for rec in recorded.mutations {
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
        // The user's edit must stay recoverable, and the summary must say where.
        let [(path, backup)] = outcome.files.external_backups.as_slice() else {
            panic!("expected one external backup: {:?}", outcome.files);
        };
        assert_eq!(path, "app.txt");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(backup)).unwrap(),
            "externally edited\n"
        );
        assert!(outcome.files.format_summary().contains(backup.as_str()));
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

    /// Edit `path` through the workspace and record its checkpoint for the
    /// latest user turn.
    async fn edit_and_record(
        workspace: &Workspace,
        store: &mut Store,
        session: &str,
        path: &str,
        old: &str,
        new: &str,
    ) {
        let turn = store.latest_user_seq(session).unwrap();
        workspace
            .inspect(&Action::ReadFile {
                path: path.into(),
                start_line: None,
                end_line: None,
                hashline: false,
            })
            .unwrap();
        let recorded = workspace
            .execute_recorded(
                &Action::EditFile {
                    path: path.into(),
                    old: old.into(),
                    new: new.into(),
                    replace_all: None,
                    start_anchor: None,
                    end_anchor: None,
                },
                None,
            )
            .await;
        recorded.result.unwrap();
        for rec in recorded.mutations {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: session,
                    turn_id: turn,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
    }

    #[tokio::test]
    async fn externally_deleting_a_created_file_keeps_its_content_recoverable() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("undo", "local", dir.path(), "system").unwrap();
        store
            .append(&session, &Message::text(Role::User, "make"))
            .unwrap();
        let turn = store.latest_user_seq(&session).unwrap();
        let recorded = workspace
            .execute_recorded(
                &Action::WriteFile {
                    path: "made.txt".into(),
                    content: "from builder\n".into(),
                },
                None,
            )
            .await;
        recorded.result.unwrap();
        for rec in recorded.mutations {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: turn,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: None,
                    before_sha256: None,
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        std::fs::write(dir.path().join("made.txt"), "user kept typing\n").unwrap();

        let outcome = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap();
        assert_eq!(outcome.files.deleted, vec!["made.txt"]);
        let [(_, backup)] = outcome.files.external_backups.as_slice() else {
            panic!("{:?}", outcome.files);
        };
        assert_eq!(
            std::fs::read_to_string(dir.path().join(backup)).unwrap(),
            "user kept typing\n"
        );
    }

    #[tokio::test]
    async fn missing_backup_aborts_before_files_or_journal_change() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a0\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "b0\n").unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("undo", "local", dir.path(), "system").unwrap();
        store
            .append(&session, &Message::text(Role::User, "edit both"))
            .unwrap();
        edit_and_record(&workspace, &mut store, &session, "a.txt", "a0", "a1").await;
        edit_and_record(&workspace, &mut store, &session, "b.txt", "b0", "b1").await;
        let checkpoints = store.turn_file_checkpoints_for_session(&session).unwrap();
        let b_backup = checkpoints
            .iter()
            .find(|c| c.path == "b.txt")
            .and_then(|c| c.backup_path.clone())
            .unwrap();
        std::fs::remove_file(dir.path().join(&b_backup)).unwrap();

        let err = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("b.txt") && err.contains("missing"), "{err}");
        // a.txt sorts first, yet nothing was restored and the turn is still active.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "a1\n"
        );
        assert_eq!(store.active_user_turn_seqs(&session).unwrap().len(), 1);
        assert_eq!(
            store
                .turn_file_checkpoints_for_session(&session)
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn missing_backup_is_harmless_when_file_already_matches_pre_turn_content() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a0\n").unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("undo", "local", dir.path(), "system").unwrap();
        store
            .append(&session, &Message::text(Role::User, "edit"))
            .unwrap();
        edit_and_record(&workspace, &mut store, &session, "a.txt", "a0", "a1").await;
        let backup = store
            .turn_file_checkpoints_for_session(&session)
            .unwrap()
            .remove(0)
            .backup_path
            .unwrap();
        std::fs::remove_file(dir.path().join(backup)).unwrap();
        std::fs::write(dir.path().join("a.txt"), "a0\n").unwrap();

        let outcome = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap();
        assert!(outcome.files.restored.is_empty());
        assert!(outcome.files.external_backups.is_empty());
        assert_eq!(store.active_user_turn_seqs(&session).unwrap().len(), 0);
    }

    /// A workspace, store and session with one open user turn.
    struct Fixture {
        dir: tempfile::TempDir,
        _home: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
        session: String,
        turn: i64,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_workspace(|workspace| workspace)
        }

        fn with_workspace(configure: impl FnOnce(Workspace) -> Workspace) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let workspace = configure(Workspace::unenforced(dir.path()).unwrap());
            let mut store = Store::open(home.path()).unwrap();
            let session = store.create("undo", "local", dir.path(), "system").unwrap();
            store
                .append(&session, &Message::text(Role::User, "turn"))
                .unwrap();
            let turn = store.latest_user_seq(&session).unwrap();
            Self {
                dir,
                _home: home,
                workspace,
                store,
                session,
                turn,
            }
        }

        fn path(&self, relative: &str) -> std::path::PathBuf {
            self.dir.path().join(relative)
        }

        /// Record a change made outside the workspace write tools the way a
        /// worktree apply does: a backup of the existing file, then the new
        /// state (`None` deletes the file).
        fn apply_change(&mut self, relative: &str, after: Option<&[u8]>) {
            let existing = self.path(relative).exists();
            let (backup, before) = if existing {
                let (backup, sha) = self.workspace.create_file_backup(relative).unwrap();
                (Some(backup), Some(sha))
            } else {
                (None, None)
            };
            match after {
                Some(bytes) => std::fs::write(self.path(relative), bytes).unwrap(),
                None => std::fs::remove_file(self.path(relative)).unwrap(),
            }
            let after_sha = after.map(digest);
            self.store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &self.session,
                    turn_id: self.turn,
                    path: relative,
                    existed: existing,
                    backup_path: backup.as_deref(),
                    before_sha256: before.as_deref(),
                    after_sha256: after_sha.as_deref(),
                })
                .unwrap();
        }

        fn undo(&mut self) -> Result<UndoOutcome> {
            UndoManager::new(&self.workspace).undo_turns(
                &mut self.store,
                &self.session,
                1,
                true,
                false,
            )
        }
    }

    #[test]
    fn recreating_a_file_the_turn_deleted_keeps_the_new_content_recoverable() {
        let mut fx = Fixture::new();
        std::fs::write(fx.path("gone.txt"), "original\n").unwrap();
        fx.apply_change("gone.txt", None);
        std::fs::write(fx.path("gone.txt"), "written after the delete\n").unwrap();

        let outcome = fx.undo().unwrap();

        assert_eq!(outcome.files.restored, vec!["gone.txt"]);
        assert_eq!(
            std::fs::read_to_string(fx.path("gone.txt")).unwrap(),
            "original\n"
        );
        let [(path, backup)] = outcome.files.external_backups.as_slice() else {
            panic!("the recreated content must be saved: {:?}", outcome.files);
        };
        assert_eq!(path, "gone.txt");
        assert_eq!(
            std::fs::read_to_string(fx.path(backup)).unwrap(),
            "written after the delete\n"
        );
        assert_eq!(
            outcome.files.warnings.len(),
            1,
            "{:?}",
            outcome.files.warnings
        );
        assert!(
            outcome.files.warnings[0].contains("recreated"),
            "{:?}",
            outcome.files.warnings
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_undo_whose_directory_cannot_be_flushed_still_restores_and_warns() {
        let mut fx = Fixture::new();
        std::fs::write(fx.path("a.txt"), "original\n").unwrap();
        fx.apply_change("a.txt", Some(b"changed\n"));
        let Some(unflushable) =
            builder_config::files::atomic_file::unflushable_directory(fx.dir.path())
        else {
            return;
        };

        let outcome = fx.undo().unwrap();

        drop(unflushable);
        assert_eq!(outcome.files.restored, vec!["a.txt"]);
        assert_eq!(
            std::fs::read_to_string(fx.path("a.txt")).unwrap(),
            "original\n"
        );
        assert!(
            outcome
                .files
                .warnings
                .iter()
                .any(|warning| warning.contains("could not be flushed")),
            "{:?}",
            outcome.files.warnings
        );
    }

    #[test]
    fn undoing_a_deletion_nobody_touched_reports_no_external_edit() {
        let mut fx = Fixture::new();
        std::fs::write(fx.path("gone.txt"), "original\n").unwrap();
        fx.apply_change("gone.txt", None);

        let outcome = fx.undo().unwrap();

        assert_eq!(outcome.files.restored, vec!["gone.txt"]);
        assert!(outcome.files.external_backups.is_empty());
        assert!(
            outcome.files.warnings.is_empty(),
            "{:?}",
            outcome.files.warnings
        );
    }

    #[test]
    fn retrying_an_undo_skips_files_that_already_hold_their_pre_turn_state() {
        let mut fx = Fixture::new();
        std::fs::write(fx.path("edited.txt"), "before\n").unwrap();
        fx.apply_change("edited.txt", Some(b"after\n"));
        fx.apply_change("created.txt", Some(b"new\n"));

        let manager = UndoManager::new(&fx.workspace);
        let first = manager
            .restore_to_turn(&fx.store, &fx.session, fx.turn)
            .unwrap();
        assert_eq!(first.restored, vec!["edited.txt"]);
        assert_eq!(first.deleted, vec!["created.txt"]);

        // The journal rewind failed, so the checkpoints are still there.
        let retry = manager
            .restore_to_turn(&fx.store, &fx.session, fx.turn)
            .unwrap();
        assert!(
            retry.restored.is_empty() && retry.deleted.is_empty(),
            "{retry:?}"
        );
        assert!(retry.external_backups.is_empty(), "{retry:?}");
        assert!(retry.warnings.is_empty(), "{retry:?}");
        assert_eq!(retry.unchanged, vec!["created.txt", "edited.txt"]);
        assert_eq!(
            std::fs::read_to_string(fx.path("edited.txt")).unwrap(),
            "before\n"
        );
        assert!(!fx.path("created.txt").exists());
    }

    #[test]
    fn an_undo_that_only_confirms_restored_files_still_tells_the_model_they_were_restored() {
        let mut fx = Fixture::new();
        std::fs::write(fx.path("a.txt"), "before\n").unwrap();
        fx.apply_change("a.txt", Some(b"after\n"));
        // The files were restored by an undo whose journal rewind then failed.
        std::fs::write(fx.path("a.txt"), "before\n").unwrap();
        let mut call = Message::text(Role::Assistant, "");
        call.tool_calls = vec![ToolCall {
            id: "call-1".into(),
            kind: "function".into(),
            function: Function {
                name: "edit_file".into(),
                arguments: "{}".into(),
            },
        }];
        fx.store.append(&fx.session, &call).unwrap();
        let mut result = Message::text(Role::Tool, "ok");
        result.tool_call_id = Some("call-1".into());
        fx.store.append(&fx.session, &result).unwrap();

        fx.undo().unwrap();

        let notices: Vec<String> = fx
            .store
            .history_messages(&fx.session)
            .unwrap()
            .into_iter()
            .filter(|m| m.role == Role::System)
            .filter_map(|m| m.content)
            .collect();
        assert!(
            notices
                .iter()
                .any(|n| n.contains("restored tracked workspace files")),
            "{notices:?}"
        );
    }

    #[test]
    fn an_externally_edited_file_is_protected_from_the_prune_that_follows_undo() {
        let mut fx = Fixture::with_workspace(|workspace| {
            workspace.with_backup_policy(builder_tools::BackupRetentionPolicy {
                max_count: 1,
                max_bytes: u64::MAX,
            })
        });
        std::fs::write(fx.path("app.txt"), "before\n").unwrap();
        fx.apply_change("app.txt", Some(b"after\n"));
        std::fs::write(fx.path("app.txt"), "typed by the user\n").unwrap();
        // Unreferenced backups newer than the one undo is about to make, so an
        // unprotected copy is the first the prune would evict.
        let newer = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        for name in ["stale-one", "stale-two"] {
            let path = fx.path(&format!(".builder/backups/{name}"));
            std::fs::write(&path, "old").unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(newer)
                .unwrap();
        }

        let outcome = fx.undo().unwrap();

        let [(_, backup)] = outcome.files.external_backups.as_slice() else {
            panic!("{:?}", outcome.files);
        };
        assert_eq!(
            std::fs::read_to_string(fx.path(backup)).unwrap(),
            "typed by the user\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_write_failure_midway_keeps_earlier_files_restored_and_the_journal_intact() {
        use std::os::unix::fs::PermissionsExt;
        let mut fx = Fixture::new();
        std::fs::create_dir(fx.path("locked")).unwrap();
        std::fs::write(fx.path("a.txt"), "a0\n").unwrap();
        std::fs::write(fx.path("locked/b.txt"), "b0\n").unwrap();
        fx.apply_change("a.txt", Some(b"a1\n"));
        fx.apply_change("locked/b.txt", Some(b"b1\n"));
        let locked = fx.path("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(locked.join("probe"), "").is_ok() {
            // Running as a user the permission bits do not bind (root).
            return;
        }

        let error = fx.undo().unwrap_err().to_string();

        assert!(error.contains("locked/b.txt"), "{error}");
        assert_eq!(std::fs::read_to_string(fx.path("a.txt")).unwrap(), "a0\n");
        assert_eq!(
            std::fs::read_to_string(locked.join("b.txt")).unwrap(),
            "b1\n"
        );
        assert_eq!(
            fx.store.active_user_turn_seqs(&fx.session).unwrap().len(),
            1
        );
        assert_eq!(
            fx.store
                .turn_file_checkpoints_for_session(&fx.session)
                .unwrap()
                .len(),
            2
        );

        // Once the cause is fixed, a retry converges without false alarms.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let outcome = fx.undo().unwrap();
        assert_eq!(outcome.files.restored, vec!["locked/b.txt"]);
        assert!(
            outcome.files.external_backups.is_empty(),
            "{:?}",
            outcome.files
        );
        assert!(
            outcome.files.warnings.is_empty(),
            "{:?}",
            outcome.files.warnings
        );
        assert_eq!(
            std::fs::read_to_string(locked.join("b.txt")).unwrap(),
            "b0\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_swapped_in_after_the_turn_is_refused_without_touching_anything() {
        let mut fx = Fixture::new();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "outside\n").unwrap();
        std::fs::write(fx.path("a.txt"), "a0\n").unwrap();
        std::fs::write(fx.path("b.txt"), "b0\n").unwrap();
        fx.apply_change("a.txt", Some(b"a1\n"));
        fx.apply_change("b.txt", Some(b"b1\n"));
        std::fs::remove_file(fx.path("b.txt")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), fx.path("b.txt")).unwrap();

        let error = fx.undo().unwrap_err();

        assert!(format!("{error:#}").contains("b.txt"), "{error:#}");
        assert_eq!(std::fs::read_to_string(fx.path("a.txt")).unwrap(), "a1\n");
        assert_eq!(
            std::fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
            "outside\n"
        );
        assert_eq!(
            fx.store.active_user_turn_seqs(&fx.session).unwrap().len(),
            1
        );
    }

    #[test]
    fn a_directory_that_replaced_a_file_aborts_before_any_file_changes() {
        let mut fx = Fixture::new();
        std::fs::write(fx.path("a.txt"), "a0\n").unwrap();
        std::fs::write(fx.path("b.txt"), "b0\n").unwrap();
        fx.apply_change("a.txt", Some(b"a1\n"));
        fx.apply_change("b.txt", Some(b"b1\n"));
        std::fs::remove_file(fx.path("b.txt")).unwrap();
        std::fs::create_dir(fx.path("b.txt")).unwrap();

        let error = format!("{:#}", fx.undo().unwrap_err());

        assert!(error.contains("b.txt"), "{error}");
        assert_eq!(std::fs::read_to_string(fx.path("a.txt")).unwrap(), "a1\n");
        assert!(fx.path("b.txt").is_dir());
        assert_eq!(
            fx.store.active_user_turn_seqs(&fx.session).unwrap().len(),
            1
        );
    }

    #[test]
    fn binary_files_are_restored_byte_for_byte_and_external_binary_edits_are_saved() {
        let mut fx = Fixture::new();
        let original: Vec<u8> = vec![0, 159, 146, 150, 255, 0, 10, 13];
        std::fs::write(fx.path("blob.bin"), &original).unwrap();
        fx.apply_change("blob.bin", Some(&[1, 2, 3, 0, 255]));
        let external: Vec<u8> = vec![9, 0, 254, 128];
        std::fs::write(fx.path("blob.bin"), &external).unwrap();

        let outcome = fx.undo().unwrap();

        assert_eq!(std::fs::read(fx.path("blob.bin")).unwrap(), original);
        let [(_, backup)] = outcome.files.external_backups.as_slice() else {
            panic!("{:?}", outcome.files);
        };
        assert_eq!(std::fs::read(fx.path(backup)).unwrap(), external);
    }

    #[test]
    fn an_external_edit_too_large_to_save_aborts_before_any_file_changes() {
        let mut fx = Fixture::new();
        std::fs::write(fx.path("a.txt"), "a0\n").unwrap();
        std::fs::write(fx.path("big.txt"), "b0\n").unwrap();
        fx.apply_change("a.txt", Some(b"a1\n"));
        fx.apply_change("big.txt", Some(b"b1\n"));
        std::fs::write(fx.path("big.txt"), vec![b'x'; 3 * 1024 * 1024]).unwrap();

        let error = format!("{:#}", fx.undo().unwrap_err());

        assert!(
            error.contains("big.txt") && error.contains("saved before undo"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(fx.path("a.txt")).unwrap(), "a1\n");
        assert_eq!(
            fx.store.active_user_turn_seqs(&fx.session).unwrap().len(),
            1
        );
    }

    #[test]
    fn summary_reports_warnings_instead_of_claiming_nothing_happened() {
        let quiet = FileRestoreReport::default();
        assert_eq!(
            quiet.format_summary(),
            "No tracked workspace files were modified."
        );
        let warned = FileRestoreReport {
            warnings: vec!["x was already absent".into()],
            ..Default::default()
        };
        let summary = warned.format_summary();
        assert!(!summary.contains("were modified"), "{summary}");
        assert!(summary.contains("warnings"), "{summary}");
    }
}
