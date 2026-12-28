//! Shared SQLite schema definitions and upgrades for sessions, checkpoints,
//! turn context, and subagent child sessions.
use anyhow::Result;
use rusqlite::Transaction;

/// Child sessions for delegated research. A child is an ordinary durable session
/// linked to the tool call that started it, so its transcript has the same
/// crash and audit guarantees. It stays out of session lists so it never
/// competes with the user's own conversations.
pub(crate) const SUBAGENTS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS subagent_sessions (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id),
    parent_id TEXT NOT NULL REFERENCES sessions(id),
    call_id TEXT NOT NULL,
    UNIQUE(parent_id, call_id));";

/// Turn-linked file checkpoints backing `/undo` and file-restoring `/rewind`.
/// Only the earliest pre-turn state per `(session_id, turn_id, path)` is kept
/// in `existed` / `backup_path` / `before_sha256`, while `after_sha256` tracks
/// the latest post-mutation hash.
pub(crate) const CHECKPOINTS_SCHEMA: &str = "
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

/// Request context that belongs to one user turn without being part of what
/// the user said.
pub(crate) const TURN_CONTEXT_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS turn_context (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    user_seq INTEGER NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY(session_id, user_seq));
PRAGMA user_version=21;";

fn add_columns_if_missing(
    tx: &Transaction<'_>,
    table: &str,
    columns: &[(&str, &str)],
) -> Result<()> {
    let mut exists_stmt = tx.prepare(&format!(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1)"
    ))?;
    for &(name, spec) in columns {
        let present: bool = exists_stmt.query_row([name], |r| r.get(0))?;
        if !present {
            tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {spec};"))?;
        }
    }
    Ok(())
}

/// Schema v24: enrich `subagent_sessions` with durable task metadata so `/tasks`
/// and the web UI can show running and finished subagents across restarts.
pub(crate) fn add_subagent_metadata(tx: &Transaction<'_>) -> Result<()> {
    const COLUMNS: &[(&str, &str)] = &[
        ("description", "TEXT NOT NULL DEFAULT ''"),
        ("model", "TEXT NOT NULL DEFAULT ''"),
        ("isolation", "TEXT NOT NULL DEFAULT 'readonly'"),
        ("mode", "TEXT NOT NULL DEFAULT 'foreground'"),
        ("status", "TEXT NOT NULL DEFAULT 'completed'"),
        ("actions", "INTEGER NOT NULL DEFAULT 0"),
        ("context_used", "INTEGER NOT NULL DEFAULT 0"),
        ("context_window", "INTEGER"),
        ("total_tokens", "INTEGER NOT NULL DEFAULT 0"),
        ("started_at", "TEXT NOT NULL DEFAULT ''"),
        ("finished_at", "TEXT"),
        ("elapsed_ms", "INTEGER NOT NULL DEFAULT 0"),
        ("summary", "TEXT"),
        ("error", "TEXT"),
    ];
    add_columns_if_missing(tx, "subagent_sessions", COLUMNS)?;
    tx.execute_batch("PRAGMA user_version=24;")?;
    Ok(())
}

/// Schema v25: keep each subagent's whole report and whether its parent has
/// received it, so a report waiting for delivery survives a restart. Earlier
/// subagents count as delivered: nothing is waiting for them.
pub(crate) fn add_subagent_reports(tx: &Transaction<'_>) -> Result<()> {
    const COLUMNS: &[(&str, &str)] = &[
        ("report", "TEXT"),
        ("delivered", "INTEGER NOT NULL DEFAULT 1"),
    ];
    add_columns_if_missing(tx, "subagent_sessions", COLUMNS)?;
    Ok(())
}
