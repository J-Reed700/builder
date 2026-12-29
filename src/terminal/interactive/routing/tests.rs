use super::{
    handle_routing_command,
    screen::chosen,
    tune::{resolve_tune_target, tuned},
    view::{plan_mode_note, row_line, view_of},
};
use anyhow::Result;
use builder_app::{
    agent::{Agent, ApprovalMode, RoleRow},
    session,
};
use builder_config::{Config, ModelSettings, Profile, ProfileOverrides};
use builder_core::domain::session::SessionRepository;
use builder_provider::Endpoint;
use builder_store::Store;
use std::collections::BTreeMap;

struct Fixture {
    agent: Agent<Endpoint>,
    store: Store,
    state: session::Session,
    home: tempfile::TempDir,
    _workspace: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let local = Profile {
        model: "local-model".into(),
        ..Profile::default()
    };
    let cloud = Profile {
        model: "cloud-model".into(),
        base_url: "https://cloud.example/v1".into(),
        ..Profile::default()
    };
    let config = Config {
        default_profile: "local".into(),
        profiles: BTreeMap::from([("local".into(), local.clone()), ("cloud".into(), cloud)]),
        ..Config::default()
    };
    config.save(home.path()).unwrap();
    let state = crate::interactive::session_for_tests(
        home.path(),
        config,
        "local",
        ProfileOverrides::default(),
    );
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("t", "local", workspace.path(), "sys").unwrap();
    let agent = Agent::new(
        Endpoint::new(local.clone()).unwrap(),
        local,
        builder_tools::Workspace::unenforced(workspace.path()).unwrap(),
        session,
        ApprovalMode::ReadOnly,
        None,
    );
    Fixture {
        agent,
        store,
        state,
        home,
        _workspace: workspace,
    }
}

async fn run(f: &mut Fixture, args: &str) -> Result<()> {
    handle_routing_command(args, true, &mut f.agent, &mut f.store, &mut f.state).await
}

fn row(f: &Fixture, role: &str) -> RoleRow {
    let table = f.state.router.role_table();
    table.rows.into_iter().find(|r| r.role == role).unwrap()
}

#[tokio::test]
async fn a_role_is_set_unset_and_reset_through_the_session_overrides() {
    let mut f = fixture();
    run(&mut f, "reviewer cloud/").await.unwrap();
    let reviewer = row(&f, "reviewer");
    assert_eq!(reviewer.target.as_deref(), Some("cloud/"));
    assert_eq!(reviewer.resolved.unwrap().model, "cloud-model");
    assert!(
        f.state
            .overrides()
            .iter()
            .any(|(k, _)| k == "routing.reviewer")
    );
    // The agent's own profile carries the role the router now reads.
    assert!(f.agent.profile.routing.reviewer.is_some());

    run(&mut f, "stall on").await.unwrap();
    assert!(f.state.router.role_table().escalate_on_stall);
    run(&mut f, "reviewer unset").await.unwrap();
    assert!(row(&f, "reviewer").target.is_none());

    run(&mut f, "planner cloud/big").await.unwrap();
    assert_eq!(row(&f, "planner").resolved.unwrap().model, "big");
    run(&mut f, "reset").await.unwrap();
    assert!(row(&f, "planner").target.is_none());
    assert!(!f.state.router.role_table().escalate_on_stall);
    assert!(f.state.overrides().is_empty());

    assert!(run(&mut f, "boss cloud/").await.is_err());
    // A target the router cannot use is shown with its reason, as `/set`
    // would leave it, and never proposed.
    run(&mut f, "planner ghost/").await.unwrap();
    assert!(row(&f, "planner").refusal.unwrap().contains("ghost"));
}

#[tokio::test]
async fn save_writes_only_the_routing_keys_and_clears_only_those() {
    let mut f = fixture();
    let before = serde_json::to_value(&f.state.config.profiles["local"]).unwrap();
    let mut other = f.state.overrides().clone();
    other
        .apply_assignments(&["temperature=0.3".to_owned()])
        .unwrap();
    f.state
        .apply_override_candidate(other, &mut f.agent, &mut f.store)
        .await
        .unwrap();
    run(&mut f, "reviewer cloud/").await.unwrap();
    run(&mut f, "stall on").await.unwrap();
    run(&mut f, "save").await.unwrap();

    let stored = Config::load(f.home.path()).unwrap().profiles["local"].clone();
    assert_eq!(
        stored.routing.reviewer.as_ref().map(ToString::to_string),
        Some("cloud/".to_owned())
    );
    assert!(stored.routing.escalate_on_stall);
    let mut rest = stored;
    rest.routing = builder_config::RoleRouting::default();
    assert_eq!(serde_json::to_value(&rest).unwrap(), before);
    let left: Vec<String> = f.state.overrides().iter().map(|(k, _)| k).collect();
    assert_eq!(left, ["completion.temperature"]);
    assert_eq!(row(&f, "reviewer").target.as_deref(), Some("cloud/"));
}

#[tokio::test]
async fn a_change_while_routed_to_another_profile_keeps_the_agent_on_it() {
    let mut f = fixture();
    run(&mut f, "reviewer cloud/").await.unwrap();
    let proposal = f.state.router.propose_escalation(None).unwrap();
    let transition = proposal.transition().unwrap().clone();
    f.state.router.commit(proposal).unwrap();
    f.agent.apply_transition(&transition).await.unwrap();
    assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
    run(&mut f, "stall on").await.unwrap();
    // Never the home endpoint carrying the cloud model's name.
    assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
    assert_eq!(f.agent.profile.model, "cloud-model");
    assert_eq!(f.state.router.active_profile_name(), "cloud");
    assert!(f.state.router.routing().escalate_on_stall);
}

#[tokio::test]
async fn routing_small_moves_the_agents_utility_calls() {
    let mut f = fixture();
    assert_eq!(f.agent.utility_profile().model, "local-model");
    run(&mut f, "small cloud/").await.unwrap();
    assert_eq!(f.agent.utility_profile().model, "cloud-model");
    run(&mut f, "small unset").await.unwrap();
    assert_eq!(f.agent.utility_profile().model, "local-model");
    run(&mut f, "small cloud/").await.unwrap();
    run(&mut f, "reset").await.unwrap();
    assert_eq!(f.agent.utility_profile().model, "local-model");
}

#[tokio::test]
async fn the_screen_shows_the_routers_table_and_counts_only_routing_changes() {
    let mut f = fixture();
    set(&mut f, "temperature=0.3").await;
    run(&mut f, "reviewer cloud/").await.unwrap();
    run(&mut f, "planner ghost/").await.unwrap();
    run(&mut f, "stall on").await.unwrap();
    let view = view_of(&f.state);
    let line = |role: &str| view.roles.iter().find(|line| line.role == role).unwrap();

    assert_eq!(view.profile, "local");
    // Three routing values; the temperature is not the screen's to save.
    assert_eq!(view.session_changes, 3);
    assert!(view.stall && view.stall_session);
    assert!(!view.cycles_session);
    let reviewer = line("reviewer");
    assert!(reviewer.session && reviewer.refusal.is_none());
    assert_eq!(reviewer.target.as_deref(), Some("cloud/"));
    assert_eq!(reviewer.resolved.as_ref().unwrap().model, "cloud-model");
    assert!(line("planner").refusal.as_ref().unwrap().contains("ghost"));
    let implementer = line("implementer");
    assert!(implementer.target.is_none() && !implementer.session);
}

#[tokio::test]
async fn a_chosen_target_the_router_refuses_is_reported_as_an_alert() {
    let mut f = fixture();
    run(&mut f, "planner ghost/").await.unwrap();
    let (note, alert) = chosen("planner", "ghost/", &f.state);
    assert!(alert, "{note}");
    assert!(note.starts_with("Planner → ghost/") && note.contains("ghost"));
    run(&mut f, "reviewer cloud/").await.unwrap();
    assert_eq!(
        chosen("reviewer", "cloud/", &f.state),
        ("Reviewer → cloud/.".to_owned(), false)
    );
}

/// The fixture's session routed to its reviewer, `cloud`.
async fn routed_to_cloud() -> Fixture {
    let mut f = fixture();
    run(&mut f, "reviewer cloud/").await.unwrap();
    let proposal = f.state.router.propose_escalation(None).unwrap();
    let transition = proposal.transition().unwrap().clone();
    f.state.router.commit(proposal).unwrap();
    f.agent.apply_transition(&transition).await.unwrap();
    assert!(f.state.router.is_away_from_home());
    f
}

/// The model and sampling temperature the session's own profile would run
/// on returning to it.
fn returning_home(f: &Fixture) -> (String, Option<f64>) {
    let proposal = f.state.router.propose_plan_mode(false).unwrap();
    let target = &proposal.transition().unwrap().target_profile;
    (target.model.clone(), target.completion.temperature)
}

async fn set(f: &mut Fixture, text: &str) {
    crate::interactive::overrides::handle_set_command(
        text,
        &mut f.agent,
        &mut f.store,
        &mut f.state,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn settings_changed_while_routed_away_apply_where_the_session_returns() {
    let mut f = routed_to_cloud().await;
    set(&mut f, "temperature=0.3").await;
    // The agent stays on the profile a role put it on.
    assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
    assert_eq!(f.agent.profile.completion.temperature, None);
    // The session's own profile has the setting, and its own model.
    assert_eq!(returning_home(&f), ("local-model".to_owned(), Some(0.3)));
}

#[tokio::test]
async fn save_while_routed_away_keeps_the_agent_on_its_profile_and_the_setting() {
    let mut f = routed_to_cloud().await;
    set(&mut f, "temperature=0.3").await;
    set(&mut f, "save").await;
    assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
    assert_eq!(f.agent.profile.model, "cloud-model");
    let stored = Config::load(f.home.path()).unwrap().profiles["local"].clone();
    assert_eq!(stored.completion.temperature, Some(0.3));
    assert!(f.state.overrides().is_empty());
    assert_eq!(returning_home(&f), ("local-model".to_owned(), Some(0.3)));
}

/// The fixture's session after `/escalate` to its reviewer, `cloud`, which
/// the session follows: `cloud` is its own profile now, and the roles are
/// still those of `local`, the profile it came from.
async fn escalated_to_cloud() -> Fixture {
    let mut f = fixture();
    run(&mut f, "planner cloud/big").await.unwrap();
    run(&mut f, "reviewer cloud/").await.unwrap();
    run(&mut f, "save").await.unwrap();
    escalate(&mut f).await;
    assert_eq!(f.state.profile_name, "cloud");
    assert!(f.state.router.is_away_from_home());
    f
}

async fn escalate(f: &mut Fixture) {
    crate::interactive::session_commands::handle_escalate_command(
        "",
        &mut f.agent,
        &mut f.store,
        &mut f.state,
    )
    .await
    .unwrap();
}

/// The profile, model and server the session goes back to.
fn way_home(f: &Fixture) -> (String, String, String) {
    let proposal = f.state.router.propose_plan_mode(false).unwrap();
    let transition = proposal.transition().unwrap();
    let target = &transition.target_profile;
    (
        transition.to_profile.clone(),
        target.model.clone(),
        target.base_url.clone(),
    )
}

fn targets(f: &Fixture) -> [Option<String>; 2] {
    ["planner", "reviewer"].map(|role| row(f, role).target)
}

#[tokio::test]
async fn a_setting_changed_after_escalating_is_the_reviewers_and_leaves_the_way_home() {
    let mut f = escalated_to_cloud().await;
    let (roles, home) = (targets(&f), way_home(&f));
    assert_eq!(home.0, "local");
    assert_eq!(home.1, "local-model");

    set(&mut f, "temperature=0.3").await;
    // The setting is on the model that answers, not kept for later.
    assert_eq!(f.agent.profile.model, "cloud-model");
    assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
    assert_eq!(f.agent.profile.completion.temperature, Some(0.3));
    assert_eq!(f.state.session_model(), "cloud-model");
    // The roles, and the server the session returns to, are untouched.
    assert_eq!(targets(&f), roles);
    assert_eq!(way_home(&f), home);

    // Saving it writes the reviewer's profile, and moves nothing either.
    set(&mut f, "save").await;
    let stored = Config::load(f.home.path()).unwrap();
    assert_eq!(stored.profiles["cloud"].completion.temperature, Some(0.3));
    assert_eq!(stored.profiles["local"].completion.temperature, None);
    assert_eq!(targets(&f), roles);
}

#[tokio::test]
async fn a_role_changed_after_escalating_leaves_the_others() {
    let mut f = escalated_to_cloud().await;
    let target = |name: &str| Some(name.to_owned());
    run(&mut f, "planner local-planner").await.unwrap();
    assert_eq!(targets(&f), [target("local-planner"), target("cloud/")]);
    // A bare model is one on the profile the roles belong to.
    assert_eq!(row(&f, "planner").resolved.unwrap().profile, "local");
    run(&mut f, "reviewer unset").await.unwrap();
    assert_eq!(targets(&f), [target("local-planner"), None]);
    // Reset is back to what config.toml says for that profile.
    run(&mut f, "reset").await.unwrap();
    assert_eq!(targets(&f), [target("cloud/big"), target("cloud/")]);
}

#[tokio::test]
async fn a_session_override_is_marked_on_an_unset_role_too() {
    let mut f = fixture();
    run(&mut f, "planner unset").await.unwrap();
    let session: Vec<String> = f.state.overrides().iter().map(|(key, _)| key).collect();
    assert_eq!(session, ["routing.planner"]);
    let line = row_line(&row(&f, "planner"), "local", " [session]");
    assert!(line.ends_with("(unset) [session]"), "{line}");
}

#[tokio::test]
async fn the_menu_credits_the_session_profile_whichever_profile_the_agent_is_on() {
    let mut f = routed_to_cloud().await;
    set(&mut f, "temperature=0.3").await;
    let home = f.state.home_profile().unwrap();
    assert_eq!(home.model, "local-model");
    assert_eq!(home.base_url, f.state.stack.base().base_url);
    assert_eq!(home.completion.temperature, Some(0.3));
    assert_eq!(f.state.session_model(), "local-model");
    assert_eq!(f.agent.profile.model, "cloud-model");
}

#[tokio::test]
async fn save_removes_an_unset_role_from_config_toml_and_keeps_later_edits() {
    let mut f = fixture();
    run(&mut f, "planner cloud/").await.unwrap();
    run(&mut f, "save").await.unwrap();
    assert!(
        Config::load(f.home.path()).unwrap().profiles["local"]
            .routing
            .planner
            .is_some()
    );
    run(&mut f, "planner unset").await.unwrap();
    run(&mut f, "reviewer cloud/").await.unwrap();
    // config.toml is edited after the session started.
    let mut config = Config::load(f.home.path()).unwrap();
    config.profiles.get_mut("cloud").unwrap().model = "cloud-2".into();
    config.save(f.home.path()).unwrap();
    run(&mut f, "save").await.unwrap();
    let stored = Config::load(f.home.path()).unwrap();
    assert!(stored.profiles["local"].routing.planner.is_none());
    assert!(stored.profiles["local"].routing.reviewer.is_some());
    assert_eq!(stored.profiles["cloud"].model, "cloud-2");
}

/// The `/routing` help row must stay in step with the handler: every form
/// the row documents runs through the real handler, and a role outside the
/// handler's grammar is refused rather than silently accepted.
#[tokio::test]
async fn the_help_row_documents_every_form_the_handler_accepts() {
    let row = builder::presentation::command_table::COMMANDS
        .iter()
        .find(|command| command.name == "/routing")
        .expect("the /routing row is in the command table");
    let terms: Vec<&str> = row.options.iter().map(|option| option.term).collect();
    // Every role and form the handler's grammar accepts is documented in the row.
    for documented in [
        "planner <target|unset>",
        "implementer <target|unset>",
        "reviewer <target|unset>",
        "small <target|unset>",
        "panel [m1,m2,...|unset]",
        "stall on|off",
        "cycles N",
        "reset",
        "save",
    ] {
        assert!(
            terms.contains(&documented),
            "/routing help omits {documented:?}"
        );
    }
    let mut f = fixture();
    // Every documented form runs through the real handler.
    for args in [
        "",
        "planner cloud/",
        "planner unset",
        "panel local-model,cloud/",
        "panel unset",
        "stall on",
        "stall off",
        "cycles 3",
        "reset",
        "save",
    ] {
        run(&mut f, args)
            .await
            .unwrap_or_else(|error| panic!("`/routing {args}` was rejected: {error}"));
    }
    // A role outside the handler's grammar is refused.
    assert!(run(&mut f, "nonsense cloud/").await.is_err());
}

#[tokio::test]
async fn plan_mode_note_reports_pending_planner_switch_while_in_plan_mode() {
    let mut f = fixture();
    assert!(plan_mode_note(&f.state).is_none());

    // Enter plan mode before routing.planner is set (stays on local-model).
    let proposal = f.state.router.propose_plan_mode(true).unwrap();
    f.state.router.commit(proposal).unwrap();
    let note = plan_mode_note(&f.state).expect("note when plan mode is ON");
    assert!(note.contains("Plan mode is ON"), "{note}");
    assert!(note.contains("local-model"), "{note}");
    assert!(note.contains("/plan off"), "{note}");
    assert!(!note.contains("next turn"), "{note}");

    // Configure routing.planner while still in plan mode on local-model:
    // the router WILL switch on the next turn.
    run(&mut f, "planner planner-model").await.unwrap();
    assert!(
        f.state
            .router
            .propose_round(builder_app::agent::RoundSignal::default())
            .unwrap()
            .transition()
            .is_some()
    );
    let note = plan_mode_note(&f.state).expect("pending switch note");
    assert!(note.contains("Plan mode is ON"), "{note}");
    assert!(note.contains("local-model"), "{note}");
    assert!(note.contains("planner-model"), "{note}");
    assert!(note.contains("next turn or `/plan on`"), "{note}");

    // Picking another model with `/model` while in plan mode stands until
    // the phase changes: the next turn does NOT switch, so only `/plan on`
    // is offered.
    f.state.router.sync_external_model("custom-model".into());
    assert!(
        f.state
            .router
            .propose_round(builder_app::agent::RoundSignal::default())
            .unwrap()
            .transition()
            .is_none()
    );
    let note = plan_mode_note(&f.state).expect("manual switch note after /model");
    assert!(note.contains("custom-model"), "{note}");
    assert!(note.contains("planner-model"), "{note}");
    assert!(!note.contains("next turn"), "{note}");
    assert!(note.contains("run `/plan on`"), "{note}");

    // Escalating while in plan mode keeps plan mode ON and stays on the
    // reviewer: the next turn does NOT switch back to the planner, so only
    // `/plan on` is offered.
    let esc = f.state.router.propose_escalation(Some("cloud")).unwrap();
    f.state.router.commit(esc).unwrap();
    assert!(f.state.router.plan_mode());
    assert!(
        f.state
            .router
            .propose_round(builder_app::agent::RoundSignal::default())
            .unwrap()
            .transition()
            .is_none()
    );
    let note = plan_mode_note(&f.state).expect("manual switch note after /escalate");
    assert!(note.contains("cloud"), "{note}");
    assert!(note.contains("planner-model"), "{note}");
    assert!(!note.contains("next turn"), "{note}");
    assert!(note.contains("run `/plan on`"), "{note}");
}

#[tokio::test]
async fn saving_and_clearing_per_model_settings_persists_and_surfaces_in_routing_view() {
    let mut f = fixture();
    run(&mut f, "reviewer nemochonk-ultra").await.unwrap();

    let (profile, model) = resolve_tune_target(Some("reviewer"), &f.state).unwrap();
    assert_eq!(profile, "local");
    assert_eq!(model, "nemochonk-ultra");

    // An unset role runs on the session's own model.
    let (unset_prof, unset_model) = resolve_tune_target(Some("planner"), &f.state).unwrap();
    assert_eq!(unset_prof, "local");
    assert_eq!(unset_model, "local-model");

    let mut tuned_settings = ModelSettings {
        reasoning_effort: Some(builder_config::ReasoningEffort::High),
        reasoning_history: Some(builder_config::ReasoningHistory::Strip),
        reasoning_budget_tokens: Some(2560),
        ..ModelSettings::default()
    };
    tuned_settings.completion.temperature = Some(1.0);
    tuned_settings.completion.min_p = Some(0.005);

    f.state
        .save_model_settings(
            "local",
            "nemochonk-ultra",
            tuned_settings.clone(),
            &mut f.agent,
        )
        .await
        .unwrap();

    let view = view_of(&f.state);
    let reviewer = view.roles.iter().find(|r| r.role == "reviewer").unwrap();
    assert_eq!(reviewer.tuned_count, 5);
    let summary = reviewer.tuned.as_deref().expect("tuned summary");
    assert!(summary.contains("history=strip"), "{summary}");
    assert!(summary.contains("budget=2560"), "{summary}");
    assert!(summary.contains("min_p=0.005"), "{summary}");

    // Persisted to disk cleanly.
    let on_disk = Config::load(&f.state.config_home).unwrap();
    assert_eq!(
        on_disk.profiles["local"].models.get("nemochonk-ultra"),
        Some(&tuned_settings)
    );

    // Clearing removes the entry from config.toml completely.
    f.state
        .save_model_settings(
            "local",
            "nemochonk-ultra",
            ModelSettings::default(),
            &mut f.agent,
        )
        .await
        .unwrap();
    let cleared = Config::load(&f.state.config_home).unwrap();
    assert!(
        !cleared.profiles["local"]
            .models
            .contains_key("nemochonk-ultra")
    );
    let after = view_of(&f.state);
    let reviewer_after = after.roles.iter().find(|r| r.role == "reviewer").unwrap();
    assert_eq!(reviewer_after.tuned_count, 0);
    assert!(reviewer_after.tuned.is_none());
}

fn temperature(value: f64) -> ModelSettings {
    let mut settings = ModelSettings::default();
    settings.completion.temperature = Some(value);
    settings
}

async fn tune(f: &mut Fixture, target: (&str, &str), settings: ModelSettings) -> Result<()> {
    let (profile, model) = target;
    f.state
        .save_model_settings(profile, model, settings, &mut f.agent)
        .await
        .map(|_| ())
}

fn stored(f: &Fixture, (profile, model): (&str, &str)) -> Option<ModelSettings> {
    let config = Config::load(f.home.path()).unwrap();
    config.profiles[profile].models.get(model).cloned()
}

#[tokio::test]
async fn a_role_is_tuned_by_any_spelling_of_its_name_and_only_where_something_runs() {
    let mut f = fixture();
    let unset = resolve_tune_target(Some("reviewer"), &f.state).unwrap_err();
    assert!(format!("{unset:#}").contains("Reviewer is unset"));
    run(&mut f, "reviewer cloud/").await.unwrap();
    let cloud = ("cloud".to_owned(), "cloud-model".to_owned());
    for name in ["reviewer", "Reviewer", "REVIEWER"] {
        assert_eq!(resolve_tune_target(Some(name), &f.state).unwrap(), cloud);
    }
    run(&mut f, "reviewer ghost/").await.unwrap();
    let ghost = resolve_tune_target(Some("reviewer"), &f.state).unwrap_err();
    assert!(format!("{ghost:#}").contains("does not resolve"));
}

#[tokio::test]
async fn an_unset_role_shows_the_settings_of_the_model_it_runs_on() {
    let mut f = fixture();
    tune(&mut f, ("local", "local-model"), temperature(0.2))
        .await
        .unwrap();
    let tuned = view_of(&f.state).roles.into_iter().map(|r| r.tuned_count);
    // planner, implementer, reviewer (nothing runs on an unset one), small.
    assert_eq!(tuned.collect::<Vec<_>>(), [1, 1, 0, 1]);
}

#[tokio::test]
async fn settings_the_session_could_not_run_on_are_not_written() {
    let mut f = fixture();
    let local = ("local", "local-model");
    set(&mut f, "context_tokens=60000").await;
    // They fit together, but not with the window the session set.
    let settings = ModelSettings {
        context_tokens: Some(200_000),
        max_output_tokens: Some(100_000),
        ..ModelSettings::default()
    };
    let error = tune(&mut f, local, settings).await.unwrap_err();
    assert!(format!("{error:#}").starts_with("Nothing was saved"));
    assert_eq!(stored(&f, local), None);
    // The session goes on as it was.
    set(&mut f, "temperature=0.3").await;
    assert_eq!(f.agent.profile.completion.temperature, Some(0.3));
}

#[tokio::test]
async fn tuning_the_reviewer_after_escalating_applies_to_it_and_leaves_the_routing() {
    let mut f = escalated_to_cloud().await;
    let (roles, home) = (targets(&f), way_home(&f));
    assert_eq!(
        resolve_tune_target(None, &f.state).unwrap(),
        ("cloud".to_owned(), "cloud-model".to_owned())
    );
    tune(&mut f, ("cloud", "cloud-model"), temperature(0.2))
        .await
        .unwrap();
    assert_eq!(f.agent.profile.model, "cloud-model");
    assert_eq!(f.agent.profile.completion.temperature, Some(0.2));
    assert_eq!((targets(&f), way_home(&f)), (roles.clone(), home.clone()));

    // The implementer is unset, so it is the model the session returns to,
    // which takes its settings along.
    let (profile, model) = resolve_tune_target(Some("implementer"), &f.state).unwrap();
    assert_eq!((&*profile, &*model), ("local", "local-model"));
    tune(&mut f, (&profile, &model), temperature(0.4))
        .await
        .unwrap();
    assert_eq!((targets(&f), way_home(&f)), (roles, home));
    assert_eq!(returning_home(&f), ("local-model".to_owned(), Some(0.4)));
    assert_eq!(f.agent.profile.completion.temperature, Some(0.2));
}

#[tokio::test]
async fn tuning_a_model_on_another_profile_reaches_the_utility_calls_on_it() {
    let mut f = fixture();
    run(&mut f, "small cloud/").await.unwrap();
    tune(&mut f, ("cloud", "cloud-model"), temperature(0.2))
        .await
        .unwrap();
    let small = f.agent.utility.as_ref().unwrap();
    assert_eq!(small.profile.model, "cloud-model");
    assert_eq!(small.profile.completion.temperature, Some(0.2));
    assert_eq!(f.agent.profile.model, "local-model");
}

#[tokio::test]
async fn an_entry_changed_elsewhere_is_replaced_only_on_a_second_save() {
    let mut f = fixture();
    let cloud = ("cloud", "cloud-model");
    let mut other = Config::load(f.home.path()).unwrap();
    let profile = other.profiles.get_mut("cloud").unwrap();
    profile
        .models
        .insert("cloud-model".into(), temperature(0.9));
    other.save(f.home.path()).unwrap();

    let error = tune(&mut f, cloud, temperature(0.2)).await.unwrap_err();
    assert!(format!("{error:#}").contains("changed in config.toml"));
    assert_eq!(stored(&f, cloud), Some(temperature(0.9)));
    tune(&mut f, cloud, temperature(0.2)).await.unwrap();
    assert_eq!(stored(&f, cloud), Some(temperature(0.2)));
}

#[tokio::test]
async fn the_report_names_what_the_session_sets_over_the_saved_settings() {
    let mut f = fixture();
    set(&mut f, "temperature=0.7").await;
    let settings = temperature(0.2);
    tune(&mut f, ("local", "local-model"), settings.clone())
        .await
        .unwrap();
    assert_eq!(f.agent.profile.completion.temperature, Some(0.7));
    let (note, alert) = tuned("local", "local-model", &settings, None, &f.state);
    assert!(
        alert && note.contains("sets completion.temperature itself"),
        "{note}"
    );
    let (note, alert) = tuned("cloud", "cloud-model", &settings, None, &f.state);
    assert!(!alert && note.ends_with("temp=0.2."), "{note}");
}

#[tokio::test]
async fn a_model_routing_put_the_session_on_keeps_its_own_settings() {
    let mut f = fixture();
    tune(&mut f, ("local", "big"), temperature(0.2))
        .await
        .unwrap();
    run(&mut f, "reviewer big").await.unwrap();
    escalate(&mut f).await;
    // Another setting rebuilds the agent's profile from the session's.
    set(&mut f, "top_p=0.5").await;
    assert_eq!(f.agent.profile.model, "big");
    assert_eq!(f.agent.profile.completion.temperature, Some(0.2));
    assert_eq!(f.agent.profile.completion.top_p, Some(0.5));
}

#[tokio::test]
async fn after_escalating_settings_are_checked_for_the_reviewers_model_only() {
    let mut f = escalated_to_cloud().await;
    let cloud = ("cloud", "cloud-model");
    let wide = ModelSettings {
        context_tokens: Some(400_000),
        ..ModelSettings::default()
    };
    tune(&mut f, cloud, wide.clone()).await.unwrap();
    // Fits the window of the reviewer's model, and not its profile's own.
    set(&mut f, "max_output_tokens=300000").await;
    let mut warmer = wide;
    warmer.completion.temperature = Some(0.2);
    tune(&mut f, cloud, warmer.clone()).await.unwrap();
    assert_eq!(stored(&f, cloud), Some(warmer));
    assert_eq!(f.agent.profile.max_output_tokens, 300_000);
    assert_eq!(f.agent.profile.completion.temperature, Some(0.2));
}

#[tokio::test]
async fn routing_panel_sets_persists_validates_and_clears_ordered_reviewers() {
    let mut f = fixture();
    run(&mut f, "panel muse-glimmer,nemotron,cloud/")
        .await
        .unwrap();
    let expected = vec![
        "local/muse-glimmer".to_owned(),
        "local/nemotron".to_owned(),
        "cloud/cloud-model".to_owned(),
    ];
    assert_eq!(f.state.config.review_panel, expected);
    assert_eq!(view_of(&f.state).review_panel, expected);
    assert_eq!(Config::load(f.home.path()).unwrap().review_panel, expected);

    // Unknown profile is rejected without overwriting the saved panel.
    assert!(run(&mut f, "panel ghost/model").await.is_err());
    assert_eq!(Config::load(f.home.path()).unwrap().review_panel, expected);

    // `unset` clears the saved panel both in memory and on disk.
    run(&mut f, "panel unset").await.unwrap();
    assert!(f.state.config.review_panel.is_empty());
    assert!(view_of(&f.state).review_panel.is_empty());
    assert!(Config::load(f.home.path()).unwrap().review_panel.is_empty());
}
