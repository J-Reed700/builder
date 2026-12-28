//! Reporting types for turn-linked file restoration and `/undo` outcomes.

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
    /// `(path, backup)` pairs: content found on disk that Builder did not write,
    /// or that a shell command may not have, was copied to the
    /// workspace-relative `backup` before being overwritten or deleted.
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
    /// of content that was there. Warnings are listed separately by callers.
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
                "Saved the current content of {} file(s) first ({})",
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

pub(super) fn format_path_list(paths: &[String]) -> String {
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
