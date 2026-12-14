//! What a session decided that outlives the process running it, kept beside
//! its journal: where its routing stands, the approval mode it runs in, and
//! which file contents its model has seen. A resumed session, or the next run
//! of a remote chat, reads them back instead of starting over.
use super::{Store, now};
use anyhow::{Result, ensure};
use builder_core::domain::routing::{RoutingRecord, RoutingRepository};
use builder_core::domain::session::{SessionApproval, SessionStateRepository};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Schema 25: one row per session, each value written on its own.
pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_state (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id),
    routing TEXT,
    approval TEXT,
    observed TEXT,
    updated_at TEXT NOT NULL
);
PRAGMA user_version=25;";

/// The columns of `session_state`, named here once so a write can only name
/// one of them.
#[derive(Clone, Copy)]
enum Column {
    Routing,
    Approval,
    Observed,
}

impl Column {
    fn name(self) -> &'static str {
        match self {
            Self::Routing => "routing",
            Self::Approval => "approval",
            Self::Observed => "observed",
        }
    }
}

impl Store {
    fn write_state(&mut self, session: &str, column: Column, value: &str) -> Result<()> {
        let tx = self.journal_transaction()?;
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
            [session],
            |r| r.get(0),
        )?;
        ensure!(known, "Unknown session '{session}'");
        let name = column.name();
        tx.execute(
            &format!(
                "INSERT INTO session_state(session_id, {name}, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id) DO UPDATE SET {name}=excluded.{name}, updated_at=excluded.updated_at"
            ),
            params![session, value, now()],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn read_state(&self, session: &str, column: Column) -> Result<Option<String>> {
        let name = column.name();
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {name} FROM session_state WHERE session_id=?1"),
                [session],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// The value saved in `column`, parsed. One that no longer parses (written
    /// by another version) counts as never saved: each of these values has a
    /// safe default, and a session must still open.
    fn parsed_state<T: serde::de::DeserializeOwned>(
        &self,
        session: &str,
        column: Column,
    ) -> Result<Option<T>> {
        Ok(self
            .read_state(session, column)?
            .and_then(|raw| serde_json::from_str(&raw).ok()))
    }
}

impl RoutingRepository for Store {
    fn save_routing(&mut self, session: &str, record: &RoutingRecord) -> Result<()> {
        self.write_state(session, Column::Routing, &serde_json::to_string(record)?)
    }

    fn routing(&self, session: &str) -> Result<Option<RoutingRecord>> {
        self.parsed_state(session, Column::Routing)
    }

    fn forget_routing(&mut self, session: &str) -> Result<()> {
        let tx = self.journal_transaction()?;
        tx.execute(
            "UPDATE session_state SET routing=NULL, updated_at=?2 WHERE session_id=?1",
            params![session, now()],
        )?;
        tx.commit()?;
        Ok(())
    }
}

impl SessionStateRepository for Store {
    fn save_approval(&mut self, session: &str, approval: &SessionApproval) -> Result<()> {
        self.write_state(session, Column::Approval, &serde_json::to_string(approval)?)
    }

    fn approval(&self, session: &str) -> Result<Option<SessionApproval>> {
        self.parsed_state(session, Column::Approval)
    }

    fn save_observed(&mut self, session: &str, observed: &BTreeMap<PathBuf, String>) -> Result<()> {
        self.write_state(session, Column::Observed, &serde_json::to_string(observed)?)
    }

    fn observed(&self, session: &str) -> Result<BTreeMap<PathBuf, String>> {
        Ok(self
            .parsed_state(session, Column::Observed)?
            .unwrap_or_default())
    }
}
