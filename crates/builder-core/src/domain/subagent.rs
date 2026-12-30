//! Subagent records, lifecycle states, and the repository port that persists
//! them alongside their child sessions.
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Lifecycle state of a subagent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    WaitingForSlot,
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Stopped,
}

impl SubagentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WaitingForSlot => "waiting_for_slot",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "waiting_for_slot" => Self::WaitingForSlot,
            "running" => Self::Running,
            "waiting_approval" => Self::WaitingApproval,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "stopped" => Self::Stopped,
            _ => Self::Completed,
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(
            self,
            Self::WaitingForSlot | Self::Running | Self::WaitingApproval
        )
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
    #[serde(rename = "readonly", alias = "read_only")]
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
    /// The whole report handed to the parent, kept so a report the parent has
    /// not received yet survives a restart. `None` keeps the one saved and
    /// its delivery as they were.
    pub report: Option<SavedReport<'a>>,
}

/// A finished subagent's report as [`SubagentFinishMeta`] saves it.
#[derive(Debug, Clone, Copy)]
pub struct SavedReport<'a> {
    pub text: &'a str,
    /// The parent has it already: the foreground call waiting for it
    /// returned it. Otherwise it is saved undelivered, in the same write,
    /// until the parent's journal has it
    /// ([`SubagentRepository::set_subagents_delivered`]): a crash between the
    /// two delivers it again rather than losing it.
    pub delivered: bool,
}

/// What a subagent said when it finished, kept until the parent receives it.
#[derive(Debug, Clone)]
pub struct UndeliveredReport {
    pub record: SubagentRecord,
    pub report: String,
}

/// The report saved for a subagent that a restart cut short.
pub const INTERRUPTED_REPORT: &str = "ERROR: Buildog stopped before this subagent finished, so it did not report. Start it again if its work is still needed.";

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
    /// Record whether the parent has received these subagents' reports. A
    /// report queued for later delivery is marked undelivered, and delivered
    /// once it is in the parent's journal.
    fn set_subagents_delivered(&mut self, session_ids: &[String], delivered: bool) -> Result<()>;
    /// Mark `parent`'s subagents still recorded as running or waiting as
    /// failed when no process runs them any more: not one in `live` (this
    /// process's), and not one whose own session another process holds
    /// (a subagent's worker holds its session for as long as it runs). Their
    /// reports become [`INTERRUPTED_REPORT`], undelivered for a background
    /// subagent; a foreground one's interruption is the parent's interrupted
    /// call, which the parent's journal already shows. Returns how many were
    /// marked.
    fn interrupt_subagents(&mut self, parent: &str, live: &[String]) -> Result<usize>;
    /// `parent`'s finished subagents whose reports the parent has not
    /// received, oldest first.
    fn undelivered_reports(&self, parent: &str) -> Result<Vec<UndeliveredReport>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_and_classifies_activity() {
        for status in [
            SubagentStatus::WaitingForSlot,
            SubagentStatus::Running,
            SubagentStatus::WaitingApproval,
            SubagentStatus::Completed,
            SubagentStatus::Failed,
            SubagentStatus::Stopped,
        ] {
            assert_eq!(SubagentStatus::parse(status.as_str()), status);
        }
        assert!(SubagentStatus::WaitingForSlot.is_active());
        assert!(!SubagentStatus::WaitingForSlot.is_terminal());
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
        assert_eq!(
            serde_json::to_string(&SubagentIsolation::ReadOnly).unwrap(),
            format!("\"{}\"", SubagentIsolation::ReadOnly.as_str())
        );
        assert_eq!(
            serde_json::from_str::<SubagentIsolation>("\"readonly\"").unwrap(),
            SubagentIsolation::ReadOnly
        );
        assert_eq!(
            serde_json::from_str::<SubagentIsolation>("\"read_only\"").unwrap(),
            SubagentIsolation::ReadOnly
        );
        assert_eq!(
            serde_json::to_string(&SubagentIsolation::Worktree).unwrap(),
            "\"worktree\""
        );
    }
}
