//! What a session has spent on model calls: one row per model, added to as
//! each response is billed. The session's subagents are part of it, so a cap
//! on the session also caps what its helpers spend.
use super::Store;
use crate::protocol::Usage;
use anyhow::{Context, Result};
use rusqlite::params;

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS model_costs (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    model TEXT NOT NULL,
    calls INTEGER NOT NULL,
    unpriced_calls INTEGER NOT NULL,
    prompt_tokens INTEGER NOT NULL,
    cached_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    usd REAL NOT NULL,
    PRIMARY KEY(session_id, model));
PRAGMA user_version=19;";

/// The session whose ledger `?1` belongs to: a subagent's own session answers
/// with its parent's.
const LEDGER_SESSION: &str =
    "COALESCE((SELECT parent_id FROM subagent_sessions WHERE session_id=?1), ?1)";

/// What one model has cost a session so far.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCost {
    pub model: String,
    pub calls: u64,
    /// Calls whose price was unknown, which added tokens but no cost.
    pub unpriced_calls: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub usd: f64,
}

impl Store {
    /// Add one response from `model` to the session's ledger. `usd` is its
    /// cost, or `None` when the model has no known price.
    pub fn record_cost(
        &mut self,
        session: &str,
        model: &str,
        usage: &Usage,
        usd: Option<f64>,
    ) -> Result<()> {
        let tokens = |count: Option<u64>| {
            i64::try_from(count.unwrap_or(0)).context("Token count exceeds storage bound")
        };
        self.conn.execute(
            &format!(
                "INSERT INTO model_costs(session_id,model,calls,unpriced_calls,prompt_tokens,
                    cached_tokens,output_tokens,usd)
                 VALUES({LEDGER_SESSION},?2,1,?3,?4,?5,?6,?7)
                 ON CONFLICT(session_id,model) DO UPDATE SET calls=calls+1,
                    unpriced_calls=unpriced_calls+excluded.unpriced_calls,
                    prompt_tokens=prompt_tokens+excluded.prompt_tokens,
                    cached_tokens=cached_tokens+excluded.cached_tokens,
                    output_tokens=output_tokens+excluded.output_tokens,
                    usd=usd+excluded.usd"
            ),
            params![
                session,
                model,
                i64::from(usd.is_none()),
                tokens(usage.effective_prompt_tokens())?,
                tokens(usage.effective_cached_tokens())?,
                tokens(usage.effective_completion_tokens())?,
                usd.unwrap_or(0.0),
            ],
        )?;
        Ok(())
    }

    /// The session's ledger, one entry per model, in model order.
    pub fn session_costs(&self, session: &str) -> Result<Vec<ModelCost>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT model,calls,unpriced_calls,prompt_tokens,cached_tokens,output_tokens,usd
             FROM model_costs WHERE session_id={LEDGER_SESSION} ORDER BY model"
        ))?;
        let rows = statement.query_map([session], |r| {
            Ok(ModelCost {
                model: r.get(0)?,
                calls: r.get(1)?,
                unpriced_calls: r.get(2)?,
                prompt_tokens: r.get(3)?,
                cached_tokens: r.get(4)?,
                output_tokens: r.get(5)?,
                usd: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Everything the session has spent, in USD.
    pub fn session_spend(&self, session: &str) -> Result<f64> {
        Ok(self.conn.query_row(
            &format!(
                "SELECT COALESCE(SUM(usd),0.0) FROM model_costs WHERE session_id={LEDGER_SESSION}"
            ),
            [session],
            |r| r.get(0),
        )?)
    }
}
