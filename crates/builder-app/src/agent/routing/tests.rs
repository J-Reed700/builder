use super::*;
use builder_config::RoleTarget;
use builder_core::domain::protocol::Api;
use builder_core::domain::routing::{WorkflowRecord, WorkflowStage};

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
fn only_a_requested_review_counts_as_reviewing_and_it_ends_with_the_phase() {
    // A stall hands a stuck implementation to the reviewer: not a review.
    let mut stalls = router();
    let stalled = RoundSignal {
        tool_phase: Phase::Diagnose,
        stall_recoveries: 2,
        ..Default::default()
    };
    assert!(observe(&mut stalls, stalled).is_some());
    assert_eq!(stalls.phase(), MacroPhase::Review);
    assert!(!stalls.reviewing());

    // `/escalate` is one, and stays one while the session is on it.
    let mut router = router();
    assert!(!router.reviewing());
    let proposal = router.propose_escalation(None).unwrap();
    router.commit(proposal).unwrap();
    assert!(router.reviewing());
    let busy = RoundSignal {
        tool_phase: Phase::Implement,
        has_todo_list: true,
        ..Default::default()
    };
    assert!(observe(&mut router, busy).is_none());
    assert!(router.reviewing());

    // Leaving the phase ends it: `/plan`, a profile switch or `/clear`.
    let proposal = router.propose_plan_mode(false).unwrap();
    router.commit(proposal).unwrap();
    assert!(!router.reviewing());
    for leave in [
        |router: &mut MacroPhaseRouter| {
            let proposal = router.propose_plan_mode(true).unwrap();
            router.commit(proposal).unwrap();
        },
        |router: &mut MacroPhaseRouter| {
            let (_, profiles) = local_and_cloud_profiles();
            router.sync_external_profile_switch("claude".into(), profiles["claude"].clone());
        },
        MacroPhaseRouter::reset_for_new_conversation,
    ] {
        let mut reviewed = self::router();
        let proposal = reviewed.propose_escalation(None).unwrap();
        reviewed.commit(proposal).unwrap();
        leave(&mut reviewed);
        assert!(!reviewed.reviewing());
    }
}

#[test]
fn a_reviewer_makes_its_own_changes_and_stays_until_the_user_moves_it() {
    let mut router = router();
    observe(&mut router, implementing());
    let proposal = router.propose_escalation(None).unwrap();
    router.commit(proposal).unwrap();
    assert_eq!(router.active_profile_name(), "claude");
    // Its file changes run where they are asked for, and move nothing.
    assert!(!router.implementation_moves());
    for _ in 0..3 {
        assert!(observe(&mut router, implementing()).is_none());
    }
    assert_eq!(router.phase(), MacroPhase::Review);
    assert_eq!(router.active_profile_name(), "claude");
    assert!(router.reviewing());

    // The user ends the review.
    let proposal = router.propose_execution().unwrap();
    let transition = proposal.transition().cloned().expect("to the implementer");
    router.commit(proposal).unwrap();
    assert_eq!(transition.to_model, "qwen4-35b-a3b");
    assert_eq!(router.phase(), MacroPhase::Implement);
    let record = router.record();
    assert!(!record.reviewing && !record.escalated);
    // It is over, so another may be asked for.
    let proposal = router.propose_escalation(None).unwrap();
    assert!(proposal.transition().is_some());

    // A reviewer a stall brought in implements in place too.
    let mut stalls = self::router();
    observe(&mut stalls, implementing());
    let stalled = RoundSignal {
        tool_phase: Phase::Diagnose,
        stall_recoveries: 2,
        ..Default::default()
    };
    observe(&mut stalls, stalled);
    assert_eq!(stalls.phase(), MacroPhase::Review);
    assert!(!stalls.implementation_moves());
    assert!(observe(&mut stalls, implementing()).is_none());
    assert_eq!(stalls.phase(), MacroPhase::Review);
    assert_eq!(stalls.active_profile_name(), "claude");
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
fn a_review_asked_of_a_named_profile_routes_without_roles() {
    let local = Profile {
        base_url: "http://127.0.0.1:8080/v1".into(),
        model: "qwen4-35b-a3b".into(),
        ..Profile::default()
    };
    let (_, mut profiles) = local_and_cloud_profiles();
    profiles.insert("local".into(), local.clone());
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles.clone());
    assert!(!router.is_configured());
    let proposal = router.propose_escalation(Some("claude")).unwrap();
    router.commit(proposal).unwrap();
    assert!(router.reviewing());
    assert_eq!(router.active_profile_name(), "claude");
    // The review stays while it reads and edits, until the user moves the
    // session back to its own model.
    assert!(!router.implementation_moves());
    assert!(observe(&mut router, implementing()).is_none());
    assert!(router.reviewing());
    let record = router.record();
    let proposal = router.propose_execution().unwrap();
    let back = proposal
        .transition()
        .cloned()
        .expect("back to the session's model");
    router.commit(proposal).unwrap();
    assert_eq!(back.to_profile, "local");
    assert_eq!(back.to_model, "qwen4-35b-a3b");
    assert_eq!(router.phase(), MacroPhase::Implement);
    assert!(!router.reviewing());
    // Over, the session routes nothing again.
    assert!(observe(&mut router, implementing()).is_none());

    // A session resumed in the review on its home profile goes back to it.
    let mut resumed = MacroPhaseRouter::new("local".into(), local, profiles);
    resumed.restore(&record);
    assert!(resumed.reviewing());
    let transition = observe(&mut resumed, implementing()).expect("back to the review");
    assert_eq!(transition.reason, TransitionReason::Resumed);
    assert_eq!(transition.to_profile, "claude");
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
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles).with_admission(
        Admission::new(|name: &str, _: &Profile, _: bool| {
            anyhow::ensure!(name == "local", "'{name}' cannot be started on");
            Ok(())
        }),
    );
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

/// An admission that refuses the profile `claude`, as it would for a target
/// a session could not start on.
fn refusing_claude() -> Admission {
    Admission::new(|name: &str, _: &Profile, _: bool| {
        anyhow::ensure!(name != "claude", "'claude' cannot be started on");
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
    let router =
        MacroPhaseRouter::new("local".into(), local, profiles).with_admission(refusing_claude());
    let table = router.role_table();
    assert!(table.escalate_on_stall);
    let planner = &table.rows[0];
    assert_eq!(planner.resolved.as_ref().unwrap().profile, "claude");
    assert_eq!(
        planner.refusal.as_deref(),
        Some("'claude' cannot be started on")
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
        said.contains("claude") && said.contains("cannot be started on"),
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
    let router =
        MacroPhaseRouter::new("local".into(), local, profiles).with_admission(refusing_claude());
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
    let router =
        MacroPhaseRouter::new("local".into(), local, profiles).with_admission(refusing_claude());
    // The planner is `claude`: no move, and the notice says why.
    let proposal = router.propose_plan_mode(true).unwrap();
    assert!(proposal.transition().is_none());
    assert!(proposal.notice().unwrap().contains("cannot be started on"));
    // The reviewer is `claude` too: `/escalate` is an error naming the reason.
    let error = router.propose_escalation(None).unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot be started on"),
        "{error:#}"
    );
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
    let mut router =
        MacroPhaseRouter::new("local".into(), local, profiles).with_admission(refusing_claude());
    let first = router.propose_round(planning(Phase::Diagnose)).unwrap();
    router.commit(first).unwrap();
    let proposal = router.propose_round(implementing()).unwrap();
    assert!(proposal.transition().is_none());
    assert!(
        proposal
            .notice()
            .is_some_and(|said| said.contains("cannot be started on")),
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
        ends_workflow: false,
        review_profile: None,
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
    assert!(proposal.notice().unwrap().contains("cannot be started on"));
    router.commit(proposal).unwrap();
    assert!(!router.standing.escalated);
    let error = router.propose_escalation(None).unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot be started on"),
        "{error:#}"
    );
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
    router.sync_external_endpoint(&running);
    assert!(router.on_active_endpoint("local", &running));
    // The config's own copy is now the one that looks like a move.
    assert!(!router.on_active_endpoint("local", &router.home_profile));
}

#[test]
fn sync_external_endpoint_preserves_local_server_identity() {
    let managed = Profile {
        model: "qwen3-8b".into(),
        local_server: Some(builder_config::LocalServerConfig {
            model_path: std::path::PathBuf::from("~/models/qwen3-8b.gguf"),
            ..builder_config::LocalServerConfig::default()
        }),
        ..Profile::default()
    };
    let profiles = BTreeMap::from([("local".into(), managed.clone())]);
    let mut router = MacroPhaseRouter::new("local".into(), managed.clone(), profiles);
    assert!(router.on_active_endpoint("local", &managed));
    assert!(!router.is_cross_profile("local", &managed));

    // Re-syncing after a non-endpoint `/set` (e.g. context_tokens) must keep
    // the managed `local-server <path>` endpoint key intact.
    let mut updated = managed.clone();
    updated.context_tokens = Some(65_536);
    router.sync_external_endpoint(&updated);
    assert!(router.on_active_endpoint("local", &managed));
    assert!(!router.is_cross_profile("local", &managed));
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

#[test]
fn plan_execute_re_resolves_implementer_when_routing_changed_in_implement_phase() {
    let local = Profile {
        model: "base-27b".into(),
        ..Profile::default()
    };
    let profiles = BTreeMap::from([("local".to_owned(), local.clone())]);
    let mut router = MacroPhaseRouter::new("local".into(), local, profiles);

    // Enter /plan, then exit with /plan execute while routing.implementer is still unset.
    let on = router.propose_plan_mode(true).unwrap();
    router.commit(on).unwrap();
    let off = router.propose_plan_mode(false).unwrap();
    assert!(off.transition().is_none());
    router.commit(off).unwrap();
    assert_eq!(router.phase(), MacroPhase::Implement);

    // User now configures routing.implementer via /routing.
    let routing = with_routing(&router, |r| {
        r.implementer = Some(RoleTarget::parse("qwen4-35b").unwrap());
    });
    router.sync_external_routing(&routing);

    // Running /plan execute again must immediately switch to the newly configured implementer.
    let execute = router.propose_plan_mode(false).unwrap();
    let transition = execute
        .transition()
        .expect("should switch to newly configured implementer");
    assert_eq!(transition.to_model, "qwen4-35b");
    assert_eq!(transition.reason, TransitionReason::PlanModeExited);
    router.commit(execute).unwrap();

    // Once entered, an explicit /model choice inside Implement still stands through /plan off.
    router.sync_external_model("manual-override".into());
    let off_again = router.propose_plan_mode(false).unwrap();
    assert!(off_again.transition().is_none());

    // `/plan execute` asks for the implementer by name, so it goes there.
    let execute = router.propose_execution().unwrap();
    assert_eq!(execute.transition().unwrap().to_model, "qwen4-35b");
}

#[test]
fn a_resumed_session_takes_up_the_phase_it_was_in() {
    let mut first = router();
    observe(&mut first, implementing());
    assert_eq!(first.phase(), MacroPhase::Implement);
    let record = first.record();

    // A new process: the agent starts on the session's own model, and the
    // first round goes back to the implementer without waiting for a plan.
    let mut resumed = router();
    resumed.restore(&record);
    assert_eq!(resumed.phase(), MacroPhase::Implement);
    let transition =
        observe(&mut resumed, planning(Phase::Locate)).expect("resumes on the implementer");
    assert_eq!(transition.to_model, "qwen4-35b-a3b");
    assert_eq!(transition.reason, TransitionReason::Resumed);
    assert!(observe(&mut resumed, planning(Phase::Locate)).is_none());
    assert_eq!(resumed.record(), record);
}

#[test]
fn a_resumed_review_takes_the_reviewer_again_and_stays() {
    let mut first = router();
    let proposal = first.propose_escalation(None).unwrap();
    first.commit(proposal).unwrap();
    let record = first.record();
    assert_eq!(record.phase, MacroPhase::Review);
    assert!(record.escalated);

    let mut resumed = router();
    resumed.restore(&record);
    let transition = observe(&mut resumed, planning(Phase::Locate)).expect("back on the reviewer");
    assert_eq!(transition.to_profile, "claude");
    assert_eq!(transition.reason, TransitionReason::Resumed);
    assert!(observe(&mut resumed, implementing()).is_none());
    assert_eq!(resumed.phase(), MacroPhase::Review);
}

#[test]
fn a_resumed_review_takes_the_reviewer_over_a_model_the_session_chose() {
    let mut first = router();
    let proposal = first.propose_escalation(None).unwrap();
    first.commit(proposal).unwrap();
    let record = first.record();

    // The session's own model override stands in every other phase; the
    // escalation came after it, so the review goes back to the reviewer.
    let (local, profiles) = local_and_cloud_profiles();
    let mut overrides = ProfileOverrides::default();
    overrides.set_model("my-model").unwrap();
    let mut resumed = MacroPhaseRouter::new("local".into(), local, profiles)
        .starting_on_chosen_model(&overrides, "my-model");
    resumed.restore(&record);
    let transition = observe(&mut resumed, planning(Phase::Locate)).expect("back on the reviewer");
    assert_eq!(transition.to_profile, "claude");
    assert_eq!(transition.reason, TransitionReason::Resumed);
}

/// The local profile and `claude`, with a third, `gpt`, that no role names;
/// `reviewer` is the local profile's reviewer role.
fn with_unrouted_gpt(reviewer: Option<RoleTarget>) -> (Profile, BTreeMap<String, Profile>) {
    let (mut local, mut profiles) = local_and_cloud_profiles();
    local.routing.reviewer = reviewer;
    profiles.insert("local".into(), local.clone());
    profiles.insert(
        "gpt".into(),
        Profile {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-5".into(),
            ..Profile::default()
        },
    );
    (local, profiles)
}

#[test]
fn a_review_on_a_named_profile_resumes_there() {
    let claude = Some(RoleTarget {
        profile: Some("claude".into()),
        model: None,
    });
    // With a reviewer configured and without one.
    for reviewer in [claude, None] {
        let (local, profiles) = with_unrouted_gpt(reviewer.clone());
        let mut first = MacroPhaseRouter::new("local".into(), local.clone(), profiles.clone());
        let proposal = first.propose_escalation(Some("gpt")).unwrap();
        first.commit(proposal).unwrap();
        let record = first.record();
        assert_eq!(record.review_profile.as_deref(), Some("gpt"));

        // The move made `gpt` the session's profile: the review goes on
        // there, not on the configured reviewer, and not as implementation.
        let gpt = profiles["gpt"].clone();
        let mut resumed = MacroPhaseRouter::new("gpt".into(), gpt, profiles.clone());
        resumed.restore(&record);
        assert_eq!(resumed.phase(), MacroPhase::Review, "{reviewer:?}");
        assert!(resumed.reviewing());
        assert!(observe(&mut resumed, implementing()).is_none());
        assert_eq!(resumed.active_profile_name(), "gpt");
        assert_eq!(resumed.record(), record);

        // A session that starts on its home profile is taken back to `gpt`.
        let mut home = MacroPhaseRouter::new("local".into(), local.clone(), profiles.clone());
        home.restore(&record);
        let transition = observe(&mut home, implementing()).expect("back to the named profile");
        assert_eq!(transition.reason, TransitionReason::Resumed);
        assert_eq!(transition.to_profile, "gpt");

        // Leaving the review forgets the profile.
        let proposal = resumed.propose_plan_mode(false).unwrap();
        resumed.commit(proposal).unwrap();
        assert!(!resumed.reviewing());
        assert_eq!(resumed.record().review_profile, None);

        // A named profile config no longer has resumes as the record would
        // without one.
        let mut gone = profiles.clone();
        gone.remove("gpt");
        let mut orphaned = MacroPhaseRouter::new("local".into(), local, gone);
        orphaned.restore(&record);
        let expected = if reviewer.is_some() {
            MacroPhase::Review
        } else {
            MacroPhase::Implement
        };
        assert_eq!(orphaned.phase(), expected);
        assert_eq!(orphaned.record().review_profile, None);
    }

    // `/escalate` without a profile reviews on the configured reviewer again.
    let (local, profiles) = with_unrouted_gpt(Some(RoleTarget {
        profile: Some("claude".into()),
        model: None,
    }));
    let mut router = MacroPhaseRouter::new("local".into(), local, profiles);
    let proposal = router.propose_escalation(Some("gpt")).unwrap();
    router.commit(proposal).unwrap();
    let proposal = router.propose_escalation(None).unwrap();
    assert_eq!(proposal.transition().unwrap().to_profile, "claude");
    router.commit(proposal).unwrap();
    assert_eq!(router.review_profile(), None);
    assert_eq!(router.record().review_profile, None);
}

#[test]
fn a_review_resumed_on_the_reviewers_profile_routes_with_the_roles_it_came_from() {
    let mut first = router();
    let proposal = first.propose_escalation(None).unwrap();
    first.commit(proposal).unwrap();
    let record = first.record();
    assert_eq!(record.home.as_deref(), Some("local"));

    // The routed move made the reviewer's profile the session's, so a new
    // process starts the router there.
    let (_, profiles) = local_and_cloud_profiles();
    let claude = profiles["claude"].clone();
    let mut resumed = MacroPhaseRouter::new("claude".into(), claude, profiles);
    resumed.restore(&record);
    assert_eq!(resumed.phase(), MacroPhase::Review);
    assert!(resumed.reviewing());
    assert_eq!(resumed.active_profile_name(), "claude");
    assert!(observe(&mut resumed, implementing()).is_none());
    assert_eq!(resumed.record(), record);
    // `/plan` goes to the planner of the profile it came from.
    let transition = resumed
        .propose_plan_mode(true)
        .unwrap()
        .transition()
        .cloned()
        .expect("back to the planner");
    assert_eq!(transition.to_profile, "local");
    assert_eq!(transition.to_model, "qwen4-27b");

    // A home config no longer has leaves the router on the session's profile.
    let (_, mut profiles) = local_and_cloud_profiles();
    profiles.remove("local");
    let claude = profiles["claude"].clone();
    let mut orphaned = MacroPhaseRouter::new("claude".into(), claude, profiles);
    orphaned.restore(&record);
    assert_eq!(orphaned.record().home.as_deref(), Some("claude"));
    assert_eq!(orphaned.phase(), MacroPhase::Implement);
}

#[test]
fn a_record_from_a_profile_with_more_roles_resumes_as_implementation() {
    let (mut local, profiles) = local_and_cloud_profiles();
    local.routing.planner = None;
    local.routing.reviewer = None;
    let mut router = MacroPhaseRouter::new("local".into(), local, profiles);
    let saved = RoutingRecord {
        home: None,
        phase: MacroPhase::Review,
        plan_mode: false,
        escalated: true,
        reviewing: true,
        review_profile: None,
        role_pending: false,
        stall_handoff: 4,
        workflow: Some(WorkflowRecord {
            stage: WorkflowStage::Reviewing { cycle: 1 },
            max_review_cycles: 3,
            has_reviewer: true,
        }),
        ..RoutingRecord::default()
    };
    router.restore(&saved);
    let record = router.record();
    assert_eq!(record.phase, MacroPhase::Implement);
    assert!(!record.escalated && !record.reviewing);
    assert_eq!(record.stall_handoff, 4);
    assert_eq!(
        record.workflow,
        Some(WorkflowRecord {
            stage: WorkflowStage::Implementing { cycle: 1 },
            max_review_cycles: 3,
            has_reviewer: false,
        })
    );

    // Planning outside `/plan` needs a planner; `/plan` itself does not.
    let mut router = {
        let (mut local, profiles) = local_and_cloud_profiles();
        local.routing.planner = None;
        MacroPhaseRouter::new("local".into(), local, profiles)
    };
    router.restore(&RoutingRecord {
        phase: MacroPhase::Plan,
        workflow: None,
        ..saved.clone()
    });
    assert_eq!(router.phase(), MacroPhase::Implement);
    router.restore(&RoutingRecord {
        phase: MacroPhase::Plan,
        plan_mode: true,
        workflow: None,
        ..saved
    });
    assert_eq!(router.phase(), MacroPhase::Plan);
    assert!(router.plan_mode());
}

#[test]
fn a_file_change_while_planning_moves_to_the_implementer_first() {
    let mut router = router();
    observe(&mut router, planning(Phase::Locate));
    assert_eq!(router.phase(), MacroPhase::Plan);
    assert!(router.implementation_moves());

    // In `/plan` a write is refused, not handed over.
    let proposal = router.propose_plan_mode(true).unwrap();
    router.commit(proposal).unwrap();
    assert!(!router.implementation_moves());

    let proposal = router.propose_plan_mode(false).unwrap();
    router.commit(proposal).unwrap();
    assert_eq!(router.phase(), MacroPhase::Implement);
    assert!(!router.implementation_moves());

    // With no implementer of its own, planning and implementing share a
    // model, so nothing moves.
    let (mut local, profiles) = local_and_cloud_profiles();
    local.routing.implementer = Some(RoleTarget {
        profile: None,
        model: Some("qwen4-27b".into()),
    });
    let mut same = MacroPhaseRouter::new("local".into(), local, profiles);
    observe(&mut same, planning(Phase::Locate));
    assert!(!same.implementation_moves());
}

#[test]
fn an_automated_workflow_is_part_of_the_record_until_it_ends() {
    let mut router = router();
    router.start_workflow(AutomatedPlanWorkflow::new(2, true));
    let record = router.record();
    assert_eq!(
        record.workflow,
        Some(WorkflowRecord {
            stage: WorkflowStage::Implementing { cycle: 1 },
            max_review_cycles: 2,
            has_reviewer: true,
        })
    );
    let mut resumed = self::router();
    resumed.restore(&record);
    assert_eq!(resumed.record().workflow, record.workflow);
    resumed.end_workflow();
    assert_eq!(resumed.record().workflow, None);
}

#[test]
fn a_workflow_stage_whose_switch_did_not_happen_is_routed_to_again() {
    let workflow = |stage| {
        Some(WorkflowRecord {
            stage,
            max_review_cycles: 2,
            has_reviewer: true,
        })
    };
    let at = |phase, escalated, stage| RoutingRecord {
        home: Some("local".into()),
        phase,
        plan_mode: false,
        escalated,
        reviewing: false,
        review_profile: None,
        role_pending: false,
        stall_handoff: 0,
        workflow: workflow(stage),
        ..RoutingRecord::default()
    };
    let rework = WorkflowStage::Implementing { cycle: 2 };
    let review = WorkflowStage::Reviewing { cycle: 1 };

    // A plan executed by a workflow is implemented, whatever the round shows.
    let mut router = router();
    router.start_workflow(AutomatedPlanWorkflow::new(2, true));
    let transition = observe(&mut router, planning(Phase::Locate)).expect("to the implementer");
    assert_eq!(transition.to_model, "qwen4-35b-a3b");
    assert_eq!(transition.reason, TransitionReason::ImplementationEntered);

    // The implementer handed off, but the reviewer was never switched to.
    let mut router = self::router();
    router.restore(&at(MacroPhase::Implement, false, review));
    let transition = observe(&mut router, implementing()).expect("to the reviewer");
    assert_eq!(transition.to_profile, "claude");
    assert_eq!(transition.reason, TransitionReason::AutoReviewStarted);
    assert_eq!(router.phase(), MacroPhase::Review);
    assert!(observe(&mut router, implementing()).is_none());

    // The reviewer asked for rework, but the implementer was never switched to.
    let mut router = self::router();
    router.restore(&at(MacroPhase::Review, false, rework));
    let transition = observe(&mut router, implementing()).expect("to the implementer");
    assert_eq!(transition.to_model, "qwen4-35b-a3b");
    assert_eq!(transition.reason, TransitionReason::ReviewReworkRequested);
    assert_eq!(router.phase(), MacroPhase::Implement);

    // A workflow whose reviewer is removed goes on implementing, and a session
    // in its review goes back to the implementer.
    let mut router = self::router();
    router.restore(&at(MacroPhase::Review, false, review));
    let mut routing = router.routing().clone();
    routing.reviewer = None;
    router.sync_external_routing(&routing);
    assert_eq!(
        router.record().workflow,
        Some(WorkflowRecord {
            stage: WorkflowStage::Implementing { cycle: 1 },
            max_review_cycles: 2,
            has_reviewer: false,
        })
    );
    let transition = observe(&mut router, implementing()).expect("to the implementer");
    assert_eq!(transition.reason, TransitionReason::ReviewReworkRequested);

    // A stall escalation while implementing stands until the stage hands off.
    let mut router = self::router();
    router.restore(&at(MacroPhase::Review, true, rework));
    let transition = observe(&mut router, implementing()).expect("back on the reviewer");
    assert_eq!(transition.to_profile, "claude");
    assert_eq!(transition.reason, TransitionReason::Resumed);
    assert!(observe(&mut router, implementing()).is_none());
    assert_eq!(router.phase(), MacroPhase::Review);
}
