//! Versioned memory persistence and durable evidence queries.
use super::{SQLITE_IN_BATCH_SIZE, Store, from_user, now, sql_placeholders};
use anyhow::{Result, ensure};
use builder_core::domain::{
    memory::{
        Memory, MemoryKind, MemoryReader, MemoryWriter, RevisionConflict, TaskState,
        validate_vector,
    },
    protocol::{Message, ToolCall},
};
use rusqlite::{Connection, OptionalExtension, ToSql, params};
use std::collections::{HashMap, HashSet};

fn event_active_on(conn: &Connection, session: &str, seq: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=?1 AND seq=?2 AND active=1)",
        params![session, seq],
        |r| r.get(0),
    )?)
}

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memories (
 scope TEXT NOT NULL, key TEXT NOT NULL, revision INTEGER NOT NULL,
 forgotten INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(scope,key));
CREATE TABLE IF NOT EXISTS memory_revisions (
 scope TEXT NOT NULL, key TEXT NOT NULL, revision INTEGER NOT NULL,
 body TEXT NOT NULL, PRIMARY KEY(scope,key,revision));
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(scope UNINDEXED,key,text);
CREATE TABLE IF NOT EXISTS memory_vectors (
 scope TEXT NOT NULL,key TEXT NOT NULL,revision INTEGER NOT NULL,
 fingerprint TEXT NOT NULL, vector BLOB NOT NULL,
 PRIMARY KEY(scope,key,revision,fingerprint));
CREATE TABLE IF NOT EXISTS memory_tasks (
 session TEXT PRIMARY KEY REFERENCES sessions(id), through_seq INTEGER NOT NULL,
 body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS memory_extraction (
 session TEXT PRIMARY KEY REFERENCES sessions(id), through_seq INTEGER NOT NULL,
 status TEXT NOT NULL);";

/// The most rows any memory query returns, however many a caller asks for.
/// Extraction runs over a session's newest unprocessed events and its prompt
/// has to stay small, so this ceiling is deliberate rather than a tuned limit.
const MEMORY_QUERY_ROWS: usize = 64;

/// Finished exchanges of one tool, newest first. CROSS JOIN keeps SQLite from
/// looking through every tool run of the session for each result.
pub(crate) const TOOL_EXCHANGES: &str = "WITH requests AS MATERIALIZED (
        SELECT a.seq AS seq, json_extract(c.value,'$.id') AS call_id, c.value AS call
        FROM messages a, json_each(a.body,'$.tool_calls') c
        WHERE a.session_id=?1 AND a.active=1
          AND json_extract(c.value,'$.function.name')=?2
     )
     SELECT r.seq,r.body,q.call FROM messages r
     CROSS JOIN requests q ON q.call_id=json_extract(r.body,'$.tool_call_id') AND q.seq<r.seq
     CROSS JOIN tool_runs t ON t.session_id=r.session_id AND t.call_id=q.call_id
        AND t.state='finished'
     WHERE r.session_id=?1 AND r.active=1 AND r.seq>?3
        AND json_extract(r.body,'$.role')='tool'
        AND (?4 IS NULL OR q.call_id=?4)
     ORDER BY r.seq DESC LIMIT ?5";

impl Store {
    /// The newest `limit` active, finished exchanges of tool `tool` after
    /// sequence `after`, oldest first, as `(result seq, result, request)`.
    ///
    /// Requests are gathered in one pass over the session's active assistant
    /// messages and joined to results by call id, so the cost grows with the
    /// transcript, not with its square as a per-result scan of earlier messages
    /// would.
    fn memory_tool_exchanges(
        &self,
        tool: &str,
        session: &str,
        after: i64,
        call_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, Message, ToolCall)>> {
        let mut stmt = self.conn.prepare(TOOL_EXCHANGES)?;
        let mut rows = stmt.query(params![
            session,
            tool,
            after,
            call_id,
            limit.min(MEMORY_QUERY_ROWS)
        ])?;
        let mut exchanges = Vec::new();
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let result = row.get_ref(1)?.as_str()?;
            let call = row.get_ref(2)?.as_str()?;
            exchanges.push((
                seq,
                serde_json::from_str(result)?,
                serde_json::from_str(call)?,
            ));
        }
        exchanges.reverse();
        Ok(exchanges)
    }
}

impl MemoryReader for Store {
    fn memory_source_reads(
        &self,
        session: &str,
        after: i64,
        call_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, Message, ToolCall)>> {
        self.memory_tool_exchanges("read_file", session, after, call_id, limit)
    }

    fn memory_shell_runs(
        &self,
        session: &str,
        after: i64,
        call_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, Message, ToolCall)>> {
        self.memory_tool_exchanges("shell", session, after, call_id, limit)
    }

    fn memory_user_messages(
        &self,
        session: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<(i64, Message)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT seq,body FROM messages
             WHERE session_id=?1 AND active=1 AND seq>?2 AND {}
             ORDER BY seq DESC LIMIT ?3",
            from_user()
        ))?;
        let mut rows = stmt.query(params![session, after, limit.min(MEMORY_QUERY_ROWS)])?;
        let mut messages = Vec::new();
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let body = row.get_ref(1)?.as_str()?;
            messages.push((seq, serde_json::from_str(body)?));
        }
        messages.reverse();
        Ok(messages)
    }

    fn memory_latest_user(&self, session: &str) -> Result<Option<(i64, Message)>> {
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                &format!(
                    "SELECT seq,body FROM messages
                     WHERE session_id=?1 AND active=1 AND {}
                     ORDER BY seq DESC LIMIT 1",
                    from_user()
                ),
                [session],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(seq, body)| Ok((seq, serde_json::from_str(&body)?)))
            .transpose()
    }

    fn memory_events(
        &self,
        session: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<(i64, Message)>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq,body FROM messages
             WHERE session_id=?1 AND active=1 AND seq>?2
             ORDER BY seq DESC LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![session, after, limit.min(MEMORY_QUERY_ROWS)])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let body = row.get_ref(1)?.as_str()?;
            result.push((seq, serde_json::from_str(body)?));
        }
        result.reverse();
        Ok(result)
    }

    fn memory_event_active(&self, session: &str, seq: i64) -> Result<bool> {
        event_active_on(&self.conn, session, seq)
    }

    fn memory_latest_seq(&self, session: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM messages WHERE session_id=?1 AND active=1",
            [session],
            |r| r.get(0),
        )?)
    }

    fn memory_get(&self, scope: &str, key: &str, revision: Option<i64>) -> Result<Option<Memory>> {
        let body: Option<String> = self
            .conn
            .query_row(
                "SELECT r.body FROM memory_revisions r
                 JOIN memories m ON r.scope=m.scope AND r.key=m.key
                 WHERE m.scope=?1 AND m.key=?2 AND m.forgotten=0 AND r.revision=COALESCE(?3,m.revision)",
                params![scope, key, revision],
                |r| r.get(0),
            )
            .optional()?;
        body.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
    }

    fn memory_list(&self, scope: &str) -> Result<Vec<Memory>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.body FROM memories m
             JOIN memory_revisions r ON r.scope=m.scope AND r.key=m.key AND r.revision=m.revision
             WHERE m.scope=?1 AND m.forgotten=0
             ORDER BY m.rowid DESC LIMIT 10000",
        )?;
        let mut rows = stmt.query([scope])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let body = row.get_ref(0)?.as_str()?;
            out.push(serde_json::from_str(body)?);
        }
        Ok(out)
    }

    fn memory_keywords(&self, scope: &str, query: &str) -> Result<Vec<String>> {
        let words = query
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|s| !s.is_empty())
            .take(16)
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(" OR ");
        if words.is_empty() {
            return Ok(vec![]);
        }
        let mut stmt = self.conn.prepare(
            "SELECT key FROM memory_fts WHERE scope=?1 AND memory_fts MATCH ?2
             ORDER BY bm25(memory_fts) LIMIT 40",
        )?;
        Ok(stmt
            .query_map(params![scope, words], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn memory_vector(
        &self,
        scope: &str,
        key: &str,
        revision: i64,
        fingerprint: &str,
    ) -> Result<Option<Vec<f32>>> {
        let decoded: Option<Result<Vec<f32>>> = self
            .conn
            .query_row(
                "SELECT vector FROM memory_vectors
                 WHERE scope=?1 AND key=?2 AND revision=?3 AND fingerprint=?4",
                params![scope, key, revision, fingerprint],
                |r| {
                    let bytes = r.get_ref(0)?.as_blob()?;
                    Ok(super::decode_vector(bytes, "Invalid stored vector"))
                },
            )
            .optional()?;
        decoded.transpose()
    }

    fn memory_task(&self, session: &str) -> Result<Option<TaskState>> {
        let body: Option<String> = self
            .conn
            .query_row(
                "SELECT t.body FROM memory_tasks t
                 JOIN messages m ON m.session_id=t.session AND m.seq=t.through_seq
                 WHERE t.session=?1 AND m.active=1",
                [session],
                |r| r.get(0),
            )
            .optional()?;
        body.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
    }

    fn memory_extraction_cursor(&self, session: &str) -> Result<i64> {
        // Only completed batches are considered. Rows left as 'attempted' by
        // older versions recorded a failed generation and are eligible again.
        Ok(self
            .conn
            .query_row(
                "SELECT through_seq FROM memory_extraction WHERE session=?1 AND status='done'",
                [session],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }
}

impl MemoryWriter for Store {
    fn memory_put(&mut self, scope: &str, expected: i64, mut memory: Memory) -> Result<Memory> {
        ensure!(
            !memory.key.is_empty()
                && memory.key.len() <= 100
                && memory.text.len() <= 1600
                && !memory.text.trim().is_empty(),
            "Memory key/text exceeds limits or is empty"
        );
        ensure!(
            (scope == "@user") == (memory.kind == MemoryKind::Preference),
            "Preference scope mismatch"
        );
        ensure!(expected < 1000, "Memory revision limit reached");
        let tx = self.journal_transaction()?;
        {
            let skip_origin = scope == "@user"
                && memory.kind == MemoryKind::Preference
                && memory.origin_session.is_empty();
            let mut by_session: HashMap<&str, HashSet<i64>> = HashMap::new();
            if !skip_origin {
                by_session
                    .entry(memory.origin_session.as_str())
                    .or_default()
                    .insert(memory.origin_seq);
            }
            for evidence in &memory.evidence {
                by_session
                    .entry(evidence.session.as_str())
                    .or_default()
                    .insert(evidence.seq);
            }
            let mut active_events: HashSet<(&str, i64)> = HashSet::new();
            for (session, seqs) in &by_session {
                let seq_list: Vec<i64> = seqs.iter().copied().collect();
                for chunk in seq_list.chunks(SQLITE_IN_BATCH_SIZE) {
                    let placeholders = sql_placeholders(2, chunk.len());
                    let sql = format!(
                        "SELECT seq FROM messages
                         WHERE session_id=?1 AND active=1 AND seq IN ({placeholders})"
                    );
                    let mut stmt = tx.prepare(&sql)?;
                    let mut bind: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() + 1);
                    bind.push(session);
                    for seq in chunk {
                        bind.push(seq);
                    }
                    let mut rows = stmt.query(bind.as_slice())?;
                    while let Some(row) = rows.next()? {
                        active_events.insert((*session, row.get::<_, i64>(0)?));
                    }
                }
            }
            if !skip_origin {
                ensure!(
                    active_events.contains(&(memory.origin_session.as_str(), memory.origin_seq)),
                    "Memory origin is missing or rewound"
                );
            }
            for evidence in &memory.evidence {
                ensure!(
                    active_events.contains(&(evidence.session.as_str(), evidence.seq)),
                    "Memory evidence is missing or rewound"
                );
            }
        }
        let existing: Option<(i64, bool)> = tx
            .query_row(
                "SELECT revision,forgotten FROM memories WHERE scope=?1 AND key=?2",
                params![scope, memory.key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        ensure!(
            existing.is_none_or(|(_, forgotten)| !forgotten),
            "Memory was forgotten; use a new key for an explicit new finding"
        );
        ensure!(
            existing.map_or(0, |x| x.0) == expected,
            RevisionConflict::Update
        );
        if existing.is_none() {
            let count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM memories WHERE scope=?1",
                [scope],
                |r| r.get(0),
            )?;
            ensure!(
                count < 10000,
                "Memory scope is at its 10000-record capacity"
            );
        }
        memory.revision = expected + 1;
        memory.created_at = now();
        tx.execute(
            "INSERT INTO memory_revisions(scope,key,revision,body) VALUES(?1,?2,?3,?4)",
            params![
                scope,
                memory.key,
                memory.revision,
                serde_json::to_string(&memory)?
            ],
        )?;
        tx.execute(
            "INSERT INTO memories(scope,key,revision) VALUES(?1,?2,?3)
             ON CONFLICT(scope,key) DO UPDATE SET revision=excluded.revision",
            params![scope, memory.key, memory.revision],
        )?;
        tx.execute(
            "DELETE FROM memory_fts WHERE scope=?1 AND key=?2",
            params![scope, memory.key],
        )?;
        tx.execute(
            "INSERT INTO memory_fts(scope,key,text) VALUES(?1,?2,?3)",
            params![scope, memory.key, memory.text],
        )?;
        tx.commit()?;
        Ok(memory)
    }

    fn memory_forget(&mut self, scope: &str, key: &str, expected: i64) -> Result<()> {
        let tx = self.journal_transaction()?;
        ensure!(
            tx.execute(
                "UPDATE memories SET forgotten=1 WHERE scope=?1 AND key=?2 AND revision=?3 AND forgotten=0",
                params![scope, key, expected],
            )? == 1,
            RevisionConflict::Forget
        );
        tx.execute(
            "DELETE FROM memory_fts WHERE scope=?1 AND key=?2",
            params![scope, key],
        )?;
        tx.execute(
            "DELETE FROM memory_vectors WHERE scope=?1 AND key=?2",
            params![scope, key],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn memory_set_vector(
        &mut self,
        scope: &str,
        key: &str,
        revision: i64,
        fingerprint: &str,
        vector: &[f32],
    ) -> Result<()> {
        validate_vector(vector)?;
        let mut bytes = Vec::new();
        super::encode_vector_into(vector, &mut bytes);
        let tx = self.journal_transaction()?;
        ensure!(
            tx.execute(
                "INSERT OR REPLACE INTO memory_vectors(scope,key,revision,fingerprint,vector)
                 SELECT scope,key,revision,?4,?5 FROM memories
                 WHERE scope=?1 AND key=?2 AND revision=?3 AND forgotten=0",
                params![scope, key, revision, fingerprint, bytes],
            )? == 1,
            "Embedding target revision changed or was forgotten"
        );
        tx.commit()?;
        Ok(())
    }

    fn memory_save_task(&mut self, session: &str, state: &TaskState) -> Result<()> {
        ensure!(
            state.next_action.len() <= 1200
                && state.questions.len() <= 8
                && state.questions.iter().all(|q| q.len() <= 400),
            "Task state exceeds bounds"
        );
        let tx = self.journal_transaction()?;
        ensure!(
            event_active_on(&tx, session, state.source_seq)?,
            "Task origin no longer active"
        );
        tx.execute(
            "INSERT INTO memory_tasks(session,through_seq,body) VALUES(?1,?2,?3)
             ON CONFLICT(session) DO UPDATE SET through_seq=excluded.through_seq,body=excluded.body",
            params![session, state.source_seq, serde_json::to_string(state)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn memory_extraction_done(&mut self, session: &str, seq: i64) -> Result<()> {
        let tx = self.journal_transaction()?;
        tx.execute(
            "INSERT INTO memory_extraction(session,through_seq,status) VALUES(?1,?2,'done')
             ON CONFLICT(session) DO UPDATE SET through_seq=excluded.through_seq,status='done'",
            params![session, seq],
        )?;
        tx.commit()?;
        Ok(())
    }
}
