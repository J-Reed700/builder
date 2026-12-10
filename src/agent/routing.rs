//! Swap-minimizing macro-phase model/profile orchestration.
//!
//! Single-GPU setups (e.g. `Qwen4-27B ↔ Qwen4-35B-A3B` behind `llama-gate`) pay
//! ~50–125s per model load, so per-round ping-ponging destroys throughput and
//! KV-cache reuse. [`MacroPhaseRouter`] enforces macro-phase stickiness:
//!
//! 1. **Plan / Analyze (`MacroPhase::Plan`)**: stays on `routing.planner` while
//!    inspecting, planning, or while interactive `/plan` mode is active.
//! 2. **Single Swap → Implement (`MacroPhase::Implement`)**: transitions once
//!    to `routing.implementer` (or the profile's default model) when entering
//!    implementation and stays sticky for the entire edit/test loop.
//! 3. **Optional Cloud Escalation (`MacroPhase::Review`)**: switches to
//!    `routing.reviewer` (typically a different cloud profile such as
//!    `profiles.claude`), which never touches the local server's loaded model,
//!    either explicitly via `/escalate` or automatically on repeated stall
//!    recovery when `escalate_on_stall = true`.
//!
//! # Policy: a phase's target is resolved when the phase starts
//!
//! The router resolves a role to a profile and model once per phase, when the
//! phase is entered (the first round, a phase change, `/plan`, `/escalate`,
//! stall escalation) and never again while it lasts. Whatever the user or a
//! stall escalation chose inside a phase therefore stands until the phase
//! changes: `/model` and `/profile` in Implement, `/escalate` and stall
//! escalation in plan mode. A configuration error is likewise met once, at the
//! entry, and not on every round; a reviewer that cannot be resolved when a
//! stall asks for it is reported as a notice and not retried, instead of ending
//! the run.
//!
//! An explicit `/model` or `/profile` counts as entering the phase the user is
//! in: the router applies no role until the next phase starts, which a
//! `/clear` also does. `/profile X` therefore stays on `X`'s own model even
//! when `X` configures a planner, and `X`'s roles take over from the first
//! phase change.
//!
//! # Propose, apply, commit
//!
//! A decision never changes the router. [`MacroPhaseRouter::propose_round`],
//! [`MacroPhaseRouter::propose_plan_mode`] and
//! [`MacroPhaseRouter::propose_escalation`] are pure and return a
//! [`RouteProposal`]. The caller applies its [`RouteTransition`] to the agent,
//! and only when that succeeded calls [`MacroPhaseRouter::commit`]. A failed
//! switch leaves the router exactly as it was, so the next round proposes it
//! again instead of believing it happened. The explicit syncs
//! (`sync_external_*`, `reset_for_new_conversation`) change the router too, and
//! every change advances a generation: a proposal computed before one is stale
//! and `commit` refuses it, rather than reverting what happened since.

use anyhow::{Result, bail, ensure};
use builder_core::{
    config::{Admission, Api, Profile, ProfileOverrides, ROUTING_ROLES, RoleRouting, RoleTarget},
    research::Phase,
};
use std::collections::{BTreeMap, BTreeSet};

/// High-level execution phase for swap-minimizing multi-model routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacroPhase {
    Plan,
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

/// Why a [`RouteTransition`] was triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionReason {
    PlanModeEntered,
    PlanModeExited,
    PlanningStarted,
    ImplementationEntered,
    StallEscalation,
    ManualEscalation,
    Failover,
}

impl TransitionReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::PlanModeEntered => "entered /plan mode",
            Self::PlanModeExited => "exited /plan mode",
            Self::PlanningStarted => "planning phase",
            Self::ImplementationEntered => "implementation phase",
            Self::StallEscalation => "repeated stall recovery",
            Self::ManualEscalation => "manual /escalate",
            Self::Failover => "provider kept failing (failover)",
        }
    }
}

/// What a switch is, for the user: a model swap on the endpoint in use (which
/// a gate may answer by loading the other model) or a move to another profile.
pub fn switch_kind(same_endpoint: bool) -> &'static str {
    if same_endpoint {
        "model swap"
    } else {
        "profile switch"
    }
}

/// Whether a switch moves the session to another server, which ends what was
/// granted or set for the one it leaves (session approvals, runtime
/// overrides). The one rule behind every such end, whichever path made the
/// switch: a run's route transition, `/plan`, `/escalate` or `/profile`, and
/// the session's catching up with where a run ended
/// ([`MacroPhaseRouter::on_active_endpoint`] answers the question for these).
pub fn changes_trust_boundary(same_endpoint: bool) -> bool {
    !same_endpoint
}

/// Concrete resolved profile/model target for a macro phase.
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    pub profile_name: String,
    pub profile: Profile,
    /// True when targeting a different profile or endpoint (for example a local
    /// model to a cloud API) rather than another model on the active endpoint.
    pub is_cross_profile: bool,
}

/// One role of [`RoleTable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRow {
    pub role: &'static str,
    /// The target as written (`model`, `profile/model` or `profile/`), if set.
    pub target: Option<String>,
    pub resolved: Option<RoleResolved>,
    /// Why the session would not adopt this target, if it would not.
    pub refusal: Option<String>,
}

/// The profile and model a role's target resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleResolved {
    pub profile: String,
    pub model: String,
    pub base_url: String,
}

/// The session's roles as the router would use them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleTable {
    pub rows: Vec<RoleRow>,
    pub escalate_on_stall: bool,
}

/// A concrete model or profile switch requested by [`MacroPhaseRouter`].
#[derive(Debug, Clone)]
pub struct RouteTransition {
    pub from_phase: MacroPhase,
    pub to_phase: MacroPhase,
    pub from_profile: String,
    pub from_model: String,
    pub to_profile: String,
    pub to_model: String,
    pub target_profile: Profile,
    /// True when only the model changes on the endpoint already in use, which
    /// a model gate may answer by loading the other model. False when the
    /// agent moves to another profile or endpoint.
    pub same_endpoint: bool,
    pub reason: TransitionReason,
}

impl RouteTransition {
    /// The profile a session standing on `current` runs after this transition:
    /// the same endpoint keeps `current` and swaps its model, another endpoint
    /// takes the target profile whole. The terminal's [`Agent::apply_transition`]
    /// and the remote `escalate` both read the rule here.
    ///
    /// [`Agent::apply_transition`]: crate::agent::Agent::apply_transition
    pub fn resulting_profile(&self, current: &Profile) -> Profile {
        if self.same_endpoint {
            Profile {
                model: self.to_model.clone(),
                ..current.clone()
            }
        } else {
            self.target_profile.clone()
        }
    }
}

/// Durable round signals inspected by [`MacroPhaseRouter::propose_round`].
#[derive(Debug, Clone)]
pub struct RoundSignal {
    pub tool_phase: Phase,
    pub has_todo_list: bool,
    /// Number of consecutive progress-stall recovery rounds in this run.
    pub stall_recoveries: usize,
    /// Number of consecutive tool-failure recovery rounds in this run.
    pub failure_recoveries: usize,
}

impl Default for RoundSignal {
    fn default() -> Self {
        Self {
            tool_phase: Phase::Locate,
            has_todo_list: false,
            stall_recoveries: 0,
            failure_recoveries: 0,
        }
    }
}

/// The part of the router that a decision can change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Standing {
    phase: MacroPhase,
    plan_mode: bool,
    /// On the reviewer, by `/escalate` or a stall: no further auto escalation
    /// until the phase changes.
    escalated: bool,
    /// The current phase's target has been resolved and applied, or the user
    /// chose one explicitly. Until then the next round resolves it.
    entered: bool,
    /// A stall escalation was refused and the user has been told, so the
    /// notice is not repeated while the same stall lasts. Cleared when a round
    /// is no longer stalled.
    refusal_told: bool,
}

/// A profile name and model: what failover calls one place to run, and the
/// key under which it remembers the ones that failed.
type Target = (String, String);

/// What the router would do, to apply to the agent and then
/// [`commit`](MacroPhaseRouter::commit). Holds no reference to the router.
#[derive(Debug, Clone)]
pub struct RouteProposal {
    next: Standing,
    transition: Option<RouteTransition>,
    /// Why a requested escalation was not made, to tell the user.
    notice: Option<String>,
    /// The profile and model a failover leaves, which commit marks
    /// unavailable.
    failed: Option<Target>,
    /// The router's generation when this was computed.
    generation: u64,
}

impl RouteProposal {
    /// Add `notice` to what the proposal already says (a refusal), never
    /// replacing it.
    fn with_notice(mut self, notice: Option<String>) -> Self {
        self.notice = match (self.notice.take(), notice) {
            (Some(said), Some(more)) => Some(format!("{said}\n{more}")),
            (said, more) => said.or(more),
        };
        self
    }

    /// A problem to report that did not stop the proposal, such as a stall
    /// escalation to a reviewer that could not be resolved.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// The switch to apply before committing, if the proposal needs one. A
    /// proposal without one may still advance the phase.
    pub fn transition(&self) -> Option<&RouteTransition> {
        self.transition.as_ref()
    }
}

/// Pure, transport-neutral state machine for swap-minimizing macro-phase routing.
#[derive(Debug, Clone)]
pub struct MacroPhaseRouter {
    home_profile_name: String,
    home_profile: Profile,
    available_profiles: BTreeMap<String, Profile>,
    active_profile_name: String,
    active_model: String,
    active_base_url: String,
    active_api: Api,
    standing: Standing,
    /// Advanced by every change to the router, so a proposal computed before
    /// one can be recognized as stale.
    generation: u64,
    model_swaps: usize,
    profile_switches: usize,
    /// Targets that exhausted their retries on a transient failure. The
    /// session does not return to them, so they are skipped as a failover
    /// target and as a role's target, until the user picks a profile
    /// explicitly.
    unavailable: BTreeSet<Target>,
    /// The journal length at which a stall escalation handed the conversation
    /// to the reviewer; the no-progress budget counts from there. Kept here,
    /// not in a run, because the session stays on the reviewer when a run is
    /// interrupted and `/retry` starts another.
    stall_handoff: usize,
    /// Whether a session may start on a target at all (see
    /// [`Self::with_admission`]); every move the router proposes passes it.
    admission: Option<Admission>,
}

impl MacroPhaseRouter {
    pub fn new(
        home_profile_name: String,
        home_profile: Profile,
        available_profiles: BTreeMap<String, Profile>,
    ) -> Self {
        let active_model = home_profile.model.clone();
        let active_base_url = home_profile.base_url.clone();
        let active_api = home_profile.api;
        Self {
            active_profile_name: home_profile_name.clone(),
            home_profile_name,
            standing: Standing {
                phase: Self::starting_phase(&home_profile, false),
                plan_mode: false,
                escalated: false,
                entered: false,
                refusal_told: false,
            },
            home_profile,
            available_profiles,
            active_model,
            active_base_url,
            active_api,
            generation: 0,
            model_swaps: 0,
            profile_switches: 0,
            unavailable: BTreeSet::new(),
            stall_handoff: 0,
            admission: None,
        }
    }

    /// Never propose a move that `admission` refuses: a target the session
    /// would refuse to start on (a project's cost cap with no price for the
    /// target's model, a reference that does not resolve) is skipped, so the
    /// agent is never moved where the session cannot follow. A fallback chain
    /// goes on to its next target; a phase's role stays where it is and the
    /// proposal's notice says why; an explicit `/escalate` is an error naming
    /// the reason. Without it every resolvable target is admitted.
    #[must_use]
    pub fn with_admission(mut self, admission: Admission) -> Self {
        self.admission = Some(admission);
        self
    }

    /// Replace the admission, when the session's config or stack changed.
    pub fn set_admission(&mut self, admission: Admission) {
        self.admission = Some(admission);
    }

    fn admitted(&self, target: &ResolvedTarget) -> Result<()> {
        match &self.admission {
            Some(admit) => admit.check(
                &target.profile_name,
                &target.profile,
                !target.is_cross_profile,
            ),
            None => Ok(()),
        }
    }

    /// A router for a session that began on the model the user chose
    /// (`--model`, a saved override on resume), when `overrides` hold one;
    /// `effective_model` is what the agent started on. That choice stands
    /// until the phase changes, like any later one, so the first round does
    /// not route away from it.
    #[must_use]
    pub fn starting_on_chosen_model(
        mut self,
        overrides: &ProfileOverrides,
        effective_model: &str,
    ) -> Self {
        if overrides.get("model").is_some() {
            self.sync_external_model(effective_model.to_owned());
        }
        self
    }

    /// Where a conversation on `profile` begins: planning when a planner is
    /// configured or `/plan` is on, otherwise implementing.
    fn starting_phase(profile: &Profile, plan_mode: bool) -> MacroPhase {
        if plan_mode || profile.routing.planner.is_some() {
            MacroPhase::Plan
        } else {
            MacroPhase::Implement
        }
    }

    pub fn routing(&self) -> &RoleRouting {
        &self.home_profile.routing
    }

    pub fn is_configured(&self) -> bool {
        self.home_profile.routing.is_configured()
    }

    /// Whether the profile this router serves names fallback targets.
    pub fn has_fallback(&self) -> bool {
        !self.home_profile.fallback.is_empty()
    }

    /// Whether a run needs this router at all: it routes phases or it can
    /// fail over.
    pub fn is_active(&self) -> bool {
        self.is_configured() || self.has_fallback()
    }

    pub fn phase(&self) -> MacroPhase {
        self.standing.phase
    }

    pub fn plan_mode(&self) -> bool {
        self.standing.plan_mode
    }

    pub fn active_profile_name(&self) -> &str {
        &self.active_profile_name
    }

    /// Whether the agent is on another profile than the session's own, which
    /// a role's target put it on: the agent's profile is that one's, not what
    /// the session's base and overrides build.
    pub fn is_away_from_home(&self) -> bool {
        self.active_profile_name != self.home_profile_name
    }

    pub fn active_model(&self) -> &str {
        &self.active_model
    }

    /// The model the session's own profile runs, which is not the active
    /// model while a role's target has the agent on another profile.
    pub fn home_model(&self) -> &str {
        &self.home_profile.model
    }

    /// Switches of model on the endpoint already in use.
    pub fn model_swaps(&self) -> usize {
        self.model_swaps
    }

    /// Switches to another profile or endpoint.
    pub fn profile_switches(&self) -> usize {
        self.profile_switches
    }

    /// The journal length from which the no-progress budget counts: where a
    /// stall escalation handed the conversation over, or `0`.
    pub fn stall_handoff(&self) -> usize {
        self.stall_handoff
    }

    /// Record that a stall escalation has just handed the conversation, whose
    /// journal is `journal_len` messages long, to the reviewer.
    pub fn record_stall_handoff(&mut self, journal_len: usize) {
        self.stall_handoff = journal_len;
    }

    pub fn refresh_profiles(&mut self, profiles: BTreeMap<String, Profile>) {
        self.available_profiles = profiles;
    }

    /// Tell the router which server the agent is on now, after the session
    /// rebuilt the agent from its own overrides (`/set base_url=`, `/set api=`).
    /// The router's transitions compare targets with this endpoint, so a copy
    /// that lags would see the session as having left it.
    pub fn sync_external_endpoint(&mut self, base_url: &str, api: Api) {
        if self.active_base_url != base_url || self.active_api != api {
            self.generation += 1;
            base_url.clone_into(&mut self.active_base_url);
            self.active_api = api;
        }
    }

    /// Tell the router the roles the session runs now, after a setting changed
    /// them (`/set routing.planner=`, `/routing`).
    ///
    /// The phase in progress takes its role again on the next round only when
    /// the target of the role active now changed: a user's model choice
    /// stands through any other routing change (`/routing stall on`, a role
    /// that is not the current phase's). A role whose target was set again is
    /// forgiven an earlier failure, as choosing a profile explicitly forgets
    /// them.
    pub fn sync_external_routing(&mut self, routing: &RoleRouting) {
        if self.home_profile.routing == *routing {
            return;
        }
        self.generation += 1;
        let phase = self.standing.phase;
        let active_changed =
            phase_target(&self.home_profile.routing, phase) != phase_target(routing, phase);
        let changed: Vec<RoleTarget> = ROUTING_ROLES
            .into_iter()
            .filter(|role| self.home_profile.routing.target(role) != routing.target(role))
            .filter_map(|role| routing.target(role).cloned())
            .collect();
        let reviewer_changed = self.home_profile.routing.reviewer != routing.reviewer;
        self.home_profile.routing.clone_from(routing);
        for target in changed {
            if let Ok(resolved) = self.resolve_target(&target) {
                self.unavailable
                    .remove(&(resolved.profile_name, resolved.profile.model));
            }
        }
        // A session on the reviewer stays there whatever the phase's entry
        // says ([`Self::propose_round`]), so only another phase is entered again.
        if active_changed && phase != MacroPhase::Review {
            self.standing.entered = false;
        }
        // What was said or latched about the old reviewer does not hold for a
        // new one: its refusal is told afresh, and a latch from a reviewer
        // that could not be used (the phase is not the reviewer's) ends.
        if reviewer_changed {
            self.standing.refusal_told = false;
            if phase != MacroPhase::Review {
                self.standing.escalated = false;
            }
        }
    }

    /// Tell the router the session's own profile as it is now, after a setting
    /// changed it while the agent is on another profile: the roles as
    /// [`Self::sync_external_routing`] takes them, and every other setting,
    /// which the agent takes up again where it returns to this profile.
    pub fn sync_external_home(&mut self, profile: &Profile) {
        self.sync_external_routing(&profile.routing);
        self.generation += 1;
        self.home_profile.clone_from(profile);
    }

    /// What each role resolves to, and whether the session would refuse it.
    /// The refusal is what the router itself would meet: a target that does
    /// not resolve, or one [`Admission`] refuses (the same check every
    /// proposed move passes), so no second copy of the rules exists.
    pub fn role_table(&self) -> RoleTable {
        let routing = self.routing();
        let rows = ROUTING_ROLES
            .into_iter()
            .map(|role| {
                let Some(target) = routing.target(role) else {
                    return RoleRow {
                        role,
                        target: None,
                        resolved: None,
                        refusal: None,
                    };
                };
                let mut row = RoleRow {
                    role,
                    target: Some(target.to_string()),
                    resolved: None,
                    refusal: None,
                };
                match self.resolve_target(target) {
                    Ok(resolved) => {
                        row.refusal = self
                            .admitted(&resolved)
                            .err()
                            .map(|error| format!("{error:#}"));
                        row.resolved = Some(RoleResolved {
                            profile: resolved.profile_name,
                            model: resolved.profile.model,
                            base_url: resolved.profile.base_url,
                        });
                    }
                    Err(error) => row.refusal = Some(format!("{error:#}")),
                }
                row
            })
            .collect();
        RoleTable {
            rows,
            escalate_on_stall: routing.escalate_on_stall,
        }
    }

    /// Synchronize router state after an explicit user `/profile <name>`
    /// switch. The new profile starts a fresh phase, and the choice stands in
    /// it (see the module policy).
    pub fn sync_external_profile_switch(&mut self, profile_name: String, profile: Profile) {
        self.generation += 1;
        self.unavailable.clear();
        self.stall_handoff = 0;
        self.home_profile_name = profile_name.clone();
        self.home_profile = profile.clone();
        self.active_profile_name = profile_name;
        self.active_model = profile.model;
        self.active_base_url = profile.base_url;
        self.active_api = profile.api;
        self.standing = Standing {
            phase: Self::starting_phase(&self.home_profile, self.standing.plan_mode),
            escalated: false,
            entered: true,
            ..self.standing
        };
    }

    /// Synchronize router state after the user changed the effective model
    /// (`/model <id>`, `/set model`). The choice stands until the phase
    /// changes, so it also counts as the current phase's entry. Call it only
    /// when the model actually changed: any other setting leaves the phase's
    /// role to apply.
    pub fn sync_external_model(&mut self, model: String) {
        self.generation += 1;
        self.active_model = model.clone();
        if self.active_profile_name == self.home_profile_name {
            self.home_profile.model = model;
        }
        self.standing.entered = true;
    }

    /// Reset macro-phase state when starting a fresh conversation (`/clear`).
    pub fn reset_for_new_conversation(&mut self) {
        self.generation += 1;
        self.stall_handoff = 0;
        self.standing = Standing {
            phase: Self::starting_phase(&self.home_profile, self.standing.plan_mode),
            escalated: false,
            entered: false,
            ..self.standing
        };
    }

    /// Apply a proposal after its transition (if any) was applied to the
    /// agent. A decision takes effect only through this, besides the explicit
    /// `sync_external_*` and `reset_for_new_conversation`.
    ///
    /// # Errors
    /// A proposal computed before another change to the router is stale; it is
    /// refused and the router is left as it is.
    pub fn commit(&mut self, proposal: RouteProposal) -> Result<()> {
        ensure!(
            proposal.generation == self.generation,
            "The routing state changed while its switch was being applied; the stale decision was dropped"
        );
        self.generation += 1;
        self.standing = proposal.next;
        self.unavailable.extend(proposal.failed);
        let Some(transition) = proposal.transition else {
            return Ok(());
        };
        if transition.same_endpoint {
            self.model_swaps += 1;
        } else {
            self.profile_switches += 1;
        }
        let target = &transition.target_profile;
        self.active_profile_name = transition.to_profile;
        self.active_model = transition.to_model;
        self.active_base_url = target.base_url.clone();
        self.active_api = target.api;
        Ok(())
    }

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
                entered: true,
                refusal_told: false,
            };
            let target = self.resolve_role(MacroPhase::Plan)?;
            return Ok(self.proposal(next, target, TransitionReason::PlanModeEntered));
        }
        // Exiting plan mode: seamlessly transition to implementation mode!
        if standing.phase == MacroPhase::Implement {
            let next = Standing {
                plan_mode: false,
                ..standing
            };
            return Ok(self.proposal(next, None, TransitionReason::PlanModeExited));
        }
        let next = Standing {
            phase: MacroPhase::Implement,
            plan_mode: false,
            escalated: false,
            entered: true,
            refusal_told: false,
        };
        let target = self.resolve_role(MacroPhase::Implement)?;
        Ok(self.proposal(next, target, TransitionReason::PlanModeExited))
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
            entered: true,
            ..self.standing
        };
        Ok(self.proposal(next, Some(target), TransitionReason::ManualEscalation))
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
        if !self.is_configured() {
            return Ok(self.proposal(standing, None, TransitionReason::PlanningStarted));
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
            // Once escalated to reviewer, stay sticky until the user switches back.
            MacroPhase::Review => {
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
            MacroPhase::Implement => TransitionReason::ImplementationEntered,
            _ => TransitionReason::PlanningStarted,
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
            MacroPhase::Review => match &self.home_profile.routing.reviewer {
                Some(target) => Ok(Some(self.resolve_target(target)?)),
                None => Ok(None),
            },
        }
    }

    fn resolve_target(&self, target: &RoleTarget) -> Result<ResolvedTarget> {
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

    /// Whether `profile`, named `name`, is on the endpoint the agent is on:
    /// the same profile name, server URL and protocol. The `same_endpoint` of a
    /// switch to it.
    pub fn on_active_endpoint(&self, name: &str, profile: &Profile) -> bool {
        !self.is_cross_profile(name, &profile.base_url, profile.api)
    }

    fn is_cross_profile(&self, profile_name: &str, base_url: &str, api: Api) -> bool {
        profile_name != self.active_profile_name
            || base_url != self.active_base_url
            || api != self.active_api
    }
}

/// The target of the role `phase` runs on, if one is set.
fn phase_target(routing: &RoleRouting, phase: MacroPhase) -> Option<&RoleTarget> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn local_and_cloud_profiles() -> (Profile, BTreeMap<String, Profile>) {
        let local = Profile {
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "qwen4-27b".into(),
            routing: RoleRouting {
                planner: Some(RoleTarget {
                    profile: None,
                    model: Some("qwen4-27b".into()),
                }),
                implementer: Some(RoleTarget {
                    profile: None,
                    model: Some("qwen4-35b-a3b".into()),
                }),
                reviewer: Some(RoleTarget {
                    profile: Some("claude".into()),
                    model: None,
                }),
                escalate_on_stall: true,
                ..Default::default()
            },
            ..Profile::default()
        };
        let claude = Profile {
            api: Api::Anthropic,
            base_url: "https://api.anthropic.com/v1".into(),
            model: "claude-sonnet-4-5".into(),
            ..Profile::default()
        };
        let profiles = BTreeMap::from([("local".into(), local.clone()), ("claude".into(), claude)]);
        (local, profiles)
    }

    /// A router whose profile falls back to `claude`, and whose reviewer role
    /// is also `claude`.
    fn failing_over_router() -> MacroPhaseRouter {
        let (mut local, mut profiles) = local_and_cloud_profiles();
        local.fallback = vec![RoleTarget {
            profile: Some("claude".into()),
            model: None,
        }];
        profiles.insert("local".into(), local.clone());
        MacroPhaseRouter::new("local".into(), local, profiles)
    }

    fn fail_over(router: &mut MacroPhaseRouter) {
        let failure = anyhow::anyhow!("HTTP 503");
        let proposal = router.propose_fallback(&failure).unwrap().unwrap();
        router.commit(proposal).unwrap();
    }

    #[test]
    fn a_role_does_not_send_the_session_back_to_a_target_that_failed() {
        let mut router = failing_over_router();
        // Escalate the reviewer, then let it fail: the only fallback is the
        // reviewer itself, so there is nowhere left to go.
        let proposal = router.propose_escalation(None).unwrap();
        router.commit(proposal).unwrap();
        let failure = anyhow::anyhow!("HTTP 503");
        assert!(router.propose_fallback(&failure).unwrap().is_none());
        // Failing over from the local model marks it; the planner role (the
        // same model) is then not re-entered by routing.
        let mut router = failing_over_router();
        fail_over(&mut router);
        assert_eq!(router.active_profile_name(), "claude");
        let proposal = router.propose_plan_mode(true).unwrap();
        assert!(
            proposal.transition().is_none(),
            "the failed target stays failed"
        );
    }

    #[test]
    fn choosing_a_profile_explicitly_forgets_what_failed() {
        let mut router = failing_over_router();
        fail_over(&mut router);
        let no_way_back = router.propose_escalation(Some("local")).unwrap();
        assert!(no_way_back.transition().is_none());
        let (_, profiles) = local_and_cloud_profiles();
        router.sync_external_profile_switch("claude".into(), profiles["claude"].clone());
        let allowed = router.propose_escalation(Some("local")).unwrap();
        assert!(allowed.transition().is_some(), "local may be entered again");
    }

    fn router() -> MacroPhaseRouter {
        let (local, profiles) = local_and_cloud_profiles();
        MacroPhaseRouter::new("local".into(), local, profiles)
    }

    /// Propose and, as a caller whose switch succeeded would, commit.
    fn observe(router: &mut MacroPhaseRouter, signal: RoundSignal) -> Option<RouteTransition> {
        let proposal = router.propose_round(signal).unwrap();
        let transition = proposal.transition().cloned();
        router.commit(proposal).unwrap();
        transition
    }

    fn planning(phase: Phase) -> RoundSignal {
        RoundSignal {
            tool_phase: phase,
            ..Default::default()
        }
    }

    fn implementing() -> RoundSignal {
        RoundSignal {
            tool_phase: Phase::Diagnose,
            has_todo_list: true,
            ..Default::default()
        }
    }

    #[test]
    fn planner_to_implementer_swaps_once_and_stays_sticky() {
        let mut router = router();

        // Discovery rounds stay on planner with 0 swaps (planner is already active).
        assert!(observe(&mut router, planning(Phase::Locate)).is_none());
        assert!(observe(&mut router, planning(Phase::Diagnose)).is_none());
        assert_eq!(router.phase(), MacroPhase::Plan);
        assert_eq!(router.active_model(), "qwen4-27b");
        assert_eq!(router.model_swaps(), 0);

        // Writing a todo plan transitions ONCE to implementer.
        let transition = observe(&mut router, implementing()).expect("should swap once");
        assert_eq!(transition.to_phase, MacroPhase::Implement);
        assert_eq!(transition.to_model, "qwen4-35b-a3b");
        assert!(transition.same_endpoint);
        assert_eq!(router.model_swaps(), 1);

        // Subsequent read/edit/verify rounds NEVER ping-pong back to planner.
        for phase in [
            Phase::Locate,
            Phase::Diagnose,
            Phase::Implement,
            Phase::Verify,
        ] {
            assert!(observe(&mut router, planning(phase)).is_none());
            assert_eq!(router.phase(), MacroPhase::Implement);
            assert_eq!(router.active_model(), "qwen4-35b-a3b");
        }
        assert_eq!(router.model_swaps(), 1);
    }

    #[test]
    fn cloud_escalation_on_stall_performs_zero_same_endpoints() {
        let mut router = router();

        // First stall recovery stays local (gives local model a chance).
        let stalled = |stall_recoveries| RoundSignal {
            tool_phase: Phase::Diagnose,
            stall_recoveries,
            ..Default::default()
        };
        assert!(observe(&mut router, stalled(1)).is_none());
        assert_eq!(router.active_profile_name(), "local");
        assert_eq!(router.profile_switches(), 0);

        // Repeated stall recovery escalates to cloud reviewer with 0 local swaps.
        let transition = observe(&mut router, stalled(2)).expect("should escalate");
        assert_eq!(transition.to_phase, MacroPhase::Review);
        assert_eq!(transition.to_profile, "claude");
        assert_eq!(transition.to_model, "claude-sonnet-4-5");
        assert!(!transition.same_endpoint);
        assert_eq!(router.model_swaps(), 0);
        assert_eq!(router.profile_switches(), 1);
        assert!(router.standing.escalated);
    }

    #[test]
    fn plan_mode_pins_planner_and_plan_off_transitions_to_implementer() {
        let mut router = router();

        let proposal = router.propose_plan_mode(true).unwrap();
        assert!(proposal.transition().is_none(), "already on the planner");
        router.commit(proposal).unwrap();
        // Even with todos/activity, plan_mode keeps planner pinned!
        let busy = RoundSignal {
            tool_phase: Phase::Implement,
            has_todo_list: true,
            ..Default::default()
        };
        assert!(observe(&mut router, busy).is_none());
        assert_eq!(router.phase(), MacroPhase::Plan);
        assert_eq!(router.active_model(), "qwen4-27b");
        assert_eq!(router.model_swaps(), 0);

        // /plan off transitions cleanly to implementer in a single swap.
        let proposal = router.propose_plan_mode(false).unwrap();
        let transition = proposal.transition().cloned().expect("swap to implementer");
        router.commit(proposal).unwrap();
        assert_eq!(transition.to_phase, MacroPhase::Implement);
        assert_eq!(transition.to_model, "qwen4-35b-a3b");
        assert_eq!(transition.reason, TransitionReason::PlanModeExited);
        assert_eq!(router.model_swaps(), 1);
    }

    #[test]
    fn unconfigured_routing_is_a_noop() {
        let local = Profile::default();
        let profiles = BTreeMap::from([("local".into(), local.clone())]);
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles);
        assert!(!router.is_configured());
        let stressed = RoundSignal {
            tool_phase: Phase::Implement,
            has_todo_list: true,
            stall_recoveries: 5,
            failure_recoveries: 5,
        };
        assert!(observe(&mut router, stressed).is_none());
        assert_eq!(router.model_swaps(), 0);
        assert_eq!(router.profile_switches(), 0);
    }

    #[test]
    fn a_proposal_changes_nothing_until_it_is_committed() {
        let mut router = router();
        let before = format!("{router:?}");
        let proposal = router.propose_round(implementing()).unwrap();
        assert!(proposal.transition().is_some());
        // The caller's switch failed: it drops the proposal.
        drop(proposal);
        assert_eq!(format!("{router:?}"), before);
        assert_eq!(router.phase(), MacroPhase::Plan);
        assert_eq!(router.model_swaps(), 0);
        // The next round proposes the same switch again instead of believing
        // it happened.
        let again = router.propose_round(implementing()).unwrap();
        let transition = again.transition().expect("retried");
        assert_eq!(transition.to_model, "qwen4-35b-a3b");
        router.commit(again).unwrap();
        assert_eq!(router.phase(), MacroPhase::Implement);
        assert_eq!(router.model_swaps(), 1);

        // The same holds for /escalate and /plan.
        let before = format!("{router:?}");
        drop(router.propose_escalation(None).unwrap());
        drop(router.propose_plan_mode(true).unwrap());
        assert_eq!(format!("{router:?}"), before);
        assert!(!router.standing.escalated && !router.plan_mode());
    }

    #[test]
    fn a_routing_error_is_met_once_at_the_phase_entry_and_retried_after_it_is_fixed() {
        let (local, mut profiles) = local_and_cloud_profiles();
        // The implementer's own profile is missing from the config.
        let mut broken = local.clone();
        broken.routing.implementer = Some(RoleTarget {
            profile: Some("gone".into()),
            model: None,
        });
        profiles.insert("local".into(), broken.clone());
        let mut router = MacroPhaseRouter::new("local".into(), broken, profiles);
        assert!(observe(&mut router, planning(Phase::Locate)).is_none());
        let error = router.propose_round(implementing()).unwrap_err();
        assert!(error.to_string().contains("'gone' does not exist"));
        // The router is untouched, so the entry is retried.
        assert_eq!(router.phase(), MacroPhase::Plan);
        assert!(router.propose_round(implementing()).is_err());
    }

    #[test]
    fn a_reviewer_that_cannot_be_resolved_is_a_notice_and_does_not_abort_the_run() {
        let (local, mut profiles) = local_and_cloud_profiles();
        profiles.remove("claude");
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles);
        assert!(observe(&mut router, implementing()).is_some());
        let stalled = RoundSignal {
            stall_recoveries: 2,
            ..Default::default()
        };
        let proposal = router.propose_round(stalled.clone()).unwrap();
        assert!(proposal.transition().is_none());
        assert!(
            proposal
                .notice()
                .unwrap()
                .contains("'claude' does not exist"),
            "{:?}",
            proposal.notice()
        );
        router.commit(proposal).unwrap();
        // Latched: later stall rounds neither fail nor repeat the notice.
        assert!(router.standing.escalated);
        let again = router.propose_round(stalled).unwrap();
        assert!(again.notice().is_none() && again.transition().is_none());
        assert_eq!(router.phase(), MacroPhase::Implement);
    }

    #[test]
    fn an_unresolvable_reviewer_is_latched_only_until_the_phase_changes() {
        let (local, mut profiles) = local_and_cloud_profiles();
        let claude = profiles.remove("claude").unwrap();
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles.clone());
        let stalled = RoundSignal {
            tool_phase: Phase::Locate,
            stall_recoveries: 2,
            ..Default::default()
        };
        // In the plan phase the reviewer cannot be resolved: a notice, latched.
        let proposal = router.propose_round(stalled.clone()).unwrap();
        assert!(proposal.notice().is_some());
        router.commit(proposal).unwrap();
        assert!(router.standing.escalated);
        assert_eq!(router.phase(), MacroPhase::Plan);

        // The phase changes to implementing, and the latch ends with it.
        let implementing_and_stalled = RoundSignal {
            has_todo_list: true,
            ..stalled.clone()
        };
        let proposal = router.propose_round(implementing_and_stalled).unwrap();
        assert!(proposal.notice().is_none(), "{:?}", proposal.notice());
        router.commit(proposal).unwrap();
        assert_eq!(router.phase(), MacroPhase::Implement);
        assert!(!router.standing.escalated);

        // Configuration fixed, the next stall escalates.
        profiles.insert("claude".into(), claude);
        router.refresh_profiles(profiles);
        let transition = observe(&mut router, stalled).expect("escalates");
        assert_eq!(transition.to_profile, "claude");
    }

    #[test]
    fn a_new_reviewer_is_not_held_to_the_latch_of_one_that_could_not_be_used() {
        let (local, mut profiles) = local_and_cloud_profiles();
        let claude = profiles.remove("claude").unwrap();
        let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles.clone());
        assert!(observe(&mut router, implementing()).is_some());
        let stalled = RoundSignal {
            stall_recoveries: 2,
            ..Default::default()
        };
        let proposal = router.propose_round(stalled.clone()).unwrap();
        assert!(proposal.notice().is_some());
        router.commit(proposal).unwrap();
        assert!(router.standing.escalated);

        // The reviewer is pointed at a profile that exists: the next stall
        // escalates to it without waiting for the phase to change.
        profiles.insert("second".into(), claude);
        router.refresh_profiles(profiles);
        let mut routing = local.routing;
        routing.reviewer = Some(RoleTarget::parse("second/").unwrap());
        router.sync_external_routing(&routing);
        assert!(!router.standing.escalated);
        let transition = observe(&mut router, stalled).expect("escalates");
        assert_eq!(transition.to_profile, "second");
    }

    #[test]
    fn a_refusal_is_told_again_for_a_new_reviewer() {
        let (local, mut profiles) = local_and_cloud_profiles();
        let claude = profiles["claude"].clone();
        profiles.insert("second".into(), claude);
        let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles)
            .with_admission(Admission::new(|name: &str, _: &Profile, _: bool| {
                anyhow::ensure!(name == "local", "'{name}' has no pricing");
                Ok(())
            }));
        assert!(observe(&mut router, implementing()).is_some());
        let stalled = RoundSignal {
            stall_recoveries: 2,
            ..Default::default()
        };
        let first = router.propose_round(stalled.clone()).unwrap();
        assert!(first.notice().unwrap().contains("claude"));
        router.commit(first).unwrap();
        assert!(
            router
                .propose_round(stalled.clone())
                .unwrap()
                .notice()
                .is_none()
        );

        let mut routing = local.routing;
        routing.reviewer = Some(RoleTarget::parse("second/").unwrap());
        router.sync_external_routing(&routing);
        let again = router.propose_round(stalled).unwrap();
        assert!(
            again.notice().unwrap().contains("second"),
            "{:?}",
            again.notice()
        );
    }

    #[test]
    fn changing_the_reviewer_on_the_reviewer_does_not_reopen_the_phase() {
        let mut router = router();
        let proposal = router.propose_escalation(None).unwrap();
        router.commit(proposal).unwrap();
        assert_eq!(router.phase(), MacroPhase::Review);
        let mut routing = router.routing().clone();
        routing.reviewer = Some(RoleTarget::parse("claude/other").unwrap());
        router.sync_external_routing(&routing);
        // `propose_round` keeps a session on the reviewer whatever `entered`
        // says, so it is left as it was and the latch holds.
        assert!(router.standing.entered && router.standing.escalated);
    }

    #[test]
    fn escalation_stands_in_plan_mode_until_the_phase_changes() {
        let mut router = router();
        let proposal = router.propose_plan_mode(true).unwrap();
        router.commit(proposal).unwrap();
        let proposal = router.propose_escalation(None).unwrap();
        assert_eq!(proposal.transition().unwrap().to_profile, "claude");
        router.commit(proposal).unwrap();
        assert_eq!(router.phase(), MacroPhase::Review);
        // Plan-mode rounds do not pull the planner back.
        for _ in 0..3 {
            assert!(observe(&mut router, planning(Phase::Locate)).is_none());
            assert_eq!(router.active_profile_name(), "claude");
        }
        assert_eq!(router.profile_switches(), 1);

        // So does a stall escalation.
        let mut router = self::router();
        let proposal = router.propose_plan_mode(true).unwrap();
        router.commit(proposal).unwrap();
        let stalled = RoundSignal {
            stall_recoveries: 2,
            ..Default::default()
        };
        assert!(observe(&mut router, stalled).is_some());
        for _ in 0..3 {
            assert!(observe(&mut router, planning(Phase::Locate)).is_none());
            assert_eq!(router.active_profile_name(), "claude");
        }
        assert_eq!(router.profile_switches(), 1);

        // Leaving plan mode is a phase change, and the way back to the
        // implementer.
        let proposal = router.propose_plan_mode(false).unwrap();
        assert_eq!(proposal.transition().unwrap().to_model, "qwen4-35b-a3b");
        router.commit(proposal).unwrap();
        assert!(!router.standing.escalated);
        assert_eq!(router.phase(), MacroPhase::Implement);
    }

    #[test]
    fn an_explicit_model_stands_in_implement_until_the_next_phase() {
        let mut router = router();
        observe(&mut router, implementing()).expect("to the implementer");
        router.sync_external_model("my-own-model".into());
        for _ in 0..3 {
            assert!(observe(&mut router, planning(Phase::Verify)).is_none());
            assert_eq!(router.active_model(), "my-own-model");
        }
        assert_eq!(router.model_swaps(), 1, "no swap back to the implementer");

        // A model chosen before the first round also outlives it.
        let mut fresh = self::router();
        fresh.sync_external_model("my-own-model".into());
        assert!(observe(&mut fresh, planning(Phase::Locate)).is_none());
        assert_eq!(fresh.active_model(), "my-own-model");
        // Until the phase changes.
        let transition = observe(&mut fresh, implementing()).expect("implementer");
        assert_eq!(transition.from_model, "my-own-model");
        assert_eq!(transition.to_model, "qwen4-35b-a3b");
    }

    #[test]
    fn a_model_chosen_at_the_start_is_not_routed_away_from() {
        let (local, profiles) = local_and_cloud_profiles();
        let mut chosen = ProfileOverrides::default();
        chosen.set_model("my-own-model").unwrap();
        let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles.clone())
            .starting_on_chosen_model(&chosen, "my-own-model");
        assert_eq!(router.active_model(), "my-own-model");
        assert!(observe(&mut router, planning(Phase::Locate)).is_none());
        // Until the phase changes.
        let transition = observe(&mut router, implementing()).expect("implementer");
        assert_eq!(transition.from_model, "my-own-model");

        // No choice, no change: the planner applies from the first round.
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles)
            .starting_on_chosen_model(&ProfileOverrides::default(), "qwen4-27b");
        assert_eq!(router.active_model(), "qwen4-27b");
        assert!(observe(&mut router, planning(Phase::Locate)).is_none());
        assert_eq!(router.model_swaps(), 0);
    }

    #[test]
    fn model_ids_compare_exactly() {
        let (mut local, profiles) = local_and_cloud_profiles();
        local.routing.planner = Some(RoleTarget {
            profile: None,
            model: Some("Qwen4-27B".into()),
        });
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles);
        let transition = observe(&mut router, planning(Phase::Locate));
        assert_eq!(
            transition
                .expect("a different ID is a different model")
                .to_model,
            "Qwen4-27B"
        );
    }

    #[test]
    fn a_stale_proposal_is_refused_and_changes_nothing() {
        let mut router = router();
        let stale = router.propose_round(implementing()).unwrap();
        // The user chose a model while the switch was being applied.
        router.sync_external_model("my-own-model".into());
        let error = router.commit(stale).unwrap_err();
        assert!(error.to_string().contains("stale"), "{error:#}");
        assert_eq!(router.active_model(), "my-own-model");
        assert_eq!(router.phase(), MacroPhase::Plan);
        assert_eq!(router.model_swaps(), 0);
        // Two proposals from one state: only the first can commit.
        let first = router.propose_round(implementing()).unwrap();
        let second = router.propose_round(implementing()).unwrap();
        router.commit(first).unwrap();
        assert!(router.commit(second).is_err());
    }

    #[test]
    fn leaving_the_reviewer_returns_home_even_without_a_planner_or_implementer() {
        let (mut local, profiles) = local_and_cloud_profiles();
        local.routing.planner = None;
        local.routing.implementer = None;
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles);
        let proposal = router.propose_escalation(None).unwrap();
        router.commit(proposal).unwrap();
        assert_eq!(router.active_profile_name(), "claude");

        // `/plan on` then `/plan off` ends on the home model again.
        let proposal = router.propose_plan_mode(true).unwrap();
        router.commit(proposal).unwrap();
        let proposal = router.propose_plan_mode(false).unwrap();
        let transition = proposal
            .transition()
            .cloned()
            .expect("back to the home model");
        assert_eq!(transition.to_profile, "local");
        assert_eq!(transition.to_model, "qwen4-27b");
        router.commit(proposal).unwrap();

        // So does a new conversation.
        let proposal = router.propose_escalation(None).unwrap();
        router.commit(proposal).unwrap();
        router.reset_for_new_conversation();
        let transition = observe(&mut router, planning(Phase::Locate)).expect("home again");
        assert_eq!(transition.to_profile, "local");
        assert_eq!(router.active_profile_name(), "local");
    }

    #[test]
    fn an_explicit_profile_stands_even_when_it_configures_a_planner() {
        let (local, profiles) = local_and_cloud_profiles();
        let mut router = MacroPhaseRouter::new(
            "claude".into(),
            profiles["claude"].clone(),
            profiles.clone(),
        );
        // `/profile local`: the user's own choice of profile, whose planner
        // model differs from the profile's model.
        let mut chosen = local.clone();
        chosen.model = "profile-model".into();
        router.sync_external_profile_switch("local".into(), chosen);
        for _ in 0..3 {
            assert!(observe(&mut router, planning(Phase::Locate)).is_none());
            assert_eq!(router.active_model(), "profile-model");
        }
        // Its roles take over at the next phase.
        let transition = observe(&mut router, implementing()).expect("implementer");
        assert_eq!(transition.to_model, "qwen4-35b-a3b");
    }

    /// An admission that refuses the profile `claude`, as a session with a cost
    /// cap would for a target that has no price.
    fn refusing_claude() -> Admission {
        Admission::new(|name: &str, _: &Profile, _: bool| {
            anyhow::ensure!(
                name != "claude",
                "max_cost_usd is set but 'claude' has no pricing"
            );
            Ok(())
        })
    }

    #[test]
    fn the_role_table_reports_the_admissions_own_refusal() {
        let (mut local, profiles) = local_and_cloud_profiles();
        local.routing = RoleRouting {
            planner: Some(RoleTarget::parse("claude/").unwrap()),
            reviewer: Some(RoleTarget::parse("ghost/").unwrap()),
            escalate_on_stall: true,
            ..RoleRouting::default()
        };
        let router = MacroPhaseRouter::new("local".into(), local, profiles)
            .with_admission(refusing_claude());
        let table = router.role_table();
        assert!(table.escalate_on_stall);
        let planner = &table.rows[0];
        assert_eq!(planner.resolved.as_ref().unwrap().profile, "claude");
        assert_eq!(
            planner.refusal.as_deref(),
            Some("max_cost_usd is set but 'claude' has no pricing")
        );
        assert!(table.rows[1].target.is_none() && table.rows[1].refusal.is_none());
        let reviewer = &table.rows[2];
        assert!(reviewer.resolved.is_none());
        assert!(reviewer.refusal.as_ref().unwrap().contains("ghost"));
    }

    #[test]
    fn a_target_the_session_would_refuse_is_never_proposed() {
        // Failover: the only fallback is refused, so the failure ends the run
        // instead of moving the agent where the session cannot follow.
        let router = failing_over_router().with_admission(refusing_claude());
        let error = router
            .propose_fallback(&anyhow::anyhow!("HTTP 503"))
            .unwrap_err();
        // ...and the error says why none was used, rather than nothing.
        let said = format!("{error:#}");
        assert!(
            said.contains("claude") && said.contains("no pricing"),
            "{said}"
        );
        // A chain goes on to the next admitted target.
        let (mut local, mut profiles) = local_and_cloud_profiles();
        local.fallback = vec![
            RoleTarget {
                profile: Some("claude".into()),
                model: None,
            },
            RoleTarget {
                profile: None,
                model: Some("backup".into()),
            },
        ];
        profiles.insert("local".into(), local.clone());
        let router = MacroPhaseRouter::new("local".into(), local, profiles)
            .with_admission(refusing_claude());
        let proposal = router
            .propose_fallback(&anyhow::anyhow!("HTTP 503"))
            .unwrap()
            .expect("the second target");
        assert_eq!(proposal.transition().unwrap().to_model, "backup");
    }

    #[test]
    fn a_role_that_is_refused_leaves_the_session_where_it_is_and_says_why() {
        let (mut local, mut profiles) = local_and_cloud_profiles();
        local.routing.planner = Some(RoleTarget {
            profile: Some("claude".into()),
            model: None,
        });
        profiles.insert("local".into(), local.clone());
        let router = MacroPhaseRouter::new("local".into(), local, profiles)
            .with_admission(refusing_claude());
        // The planner is `claude`: no move, and the notice says why.
        let proposal = router.propose_plan_mode(true).unwrap();
        assert!(proposal.transition().is_none());
        assert!(proposal.notice().unwrap().contains("no pricing"));
        // The reviewer is `claude` too: `/escalate` is an error naming the reason.
        let error = router.propose_escalation(None).unwrap_err();
        assert!(format!("{error:#}").contains("no pricing"), "{error:#}");
        let proposal = router.propose_escalation(Some("local")).unwrap();
        assert!(proposal.transition().is_none());
    }

    #[test]
    fn a_refused_phase_role_in_a_run_is_said_not_overwritten() {
        let (mut local, mut profiles) = local_and_cloud_profiles();
        local.routing.implementer = Some(RoleTarget {
            profile: Some("claude".into()),
            model: None,
        });
        profiles.insert("local".into(), local.clone());
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles)
            .with_admission(refusing_claude());
        let first = router.propose_round(planning(Phase::Diagnose)).unwrap();
        router.commit(first).unwrap();
        let proposal = router.propose_round(implementing()).unwrap();
        assert!(proposal.transition().is_none());
        assert!(
            proposal
                .notice()
                .is_some_and(|said| said.contains("no pricing")),
            "{:?}",
            proposal.notice()
        );
    }

    #[test]
    fn a_notice_is_joined_to_a_refusal_never_replacing_it() {
        let proposal = RouteProposal {
            next: router().standing,
            transition: None,
            notice: Some("first".into()),
            failed: None,
            generation: 0,
        };
        let joined = proposal.with_notice(Some("second".into()));
        assert_eq!(joined.notice(), Some("first\nsecond"));
        assert_eq!(joined.with_notice(None).notice(), Some("first\nsecond"));
    }

    #[test]
    fn a_refused_stall_escalation_does_not_latch_and_escalate_still_says_why() {
        let mut router = router().with_admission(refusing_claude());
        let stalled = RoundSignal {
            tool_phase: Phase::Diagnose,
            stall_recoveries: 2,
            ..Default::default()
        };
        let proposal = router.propose_round(stalled).unwrap();
        assert!(proposal.transition().is_none());
        assert!(proposal.notice().unwrap().contains("no pricing"));
        router.commit(proposal).unwrap();
        assert!(!router.standing.escalated);
        let error = router.propose_escalation(None).unwrap_err();
        assert!(format!("{error:#}").contains("no pricing"), "{error:#}");
    }

    #[test]
    fn a_refused_stall_escalation_is_said_once_per_stall() {
        let mut router = router().with_admission(refusing_claude());
        let round = |stall_recoveries| RoundSignal {
            tool_phase: Phase::Diagnose,
            stall_recoveries,
            ..Default::default()
        };
        let said = |router: &mut MacroPhaseRouter, stall_recoveries| {
            let proposal = router.propose_round(round(stall_recoveries)).unwrap();
            let said = proposal.notice().is_some();
            router.commit(proposal).unwrap();
            said
        };
        assert!(said(&mut router, 2), "the first refusal is said");
        assert!(!said(&mut router, 2), "the same stall is not said again");
        assert!(!said(&mut router, 3));
        assert!(
            !said(&mut router, 0),
            "a round that is not stalled says nothing"
        );
        assert!(said(&mut router, 2), "a new stall is said again");
        assert!(!router.standing.escalated);
    }

    #[test]
    fn the_router_follows_the_agent_to_an_endpoint_the_session_moved_it_to() {
        let mut router = router();
        let mut running = router.home_profile.clone();
        assert!(router.on_active_endpoint("local", &running));
        running.base_url = "http://127.0.0.1:7/v1".into();
        assert!(!router.on_active_endpoint("local", &running));
        router.sync_external_endpoint(&running.base_url, running.api);
        assert!(router.on_active_endpoint("local", &running));
        // The config's own copy is now the one that looks like a move.
        assert!(!router.on_active_endpoint("local", &router.home_profile));
    }

    fn with_routing(router: &MacroPhaseRouter, edit: impl FnOnce(&mut RoleRouting)) -> RoleRouting {
        let mut routing = router.routing().clone();
        edit(&mut routing);
        routing
    }

    #[test]
    fn a_routing_change_keeps_the_users_model_unless_it_moves_the_active_role() {
        let (local, profiles) = local_and_cloud_profiles();
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles);
        // The user chose a model in the planning phase: it stands.
        router.sync_external_model("chosen".into());
        let stands = |router: &MacroPhaseRouter| {
            router
                .propose_round(planning(Phase::Locate))
                .unwrap()
                .transition()
                .is_none()
        };
        assert!(stands(&router));
        // `/routing stall off`: no role changed.
        let routing = with_routing(&router, |r| r.escalate_on_stall = false);
        router.sync_external_routing(&routing);
        assert!(stands(&router));
        // A role that is not the active phase's.
        let routing = with_routing(&router, |r| r.implementer = None);
        router.sync_external_routing(&routing);
        assert!(stands(&router));
        // The planner is the active role: its new target is taken.
        let routing = with_routing(&router, |r| {
            r.planner = Some(RoleTarget::parse("claude/").unwrap());
        });
        router.sync_external_routing(&routing);
        let proposal = router.propose_round(planning(Phase::Locate)).unwrap();
        assert_eq!(proposal.transition().unwrap().to_profile, "claude");
    }

    #[test]
    fn setting_a_role_target_again_forgives_its_earlier_failure() {
        let mut router = failing_over_router();
        fail_over(&mut router);
        // The planner's target failed and is not returned to.
        router.sync_external_model("chosen".into());
        let routing = with_routing(&router, |r| {
            r.reviewer = Some(RoleTarget::parse("claude/").unwrap());
        });
        router.sync_external_routing(&routing);
        let planner_only = |router: &MacroPhaseRouter| {
            router
                .propose_round(planning(Phase::Locate))
                .unwrap()
                .transition()
                .map(|t| t.to_model.clone())
        };
        assert_eq!(planner_only(&router), None);
        // Setting the planner (to the same place, spelled out) is a choice.
        let routing = with_routing(&router, |r| {
            r.planner = Some(RoleTarget::parse("local/qwen4-27b").unwrap());
        });
        router.sync_external_routing(&routing);
        assert_eq!(planner_only(&router).as_deref(), Some("qwen4-27b"));
    }
}
