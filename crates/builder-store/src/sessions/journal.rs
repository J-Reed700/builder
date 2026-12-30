//! Conversation journal reads, history paging, compaction checkpoints, and
//! message-derived projections.
use crate::{Store, from_user, insert_message, now, touch};
use anyhow::{Context, Result, ensure};
use builder_core::domain::{
    execution::ExecutionRepository,
    protocol::Message,
    session::{HistoryEntry, HistoryPage, JournalRepository},
    todo::List,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) fn read_messages_on(conn: &Connection, id: &str, filter: &str) -> Result<Vec<Message>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT body FROM messages WHERE session_id=?1 {filter} ORDER BY seq"
    ))?;
    let mut rows = stmt.query([id])?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next()? {
        let body = row.get_ref(0)?.as_str()?;
        messages.push(serde_json::from_str(body)?);
    }
    Ok(messages)
}

pub(super) fn messages_on(conn: &Connection, id: &str) -> Result<Vec<Message>> {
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

impl JournalRepository for Store {
    fn history_page(&self, id: &str, before: i64, include_archived: bool) -> Result<HistoryPage> {
        const MAX_BYTES: usize = 8 * 1024 * 1024;
        let mut stmt = self.conn.prepare(
            "SELECT seq,active,CASE WHEN length(CAST(body AS BLOB))<=8388608 THEN body ELSE NULL END
             FROM messages
             WHERE session_id=?1 AND seq<?2 AND (active=1 OR ?3)
             ORDER BY seq DESC LIMIT 26",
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
            let body: Option<&str> = row.get_ref(2)?.as_str_or_null()?;
            let body = body.context(
                "A transcript message exceeds the 8 MiB browser limit; inspect it locally",
            )?;
            if bytes + body.len() > MAX_BYTES {
                more = true;
                break;
            }
            bytes += body.len();
            let message: Message = serde_json::from_str(body)?;
            entries.push(HistoryEntry {
                seq: row.get(0)?,
                active: row.get(1)?,
                message,
                image_markers: BTreeMap::new(),
            });
        }
        // Batch image-existence checks for the entire page in one SQL query
        // instead of one `SELECT EXISTS(...)` per attached image reference.
        let mut image_hashes = Vec::new();
        let mut seen_hashes = HashSet::new();
        for entry in &entries {
            for image in &entry.message.images {
                if seen_hashes.insert(image.hash.as_str()) {
                    image_hashes.push(image.hash.as_str());
                }
            }
        }
        if !image_hashes.is_empty() {
            let stored = self.stored_image_hashes(&image_hashes)?;
            for entry in &mut entries {
                for (at, image) in entry.message.images.iter().enumerate() {
                    if !stored.contains(image.hash.as_str()) {
                        entry.image_markers.insert(at, image.unavailable_marker());
                    }
                }
            }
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
        Ok(self
            .conn
            .query_row(
                "SELECT json_extract(body,'$.role') IN ('user','tool')
                        OR COALESCE(json_array_length(body,'$.tool_calls'),0)>0
                 FROM messages
                 WHERE session_id=?1 AND active=1
                 ORDER BY seq DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    fn messages(&self, id: &str) -> Result<Vec<Message>> {
        messages_on(&self.conn, id)
    }

    fn history_messages(&self, id: &str) -> Result<Vec<Message>> {
        read_messages_on(&self.conn, id, "AND active=1")
    }

    fn archived_messages(&self, id: &str) -> Result<Vec<Message>> {
        read_messages_on(
            &self.conn,
            id,
            "AND (active=0 OR seq<=(SELECT MAX(through_seq) FROM context_checkpoints WHERE session_id=messages.session_id))",
        )
    }

    fn checkpoint_messages(&self, id: &str) -> Result<Option<Vec<Message>>> {
        let context: Option<String> = self
            .conn
            .query_row(
                "SELECT context FROM context_checkpoints WHERE session_id=?1 AND active=1 ORDER BY id DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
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
        tx.execute(
            "INSERT INTO context_checkpoints(session_id,through_seq,context,created_at) VALUES (?1,?2,?3,?4)",
            params![id, through, serde_json::to_string(context)?, now()],
        )?;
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
        let mut stmt = self.conn.prepare(&format!(
            "SELECT seq,body FROM messages
             WHERE session_id=?1 AND active=1 AND {}
             ORDER BY seq",
            from_user()
        ))?;
        let mut rows = stmt.query([id])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let body = row.get_ref(1)?.as_str()?;
            out.push((seq, serde_json::from_str(body)?));
        }
        Ok(out)
    }

    fn latest_user_seq(&self, session: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            &format!(
                "SELECT COALESCE(MAX(seq),0) FROM messages
                 WHERE session_id=?1 AND active=1 AND {}",
                from_user()
            ),
            [session],
            |r| r.get(0),
        )?)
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
                &format!(
                    "SELECT body FROM turn_context WHERE session_id=?1 AND user_seq=(
                       SELECT MAX(seq) FROM messages
                       WHERE session_id=?1 AND active=1 AND {})",
                    from_user()
                ),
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
