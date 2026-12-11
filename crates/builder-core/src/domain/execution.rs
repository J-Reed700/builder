//! Durable execution facts. Legacy records never infer outcomes from prose.
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy)]
pub enum AttemptOutcome {
    Complete,
    Failed,
}
impl AttemptOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Failed => "failed",
        }
    }
}

/// Durable execution facts; legacy records have no inferred outcome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    #[default]
    Unknown,
    Succeeded,
    Changed,
    Failed,
    Denied,
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRunState {
    Unclaimed,
    Started,
    Finished,
}

/// Model attempts and tool runs: each request to the model and how it ended,
/// and each tool call's claim, result and outcome, so that no call is ever
/// executed twice, even across a crash.
pub trait ExecutionRepository {
    /// Call IDs stay reserved even when their turn has been rewound.
    fn used_call_ids(&self, id: &str) -> Result<HashSet<String>>;
    /// IDs with more than one durable tool-call occurrence, including calls in
    /// rewound turns. A resumed batch must never borrow another call's result.
    fn reused_call_ids(&self, id: &str) -> Result<HashSet<String>>;
    /// Mark a dropped model future in the audit without changing retry context.
    fn interrupt_attempts(&mut self, id: &str) -> Result<()>;
    /// Record that a model request started and return its attempt ID.
    fn begin_attempt(&mut self, id: &str) -> Result<i64>;
    /// Record how the attempt `attempt` ended.
    fn finish_attempt(&mut self, attempt: i64, status: AttemptOutcome, detail: &str) -> Result<()>;
    /// Claim before executing. An existing claim is never executed automatically.
    fn claim_tool(&mut self, session: &str, call: &str) -> Result<bool>;
    /// Claim a call the executor guarantees has no side effects. If it is
    /// interrupted, it closes as a retryable failure rather than uncertain.
    fn claim_side_effect_free_tool(&mut self, session: &str, call: &str) -> Result<bool>;
    /// Close a side-effect-free claim that never recorded a result. Returns
    /// false, changing nothing, for any other claim state.
    fn close_interrupted_side_effect_free_tool(
        &mut self,
        session: &str,
        call: &str,
    ) -> Result<bool>;
    /// Whether the call has been claimed, and whether it finished.
    fn tool_run_state(&self, session: &str, call: &str) -> Result<ToolRunState>;
    /// The saved result of the call, if it has one.
    fn tool_result(&self, session: &str, call: &str) -> Result<Option<String>>;
    /// Restore a result omitted by a malformed legacy context projection.
    /// This never claims or executes the tool. A finished run missing its
    /// atomic result is conservatively repaired as uncertain.
    fn restore_finished_tool_message(&mut self, session: &str, call: &str) -> Result<bool>;
    /// Result and conversation message become durable in the same transaction.
    fn complete_tool(&mut self, session: &str, call: &str, result: &str) -> Result<()>;
    /// [`Self::complete_tool`] with the typed outcome of the call.
    fn complete_tool_with_outcome(
        &mut self,
        session: &str,
        call: &str,
        result: &str,
        outcome: ToolOutcome,
    ) -> Result<()>;
    /// The typed outcome of every call that recorded one, by call ID.
    fn tool_outcomes(&self, session: &str) -> Result<HashMap<String, ToolOutcome>>;
}
