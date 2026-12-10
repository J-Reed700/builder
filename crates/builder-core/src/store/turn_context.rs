//! Request context that belongs to one user turn without being part of what
//! the user said. A remote client's attached files travel this way: the model
//! is sent them with the turn, but the saved message, the transcript, the
//! export and the draft a rewind returns are the prompt alone.
use super::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, params};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS turn_context (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    user_seq INTEGER NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY(session_id, user_seq));
PRAGMA user_version=21;";

/// Tie `context` to the user message `user_seq`, in the transaction that saves it.
pub(super) fn save(
    tx: &Transaction<'_>,
    session: &str,
    user_seq: i64,
    context: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO turn_context(session_id,user_seq,body) VALUES (?1,?2,?3)",
        params![session, user_seq, context],
    )?;
    Ok(())
}

impl Store {
    /// The context saved with the session's latest active user message, if
    /// any. Sequence numbers are never reused, so context saved with a turn
    /// that was rewound belongs to no active message and is never returned.
    pub fn turn_context(&self, session: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT body FROM turn_context WHERE session_id=?1 AND user_seq=(
                   SELECT MAX(seq) FROM messages WHERE session_id=?1 AND active=1
                   AND json_extract(body,'$.role')='user')",
                [session],
                |row| row.get(0),
            )
            .optional()?)
    }
}
