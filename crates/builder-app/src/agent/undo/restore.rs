//! Disk restoration, turn rollback, and post-undo backup pruning.

use super::{
    UndoManager,
    plan::{PlannedRestore, RestoreAction},
    report::{FileRestoreReport, UndoOutcome},
};
use anyhow::{Context, Result};
use builder_core::domain::{
    protocol::Message,
    session::{FileCheckpointRepository, JournalRepository, TurnRepository},
};

impl UndoManager<'_> {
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
        let mut report = FileRestoreReport::default();
        let mut handled = std::collections::HashSet::new();
        if !raw.is_empty() {
            let plan = self.plan_all(raw)?;
            for planned in &plan {
                handled.insert(planned.entry.path.clone());
            }
            self.preserve_external_edits(&plan, &mut report)?;
            self.apply_planned_restores(plan, &mut report)?;
        }
        let _ = super::git_shadow::restore_from_shadows(
            self.workspace,
            session_id,
            min_turn_id,
            &handled,
            &mut report,
        )?;
        Ok(report)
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

        super::git_shadow::prune_from(self.workspace.root(), session_id, min_turn_id);
        self.prune_unreferenced_backups(store, session_id, &files);

        // What the rewind took off the end of the conversation.
        let kept = store.messages(session_id)?.len();
        let pictures = archived_picture_names(&before, kept);
        Ok(UndoOutcome {
            pictures,
            turns_undone: rewind.turns_rewound,
            prompt: rewind.prompt,
            uncertain: rewind.uncertain,
            files,
        })
    }

    fn preserve_external_edits(
        &self,
        plan: &[PlannedRestore],
        report: &mut FileRestoreReport,
    ) -> Result<()> {
        for planned in plan {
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
        Ok(())
    }

    fn apply_planned_restores(
        &self,
        plan: Vec<PlannedRestore>,
        report: &mut FileRestoreReport,
    ) -> Result<()> {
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
        Ok(())
    }

    fn prune_unreferenced_backups(
        &self,
        store: &dyn FileCheckpointRepository,
        session_id: &str,
        files: &FileRestoreReport,
    ) {
        if let Ok(mut protected) = store.backups_to_keep(session_id) {
            // Saved copies of external edits have no checkpoint, so protect them
            // explicitly; afterwards they age out under the normal retention caps.
            protected.extend(files.external_backups.iter().map(|(_, b)| b.clone()));
            self.workspace.set_protected_backups(protected.clone());
            let _ = self.workspace.prune_backups(&protected);
        }
    }
}

fn archived_picture_names(before: &[Message], kept: usize) -> Vec<String> {
    before
        .iter()
        .skip(kept)
        .flat_map(|message| message.images.iter().map(|image| image.name.clone()))
        .collect()
}
