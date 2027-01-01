//! Durable schedule definitions, queued/running occurrences, and scheduler lock.
use super::{Store, lock_contended, private_lock_options};
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::schedule::{
    Cadence, Definition, RequestedSchedule, Run, RunStatus, Schedule, ScheduleRepository,
    ScheduleState,
};
use fs2::FileExt;
use rusqlite::{OptionalExtension, params};
use std::fs::File;

const SCHEDULE_COLUMNS: &str = "id,definition,state,next_due";
const RUN_COLUMNS: &str =
    "id,schedule_id,occurrence,manual,status,session_id,started_at,finished_at,detail";

fn json_column<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    let value = row.get_ref(index)?.as_str()?;
    serde_json::from_str(value).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn parse_schedule_state(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<ScheduleState> {
    match row.get_ref(index)?.as_str()? {
        "active" => Ok(ScheduleState::Active),
        "paused" => Ok(ScheduleState::Paused),
        "completed" => Ok(ScheduleState::Completed),
        "deleted" => Ok(ScheduleState::Deleted),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            format!("unknown schedule state '{other}'").into(),
        )),
    }
}

fn parse_run_status(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<RunStatus> {
    match row.get_ref(index)?.as_str()? {
        "queued" => Ok(RunStatus::Queued),
        "running" => Ok(RunStatus::Running),
        "succeeded" => Ok(RunStatus::Succeeded),
        "unverified" => Ok(RunStatus::Unverified),
        "failed" => Ok(RunStatus::Failed),
        "interrupted" => Ok(RunStatus::Interrupted),
        "blocked" => Ok(RunStatus::Blocked),
        "cancelled" => Ok(RunStatus::Cancelled),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            format!("unknown run status '{other}'").into(),
        )),
    }
}

fn schedule_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Schedule> {
    Ok(Schedule {
        id: row.get(0)?,
        definition: json_column(row, 1)?,
        state: parse_schedule_state(row, 2)?,
        next_due: row.get(3)?,
    })
}

fn run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        id: row.get(0)?,
        schedule_id: row.get(1)?,
        occurrence: row.get(2)?,
        manual: row.get(3)?,
        status: parse_run_status(row, 4)?,
        session_id: row.get(5)?,
        started_at: row.get(6)?,
        finished_at: row.get(7)?,
        detail: row.get(8)?,
    })
}

/// Exclusive process lifetime ownership, released when the guard drops and
/// closes the file. Never unlink this file: doing so would allow a second owner
/// to lock a new inode while the first is still running.
pub struct SchedulerGuard {
    /// Held only to keep the lock; never read.
    _file: File,
}

impl Store {
    pub fn scheduler_running(&self) -> Result<bool> {
        let path = self.home.join("scheduler.lock");
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        match FileExt::try_lock_shared(&file) {
            Ok(()) => {
                let _ = FileExt::unlock(&file);
                Ok(false)
            }
            Err(error) if lock_contended(&error) => Ok(true),
            Err(error) => Err(error.into()),
        }
    }
}

impl ScheduleRepository for Store {
    type Owner = SchedulerGuard;

    fn scheduler_lock(&self) -> Result<SchedulerGuard> {
        let file = private_lock_options().open(self.home.join("scheduler.lock"))?;
        file.try_lock_exclusive()
            .context("A Buildog scheduler is already running for this home")?;
        Ok(SchedulerGuard { _file: file })
    }

    fn schedule_create(&mut self, definition: &Definition, now: i64) -> Result<Schedule> {
        definition.validate()?;
        let next_due = definition.cadence.first(now)?;
        let id = uuid::Uuid::new_v4().to_string();
        let tx = self.journal_transaction()?;
        tx.execute(
            "INSERT INTO schedules(id,definition,state,next_due,created_at)
             VALUES (?1,?2,'active',?3,?4)",
            params![id, serde_json::to_string(definition)?, next_due, now],
        )?;
        tx.commit()?;
        Ok(Schedule {
            id,
            definition: definition.clone(),
            state: ScheduleState::Active,
            next_due,
        })
    }

    fn schedule_create_once(
        &mut self,
        definition: &Definition,
        now: i64,
        request_id: &str,
        max_per_workspace: usize,
        max_total: usize,
    ) -> Result<RequestedSchedule> {
        definition.validate()?;
        let next_due = definition.cadence.first(now)?;
        let tx = self.journal_transaction()?;
        let existing: Option<Schedule> = tx
            .query_row(
                "SELECT s.id,s.definition,s.state,s.next_due
                 FROM schedule_requests r
                 JOIN schedules s ON s.id=r.schedule_id
                 WHERE r.request_id=?1",
                [request_id],
                schedule_row,
            )
            .optional()?;
        if let Some(schedule) = existing {
            return Ok(RequestedSchedule::Existing(schedule));
        }
        let (held, total): (usize, usize) = tx.query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN json_extract(definition,'$.workspace')=?1 THEN 1 ELSE 0 END), 0),
                COUNT(*)
             FROM schedules
             WHERE state!='deleted'",
            [definition.workspace.to_string_lossy()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if held >= max_per_workspace {
            return Ok(RequestedSchedule::AtLimit(held));
        }
        if total >= max_total {
            return Ok(RequestedSchedule::AtTotalLimit(total));
        }
        let id = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO schedules(id,definition,state,next_due,created_at)
             VALUES (?1,?2,'active',?3,?4)",
            params![id, serde_json::to_string(definition)?, next_due, now],
        )?;
        tx.execute(
            "INSERT INTO schedule_requests(request_id,schedule_id) VALUES (?1,?2)",
            params![request_id, id],
        )?;
        tx.commit()?;
        Ok(RequestedSchedule::Created(Schedule {
            id,
            definition: definition.clone(),
            state: ScheduleState::Active,
            next_due,
        }))
    }

    fn schedules(&self) -> Result<Vec<Schedule>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE state!='deleted' ORDER BY next_due,id"
        ))?;
        Ok(stmt
            .query_map([], schedule_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn schedule_get(&self, id: &str) -> Result<Schedule> {
        self.conn
            .query_row(
                &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id=?1"),
                [id],
                schedule_row,
            )
            .context("Schedule not found")
    }

    fn schedule_resolve(&self, prefix: &str) -> Result<Schedule> {
        ensure!(!prefix.is_empty(), "Schedule ID is required");
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE substr(id,1,length(?1))=?1 LIMIT 2"
        ))?;
        let rows = stmt
            .query_map([prefix], schedule_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match <[Schedule; 1]>::try_from(rows) {
            Ok([schedule]) => Ok(schedule),
            Err(rows) => bail!(
                "Schedule prefix must match exactly one schedule (matched {})",
                rows.len()
            ),
        }
    }

    fn schedule_pause(&mut self, id: &str, delete: bool, now: i64) -> Result<()> {
        let tx = self.journal_transaction()?;
        ensure!(
            tx.execute(
                "UPDATE schedules SET state=?2 WHERE id=?1 AND state!='deleted'",
                params![id, if delete { "deleted" } else { "paused" }]
            )? == 1,
            "Schedule not found or deleted"
        );
        tx.execute(
            "UPDATE schedule_runs
             SET status='cancelled',finished_at=?2,detail='Cancelled before execution'
             WHERE schedule_id=?1 AND status='queued'",
            params![id, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn schedule_resume(&mut self, id: &str, now: i64) -> Result<()> {
        let tx = self.journal_transaction()?;
        let schedule = tx
            .query_row(
                &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id=?1"),
                [id],
                schedule_row,
            )
            .context("Schedule not found")?;
        let next = schedule.definition.cadence.first(now)?;
        ensure!(
            tx.execute(
                "UPDATE schedules SET state='active',next_due=?2
                 WHERE id=?1 AND state!='deleted'
                   AND NOT EXISTS(SELECT 1 FROM schedule_runs WHERE schedule_id=?1 AND status IN ('queued','running'))",
                params![id, next]
            )? == 1,
            "Cannot resume a deleted schedule or one with pending work"
        );
        tx.commit()?;
        Ok(())
    }

    fn schedule_update(&mut self, id: &str, definition: &Definition, now: i64) -> Result<Schedule> {
        definition.validate()?;
        let tx = self.journal_transaction()?;
        let existing = tx
            .query_row(
                &format!(
                    "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id=?1 AND state!='deleted'"
                ),
                [id],
                schedule_row,
            )
            .optional()?
            .context("Schedule not found or deleted")?;
        let unchanged_past_at = existing.definition.cadence == definition.cadence
            && matches!(
                existing.state,
                ScheduleState::Completed | ScheduleState::Paused
            )
            && matches!(definition.cadence, Cadence::At { timestamp } if timestamp <= now);
        let (next_due, reactivate_completed) = if unchanged_past_at {
            (existing.next_due, false)
        } else {
            (definition.cadence.first(now)?, true)
        };
        let next_state = match existing.state {
            ScheduleState::Completed if reactivate_completed => "active",
            ScheduleState::Active => "active",
            ScheduleState::Paused => "paused",
            ScheduleState::Completed => "completed",
            ScheduleState::Deleted => "deleted",
        };
        ensure!(
            tx.execute(
                "UPDATE schedules
                 SET definition=?2,
                     next_due=?3,
                     state=?4
                 WHERE id=?1 AND state!='deleted'",
                params![id, serde_json::to_string(definition)?, next_due, next_state],
            )? == 1,
            "Schedule not found or deleted"
        );
        let updated = tx.query_row(
            &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id=?1"),
            [id],
            schedule_row,
        )?;
        tx.commit()?;
        Ok(updated)
    }

    fn schedule_enqueue(&mut self, id: &str, now: i64) -> Result<String> {
        let run = uuid::Uuid::new_v4().to_string();
        let tx = self.journal_transaction()?;
        ensure!(
            tx.execute(
                "INSERT INTO schedule_runs(id,schedule_id,occurrence,manual,status)
                 SELECT ?2,id,?3,1,'queued' FROM schedules WHERE id=?1 AND state!='deleted'",
                params![id, run, now],
            )
            .context("This schedule already has pending work")?
                == 1,
            "Schedule not found or deleted"
        );
        tx.commit()?;
        Ok(run)
    }

    fn schedule_claim(
        &mut self,
        _owner: &SchedulerGuard,
        now: i64,
    ) -> Result<Option<(Schedule, Run)>> {
        let tx = self.journal_transaction()?;
        let queued = tx
            .query_row(
                &format!(
                    "SELECT {RUN_COLUMNS} FROM schedule_runs
                     WHERE status='queued' ORDER BY occurrence,id LIMIT 1"
                ),
                [],
                run_row,
            )
            .optional()?;
        let (schedule, run) = if let Some(mut run) = queued {
            tx.execute(
                "UPDATE schedule_runs SET status='running',started_at=?2 WHERE id=?1",
                params![run.id, now],
            )?;
            run.status = RunStatus::Running;
            run.started_at = Some(now);
            let schedule = tx.query_row(
                &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id=?1"),
                [&run.schedule_id],
                schedule_row,
            )?;
            (schedule, run)
        } else {
            let due = tx
                .query_row(
                    &format!(
                        "SELECT {SCHEDULE_COLUMNS} FROM schedules s
                         WHERE state='active' AND next_due<=?1
                           AND NOT EXISTS(SELECT 1 FROM schedule_runs r
                                          WHERE r.schedule_id=s.id AND r.status IN ('queued','running'))
                         ORDER BY next_due,id LIMIT 1"
                    ),
                    [now],
                    schedule_row,
                )
                .optional()?;
            let Some(mut schedule) = due else {
                return Ok(None);
            };
            let id = uuid::Uuid::new_v4().to_string();
            let occurrence = schedule.next_due;
            tx.execute(
                "INSERT INTO schedule_runs(id,schedule_id,occurrence,manual,status,started_at)
                 VALUES (?1,?2,?3,0,'running',?4)",
                params![id, schedule.id, occurrence, now],
            )?;
            let next = schedule.definition.cadence.next_after(occurrence, now)?;
            let (next_due, state, state_str) = match next {
                Some(ts) => (ts, ScheduleState::Active, "active"),
                None => (occurrence, ScheduleState::Completed, "completed"),
            };
            tx.execute(
                "UPDATE schedules SET next_due=?2,state=?3 WHERE id=?1",
                params![schedule.id, next_due, state_str],
            )?;
            schedule.next_due = next_due;
            schedule.state = state;
            let run = Run {
                id,
                schedule_id: schedule.id.clone(),
                occurrence,
                manual: false,
                status: RunStatus::Running,
                session_id: None,
                started_at: Some(now),
                finished_at: None,
                detail: None,
            };
            (schedule, run)
        };
        tx.commit()?;
        Ok(Some((schedule, run)))
    }

    fn schedule_attach_session(&mut self, run: &str, session: &str) -> Result<()> {
        let tx = self.journal_transaction()?;
        ensure!(
            tx.execute(
                "UPDATE schedule_runs SET session_id=?2
                 WHERE id=?1 AND status='running' AND session_id IS NULL",
                params![run, session],
            )? == 1,
            "Run is not awaiting a session"
        );
        tx.commit()?;
        Ok(())
    }

    fn schedule_finish(
        &mut self,
        run: &str,
        status: RunStatus,
        detail: &str,
        now: i64,
    ) -> Result<()> {
        ensure!(
            !matches!(status, RunStatus::Queued | RunStatus::Running),
            "Expected a terminal run status"
        );
        let tx = self.journal_transaction()?;
        let schedule_id: String = tx.query_row(
            "SELECT schedule_id FROM schedule_runs WHERE id=?1 AND status='running'",
            [run],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE schedule_runs SET status=?2,finished_at=?3,detail=?4 WHERE id=?1",
            params![
                run,
                status.as_str(),
                now,
                detail.chars().take(4096).collect::<String>()
            ],
        )?;
        if !matches!(status, RunStatus::Succeeded | RunStatus::Unverified) {
            tx.execute(
                "UPDATE schedules SET state='paused' WHERE id=?1 AND state!='deleted'",
                [&schedule_id],
            )?;
        } else {
            // A slow run never causes a burst of missed ticks on completion.
            let schedule = tx.query_row(
                &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id=?1"),
                [&schedule_id],
                schedule_row,
            )?;
            if schedule.next_due <= now
                && let Some(next) = schedule
                    .definition
                    .cadence
                    .next_after(schedule.next_due, now)?
            {
                tx.execute(
                    "UPDATE schedules SET next_due=?2 WHERE id=?1",
                    params![schedule_id, next],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn schedule_recover(&mut self, _owner: &SchedulerGuard, now: i64) -> Result<usize> {
        let tx = self.journal_transaction()?;
        tx.execute(
            "UPDATE attempts SET status='failed',detail='Scheduled runner interrupted'
             WHERE status='running'
               AND session_id IN (SELECT session_id FROM schedule_runs WHERE status='running')",
            [],
        )?;
        tx.execute(
            "UPDATE schedules SET state='paused'
             WHERE state!='deleted'
               AND id IN (SELECT schedule_id FROM schedule_runs WHERE status='running')",
            [],
        )?;
        let count = tx.execute(
            "UPDATE schedule_runs
             SET status='interrupted',finished_at=?1,
                 detail='Runner stopped before recording completion. Inspect the saved session before running again.'
             WHERE status='running'",
            [now],
        )?;
        tx.commit()?;
        Ok(count)
    }

    fn schedule_run(&self, id: &str) -> Result<Run> {
        self.conn
            .query_row(
                &format!("SELECT {RUN_COLUMNS} FROM schedule_runs WHERE id=?1"),
                [id],
                run_row,
            )
            .context("Scheduled run not found")
    }

    fn schedule_runs(&self, id: &str, limit: usize) -> Result<Vec<Run>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM schedule_runs
             WHERE schedule_id=?1 ORDER BY occurrence DESC,rowid DESC LIMIT ?2"
        ))?;
        Ok(stmt
            .query_map(params![id, limit.min(100)], run_row)?
            .collect::<rusqlite::Result<_>>()?)
    }
}

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS schedules (
 id TEXT PRIMARY KEY, definition TEXT NOT NULL, state TEXT NOT NULL
 CHECK(state IN ('active','paused','completed','deleted')), next_due INTEGER NOT NULL,
 created_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS schedules_due ON schedules(state,next_due);
CREATE TABLE IF NOT EXISTS schedule_runs (
 id TEXT PRIMARY KEY, schedule_id TEXT NOT NULL REFERENCES schedules(id),
 occurrence INTEGER NOT NULL, manual INTEGER NOT NULL, status TEXT NOT NULL
 CHECK(status IN ('queued','running','succeeded','failed','interrupted','blocked','cancelled')),
 session_id TEXT REFERENCES sessions(id), started_at INTEGER, finished_at INTEGER, detail TEXT);
CREATE UNIQUE INDEX IF NOT EXISTS schedule_occurrence ON schedule_runs(schedule_id,occurrence) WHERE manual=0;
CREATE UNIQUE INDEX IF NOT EXISTS schedule_inflight ON schedule_runs(schedule_id) WHERE status IN ('queued','running');
CREATE INDEX IF NOT EXISTS schedule_history ON schedule_runs(schedule_id,occurrence DESC);";

// SQLite cannot alter a CHECK constraint. Rebuild only the run table inside
// the journal migration transaction, retaining every occurrence and index.
pub(super) const OUTCOME_SCHEMA: &str = "
CREATE TABLE schedule_runs_v15 (
 id TEXT PRIMARY KEY, schedule_id TEXT NOT NULL REFERENCES schedules(id),
 occurrence INTEGER NOT NULL, manual INTEGER NOT NULL, status TEXT NOT NULL
 CHECK(status IN ('queued','running','succeeded','unverified','failed','interrupted','blocked','cancelled')),
 session_id TEXT REFERENCES sessions(id), started_at INTEGER, finished_at INTEGER, detail TEXT);
INSERT INTO schedule_runs_v15(id,schedule_id,occurrence,manual,status,session_id,started_at,finished_at,detail)
 SELECT id,schedule_id,occurrence,manual,status,session_id,started_at,finished_at,detail FROM schedule_runs;
DROP TABLE schedule_runs;
ALTER TABLE schedule_runs_v15 RENAME TO schedule_runs;
CREATE UNIQUE INDEX schedule_occurrence ON schedule_runs(schedule_id,occurrence) WHERE manual=0;
CREATE UNIQUE INDEX schedule_inflight ON schedule_runs(schedule_id) WHERE status IN ('queued','running');
CREATE INDEX schedule_history ON schedule_runs(schedule_id,occurrence DESC);";

/// One row per `request_id` a remote client has used to create a schedule.
pub(super) const REQUEST_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS schedule_requests (
 request_id TEXT PRIMARY KEY, schedule_id TEXT NOT NULL REFERENCES schedules(id));";
