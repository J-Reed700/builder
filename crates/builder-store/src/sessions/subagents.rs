//! Subagent child-session metadata, lifecycle transitions, and report delivery.
use crate::{SQLITE_IN_BATCH_SIZE, Store, now, sql_placeholders};
use anyhow::Result;
use builder_core::domain::subagent::{
    INTERRUPTED_REPORT, SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentRecord,
    SubagentRepository, SubagentStartMeta, SubagentStatus, UndeliveredReport,
};
use rusqlite::{OptionalExtension, ToSql, params};
use std::collections::HashSet;

const SUBAGENT_COLUMNS: &str = "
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
    sa.error";

const SUBAGENT_FROM: &str = " FROM subagent_sessions sa JOIN sessions s ON s.id = sa.session_id";

fn subagent_record_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SubagentRecord> {
    let isolation = r.get_ref(5)?.as_str()?;
    let mode = r.get_ref(6)?.as_str()?;
    let status = r.get_ref(7)?.as_str()?;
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
        isolation: SubagentIsolation::parse(isolation),
        mode: SubagentMode::parse(mode),
        status: SubagentStatus::parse(status),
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

impl SubagentRepository for Store {
    fn list_subagents(&self, parent: &str) -> Result<Vec<SubagentRecord>> {
        let sql = format!(
            "SELECT {SUBAGENT_COLUMNS}{SUBAGENT_FROM} WHERE sa.parent_id=?1 ORDER BY sa.rowid DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([parent], subagent_record_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn subagent(&self, session_id: &str) -> Result<Option<SubagentRecord>> {
        let sql = format!("SELECT {SUBAGENT_COLUMNS}{SUBAGENT_FROM} WHERE sa.session_id=?1");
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
        for chunk in session_ids.chunks(SQLITE_IN_BATCH_SIZE) {
            let placeholders = sql_placeholders(2, chunk.len());
            let sql = format!(
                "UPDATE subagent_sessions SET delivered=?1 WHERE session_id IN ({placeholders})"
            );
            let mut bind: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() + 1);
            bind.push(&delivered);
            for id in chunk {
                bind.push(id);
            }
            tx.execute(&sql, bind.as_slice())?;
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
        let live_set: HashSet<&str> = live.iter().map(String::as_str).collect();
        // A worker holds its subagent's session lock for as long as it runs.
        // Check one subagent at a time so we never hold unbounded lock FDs,
        // treating only lock contention as an active worker and propagating
        // real OS/ID errors cleanly.
        let finished = now();
        let mut marked = 0;
        for id in recorded
            .into_iter()
            .filter(|id| !live_set.contains(id.as_str()))
        {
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
                    "Interrupted: Buildog stopped before this subagent finished",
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
            "SELECT {SUBAGENT_COLUMNS}, sa.report{SUBAGENT_FROM}
             WHERE sa.parent_id=?1 AND sa.delivered=0 AND sa.status IN (?2, ?3, ?4)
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
