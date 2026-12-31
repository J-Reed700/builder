//! Conversation journal reads, history paging, compaction checkpoints, and
//! message-derived projections.
use crate::{Store, from_user, insert_message, now, touch};
use anyhow::{Context, Result, ensure};
use builder_core::domain::{
    execution::ExecutionRepository,
    protocol::{Message, Role},
    session::{
        HistoryEntry, HistoryPage, JournalRepository, TurnTimelineEntry, TurnTokenBreakdown,
    },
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
        tx.execute(
            "UPDATE session_state SET mask_watermark=NULL, updated_at=?2 WHERE session_id=?1",
            params![id, now()],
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

    fn turn_timeline(&self, id: &str) -> Result<Vec<TurnTimelineEntry>> {
        let mut msg_stmt = self.conn.prepare(
            "SELECT seq, body FROM messages WHERE session_id=?1 AND active=1 ORDER BY seq ASC",
        )?;
        let mut msg_rows = msg_stmt.query([id])?;
        let mut messages: Vec<(i64, Message)> = Vec::new();
        while let Some(row) = msg_rows.next()? {
            let seq: i64 = row.get(0)?;
            let body = row.get_ref(1)?.as_str()?;
            messages.push((seq, serde_json::from_str(body)?));
        }

        let mut ctx_stmt = self
            .conn
            .prepare("SELECT user_seq, body FROM turn_context WHERE session_id=?1")?;
        let contexts: HashMap<i64, String> = ctx_stmt
            .query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<_>>()?;

        let mut cp_stmt = self.conn.prepare(
            "SELECT turn_id, path FROM turn_file_checkpoints
             WHERE session_id=?1
             ORDER BY turn_id ASC, path ASC",
        )?;
        let mut checkpoints: HashMap<i64, Vec<String>> = HashMap::new();
        let mut cp_rows = cp_stmt.query([id])?;
        while let Some(row) = cp_rows.next()? {
            let turn_id: i64 = row.get(0)?;
            let path: String = row.get(1)?;
            checkpoints.entry(turn_id).or_default().push(path);
        }

        Ok(build_turn_timeline(&messages, &contexts, &checkpoints))
    }
}

fn is_read_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "list_files" | "search" | "code_search" | "history_read"
    )
}

fn is_write_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file" | "edit_file" | "multi_edit" | "apply_patch"
    )
}

fn bytes_to_tokens(bytes: usize) -> u64 {
    if bytes == 0 {
        0
    } else {
        (bytes as u64).saturating_add(3) / 4
    }
}

fn turn_label(prompt: Option<&str>, turn_index: usize) -> String {
    let first_line = prompt
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first_line.is_empty() {
        return format!("Turn {turn_index}");
    }
    let clipped: String = first_line.chars().take(48).collect();
    if first_line.chars().count() > 48 {
        format!("{clipped}…")
    } else {
        clipped
    }
}

fn build_turn_timeline(
    messages: &[(i64, Message)],
    contexts: &HashMap<i64, String>,
    checkpoints: &HashMap<i64, Vec<String>>,
) -> Vec<TurnTimelineEntry> {
    struct PendingTurn {
        turn_index: usize,
        user_seq: i64,
        end_seq: i64,
        label: String,
        tool_count: usize,
    }

    let mut sys_bytes = 0usize;
    let mut read_bytes = 0usize;
    let mut reason_bytes = 0usize;
    let mut out_bytes = 0usize;
    let mut call_tools: HashMap<String, String> = HashMap::new();
    let mut any_modified = false;
    let mut turns: Vec<TurnTimelineEntry> = Vec::new();
    let mut current: Option<PendingTurn> = None;

    let flush_turn = |pending: PendingTurn,
                      sys_bytes: usize,
                      read_bytes: usize,
                      reason_bytes: usize,
                      out_bytes: usize,
                      any_modified: &mut bool,
                      turns: &mut Vec<TurnTimelineEntry>| {
        let system_tools = bytes_to_tokens(sys_bytes);
        let file_reads = bytes_to_tokens(read_bytes);
        let reasoning = bytes_to_tokens(reason_bytes);
        let output = bytes_to_tokens(out_bytes);
        let total = system_tools
            .saturating_add(file_reads)
            .saturating_add(reasoning)
            .saturating_add(output);
        let checkpoint_files = checkpoints
            .get(&pending.user_seq)
            .cloned()
            .unwrap_or_default();
        let snapshot_label = if !checkpoint_files.is_empty() {
            *any_modified = true;
            format!(
                "{} {} checkpointed",
                checkpoint_files.len(),
                if checkpoint_files.len() == 1 {
                    "file"
                } else {
                    "files"
                }
            )
        } else if *any_modified {
            "No new file edits in turn".to_owned()
        } else if pending.tool_count > 0 {
            "Read-only · 0 files modified".to_owned()
        } else {
            "Clean working tree".to_owned()
        };
        turns.push(TurnTimelineEntry {
            turn_index: pending.turn_index,
            user_seq: pending.user_seq,
            end_seq: pending.end_seq,
            label: pending.label,
            tool_count: pending.tool_count,
            checkpoint_files,
            snapshot_label,
            tokens: TurnTokenBreakdown {
                system_tools,
                file_reads,
                reasoning,
                output,
                total,
            },
        });
    };

    for (seq, msg) in messages {
        if msg.is_from_user() {
            if let Some(prev) = current.take() {
                flush_turn(
                    prev,
                    sys_bytes,
                    read_bytes,
                    reason_bytes,
                    out_bytes,
                    &mut any_modified,
                    &mut turns,
                );
            }
            let turn_index = turns.len() + 1;
            sys_bytes = sys_bytes.saturating_add(msg.content.as_deref().map_or(0, str::len));
            if let Some(ctx) = contexts.get(seq) {
                sys_bytes = sys_bytes.saturating_add(ctx.len());
            }
            current = Some(PendingTurn {
                turn_index,
                user_seq: *seq,
                end_seq: *seq,
                label: turn_label(msg.content.as_deref(), turn_index),
                tool_count: 0,
            });
            continue;
        }

        if let Some(active) = &mut current {
            active.end_seq = *seq;
        }
        match msg.role {
            Role::System => {
                sys_bytes = sys_bytes.saturating_add(msg.content.as_deref().map_or(0, str::len));
            }
            Role::Assistant => {
                if let Some(reasoning) = msg.reasoning.as_deref() {
                    reason_bytes = reason_bytes.saturating_add(reasoning.len());
                }
                if let Some(content) = msg.content.as_deref() {
                    out_bytes = out_bytes.saturating_add(content.len());
                }
                if let Some(active) = &mut current {
                    active.tool_count = active.tool_count.saturating_add(msg.tool_calls.len());
                }
                for call in &msg.tool_calls {
                    call_tools.insert(call.id.clone(), call.function.name.clone());
                    let arg_len = call.function.name.len() + call.function.arguments.len();
                    if is_write_tool(&call.function.name) {
                        out_bytes = out_bytes.saturating_add(arg_len);
                    } else {
                        sys_bytes = sys_bytes.saturating_add(arg_len);
                    }
                }
            }
            Role::Tool => {
                let tool_name = msg
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| call_tools.get(id))
                    .map(String::as_str)
                    .unwrap_or("");
                let len = msg.content.as_deref().map_or(0, str::len);
                if is_read_tool(tool_name) {
                    read_bytes = read_bytes.saturating_add(len);
                } else if is_write_tool(tool_name) {
                    out_bytes = out_bytes.saturating_add(len);
                } else {
                    sys_bytes = sys_bytes.saturating_add(len);
                }
            }
            // A note of the runtime's own.
            Role::User => {
                sys_bytes = sys_bytes.saturating_add(msg.content.as_deref().map_or(0, str::len));
            }
        }
    }

    if let Some(last) = current.take() {
        flush_turn(
            last,
            sys_bytes,
            read_bytes,
            reason_bytes,
            out_bytes,
            &mut any_modified,
            &mut turns,
        );
    }
    turns
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::{
        markers::RUNTIME_PREFIX,
        protocol::{Function, ToolCall},
        session::{
            FileCheckpointRepository, SessionRepository, TurnFileCheckpointInput, TurnRepository,
        },
    };

    #[test]
    fn turn_timeline_projects_turns_checkpoints_and_token_categories() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let id = store
            .create(
                "Timeline test",
                "local",
                dir.path(),
                &"System prompt ".repeat(20),
            )
            .unwrap();

        // Turn 1: read-only research
        store
            .interrupt_turn_with_context(&id, Some("Inspect auth.rs"), Some(&"ctx".repeat(40)))
            .unwrap();
        let turn1_seq = store.latest_user_seq(&id).unwrap();
        store
            .append(
                &id,
                &Message {
                    role: Role::Assistant,
                    content: None,
                    reasoning: Some("Thinking about auth".repeat(10)),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: Function {
                            name: "read_file".into(),
                            arguments: r#"{"path":"src/auth.rs"}"#.into(),
                        },
                    }],
                    tool_call_id: None,
                    provider_state: None,
                    images: vec![],
                },
            )
            .unwrap();
        store
            .append(&id, &Message::tool("c1", "pub fn auth() {}".repeat(30)))
            .unwrap();
        store
            .append(&id, &Message::text(Role::Assistant, "Read auth.rs."))
            .unwrap();
        // A subagent's report belongs to the turn it arrives in.
        let note = format!("{RUNTIME_PREFIX}] A subagent finished.");
        store.append(&id, &Message::text(Role::User, note)).unwrap();

        // Turn 2: edit file with checkpoint
        store
            .append(&id, &Message::text(Role::User, "Fix auth retry"))
            .unwrap();
        let turn2_seq = store.latest_user_seq(&id).unwrap();
        store
            .append(
                &id,
                &Message {
                    role: Role::Assistant,
                    content: Some("Updated auth.rs".into()),
                    reasoning: Some("Patching".repeat(5)),
                    tool_calls: vec![ToolCall {
                        id: "c2".into(),
                        kind: "function".into(),
                        function: Function {
                            name: "edit_file".into(),
                            arguments: r#"{"path":"src/auth.rs","old":"a","new":"b"}"#.into(),
                        },
                    }],
                    tool_call_id: None,
                    provider_state: None,
                    images: vec![],
                },
            )
            .unwrap();
        store
            .append(&id, &Message::tool("c2", "Edited src/auth.rs".into()))
            .unwrap();
        store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &id,
                turn_id: turn2_seq,
                path: "src/auth.rs",
                existed: true,
                backup_path: None,
                before_sha256: Some("abc"),
                after_sha256: Some("def"),
            })
            .unwrap();

        let timeline = store.turn_timeline(&id).unwrap();
        assert_eq!(timeline.len(), 2);

        let t1 = &timeline[0];
        assert_eq!(t1.turn_index, 1);
        assert_eq!(t1.user_seq, turn1_seq);
        assert_eq!(t1.end_seq, turn2_seq - 1);
        assert_eq!(t1.label, "Inspect auth.rs");
        assert_eq!(t1.tool_count, 1);
        assert!(t1.checkpoint_files.is_empty());
        assert_eq!(t1.snapshot_label, "Read-only · 0 files modified");
        assert!(t1.tokens.system_tools > 0);
        assert!(t1.tokens.file_reads > 0);
        assert!(t1.tokens.reasoning > 0);
        assert!(t1.tokens.output > 0);
        assert_eq!(
            t1.tokens.total,
            t1.tokens.system_tools + t1.tokens.file_reads + t1.tokens.reasoning + t1.tokens.output
        );

        let t2 = &timeline[1];
        assert_eq!(t2.turn_index, 2);
        assert_eq!(t2.user_seq, turn2_seq);
        assert_eq!(t2.label, "Fix auth retry");
        assert_eq!(t2.tool_count, 1);
        assert_eq!(t2.checkpoint_files, vec!["src/auth.rs".to_owned()]);
        assert_eq!(t2.snapshot_label, "1 file checkpointed");
        assert!(t2.tokens.total > t1.tokens.total);
    }
}
