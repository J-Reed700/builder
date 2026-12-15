//! Automated Plan -> Implement <-> Review workflow state machine.
//!
//! Pure, transport-neutral domain logic for `/plan execute --auto`. Drives
//! deterministic handoffs between `MacroPhase::Implement` and
//! `MacroPhase::Review` via the structured `phase_handoff` tool, enforces
//! write-blocking during automated review, bounds rework cycles via
//! `routing.max_review_cycles`, and guards against plain-text early stops with
//! at most one nudge per stage.
use super::routing::{MacroPhase, TransitionReason};
use builder_config::MAX_REVIEW_CYCLES_LIMIT;
use builder_core::domain::protocol::{Message, Role};
use builder_core::domain::routing::WorkflowRecord;
pub use builder_core::domain::routing::WorkflowStage;
use builder_tools::PhaseHandoffOutcome;

/// Refusal returned when a reviewer attempts a file-mutating tool during an
/// automated review stage.
pub const REVIEW_MODE_WRITE_REFUSAL: &str = "BLOCKED (automated review mode): File writes are disabled during the review phase. Inspect files or run verification commands (e.g. git diff, tests), then call phase_handoff with outcome \"approved\" or \"needs_changes\" so the implementer applies any fixes.";

/// Action the agent run loop must take after a valid `phase_handoff` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowDecision {
    /// Switch to the next macro phase and continue running with `handoff_prompt`.
    Transition {
        next_stage: WorkflowStage,
        phase: MacroPhase,
        reason: TransitionReason,
        tool_result: String,
        handoff_prompt: String,
        banner: String,
    },
    /// Stop the automated workflow and return control to the user with a
    /// structured final summary.
    Finish {
        tool_result: String,
        banner: String,
        final_message: String,
    },
}

/// Pure state machine driving `/plan execute --auto`.
#[derive(Debug, Clone)]
pub struct AutomatedPlanWorkflow {
    stage: WorkflowStage,
    max_review_cycles: u8,
    has_reviewer: bool,
    nudged_this_stage: bool,
    finished: bool,
}

impl AutomatedPlanWorkflow {
    pub fn new(max_review_cycles: u8, has_reviewer: bool) -> Self {
        Self {
            stage: WorkflowStage::Implementing { cycle: 1 },
            max_review_cycles: max_review_cycles.clamp(1, MAX_REVIEW_CYCLES_LIMIT),
            has_reviewer,
            nudged_this_stage: false,
            finished: false,
        }
    }

    /// The workflow a resumed or retried turn goes on with, in the stage and
    /// cycle it had reached. The plain-text nudge is offered again, once.
    pub fn resume(record: WorkflowRecord) -> Self {
        let max_review_cycles = record.max_review_cycles.clamp(1, MAX_REVIEW_CYCLES_LIMIT);
        let stage = match record.stage {
            WorkflowStage::Implementing { cycle } => WorkflowStage::Implementing {
                cycle: cycle.clamp(1, max_review_cycles),
            },
            WorkflowStage::Reviewing { cycle } => WorkflowStage::Reviewing {
                cycle: cycle.clamp(1, max_review_cycles),
            },
        };
        Self {
            stage,
            max_review_cycles,
            has_reviewer: record.has_reviewer,
            nudged_this_stage: false,
            finished: false,
        }
    }

    /// What a session keeps of the workflow, or `None` once it has finished.
    /// The workflow as it goes on without a reviewer: implementing, in the
    /// cycle it was in, with no review stage to hand off to.
    pub fn without_reviewer(record: WorkflowRecord) -> WorkflowRecord {
        let cycle = record.stage.cycle();
        WorkflowRecord {
            stage: WorkflowStage::Implementing { cycle },
            has_reviewer: false,
            ..record
        }
    }

    pub fn record(&self) -> Option<WorkflowRecord> {
        (!self.finished).then_some(WorkflowRecord {
            stage: self.stage,
            max_review_cycles: self.max_review_cycles,
            has_reviewer: self.has_reviewer,
        })
    }

    pub fn stage(&self) -> WorkflowStage {
        self.stage
    }

    pub fn max_review_cycles(&self) -> u8 {
        self.max_review_cycles
    }

    pub fn has_reviewer(&self) -> bool {
        self.has_reviewer
    }

    pub fn blocks_writes(&self) -> bool {
        !self.finished && self.stage.blocks_writes()
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Runtime guidance injected into the trailing request block so each stage
    /// knows its role, permissions, and exact `phase_handoff` contract.
    pub fn runtime_guidance(&self) -> Message {
        let text = match self.stage {
            WorkflowStage::Implementing { cycle } if self.has_reviewer => format!(
                "Automated plan execution — IMPLEMENT stage (cycle {cycle}/{}). Implement the plan{} and verify your changes. When implementation is complete and verified, call `phase_handoff` with outcome=\"ready_for_review\" and a concise summary of what changed and how it was verified so the reviewer model can audit it. Call `phase_handoff` with outcome=\"blocked\" only if you genuinely need user input before proceeding.",
                self.max_review_cycles,
                if cycle > 1 {
                    " / address every concrete review finding"
                } else {
                    ""
                }
            ),
            WorkflowStage::Implementing { cycle } => format!(
                "Automated plan execution — IMPLEMENT stage (cycle {cycle}/{}). No reviewer role is configured; implement the plan and verify your changes, then call `phase_handoff` with outcome=\"ready_for_review\" (or \"approved\") and a concise summary to complete, or outcome=\"blocked\" if user input is needed.",
                self.max_review_cycles
            ),
            WorkflowStage::Reviewing { cycle } => format!(
                "Automated plan execution — REVIEW stage (cycle {cycle}/{}). File writes are blocked during review; inspect the diff, read changed files, and run verification commands as needed. When your review is complete, call `phase_handoff` with:\n- outcome=\"approved\" and a concise summary if the implementation is clean and complete, OR\n- outcome=\"needs_changes\" with concrete, actionable findings (file paths, bugs, missing tests) in summary to hand back to the implementer{}, OR\n- outcome=\"blocked\" if user clarification is required.",
                self.max_review_cycles,
                if cycle >= self.max_review_cycles {
                    " (this is the final review cycle; remaining findings will be returned to the user)"
                } else {
                    ""
                }
            ),
        };
        Message::text(Role::System, text)
    }

    /// Validate a `phase_handoff` call before applying it. Returns a clear error
    /// message suitable for a tool result so the model can self-correct.
    pub fn validate_handoff(
        &self,
        outcome: PhaseHandoffOutcome,
        summary: &str,
    ) -> Result<(), String> {
        if self.finished {
            return Err("Automated workflow has already finished.".to_owned());
        }
        if summary.trim().is_empty() {
            return Err("phase_handoff requires a non-empty summary.".to_owned());
        }
        match (self.stage, outcome) {
            (
                WorkflowStage::Implementing { .. },
                PhaseHandoffOutcome::ReadyForReview | PhaseHandoffOutcome::Blocked,
            ) => Ok(()),
            (WorkflowStage::Implementing { .. }, PhaseHandoffOutcome::Approved)
                if !self.has_reviewer =>
            {
                Ok(())
            }
            (WorkflowStage::Implementing { .. }, _) => Err(format!(
                "Invalid phase_handoff outcome {:?} during IMPLEMENT stage. Use \"ready_for_review\" once implementation is verified, or \"blocked\" if user input is needed.",
                outcome.as_str()
            )),
            (
                WorkflowStage::Reviewing { .. },
                PhaseHandoffOutcome::Approved
                | PhaseHandoffOutcome::NeedsChanges
                | PhaseHandoffOutcome::Blocked,
            ) => Ok(()),
            (WorkflowStage::Reviewing { .. }, PhaseHandoffOutcome::ReadyForReview) => Err(
                "Invalid phase_handoff outcome \"ready_for_review\" during REVIEW stage. Use \"approved\", \"needs_changes\", or \"blocked\"."
                    .to_owned(),
            ),
        }
    }

    /// Advance the workflow state machine on a validated `phase_handoff` call.
    pub fn apply_handoff(
        &mut self,
        outcome: PhaseHandoffOutcome,
        summary: String,
    ) -> Result<WorkflowDecision, String> {
        self.validate_handoff(outcome, &summary)?;
        let summary = summary.trim().to_owned();
        self.nudged_this_stage = false;

        match (self.stage, outcome) {
            (WorkflowStage::Implementing { cycle }, PhaseHandoffOutcome::ReadyForReview)
                if self.has_reviewer =>
            {
                let next_stage = WorkflowStage::Reviewing { cycle };
                self.stage = next_stage;
                let banner = format!(
                    "Implementation cycle {cycle}/{} ready — switching to reviewer",
                    self.max_review_cycles
                );
                let handoff_prompt = format!(
                    "[Automated workflow handoff: IMPLEMENT -> REVIEW (cycle {cycle}/{})]\n\nImplementer summary:\n{summary}\n\nInspect the changes (e.g. git diff, changed files, relevant tests). File writes are blocked during review. Call `phase_handoff` with outcome=\"approved\" if everything is solid, or outcome=\"needs_changes\" with concrete actionable findings in `summary`.",
                    self.max_review_cycles
                );
                Ok(WorkflowDecision::Transition {
                    next_stage,
                    phase: MacroPhase::Review,
                    reason: TransitionReason::AutoReviewStarted,
                    tool_result: format!(
                        "Handoff accepted: entering REVIEW stage (cycle {cycle}/{}).",
                        self.max_review_cycles
                    ),
                    handoff_prompt,
                    banner,
                })
            }
            (
                WorkflowStage::Implementing { cycle },
                PhaseHandoffOutcome::ReadyForReview | PhaseHandoffOutcome::Approved,
            ) => {
                self.finished = true;
                let banner = format!("Automated plan execution complete (cycle {cycle})");
                Ok(WorkflowDecision::Finish {
                    tool_result: "Handoff accepted: automated plan execution complete.".to_owned(),
                    banner,
                    final_message: format!("Automated plan execution complete.\n\n{summary}"),
                })
            }
            (WorkflowStage::Reviewing { cycle }, PhaseHandoffOutcome::Approved) => {
                self.finished = true;
                let banner = format!(
                    "Review approved (cycle {cycle}/{}) — workflow complete",
                    self.max_review_cycles
                );
                Ok(WorkflowDecision::Finish {
                    tool_result: format!(
                        "Handoff accepted: review approved on cycle {cycle}/{}.",
                        self.max_review_cycles
                    ),
                    banner,
                    final_message: format!(
                        "Automated plan execution approved by reviewer (cycle {cycle}/{}).\n\n{summary}",
                        self.max_review_cycles
                    ),
                })
            }
            (WorkflowStage::Reviewing { cycle }, PhaseHandoffOutcome::NeedsChanges)
                if cycle < self.max_review_cycles =>
            {
                let next_cycle = cycle + 1;
                let next_stage = WorkflowStage::Implementing { cycle: next_cycle };
                self.stage = next_stage;
                let banner = format!(
                    "Review cycle {cycle}/{} requested changes — returning to implementer (cycle {next_cycle}/{})",
                    self.max_review_cycles, self.max_review_cycles
                );
                let handoff_prompt = format!(
                    "[Automated workflow handoff: REVIEW -> IMPLEMENT (cycle {next_cycle}/{})]\n\nReviewer requested changes:\n{summary}\n\nAddress each finding, verify your fixes, and call `phase_handoff` with outcome=\"ready_for_review\" when ready for the next review pass.",
                    self.max_review_cycles
                );
                Ok(WorkflowDecision::Transition {
                    next_stage,
                    phase: MacroPhase::Implement,
                    reason: TransitionReason::ReviewReworkRequested,
                    tool_result: format!(
                        "Handoff accepted: returning to IMPLEMENT stage (cycle {next_cycle}/{}).",
                        self.max_review_cycles
                    ),
                    handoff_prompt,
                    banner,
                })
            }
            (WorkflowStage::Reviewing { cycle }, PhaseHandoffOutcome::NeedsChanges) => {
                self.finished = true;
                let banner = format!(
                    "Reached max review cycles ({cycle}/{}) with remaining findings — handing back to user",
                    self.max_review_cycles
                );
                Ok(WorkflowDecision::Finish {
                    tool_result: format!(
                        "Handoff accepted: reached max review cycles ({cycle}/{}); returning remaining findings to user.",
                        self.max_review_cycles
                    ),
                    banner,
                    final_message: format!(
                        "Automated plan execution stopped after {cycle}/{} review cycles with remaining findings:\n\n{summary}",
                        self.max_review_cycles
                    ),
                })
            }
            (stage, PhaseHandoffOutcome::Blocked) => {
                self.finished = true;
                let banner = format!(
                    "Automated workflow paused ({} cycle {}/{}) — user input needed",
                    stage.label(),
                    stage.cycle(),
                    self.max_review_cycles
                );
                Ok(WorkflowDecision::Finish {
                    tool_result: "Handoff accepted: workflow paused for user input.".to_owned(),
                    banner,
                    final_message: format!(
                        "Automated plan execution paused during {} (cycle {}/{}) — needs your input:\n\n{summary}",
                        stage.label(),
                        stage.cycle(),
                        self.max_review_cycles
                    ),
                })
            }
            (WorkflowStage::Reviewing { .. }, PhaseHandoffOutcome::ReadyForReview)
            | (WorkflowStage::Implementing { .. }, PhaseHandoffOutcome::NeedsChanges) => {
                unreachable!("validated above")
            }
        }
    }

    /// If the model ended a turn with plain text without calling
    /// `phase_handoff`, return at most one concise nudge per stage so it can
    /// formally signal handoff or `blocked`. Returns `None` if already nudged
    /// in this stage (handing control back cleanly to the user).
    pub fn take_plain_text_nudge(&mut self) -> Option<String> {
        if self.finished || self.nudged_this_stage {
            return None;
        }
        self.nudged_this_stage = true;
        let prompt = match self.stage {
            WorkflowStage::Implementing { cycle } => format!(
                "[Automated workflow reminder — IMPLEMENT cycle {cycle}/{}] Call `phase_handoff` with outcome=\"ready_for_review\" and a concise summary if implementation is complete and verified, or outcome=\"blocked\" if you need user input. Otherwise continue working.",
                self.max_review_cycles
            ),
            WorkflowStage::Reviewing { cycle } => format!(
                "[Automated workflow reminder — REVIEW cycle {cycle}/{}] Call `phase_handoff` with outcome=\"approved\" if the changes are clean, outcome=\"needs_changes\" with concrete findings in summary to trigger rework, or outcome=\"blocked\" if you need user input.",
                self.max_review_cycles
            ),
        };
        Some(prompt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implement_review_rework_approved_cycle_transitions_cleanly() {
        let mut wf = AutomatedPlanWorkflow::new(3, true);
        assert_eq!(wf.stage(), WorkflowStage::Implementing { cycle: 1 });
        assert!(!wf.blocks_writes());

        // Invalid outcome during IMPLEMENT is rejected without changing stage.
        assert!(
            wf.apply_handoff(PhaseHandoffOutcome::NeedsChanges, "bad".into())
                .is_err()
        );
        assert_eq!(wf.stage(), WorkflowStage::Implementing { cycle: 1 });

        // Implement -> Review cycle 1.
        match wf
            .apply_handoff(
                PhaseHandoffOutcome::ReadyForReview,
                "Implemented feature X".into(),
            )
            .unwrap()
        {
            WorkflowDecision::Transition {
                next_stage,
                phase,
                reason,
                handoff_prompt,
                ..
            } => {
                assert_eq!(next_stage, WorkflowStage::Reviewing { cycle: 1 });
                assert_eq!(phase, MacroPhase::Review);
                assert_eq!(reason, TransitionReason::AutoReviewStarted);
                assert!(handoff_prompt.contains("Implemented feature X"));
            }
            other => panic!("expected transition, got {other:?}"),
        }
        assert!(wf.blocks_writes());

        // Invalid outcome during REVIEW is rejected.
        assert!(
            wf.apply_handoff(PhaseHandoffOutcome::ReadyForReview, "oops".into())
                .is_err()
        );

        // Review cycle 1 -> NeedsChanges -> Implement cycle 2.
        match wf
            .apply_handoff(
                PhaseHandoffOutcome::NeedsChanges,
                "Fix edge case in foo.rs".into(),
            )
            .unwrap()
        {
            WorkflowDecision::Transition {
                next_stage,
                phase,
                reason,
                handoff_prompt,
                ..
            } => {
                assert_eq!(next_stage, WorkflowStage::Implementing { cycle: 2 });
                assert_eq!(phase, MacroPhase::Implement);
                assert_eq!(reason, TransitionReason::ReviewReworkRequested);
                assert!(handoff_prompt.contains("Fix edge case in foo.rs"));
            }
            other => panic!("expected rework transition, got {other:?}"),
        }
        assert!(!wf.blocks_writes());

        // Implement cycle 2 -> Review cycle 2 -> Approved -> Finish.
        wf.apply_handoff(PhaseHandoffOutcome::ReadyForReview, "Fixed foo.rs".into())
            .unwrap();
        match wf
            .apply_handoff(PhaseHandoffOutcome::Approved, "All checks pass".into())
            .unwrap()
        {
            WorkflowDecision::Finish { final_message, .. } => {
                assert!(final_message.contains("approved by reviewer (cycle 2/3)"));
                assert!(final_message.contains("All checks pass"));
            }
            other => panic!("expected finish, got {other:?}"),
        }
        assert!(wf.is_finished());
        assert!(!wf.blocks_writes());
    }

    #[test]
    fn max_review_cycles_stops_cleanly_instead_of_looping_forever() {
        let mut wf = AutomatedPlanWorkflow::new(2, true);
        wf.apply_handoff(PhaseHandoffOutcome::ReadyForReview, "v1".into())
            .unwrap();
        wf.apply_handoff(PhaseHandoffOutcome::NeedsChanges, "fix 1".into())
            .unwrap();
        wf.apply_handoff(PhaseHandoffOutcome::ReadyForReview, "v2".into())
            .unwrap();
        match wf
            .apply_handoff(
                PhaseHandoffOutcome::NeedsChanges,
                "still missing test".into(),
            )
            .unwrap()
        {
            WorkflowDecision::Finish { final_message, .. } => {
                assert!(final_message.contains("2/2 review cycles"));
                assert!(final_message.contains("still missing test"));
            }
            other => panic!("expected finish at cycle cap, got {other:?}"),
        }
        assert!(wf.is_finished());
    }

    #[test]
    fn plain_text_nudge_fires_at_most_once_per_stage_and_resets_on_handoff() {
        let mut wf = AutomatedPlanWorkflow::new(3, true);
        assert!(wf.take_plain_text_nudge().is_some());
        assert!(wf.take_plain_text_nudge().is_none());

        wf.apply_handoff(PhaseHandoffOutcome::ReadyForReview, "done".into())
            .unwrap();
        assert!(wf.take_plain_text_nudge().is_some());
        assert!(wf.take_plain_text_nudge().is_none());
    }

    #[test]
    fn no_reviewer_and_blocked_outcomes_finish_cleanly() {
        let mut no_rev = AutomatedPlanWorkflow::new(3, false);
        match no_rev
            .apply_handoff(PhaseHandoffOutcome::ReadyForReview, "built it".into())
            .unwrap()
        {
            WorkflowDecision::Finish { final_message, .. } => {
                assert!(final_message.contains("built it"));
            }
            other => panic!("expected finish without reviewer, got {other:?}"),
        }

        let mut blocked = AutomatedPlanWorkflow::new(3, true);
        match blocked
            .apply_handoff(PhaseHandoffOutcome::Blocked, "need API key".into())
            .unwrap()
        {
            WorkflowDecision::Finish { final_message, .. } => {
                assert!(final_message.contains("need API key"));
            }
            other => panic!("expected blocked finish, got {other:?}"),
        }
    }
}
