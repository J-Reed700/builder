//! Turn-linked file checkpoints backing `/undo` and file-restoring `/rewind`.
//!
//! Only the earliest pre-turn state per `(session_id, turn_id, path)` is stored
//! in `existed` / `backup_path` / `before_sha256` so multiple edits to the same
//! file within one turn always restore cleanly to the exact pre-turn content,
//! while `after_sha256` tracks the latest post-mutation hash so external edits
//! outside Builder can be detected and warned about on undo.

use super::{Store, now, touch};
use anyhow::Result;
use rusqlite::params;
use std::{collections::HashSet, path::Path};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS turn_file_checkpoints (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    turn_id INTEGER NOT NULL,
    path TEXT NOT NULL,
    existed INTEGER NOT NULL CHECK(existed IN (0, 1)),
    backup_path TEXT,
    before_sha256 TEXT,
    after_sha256 TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY(session_id, turn_id, path)
);
CREATE INDEX IF NOT EXISTS turn_file_checkpoints_session_turn
    ON turn_file_checkpoints(session_id, turn_id);
PRAGMA user_version=17;
";

/// Stored pre-turn file state for a single `(session_id, turn_id, path)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnFileCheckpoint {
    pub session_id: String,
    pub turn_id: i64,
    pub path: String,
    pub existed: bool,
    pub backup_path: Option<String>,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
    pub created_at: String,
}

/// Borrowed input for recording a turn-linked file checkpoint.
#[derive(Debug, Clone, Copy)]
pub struct TurnFileCheckpointInput<'a> {
    pub session_id: &'a str,
    pub turn_id: i64,
    pub path: &'a str,
    pub existed: bool,
    pub backup_path: Option<&'a str>,
    pub before_sha256: Option<&'a str>,
    pub after_sha256: Option<&'a str>,
}

impl Store {
    /// Record a file mutation against `(session_id, turn_id, path)`.
    ///
    /// Preserves the *earliest* pre-turn state (`existed`, `backup_path`,
    /// `before_sha256`, `created_at`) if a row already exists for that tuple,
    /// updating only `after_sha256` to the newest post-mutation hash.
    ///
    /// Returns `Ok(true)` if a new earliest checkpoint was inserted, or
    /// `Ok(false)` if an earlier checkpoint already existed for that turn/file.
    pub fn record_turn_file_checkpoint(
        &mut self,
        input: &TurnFileCheckpointInput<'_>,
    ) -> Result<bool> {
        let tx = self.journal_transaction()?;
        let already_exists: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM turn_file_checkpoints
                WHERE session_id=?1 AND turn_id=?2 AND path=?3
            )",
            params![input.session_id, input.turn_id, input.path],
            |r| r.get(0),
        )?;
        if already_exists {
            tx.execute(
                "UPDATE turn_file_checkpoints
                 SET after_sha256=?4
                 WHERE session_id=?1 AND turn_id=?2 AND path=?3",
                params![
                    input.session_id,
                    input.turn_id,
                    input.path,
                    input.after_sha256
                ],
            )?;
        } else {
            tx.execute(
                "INSERT INTO turn_file_checkpoints(
                    session_id, turn_id, path, existed, backup_path,
                    before_sha256, after_sha256, created_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    input.session_id,
                    input.turn_id,
                    input.path,
                    input.existed,
                    input.backup_path,
                    input.before_sha256,
                    input.after_sha256,
                    now(),
                ],
            )?;
        }
        touch(&tx, input.session_id)?;
        tx.commit()?;
        Ok(!already_exists)
    }

    /// Return all turn-linked file checkpoints for `session_id` at or after
    /// `min_turn_id`, ordered chronologically (`turn_id ASC, path ASC`).
    pub fn turn_file_checkpoints_from(
        &self,
        session_id: &str,
        min_turn_id: i64,
    ) -> Result<Vec<TurnFileCheckpoint>> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, turn_id, path, existed, backup_path,
                    before_sha256, after_sha256, created_at
             FROM turn_file_checkpoints
             WHERE session_id=?1 AND turn_id>=?2
             ORDER BY turn_id ASC, path ASC",
        )?;
        let rows = stmt.query_map(params![session_id, min_turn_id], |r| {
            Ok(TurnFileCheckpoint {
                session_id: r.get(0)?,
                turn_id: r.get(1)?,
                path: r.get(2)?,
                existed: r.get(3)?,
                backup_path: r.get(4)?,
                before_sha256: r.get(5)?,
                after_sha256: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Return all turn-linked file checkpoints currently recorded for `session_id`.
    pub fn turn_file_checkpoints_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<TurnFileCheckpoint>> {
        self.turn_file_checkpoints_from(session_id, 0)
    }

    /// Delete turn-linked file checkpoints for `session_id` at or after `min_turn_id`.
    pub fn delete_turn_file_checkpoints_from(
        &mut self,
        session_id: &str,
        min_turn_id: i64,
    ) -> Result<usize> {
        let tx = self.journal_transaction()?;
        let deleted = tx.execute(
            "DELETE FROM turn_file_checkpoints WHERE session_id=?1 AND turn_id>=?2",
            params![session_id, min_turn_id],
        )?;
        touch(&tx, session_id)?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Return all backup paths still referenced by active turn checkpoints for
    /// sessions targeting `workspace`, so backup pruning never evicts them.
    pub fn referenced_backup_paths_for_workspace(
        &self,
        workspace: &Path,
    ) -> Result<HashSet<String>> {
        let canonical = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let workspace_str = canonical.to_string_lossy();
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT c.backup_path
             FROM turn_file_checkpoints c
             JOIN sessions s ON s.id = c.session_id
             WHERE s.workspace=?1 AND c.backup_path IS NOT NULL",
        )?;
        let rows = stmt.query_map([workspace_str.as_ref()], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<HashSet<_>>>()?)
    }

    /// Sequence ID of the oldest of the last `turns` active user turns: the
    /// `min_turn_id` that `rewind_turns` would archive from.
    pub fn rewind_cutoff_seq(&self, session_id: &str, turns: usize) -> Result<i64> {
        let active = self.active_user_turn_seqs(session_id)?;
        super::recovery::ensure_turn_count(turns, active.len())?;
        Ok(active[active.len() - turns])
    }

    /// Return active user message `seq` IDs for `session_id` in ascending order.
    pub fn active_user_turn_seqs(&self, session_id: &str) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq FROM messages
             WHERE session_id=?1 AND active=1
               AND json_extract(body, '$.role')='user'
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([session_id], |r| r.get::<_, i64>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}
