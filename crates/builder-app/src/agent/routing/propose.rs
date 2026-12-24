//! The router's decisions. Each is pure: it returns a [`RouteProposal`] and
//! changes nothing until the caller commits it.

use super::{
    MacroPhase, MacroPhaseRouter, ResolvedTarget, RoundSignal, RouteProposal, RouteTransition,
    Standing, TransitionReason,
};
use anyhow::{Result, bail, ensure};
use builder_config::{RoleRouting, RoleTarget};
use builder_core::domain::research::Phase;

impl MacroPhaseRouter {
    /// Toggle interactive `/plan` mode.
    ///
    /// - Entering `/plan on` moves into [`MacroPhase::Plan`] (and switches to
    ///   `routing.planner` if configured).
    /// - Exiting `/plan off` (or `/plan execute`) transitions directly to
    ///   [`MacroPhase::Implement`] (single swap to `routing.implementer`).
    pub fn propose_plan_mode(&self, enabled: bool) -> Result<RouteProposal> {
        let standing = self.standing;
        if enabled {
            let next = Standing {
                phase: MacroPhase::Plan,
                plan_mode: true,
                escalated: false,
                reviewing: false,
                entered: true,
                refusal_told: false,
            };
            let target = self.resolve_role(MacroPhase::Plan)?;
            return Ok(self
                .proposal(next, target, TransitionReason::PlanModeEntered)
                .ending_workflow());
        }
        // Exiting plan mode: seamlessly transition to implementation mode!
        if standing.phase == MacroPhase::Implement && standing.entered {
            let next = Standing {
                plan_mode: false,
                reviewing: false,
                ..standing
            };
            return Ok(self
                .proposal(next, None, TransitionReason::PlanModeExited)
                .ending_workflow());
        }
        self.propose_execution()
    }

    /// Move to the implementer, as `/plan execute` asks: unlike leaving plan
    /// mode, also from a model chosen since the implement phase began.
    pub fn propose_execution(&self) -> Result<RouteProposal> {
        let next = Standing {
            phase: MacroPhase::Implement,
            plan_mode: false,
            escalated: false,
            reviewing: false,
            entered: true,
            refusal_told: false,
        };
        let target = self.resolve_role(MacroPhase::Implement)?;
        Ok(self
            .proposal(next, target, TransitionReason::PlanModeExited)
            .ending_workflow())
    }

    /// Transition to `phase` as part of an automated `/plan execute --auto`
    /// Implement <-> Review handoff. Reuses the router's own role resolution
    /// and admission rules.
    pub fn propose_workflow_phase(
        &self,
        phase: MacroPhase,
        reason: TransitionReason,
    ) -> Result<RouteProposal> {
        let next = Standing {
            phase,
            plan_mode: false,
            // The workflow's review is its own stage, not an escalation: a
            // stall in it may still latch one, and [`Self::workflow_phase`]
            // tells the two apart.
            escalated: false,
            // An automated phase handoff is not a user-requested review.
            reviewing: false,
            entered: true,
            refusal_told: false,
        };
        let target = self.resolve_role(phase)?;
        Ok(self.proposal(next, target, reason))
    }

    /// Explicitly escalate to the configured `reviewer` role (or an explicitly
    /// named profile). The proposal has no transition when the agent is already on the target.
    pub fn propose_escalation(&self, explicit_profile: Option<&str>) -> Result<RouteProposal> {
        let target = if let Some(profile_name) = explicit_profile {
            let role_target = RoleTarget {
                profile: Some(profile_name.to_owned()),
                model: None,
            };
            self.resolve_target(&role_target)?
        } else {
            let Some(reviewer) = self.home_profile.routing.reviewer.clone() else {
                bail!(
                    "No reviewer role configured on profile '{}'. Configure [profiles.{}.routing.reviewer] or use /profile <name>.",
                    self.home_profile_name,
                    self.home_profile_name
                );
            };
            self.resolve_target(&reviewer)?
        };
        self.admitted(&target).map_err(|error| {
            error.context(format!("Cannot escalate to '{}'", target.profile_name))
        })?;
        let next = Standing {
            phase: MacroPhase::Review,
            escalated: true,
            reviewing: true,
            entered: true,
            ..self.standing
        };
        Ok(self
            .proposal(next, Some(target), TransitionReason::ManualEscalation)
            .ending_workflow()
            .reviewing_on(explicit_profile))
    }

    /// Where to continue when the target in use kept failing on a transient
    /// failure (`failure`), after its own retries ran out: the first of the
    /// profile's `fallback` targets that has not failed, or `None` when none
    /// is left and the failure should end the run. The failed target is
    /// remembered when the proposal is committed and is not returned to for the
    /// rest of the session, so a chain cannot ping-pong. The phase stands.
    ///
    /// # Errors
    /// A fallback target that cannot be resolved, or a chain whose targets the
    /// session would all refuse (the error names each reason).
    pub fn propose_fallback(&self, failure: &anyhow::Error) -> Result<Option<RouteProposal>> {
        let failed = (self.active_profile_name.clone(), self.active_model.clone());
        let mut refused = Vec::new();
        for target in &self.home_profile.fallback {
            let resolved = self.resolve_target(target)?;
            let key = (
                resolved.profile_name.clone(),
                resolved.profile.model.clone(),
            );
            if key == failed || self.unavailable.contains(&key) {
                continue;
            }
            if let Err(error) = self.admitted(&resolved) {
                refused.push(format!("{}/{}: {error:#}", key.0, key.1));
                continue;
            }
            let Some(transition) =
                self.transition_to(self.standing.phase, resolved, TransitionReason::Failover)
            else {
                continue;
            };
            let notice = format!(
                "{}/{} kept failing ({failure:#}); continuing on {}/{}",
                failed.0, failed.1, transition.to_profile, transition.to_model
            );
            return Ok(Some(RouteProposal {
                next: self.standing,
                transition: Some(transition),
                notice: Some(notice),
                failed: Some(failed),
                ends_workflow: false,
                review_profile: self.review_profile.clone(),
                generation: self.generation,
            }));
        }
        // A chain that ended because every target it had was refused says
        // so, rather than looking like a chain with nothing configured.
        ensure!(
            refused.is_empty(),
            "no fallback could be used: {}",
            refused.join("; ")
        );
        Ok(None)
    }

    /// Observe durable round state and decide whether to stay put (a proposal
    /// with no transition) or perform a macro-phase transition. Resolves a
    /// target only when a phase starts or a stall escalates; see the module
    /// policy.
    pub fn propose_round(&self, signal: RoundSignal) -> Result<RouteProposal> {
        let mut standing = self.standing;
        let mut notice = None;
        // Without roles there is nothing to route, except a review
        // `/escalate <profile>` asked for, which needs none: it is taken up
        // again on resume, and the session's own model makes the changes it
        // asks for.
        if !self.is_configured() && !standing.reviewing {
            return Ok(self.proposal(standing, None, TransitionReason::PlanningStarted));
        }
        // An automated workflow's stage says which phase the session is in. A
        // handoff whose switch was put off, failed or was cut short left the
        // phase behind the stage; it is made again here.
        if let Some((phase, reason)) = self.workflow_phase() {
            return self.propose_workflow_phase(phase, reason);
        }

        // Optional automatic cloud escalation on repeated stall recovery.
        let stalled = signal.stall_recoveries >= 2 || signal.failure_recoveries >= 2;
        if !stalled {
            standing.refusal_told = false;
        }
        if self.home_profile.routing.escalate_on_stall
            && !standing.escalated
            && self.home_profile.routing.reviewer.is_some()
            && stalled
        {
            match self.resolve_role(MacroPhase::Review) {
                Ok(Some(target)) => {
                    let next = Standing {
                        phase: MacroPhase::Review,
                        escalated: true,
                        entered: true,
                        ..standing
                    };
                    let mut proposal =
                        self.proposal(next, Some(target), TransitionReason::StallEscalation);
                    // A refused escalation did not happen: the session is not
                    // on the reviewer, and `/escalate` may still be asked.
                    // The refusal is said once for a stall, not every round it
                    // lasts.
                    if proposal.notice.is_some() {
                        proposal.next.escalated = standing.escalated;
                        if standing.refusal_told {
                            proposal.notice = None;
                        }
                        proposal.next.refusal_told = true;
                    }
                    return Ok(proposal);
                }
                Ok(None) => {}
                // A stall is a bad moment to abort: report it, and do not ask
                // again until the phase changes.
                Err(error) => {
                    notice = Some(format!("Escalation to the reviewer was skipped: {error:#}"));
                    standing.escalated = true;
                }
            }
        }

        let phase = match standing.phase {
            // A review the user asked for ends in the first file change it
            // asks for: the change is rework, and the implementer makes it.
            MacroPhase::Review if standing.reviewing && signal.changed_files => {
                let target = self.resolve_role(MacroPhase::Implement)?;
                let next = Standing {
                    refusal_told: standing.refusal_told,
                    ..self.implementing()
                };
                return Ok(self
                    .proposal(next, target, TransitionReason::ReviewReworkRequested)
                    .with_notice(notice));
            }
            // Otherwise, once escalated to the reviewer, stay sticky until the
            // user switches back. A review not yet entered (a resumed
            // session's) takes the reviewer again below.
            MacroPhase::Review if standing.entered => {
                return Ok(self
                    .proposal(standing, None, TransitionReason::PlanningStarted)
                    .with_notice(notice));
            }
            // Interactive /plan mode pins the router to MacroPhase::Plan, and
            // once in Implement it NEVER swaps back to Plan.
            MacroPhase::Plan if !standing.plan_mode && entering_implement(&signal) => {
                MacroPhase::Implement
            }
            phase => phase,
        };
        if phase == standing.phase && standing.entered {
            return Ok(self
                .proposal(standing, None, TransitionReason::PlanningStarted)
                .with_notice(notice));
        }
        let reason = match phase {
            _ if self.resumed && phase == standing.phase => TransitionReason::Resumed,
            MacroPhase::Implement => TransitionReason::ImplementationEntered,
            MacroPhase::Review => TransitionReason::ManualEscalation,
            MacroPhase::Plan => TransitionReason::PlanningStarted,
        };
        let next = Standing {
            phase,
            // A latched reviewer that could not be resolved ends with the
            // phase it was latched in.
            escalated: standing.escalated && phase == standing.phase,
            entered: true,
            ..standing
        };
        let target = self.resolve_role(phase)?;
        Ok(self.proposal(next, target, reason).with_notice(notice))
    }

    /// The phase an automated workflow's stage calls for, with the reason to
    /// move there, when the session is not in it. A stall escalation to the
    /// reviewer while implementing is the one phase a workflow leaves as it
    /// is: it ends when the implementer's stage hands off.
    fn workflow_phase(&self) -> Option<(MacroPhase, TransitionReason)> {
        let stage = self.workflow.as_ref()?.stage();
        let phase = stage.macro_phase();
        let standing = self.standing;
        if phase == standing.phase {
            return None;
        }
        match (standing.phase, phase) {
            (MacroPhase::Review, MacroPhase::Implement) if standing.escalated => None,
            (MacroPhase::Review, MacroPhase::Implement) => {
                Some((phase, TransitionReason::ReviewReworkRequested))
            }
            (MacroPhase::Plan, MacroPhase::Implement) => {
                Some((phase, TransitionReason::ImplementationEntered))
            }
            (_, _) => Some((phase, TransitionReason::AutoReviewStarted)),
        }
    }

    /// Whether a file change now would start implementation on another
    /// model: the session is planning outside `/plan`, or in a review the
    /// user asked for with `/escalate`, and entering
    /// [`MacroPhase::Implement`] would switch. A run then hands a requested
    /// write to the implementer instead of letting the planner or the
    /// reviewer make it, so the switch comes before the edits and never
    /// between them. A stall escalation is no review: the reviewer it
    /// brought in implements.
    pub fn implementation_moves(&self) -> bool {
        let reason = match self.standing.phase {
            _ if self.standing.plan_mode => return false,
            MacroPhase::Plan => TransitionReason::ImplementationEntered,
            MacroPhase::Review if self.standing.reviewing => {
                TransitionReason::ReviewReworkRequested
            }
            MacroPhase::Review | MacroPhase::Implement => return false,
        };
        if !self.is_configured() && !self.standing.reviewing {
            return false;
        }
        let Ok(target) = self.resolve_role(MacroPhase::Implement) else {
            return false;
        };
        self.proposal(self.implementing(), target, reason)
            .transition
            .is_some()
    }

    /// Where the session stands once it implements: after planning, or for
    /// the rework a review asked for. A review that ends this way is over.
    fn implementing(&self) -> Standing {
        Standing {
            phase: MacroPhase::Implement,
            escalated: false,
            reviewing: false,
            entered: true,
            ..self.standing
        }
    }

    fn proposal(
        &self,
        next: Standing,
        target: Option<ResolvedTarget>,
        reason: TransitionReason,
    ) -> RouteProposal {
        // A target the session could not start on is not proposed: the phase
        // advances and the session stays where it is, with the reason.
        let refused = target.as_ref().and_then(|target| {
            self.admitted(target).err().map(|error| {
                format!(
                    "Not moving to {}/{}: {error:#}",
                    target.profile_name, target.profile.model
                )
            })
        });
        // A target that failed stays failed: the phase advances and the
        // session stays where it is.
        let transition = target
            .filter(|_| refused.is_none())
            .filter(|target| {
                !self
                    .unavailable
                    .contains(&(target.profile_name.clone(), target.profile.model.clone()))
            })
            .and_then(|target| self.transition_to(next.phase, target, reason));
        RouteProposal {
            next,
            transition,
            notice: refused,
            failed: None,
            ends_workflow: false,
            // A review the user asked for keeps its profile while it lasts.
            review_profile: self.review_profile.clone().filter(|_| next.reviewing),
            generation: self.generation,
        }
    }

    /// The switch needed to reach `target`, or `None` when the agent is
    /// already on that endpoint and exactly that model. Model IDs compare
    /// exactly: servers treat them as case-sensitive names.
    fn transition_to(
        &self,
        to_phase: MacroPhase,
        target: ResolvedTarget,
        reason: TransitionReason,
    ) -> Option<RouteTransition> {
        if !target.is_cross_profile && self.active_model == target.profile.model {
            return None;
        }
        Some(RouteTransition {
            from_phase: self.standing.phase,
            to_phase,
            from_profile: self.active_profile_name.clone(),
            from_model: self.active_model.clone(),
            to_profile: target.profile_name,
            to_model: target.profile.model.clone(),
            same_endpoint: !target.is_cross_profile,
            target_profile: target.profile,
            reason,
        })
    }

    fn resolve_role(&self, phase: MacroPhase) -> Result<Option<ResolvedTarget>> {
        match phase {
            MacroPhase::Plan => match &self.home_profile.routing.planner {
                Some(target) => Ok(Some(self.resolve_target(target)?)),
                None => Ok(None),
            },
            MacroPhase::Implement => match &self.home_profile.routing.implementer {
                Some(target) => Ok(Some(self.resolve_target(target)?)),
                None => {
                    // Without an implementer the home profile's own model
                    // implements, and it is also where a phase that leaves the
                    // reviewer returns to.
                    let is_cross_profile = self.is_cross_profile(
                        &self.home_profile_name,
                        &self.home_profile.base_url,
                        self.home_profile.api,
                    );
                    Ok(Some(ResolvedTarget {
                        profile_name: self.home_profile_name.clone(),
                        profile: self.home_profile.clone(),
                        is_cross_profile,
                    }))
                }
            },
            // A review the user asked for on a named profile goes on there
            // (a resumed one takes it up again).
            MacroPhase::Review => {
                match (self.review_profile(), &self.home_profile.routing.reviewer) {
                    (Some(profile), _) => Ok(Some(self.resolve_target(&RoleTarget {
                        profile: Some(profile.to_owned()),
                        model: None,
                    })?)),
                    (None, Some(target)) => Ok(Some(self.resolve_target(target)?)),
                    (None, None) => Ok(None),
                }
            }
        }
    }

    pub(super) fn resolve_target(&self, target: &RoleTarget) -> Result<ResolvedTarget> {
        let (profile_name, profile) = target.resolve(
            &self.home_profile_name,
            &self.home_profile,
            &self.available_profiles,
        )?;
        let is_cross_profile = self.is_cross_profile(&profile_name, &profile.base_url, profile.api);
        Ok(ResolvedTarget {
            profile_name,
            profile,
            is_cross_profile,
        })
    }
}

/// The target of the role `phase` runs on, if one is set.
pub(super) fn phase_target(routing: &RoleRouting, phase: MacroPhase) -> Option<&RoleTarget> {
    match phase {
        MacroPhase::Plan => routing.planner.as_ref(),
        MacroPhase::Implement => routing.implementer.as_ref(),
        MacroPhase::Review => routing.reviewer.as_ref(),
    }
}

/// Whether the round's durable signals say the task moved from planning to
/// implementing: a todo list, or a file changed or a check run
/// ([`Phase::Implement`], [`Phase::Verify`]).
fn entering_implement(signal: &RoundSignal) -> bool {
    signal.has_todo_list || matches!(signal.tool_phase, Phase::Implement | Phase::Verify)
}
