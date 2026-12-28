//! Turn-linked file restoration for `/undo` and `/rewind`.
//!
//! [`UndoManager`] reads durable `turn_file_checkpoints` from the
//! [`SessionRepository`](builder_core::domain::session::SessionRepository),
//! collapses multi-turn edits per file to the earliest pre-turn state, and
//! validates strict workspace path containment and backup integrity for every
//! file before touching disk. A missing or pruned backup aborts the whole undo
//! unless the file is provably unchanged since before the turn. Content that
//! was edited outside Builder since the undone turn is copied to a fresh backup
//! before it is overwritten or deleted, and each copy is reported. A file that
//! already holds its pre-turn state (an undo being retried) is left alone and
//! never reported as an external edit.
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

pub(crate) mod git_shadow;
mod plan;
mod report;
mod restore;

#[cfg(test)]
mod tests;

pub use report::{FileRestoreReport, UndoOutcome};

use builder_tools::Workspace;

/// Coordinates turn-linked file checkpoints between [`Workspace`] and the
/// session repositories.
pub struct UndoManager<'a> {
    workspace: &'a Workspace,
}

impl<'a> UndoManager<'a> {
    pub fn new(workspace: &'a Workspace) -> Self {
        Self { workspace }
    }
}
