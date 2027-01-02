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

mod propose;
mod sync;
mod table;

pub use table::{RoleResolved, RoleRow, RoleTable};

use super::workflow::AutomatedPlanWorkflow;
use anyhow::{Result, ensure};
use builder_config::{Admission, Profile, ProfileOverrides, RoleRouting};
use builder_core::domain::research::Phase;
pub use builder_core::domain::routing::{MacroPhase, RoutingRecord};
use std::collections::{BTreeMap, BTreeSet};

/// Why a [`RouteTransition`] was triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionReason {
    PlanModeEntered,
    PlanModeExited,
    PlanningStarted,
    ImplementationEntered,
    AutoReviewStarted,
    ReviewReworkRequested,
    StallEscalation,
    ManualEscalation,
    Failover,
    /// The first round of a resumed session takes up the phase it was in.
    Resumed,
    /// An automated workflow ended on the reviewer: the next request is the
    /// implementer's again.
    WorkflowEnded,
}

impl TransitionReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::PlanModeEntered => "entered /plan mode",
            Self::PlanModeExited => "exited /plan mode",
            Self::PlanningStarted => "planning phase",
            Self::ImplementationEntered => "a todo list or a change started implementation",
            Self::AutoReviewStarted => "automated review",
            Self::ReviewReworkRequested => "the reviewer asked for changes",
            Self::StallEscalation => "repeated stall recovery",
            Self::ManualEscalation => "manual /escalate",
            Self::Failover => "provider kept failing (failover)",
            Self::Resumed => "resumed where the session left off",
            Self::WorkflowEnded => "the automated review is over",
        }
    }

    /// Whether the round cannot go on without the switch: a planner asked to
    /// edit is refused until implementation starts, and an automated
    /// workflow's stage is the other model's. Such a switch waits for the
    /// subagents holding the endpoint rather than being put off.
    pub fn must_happen(self) -> bool {
        matches!(
            self,
            Self::ImplementationEntered | Self::AutoReviewStarted | Self::ReviewReworkRequested
        )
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
    /// the same endpoint keeps `current` and swaps its model, with that
    /// model's own entry in `models` laid over it (its window, output budget
    /// and sampling win over what the session carried from the model before);
    /// another endpoint takes the target profile whole. The terminal's
    /// [`Agent::apply_transition`] and the remote `escalate` both read the
    /// rule here.
    ///
    /// [`Agent::apply_transition`]: crate::agent::Agent::apply_transition
    pub fn resulting_profile(&self, current: &Profile) -> Profile {
        if self.same_endpoint {
            current.effective_for_model(&self.to_model)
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
    /// The user asked for a review with `/escalate`: the session is on the
    /// reviewer to review the work, not because a stall handed a stuck
    /// implementation over. Ends when the user leaves the phase; the reviewer
    /// makes the changes it finds needed itself.
    reviewing: bool,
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
    /// The user took the session somewhere an automated workflow does not
    /// go on from (`/plan`, `/escalate`): committing ends it.
    ends_workflow: bool,
    /// The router's [`review_profile`](MacroPhaseRouter::review_profile) once
    /// this is committed.
    review_profile: Option<String>,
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

    /// End the automated workflow when this is committed.
    fn ending_workflow(mut self) -> Self {
        self.ends_workflow = true;
        self
    }

    /// Review on `profile`, the one `/escalate <profile>` named, or on the
    /// configured reviewer when `None`.
    fn reviewing_on(mut self, profile: Option<&str>) -> Self {
        self.review_profile = profile.map(str::to_owned);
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
    active_endpoint_key: String,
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
    /// to the reviewer; the stall count starts from there. Kept here,
    /// not in a run, because the session stays on the reviewer when a run is
    /// interrupted and `/retry` starts another.
    stall_handoff: usize,
    /// Whether a session may start on a target at all (see
    /// [`Self::with_admission`]); every move the router proposes passes it.
    admission: Option<Admission>,
    /// The `/plan execute --auto` workflow driving the phases, kept here and
    /// not in a run so that a paused turn goes on in the same stage on
    /// `/retry`, and a resumed session from its record.
    workflow: Option<AutomatedPlanWorkflow>,
    /// Restored from a record and not yet routed: the first round takes up
    /// the saved phase ([`TransitionReason::Resumed`]).
    resumed: bool,
    /// The profile `/escalate <profile>` named: the review it asked for runs
    /// there, a resumed one included, rather than on the configured reviewer.
    /// Read only while that review lasts ([`Standing::reviewing`]).
    review_profile: Option<String>,
    /// The phase's role waits for a run to take it up
    /// ([`Self::leave_role_to_next_run`]).
    role_pending: bool,
    /// The model the user last chose, and that choice once a phase has taken
    /// its role's model over it ([`RoutingRecord::superseded_model`]).
    chosen_model: Option<String>,
    superseded_model: Option<String>,
}

impl MacroPhaseRouter {
    pub fn new(
        home_profile_name: String,
        home_profile: Profile,
        available_profiles: BTreeMap<String, Profile>,
    ) -> Self {
        let active_model = home_profile.model.clone();
        let active_endpoint_key = home_profile.endpoint_key();
        Self {
            active_profile_name: home_profile_name.clone(),
            home_profile_name,
            standing: Standing {
                phase: Self::starting_phase(&home_profile, false),
                plan_mode: false,
                escalated: false,
                reviewing: false,
                entered: false,
                refusal_told: false,
            },
            home_profile,
            available_profiles,
            active_model,
            active_endpoint_key,
            generation: 0,
            model_swaps: 0,
            profile_switches: 0,
            unavailable: BTreeSet::new(),
            stall_handoff: 0,
            admission: None,
            workflow: None,
            resumed: false,
            review_profile: None,
            role_pending: false,
            chosen_model: None,
            superseded_model: None,
        }
    }

    /// Where the session stands, for its record.
    pub fn record(&self) -> RoutingRecord {
        let Standing {
            phase,
            plan_mode,
            escalated,
            reviewing,
            ..
        } = self.standing;
        RoutingRecord {
            home: Some(self.home_profile_name.clone()),
            phase,
            plan_mode,
            escalated,
            reviewing,
            review_profile: self.review_profile().map(str::to_owned),
            role_pending: self.role_pending,
            stall_handoff: self.stall_handoff,
            workflow: self
                .workflow
                .as_ref()
                .and_then(AutomatedPlanWorkflow::record),
            unavailable: self.unavailable.iter().cloned().collect(),
            home_model: self.changed_home_model(),
            superseded_model: self.superseded_model.clone(),
        }
    }

    /// The home profile's model when the session is away from it and that is
    /// not the model the configuration gives it.
    fn changed_home_model(&self) -> Option<String> {
        let model = &self.home_profile.model;
        let configured = self.available_profiles.get(&self.home_profile_name)?;
        (self.active_profile_name != self.home_profile_name && configured.model != *model)
            .then(|| model.clone())
    }

    /// Stand where `saved` says a session stood when it was last saved: its
    /// phase, `/plan`, an escalation and an automated workflow. The agent of a
    /// resumed session starts on the session's own profile, so the phase's
    /// target is resolved again on the next round; a model the session chose
    /// ([`Self::starting_on_chosen_model`]) still stands. Call it on a router
    /// that has not routed yet.
    ///
    /// A session a routed move left on another profile (the reviewer's, say)
    /// is routed by the roles of the profile it came from, `saved.home`, as it
    /// was before the process ended: that profile is the router's home again,
    /// and the profile the session is on stays the active one. A home config
    /// no longer has leaves the router on the session's profile.
    ///
    /// A review `/escalate <profile>` asked for goes back to that profile, and
    /// a review takes the reviewer again even where the session chose a model
    /// ([`Self::starting_on_chosen_model`]): the escalation was the later
    /// choice; so does a phase set between runs
    /// ([`RoutingRecord::role_pending`]) with its role. A phase whose role the
    /// profile no longer names resumes as
    /// implementation, and a workflow without a reviewer to review with goes
    /// on implementing: the record is from when the profile said otherwise.
    ///
    /// A phase that had taken its role's model over an earlier choice takes it
    /// again, unless the session's choice has changed since. What kept failing
    /// is still not returned to.
    pub fn restore(&mut self, saved: &RoutingRecord) {
        if let Some(home) = &saved.home
            && *home != self.home_profile_name
            && let Some(profile) = self.available_profiles.get(home)
        {
            self.home_profile = match &saved.home_model {
                Some(model) => profile.effective_for_model(model),
                None => profile.clone(),
            };
            self.home_profile_name.clone_from(home);
        }
        self.unavailable.extend(saved.unavailable.iter().cloned());
        self.superseded_model.clone_from(&saved.superseded_model);
        let superseded =
            saved.superseded_model.is_some() && saved.superseded_model == self.chosen_model;
        let routing = &self.home_profile.routing;
        let has_reviewer = routing.reviewer.is_some();
        let review_profile = saved.review_profile.clone().filter(|name| {
            saved.phase == MacroPhase::Review
                && saved.reviewing
                && self.available_profiles.contains_key(name)
        });
        let phase = match saved.phase {
            MacroPhase::Plan if !saved.plan_mode && routing.planner.is_none() => {
                MacroPhase::Implement
            }
            MacroPhase::Review if !has_reviewer && review_profile.is_none() => {
                MacroPhase::Implement
            }
            phase => phase,
        };
        let reviewing = phase == MacroPhase::Review;
        self.review_profile = review_profile;
        self.generation += 1;
        self.standing = Standing {
            phase,
            plan_mode: saved.plan_mode,
            escalated: saved.escalated && reviewing,
            reviewing: saved.reviewing && reviewing,
            entered: self.standing.entered && !reviewing && !saved.role_pending && !superseded,
            refusal_told: false,
        };
        self.role_pending = saved.role_pending;
        self.stall_handoff = saved.stall_handoff;
        self.workflow = saved.workflow.map(|workflow| {
            AutomatedPlanWorkflow::resume(if has_reviewer {
                workflow
            } else {
                AutomatedPlanWorkflow::without_reviewer(workflow)
            })
        });
        self.resumed = true;
    }

    /// Resume implementing a session saved before its routing was kept,
    /// whose journal shows its implementation started
    /// ([`crate::agent::implementation_started`]): a session never goes back
    /// to planning by itself, so that is where it was left. The first round
    /// takes up implementation ([`TransitionReason::Resumed`]).
    pub fn restore_implementing(&mut self) {
        self.restore(&RoutingRecord {
            phase: MacroPhase::Implement,
            ..RoutingRecord::default()
        });
    }

    /// The phase was set on a session no run is on: its role is taken up by
    /// the next run, from the record ([`RoutingRecord::role_pending`]).
    pub fn leave_role_to_next_run(&mut self) {
        self.generation += 1;
        self.standing.entered = false;
        self.role_pending = true;
    }

    /// The automated workflow in progress, if any.
    pub fn workflow(&self) -> Option<&AutomatedPlanWorkflow> {
        self.workflow.as_ref()
    }

    pub fn workflow_mut(&mut self) -> Option<&mut AutomatedPlanWorkflow> {
        self.workflow.as_mut()
    }

    /// Start `/plan execute --auto`'s workflow; it lasts until the turn it
    /// drives ends or the user leaves it ([`Self::end_workflow`]).
    pub fn start_workflow(&mut self, workflow: AutomatedPlanWorkflow) {
        self.workflow = Some(workflow);
    }

    /// End the automated workflow: its turn finished, or the user cancelled,
    /// rewound or cleared it.
    pub fn end_workflow(&mut self) {
        self.workflow = None;
    }

    /// Never propose a move that `admission` refuses: a target the session
    /// would refuse to start on (a reference that does not resolve) is skipped, so the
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

    /// Whether the user asked for a review (`/escalate`) and the session is
    /// still on it. A stall escalation is not one: it hands a stalled
    /// implementation to the reviewer to move it along.
    pub fn reviewing(&self) -> bool {
        self.standing.reviewing
    }

    /// The profile the review `/escalate <profile>` asked for runs on, while
    /// it lasts; `None` for one on the configured reviewer, or no review.
    pub fn review_profile(&self) -> Option<&str> {
        self.review_profile
            .as_deref()
            .filter(|_| self.standing.reviewing)
    }

    pub fn active_profile_name(&self) -> &str {
        &self.active_profile_name
    }

    /// The profile whose roles route the session: the one the user chose,
    /// which a routed move to another profile leaves as it is.
    pub fn home_profile_name(&self) -> &str {
        &self.home_profile_name
    }

    /// Whether a role's target has the agent on another profile than
    /// [`Self::home_profile_name`]. The session follows such a move
    /// ([`crate::session::Session::move_to`]), so its own profile may be the
    /// one the agent is on.
    pub fn is_away_from_home(&self) -> bool {
        self.active_profile_name != self.home_profile_name
    }

    pub fn active_model(&self) -> &str {
        &self.active_model
    }

    /// The model [`Self::home_profile_name`] runs, which is not the active
    /// model while a role's target has the agent on another one.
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

    /// The journal length from which the stall count starts: where a
    /// stall escalation handed the conversation over, or `0`.
    pub fn stall_handoff(&self) -> usize {
        self.stall_handoff
    }

    /// Record that a stall escalation has just handed the conversation, whose
    /// journal is `journal_len` messages long, to the reviewer.
    pub fn record_stall_handoff(&mut self, journal_len: usize) {
        self.stall_handoff = journal_len;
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
        // A phase that begins takes its role's model over the user's choice
        // in the one before.
        if proposal.next.entered
            && (proposal.next.phase != self.standing.phase || !self.standing.entered)
        {
            self.superseded_model.clone_from(&self.chosen_model);
        }
        self.standing = proposal.next;
        self.role_pending = false;
        self.review_profile = proposal.review_profile;
        self.unavailable.extend(proposal.failed);
        self.resumed = false;
        if proposal.ends_workflow {
            self.workflow = None;
        }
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
        self.active_endpoint_key = target.endpoint_key();
        Ok(())
    }

    /// Whether `profile`, named `name`, is on the endpoint the agent is on:
    /// the same profile name and canonical [`Profile::endpoint_key`]. The
    /// `same_endpoint` of a switch to it.
    pub fn on_active_endpoint(&self, name: &str, profile: &Profile) -> bool {
        !self.is_cross_profile(name, profile)
    }

    pub(super) fn is_cross_profile(&self, profile_name: &str, profile: &Profile) -> bool {
        profile_name != self.active_profile_name
            || profile.endpoint_key() != self.active_endpoint_key
    }
}

#[cfg(test)]
mod tests;
