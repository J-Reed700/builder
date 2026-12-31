//! Turn interruption, cancellation, rewinding, clearing, and composer drafts.
use super::journal::messages_on;
use crate::{
    INTERRUPTED_SIDE_EFFECT_FREE, SQLITE_IN_BATCH_SIZE, Store, from_user, insert_message, now,
    sql_placeholders, touch,
};
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role},
    session::{RewindOutcome, TurnRepository},
};
use rusqlite::{Connection, OptionalExtension, ToSql, Transaction, params};
use std::collections::{HashMap, HashSet};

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

fn read_active_seq_messages(conn: &Connection, id: &str) -> Result<Vec<(i64, Message)>> {
    let mut stmt = conn
        .prepare("SELECT seq,body FROM messages WHERE session_id=?1 AND active=1 ORDER BY seq")?;
    let mut rows = stmt.query([id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let body = row.get_ref(1)?.as_str()?;
        out.push((seq, serde_json::from_str(body)?));
    }
    Ok(out)
}

struct ToolRunRow {
    state: String,
    result: Option<String>,
    side_effect_free: bool,
}

fn fetch_tool_runs(
    tx: &Transaction<'_>,
    id: &str,
    call_ids: &[&str],
) -> Result<HashMap<String, ToolRunRow>> {
    let mut runs = HashMap::with_capacity(call_ids.len());
    for chunk in call_ids.chunks(SQLITE_IN_BATCH_SIZE) {
        let placeholders = sql_placeholders(2, chunk.len());
        let sql = format!(
            "SELECT call_id,state,result,side_effect_free
             FROM tool_runs
             WHERE session_id=?1 AND call_id IN ({placeholders})"
        );
        let mut stmt = tx.prepare(&sql)?;
        let mut bind: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() + 1);
        bind.push(&id);
        for call_id in chunk {
            bind.push(call_id);
        }
        let rows = stmt.query_map(bind.as_slice(), |r| {
            Ok((
                r.get::<_, String>(0)?,
                ToolRunRow {
                    state: r.get(1)?,
                    result: r.get(2)?,
                    side_effect_free: r.get(3)?,
                },
            ))
        })?;
        for row in rows {
            let (call_id, run) = row?;
            runs.insert(call_id, run);
        }
    }
    Ok(runs)
}

fn close_pending_iter<'a, I>(tx: &Transaction<'_>, id: &str, messages: I) -> Result<usize>
where
    I: IntoIterator<Item = &'a Message>,
    I::IntoIter: Clone,
{
    let iter = messages.into_iter();
    let pending = iter
        .clone()
        .last()
        .is_some_and(|m| m.role == Role::User || m.role == Role::Tool || !m.tool_calls.is_empty());
    let mut uncertain = 0;
    if pending {
        let completed: HashSet<&str> = iter
            .clone()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        let uncompleted: Vec<&str> = iter
            .flat_map(|m| m.tool_calls.iter())
            .map(|call| call.id.as_str())
            .filter(|call_id| !completed.contains(*call_id))
            .collect();
        if !uncompleted.is_empty() {
            let mut unique_ids = Vec::with_capacity(uncompleted.len());
            let mut seen = HashSet::with_capacity(uncompleted.len());
            for &call_id in &uncompleted {
                if seen.insert(call_id) {
                    unique_ids.push(call_id);
                }
            }
            let mut runs = fetch_tool_runs(tx, id, &unique_ids)?;
            let mut upsert = tx.prepare(
                "INSERT INTO tool_runs(session_id,call_id,state,result,outcome) VALUES (?1,?2,'finished',?3,?4)
                 ON CONFLICT(session_id,call_id) DO UPDATE SET state='finished',result=excluded.result,
                 outcome=COALESCE(excluded.outcome,tool_runs.outcome)",
            )?;
            let failed_outcome = serde_json::to_string(&ToolOutcome::Failed)?;
            let uncertain_outcome = serde_json::to_string(&ToolOutcome::Uncertain)?;
            let has_duplicates = unique_ids.len() < uncompleted.len();
            for call_id in uncompleted {
                let (result, outcome) = match runs.get(call_id) {
                    None => (
                        "CANCELLED: User stopped this turn before this tool ran. Do not execute the cancelled request.".to_owned(),
                        None,
                    ),
                    Some(ToolRunRow {
                        state,
                        result: Some(result),
                        ..
                    }) if state == "finished" => (result.clone(), None),
                    Some(ToolRunRow {
                        side_effect_free: true,
                        ..
                    }) => (
                        INTERRUPTED_SIDE_EFFECT_FREE.to_owned(),
                        Some(failed_outcome.as_str()),
                    ),
                    Some(_) => {
                        uncertain += 1;
                        (
                            "ERROR: Execution uncertain after interruption. Do not rerun this tool; inspect any side effects before further mutations.".to_owned(),
                            Some(uncertain_outcome.as_str()),
                        )
                    }
                };
                upsert.execute(params![id, call_id, result, outcome])?;
                if has_duplicates {
                    runs.insert(
                        call_id.to_owned(),
                        ToolRunRow {
                            state: "finished".to_owned(),
                            result: Some(result.clone()),
                            side_effect_free: false,
                        },
                    );
                }
                insert_message(tx, id, &Message::tool(call_id, result))?;
            }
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
        let uncertain = close_pending_iter(&tx, id, &messages)?;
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
        let tx = self.journal_transaction()?;
        let active_messages = read_active_seq_messages(&tx, id)?;
        let mut active_user_turns = 0usize;
        let mut cutoff: Option<(i64, &Message)> = None;
        for (seq, message) in active_messages.iter().rev() {
            if message.is_from_user() {
                active_user_turns += 1;
                if active_user_turns == turns {
                    cutoff = Some((*seq, message));
                    break;
                }
            }
        }
        let (cutoff_seq, cutoff_message) = match cutoff {
            Some(found) => found,
            None => {
                ensure_turn_count(turns, active_user_turns)?;
                bail!("No previous user message to rewind");
            }
        };
        let prompt = cutoff_message.content.clone().unwrap_or_default();
        let had_tool_calls = active_messages
            .iter()
            .any(|(seq, message)| *seq >= cutoff_seq && !message.tool_calls.is_empty());
        let uncertain =
            close_pending_iter(&tx, id, active_messages.iter().map(|(_, message)| message))?;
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
        tx.execute(
            "UPDATE session_state SET mask_watermark=NULL, updated_at=?2 WHERE session_id=?1",
            params![id, now()],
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
        let uncertain = close_pending_iter(&tx, id, &messages)?;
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
        // Where the routing stood, what the model had seen, and any pinned
        // outbound observation masks were the old conversation's: a restart
        // before the next save must not resume them.
        tx.execute(
            "UPDATE session_state SET routing=NULL, observed=NULL, mask_watermark=NULL, updated_at=?2 WHERE session_id=?1",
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
        let mut stmt = self.conn.prepare(&format!(
            "SELECT seq FROM messages
             WHERE session_id=?1 AND active=1 AND {}
             ORDER BY seq ASC",
            from_user()
        ))?;
        let rows = stmt.query_map([session_id], |r| r.get::<_, i64>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}
