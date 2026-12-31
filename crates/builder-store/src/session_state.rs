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

/// Schema 27: persist pinned outbound observation masks per session so fresh
/// agents (remote runs, manual `/compact` workers, `buildog resume`) share the
/// exact same KV-cache-safe masked prefix.
pub(super) fn add_mask_watermark(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let present: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_state') WHERE name='mask_watermark')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        tx.execute_batch("ALTER TABLE session_state ADD COLUMN mask_watermark TEXT;")?;
    }
    tx.execute_batch("PRAGMA user_version=27;")?;
    Ok(())
}

/// The columns of `session_state`, named here once so a write can only name
/// one of them.
#[derive(Clone, Copy)]
enum Column {
    Routing,
    Approval,
    Observed,
    MaskWatermark,
}

impl Column {
    fn name(self) -> &'static str {
        match self {
            Self::Routing => "routing",
            Self::Approval => "approval",
            Self::Observed => "observed",
            Self::MaskWatermark => "mask_watermark",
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

    fn save_mask_watermark(
        &mut self,
        session: &str,
        pinned: &BTreeMap<String, String>,
    ) -> Result<()> {
        if pinned.is_empty() {
            let tx = self.journal_transaction()?;
            let known: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [session],
                |r| r.get(0),
            )?;
            ensure!(known, "Unknown session '{session}'");
            tx.execute(
                "UPDATE session_state SET mask_watermark=NULL, updated_at=?2 WHERE session_id=?1",
                params![session, now()],
            )?;
            tx.commit()?;
            return Ok(());
        }
        self.write_state(
            session,
            Column::MaskWatermark,
            &serde_json::to_string(pinned)?,
        )
    }

    fn mask_watermark(&self, session: &str) -> Result<BTreeMap<String, String>> {
        Ok(self
            .parsed_state(session, Column::MaskWatermark)?
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::{Message, Role};
    use builder_core::domain::session::{JournalRepository, SessionRepository, TurnRepository};

    #[test]
    fn mask_watermark_persists_and_clears_atomically_on_checkpoint_rewind_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let version: u32 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 27);

        let session = store
            .create("wm", "local", dir.path(), "You are Buildog.")
            .unwrap();
        store
            .append(&session, &Message::text(Role::User, "first"))
            .unwrap();
        store
            .append(&session, &Message::text(Role::Assistant, "ok"))
            .unwrap();

        let pinned = BTreeMap::from([
            ("call_1".to_owned(), "[folded 1]".to_owned()),
            ("call_2".to_owned(), "[folded 2]".to_owned()),
        ]);
        store.save_mask_watermark(&session, &pinned).unwrap();
        assert_eq!(store.mask_watermark(&session).unwrap(), pinned);

        // Checkpoint clears persisted mask_watermark atomically.
        let current = store.messages(&session).unwrap();
        store
            .checkpoint(
                &session,
                &current,
                &[
                    Message::text(Role::System, "You are Buildog."),
                    Message::text(Role::Assistant, "[Compacted handoff]\nsummary"),
                ],
            )
            .unwrap();
        assert!(store.mask_watermark(&session).unwrap().is_empty());

        // Rewind clears persisted mask_watermark atomically.
        store
            .append(&session, &Message::text(Role::User, "second"))
            .unwrap();
        store
            .append(&session, &Message::text(Role::Assistant, "done"))
            .unwrap();
        store.save_mask_watermark(&session, &pinned).unwrap();
        assert_eq!(store.mask_watermark(&session).unwrap().len(), 2);
        store.rewind_turns(&session, 1, false, false).unwrap();
        assert!(store.mask_watermark(&session).unwrap().is_empty());

        // Clear clears persisted mask_watermark atomically.
        store.save_mask_watermark(&session, &pinned).unwrap();
        assert_eq!(store.mask_watermark(&session).unwrap().len(), 2);
        store.clear(&session).unwrap();
        assert!(store.mask_watermark(&session).unwrap().is_empty());
    }
}
