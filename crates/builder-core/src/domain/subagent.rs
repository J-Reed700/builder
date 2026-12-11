//! Subagent records, lifecycle states, and the repository port that persists
//! them alongside their child sessions.
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Lifecycle state of a subagent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Stopped,
}

impl SubagentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "running" => Self::Running,
            "waiting_approval" => Self::WaitingApproval,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "stopped" => Self::Stopped,
            _ => Self::Completed,
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::WaitingApproval)
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// Whether a subagent is blocking the parent's current turn or running
/// independently in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentMode {
    Foreground,
    Background,
}

impl SubagentMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Foreground => "foreground",
            Self::Background => "background",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "background" => Self::Background,
            _ => Self::Foreground,
        }
    }
}

/// Workspace isolation mode of a subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentIsolation {
    ReadOnly,
    Worktree,
}

impl SubagentIsolation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "readonly",
            Self::Worktree => "worktree",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "worktree" => Self::Worktree,
            _ => Self::ReadOnly,
        }
    }
}

/// Durable metadata for one subagent child session, persisted for `/tasks`,
/// transcript inspection, and cross-restart visibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRecord {
    pub session_id: String,
    pub parent_id: String,
    pub call_id: String,
    pub description: String,
    pub model: String,
    pub isolation: SubagentIsolation,
    pub mode: SubagentMode,
    pub status: SubagentStatus,
    pub actions: usize,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub total_tokens: u64,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub elapsed_ms: u64,
    pub summary: Option<String>,
    pub error: Option<String>,
}

/// Initial metadata recorded when a subagent starts running.
#[derive(Debug, Clone, Copy)]
pub struct SubagentStartMeta<'a> {
    pub description: &'a str,
    pub model: &'a str,
    pub isolation: SubagentIsolation,
    pub mode: SubagentMode,
    pub context_window: Option<usize>,
}

/// Terminal metadata recorded when a subagent completes, fails, or is stopped.
#[derive(Debug, Clone, Copy)]
pub struct SubagentFinishMeta<'a> {
    pub status: SubagentStatus,
    pub actions: usize,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    pub summary: Option<&'a str>,
    pub error: Option<&'a str>,
}

/// Durable subagent task ledger: listing and updating a parent session's child
/// subagents.
pub trait SubagentRepository {
    /// All subagent records belonging to `parent`, newest first.
    fn list_subagents(&self, parent: &str) -> Result<Vec<SubagentRecord>>;
    /// One subagent record by its child `session_id`.
    fn subagent(&self, session_id: &str) -> Result<Option<SubagentRecord>>;
    /// Persist initial metadata for a newly started subagent.
    fn record_subagent_start(
        &mut self,
        session_id: &str,
        meta: &SubagentStartMeta<'_>,
    ) -> Result<()>;
    /// Update a running subagent's mode (e.g. when promoted to background via Ctrl+B).
    fn update_subagent_mode(&mut self, session_id: &str, mode: SubagentMode) -> Result<()>;
    /// Persist terminal status, counts, and summary/error for a finished subagent.
    fn finish_subagent(&mut self, session_id: &str, meta: &SubagentFinishMeta<'_>) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_and_classifies_activity() {
        for status in [
            SubagentStatus::Running,
            SubagentStatus::WaitingApproval,
            SubagentStatus::Completed,
            SubagentStatus::Failed,
            SubagentStatus::Stopped,
        ] {
            assert_eq!(SubagentStatus::parse(status.as_str()), status);
        }
        assert!(SubagentStatus::Running.is_active());
        assert!(SubagentStatus::WaitingApproval.is_active());
        assert!(SubagentStatus::Completed.is_terminal());
        assert!(SubagentStatus::Failed.is_terminal());
        assert!(SubagentStatus::Stopped.is_terminal());
        assert_eq!(SubagentStatus::parse("unknown"), SubagentStatus::Completed);
    }

    #[test]
    fn mode_and_isolation_round_trip() {
        assert_eq!(SubagentMode::parse("background"), SubagentMode::Background);
        assert_eq!(SubagentMode::parse("foreground"), SubagentMode::Foreground);
        assert_eq!(SubagentMode::parse("other"), SubagentMode::Foreground);
        assert_eq!(
            SubagentIsolation::parse("worktree"),
            SubagentIsolation::Worktree
        );
        assert_eq!(
            SubagentIsolation::parse("readonly"),
            SubagentIsolation::ReadOnly
        );
        assert_eq!(
            SubagentIsolation::parse("other"),
            SubagentIsolation::ReadOnly
        );
    }
}
