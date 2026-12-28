use super::mutations::{ChatChange, apply, escalate};
use crate::remote::{RemoteControl, RemoteOptions};
use axum::http::StatusCode;
use builder_app::agent::{
    ApprovalMode,
    permissions::{ApprovalChoice, PolicyDecision},
};
use builder_config::{Config, ProfileOverrides, RoleTarget, SessionProfileRepository};
use builder_core::domain::session::SessionRepository;
use builder_store::Store;
use builder_tools::Action;

struct Fixture {
    _home: tempfile::TempDir,
    _workspace: tempfile::TempDir,
    control: RemoteControl,
    store: Store,
    id: String,
}

/// `local` has a reviewer: the profile `cloud` (another endpoint) or, when
/// `same_endpoint`, a bigger model on `local` itself.
fn fixture(same_endpoint: bool) -> Fixture {
    fixture_on(same_endpoint, None)
}

/// [`fixture`] on a host that fixes the profile `fixed`, if any.
fn fixture_on(same_endpoint: bool, fixed: Option<&str>) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    let mut cloud = config.profiles["local"].clone();
    cloud.base_url = "https://api.example.com/v1".into();
    cloud.model = "cloud-model".into();
    config.profiles.insert("cloud".into(), cloud);
    config.profiles.get_mut("local").unwrap().routing.reviewer = Some(if same_endpoint {
        RoleTarget {
            profile: None,
            model: Some("big".into()),
        }
    } else {
        RoleTarget {
            profile: Some("cloud".into()),
            model: None,
        }
    });
    config.save(home.path()).unwrap();
    let control = RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        profile: fixed.map(str::to_owned),
        flags: Default::default(),
        approval: ApprovalMode::Ask,
        max_rounds: None,
        origin: "http://127.0.0.1:1".into(),
    })
    .unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("hi", "local", control.workspace(), "system")
        .unwrap();
    Fixture {
        _home: home,
        _workspace: workspace,
        control,
        store,
        id,
    }
}

fn echo() -> Action {
    Action::Shell {
        command: "echo hi".into(),
        timeout_secs: None,
    }
}

/// Record a prefix grant for `echo` in the chat's policy.
fn grant(f: &Fixture) {
    let policy = f.control.shared.policy(&f.id, &Default::default());
    policy
        .lock()
        .unwrap()
        .ask_with(&echo(), |_, _| ApprovalChoice::Prefix);
}

fn granted(f: &Fixture) -> bool {
    let policy = f.control.shared.policy(&f.id, &Default::default());
    let decision = policy.lock().unwrap().evaluate(ApprovalMode::Ask, &echo());
    decision == PolicyDecision::Allow
}

#[test]
fn a_chats_allow_lists_follow_the_config_while_its_grants_stay() {
    let f = fixture(false);
    let allowing = |prefix: &str| builder_config::PermissionsConfig {
        allow_shell_prefixes: vec![prefix.to_owned()],
        ..Default::default()
    };
    let shell = |command: &str| Action::Shell {
        command: command.into(),
        timeout_secs: None,
    };
    let decision = |permissions: &builder_config::PermissionsConfig, command: &str| {
        let policy = f.control.shared.policy(&f.id, permissions);
        let policy = policy.lock().unwrap();
        policy.evaluate(ApprovalMode::Ask, &shell(command))
    };
    assert_eq!(
        decision(&allowing("echo"), "echo hi"),
        PolicyDecision::Allow
    );
    grant(&f);
    // The entry is gone from the config the next run reads, the chat's own
    // grant is not.
    let none = Default::default();
    assert_eq!(decision(&none, "echo hi"), PolicyDecision::Allow);
    assert_eq!(decision(&allowing("ls"), "ls -l"), PolicyDecision::Allow);
    assert_ne!(decision(&none, "ls -l"), PolicyDecision::Allow);
    f.control.shared.forget_grants(&f.id);
    assert_ne!(decision(&none, "echo hi"), PolicyDecision::Allow);
}

#[test]
fn escalation_goes_through_the_admission_every_other_run_uses() {
    let mut f = fixture(false);
    // `cloud` routes its planner to a profile that does not exist: the
    // session could not start on it, so the router must not propose it.
    let home = f._home.path().to_owned();
    let mut config = Config::load(&home).unwrap();
    config.profiles.get_mut("cloud").unwrap().routing.planner = Some(RoleTarget {
        profile: Some("clod".into()),
        model: None,
    });
    config.save(&home).unwrap();
    let error = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
    assert_eq!(f.store.session(&f.id).unwrap().profile, "local");
    drop(error);
}

#[test]
fn a_host_that_fixes_its_profile_refuses_a_reviewer_on_another_with_403() {
    let mut f = fixture_on(false, Some("local"));
    grant(&f);
    let error = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(f.store.session(&f.id).unwrap().profile, "local");
    assert!(granted(&f));
}

#[test]
fn a_chat_saved_on_another_profile_escalates_from_the_one_the_host_fixes() {
    let mut f = fixture_on(true, Some("local"));
    let cloud = Config::load(f._home.path()).unwrap().profiles["cloud"].clone();
    let mut saved = ProfileOverrides::default();
    saved.apply_assignments(&["stream=false".into()]).unwrap();
    f.store
        .save_session_profile(&f.id, "cloud", &cloud.endpoint_key(), &saved)
        .unwrap();
    // `local`'s reviewer, a bigger model there: `cloud` has none.
    let value = escalate(&f.control.shared, &mut f.store, &f.id).unwrap();
    assert_eq!(value["profile"], "local");
    assert_eq!(value["model"], "big");
    assert_eq!(f.store.session(&f.id).unwrap().profile, "local");
    let (kept, _) = f
        .store
        .session_overrides(&f.id, &Config::default().profiles["local"])
        .unwrap();
    assert!(
        kept.get("stream").is_none(),
        "cloud's override stays behind"
    );
}

#[test]
fn escalating_to_another_endpoint_takes_the_profile_whole_and_ends_grants() {
    let mut f = fixture(false);
    f.store
        .save_session_profile(&f.id, "local", "", &{
            let mut overrides = ProfileOverrides::default();
            overrides
                .apply_assignments(&["stream=false".into()])
                .unwrap();
            overrides
        })
        .unwrap();
    grant(&f);
    assert!(granted(&f));
    let value = escalate(&f.control.shared, &mut f.store, &f.id).unwrap();
    assert_eq!(value["profile"], "cloud");
    assert_eq!(value["model"], "cloud-model");
    assert_eq!(value["overrides_cleared"], true);
    assert_eq!(f.store.session(&f.id).unwrap().profile, "cloud");
    assert!(
        f.store
            .session_overrides(&f.id, &Config::default().profiles["local"])
            .unwrap()
            .0
            .is_empty()
    );
    assert!(!granted(&f), "a trust boundary ends grants");
}

#[test]
fn escalating_to_a_bigger_model_keeps_overrides_and_grants() {
    let mut f = fixture(true);
    f.store
        .save_session_profile(&f.id, "local", "", &{
            let mut overrides = ProfileOverrides::default();
            overrides
                .apply_assignments(&["stream=false".into()])
                .unwrap();
            overrides
        })
        .unwrap();
    grant(&f);
    let value = escalate(&f.control.shared, &mut f.store, &f.id).unwrap();
    assert_eq!(value["profile"], "local");
    assert_eq!(value["model"], "big");
    assert_eq!(value["overrides_cleared"], false);
    let (overrides, _) = f
        .store
        .session_overrides(&f.id, &Config::default().profiles["local"])
        .unwrap();
    assert!(
        overrides.get("stream").is_some(),
        "the user's setting stays"
    );
    // The reviewer's model is the routing's, as a terminal escalation's
    // is: the chat's next run takes the review up on it.
    assert!(
        overrides.get("model").is_none(),
        "never the user's override"
    );
    let routing = builder_core::domain::routing::RoutingRepository::routing(&f.store, &f.id)
        .unwrap()
        .unwrap();
    assert!(routing.escalated && routing.reviewing);
    assert!(granted(&f), "a model swap keeps approvals");
    // The next escalation has nothing further to do.
    let again = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
    assert_eq!(again.status, StatusCode::CONFLICT);
}

#[test]
fn switching_or_archiving_ends_grants() {
    let mut f = fixture(false);
    grant(&f);
    apply(
        &f.control.shared,
        &mut f.store,
        &f.id,
        ChatChange::SwitchProfile {
            profile: "cloud".into(),
            model: None,
        },
    )
    .unwrap();
    assert!(!granted(&f));
    grant(&f);
    assert!(granted(&f));
    apply(
        &f.control.shared,
        &mut f.store,
        &f.id,
        ChatChange::Archive { archived: true },
    )
    .unwrap();
    assert!(f.control.shared.policies.lock().unwrap().is_empty());
}

#[test]
fn no_reviewer_is_a_conflict_with_the_routers_message() {
    let mut f = fixture(false);
    let mut config = Config::load(&f.control.shared.options.config_home).unwrap();
    config.profiles.get_mut("local").unwrap().routing.reviewer = None;
    config.save(&f.control.shared.options.config_home).unwrap();
    let error = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(error.message.contains("No reviewer role"), "{error:?}");
}
