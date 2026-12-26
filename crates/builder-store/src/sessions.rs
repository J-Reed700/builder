//! The session repository over SQLite: session records and the pages that
//! list them, the journal of messages and tool runs, cancellation and rewind,
//! turn-linked file checkpoints, turn context and subagent child sessions.
use super::{
    INTERRUPTED_SIDE_EFFECT_FREE, SessionGuard, Store, insert_message, now, private_lock_options,
    touch,
};
use anyhow::{Context, Result, bail, ensure};
use builder_config::{Profile, ProfileOverrides, SessionProfileRepository};
use builder_core::domain::{
    execution::{AttemptOutcome, ExecutionRepository, ToolOutcome, ToolRunState},
    protocol::{Message, Role},
    session::{
        ChatListRepository, ChatSession, FileCheckpointRepository, HistoryEntry, HistoryPage,
        JournalRepository, Reopen, RewindOutcome, Session, SessionLocks, SessionRepository,
        TurnFileCheckpoint, TurnFileCheckpointInput, TurnRepository,
    },
    subagent::{
        INTERRUPTED_REPORT, SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentRecord,
        SubagentRepository, SubagentStartMeta, SubagentStatus, UndeliveredReport,
    },
    todo::List,
};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Child sessions for delegated research. A child is an ordinary durable session
/// linked to the tool call that started it, so its transcript has the same
/// crash and audit guarantees. It stays out of session lists so it never
/// competes with the user's own conversations.
pub(super) const SUBAGENTS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS subagent_sessions (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id),
    parent_id TEXT NOT NULL REFERENCES sessions(id),
    call_id TEXT NOT NULL,
    UNIQUE(parent_id, call_id));";

/// Schema v24: enrich `subagent_sessions` with durable task metadata so `/tasks`
/// and the web UI can show running and finished subagents across restarts.
pub(super) fn add_subagent_metadata(tx: &Transaction<'_>) -> Result<()> {
    let columns = [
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
    for (name, spec) in columns {
        let present: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('subagent_sessions') WHERE name=?1)",
            [name],
            |r| r.get(0),
        )?;
        if !present {
            tx.execute_batch(&format!(
                "ALTER TABLE subagent_sessions ADD COLUMN {name} {spec};"
            ))?;
        }
    }
    tx.execute_batch("PRAGMA user_version=24;")?;
    Ok(())
}

/// Schema v25: keep each subagent's whole report and whether its parent has
/// received it, so a report waiting for delivery survives a restart. Earlier
/// subagents count as delivered: nothing is waiting for them.
pub(super) fn add_subagent_reports(tx: &Transaction<'_>) -> Result<()> {
    for (name, spec) in [
        ("report", "TEXT"),
        ("delivered", "INTEGER NOT NULL DEFAULT 1"),
    ] {
        let present: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('subagent_sessions') WHERE name=?1)",
            [name],
            |r| r.get(0),
        )?;
        if !present {
            tx.execute_batch(&format!(
                "ALTER TABLE subagent_sessions ADD COLUMN {name} {spec};"
            ))?;
        }
    }
    Ok(())
}

/// Turn-linked file checkpoints backing `/undo` and file-restoring `/rewind`.
/// Only the earliest pre-turn state per `(session_id, turn_id, path)` is kept
/// in `existed` / `backup_path` / `before_sha256`, while `after_sha256` tracks
/// the latest post-mutation hash.
pub(super) const CHECKPOINTS_SCHEMA: &str = "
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
pub(super) const TURN_CONTEXT_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS turn_context (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    user_seq INTEGER NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY(session_id, user_seq));
PRAGMA user_version=21;";

fn insert_session(
    tx: &Transaction<'_>,
    title: &str,
    profile: &str,
    workspace: &Path,
    system: &str,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO sessions(id, title, profile, workspace, updated_at) VALUES (?1,?2,?3,?4,?5)",
        params![
            id,
            title.chars().take(80).collect::<String>(),
            profile,
            workspace.to_string_lossy(),
            now()
        ],
    )?;
    tx.execute(
        "INSERT INTO messages(session_id,body) VALUES (?1,?2)",
        params![
            id,
            serde_json::to_string(&Message::text(Role::System, system))?
        ],
    )?;
    Ok(id)
}

/// Replace the saved overrides of a session inside `tx`; none saved means the
/// row is removed.
fn write_overrides(tx: &Transaction<'_>, id: &str, overrides: &ProfileOverrides) -> Result<()> {
    if overrides.is_empty() {
        tx.execute("DELETE FROM session_overrides WHERE session_id=?1", [id])?;
    } else {
        tx.execute(
            "INSERT INTO session_overrides(session_id, overrides, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id) DO UPDATE SET overrides=excluded.overrides, updated_at=excluded.updated_at",
            params![id, serde_json::to_string(overrides)?, now()],
        )?;
    }
    Ok(())
}

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: row.get(0)?,
        title: row.get(1)?,
        profile: row.get(2)?,
        workspace: PathBuf::from(row.get::<_, String>(3)?),
        updated_at: row.get(4)?,
    })
}

/// Tie `context` to the user message `user_seq`, in the transaction that saves it.
fn save_turn_context(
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

/// Check that `turns` is a valid request given `active` user turns exist.
fn ensure_turn_count(turns: usize, active: usize) -> Result<()> {
    ensure!(turns >= 1, "Must undo at least 1 turn");
    if active == 0 {
        bail!("No previous user message to rewind");
    }
    ensure!(
        turns <= active,
        "Cannot undo {turns} turns: only {active} active turn(s) exist"
    );
    Ok(())
}

fn close_pending(tx: &Transaction<'_>, id: &str, messages: &[Message]) -> Result<usize> {
    let pending = messages
        .last()
        .is_some_and(|m| m.role == Role::User || m.role == Role::Tool || !m.tool_calls.is_empty());
    let mut uncertain = 0;
    if pending {
        let completed: HashSet<_> = messages
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        for call in messages.iter().flat_map(|m| &m.tool_calls) {
            if completed.contains(call.id.as_str()) {
                continue;
            }
            let run: Option<(String, Option<String>, bool)> = tx
                .query_row(
                    "SELECT state,result,side_effect_free FROM tool_runs WHERE session_id=?1 AND call_id=?2",
                    params![id, call.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (result, outcome) = match run {
                None => (
                    "CANCELLED: User stopped this turn before this tool ran. Do not execute the cancelled request.".to_owned(),
                    None,
                ),
                Some((state, Some(result), _)) if state == "finished" => (result, None),
                Some((_, _, true)) => (
                    INTERRUPTED_SIDE_EFFECT_FREE.to_owned(),
                    Some(serde_json::to_string(&ToolOutcome::Failed)?),
                ),
                Some(_) => {
                    uncertain += 1;
                    (
                        "ERROR: Execution uncertain after interruption. Do not rerun this tool; inspect any side effects before further mutations.".to_owned(),
                        Some(serde_json::to_string(&ToolOutcome::Uncertain)?),
                    )
                }
            };
            tx.execute("INSERT INTO tool_runs(session_id,call_id,state,result,outcome) VALUES (?1,?2,'finished',?3,?4)
                ON CONFLICT(session_id,call_id) DO UPDATE SET state='finished',result=excluded.result,
                outcome=COALESCE(excluded.outcome,tool_runs.outcome)",
                params![id, call.id, result, outcome])?;
            insert_message(tx, id, &Message::tool(&call.id, result))?;
        }
        insert_message(
            tx,
            id,
            &Message::text(
                Role::Assistant,
                "[Response cancelled by the user. Completed tool results remain valid; follow the user's next instruction.]",
            ),
        )?;
    }
    tx.execute(
        "UPDATE attempts SET status='failed',detail='Turn stopped by user'
        WHERE session_id=?1 AND status='running'",
        [id],
    )?;
    Ok(uncertain)
}

impl SessionLocks for Store {
    type Guard = SessionGuard;

    fn lock(&self, id: &str) -> Result<SessionGuard> {
        // Validate before using an externally supplied ID in a filename.
        uuid::Uuid::parse_str(id).context("Invalid session ID")?;
        let file = private_lock_options().open(self.home.join(format!("{id}.lock")))?;
        file.try_lock_exclusive()
            .context("This session is already open in another Builder process")?;
        Ok(SessionGuard { file })
    }
}

impl Store {
    fn sessions_where(&self, filter: &str) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id,title,profile,workspace,updated_at FROM sessions {filter} ORDER BY updated_at DESC"
        ))?;
        let rows = stmt.query_map([], session_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn chat_sessions(
        &self,
        workspace: &Path,
        within: bool,
        offset: u32,
        archived: bool,
        search: &str,
    ) -> Result<Vec<ChatSession>> {
        ensure!(search.len() <= 256, "Chat search must be at most 256 bytes");
        // Session creation stores canonical paths. Preserve lookup of archived
        // sessions when their workspace has since been removed.
        let workspace = dunce::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        // Prefix match by path component, without LIKE escaping concerns. Stored
        // paths are canonical, so the boundary is the platform separator: a
        // chat under `C:\root\apps` follows `C:\root` with `\`, never `/`.
        let scope = if within {
            format!(
                "(s.workspace=?1 OR substr(s.workspace,1,length(?1)+1)=?1||'{}')",
                std::path::MAIN_SEPARATOR_STR
            )
        } else {
            "s.workspace=?1".to_owned()
        };
        let mut stmt = self.conn.prepare(&format!("SELECT s.id,s.title,s.profile,s.workspace,s.updated_at,COALESCE(m.archived,0)
            FROM sessions s LEFT JOIN chat_metadata m ON m.session_id=s.id
            WHERE {scope} AND s.id NOT IN (SELECT session_id FROM subagent_sessions) AND COALESCE(m.archived,0)=?2 AND instr(lower(s.title || ' ' || s.id), lower(?3))>0
            ORDER BY s.updated_at DESC,s.id LIMIT 50 OFFSET ?4"))?;
        Ok(stmt
            .query_map(
                params![workspace.to_string_lossy(), archived, search, offset],
                |r| {
                    Ok(ChatSession {
                        session: session_row(r)?,
                        archived: r.get(5)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn read_messages(&self, id: &str, filter: &str) -> Result<Vec<Message>> {
        read_messages_on(&self.conn, id, filter)
    }

    fn try_lock_session(&self, id: &str) -> Result<Option<SessionGuard>> {
        uuid::Uuid::parse_str(id).context("Invalid session ID")?;
        let file = private_lock_options().open(self.home.join(format!("{id}.lock")))?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(SessionGuard { file })),
            Err(error) if super::lock_contended(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn claim(&self, session: &str, call: &str, side_effect_free: bool) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO tool_runs(session_id,call_id,state,side_effect_free) VALUES (?1,?2,'started',?3)",
            params![session, call, side_effect_free],
        )? == 1)
    }
}

fn read_messages_on(conn: &Connection, id: &str, filter: &str) -> Result<Vec<Message>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT body FROM messages WHERE session_id=?1 {filter} ORDER BY seq"
    ))?;
    let rows = stmt.query_map([id], |r| r.get::<_, String>(0))?;
    rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
}

fn messages_on(conn: &Connection, id: &str) -> Result<Vec<Message>> {
    let checkpoint: Option<(i64, String)> = conn
        .query_row(
            "SELECT through_seq,context FROM context_checkpoints WHERE session_id=?1 AND active=1 ORDER BY id DESC LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((through, context)) = checkpoint else {
        return read_messages_on(conn, id, "AND active=1");
    };
    let mut messages: Vec<Message> = serde_json::from_str(&context)?;
    messages.extend(read_messages_on(
        conn,
        id,
        &format!("AND active=1 AND seq>{through}"),
    )?);
    Ok(messages)
}

impl SessionProfileRepository for Store {
    fn save_session_profile(
        &mut self,
        id: &str,
        profile: &str,
        endpoint: &str,
        overrides: &ProfileOverrides,
    ) -> Result<()> {
        ensure!(
            !profile.trim().is_empty(),
            "Session profile cannot be empty"
        );
        let tx = self.journal_transaction()?;
        let updated = tx.execute(
            "UPDATE sessions SET profile=?1, endpoint=?2 WHERE id=?3",
            params![profile, endpoint, id],
        )?;
        ensure!(updated == 1, "Unknown session '{id}'");
        write_overrides(&tx, id, overrides)?;
        touch(&tx, id)?;
        tx.commit()?;
        // Best-effort WAL scrub: the saved overrides may have held a literal
        // that is now gone, but an active reader snapshot must not turn a
        // committed write into an error.
        let _ = self.scrub_wal()?;
        Ok(())
    }

    fn session_overrides(
        &self,
        id: &str,
        base: &Profile,
    ) -> Result<(ProfileOverrides, Vec<String>)> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT overrides FROM session_overrides WHERE session_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => ProfileOverrides::restore(&json, base),
            None => Ok((ProfileOverrides::default(), Vec::new())),
        }
    }
}

impl SessionRepository for Store {
    fn create(
        &mut self,
        title: &str,
        profile: &str,
        workspace: &Path,
        system: &str,
    ) -> Result<String> {
        let workspace =
            dunce::canonicalize(workspace).context("Session workspace does not exist")?;
        ensure!(workspace.is_dir(), "Session workspace must be a directory");
        let tx = self.journal_transaction()?;
        let id = insert_session(&tx, title, profile, &workspace, system)?;
        tx.commit()?;
        Ok(id)
    }

    fn resolve(&self, prefix: &str) -> Result<Session> {
        ensure!(!prefix.is_empty(), "Session ID prefix cannot be empty");
        let mut stmt = self.conn.prepare(
            "SELECT id,title,profile,workspace,updated_at FROM sessions WHERE substr(id,1,length(?1))=?1 LIMIT 2",
        )?;
        let matches = stmt
            .query_map([prefix], session_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match <[Session; 1]>::try_from(matches) {
            Ok([session]) => Ok(session),
            Err(matches) => bail!(
                "Session prefix must match exactly one session (matched {})",
                matches.len()
            ),
        }
    }

    fn sessions(&self) -> Result<Vec<Session>> {
        self.sessions_where("WHERE id NOT IN (SELECT session_id FROM subagent_sessions)")
    }

    fn session(&self, id: &str) -> Result<Session> {
        uuid::Uuid::parse_str(id).context("Use a complete session ID")?;
        Ok(self.conn.query_row(
            "SELECT id,title,profile,workspace,updated_at FROM sessions WHERE id=?1",
            [id],
            session_row,
        )?)
    }

    fn session_endpoint(&self, id: &str) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT endpoint FROM sessions WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .unwrap_or_default())
    }

    fn create_subagent(
        &mut self,
        parent: &str,
        call_id: &str,
        title: &str,
        system: &str,
    ) -> Result<String> {
        ensure!(!call_id.is_empty(), "Subagent call ID is empty");
        let tx = self.journal_transaction()?;
        let (profile, workspace): (String, String) = tx
            .query_row(
                "SELECT profile,workspace FROM sessions WHERE id=?1",
                [parent],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .context("Parent session not found")?;
        let nested: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM subagent_sessions WHERE session_id=?1)",
            [parent],
            |r| r.get(0),
        )?;
        ensure!(!nested, "A subagent cannot start another subagent");
        let id = insert_session(&tx, title, &profile, &PathBuf::from(workspace), system)?;
        let started = now();
        tx.execute(
            "INSERT INTO subagent_sessions (session_id, parent_id, call_id, description, status, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, parent, call_id, title, SubagentStatus::Running.as_str(), started],
        )
        .context("This tool call already started a subagent")?;
        tx.commit()?;
        Ok(id)
    }

    fn is_subagent(&self, session: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM subagent_sessions WHERE session_id=?1)",
            [session],
            |r| r.get(0),
        )?)
    }
}

fn subagent_record_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SubagentRecord> {
    let isolation: String = r.get(5)?;
    let mode: String = r.get(6)?;
    let status: String = r.get(7)?;
    let actions: i64 = r.get(8)?;
    let context_used: i64 = r.get(9)?;
    let context_window: Option<i64> = r.get(10)?;
    let total_tokens: i64 = r.get(11)?;
    let elapsed_ms: i64 = r.get(14)?;
    Ok(SubagentRecord {
        session_id: r.get(0)?,
        parent_id: r.get(1)?,
        call_id: r.get(2)?,
        description: r.get(3)?,
        model: r.get(4)?,
        isolation: SubagentIsolation::parse(&isolation),
        mode: SubagentMode::parse(&mode),
        status: SubagentStatus::parse(&status),
        actions: usize::try_from(actions).unwrap_or(0),
        context_used: usize::try_from(context_used).unwrap_or(0),
        context_window: context_window.and_then(|v| usize::try_from(v).ok()),
        total_tokens: u64::try_from(total_tokens).unwrap_or(0),
        started_at: r.get(12)?,
        finished_at: r.get(13)?,
        elapsed_ms: u64::try_from(elapsed_ms).unwrap_or(0),
        summary: r.get(15)?,
        error: r.get(16)?,
    })
}

const SUBAGENT_SELECT: &str = "SELECT
    sa.session_id,
    sa.parent_id,
    sa.call_id,
    CASE WHEN sa.description = '' THEN s.title ELSE sa.description END,
    sa.model,
    sa.isolation,
    sa.mode,
    sa.status,
    sa.actions,
    sa.context_used,
    sa.context_window,
    sa.total_tokens,
    CASE WHEN sa.started_at = '' THEN s.updated_at ELSE sa.started_at END,
    sa.finished_at,
    sa.elapsed_ms,
    sa.summary,
    sa.error,
    sa.report
 FROM subagent_sessions sa
 JOIN sessions s ON s.id = sa.session_id";

impl SubagentRepository for Store {
    fn list_subagents(&self, parent: &str) -> Result<Vec<SubagentRecord>> {
        let sql = format!("{SUBAGENT_SELECT} WHERE sa.parent_id=?1 ORDER BY sa.rowid DESC");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([parent], subagent_record_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn subagent(&self, session_id: &str) -> Result<Option<SubagentRecord>> {
        let sql = format!("{SUBAGENT_SELECT} WHERE sa.session_id=?1");
        Ok(self
            .conn
            .query_row(&sql, [session_id], subagent_record_row)
            .optional()?)
    }

    fn record_subagent_start(
        &mut self,
        session_id: &str,
        meta: &SubagentStartMeta<'_>,
    ) -> Result<()> {
        let tx = self.journal_transaction()?;
        tx.execute(
            "UPDATE subagent_sessions
             SET description=?2, model=?3, isolation=?4, mode=?5, status=?6, context_window=?7
             WHERE session_id=?1",
            params![
                session_id,
                meta.description,
                meta.model,
                meta.isolation.as_str(),
                meta.mode.as_str(),
                SubagentStatus::Running.as_str(),
                meta.context_window.and_then(|v| i64::try_from(v).ok()),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn update_subagent_mode(&mut self, session_id: &str, mode: SubagentMode) -> Result<()> {
        let tx = self.journal_transaction()?;
        tx.execute(
            "UPDATE subagent_sessions SET mode=?2 WHERE session_id=?1",
            params![session_id, mode.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn finish_subagent(&mut self, session_id: &str, meta: &SubagentFinishMeta<'_>) -> Result<()> {
        let tx = self.journal_transaction()?;
        let finished = now();
        tx.execute(
            "UPDATE subagent_sessions
             SET status=?2, actions=?3, context_used=?4, context_window=?5,
                 total_tokens=?6, finished_at=?7, elapsed_ms=?8, summary=?9, error=?10,
                 report=COALESCE(?11, report),
                 delivered=CASE WHEN ?11 IS NULL THEN delivered ELSE ?12 END
             WHERE session_id=?1",
            params![
                session_id,
                meta.status.as_str(),
                i64::try_from(meta.actions).unwrap_or(i64::MAX),
                i64::try_from(meta.context_used).unwrap_or(i64::MAX),
                meta.context_window.and_then(|v| i64::try_from(v).ok()),
                i64::try_from(meta.total_tokens).unwrap_or(i64::MAX),
                finished,
                i64::try_from(meta.elapsed_ms).unwrap_or(i64::MAX),
                meta.summary,
                meta.error,
                meta.report.map(|report| report.text),
                meta.report.is_some_and(|report| report.delivered),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn set_subagents_delivered(&mut self, session_ids: &[String], delivered: bool) -> Result<()> {
        if session_ids.is_empty() {
            return Ok(());
        }
        let tx = self.journal_transaction()?;
        for id in session_ids {
            tx.execute(
                "UPDATE subagent_sessions SET delivered=?2 WHERE session_id=?1",
                params![id, delivered],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn interrupt_subagents(&mut self, parent: &str, live: &[String]) -> Result<usize> {
        let recorded: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT session_id FROM subagent_sessions WHERE parent_id=?1 AND status IN (?2, ?3)",
            )?;
            let rows = stmt.query_map(
                params![
                    parent,
                    SubagentStatus::Running.as_str(),
                    SubagentStatus::WaitingApproval.as_str()
                ],
                |r| r.get::<_, String>(0),
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        // A worker holds its subagent's session lock for as long as it runs.
        // Check one subagent at a time so we never hold unbounded lock FDs,
        // treating only lock contention as an active worker and propagating
        // real OS/ID errors cleanly.
        let finished = now();
        let mut marked = 0;
        for id in recorded.into_iter().filter(|id| !live.contains(id)) {
            let Some(_guard) = self.try_lock_session(&id)? else {
                continue;
            };
            let tx = self.journal_transaction()?;
            marked += tx.execute(
                "UPDATE subagent_sessions
                 SET status=?2, finished_at=?3, error=?4, report=?5,
                     delivered=CASE WHEN mode=?6 THEN 0 ELSE delivered END
                 WHERE session_id=?1 AND status IN (?7, ?8)",
                params![
                    id,
                    SubagentStatus::Failed.as_str(),
                    finished,
                    "Interrupted: Builder stopped before this subagent finished",
                    INTERRUPTED_REPORT,
                    SubagentMode::Background.as_str(),
                    SubagentStatus::Running.as_str(),
                    SubagentStatus::WaitingApproval.as_str(),
                ],
            )?;
            tx.commit()?;
        }
        Ok(marked)
    }

    fn undelivered_reports(&self, parent: &str) -> Result<Vec<UndeliveredReport>> {
        let sql = format!(
            "{SUBAGENT_SELECT} WHERE sa.parent_id=?1 AND sa.delivered=0 AND sa.status IN (?2, ?3, ?4)
             ORDER BY sa.rowid ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                parent,
                SubagentStatus::Completed.as_str(),
                SubagentStatus::Failed.as_str(),
                SubagentStatus::Stopped.as_str()
            ],
            |r| {
                Ok(UndeliveredReport {
                    record: subagent_record_row(r)?,
                    report: r.get::<_, Option<String>>(17)?.unwrap_or_default(),
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

impl Reopen for Store {
    fn reopen(&self) -> Result<Self> {
        Self::open(&self.home)
    }
}

impl ChatListRepository for Store {
    fn chat_archived(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT archived FROM chat_metadata WHERE session_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    fn chat_sessions_page(
        &self,
        workspace: &Path,
        offset: u32,
        archived: bool,
        search: &str,
    ) -> Result<Vec<ChatSession>> {
        self.chat_sessions(workspace, false, offset, archived, search)
    }

    fn chat_sessions_within(
        &self,
        root: &Path,
        offset: u32,
        archived: bool,
        search: &str,
    ) -> Result<Vec<ChatSession>> {
        self.chat_sessions(root, true, offset, archived, search)
    }

    fn rename_chat(&mut self, id: &str, title: &str) -> Result<()> {
        ensure!(
            !title.trim().is_empty()
                && title.chars().count() <= 80
                && !title.chars().any(char::is_control),
            "Chat title must contain 1–80 characters without control characters"
        );
        ensure!(
            self.conn.execute(
                "UPDATE sessions SET title=?2 WHERE id=?1",
                params![id, title.trim()]
            )? == 1,
            "Chat not found"
        );
        Ok(())
    }

    fn archive_chat(&mut self, id: &str, archived: bool) -> Result<()> {
        self.session(id)?;
        self.conn.execute("INSERT INTO chat_metadata(session_id,archived) VALUES (?1,?2) ON CONFLICT(session_id) DO UPDATE SET archived=excluded.archived",params![id,archived])?;
        Ok(())
    }
}

impl JournalRepository for Store {
    fn history_page(&self, id: &str, before: i64, include_archived: bool) -> Result<HistoryPage> {
        const MAX_BYTES: usize = 8 * 1024 * 1024;
        let mut stmt = self.conn.prepare(
            "SELECT seq,active,CASE WHEN length(CAST(body AS BLOB))<=8388608 THEN body ELSE NULL END FROM messages WHERE session_id=?1 AND seq<?2 AND (active=1 OR ?3) ORDER BY seq DESC LIMIT 26",
        )?;
        let mut rows = stmt.query(params![id, before, include_archived])?;
        let mut entries = Vec::new();
        let mut bytes = 0;
        let mut more = false;
        while let Some(row) = rows.next()? {
            if entries.len() == 25 {
                more = true;
                break;
            }
            let body: Option<String> = row.get(2)?;
            let body = body.context(
                "A transcript message exceeds the 8 MiB browser limit; inspect it locally",
            )?;
            if bytes + body.len() > MAX_BYTES {
                more = true;
                break;
            }
            bytes += body.len();
            let message: Message = serde_json::from_str(&body)?;
            let mut image_markers = BTreeMap::new();
            for (at, image) in message.images.iter().enumerate() {
                if !self.image_stored(&image.hash)? {
                    image_markers.insert(at, image.unavailable_marker());
                }
            }
            entries.push(HistoryEntry {
                seq: row.get(0)?,
                active: row.get(1)?,
                message,
                image_markers,
            });
        }
        let next_before = if more {
            entries.last().map(|entry| entry.seq)
        } else {
            None
        };
        entries.reverse();
        Ok(HistoryPage {
            entries,
            next_before,
        })
    }

    fn chat_tip(&self, id: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM messages WHERE session_id=?1 AND active=1",
            [id],
            |r| r.get(0),
        )?)
    }

    fn chat_pending(&self, id: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT json_extract(body,'$.role') IN ('user','tool') OR COALESCE(json_array_length(body,'$.tool_calls'),0)>0 FROM messages WHERE session_id=?1 AND active=1 ORDER BY seq DESC LIMIT 1",[id],|r|r.get(0)).optional()?.unwrap_or(false))
    }

    fn messages(&self, id: &str) -> Result<Vec<Message>> {
        messages_on(&self.conn, id)
    }

    fn history_messages(&self, id: &str) -> Result<Vec<Message>> {
        self.read_messages(id, "AND active=1")
    }

    fn archived_messages(&self, id: &str) -> Result<Vec<Message>> {
        self.read_messages(id, "AND (active=0 OR seq<=(SELECT MAX(through_seq) FROM context_checkpoints WHERE session_id=messages.session_id))")
    }

    fn checkpoint_messages(&self, id: &str) -> Result<Option<Vec<Message>>> {
        let context: Option<String> = self.conn.query_row(
            "SELECT context FROM context_checkpoints WHERE session_id=?1 AND active=1 ORDER BY id DESC LIMIT 1",
            [id], |r| r.get(0)).optional()?;
        context
            .map(|value| serde_json::from_str(&value).map_err(Into::into))
            .transpose()
    }

    fn checkpoint(&mut self, id: &str, expected: &[Message], context: &[Message]) -> Result<()> {
        let tx = self.journal_transaction()?;
        ensure!(
            messages_on(&tx, id)? == expected,
            "Conversation changed while compacting; history is intact"
        );
        let through: i64 = tx
            .query_row(
                "SELECT MAX(seq) FROM messages WHERE session_id=?1 AND active=1",
                [id],
                |r| r.get::<_, Option<i64>>(0),
            )?
            .context("Session has no active messages to checkpoint")?;
        tx.execute(
            "UPDATE context_checkpoints SET active=0 WHERE session_id=?1",
            [id],
        )?;
        tx.execute("INSERT INTO context_checkpoints(session_id,through_seq,context,created_at) VALUES (?1,?2,?3,?4)",
            params![id, through, serde_json::to_string(context)?, now()])?;
        touch(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    fn append(&mut self, id: &str, message: &Message) -> Result<()> {
        let tx = self.journal_transaction()?;
        insert_message(&tx, id, message)?;
        touch(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    fn user_sources(&self, id: &str) -> Result<Vec<(i64, Message)>> {
        let mut stmt = self.conn.prepare("SELECT seq,body FROM messages WHERE session_id=?1 AND active=1 AND json_extract(body, '$.role')='user' ORDER BY seq")?;
        let rows = stmt.query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (seq, body) = row?;
            Ok((seq, serde_json::from_str(&body)?))
        })
        .collect()
    }

    fn latest_user_seq(&self, session: &str) -> Result<i64> {
        Ok(self.conn.query_row("SELECT COALESCE(MAX(seq),0) FROM messages WHERE session_id=?1 AND active=1 AND json_extract(body,'$.role')='user'",[session],|r|r.get(0))?)
    }

    fn tool_result_seqs(&self, id: &str) -> Result<HashMap<String, i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT json_extract(body, '$.tool_call_id'), seq
             FROM messages
             WHERE session_id=?1 AND active=1
               AND json_extract(body, '$.role')='tool'
               AND json_extract(body, '$.tool_call_id') IS NOT NULL
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn turn_context(&self, session: &str) -> Result<Option<String>> {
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

    fn todos(&self, session: &str) -> Result<Option<List>> {
        Ok(List::latest(
            &self.history_messages(session)?,
            &self.tool_outcomes(session)?,
        ))
    }
}

impl ExecutionRepository for Store {
    fn used_call_ids(&self, id: &str) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT json_extract(call.value, '$.id') FROM messages AS message,
             json_each(message.body, '$.tool_calls') AS call WHERE message.session_id=?1",
        )?;
        let rows = stmt.query_map([id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn reused_call_ids(&self, id: &str) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT json_extract(call.value, '$.id') FROM messages AS message,
             json_each(message.body, '$.tool_calls') AS call WHERE message.session_id=?1
             GROUP BY json_extract(call.value, '$.id') HAVING COUNT(*) > 1",
        )?;
        let rows = stmt.query_map([id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn interrupt_attempts(&mut self, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE attempts SET status='failed',detail='Interrupted by user'
            WHERE session_id=?1 AND status='running'",
            [id],
        )?;
        Ok(())
    }

    fn begin_attempt(&mut self, id: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO attempts(session_id,started_at,status) VALUES (?1,?2,'running')",
            params![id, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn finish_attempt(&mut self, attempt: i64, status: AttemptOutcome, detail: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE attempts SET status=?2,detail=?3 WHERE id=?1",
            params![attempt, status.as_str(), detail],
        )?;
        Ok(())
    }

    fn claim_tool(&mut self, session: &str, call: &str) -> Result<bool> {
        self.claim(session, call, false)
    }

    fn claim_side_effect_free_tool(&mut self, session: &str, call: &str) -> Result<bool> {
        self.claim(session, call, true)
    }

    fn close_interrupted_side_effect_free_tool(
        &mut self,
        session: &str,
        call: &str,
    ) -> Result<bool> {
        let tx = self.journal_transaction()?;
        let free: bool = tx
            .query_row(
                "SELECT side_effect_free FROM tool_runs WHERE session_id=?1 AND call_id=?2 AND state='started'",
                params![session, call],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false);
        if free {
            let updated = tx.execute(
                "UPDATE tool_runs SET state='finished',result=?3,outcome=?4 WHERE session_id=?1 AND call_id=?2 AND state='started'",
                params![
                    session,
                    call,
                    INTERRUPTED_SIDE_EFFECT_FREE,
                    serde_json::to_string(&ToolOutcome::Failed)?
                ],
            )?;
            if updated == 1 {
                insert_message(
                    &tx,
                    session,
                    &Message::tool(call, INTERRUPTED_SIDE_EFFECT_FREE.into()),
                )?;
            }
        }
        tx.commit()?;
        Ok(free)
    }

    fn tool_run_state(&self, session: &str, call: &str) -> Result<ToolRunState> {
        let state = self
            .conn
            .query_row(
                "SELECT state FROM tool_runs WHERE session_id=?1 AND call_id=?2",
                params![session, call],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        match state.as_deref() {
            None => Ok(ToolRunState::Unclaimed),
            Some("started") => Ok(ToolRunState::Started),
            Some("finished") => Ok(ToolRunState::Finished),
            Some(state) => anyhow::bail!("Unknown durable tool state: {state}"),
        }
    }

    fn tool_result(&self, session: &str, call: &str) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT result FROM tool_runs WHERE session_id=?1 AND call_id=?2")?;
        let mut rows = stmt.query(params![session, call])?;
        Ok(match rows.next()? {
            Some(r) => r.get(0)?,
            None => None,
        })
    }

    fn restore_finished_tool_message(&mut self, session: &str, call: &str) -> Result<bool> {
        let tx = self.journal_transaction()?;
        let (state, result, outcome): (String, Option<String>, Option<String>) = tx
            .query_row(
                "SELECT state,result,outcome FROM tool_runs WHERE session_id=?1 AND call_id=?2",
                params![session, call],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .context("Tool run is missing")?;
        ensure!(state == "finished", "Tool run is not finished");
        let was_uncertain = result.is_none()
            || outcome
                .as_deref()
                .map(serde_json::from_str::<ToolOutcome>)
                .transpose()?
                == Some(ToolOutcome::Uncertain);
        let (result, uncertain) = match result {
            Some(result) => (result, None),
            None => (
                "ERROR: Execution uncertain after interruption. This tool will NOT be rerun automatically. Ask the user to inspect any side effects before issuing further mutations.".into(),
                Some(serde_json::to_string(&ToolOutcome::Uncertain)?),
            ),
        };
        tx.execute(
            "UPDATE tool_runs SET result=?3,outcome=COALESCE(?4,outcome)
             WHERE session_id=?1 AND call_id=?2 AND state='finished'",
            params![session, call, result, uncertain],
        )?;
        insert_message(&tx, session, &Message::tool(call, result))?;
        touch(&tx, session)?;
        tx.commit()?;
        Ok(was_uncertain)
    }

    fn complete_tool(&mut self, session: &str, call: &str, result: &str) -> Result<()> {
        self.complete_tool_with_outcome(session, call, result, ToolOutcome::Unknown)
    }

    fn complete_tool_with_outcome(
        &mut self,
        session: &str,
        call: &str,
        result: &str,
        outcome: ToolOutcome,
    ) -> Result<()> {
        let tx = self.journal_transaction()?;
        let state: String = tx
            .query_row(
                "SELECT state FROM tool_runs WHERE session_id=?1 AND call_id=?2",
                params![session, call],
                |r| r.get(0),
            )
            .context("Tool must be claimed before completion")?;
        if state == "finished" {
            return Ok(());
        }
        tx.execute(
            "UPDATE tool_runs SET state='finished',result=?3,outcome=?4 WHERE session_id=?1 AND call_id=?2 AND state='started'",
            params![session, call, result, serde_json::to_string(&outcome)?],
        )?;
        tx.execute(
            "INSERT INTO messages(session_id,body) VALUES (?1,?2)",
            params![
                session,
                serde_json::to_string(&Message::tool(call, result.into()))?
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn tool_outcomes(&self, session: &str) -> Result<HashMap<String, ToolOutcome>> {
        let mut stmt = self.conn.prepare(
            "SELECT call_id,outcome FROM tool_runs WHERE session_id=?1 AND outcome IS NOT NULL",
        )?;
        let rows = stmt.query_map([session], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (id, outcome) = row?;
            Ok((id, serde_json::from_str(&outcome)?))
        })
        .collect()
    }
}

impl TurnRepository for Store {
    fn interrupt_turn(&mut self, id: &str, next: Option<&str>) -> Result<usize> {
        self.interrupt_with(
            id,
            next.map(|prompt| Message::text(Role::User, prompt)),
            None,
        )
    }

    fn interrupt_turn_with_context(
        &mut self,
        id: &str,
        next: Option<&str>,
        context: Option<&str>,
    ) -> Result<usize> {
        self.interrupt_with(
            id,
            next.map(|prompt| Message::text(Role::User, prompt)),
            context,
        )
    }

    fn interrupt_with(
        &mut self,
        id: &str,
        next: Option<Message>,
        context: Option<&str>,
    ) -> Result<usize> {
        if let Some(message) = &next {
            ensure!(
                !message.content.as_deref().unwrap_or("").trim().is_empty(),
                "Prompt is empty"
            );
        }
        let tx = self.journal_transaction()?;
        let messages = messages_on(&tx, id)?;
        let uncertain = close_pending(&tx, id, &messages)?;
        if let Some(message) = next {
            let seq = insert_message(&tx, id, &message)?;
            if let Some(context) = context {
                save_turn_context(&tx, id, seq, context)?;
            }
            tx.execute("DELETE FROM composer_drafts WHERE session_id=?1", [id])?;
        }
        touch(&tx, id)?;
        tx.commit()?;
        Ok(uncertain)
    }

    fn rewind_turns(
        &mut self,
        id: &str,
        turns: usize,
        files_restored: bool,
        save_draft: bool,
    ) -> Result<RewindOutcome> {
        ensure!(turns >= 1, "Must undo at least 1 turn");
        let limit = i64::try_from(turns).unwrap_or(i64::MAX);
        let tx = self.journal_transaction()?;
        let messages = read_messages_on(&tx, id, "AND active=1")?;
        let user_turns: Vec<(i64, String)> = {
            let mut stmt = tx.prepare(
                "SELECT seq,body FROM messages WHERE session_id=?1 AND active=1
                 AND json_extract(body, '$.role')='user' ORDER BY seq DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![id, limit], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        ensure_turn_count(turns, user_turns.len())?;
        let (cutoff_seq, body) = user_turns.last().expect("non-empty user_turns");
        let cutoff_seq = *cutoff_seq;
        let prompt = serde_json::from_str::<Message>(body)?
            .content
            .unwrap_or_default();
        let uncertain = close_pending(&tx, id, &messages)?;
        let had_tool_calls = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM messages
                WHERE session_id=?1 AND active=1 AND seq>=?2
                  AND json_array_length(json_extract(body, '$.tool_calls')) > 0
            )",
            params![id, cutoff_seq],
            |r| r.get::<_, bool>(0),
        )?;
        tx.execute(
            "UPDATE context_checkpoints SET active=0 WHERE session_id=?1",
            [id],
        )?;
        tx.execute(
            "UPDATE messages SET active=0 WHERE session_id=?1 AND seq>=?2 AND active=1",
            params![id, cutoff_seq],
        )?;
        tx.execute(
            "DELETE FROM turn_file_checkpoints WHERE session_id=?1 AND turn_id>=?2",
            params![id, cutoff_seq],
        )?;
        // Keep the current filesystem state explicit when removing tool context.
        if had_tool_calls {
            let notice = if files_restored {
                "The user rewound the last conversation turn(s) and restored tracked workspace files to their pre-turn state. Its transcript is archived. Non-file side effects (such as shell commands) are not undone; inspect current files before editing or repeating actions."
            } else {
                "The user rewound the last conversation turn. Its transcript is archived. Workspace changes from that turn remain; inspect current files before editing or repeating actions. Any interrupted execution may have had side effects."
            };
            insert_message(&tx, id, &Message::text(Role::System, notice))?;
        }
        if save_draft {
            tx.execute(
                "INSERT INTO composer_drafts(session_id,prompt) VALUES (?1,?2)
                ON CONFLICT(session_id) DO UPDATE SET prompt=excluded.prompt",
                params![id, prompt],
            )?;
        }
        touch(&tx, id)?;
        tx.commit()?;
        Ok(RewindOutcome {
            prompt,
            uncertain,
            cutoff_seq,
            turns_rewound: turns,
        })
    }

    fn close_pending_turn(&mut self, id: &str) -> Result<usize> {
        let tx = self.journal_transaction()?;
        let messages = messages_on(&tx, id)?;
        let uncertain = close_pending(&tx, id, &messages)?;
        touch(&tx, id)?;
        tx.commit()?;
        Ok(uncertain)
    }

    fn clear(&mut self, id: &str) -> Result<usize> {
        let tx = self.journal_transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
            [id],
            |r| r.get(0),
        )?;
        ensure!(exists, "Session not found");
        let (system_seq, active): (Option<i64>, i64) = tx.query_row(
            "SELECT (SELECT seq FROM messages WHERE session_id=?1
                AND json_extract(body,'$.role')='system' ORDER BY seq LIMIT 1),
             (SELECT COUNT(*) FROM messages WHERE session_id=?1 AND active=1)",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let system_seq = system_seq.context("Session not found")?;
        let archived = if active <= 1 {
            0
        } else {
            tx.execute(
                "UPDATE messages SET active=0 WHERE session_id=?1 AND active=1 AND seq>?2",
                params![id, system_seq],
            )?
        };
        tx.execute(
            "UPDATE context_checkpoints SET active=0 WHERE session_id=?1",
            [id],
        )?;
        tx.execute(
            "DELETE FROM turn_file_checkpoints WHERE session_id=?1",
            [id],
        )?;
        // Where the routing stood and what the model had seen were the old
        // conversation's: a restart before the next save must not resume them.
        tx.execute(
            "UPDATE session_state SET routing=NULL, observed=NULL, updated_at=?2 WHERE session_id=?1",
            params![id, now()],
        )?;
        touch(&tx, id)?;
        tx.commit()?;
        Ok(archived)
    }

    fn composer_draft(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT prompt FROM composer_drafts WHERE session_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn rewind_cutoff_seq(&self, session_id: &str, turns: usize) -> Result<i64> {
        let active = self.active_user_turn_seqs(session_id)?;
        ensure_turn_count(turns, active.len())?;
        Ok(active[active.len() - turns])
    }

    fn active_user_turn_seqs(&self, session_id: &str) -> Result<Vec<i64>> {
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

impl FileCheckpointRepository for Store {
    fn record_turn_file_checkpoint(&mut self, input: &TurnFileCheckpointInput<'_>) -> Result<bool> {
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
