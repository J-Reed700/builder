use super::super::overrides::handle_model_command;
use super::history::{parse_rewind_args, parse_undo_args};
use super::modes::carry_out;
use super::*;
use crate::interactive::TerminalSession;
use builder_app::agent::ApprovalMode;
use builder_app::agent::permissions::ApprovalChoice;
use builder_app::{
    agent::{Agent, RouteProposal},
    session,
};
use builder_config::SessionProfileRepository;
use builder_config::{Config, Profile, ProfileOverrides, Stack, TypedFlags, dropped_flags_notice};
use builder_config::{RoleRouting, RoleTarget};
use builder_core::domain::protocol::{Message, Role};
use builder_core::domain::session::{
    FileCheckpointRepository, JournalRepository, SessionRepository, SessionStateRepository,
    TurnRepository,
};
use builder_provider::Endpoint;
use builder_store::Store;
use builder_tools::Workspace;

struct Session {
    agent: Agent<Endpoint>,
    store: Store,
    state: session::Session,
    _home: tempfile::TempDir,
}

/// A session on profile `local` whose planner is another model.
fn session_with_planner() -> Session {
    let mut session = session_with_reviewer();
    let mut local = session.state.config.profiles["local"].clone();
    local.routing.planner = Some(RoleTarget {
        profile: None,
        model: Some("planner-model".into()),
    });
    session
        .state
        .config
        .profiles
        .insert("local".into(), local.clone());
    session
        .state
        .router
        .sync_external_profile_switch("local".into(), local.clone());
    session.state.router.reset_for_new_conversation();
    // The agent and the stack run the same roles, as a configured planner
    // would give them: a rebuild of the agent hands them to the router.
    session.agent.profile.routing = local.routing.clone();
    session.state.stack = session.state.stack.clone().with_base(local);
    session
}

/// A session on profile `local` whose reviewer is the profile `cloud`.
fn session_with_reviewer() -> Session {
    let home = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(home.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("s", "local", home.path(), "system").unwrap();
    store
        .append(&session, &Message::text(Role::User, "hello"))
        .unwrap();
    let cloud = Profile {
        model: "cloud-model".into(),
        ..Profile::default()
    };
    let local = Profile {
        model: "local-model".into(),
        routing: RoleRouting {
            reviewer: Some(RoleTarget {
                profile: Some("cloud".into()),
                model: None,
            }),
            ..RoleRouting::default()
        },
        ..Profile::default()
    };
    let mut config = Config::default();
    config.profiles.insert("local".into(), local.clone());
    config.profiles.insert("cloud".into(), cloud);
    // The REPL reads profiles from disk, and handlers that refresh from disk
    // (like `/escalate`) replace the router's profile list with the file's;
    // keep the fixture's config on disk so both views agree.
    config.save(home.path()).unwrap();
    let state = crate::interactive::session_for_tests(
        home.path(),
        config,
        "local",
        ProfileOverrides::default(),
    );
    let agent = Agent::new(
        Endpoint::new(local.clone()).unwrap(),
        local,
        workspace,
        session,
        ApprovalMode::Ask,
        None,
    );
    Session {
        agent,
        store,
        state,
        _home: home,
    }
}

fn grant_edits(state: &mut session::Session) {
    let edit = builder_tools::Action::EditFile {
        path: "a.rs".into(),
        old: "a".into(),
        new: "b".into(),
        replace_all: None,
        start_anchor: None,
        end_anchor: None,
    };
    state
        .permissions
        .authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);
    assert!(state.permissions.session_summary().is_some());
}

/// A session on `local`, whose planner is another model, served by a
/// scripted `llama-gate` that starts on `parent`.
#[cfg(unix)]
async fn session_on_gate(gate: &super::super::gate_support::ServedGate) -> Session {
    let mut session = session_with_planner();
    let mut local = session.state.config.profiles["local"].clone();
    local.base_url = gate.url.clone();
    local.model = "parent".into();
    local.stream = false;
    local.routing.planner = Some(RoleTarget {
        profile: None,
        model: Some("child".into()),
    });
    session
        .state
        .config
        .profiles
        .insert("local".into(), local.clone());
    session
        .state
        .router
        .sync_external_profile_switch("local".into(), local.clone());
    session.state.router.reset_for_new_conversation();
    session.state.stack = session.state.stack.clone().with_base(local.clone());
    session.agent.switch_profile(local).await.unwrap();
    session
}

#[cfg(unix)]
#[tokio::test]
async fn a_command_swap_through_a_gate_loads_the_model_before_it_commits() {
    let gate = super::super::gate_support::ServedGate::start(std::time::Duration::ZERO).await;
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_on_gate(&gate).await;

    let proposal = state.router.propose_plan_mode(true).unwrap();
    carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap()
        .expect("a model swap");

    assert_eq!(agent.profile.model, "child");
    assert_eq!(state.router.active_model(), "child");
    assert!(
        gate.log().contains(&"switch:child".to_owned()),
        "{:?}",
        gate.log()
    );
}

/// Ctrl+C is process-wide, so a test that sends it makes sure a handler
/// exists first: a signal nobody listens for would end the test binary.
#[cfg(unix)]
async fn ctrl_c_once_the_swap_has_reached_the_gate(gate: &super::super::gate_support::ServedGate) {
    tokio::spawn(tokio::signal::ctrl_c());
    tokio::task::yield_now().await;
    let gate = gate.gate.clone();
    tokio::spawn(async move {
        while !gate
            .log
            .lock()
            .unwrap()
            .contains(&"switch:child".to_owned())
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // The wait for the swap is polling by now.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let pid = std::process::id().to_string();
        std::process::Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap();
    });
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_during_a_command_swap_cancels_the_command_and_leaves_the_session_as_it_was() {
    let gate =
        super::super::gate_support::ServedGate::start(std::time::Duration::from_secs(5)).await;
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_on_gate(&gate).await;
    ctrl_c_once_the_swap_has_reached_the_gate(&gate).await;

    let proposal = state.router.propose_plan_mode(true).unwrap();
    let error = carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap_err();

    assert!(format!("{error:#}").contains("Cancelled"), "{error:#}");
    assert_eq!(agent.profile.model, "parent");
    assert_eq!(state.router.active_model(), "parent");
    assert!(!state.router.plan_mode());
}

#[tokio::test]
async fn the_recovery_a_refused_save_names_reloads_the_profile_and_keeps_the_overrides() {
    use super::super::overrides::handle_set_command;
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    state.config.save(&state.config_home).unwrap();
    handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    grant_edits(&mut state);
    // Another process edits the profile the session is based on.
    let config_home = state.config_home.clone();
    Config::default()
        .update(&config_home, None, |latest| {
            *latest = state.config.clone();
            latest.profiles.get_mut("local").unwrap().model = "edited-model".into();
            Ok(())
        })
        .unwrap();

    let error = handle_set_command("save", &mut agent, &mut store, &mut state)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("/profile local"), "{error:#}");
    assert!(!state.overrides().is_empty());

    // The command the message names: a reload, not a switch.
    handle_profile_command("local", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(state.stack.base().model, "edited-model");
    assert_eq!(agent.profile.model, "edited-model");
    assert_eq!(agent.profile.completion.temperature, Some(0.2));
    assert!(!state.overrides().is_empty());
    assert!(state.permissions.session_summary().is_some());

    handle_set_command("save", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    let saved = Config::load(&config_home).unwrap();
    assert_eq!(saved.profiles["local"].completion.temperature, Some(0.2));
    assert!(state.overrides().is_empty());
}

#[tokio::test]
async fn switching_to_another_profile_with_the_profile_command_ends_overrides_and_approvals() {
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    state.config.save(&state.config_home).unwrap();
    state
        .overrides_mut()
        .apply_assignments(&["temperature=0.2".to_owned()])
        .unwrap();
    grant_edits(&mut state);

    handle_profile_command("cloud", &mut agent, &mut store, &mut state)
        .await
        .unwrap();

    assert_eq!(state.profile_name, "cloud");
    assert!(state.overrides().is_empty());
    assert_eq!(state.permissions.session_summary(), None);
    assert_eq!(agent.profile.completion.temperature, None);
}

#[tokio::test]
async fn a_run_that_crosses_to_the_session_profile_moved_to_another_server_ends_the_overrides() {
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    let proposal = state.router.propose_escalation(None).unwrap();
    carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap();
    assert_eq!(state.profile_name, "cloud");
    state
        .overrides_mut()
        .apply_assignments(&["temperature=0.2".to_owned()])
        .unwrap();
    let switches = state.router.profile_switches();
    // The profile the session is on moves to another server on disk.
    let mut profiles = state.config.profiles.clone();
    profiles.get_mut("cloud").unwrap().base_url = "http://127.0.0.1:9/v1".into();
    state.router.refresh_profiles(profiles.clone());
    state.config.profiles = profiles;

    // Inside a run: to that endpoint, under the same name.
    let proposal = state.router.propose_escalation(Some("cloud")).unwrap();
    route_like_a_run(&mut agent, &mut state, proposal).await;
    state.sync_after_run(&mut agent, &mut store, switches).await;

    assert_eq!(state.profile_name, "cloud");
    assert_eq!(state.stack.base().base_url, "http://127.0.0.1:9/v1");
    assert_eq!(agent.profile.base_url, "http://127.0.0.1:9/v1");
    assert!(state.overrides().is_empty());
}

#[tokio::test]
async fn pipeline_settings_that_cannot_be_applied_change_neither_the_session_nor_the_store() {
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    state
        .overrides_mut()
        .apply_pipeline_assignments(&["subagents=false".into()])
        .unwrap();
    state.save_record(&mut store, &agent.session).unwrap();
    // A credential that no longer resolves: the profile cannot be applied.
    let mut broken = state.stack.base().clone();
    broken.api_key_env = Some("BUILDER_TEST_UNSET_PIPELINE_KEY_55120".into());
    state.stack = state.stack.clone().with_base(broken);
    let before = (state.stack.base().clone(), state.overrides().clone());
    let agent_before = agent.profile.clone();
    let mut settings = before.0.pipeline.clone();
    settings.planning = !settings.planning;

    let error = state
        .apply_pipeline(settings, &mut agent, &mut store)
        .await
        .unwrap_err();

    assert!(
        format!("{error:#}").contains("BUILDER_TEST_UNSET_PIPELINE_KEY_55120"),
        "{error:#}"
    );
    assert_eq!(
        serde_json::to_value(state.stack.base()).unwrap(),
        serde_json::to_value(&before.0).unwrap()
    );
    assert_eq!(*state.overrides(), before.1);
    assert_eq!(
        serde_json::to_value(&agent.profile).unwrap(),
        serde_json::to_value(&agent_before).unwrap()
    );
    let stored = store
        .session_overrides(&agent.session, state.stack.base())
        .unwrap()
        .0;
    assert_eq!(stored, before.1);
}

#[tokio::test]
async fn a_proposal_that_cannot_be_resolved_leaves_router_and_state_untouched() {
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    // The reviewer's profile was edited out of the config.
    state.config.profiles.remove("cloud");
    state.router.refresh_profiles(state.config.profiles.clone());
    let error = state.router.propose_escalation(None).unwrap_err();
    assert!(
        format!("{error:#}").contains("'cloud' does not exist"),
        "{error:#}"
    );
    assert_eq!(state.router.active_profile_name(), "local");
    assert_eq!(state.profile_name, "local");
    assert_eq!(agent.profile.model, "local-model");
    let _ = (&mut store, &mut agent);
}

#[tokio::test]
async fn a_command_swap_on_the_same_endpoint_keeps_overrides_and_approvals() {
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    // The reviewer role is another model on the same endpoint.
    let mut local = state.config.profiles["local"].clone();
    local.routing.reviewer = Some(RoleTarget {
        profile: None,
        model: Some("reviewer-model".into()),
    });
    state.config.profiles.insert("local".into(), local.clone());
    state
        .router
        .sync_external_profile_switch("local".into(), local);
    state
        .overrides_mut()
        .apply_assignments(&["temperature=0.2".to_owned()])
        .unwrap();
    let effective = state.overrides().apply_to(state.stack.base()).unwrap();
    agent.switch_profile(effective).await.unwrap();
    grant_edits(&mut state);

    let proposal = state.router.propose_escalation(None).unwrap();
    let transition = carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap()
        .expect("a model swap");
    assert!(transition.same_endpoint);
    assert_eq!(agent.profile.model, "reviewer-model");
    // The session's own settings and approvals are for this endpoint and
    // stay with it.
    assert_eq!(agent.profile.completion.temperature, Some(0.2));
    assert!(!state.overrides().is_empty());
    assert!(state.permissions.session_summary().is_some());
    assert_eq!(state.profile_name, "local");
    assert_eq!(state.router.active_model(), "reviewer-model");
}

#[tokio::test]
async fn switching_to_a_profile_whose_references_are_dangling_changes_nothing() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    let mut broken = state.config.profiles["cloud"].clone();
    broken.routing.reviewer = Some(RoleTarget {
        profile: Some("gone".into()),
        model: None,
    });
    // On disk, where `/profile` reads it from.
    state.config.profiles.insert("broken".into(), broken);
    let config_home = state.config_home.clone();
    let staged = state.config.clone();
    state
        .config
        .update(&config_home, None, |latest| {
            *latest = staged;
            Ok(())
        })
        .unwrap();

    let error = handle_profile_command("broken", &mut agent, &mut store, &mut state)
        .await
        .unwrap_err();

    assert!(format!("{error:#}").contains("'gone'"), "{error:#}");
    assert_eq!(state.profile_name, "local");
    assert_eq!(agent.profile.model, "local-model");
}

#[test]
fn a_session_that_starts_on_a_chosen_model_is_not_routed_away_from_it() {
    let Session {
        state: planned,
        _home,
        ..
    } = session_with_planner();
    let mut overrides = ProfileOverrides::default();
    overrides.set_model("my-own-model").unwrap();
    let state = crate::interactive::session_for_tests(
        &planned.home,
        planned.config.clone(),
        "local",
        overrides,
    );

    assert_eq!(state.router.active_model(), "my-own-model");
    let proposal = state
        .router
        .propose_round(builder_app::agent::RoundSignal::default())
        .unwrap();
    assert!(proposal.transition().is_none());
    // Without the choice, the planner takes the first round.
    let proposal = planned
        .router
        .propose_round(builder_app::agent::RoundSignal::default())
        .unwrap();
    assert_eq!(proposal.transition().unwrap().to_model, "planner-model");
}

/// What a run does at a phase boundary: apply the proposal's switch to the
/// agent, then commit it.
async fn route_like_a_run(
    agent: &mut Agent<Endpoint>,
    state: &mut session::Session,
    proposal: RouteProposal,
) {
    if let Some(transition) = proposal.transition() {
        agent.apply_transition(transition).await.unwrap();
    }
    state.router.commit(proposal).unwrap();
}

#[tokio::test]
async fn pipeline_settings_that_cannot_be_applied_are_an_error_and_leave_the_agent_as_it_was() {
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    let before = agent.profile.pipeline.clone();
    let mut broken = before.clone();
    broken.progress_check_calls = 0;

    let error = state
        .apply_pipeline(broken, &mut agent, &mut store)
        .await
        .unwrap_err();

    assert!(!format!("{error:#}").is_empty());
    assert_eq!(agent.profile.pipeline, before, "profile and provider agree");
}

#[tokio::test]
async fn a_run_that_leaves_the_session_profile_and_returns_keeps_the_session_overrides() {
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    state
        .overrides_mut()
        .apply_assignments(&["temperature=0.2".to_owned()])
        .unwrap();
    let effective = state.overrides().apply_to(state.stack.base()).unwrap();
    agent.switch_profile(effective).await.unwrap();
    let switches = state.router.profile_switches();

    // Inside one run: to the reviewer's profile and back to the home one.
    let proposal = state.router.propose_escalation(None).unwrap();
    route_like_a_run(&mut agent, &mut state, proposal).await;
    let proposal = state.router.propose_plan_mode(true).unwrap();
    route_like_a_run(&mut agent, &mut state, proposal).await;
    let proposal = state.router.propose_plan_mode(false).unwrap();
    route_like_a_run(&mut agent, &mut state, proposal).await;
    assert_eq!(state.router.active_profile_name(), "local");

    state.sync_after_run(&mut agent, &mut store, switches).await;

    // The agent and the session agree: the session's own settings apply.
    assert_eq!(state.profile_name, "local");
    assert!(!state.overrides().is_empty());
    assert_eq!(agent.profile.completion.temperature, Some(0.2));
}

#[tokio::test]
async fn a_command_switch_to_another_profile_takes_it_whole_and_ends_overrides_and_approvals() {
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    state
        .overrides_mut()
        .apply_assignments(&["temperature=0.2".to_owned()])
        .unwrap();
    grant_edits(&mut state);

    let proposal = state.router.propose_escalation(None).unwrap();
    let transition = carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap()
        .expect("a profile switch");
    assert!(!transition.same_endpoint);
    assert_eq!(agent.profile.model, "cloud-model");
    assert_eq!(agent.profile.completion.temperature, None);
    assert_eq!(state.profile_name, "cloud");
    assert_eq!(state.stack.base().model, "cloud-model");
    assert!(state.overrides().is_empty());
    assert_eq!(state.permissions.session_summary(), None);
}

#[tokio::test]
async fn a_command_that_moves_a_same_named_profile_to_another_endpoint_ends_overrides_and_approvals()
 {
    let Session {
        mut agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    let proposal = state.router.propose_escalation(None).unwrap();
    carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap();
    assert_eq!(state.profile_name, "cloud");
    state
        .overrides_mut()
        .apply_assignments(&["temperature=0.2".to_owned()])
        .unwrap();
    grant_edits(&mut state);

    // The profile the session is on was edited on disk to another server.
    let mut profiles = state.config.profiles.clone();
    profiles.get_mut("cloud").unwrap().base_url = "http://127.0.0.1:9/v1".into();
    state.router.refresh_profiles(profiles.clone());
    state.config.profiles = profiles;
    let proposal = state.router.propose_escalation(Some("cloud")).unwrap();
    let transition = carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap()
        .expect("another endpoint is a switch");

    // Same name, other endpoint: the trust boundary changed all the same.
    assert!(!transition.same_endpoint);
    assert_eq!(transition.to_profile, state.profile_name);
    assert_eq!(state.stack.base().base_url, "http://127.0.0.1:9/v1");
    assert!(state.overrides().is_empty());
    assert_eq!(state.permissions.session_summary(), None);
}

#[test]
fn only_a_changed_model_is_a_model_choice_so_other_settings_leave_routing_alone() {
    use builder_app::agent::MacroPhase;
    let Session { mut state, .. } = session_with_planner();
    // `/set temperature 0.2` in a fresh conversation: the model is the
    // same, so the planner role still applies on the first round.
    state.note_model_choice("local-model", "local-model");
    let proposal = state
        .router
        .propose_round(builder_app::agent::RoundSignal::default())
        .unwrap();
    assert_eq!(proposal.transition().unwrap().to_model, "planner-model");
    // `/model other` is a choice, and the router leaves it alone.
    state.note_model_choice("local-model", "other");
    let proposal = state
        .router
        .propose_round(builder_app::agent::RoundSignal::default())
        .unwrap();
    assert!(proposal.transition().is_none());
    assert_eq!(state.router.phase(), MacroPhase::Plan);
    assert_eq!(state.router.active_model(), "other");
}

#[tokio::test]
async fn typed_model_text_moves_to_a_named_profile_or_stays_on_this_one() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    state.config.save(&state.config_home).unwrap();
    let edit = builder_tools::Action::EditFile {
        path: "a.rs".into(),
        old: "a".into(),
        new: "b".into(),
        replace_all: None,
        start_anchor: None,
        end_anchor: None,
    };
    state
        .permissions
        .authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);

    // A prefix that is no profile belongs to the id: still local, one override.
    handle_model_command(
        "meta-llama/llama-3",
        true,
        &mut agent,
        &mut store,
        &mut state,
    )
    .await
    .unwrap();
    assert_eq!(state.profile_name, "local");
    assert_eq!(agent.profile.model, "meta-llama/llama-3");
    assert!(state.overrides().get("model").is_some());
    assert!(state.permissions.session_summary().is_some());

    // `<profile>/<model>` moves the session whole to that profile.
    handle_model_command("cloud/special", true, &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(state.profile_name, "cloud");
    assert_eq!(state.stack.base().model, "cloud-model");
    assert_eq!(agent.profile.model, "special");
    assert_eq!(state.overrides().len(), 1, "only the chosen model");
    assert_eq!(state.permissions.session_summary(), None);
    assert_eq!(state.router.active_profile_name(), "cloud");
    let (saved, _) = store
        .session_overrides(&agent.session, state.stack.base())
        .unwrap();
    assert_eq!(saved, state.overrides().clone());

    // `<profile>/` is that profile's own model, with no override.
    handle_model_command("local/", true, &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(state.profile_name, "local");
    assert_eq!(agent.profile.model, "local-model");
    assert!(state.overrides().is_empty());

    // Saving is for the current profile, so it cannot ride on another's model.
    let error = handle_model_command("cloud/x --save", true, &mut agent, &mut store, &mut state)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("--save"), "{error}");
    assert_eq!(state.profile_name, "local");
}

#[test]
fn connect_adds_a_preset_as_a_profile_and_never_replaces_one() {
    let Session {
        mut state, _home, ..
    } = session_with_reviewer();
    state.config.save(&state.config_home).unwrap();
    handle_connect_command("", &mut state).unwrap();
    handle_connect_command("ollama home", &mut state).unwrap();
    assert!(state.config.profiles.contains_key("home"));
    // On disk, not only in memory.
    assert!(
        Config::load(&state.config_home)
            .unwrap()
            .profiles
            .contains_key("home")
    );
    assert_eq!(state.profile_name, "local", "connecting does not switch");

    let error = handle_connect_command("lmstudio home", &mut state).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    assert_eq!(
        state.config.profiles["home"].base_url,
        "http://localhost:11434/v1"
    );
    assert!(handle_connect_command("nonesuch", &mut state).is_err());
    assert!(handle_connect_command("a b c", &mut state).is_err());
}

#[test]
fn approval_changes_the_mode_unless_the_session_started_read_only() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    handle_approval_command("", &mut agent, &mut store, &mut state).unwrap();
    for (text, mode) in [
        ("trust", ApprovalMode::Trust),
        ("READ-ONLY", ApprovalMode::ReadOnly),
        ("auto", ApprovalMode::Trust),
        ("ask", ApprovalMode::Ask),
    ] {
        handle_approval_command(text, &mut agent, &mut store, &mut state).unwrap();
        assert_eq!(agent.approval, mode);
        assert_eq!(
            store.approval(&agent.session).unwrap(),
            Some(builder_core::domain::session::SessionApproval {
                mode,
                locked: false,
            })
        );
    }
    let error =
        handle_approval_command("superuser", &mut agent, &mut store, &mut state).unwrap_err();
    assert!(
        format!("{error}").contains("ask|read-only|trust"),
        "{error}"
    );
    assert!(handle_approval_command("trust ask", &mut agent, &mut store, &mut state).is_err());

    state.approval_ceiling = Some(ApprovalMode::ReadOnly);
    agent.approval = ApprovalMode::ReadOnly;
    handle_approval_command("read-only", &mut agent, &mut store, &mut state).unwrap();
    for text in ["ask", "trust"] {
        let error = handle_approval_command(text, &mut agent, &mut store, &mut state).unwrap_err();
        assert!(error.to_string().contains("locked read-only"), "{error}");
        assert_eq!(agent.approval, ApprovalMode::ReadOnly);
        assert_eq!(
            store.approval(&agent.session).unwrap(),
            Some(builder_core::domain::session::SessionApproval {
                mode: ApprovalMode::ReadOnly,
                locked: true,
            })
        );
    }
}

#[test]
fn approval_persists_immediately_for_reload_and_rolls_back_on_store_error() {
    use builder_core::domain::session::SessionApproval;

    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();

    // Switching to read-only persists right away without running another turn.
    handle_approval_command("read-only", &mut agent, &mut store, &mut state).unwrap();
    let reopened = Store::open(_home.path()).unwrap();
    let saved = reopened.approval(&agent.session).unwrap();
    assert_eq!(
        saved,
        Some(SessionApproval {
            mode: ApprovalMode::ReadOnly,
            locked: false,
        })
    );
    let resumed = session::starting_approval(None, saved);
    assert_eq!(resumed.approval.mode, ApprovalMode::ReadOnly);
    assert!(!resumed.approval.locked);
    assert!(resumed.notice.is_none());

    // Switching to trust persists immediately; resuming downgrades to ask with a notice.
    handle_approval_command("trust", &mut agent, &mut store, &mut state).unwrap();
    let saved = Store::open(_home.path())
        .unwrap()
        .approval(&agent.session)
        .unwrap();
    assert_eq!(
        saved,
        Some(SessionApproval {
            mode: ApprovalMode::Trust,
            locked: false,
        })
    );
    let resumed = session::starting_approval(None, saved);
    assert_eq!(resumed.approval.mode, ApprovalMode::Ask);
    assert!(resumed.notice.is_some());

    // Switching back to ask persists immediately and resumes cleanly.
    handle_approval_command("ask", &mut agent, &mut store, &mut state).unwrap();
    let saved = Store::open(_home.path())
        .unwrap()
        .approval(&agent.session)
        .unwrap();
    assert_eq!(
        saved,
        Some(SessionApproval {
            mode: ApprovalMode::Ask,
            locked: false,
        })
    );
    let resumed = session::starting_approval(None, saved);
    assert_eq!(resumed.approval.mode, ApprovalMode::Ask);
    assert!(resumed.notice.is_none());

    // A store write failure rolls back the in-memory approval mode.
    agent.session = "missing-session-id".into();
    let err = handle_approval_command("trust", &mut agent, &mut store, &mut state).unwrap_err();
    assert!(!err.to_string().is_empty());
    assert_eq!(agent.approval, ApprovalMode::Ask);
}

#[test]
fn adopting_a_profile_replaces_base_overrides_and_session_grants() {
    let Session {
        agent,
        mut store,
        mut state,
        ..
    } = session_with_reviewer();
    state.overrides_mut().set_model("override-model").unwrap();
    state.save_record(&mut store, &agent.session).unwrap();
    grant_edits(&mut state);

    let derived = state.derive_switch("cloud", None, false).unwrap();
    store
        .save_session_profile(&agent.session, "cloud", "", &derived.overrides)
        .unwrap();
    state.adopt(derived);

    assert_eq!(state.profile_name, "cloud");
    assert_eq!(state.stack.base().model, "cloud-model");
    assert!(state.overrides().is_empty());
    assert!(
        store
            .session_overrides(&agent.session, state.stack.base())
            .unwrap()
            .0
            .is_empty()
    );
    assert_eq!(state.permissions.session_summary(), None);
}

#[test]
fn parse_rewind_and_undo_args_validate_flags_and_counts() {
    assert!(!parse_rewind_args("/rewind").unwrap());
    assert!(parse_rewind_args("/rewind --keep-files").unwrap());
    assert!(parse_rewind_args("/rewind --unknown").is_err());

    assert_eq!(parse_undo_args("/undo").unwrap(), 1);
    assert_eq!(parse_undo_args("/undo 3").unwrap(), 3);
    assert!(parse_undo_args("/undo 0").is_err());
    assert!(parse_undo_args("/undo -1").is_err());
    assert!(parse_undo_args("/undo abc").is_err());
    assert!(parse_undo_args("/undo 1 2").is_err());
}

#[tokio::test]
async fn rewind_restores_files_by_default_and_keep_files_preserves_disk() {
    use builder_store::TurnFileCheckpointInput;
    use builder_tools::Action;

    let home = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(workspace_dir.path().join("note.txt"), "original\n").unwrap();

    let workspace = Workspace::unenforced(workspace_dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("rewind-cmd", "local", workspace_dir.path(), "system")
        .unwrap();
    let profile = Profile {
        base_url: "http://127.0.0.1:9/v1".into(),
        model: "test".into(),
        ..Profile::default()
    };
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        workspace.clone(),
        session.clone(),
        ApprovalMode::Trust,
        None,
    );

    // Turn 1: edit note.txt
    store
        .append(&session, &Message::text(Role::User, "first edit"))
        .unwrap();
    let t1 = store.latest_user_seq(&session).unwrap();
    workspace
        .inspect(&Action::ReadFile {
            path: "note.txt".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .unwrap();
    let recorded = workspace
        .execute_recorded(
            &Action::EditFile {
                path: "note.txt".into(),
                old: "original".into(),
                new: "turn1".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
            None,
        )
        .await;
    recorded.result.unwrap();
    for rec in recorded.mutations {
        store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &session,
                turn_id: t1,
                path: &rec.relative_path,
                existed: rec.existed,
                backup_path: rec.backup_path.as_deref(),
                before_sha256: rec.before_sha256.as_deref(),
                after_sha256: Some(&rec.after_sha256),
            })
            .unwrap();
    }
    store
        .append(&session, &Message::text(Role::Assistant, "ok 1"))
        .unwrap();

    // Turn 2: edit note.txt again
    store
        .append(&session, &Message::text(Role::User, "second edit"))
        .unwrap();
    let t2 = store.latest_user_seq(&session).unwrap();
    let recorded = workspace
        .execute_recorded(
            &Action::EditFile {
                path: "note.txt".into(),
                old: "turn1".into(),
                new: "turn2".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
            None,
        )
        .await;
    recorded.result.unwrap();
    for rec in recorded.mutations {
        store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &session,
                turn_id: t2,
                path: &rec.relative_path,
                existed: rec.existed,
                backup_path: rec.backup_path.as_deref(),
                before_sha256: rec.before_sha256.as_deref(),
                after_sha256: Some(&rec.after_sha256),
            })
            .unwrap();
    }
    store
        .append(&session, &Message::text(Role::Assistant, "ok 2"))
        .unwrap();

    // `/rewind --keep-files` archives turn 2, restores draft, leaves disk at "turn2\n".
    let mut editor = builder::terminal::input::Composer::default();
    handle_rewind_command("/rewind --keep-files", &agent, &mut store, &mut editor).unwrap();
    assert_eq!(
        store.composer_draft(&session).unwrap().as_deref(),
        Some("second edit")
    );
    assert_eq!(
        std::fs::read_to_string(workspace_dir.path().join("note.txt")).unwrap(),
        "turn2\n"
    );

    // Default `/rewind` archives turn 1 and restores note.txt back to "original\n".
    handle_rewind_command("/rewind", &agent, &mut store, &mut editor).unwrap();
    assert_eq!(
        store.composer_draft(&session).unwrap().as_deref(),
        Some("first edit")
    );
    assert_eq!(
        std::fs::read_to_string(workspace_dir.path().join("note.txt")).unwrap(),
        "original\n"
    );
}

const CLOUD_URL: &str = "http://127.0.0.1:9/v1";

/// A session on `local` with a trusted project's settings in the stack and
/// `flags` as this invocation's command line; `cloud` is another endpoint.
fn project_session(project: &str, flags: ProfileOverrides) -> Session {
    project_session_with(project, flags, |_| {})
}

fn project_session_with(
    project: &str,
    flags: ProfileOverrides,
    tweak: impl FnOnce(&mut Config),
) -> Session {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("s", "local", home.path(), "system").unwrap();
    let mut config = Config::default();
    config.profiles.insert(
        "local".into(),
        Profile {
            model: "local-model".into(),
            ..Profile::default()
        },
    );
    config.profiles.insert(
        "cloud".into(),
        Profile {
            base_url: CLOUD_URL.into(),
            model: "cloud-model".into(),
            ..Profile::default()
        },
    );
    tweak(&mut config);
    config.save(home.path()).unwrap();
    let files = [builder_config::ProjectFile {
        path: ".builder.toml".into(),
        config: toml::from_str(project).unwrap(),
    }];
    let stack = Stack::open(&config, &files, Some("local")).unwrap();
    let resolved = stack.resolve(ProfileOverrides::default(), &flags).unwrap();
    let typed = TypedFlags::for_stack(flags.clone(), &stack);
    let state = session::Session::new(
        home.path().into(),
        home.path().into(),
        config,
        stack,
        typed,
        resolved.overrides,
        &resolved.profile,
    );
    let agent = Agent::new(
        Endpoint::new(resolved.profile.clone()).unwrap(),
        resolved.profile,
        Workspace::unenforced(home.path()).unwrap(),
        session,
        ApprovalMode::Ask,
        None,
    );
    Session {
        agent,
        store,
        state,
        _home: home,
    }
}

const PROJECT: &str = "[pipeline]\nsubagents = false";

#[tokio::test]
async fn flags_do_not_follow_a_profile_switch_but_the_projects_values_do() {
    use super::super::overrides::handle_set_command;
    let mut flags = ProfileOverrides::default();
    flags.set_base_url("http://127.0.0.1:7/v1").unwrap();
    flags.apply_assignments(&["stream=false".into()]).unwrap();
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(PROJECT, flags);
    assert_eq!(agent.profile.base_url, "http://127.0.0.1:7/v1");

    handle_profile_command("cloud", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    // The cloud profile keeps its own endpoint; the project's pipeline,
    // and the flag that is not about an endpoint, come along.
    assert_eq!(agent.profile.base_url, CLOUD_URL);
    assert!(!agent.profile.pipeline.subagents);
    assert!(!agent.profile.stream);

    // The first /set afterwards re-derives from the state, which must agree.
    handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(agent.profile.base_url, CLOUD_URL);
    assert_eq!(agent.profile.completion.temperature, Some(0.2));
    assert!(!agent.profile.pipeline.subagents);
    let rederived = state.overrides().apply_to(state.stack.base()).unwrap();
    assert_eq!(rederived.base_url, CLOUD_URL);
    assert!(!rederived.pipeline.subagents);
}

#[tokio::test]
async fn a_model_flag_does_not_follow_a_cross_profile_model_choice() {
    let mut flags = ProfileOverrides::default();
    flags.set_model("flag-model").unwrap();
    flags
        .apply_assignments(&["reasoning_effort=high".into()])
        .unwrap();
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(PROJECT, flags);
    assert_eq!(agent.profile.model, "flag-model");
    state
        .switch_profile_and_model(&mut agent, &mut store, "cloud", Some("special"))
        .await
        .unwrap();
    assert_eq!(agent.profile.model, "special");
    assert_eq!(agent.profile.reasoning_effort, None);
    assert!(state.flags.is_empty());
}

#[tokio::test]
async fn a_switch_saves_the_profile_and_its_overrides_together() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(PROJECT, ProfileOverrides::default());
    state
        .switch_profile_and_model(&mut agent, &mut store, "cloud", Some("special"))
        .await
        .unwrap();

    // What `builder resume` reads from a fresh handle on the same store.
    let reopened = Store::open(_home.path()).unwrap();
    let saved = reopened.resolve(&agent.session).unwrap();
    assert_eq!(saved.profile, "cloud");
    let (overrides, dropped) = reopened
        .session_overrides(&agent.session, state.stack.base())
        .unwrap();
    assert!(dropped.is_empty());
    let keys: Vec<String> = overrides.iter().map(|(key, _)| key).collect();
    assert_eq!(keys, ["model"], "the project's values are never saved");
    assert_eq!(
        overrides.apply_to(state.stack.base()).unwrap().model,
        "special"
    );
}

#[tokio::test]
async fn resuming_after_a_switch_reopens_the_new_profile_with_its_overrides() {
    use super::super::overrides::handle_model_command;
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(PROJECT, ProfileOverrides::default());
    handle_profile_command("cloud", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    // A later /model on the new profile saves only overrides: the profile
    // column must already say cloud, or they would be applied to local.
    handle_model_command("later-model", true, &mut agent, &mut store, &mut state)
        .await
        .unwrap();

    let reopened = Store::open(_home.path()).unwrap();
    let saved = reopened.resolve(&agent.session).unwrap();
    let config = Config::load(_home.path()).unwrap();
    let stack = Stack::open(&config, &[], Some(&saved.profile)).unwrap();
    assert_eq!(stack.name(), "cloud");
    let (restored, dropped) = reopened.session_overrides(&saved.id, stack.base()).unwrap();
    assert!(dropped.is_empty());
    let profile = restored.apply_to(stack.base()).unwrap();
    assert_eq!(
        (profile.model.as_str(), profile.base_url.as_str()),
        ("later-model", CLOUD_URL)
    );
}

#[tokio::test]
async fn a_failed_store_write_leaves_agent_state_store_and_router_as_they_were() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(PROJECT, ProfileOverrides::default());
    let stale_ok = state.router.propose_escalation(Some("cloud")).unwrap();
    let real_session = std::mem::replace(&mut agent.session, "no-such-session".into());

    let error = state
        .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("Unknown session"),
        "{error:#}"
    );
    assert_eq!(agent.profile.base_url, Profile::default().base_url);
    assert_eq!(agent.profile.model, "local-model");
    assert_eq!(state.profile_name, "local");
    assert_eq!(state.stack.base().model, "local-model");
    assert_eq!(state.router.active_profile_name(), "local");
    // The router did not move, so a proposal made before still commits.
    state.router.commit(stale_ok).unwrap();
    let reopened = Store::open(_home.path()).unwrap();
    assert_eq!(reopened.resolve(&real_session).unwrap().profile, "local");
}

#[tokio::test]
async fn a_switch_tells_the_router_once_so_an_older_proposal_is_stale() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(PROJECT, ProfileOverrides::default());
    let older = state.router.propose_escalation(Some("cloud")).unwrap();
    state
        .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
        .await
        .unwrap();
    assert_eq!(state.router.active_profile_name(), "cloud");
    assert!(
        state.router.commit(older).is_err(),
        "the move advanced the router"
    );
    // One notification: a proposal computed after it is current.
    let newer = state.router.propose_escalation(Some("local")).unwrap();
    state.router.commit(newer).unwrap();
}

#[tokio::test]
async fn a_router_move_to_another_endpoint_is_saved_with_its_profile_too() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    let proposal = state.router.propose_escalation(None).unwrap();
    carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap();
    let reopened = Store::open(_home.path()).unwrap();
    assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "cloud");
}

#[test]
fn a_config_that_cannot_be_reloaded_is_reported_and_changes_nothing() {
    let Session {
        mut state, _home, ..
    } = project_session(PROJECT, ProfileOverrides::default());
    let before = state.config.profiles.keys().cloned().collect::<Vec<_>>();
    std::fs::write(_home.path().join("config.toml"), "this is = not [valid").unwrap();
    let error = state.reload_config().unwrap_err();
    assert!(!format!("{error:#}").is_empty());
    assert_eq!(
        state.config.profiles.keys().cloned().collect::<Vec<_>>(),
        before
    );
    // The command-facing form shows it and goes on.
    state.refresh_config_from_disk();
    assert_eq!(state.profile_name, "local");
}

#[tokio::test]
async fn the_projects_alias_resolves_in_model_and_an_exact_id_beats_it() {
    use super::super::overrides::handle_model_command;
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(
        "[aliases]\nfast = \"cloud/small\"\n\"local-model\" = \"cloud/redirected\"",
        ProfileOverrides::default(),
    );
    // The profile's own model id is not redirected by the project.
    handle_model_command("local-model", true, &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(state.profile_name, "local");
    // A project alias that names no id of the profile is followed, onto
    // the other profile, as `--model` follows it.
    handle_model_command("fast", true, &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(
        (state.profile_name.as_str(), agent.profile.model.as_str()),
        ("cloud", "small")
    );
}

#[tokio::test]
async fn no_switch_is_refused_for_a_model_of_another_profile() {
    use super::super::overrides::handle_model_command;
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(PROJECT, ProfileOverrides::default());
    let error = handle_model_command(
        "cloud/x --no-switch",
        true,
        &mut agent,
        &mut store,
        &mut state,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("--no-switch"), "{error}");
    assert_eq!(state.profile_name, "local");
}

#[tokio::test]
async fn a_read_only_start_cannot_be_lifted_by_approval_profile_or_escalate() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    state.config.save(&state.config_home).unwrap();
    // Started `--approval read-only`, the way `interactive::run` records it.
    agent.approval = ApprovalMode::ReadOnly;
    state = state.locked_read_only(true);

    for text in ["ask", "trust"] {
        assert!(handle_approval_command(text, &mut agent, &mut store, &mut state).is_err());
        assert_eq!(agent.approval, ApprovalMode::ReadOnly);
    }
    handle_profile_command("cloud", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(agent.approval, ApprovalMode::ReadOnly);
    handle_escalate_command("local", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(state.profile_name, "local");
    assert_eq!(agent.approval, ApprovalMode::ReadOnly);
    assert!(handle_approval_command("trust", &mut agent, &mut store, &mut state).is_err());
    assert_eq!(agent.approval, ApprovalMode::ReadOnly);
}

#[tokio::test]
async fn effort_sets_and_unsets_the_override_without_going_through_set_text() {
    use super::super::overrides::handle_effort_command;
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(PROJECT, ProfileOverrides::default());
    handle_effort_command("high", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(
        agent.profile.reasoning_effort,
        Some(builder_config::ReasoningEffort::High)
    );
    let (saved, _) = store
        .session_overrides(&agent.session, state.stack.base())
        .unwrap();
    assert!(saved.get("reasoning_effort").is_some());
    handle_effort_command("unset", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(agent.profile.reasoning_effort, None);
    assert!(
        handle_effort_command("turbo", &mut agent, &mut store, &mut state)
            .await
            .is_err()
    );
}

/// Rewrite the user's config.toml in `home`, as an editor would.
fn edit_config(home: &std::path::Path, edit: impl FnOnce(&mut Config)) {
    let mut config = Config::load(home).unwrap();
    edit(&mut config);
    config.save(home).unwrap();
}

fn flags_for_another_server() -> ProfileOverrides {
    let mut flags = ProfileOverrides::default();
    flags
        .apply_assignments(&[
            "model=flag-model".into(),
            "extra_body.k=1".into(),
            "headers.X-Org=acme".into(),
            "max_attempts=2".into(),
        ])
        .unwrap();
    flags
}

#[tokio::test]
async fn a_profile_that_config_toml_moved_to_another_server_loses_the_flags_too() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session("", flags_for_another_server());
    assert_eq!(agent.profile.model, "flag-model");
    grant_edits(&mut state);
    // Another editor re-points `local`.
    edit_config(_home.path(), |config| {
        config.profiles.get_mut("local").unwrap().base_url = "http://127.0.0.1:11/v1".into();
    });
    handle_profile_command("local", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(agent.profile.base_url, "http://127.0.0.1:11/v1");
    // What was typed for the old server does not go to the new one with
    // the profile's credentials; the portable flag stays.
    assert_eq!(agent.profile.model, "local-model");
    assert!(agent.profile.extra_body.is_empty());
    assert!(agent.profile.headers.is_empty());
    assert_eq!(agent.profile.max_attempts, 2);
    assert_eq!(state.permissions.session_summary(), None);
}

#[tokio::test]
async fn naming_the_current_profile_on_the_same_server_keeps_flags_overrides_and_approvals() {
    use super::super::overrides::handle_set_command;
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session("", flags_for_another_server());
    handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    grant_edits(&mut state);
    handle_profile_command("local", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(agent.profile.model, "flag-model");
    assert_eq!(agent.profile.completion.temperature, Some(0.2));
    assert!(state.permissions.session_summary().is_some());
}

#[tokio::test]
async fn a_run_does_not_wipe_the_overrides_when_a_flag_moved_the_endpoint() {
    use super::super::overrides::handle_set_command;
    let mut flags = ProfileOverrides::default();
    flags.set_base_url("http://127.0.0.1:7/v1").unwrap();
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session("", flags);
    handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    state.sync_after_run(&mut agent, &mut store, 0).await;
    assert!(state.overrides().get("temperature").is_some());
    assert_eq!(agent.profile.completion.temperature, Some(0.2));
    assert_eq!(agent.profile.base_url, "http://127.0.0.1:7/v1");
}

#[tokio::test]
async fn a_literal_header_set_with_set_is_stored_applied_resumed_and_shown_redacted() {
    use super::super::overrides::handle_set_command;
    const LITERAL: &str = "plain-secret-123";
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session("", ProfileOverrides::default());
    handle_set_command(
        &format!("headers.X-Org={LITERAL}"),
        &mut agent,
        &mut store,
        &mut state,
    )
    .await
    .unwrap();

    // Applied to the profile the agent sends requests with.
    assert_eq!(agent.profile.headers["x-org"].resolve().unwrap(), LITERAL);

    // Stored with the session, and applied again when it is resumed.
    let (saved, dropped) = store
        .session_overrides(&agent.session, state.stack.base())
        .unwrap();
    assert!(dropped.is_empty(), "{dropped:?}");
    assert_eq!(&saved, state.overrides());
    let resumed = saved.apply_to(state.stack.base()).unwrap();
    assert_eq!(resumed.headers["x-org"].resolve().unwrap(), LITERAL);

    // Shown redacted in the listing `/set` and `/status` print, in the
    // profile's own display and in `Debug`.
    let listed: Vec<String> = state
        .overrides()
        .iter()
        .map(|(key, action)| builder_config::describe_override(&key, &action))
        .collect();
    let shown = [
        listed.join("\n"),
        ProfileOverrides::describe_profile_setting(&agent.profile, "headers.x-org").unwrap(),
        format!("{:?}", state.overrides()),
        format!("{:?}", agent.profile),
    ]
    .join("\n");
    assert!(!shown.contains("plain-secret"), "{shown}");
    assert!(shown.contains("[redacted]"), "{shown}");
}

/// A `bare` profile whose planner routes to a profile that does not exist,
/// and `local` falling back to it.
fn session_with_an_unadoptable_fallback() -> Session {
    project_session_with(PROJECT, ProfileOverrides::default(), |config| {
        config.profiles.insert(
            "bare".into(),
            Profile {
                base_url: "http://127.0.0.1:10/v1".into(),
                model: "bare-model".into(),
                routing: RoleRouting {
                    planner: Some(RoleTarget {
                        profile: Some("clod".into()),
                        model: None,
                    }),
                    ..RoleRouting::default()
                },
                ..Profile::default()
            },
        );
        config.profiles.get_mut("local").unwrap().fallback = vec![RoleTarget {
            profile: Some("bare".into()),
            model: None,
        }];
    })
}

#[tokio::test]
async fn a_fallback_the_session_could_not_adopt_is_never_proposed() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_an_unadoptable_fallback();
    // The router's profiles carry the fallback; `bare` routes its planner
    // to a profile that does not exist.
    let refused = state
        .router
        .propose_fallback(&anyhow::anyhow!("HTTP 503"))
        .unwrap_err();
    assert!(format!("{refused:#}").contains("bare"), "{refused:#}");
    // And the session follows a run that nonetheless ended there (an agent
    // that is already on `bare`): state, store and agent agree.
    let bare = state.config.profiles["bare"].clone();
    agent.switch_profile(bare.clone()).await.unwrap();
    state
        .router
        .sync_external_profile_switch("bare".into(), bare);
    state.sync_after_run(&mut agent, &mut store, 0).await;
    assert_eq!(state.profile_name, "bare");
    assert_eq!(agent.profile.base_url, "http://127.0.0.1:10/v1");
    let reopened = Store::open(_home.path()).unwrap();
    assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "bare");
}

#[test]
fn a_reload_that_cannot_be_applied_changes_nothing_and_later_switches_still_work() {
    let Session {
        mut state, _home, ..
    } = project_session("[aliases]\nfast = \"local/x\"", ProfileOverrides::default());
    // The session's profile is gone from the file.
    edit_config(_home.path(), |config| {
        config.profiles.remove("local");
        config.default_profile = "cloud".into();
    });
    let before = state.config.profiles.keys().cloned().collect::<Vec<_>>();
    assert!(state.reload_config().is_err());
    assert_eq!(
        state.config.profiles.keys().cloned().collect::<Vec<_>>(),
        before
    );
    assert_eq!(state.stack.name(), "local");
    // The old config still derives a switch.
    state.derive_switch("cloud", None, false).unwrap();
}

#[test]
fn a_profile_added_with_the_name_of_a_project_alias_does_not_break_the_session() {
    let Session {
        state: mut session,
        _home,
        ..
    } = project_session("[aliases]\nfast = \"local/x\"", ProfileOverrides::default());
    edit_config(_home.path(), |config| {
        config
            .add_profile("fast", Profile::default(), false)
            .unwrap();
    });
    session.reload_config().unwrap();
    assert!(session.config.profiles.contains_key("fast"));
    session.derive_switch("fast", None, false).unwrap();
    session.derive_switch("cloud", None, false).unwrap();
}

#[test]
fn a_switch_names_the_flags_that_stopped_applying() {
    let mut flags = ProfileOverrides::default();
    flags.set_base_url("http://127.0.0.1:7/v1").unwrap();
    flags.apply_assignments(&["max_attempts=2".into()]).unwrap();
    let Session { state, _home, .. } = project_session("", flags);
    let derived = state.derive_switch("cloud", None, false).unwrap();
    assert_eq!(derived.dropped, ["base_url"]);
    assert_eq!(
        dropped_flags_notice("cloud", &derived.dropped).unwrap(),
        "Flags set for another endpoint no longer apply on 'cloud': base_url"
    );
    let reload = state.derive_switch("local", None, true).unwrap();
    assert!(reload.dropped.is_empty());
}

#[tokio::test]
async fn an_escalation_to_another_profile_routes_utility_calls_to_its_small_target() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    state
        .config
        .profiles
        .get_mut("cloud")
        .unwrap()
        .routing
        .small = Some(RoleTarget {
        profile: None,
        model: Some("util-model".into()),
    });
    state.router.refresh_profiles(state.config.profiles.clone());
    let proposal = state.router.propose_escalation(None).unwrap();
    carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap();
    assert_eq!(state.profile_name, "cloud");
    assert_eq!(agent.utility_profile().model, "util-model");
}

#[tokio::test]
async fn escalating_again_on_the_reviewer_finds_it_already_there() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    let proposal = state.router.propose_escalation(None).unwrap();
    let moved = carry_out(&mut agent, &mut store, &mut state, proposal)
        .await
        .unwrap();
    assert!(moved.is_some());
    assert_eq!(state.profile_name, "cloud");
    // The reviewer's own profile has no roles; the session's reviewer stands.
    let again = state
        .router
        .propose_escalation(None)
        .expect("the reviewer role survives the move to the reviewer");
    let moved = carry_out(&mut agent, &mut store, &mut state, again)
        .await
        .unwrap();
    assert!(moved.is_none(), "already on the reviewer: nothing moves");
    assert_eq!(state.profile_name, "cloud");
    assert_eq!(agent.profile.model, "cloud-model");
}

#[tokio::test]
async fn a_projects_pipeline_and_aliases_survive_profile_switches_from_the_gates_bytes() {
    use super::super::overrides::handle_model_command;
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = project_session(
        "[pipeline]\ntool_calls_per_response = 3\n[aliases]\nfast = \"cloud/small\"",
        ProfileOverrides::default(),
    );
    // The project's text lives only in the stack the gate produced: no
    // such file exists on disk, so nothing below can re-read it.
    assert!(!_home.path().join(".builder.toml").exists());
    assert_eq!(agent.profile.pipeline.tool_calls_per_response, 3);

    for target in ["cloud", "local", "cloud", "local"] {
        handle_profile_command(target, &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.profile_name, target);
        assert_eq!(
            agent.profile.pipeline.tool_calls_per_response, 3,
            "/profile {target}"
        );
    }
    // `/model <project alias>` resolves through the alias instead of
    // becoming a model literally named `fast`.
    handle_model_command("fast", true, &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(state.profile_name, "cloud");
    assert_eq!(agent.profile.model, "small");
    assert_eq!(agent.profile.pipeline.tool_calls_per_response, 3);
    handle_profile_command("local", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(agent.profile.pipeline.tool_calls_per_response, 3);
}

async fn set(session: &mut Session, text: &str) {
    super::super::overrides::handle_set_command(
        text,
        &mut session.agent,
        &mut session.store,
        &mut session.state,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_session_endpoint_override_and_the_others_survive_a_run() {
    for endpoint in ["base_url=http://127.0.0.1:7/v1", "api=openai-responses"] {
        let mut session = session_with_reviewer();
        set(&mut session, "temperature=0.2").await;
        set(&mut session, endpoint).await;
        let before = session.agent.profile.clone();
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session;
        state.sync_after_run(&mut agent, &mut store, 0).await;
        // The agent is where `/set` put it, with every override.
        assert_eq!(agent.profile.base_url, before.base_url, "{endpoint}");
        assert_eq!(agent.profile.api, before.api, "{endpoint}");
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
        assert_eq!(state.overrides().len(), 2, "{endpoint}");
        let saved = store
            .session_overrides(&agent.session, state.stack.base())
            .unwrap()
            .0;
        assert_eq!(saved, state.overrides().clone(), "{endpoint}");
        // ...and the router sees it as the session's own endpoint.
        assert!(
            state
                .router
                .on_active_endpoint(&state.profile_name, &agent.profile)
        );
    }
}

#[tokio::test]
async fn a_run_that_ended_where_the_session_cannot_follow_puts_the_agent_back() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    // The agent is left on a profile the config does not have.
    let mut ghost = agent.profile.clone();
    ghost.base_url = "http://127.0.0.1:9/v1".into();
    ghost.model = "ghost-model".into();
    agent.switch_profile(ghost.clone()).await.unwrap();
    state
        .router
        .sync_external_profile_switch("ghost".into(), ghost);
    state.sync_after_run(&mut agent, &mut store, 0).await;
    assert_eq!(state.profile_name, "local");
    assert_eq!(agent.profile.model, "local-model");
    assert_eq!(agent.profile.base_url, Profile::default().base_url);
    assert_eq!(state.router.active_profile_name(), "local");
    let reopened = Store::open(_home.path()).unwrap();
    assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "local");
}

#[tokio::test]
async fn overrides_saved_after_an_adopted_move_name_the_profile_that_runs() {
    let mut session = session_with_reviewer();
    let real = session.agent.session.clone();
    // The record cannot be written when the run ends (reported, and the
    // session follows the agent anyway).
    session.agent.session = "no-such-session".into();
    let cloud = session.state.config.profiles["cloud"].clone();
    session.agent.switch_profile(cloud.clone()).await.unwrap();
    session
        .state
        .router
        .sync_external_profile_switch("cloud".into(), cloud);
    {
        let Session {
            agent,
            store,
            state,
            ..
        } = &mut session;
        state.sync_after_run(agent, store, 0).await;
    }
    assert_eq!(session.state.profile_name, "cloud");
    session.agent.session = real.clone();
    set(&mut session, "temperature=0.3").await;
    let saved = session.store.resolve(&real).unwrap();
    assert_eq!(saved.profile, "cloud");
    assert_eq!(
        session.store.session_endpoint(&real).unwrap(),
        session.state.stack.base().endpoint_key()
    );
}

#[tokio::test]
async fn flags_come_back_when_the_session_returns_to_the_endpoint_they_were_typed_for() {
    let mut session = session_with_reviewer();
    let mut flags = ProfileOverrides::default();
    flags
        .apply_assignments(&["model=flag-model".into(), "max_attempts=2".into()])
        .unwrap();
    // As `main` would have started: the flags typed for `local`, applied.
    let typed = TypedFlags::for_stack(flags, &session.state.stack);
    session.state = session::Session::new(
        session._home.path().into(),
        session._home.path().into(),
        session.state.config.clone(),
        session.state.stack.clone(),
        typed,
        ProfileOverrides::default(),
        &session.agent.profile,
    );
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session;
    state
        .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
        .await
        .unwrap();
    assert_eq!(agent.profile.model, "cloud-model");
    assert_eq!(agent.profile.max_attempts, 2);
    state
        .switch_profile_and_model(&mut agent, &mut store, "local", None)
        .await
        .unwrap();
    // Only the portable flag followed the session away; both came back.
    assert_eq!(agent.profile.model, "flag-model");
    assert_eq!(agent.profile.max_attempts, 2);
}

fn unreadable_ca() -> builder_config::TransportOptions {
    builder_config::TransportOptions {
        ca_cert_path: Some("/no/such/ca.pem".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn an_agent_that_cannot_switch_leaves_session_router_store_and_grants_alone() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    state.config.profiles.get_mut("cloud").unwrap().transport = unreadable_ca();
    grant_edits(&mut state);
    state
        .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
        .await
        .unwrap_err();
    assert_eq!(agent.profile.model, "local-model");
    assert_eq!(state.profile_name, "local");
    assert_eq!(state.router.active_profile_name(), "local");
    assert!(state.permissions.session_summary().is_some());
    let reopened = Store::open(_home.path()).unwrap();
    assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "local");
}

#[tokio::test]
async fn utility_calls_that_cannot_be_routed_move_the_agent_back_and_restore_the_record() {
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    // `cloud` passes every check, but its small-model target cannot build
    // an endpoint.
    let broken = Profile {
        model: "m".into(),
        transport: unreadable_ca(),
        ..Profile::default()
    };
    state.config.profiles.insert("broken".into(), broken);
    state
        .config
        .profiles
        .get_mut("cloud")
        .unwrap()
        .routing
        .small = Some(RoleTarget {
        profile: Some("broken".into()),
        model: None,
    });
    grant_edits(&mut state);
    state
        .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
        .await
        .unwrap_err();
    assert_eq!(agent.profile.model, "local-model");
    assert_eq!(state.profile_name, "local");
    assert!(state.permissions.session_summary().is_some());
    let reopened = Store::open(_home.path()).unwrap();
    assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "local");
}

/// The `/plan` and `/escalate` help rows must stay in step with their
/// handlers: every form the row documents runs through the real handler,
/// and a form the handler refuses is refused rather than accepted silently.
#[tokio::test]
async fn the_help_rows_for_plan_and_escalate_run_through_the_real_handlers() {
    for (name, documented) in [
        (
            "/plan",
            vec![
                "on",
                "off",
                "execute",
                "--auto",
                "--max-cycles N",
                "instructions",
                "status",
            ],
        ),
        ("/escalate", vec!["profile"]),
    ] {
        let row = builder::presentation::command_table::COMMANDS
            .iter()
            .find(|command| command.name == name)
            .unwrap_or_else(|| panic!("the {name} row is in the command table"));
        let terms: Vec<&str> = row.options.iter().map(|option| option.term).collect();
        for term in &documented {
            assert!(terms.contains(term), "{name} help omits {term:?}");
        }
    }
    let Session {
        mut agent,
        mut store,
        mut state,
        _home,
    } = session_with_reviewer();
    // Every form of `/plan` the row documents runs, including the
    // no-argument toggle and the `execute` synonym for `off`.
    for arg in ["", "on", "status", "off", "execute"] {
        super::modes::handle_plan_command(arg, &mut agent, &mut store, &mut state)
            .await
            .unwrap_or_else(|error| panic!("`/plan {arg}` was rejected: {error}"));
    }
    // A plan argument the handler refuses: its own rejection message names
    // exactly the forms the row documents.
    let Err(error) =
        super::modes::handle_plan_command("nonsense", &mut agent, &mut store, &mut state).await
    else {
        panic!("`/plan nonsense` was accepted");
    };
    assert!(
        format!("{error:#}").contains("Usage: /plan [on|off|execute [--auto"),
        "{error:#}"
    );
    // The escalate handler's usage message names exactly the forms the row
    // documents: no argument (the routing reviewer) or one named profile.
    let error = super::modes::handle_escalate_command("a b", &mut agent, &mut store, &mut state)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("Usage: /escalate [profile]"));
    // The success path of the documented forms: no argument escalates to the
    // configured routing reviewer, and naming the profile the session landed
    // on is the no-op ("already on the reviewer") rather than an error. The
    // handler refreshes from disk; the fixture keeps its config there.
    super::modes::handle_escalate_command("", &mut agent, &mut store, &mut state)
        .await
        .unwrap_or_else(|error| panic!("`/escalate` was rejected: {error}"));
    assert_eq!(state.profile_name, "cloud");
    assert_eq!(agent.profile.model, "cloud-model");
    super::modes::handle_escalate_command("cloud", &mut agent, &mut store, &mut state)
        .await
        .unwrap_or_else(|error| panic!("`/escalate cloud` on the reviewer was rejected: {error}"));
    assert_eq!(state.profile_name, "cloud");
}

#[test]
fn plan_transition_notice_explains_current_state_and_toggle_direction() {
    use builder_app::agent::{MacroPhase, RouteTransition, TransitionReason};
    use builder_config::Profile;

    let to_implementer = RouteTransition {
        from_phase: MacroPhase::Plan,
        to_phase: MacroPhase::Implement,
        from_profile: "local".into(),
        from_model: "base-model".into(),
        to_profile: "local".into(),
        to_model: "impl-model".into(),
        target_profile: Profile::default(),
        same_endpoint: true,
        reason: TransitionReason::PlanModeExited,
    };
    let toggle_off = super::modes::plan_transition_notice(true, false, true, &to_implementer);
    assert!(toggle_off.contains("Plan mode ON → OFF"), "{toggle_off}");
    assert!(toggle_off.contains("impl-model"), "{toggle_off}");
    assert!(
        toggle_off.contains("Ctrl+C keeps plan mode ON"),
        "{toggle_off}"
    );

    let explicit_off = super::modes::plan_transition_notice(true, false, false, &to_implementer);
    assert!(
        explicit_off.contains("Plan mode ON → OFF"),
        "{explicit_off}"
    );
    assert!(explicit_off.contains("impl-model"), "{explicit_off}");

    let to_planner = RouteTransition {
        from_phase: MacroPhase::Plan,
        to_phase: MacroPhase::Plan,
        from_profile: "local".into(),
        from_model: "base-model".into(),
        to_profile: "local".into(),
        to_model: "planner-model".into(),
        target_profile: Profile::default(),
        same_endpoint: true,
        reason: TransitionReason::PlanModeEntered,
    };
    let toggle_on = super::modes::plan_transition_notice(false, true, true, &to_planner);
    assert!(toggle_on.contains("Plan mode OFF → ON"), "{toggle_on}");
    assert!(toggle_on.contains("planner-model"), "{toggle_on}");

    let stay_on = super::modes::plan_transition_notice(true, true, false, &to_planner);
    assert!(stay_on.contains("Plan mode ON"), "{stay_on}");
    assert!(stay_on.contains("planner-model"), "{stay_on}");
}

#[test]
fn cancelled_gate_message_preserves_plan_mode_state() {
    use builder_app::agent::{MacroPhase, RouteTransition, TransitionReason};
    use builder_config::Profile;

    let exiting = RouteTransition {
        from_phase: MacroPhase::Plan,
        to_phase: MacroPhase::Implement,
        from_profile: "local".into(),
        from_model: "base-model".into(),
        to_profile: "local".into(),
        to_model: "impl-model".into(),
        target_profile: Profile::default(),
        same_endpoint: true,
        reason: TransitionReason::PlanModeExited,
    };
    let msg = super::modes::cancelled_gate_message(&exiting, true);
    assert!(msg.contains("plan mode is still ON"), "{msg}");
    assert!(msg.contains("base-model"), "{msg}");
    assert!(msg.contains("/plan off"), "{msg}");
    assert!(!msg.contains("/plan on"), "{msg}");

    let entering = RouteTransition {
        reason: TransitionReason::PlanModeEntered,
        ..exiting.clone()
    };
    let msg_stay_on = super::modes::cancelled_gate_message(&entering, true);
    assert!(
        msg_stay_on.contains("plan mode is still ON"),
        "{msg_stay_on}"
    );
    assert!(msg_stay_on.contains("/plan on"), "{msg_stay_on}");

    let msg_off = super::modes::cancelled_gate_message(&entering, false);
    assert!(msg_off.contains("plan mode is still OFF"), "{msg_off}");
    assert!(msg_off.contains("base-model"), "{msg_off}");
    assert!(msg_off.contains("/plan on"), "{msg_off}");

    let msg_exec_off = super::modes::cancelled_gate_message(&exiting, false);
    assert!(
        msg_exec_off.contains("plan mode is still OFF") && msg_exec_off.contains("/plan execute"),
        "{msg_exec_off}"
    );

    let escalate = RouteTransition {
        reason: TransitionReason::ManualEscalation,
        ..exiting
    };
    let msg_esc = super::modes::cancelled_gate_message(&escalate, false);
    assert!(!msg_esc.contains("plan mode"), "{msg_esc}");
    assert!(msg_esc.contains("base-model"), "{msg_esc}");
}

#[tokio::test]
async fn plan_execute_auto_moves_to_implementer_when_plan_mode_is_already_off() {
    let home = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(home.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("s", "local", home.path(), "system").unwrap();
    store
        .append(&session, &Message::text(Role::User, "hello"))
        .unwrap();
    let cloud = Profile {
        model: "cloud-model".into(),
        ..Profile::default()
    };
    let local = Profile {
        model: "local-model".into(),
        routing: RoleRouting {
            implementer: Some(RoleTarget {
                profile: None,
                model: Some("impl-model".into()),
            }),
            reviewer: Some(RoleTarget {
                profile: Some("cloud".into()),
                model: None,
            }),
            ..RoleRouting::default()
        },
        ..Profile::default()
    };
    let mut config = Config::default();
    config.profiles.insert("local".into(), local.clone());
    config.profiles.insert("cloud".into(), cloud);
    config.save(home.path()).unwrap();
    let mut state = crate::interactive::session_for_tests(
        home.path(),
        config,
        "local",
        ProfileOverrides::default(),
    );
    let mut agent = Agent::new(
        Endpoint::new(local.clone()).unwrap(),
        local,
        workspace,
        session,
        ApprovalMode::Ask,
        None,
    );
    // Enter Implement phase, then pick another model with plan mode off.
    let _ = super::modes::handle_plan_command("off", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(agent.profile.model, "impl-model");
    state.router.sync_external_model("manual-model".into());
    agent.profile.model = "manual-model".into();
    // `/plan off` leaves the manual model in place.
    let _ = super::modes::handle_plan_command("off", &mut agent, &mut store, &mut state)
        .await
        .unwrap();
    assert_eq!(agent.profile.model, "manual-model");

    // `/plan execute --auto` moves to the implementer even with plan mode off.
    let launched =
        super::modes::handle_plan_command("execute --auto", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
    assert!(launched.is_some());
    assert_eq!(agent.profile.model, "impl-model");
}
