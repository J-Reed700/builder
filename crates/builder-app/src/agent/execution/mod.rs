//! Durable tool-batch recovery, admission, dispatch, deduplication, and commit.

mod admission;
mod commit;
mod dedup;
mod dispatch;
mod recovery;
mod subagent_dispatch;

#[cfg(test)]
mod tests;

use super::{
    AutomatedPlanWorkflow, SubagentManager,
    guard::{ToolGuardViolation, blocked_outcome_name},
};
use anyhow::Result;
use builder_core::domain::{execution::ToolOutcome, protocol::ToolCall};
use builder_tools::Action;
use std::sync::Arc;

/// Validated `phase_handoff` call captured during tool execution so `run_loop`
/// can advance the automated workflow cleanly after committing tool results.
#[derive(Debug, Clone)]
pub(super) struct WorkflowHandoffSignal {
    pub outcome: builder_tools::PhaseHandoffOutcome,
    pub summary: String,
}

/// Per-round execution policy passed to [`super::Agent::recover_tools`].
#[derive(Clone, Copy, Default)]
pub(super) struct ToolRunPolicy<'a> {
    pub plan_mode: bool,
    /// A file change now would start implementation on another model
    /// ([`super::MacroPhaseRouter::implementation_moves`]): it is handed to
    /// that model instead of run, and told so with this refusal
    /// ([`super::IMPLEMENTATION_HANDOFF_REFUSAL`]).
    pub implementation_handoff: Option<&'static str>,
    pub subagents: Option<&'a Arc<SubagentManager>>,
    pub workflow: Option<&'a AutomatedPlanWorkflow>,
}

/// What a write is told while a `/review` runs.
const CODE_REVIEW_WRITE_REFUSAL: &str = "BLOCKED (code review): a /review reads and judges the change and never edits files. Report what should change as a finding in review_report.";

/// Whether `action` changes the workspace's files: an edit or write, a
/// research candidate applied, or a subagent's patch applied here. What
/// starts implementation, as opposed to a memory or research record.
fn changes_files(action: &Action) -> bool {
    action.is_file_mutation()
        || matches!(
            action,
            Action::Research {
                request: builder_core::domain::research::Request::CandidateApply { .. }
            } | Action::Subagent {
                apply_patch: true,
                ..
            }
        )
}

/// What this round refuses before any hook runs, besides the user's
/// `[permissions]` denies ([`super::Agent::admission`]).
#[derive(Clone, Copy, Default)]
struct Blocks {
    /// `/plan`: every write and execution.
    plan_mode: bool,
    /// The refusal a write meets, if writes are blocked: during a `/review`
    /// or an automated workflow's review.
    write: Option<&'static str>,
    /// The refusal of a file change that goes to the implementer instead
    /// ([`ToolRunPolicy::implementation_handoff`]).
    handoff: Option<&'static str>,
}

impl ToolRunPolicy<'_> {
    /// What this round refuses; `code_review` is whether a `/review` runs.
    fn blocks(&self, code_review: bool) -> Blocks {
        let write = if code_review {
            Some(CODE_REVIEW_WRITE_REFUSAL)
        } else if self
            .workflow
            .is_some_and(AutomatedPlanWorkflow::blocks_writes)
        {
            Some(super::REVIEW_MODE_WRITE_REFUSAL)
        } else {
            None
        };
        Blocks {
            plan_mode: self.plan_mode,
            write,
            handoff: self.implementation_handoff,
        }
    }
}

/// A tool call put to the approve callback.
///
/// It dereferences to the [`Action`]. `ask_reason` carries the decision the
/// agent already made when it admitted the call: a `[permissions]` ask applies
/// (the reason names the rule, or what could not be seen through), so the user
/// is asked whatever grants or the approval mode say. The callback reads it
/// instead of judging the rules again, and shows the reason.
pub struct Approval<'a> {
    pub action: &'a Action,
    pub ask_reason: Option<&'a str>,
    /// The change `action` would make to a file, for a diff.
    pub change: Option<builder_tools::FileChange>,
    /// What the user said while refusing, for the model.
    feedback: std::cell::OnceCell<String>,
    /// Optional partial action (e.g. hunk-level diff subset) approved by the UI.
    approved_action: std::cell::OnceCell<Action>,
}

impl<'a> Approval<'a> {
    pub fn new(action: &'a Action, ask_reason: Option<&'a str>) -> Self {
        Self {
            action,
            ask_reason,
            change: None,
            feedback: std::cell::OnceCell::new(),
            approved_action: std::cell::OnceCell::new(),
        }
    }

    /// Say what the call would change in `workspace`.
    pub fn in_workspace(mut self, workspace: &builder_tools::Workspace) -> Self {
        self.change = builder_tools::FileChange::before(self.action, workspace);
        self
    }

    /// The line each edit of the call starts at, where that is known.
    pub fn lines(&self) -> &[Option<usize>] {
        self.change.as_ref().map_or(&[], |change| &change.lines)
    }

    /// Pass on why the user is about to refuse, in their words.
    pub fn explain_refusal(&self, feedback: String) {
        let _ = self.feedback.set(feedback);
    }

    /// Override the approved [`Action`] with a user-selected subset (for
    /// example, partial diff hunks) before execution.
    pub fn override_action(&self, partial: Action) {
        let _ = self.approved_action.set(partial);
    }

    /// Consume the partial [`Action`] override if one was recorded.
    pub fn take_approved_action(&self) -> Option<Action> {
        self.approved_action.get().cloned()
    }
}

impl std::ops::Deref for Approval<'_> {
    type Target = Action;

    fn deref(&self) -> &Action {
        self.action
    }
}

/// Why a claimed call was refused before execution and what durable outcome it
/// commits (`ToolOutcome::Denied` for `[permissions]` deny rules vs
/// `ToolOutcome::Failed` for guard/hook/mode refusals).
struct Refusal {
    message: String,
    outcome: ToolOutcome,
}

impl Refusal {
    fn failed(message: String) -> Self {
        Self {
            message,
            outcome: ToolOutcome::Failed,
        }
    }

    fn denied(message: String) -> Self {
        Self {
            message,
            outcome: ToolOutcome::Denied,
        }
    }
}

/// A claimed call awaiting execution.
struct Admitted<'a> {
    call: &'a ToolCall,
    action: Result<Action>,
    detail: String,
    /// Why the guards answer this call instead of running it.
    refusal: Option<Refusal>,
    /// Why a `[permissions]` ask applies: the user answers before it runs.
    asked: Option<String>,
    /// Optional `additionalContext` injected by an allowing `PreToolUse` hook.
    pre_context: Option<String>,
    /// What the `PostToolUse` hooks said about the result, for the model.
    feedback: Option<String>,
}

/// The result recorded for a call the guards will not run. The run goes on:
/// the model reads this and chooses something else.
fn refusal(violation: &ToolGuardViolation<'_>) -> String {
    match violation {
        ToolGuardViolation::Blocked {
            call,
            outcome: ToolOutcome::Denied,
        } => format!(
            "NOT RUN: the user denied this exact {} request earlier, and it stays denied until their next message. Choose a different action or ask the user.",
            call.function.name
        ),
        ToolGuardViolation::Blocked { call, outcome } => format!(
            "NOT RUN: an identical {} request already ran and its outcome is {} (it timed out or was interrupted after starting). Check what it changed before relying on it. The identical request stays blocked until the user's next message; a different or corrected request runs normally.",
            call.function.name,
            blocked_outcome_name(*outcome)
        ),
        ToolGuardViolation::Repeated { call, prior_count } => format!(
            "NOT RUN: this identical {} request already ran {prior_count} times since the latest user message or file change, so its result would not change. Use the recorded result, change something first, or answer the user.",
            call.function.name
        ),
    }
}
