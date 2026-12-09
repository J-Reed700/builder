//! The latest server-counted prompt size of a session for each endpoint and
//! model, kept so context calibration survives rebuilding an agent, resuming a
//! session or switching models back and forth.
use super::Store;
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS usage_samples (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    source TEXT NOT NULL,
    conversation INTEGER NOT NULL,
    overhead INTEGER NOT NULL,
    accepted INTEGER NOT NULL,
    PRIMARY KEY(session_id, source));
PRAGMA user_version=18;";

/// How the server counted one request, against Builder's estimate of its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageSample {
    /// Estimated tokens of the history as sent.
    pub conversation: usize,
    /// Estimated tokens of the rest of the request: tool definitions, runtime
    /// packets and notices.
    pub overhead: usize,
    /// The prompt token count that calibration reproduces for
    /// `conversation + overhead`: the server's report after the caller's
    /// partial-report and over-report guards and its ratchet.
    pub accepted: usize,
}

fn check_source(source: &str) -> Result<()> {
    ensure!(
        !source.is_empty() && source.len() <= 256,
        "Invalid usage sample source"
    );
    Ok(())
}

impl Store {
    /// The session's latest sample counted by `source`, an opaque endpoint and
    /// model identity. Samples of other sources, such as the model before a
    /// switch, are kept apart and never read here.
    ///
    /// `None` also covers a row with a negative value. An `Err` means the row
    /// could not be read at all (a busy database, a value of the wrong type),
    /// so the stored sample may be intact.
    pub fn usage_sample(&self, session: &str, source: &str) -> Result<Option<UsageSample>> {
        check_source(source)?;
        let row: Option<(i64, i64, i64)> = self
            .conn
            .query_row(
                "SELECT conversation,overhead,accepted FROM usage_samples
                 WHERE session_id=?1 AND source=?2",
                params![session, source],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        // A negative value is a damaged row, not a failed read: it reads as
        // absent so that the next save replaces it.
        Ok(row.and_then(|(conversation, overhead, accepted)| {
            Some(UsageSample {
                conversation: usize::try_from(conversation).ok()?,
                overhead: usize::try_from(overhead).ok()?,
                accepted: usize::try_from(accepted).ok()?,
            })
        }))
    }

    /// Replace the session's sample counted by `source`, leaving the samples of
    /// its other sources alone.
    pub fn save_usage_sample(
        &mut self,
        session: &str,
        source: &str,
        sample: UsageSample,
    ) -> Result<()> {
        check_source(source)?;
        let field = |v: usize| i64::try_from(v).context("Usage sample exceeds storage bound");
        self.conn.execute(
            "INSERT INTO usage_samples(session_id,source,conversation,overhead,accepted)
             VALUES(?1,?2,?3,?4,?5) ON CONFLICT(session_id,source) DO UPDATE SET
             conversation=excluded.conversation,overhead=excluded.overhead,
             accepted=excluded.accepted",
            params![
                session,
                source,
                field(sample.conversation)?,
                field(sample.overhead)?,
                field(sample.accepted)?
            ],
        )?;
        Ok(())
    }
}
