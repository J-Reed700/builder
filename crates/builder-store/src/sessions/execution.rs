//! Tool-execution claims, attempts, durable tool results, and outcomes.
use crate::{INTERRUPTED_SIDE_EFFECT_FREE, Store, insert_message, now, touch};
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::{
    execution::{AttemptOutcome, ExecutionRepository, ToolOutcome, ToolRunState},
    protocol::Message,
};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};

impl Store {
    fn claim(&mut self, session: &str, call: &str, side_effect_free: bool) -> Result<bool> {
        let tx = self.journal_transaction()?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO tool_runs(session_id,call_id,state,side_effect_free) VALUES (?1,?2,'started',?3)",
            params![session, call, side_effect_free],
        )? == 1;
        tx.commit()?;
        Ok(inserted)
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
        let tx = self.journal_transaction()?;
        tx.execute(
            "UPDATE attempts SET status='failed',detail='Interrupted by user'
             WHERE session_id=?1 AND status='running'",
            [id],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn begin_attempt(&mut self, id: &str) -> Result<i64> {
        let tx = self.journal_transaction()?;
        tx.execute(
            "INSERT INTO attempts(session_id,started_at,status) VALUES (?1,?2,'running')",
            params![id, now()],
        )?;
        let attempt = tx.last_insert_rowid();
        tx.commit()?;
        Ok(attempt)
    }

    fn finish_attempt(&mut self, attempt: i64, status: AttemptOutcome, detail: &str) -> Result<()> {
        let tx = self.journal_transaction()?;
        tx.execute(
            "UPDATE attempts SET status=?2,detail=?3 WHERE id=?1",
            params![attempt, status.as_str(), detail],
        )?;
        tx.commit()?;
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
                "UPDATE tool_runs SET state='finished',result=?3,outcome=?4
                 WHERE session_id=?1 AND call_id=?2 AND state='started'",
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
            Some(state) => bail!("Unknown durable tool state: {state}"),
        }
    }

    fn tool_result(&self, session: &str, call: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT result FROM tool_runs WHERE session_id=?1 AND call_id=?2",
                params![session, call],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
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
            "UPDATE tool_runs SET state='finished',result=?3,outcome=?4
             WHERE session_id=?1 AND call_id=?2 AND state='started'",
            params![session, call, result, serde_json::to_string(&outcome)?],
        )?;
        tx.execute(
            "INSERT INTO messages(session_id,body) VALUES (?1,?2)",
            params![
                session,
                serde_json::to_string(&Message::tool(call, result.into()))?
            ],
        )?;
        touch(&tx, session)?;
        tx.commit()?;
        Ok(())
    }

    fn tool_outcomes(&self, session: &str) -> Result<HashMap<String, ToolOutcome>> {
        let mut stmt = self.conn.prepare(
            "SELECT call_id,outcome FROM tool_runs WHERE session_id=?1 AND outcome IS NOT NULL",
        )?;
        let mut rows = stmt.query([session])?;
        let mut outcomes = HashMap::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let outcome = row.get_ref(1)?.as_str()?;
            outcomes.insert(id, serde_json::from_str(outcome)?);
        }
        Ok(outcomes)
    }
}
