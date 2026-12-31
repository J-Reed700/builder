//! Journal schema upgrades run in one writer-reserved transaction.
use super::{database, images, memory, schedules, session_state, sessions, usage};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior};

/// The schema this build writes; a journal from a newer build is refused.
const CURRENT: u32 = 27;

pub(super) fn migrate(conn: &mut Connection) -> Result<()> {
    let mut version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        version <= CURRENT,
        "Session database was created by a newer Buildog version; upgrade Buildog"
    );
    if version < 22 {
        // WAL mode is persistent. Only migrations may change it or acquire
        // a write lock; opening a current journal is a read-only fast path.
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        // Re-check version before a full VACUUM in case a concurrent process
        // already upgraded while this connection switched WAL mode.
        version = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= CURRENT,
            "Session database was created by a newer Buildog version; upgrade Buildog"
        );
        // `secure_delete` only clears pages freed from now on. An existing
        // journal is rebuilt once, before the version moves, so pages freed by
        // an older release (a legacy literal header) are cleared too, and the
        // WAL that holds the rebuilt pages is truncated. A busy journal fails
        // the open and the next one tries again.
        if version > 0 && version < 22 {
            // The same rebuild switches the file to incremental auto-vacuum
            // (schema 23), which only a VACUUM can do.
            conn.execute_batch("PRAGMA secure_delete=ON; PRAGMA auto_vacuum=INCREMENTAL; VACUUM;")?;
            let _ = database::checkpoint_truncate(conn)?;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Authoritative journal is busy while applying a schema migration")?;
        // A concurrent process may have completed the migration while this
        // connection waited for the writer lock.
        version = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= CURRENT,
            "Session database was created by a newer Buildog version; upgrade Buildog"
        );
        tx.execute_batch("CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY, title TEXT NOT NULL, profile TEXT NOT NULL,
                workspace TEXT NOT NULL, updated_at TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS messages (
                seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES sessions(id),
                body TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS messages_session ON messages(session_id, seq);
            CREATE TABLE IF NOT EXISTS attempts (
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id),
                started_at TEXT NOT NULL, status TEXT NOT NULL, detail TEXT);
            CREATE TABLE IF NOT EXISTS tool_runs (
                session_id TEXT NOT NULL REFERENCES sessions(id), call_id TEXT NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('started','finished')), result TEXT,
                PRIMARY KEY(session_id, call_id));")?;
        if version < 2 {
            tx.execute_batch(
                "ALTER TABLE messages ADD COLUMN active INTEGER NOT NULL DEFAULT 1;
                CREATE TABLE composer_drafts (
                    session_id TEXT PRIMARY KEY REFERENCES sessions(id), prompt TEXT NOT NULL);
                PRAGMA user_version=2;",
            )?;
        }
        if version < 3 {
            tx.execute_batch(
                "CREATE TABLE context_checkpoints (
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id),
                through_seq INTEGER NOT NULL, context TEXT NOT NULL, created_at TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 1);
                PRAGMA user_version=3;",
            )?;
        }
        if version < 4 {
            tx.execute_batch(memory::SCHEMA)?;
        }
        if version < 5 {
            tx.execute_batch(
                "ALTER TABLE tool_runs ADD COLUMN outcome TEXT; PRAGMA user_version=5;",
            )?;
        }
        if version < 6 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS chat_metadata (
                session_id TEXT PRIMARY KEY REFERENCES sessions(id),
                archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1)));
                PRAGMA user_version=6;",
            )?;
        }
        if version < 7 {
            tx.execute_batch("PRAGMA user_version=7;")?;
        }
        if version < 8 {
            tx.execute_batch("PRAGMA user_version=8;")?;
        }
        if version < 9 {
            tx.execute_batch("PRAGMA user_version=9;")?;
        }
        if version < 10 {
            tx.execute_batch("PRAGMA user_version=10;")?;
        }
        if version < 11 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS provider_conformance (
                 fingerprint TEXT PRIMARY KEY, profile TEXT NOT NULL, endpoint TEXT NOT NULL,
                 model TEXT NOT NULL, checked_at TEXT NOT NULL, report TEXT NOT NULL);
                 PRAGMA user_version=11;",
            )?;
        }
        if version < 12 {
            // Code indexes are derived and rebuildable. Schema 12 moves all
            // new index writes to builder-index.sqlite3 so their bulk
            // transactions cannot block the authoritative journal. Legacy
            // index tables are deliberately retained until explicit cleanup;
            // migration never risks transcript availability on a large DROP.
            tx.execute_batch("PRAGMA user_version=12;")?;
        }
        if version < 13 {
            // Side-effect-free claims (reads, subagents) may be closed as
            // retryable failures after an interruption instead of uncertain.
            tx.execute_batch(sessions::SUBAGENTS_SCHEMA)?;
            let migrated: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tool_runs') WHERE name='side_effect_free')",
                    [],
                    |r| r.get(0),
                )?;
            if !migrated {
                tx.execute_batch(
                    "ALTER TABLE tool_runs ADD COLUMN side_effect_free INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            tx.execute_batch("PRAGMA user_version=13;")?;
        }
        if version < 14 {
            tx.execute_batch(schedules::SCHEMA)?;
        }
        if version < 15 {
            tx.execute_batch(schedules::OUTCOME_SCHEMA)?;
        }
        if version < 16 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS session_overrides (
                    session_id TEXT PRIMARY KEY REFERENCES sessions(id),
                    overrides TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                PRAGMA user_version=16;",
            )?;
        }
        if version < 17 {
            tx.execute_batch(sessions::CHECKPOINTS_SCHEMA)?;
        }
        if version < 18 {
            tx.execute_batch(usage::SAMPLES_SCHEMA)?;
        }
        if version < 19 {
            tx.execute_batch(usage::LEDGER_SCHEMA)?;
        }
        if version < 20 {
            // The server a session's profile pointed at when it was saved, so a
            // resume can tell that the profile has since moved. Empty: unknown.
            let present: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name='endpoint')",
                [],
                |r| r.get(0),
            )?;
            if !present {
                tx.execute_batch(
                    "ALTER TABLE sessions ADD COLUMN endpoint TEXT NOT NULL DEFAULT '';",
                )?;
            }
            tx.execute_batch("PRAGMA user_version=20;")?;
        }
        if version < 21 {
            tx.execute_batch(sessions::TURN_CONTEXT_SCHEMA)?;
            tx.execute_batch(schedules::REQUEST_SCHEMA)?;
        }
        if version < 22 {
            tx.execute_batch(images::SCHEMA)?;
        }
        tx.commit()?;
    }
    if version < 23 {
        // Pictures that expire give their pages back (`incremental_vacuum`),
        // which needs the file in incremental auto-vacuum mode, and the mode
        // changes only by a one-time VACUUM, then a WAL truncate so the rebuilt
        // pages are not also in the log. A busy journal fails the open and the
        // next one tries again. An upgrade from before 22 did this already.
        let current_version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if current_version < 23 {
            let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?;
            if mode != 2 {
                conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; VACUUM;")?;
            }
            let _ = database::checkpoint_truncate(conn)?;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Authoritative journal is busy while applying a schema migration")?;
        version = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= CURRENT,
            "Session database was created by a newer Buildog version; upgrade Buildog"
        );
        if version < 23 {
            images::add_last_used(&tx)?;
        }
        tx.commit()?;
    }
    if version < 24 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Authoritative journal is busy while applying a schema migration")?;
        version = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= CURRENT,
            "Session database was created by a newer Buildog version; upgrade Buildog"
        );
        if version < 24 {
            sessions::add_subagent_metadata(&tx)?;
        }
        tx.commit()?;
    }
    if version < 25 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Authoritative journal is busy while applying a schema migration")?;
        version = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= CURRENT,
            "Session database was created by a newer Buildog version; upgrade Buildog"
        );
        if version < 25 {
            sessions::add_subagent_reports(&tx)?;
            tx.execute_batch(session_state::SCHEMA)?;
        }
        tx.commit()?;
    }
    if version < 26 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Authoritative journal is busy while applying a schema migration")?;
        version = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= CURRENT,
            "Session database was created by a newer Buildog version; upgrade Buildog"
        );
        if version < 26 {
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS context_checkpoints_session_id
                    ON context_checkpoints(session_id, id);
                 CREATE INDEX IF NOT EXISTS attempts_session_status
                    ON attempts(session_id, status);
                 CREATE INDEX IF NOT EXISTS schedule_runs_status_occurrence
                    ON schedule_runs(status, occurrence);
                 PRAGMA user_version=26;",
            )?;
        }
        tx.commit()?;
    }
    if version < 27 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Authoritative journal is busy while applying a schema migration")?;
        version = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= CURRENT,
            "Session database was created by a newer Buildog version; upgrade Buildog"
        );
        if version < 27 {
            session_state::add_mask_watermark(&tx)?;
        }
        tx.commit()?;
    }
    Ok(())
}
