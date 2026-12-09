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
//!    `profiles.claude`) with **zero local VRAM swaps**, either explicitly via
//!    `/escalate` or automatically on repeated stall recovery when
//!    `escalate_on_stall = true`.

use anyhow::{Result, bail, ensure};
use builder_core::{
    config::{Api, Profile, RoleRouting, RoleTarget},
    protocol::{Message, Role},
    research::Phase,
    store::ToolOutcome,
};
use builder_tools::{Action, Risk};
use std::collections::{BTreeMap, HashMap};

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
        }
    }
}

/// Concrete resolved profile/model target for a macro phase.
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    pub profile_name: String,
    pub profile: Profile,
    /// True when targeting a different profile/endpoint (e.g. local → cloud API),
    /// requiring zero local VRAM swaps.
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
    /// True when switching models on the same local endpoint (triggers 1 local VRAM swap).
    /// False when switching to a different profile/endpoint (0 local VRAM swaps).
    pub local_vram_swap: bool,
    pub reason: TransitionReason,
}

/// Durable round signals inspected by [`MacroPhaseRouter::observe_round`].
#[derive(Debug, Clone)]
pub struct RoundSignal {
    pub tool_phase: Phase,
    pub has_todo_list: bool,
    pub has_implementation_activity: bool,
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
            has_implementation_activity: false,
            stall_recoveries: 0,
            failure_recoveries: 0,
        }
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
    phase: MacroPhase,
    plan_mode: bool,
    escalated: bool,
    local_swaps: usize,
    cloud_switches: usize,
}

impl MacroPhaseRouter {
    pub fn new(
        home_profile_name: String,
        home_profile: Profile,
        available_profiles: BTreeMap<String, Profile>,
    ) -> Self {
        let initial_phase = if home_profile.routing.planner.is_some() {
            MacroPhase::Plan
        } else {
            MacroPhase::Implement
        };
        let active_model = home_profile.model.clone();
        let active_base_url = home_profile.base_url.clone();
        let active_api = home_profile.api;
        Self {
            active_profile_name: home_profile_name.clone(),
            home_profile_name,
            home_profile,
            available_profiles,
            active_model,
            active_base_url,
            active_api,
            phase: initial_phase,
            plan_mode: false,
            escalated: false,
            local_swaps: 0,
            cloud_switches: 0,
        }
    }

    pub fn routing(&self) -> &RoleRouting {
        &self.home_profile.routing
    }

    pub fn is_configured(&self) -> bool {
        self.home_profile.routing.is_configured()
    }

    pub fn phase(&self) -> MacroPhase {
        self.phase
    }

    pub fn plan_mode(&self) -> bool {
        self.plan_mode
    }

    pub fn active_profile_name(&self) -> &str {
        &self.active_profile_name
    }

    pub fn active_model(&self) -> &str {
        &self.active_model
    }

    pub fn local_swaps(&self) -> usize {
        self.local_swaps
    }

    pub fn cloud_switches(&self) -> usize {
        self.cloud_switches
    }

    pub fn escalated(&self) -> bool {
        self.escalated
    }

    pub fn refresh_profiles(&mut self, profiles: BTreeMap<String, Profile>) {
        self.available_profiles = profiles;
    }

    /// Synchronize router state after an explicit user `/profile <name>` switch.
    pub fn sync_external_profile_switch(&mut self, profile_name: String, profile: Profile) {
        self.home_profile_name = profile_name.clone();
        self.home_profile = profile.clone();
        self.active_profile_name = profile_name;
        self.active_model = profile.model;
        self.active_base_url = profile.base_url;
        self.active_api = profile.api;
        self.escalated = false;
        self.phase = if self.plan_mode || self.home_profile.routing.planner.is_some() {
            MacroPhase::Plan
        } else {
            MacroPhase::Implement
        };
    }

    /// Synchronize router state after an explicit user `/model <id>` switch.
    pub fn sync_external_model(&mut self, model: String) {
        self.active_model = model.clone();
        if self.active_profile_name == self.home_profile_name {
            self.home_profile.model = model;
        }
    }

    /// Reset macro-phase state when starting a fresh conversation (`/clear`).
    pub fn reset_for_new_conversation(&mut self) {
        self.escalated = false;
        self.phase = if self.plan_mode || self.home_profile.routing.planner.is_some() {
            MacroPhase::Plan
        } else {
            MacroPhase::Implement
        };
    }

    /// Toggle interactive `/plan` mode.
    ///
    /// - Entering `/plan on` moves into [`MacroPhase::Plan`] (and switches to
    ///   `routing.planner` if configured).
    /// - Exiting `/plan off` (or `/plan execute`) transitions directly to
    ///   [`MacroPhase::Implement`] (single swap to `routing.implementer`).
    pub fn set_plan_mode(&mut self, enabled: bool) -> Result<Option<RouteTransition>> {
        self.plan_mode = enabled;
        if enabled {
            self.escalated = false;
            self.phase = MacroPhase::Plan;
            if let Some(target) = self.resolve_role(MacroPhase::Plan)? {
                return Ok(self.commit_target(
                    MacroPhase::Plan,
                    target,
                    TransitionReason::PlanModeEntered,
                ));
            }
            return Ok(None);
        }

        // Exiting plan mode: seamlessly transition to implementation mode!
        if self.phase != MacroPhase::Implement {
            if let Some(target) = self.resolve_role(MacroPhase::Implement)? {
                return Ok(self.commit_target(
                    MacroPhase::Implement,
                    target,
                    TransitionReason::PlanModeExited,
                ));
            }
            self.phase = MacroPhase::Implement;
        }
        Ok(None)
    }

    /// Explicitly escalate to the configured `reviewer` role (or an explicitly
    /// named profile). Cross-profile escalations incur **zero local VRAM swaps**.
    pub fn escalate(&mut self, explicit_profile: Option<&str>) -> Result<RouteTransition> {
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
        self.escalated = true;
        if let Some(transition) = self.commit_target(
            MacroPhase::Review,
            target.clone(),
            TransitionReason::ManualEscalation,
        ) {
            return Ok(transition);
        }
        Ok(RouteTransition {
            from_phase: self.phase,
            to_phase: MacroPhase::Review,
            from_profile: self.active_profile_name.clone(),
            from_model: self.active_model.clone(),
            to_profile: target.profile_name,
            to_model: target.profile.model.clone(),
            target_profile: target.profile,
            local_vram_swap: false,
            reason: TransitionReason::ManualEscalation,
        })
    }

    /// Observe durable round state and decide whether to stay sticky (returns
    /// `Ok(None)`) or perform a macro-phase transition.
    pub fn observe_round(&mut self, signal: RoundSignal) -> Result<Option<RouteTransition>> {
        if !self.is_configured() {
            return Ok(None);
        }

        // Optional automatic cloud escalation on repeated stall recovery.
        if self.home_profile.routing.escalate_on_stall
            && !self.escalated
            && self.home_profile.routing.reviewer.is_some()
            && (signal.stall_recoveries >= 2 || signal.failure_recoveries >= 2)
            && let Some(target) = self.resolve_role(MacroPhase::Review)?
        {
            self.escalated = true;
            return Ok(self.commit_target(
                MacroPhase::Review,
                target,
                TransitionReason::StallEscalation,
            ));
        }

        // Interactive /plan mode pins the router to MacroPhase::Plan.
        if self.plan_mode {
            if let Some(target) = self.resolve_role(MacroPhase::Plan)? {
                return Ok(self.commit_target(
                    MacroPhase::Plan,
                    target,
                    TransitionReason::PlanningStarted,
                ));
            }
            return Ok(None);
        }

        match self.phase {
            // Once escalated to reviewer, stay sticky until user switches back.
            MacroPhase::Review => Ok(None),
            // Sticky invariant: once in Implement, NEVER swap back to Plan!
            MacroPhase::Implement => {
                if let Some(target) = self.resolve_role(MacroPhase::Implement)? {
                    return Ok(self.commit_target(
                        MacroPhase::Implement,
                        target,
                        TransitionReason::ImplementationEntered,
                    ));
                }
                Ok(None)
            }
            MacroPhase::Plan => {
                let entering_implement = signal.has_todo_list
                    || signal.has_implementation_activity
                    || matches!(signal.tool_phase, Phase::Implement | Phase::Verify);
                if entering_implement {
                    if let Some(target) = self.resolve_role(MacroPhase::Implement)? {
                        return Ok(self.commit_target(
                            MacroPhase::Implement,
                            target,
                            TransitionReason::ImplementationEntered,
                        ));
                    }
                    self.phase = MacroPhase::Implement;
                    return Ok(None);
                }
                if let Some(target) = self.resolve_role(MacroPhase::Plan)? {
                    return Ok(self.commit_target(
                        MacroPhase::Plan,
                        target,
                        TransitionReason::PlanningStarted,
                    ));
                }
                Ok(None)
            }
        }
    }

    fn resolve_role(&self, phase: MacroPhase) -> Result<Option<ResolvedTarget>> {
        match phase {
            MacroPhase::Plan => match &self.home_profile.routing.planner {
                Some(target) => Ok(Some(self.resolve_target(target)?)),
                None => Ok(None),
            },
            MacroPhase::Implement => match &self.home_profile.routing.implementer {
                Some(target) => Ok(Some(self.resolve_target(target)?)),
                None if self.home_profile.routing.planner.is_some() => {
                    // Return to home profile's default model as implementer.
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
                None => Ok(None),
            },
            MacroPhase::Review => match &self.home_profile.routing.reviewer {
                Some(target) => Ok(Some(self.resolve_target(target)?)),
                None => Ok(None),
            },
        }
    }

    fn resolve_target(&self, target: &RoleTarget) -> Result<ResolvedTarget> {
        let target_profile_name = target.profile.as_deref().unwrap_or(&self.home_profile_name);
        let mut profile = if target_profile_name == self.home_profile_name {
            self.home_profile.clone()
        } else {
            self.available_profiles
                .get(target_profile_name)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Routing target profile '{target_profile_name}' does not exist in config"
                    )
                })?
        };
        if let Some(model) = &target.model {
            profile.model = model.clone();
        }
        profile.validate()?;
        ensure!(
            profile.supports_chat(),
            "Routing target profile '{target_profile_name}' does not support chat"
        );
        let is_cross_profile =
            self.is_cross_profile(target_profile_name, &profile.base_url, profile.api);
        Ok(ResolvedTarget {
            profile_name: target_profile_name.to_owned(),
            profile,
            is_cross_profile,
        })
    }

    fn is_cross_profile(&self, profile_name: &str, base_url: &str, api: Api) -> bool {
        profile_name != self.active_profile_name
            || base_url != self.active_base_url
            || api != self.active_api
    }

    fn commit_target(
        &mut self,
        next_phase: MacroPhase,
        target: ResolvedTarget,
        reason: TransitionReason,
    ) -> Option<RouteTransition> {
        let from_phase = self.phase;
        self.phase = next_phase;
        let same_endpoint = !target.is_cross_profile;
        let same_model = self
            .active_model
            .eq_ignore_ascii_case(&target.profile.model);
        if same_endpoint && same_model {
            return None;
        }
        let from_profile = self.active_profile_name.clone();
        let from_model = self.active_model.clone();
        let local_vram_swap = same_endpoint;
        if local_vram_swap {
            self.local_swaps += 1;
        } else {
            self.cloud_switches += 1;
        }
        self.active_profile_name = target.profile_name.clone();
        self.active_model = target.profile.model.clone();
        self.active_base_url = target.profile.base_url.clone();
        self.active_api = target.profile.api;
        Some(RouteTransition {
            from_phase,
            to_phase: next_phase,
            from_profile,
            from_model,
            to_profile: target.profile_name,
            to_model: target.profile.model.clone(),
            target_profile: target.profile,
            local_vram_swap,
            reason,
        })
    }
}

/// Detect whether the latest user turn already includes write/execute tool
/// activity (ignoring plan-mode guard refusals).
pub(super) fn has_implementation_activity(
    history: &[Message],
    outcomes: &HashMap<String, ToolOutcome>,
) -> bool {
    let start = history
        .iter()
        .rposition(|message| message.role == Role::User)
        .map_or(0, |position| position + 1);
    let results: HashMap<&str, &str> = history[start..]
        .iter()
        .filter_map(|message| {
            message
                .tool_call_id
                .as_deref()
                .map(|id| (id, message.content.as_deref().unwrap_or_default()))
        })
        .collect();
    for message in &history[start..] {
        for call in &message.tool_calls {
            let Some(outcome) = outcomes.get(&call.id) else {
                continue;
            };
            if *outcome == ToolOutcome::Changed {
                return true;
            }
            if results
                .get(call.id.as_str())
                .is_some_and(|text| text.starts_with(super::PLAN_MODE_REFUSAL_PREFIX))
            {
                continue;
            }
            if let Ok(action) = Action::from_call(call)
                && matches!(action.risk(), Risk::Write | Risk::Execute)
            {
                return true;
            }
        }
    }
    false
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

    #[test]
    fn planner_to_implementer_swaps_once_and_stays_sticky() {
        let (local, profiles) = local_and_cloud_profiles();
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles);

        // Discovery rounds stay on planner with 0 swaps (planner is already active).
        assert!(
            router
                .observe_round(RoundSignal {
                    tool_phase: Phase::Locate,
                    ..Default::default()
                })
                .unwrap()
                .is_none()
        );
        assert!(
            router
                .observe_round(RoundSignal {
                    tool_phase: Phase::Diagnose,
                    ..Default::default()
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(router.phase(), MacroPhase::Plan);
        assert_eq!(router.active_model(), "qwen4-27b");
        assert_eq!(router.local_swaps(), 0);

        // Writing a todo plan transitions ONCE to implementer.
        let transition = router
            .observe_round(RoundSignal {
                tool_phase: Phase::Diagnose,
                has_todo_list: true,
                ..Default::default()
            })
            .unwrap()
            .expect("should swap once to implementer");
        assert_eq!(transition.to_phase, MacroPhase::Implement);
        assert_eq!(transition.to_model, "qwen4-35b-a3b");
        assert!(transition.local_vram_swap);
        assert_eq!(router.local_swaps(), 1);

        // Subsequent read/edit/verify rounds NEVER ping-pong back to planner.
        for phase in [
            Phase::Locate,
            Phase::Diagnose,
            Phase::Implement,
            Phase::Verify,
        ] {
            assert!(
                router
                    .observe_round(RoundSignal {
                        tool_phase: phase,
                        has_todo_list: false,
                        has_implementation_activity: false,
                        ..Default::default()
                    })
                    .unwrap()
                    .is_none()
            );
            assert_eq!(router.phase(), MacroPhase::Implement);
            assert_eq!(router.active_model(), "qwen4-35b-a3b");
        }
        assert_eq!(router.local_swaps(), 1);
    }

    #[test]
    fn cloud_escalation_on_stall_performs_zero_local_vram_swaps() {
        let (local, profiles) = local_and_cloud_profiles();
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles);

        // First stall recovery stays local (gives local model a chance).
        assert!(
            router
                .observe_round(RoundSignal {
                    tool_phase: Phase::Diagnose,
                    stall_recoveries: 1,
                    ..Default::default()
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(router.active_profile_name(), "local");
        assert_eq!(router.cloud_switches(), 0);

        // Repeated stall recovery escalates to cloud reviewer with 0 local swaps.
        let transition = router
            .observe_round(RoundSignal {
                tool_phase: Phase::Diagnose,
                stall_recoveries: 2,
                ..Default::default()
            })
            .unwrap()
            .expect("should escalate to cloud reviewer");
        assert_eq!(transition.to_phase, MacroPhase::Review);
        assert_eq!(transition.to_profile, "claude");
        assert_eq!(transition.to_model, "claude-sonnet-4-5");
        assert!(!transition.local_vram_swap);
        assert_eq!(router.local_swaps(), 0);
        assert_eq!(router.cloud_switches(), 1);
        assert!(router.escalated());
    }

    #[test]
    fn plan_mode_pins_planner_and_plan_off_transitions_to_implementer() {
        let (local, profiles) = local_and_cloud_profiles();
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles);

        assert!(router.set_plan_mode(true).unwrap().is_none());
        // Even with todos/activity, plan_mode keeps planner pinned!
        assert!(
            router
                .observe_round(RoundSignal {
                    tool_phase: Phase::Implement,
                    has_todo_list: true,
                    has_implementation_activity: true,
                    ..Default::default()
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(router.phase(), MacroPhase::Plan);
        assert_eq!(router.active_model(), "qwen4-27b");
        assert_eq!(router.local_swaps(), 0);

        // /plan off transitions cleanly to implementer in a single swap.
        let transition = router
            .set_plan_mode(false)
            .unwrap()
            .expect("exiting plan mode should swap to implementer");
        assert_eq!(transition.to_phase, MacroPhase::Implement);
        assert_eq!(transition.to_model, "qwen4-35b-a3b");
        assert_eq!(transition.reason, TransitionReason::PlanModeExited);
        assert_eq!(router.local_swaps(), 1);
    }

    #[test]
    fn unconfigured_routing_is_a_noop() {
        let local = Profile::default();
        let profiles = BTreeMap::from([("local".into(), local.clone())]);
        let mut router = MacroPhaseRouter::new("local".into(), local, profiles);
        assert!(!router.is_configured());
        assert!(
            router
                .observe_round(RoundSignal {
                    tool_phase: Phase::Implement,
                    has_todo_list: true,
                    stall_recoveries: 5,
                    failure_recoveries: 5,
                    ..Default::default()
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(router.local_swaps(), 0);
        assert_eq!(router.cloud_switches(), 0);
    }
}
