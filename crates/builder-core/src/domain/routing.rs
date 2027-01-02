//! Where a conversation stands in its role routing: the phase it is in, `/plan`
//! mode, an escalation to the reviewer, and the stage of an automated
//! `/plan execute --auto` workflow. These belong to the conversation, not to
//! the process running it, so a session keeps them in its record and a resumed
//! session goes on where it was instead of starting over in planning.
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// High-level execution phase for swap-minimizing multi-model routing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacroPhase {
    Plan,
    #[default]
    Implement,
    Review,
}

impl MacroPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Implement => "implement",
            Self::Review => "review",
        }
    }
}

impl std::fmt::Display for MacroPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Current stage of an automated plan-execution workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStage {
    Implementing { cycle: u8 },
    Reviewing { cycle: u8 },
}

impl WorkflowStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Implementing { .. } => "implement",
            Self::Reviewing { .. } => "review",
        }
    }

    pub fn cycle(self) -> u8 {
        match self {
            Self::Implementing { cycle } | Self::Reviewing { cycle } => cycle,
        }
    }

    pub fn macro_phase(self) -> MacroPhase {
        match self {
            Self::Implementing { .. } => MacroPhase::Implement,
            Self::Reviewing { .. } => MacroPhase::Review,
        }
    }

    /// Automated review allows reads and verification commands (`git diff`,
    /// tests) while blocking file writes so findings flow cleanly back to the
    /// implementer.
    pub fn blocks_writes(self) -> bool {
        matches!(self, Self::Reviewing { .. })
    }
}

/// An automated `/plan execute --auto` workflow in progress: what a resumed
/// or retried turn needs to go on in the same stage and cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRecord {
    pub stage: WorkflowStage,
    pub max_review_cycles: u8,
    pub has_reviewer: bool,
}

/// What a session's router decided that outlives the process: the phase and
/// the user's modes. Which model or profile each phase runs is not kept: it is
/// resolved again from the session's routing when the phase is next entered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingRecord {
    /// The profile whose roles route the session. A routed move to another
    /// endpoint (to the reviewer, say) makes that profile the session's, but
    /// the roles stay the profile's it came from, so a resumed session routes
    /// with them again. `None` in a record saved before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    pub phase: MacroPhase,
    /// `/plan` is on: writes and shell execution are refused.
    pub plan_mode: bool,
    /// On the reviewer, by `/escalate` or a stall.
    pub escalated: bool,
    /// The user asked for a review with `/escalate`.
    pub reviewing: bool,
    /// The profile `/escalate <profile>` named for that review, which a
    /// resumed session goes back to. `None` for a review on the configured
    /// reviewer, and in a record saved before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_profile: Option<String>,
    /// The phase was set while no run was there to take up its role's model:
    /// the next run does, even in a session that chose a model of its own,
    /// since the phase was asked for over it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub role_pending: bool,
    /// The journal length at which a stall escalation handed the conversation
    /// to the reviewer; the stall count starts from there.
    pub stall_handoff: usize,
    pub workflow: Option<WorkflowRecord>,
    /// The profiles and models that kept failing, which the session has left
    /// for a fallback and does not return to until the user picks a profile.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<(String, String)>,
    /// The model the user chose on the home profile, while the session is on
    /// another: what it returns to. `None` when that is the configured one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_model: Option<String>,
    /// The model the user had chosen when a later phase took its own role's
    /// model instead (`/model`, then `/plan on`). A resumed session whose
    /// choice is still this one takes the role again, not the choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_model: Option<String>,
}

/// Where a session's [`RoutingRecord`] is kept.
pub trait RoutingRepository {
    /// Save where the session stands, replacing what was saved before.
    fn save_routing(&mut self, session: &str, record: &RoutingRecord) -> Result<()>;
    /// What was last saved, or `None` for a session that never routed (or
    /// whose record no longer parses, which is treated as never saved).
    fn routing(&self, session: &str) -> Result<Option<RoutingRecord>>;
    /// Forget what was saved: the session starts its routing over, as on a
    /// profile it was never routed on.
    fn forget_routing(&mut self, session: &str) -> Result<()>;
}
