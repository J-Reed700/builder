//! Usage over SQLite: the latest server-counted prompt size of a session for
//! each endpoint and model, and the per-model ledger of calls and tokens. The
//! session's subagents are part of its ledger.
use super::Store;
use anyhow::{Context, Result, ensure};
use builder_core::domain::{
    protocol::Usage,
    usage::{ModelUsage, UsageRepository, UsageSample},
};
use rusqlite::{OptionalExtension, params};

pub(super) const SAMPLES_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS usage_samples (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    source TEXT NOT NULL,
    conversation INTEGER NOT NULL,
    overhead INTEGER NOT NULL,
    accepted INTEGER NOT NULL,
    PRIMARY KEY(session_id, source));";

pub(super) const LEDGER_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS model_costs (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    model TEXT NOT NULL,
    calls INTEGER NOT NULL,
    prompt_tokens INTEGER NOT NULL,
    cached_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    PRIMARY KEY(session_id, model));";

/// The session whose ledger `?1` belongs to: a subagent's own session answers
/// with its parent's.
const LEDGER_SESSION: &str =
    "COALESCE((SELECT parent_id FROM subagent_sessions WHERE session_id=?1), ?1)";

fn check_source(source: &str) -> Result<()> {
    ensure!(
        !source.is_empty() && source.len() <= 256,
        "Invalid usage sample source"
    );
    Ok(())
}

impl UsageRepository for Store {
    fn usage_sample(&self, session: &str, source: &str) -> Result<Option<UsageSample>> {
        check_source(source)?;
        let row: Option<(i64, i64, i64)> = self
            .conn
            .query_row(
                "SELECT conversation,overhead,accepted FROM usage_samples
                 WHERE session_id=?1 AND source=?2",
                params![session, source],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        // A negative value is a damaged row, not a failed read: it reads as
        // absent so that the next save replaces it.
        Ok(row.and_then(|(conversation, overhead, accepted)| {
            Some(UsageSample {
                conversation: usize::try_from(conversation).ok()?,
                overhead: usize::try_from(overhead).ok()?,
                accepted: usize::try_from(accepted).ok()?,
            })
        }))
    }

    fn save_usage_sample(
        &mut self,
        session: &str,
        source: &str,
        sample: UsageSample,
    ) -> Result<()> {
        check_source(source)?;
        let field = |v: usize| i64::try_from(v).context("Usage sample exceeds storage bound");
        let tx = self.journal_transaction()?;
        tx.execute(
            "INSERT INTO usage_samples(session_id,source,conversation,overhead,accepted)
             VALUES(?1,?2,?3,?4,?5) ON CONFLICT(session_id,source) DO UPDATE SET
             conversation=excluded.conversation,overhead=excluded.overhead,
             accepted=excluded.accepted",
            params![
                session,
                source,
                field(sample.conversation)?,
                field(sample.overhead)?,
                field(sample.accepted)?
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn record_usage(&mut self, session: &str, model: &str, usage: &Usage) -> Result<()> {
        let tokens = |count: Option<u64>| {
            i64::try_from(count.unwrap_or(0)).context("Token count exceeds storage bound")
        };
        let tx = self.journal_transaction()?;
        tx.execute(
            &format!(
                "INSERT INTO model_costs(session_id,model,calls,prompt_tokens,
                    cached_tokens,output_tokens)
                 VALUES({LEDGER_SESSION},?2,1,?3,?4,?5)
                 ON CONFLICT(session_id,model) DO UPDATE SET calls=calls+1,
                    prompt_tokens=prompt_tokens+excluded.prompt_tokens,
                    cached_tokens=cached_tokens+excluded.cached_tokens,
                    output_tokens=output_tokens+excluded.output_tokens"
            ),
            params![
                session,
                model,
                tokens(usage.effective_prompt_tokens())?,
                tokens(usage.effective_cached_tokens())?,
                tokens(usage.effective_completion_tokens())?,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn session_usage(&self, session: &str) -> Result<Vec<ModelUsage>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT model,calls,prompt_tokens,cached_tokens,output_tokens
             FROM model_costs WHERE session_id={LEDGER_SESSION} ORDER BY model"
        ))?;
        let rows = statement.query_map([session], |r| {
            Ok(ModelUsage {
                model: r.get(0)?,
                calls: r.get(1)?,
                prompt_tokens: r.get(2)?,
                cached_tokens: r.get(3)?,
                output_tokens: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
