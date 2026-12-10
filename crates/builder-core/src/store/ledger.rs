//! What a session has used of each model: one row per model, added to as
//! each response is reported. The session's subagents are part of it.
use super::Store;
use crate::domain::protocol::Usage;
use anyhow::{Context, Result};
use rusqlite::params;

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS model_costs (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    model TEXT NOT NULL,
    calls INTEGER NOT NULL,
    prompt_tokens INTEGER NOT NULL,
    cached_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    PRIMARY KEY(session_id, model));
PRAGMA user_version=19;";

/// The session whose ledger `?1` belongs to: a subagent's own session answers
/// with its parent's.
const LEDGER_SESSION: &str =
    "COALESCE((SELECT parent_id FROM subagent_sessions WHERE session_id=?1), ?1)";

/// What one model has used in a session so far.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelUsage {
    pub model: String,
    pub calls: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

impl Store {
    /// Add one response from `model` to the session's ledger.
    pub fn record_usage(&mut self, session: &str, model: &str, usage: &Usage) -> Result<()> {
        let tokens = |count: Option<u64>| {
            i64::try_from(count.unwrap_or(0)).context("Token count exceeds storage bound")
        };
        self.conn.execute(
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
        Ok(())
    }

    /// The session's ledger, one entry per model, in model order.
    pub fn session_usage(&self, session: &str) -> Result<Vec<ModelUsage>> {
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
