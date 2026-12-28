//! Turn-linked file checkpoints backing `/undo` and file-restoring `/rewind`.
use crate::{Store, now, touch};
use anyhow::Result;
use builder_core::domain::session::{
    FileCheckpointRepository, TurnFileCheckpoint, TurnFileCheckpointInput,
};
use rusqlite::params;
use std::collections::HashSet;

impl FileCheckpointRepository for Store {
    fn record_turn_file_checkpoint(&mut self, input: &TurnFileCheckpointInput<'_>) -> Result<bool> {
        let tx = self.journal_transaction()?;
        let inserted = tx.execute(
            "INSERT INTO turn_file_checkpoints(
                session_id, turn_id, path, existed, backup_path,
                before_sha256, after_sha256, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(session_id, turn_id, path) DO NOTHING",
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
        if inserted == 0 {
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
        }
        touch(&tx, input.session_id)?;
        tx.commit()?;
        Ok(inserted == 1)
    }

    fn turn_file_checkpoints_from(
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

    fn turn_file_checkpoints_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<TurnFileCheckpoint>> {
        self.turn_file_checkpoints_from(session_id, 0)
    }

    fn backups_to_keep(&self, session_id: &str) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT backup_path FROM turn_file_checkpoints
             WHERE session_id=?1 AND backup_path IS NOT NULL
               AND turn_id=(SELECT MAX(turn_id) FROM turn_file_checkpoints WHERE session_id=?1)",
        )?;
        let rows = stmt.query_map([session_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<HashSet<_>>>()?)
    }
}
