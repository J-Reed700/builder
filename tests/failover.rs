//! Failover: after a profile's own retries run out on a transient failure, a
//! run continues on the next of the profile's configured `fallback` targets.
use builder::agent::{
    Agent, AgentEvent, ApprovalMode, MacroPhaseRouter, RunOptions, TransitionReason,
};
use builder_core::{
    config::{Profile, RoleTarget, SessionRuntimeConfig},
    protocol::{Message, Role},
    store::Store,
};
use builder_provider::{Event, Provider, TransientFailure};
use builder_tools::Workspace;
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
};

enum Step {
    Reply(&'static str),
    /// The endpoint kept failing until its attempts ran out.
    Transient,
    /// The endpoint refused the request outright.
    Reject,
}

#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Option<Step>>>,
    asked: Mutex<Vec<(String, usize)>>,
    switch_failures: Mutex<usize>,
}

impl Script {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: Mutex::new(steps.into_iter().map(Some).collect()),
            ..Self::default()
        }
    }
}

impl Provider for Script {
    async fn switch_profile(&mut self, _: &Profile) -> anyhow::Result<()> {
        let mut failures = self.switch_failures.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            anyhow::bail!("the fallback endpoint refused the switch");
        }
        Ok(())
    }

    async fn complete_with_runtime(
        &self,
        runtime: &SessionRuntimeConfig,
        _: &[Message],
        _: &[Value],
        max_output_tokens: usize,
        _: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        self.asked
            .lock()
            .unwrap()
            .push((runtime.model.clone(), max_output_tokens));
        match self.steps.lock().unwrap().pop_front().flatten() {
            Some(Step::Reply(text)) => Ok(Message::text(Role::Assistant, text)),
            Some(Step::Transient) => {
                Err(TransientFailure("Endpoint returned HTTP 503 (attempt 2/2)".into()).into())
            }
            Some(Step::Reject) => anyhow::bail!("Endpoint returned HTTP 401"),
            None => anyhow::bail!("no scripted step"),
        }
    }

    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        self.complete_with_runtime(
            &SessionRuntimeConfig::from_profile(&Profile::default()),
            messages,
            tools,
            4096,
            emit,
        )
        .await
    }
}

fn target(profile: &str, model: &str) -> RoleTarget {
    RoleTarget {
        profile: Some(profile.into()),
        model: Some(model.into()),
    }
}

fn profiles(fallback: Vec<RoleTarget>) -> (Profile, BTreeMap<String, Profile>) {
    let primary = Profile {
        model: "primary-model".into(),
        fallback,
        ..Profile::default()
    };
    let other = |url: &str, model: &str, output: usize| Profile {
        base_url: url.into(),
        model: model.into(),
        max_output_tokens: output,
        ..Profile::default()
    };
    let all = BTreeMap::from([
        ("primary".into(), primary.clone()),
        (
            "backup".into(),
            other("https://backup.example/v1", "backup-model", 8192),
        ),
        (
            "third".into(),
            other("https://third.example/v1", "third-model", 8192),
        ),
        (
            "unlisted".into(),
            other("https://unlisted.example/v1", "u-model", 8192),
        ),
    ]);
    (primary, all)
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    agent: Agent<Script>,
    router: MacroPhaseRouter,
}

fn fixture(fallback: Vec<RoleTarget>, steps: Vec<Step>) -> Fixture {
    let (primary, all) = profiles(fallback);
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let session = store.create("t", "primary", dir.path(), "system").unwrap();
    let agent = Agent {
        extensions: None,
        provider: Script::new(steps),
        memory: None,
        profile: primary.clone(),
        workspace: Workspace::unenforced(dir.path()).unwrap(),
        session,
        approval: ApprovalMode::Trust,
        max_rounds: None,
        utility: None,
        notes_shown: Default::default(),
    };
    agent.submit(&mut store, "go").unwrap();
    Fixture {
        _dir: dir,
        store,
        agent,
        router: MacroPhaseRouter::new("primary".into(), primary, all),
    }
}

impl Fixture {
    async fn run(&mut self) -> (anyhow::Result<()>, Vec<AgentEvent>) {
        let mut events = Vec::new();
        let result = self
            .agent
            .run_with_options(
                &mut self.store,
                &mut |event| events.push(event),
                &mut |_| true,
                RunOptions {
                    router: Some(&mut self.router),
                },
            )
            .await;
        (result, events)
    }

    fn asked(&self) -> Vec<(String, usize)> {
        self.agent.provider.asked.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_transient_failure_continues_on_the_configured_fallback_as_a_profile_switch() {
    let mut f = fixture(
        vec![target("backup", "backup-model")],
        vec![Step::Transient, Step::Reply("done")],
    );
    let (result, events) = f.run().await;
    result.unwrap();
    // The answer came from the fallback, with that profile's own output
    // allowance, not the primary's.
    assert_eq!(
        f.asked(),
        [
            ("primary-model".into(), 16384),
            ("backup-model".into(), 8192)
        ]
    );
    assert_eq!(f.agent.profile.model, "backup-model");
    assert_eq!(f.router.active_profile_name(), "backup");
    assert_eq!(f.router.profile_switches(), 1);
    // It is a cross-profile transition: announced as one, which is what ends
    // session grants, with the reason shown to the user.
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::PhaseRouted { same_endpoint: false, reason: TransitionReason::Failover, profile, .. }
            if profile == "backup"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::MemoryNotice(text) if text.contains("primary/primary-model kept failing") && text.contains("backup/backup-model")
    )));
}

#[tokio::test]
async fn a_rejection_never_fails_over() {
    let mut f = fixture(
        vec![target("backup", "backup-model")],
        vec![Step::Reject, Step::Reply("unused")],
    );
    let (result, _) = f.run().await;
    assert!(result.unwrap_err().to_string().contains("401"));
    assert_eq!(f.asked().len(), 1);
    assert_eq!(f.router.active_profile_name(), "primary");
}

#[tokio::test]
async fn only_the_configured_fallback_is_a_target() {
    let mut f = fixture(vec![], vec![Step::Transient, Step::Reply("unused")]);
    let (result, _) = f.run().await;
    assert!(result.is_err());
    assert_eq!(
        f.asked().len(),
        1,
        "other configured profiles are not fallbacks"
    );
}

#[tokio::test]
async fn the_chain_is_sticky_and_a_failed_target_is_not_returned_to() {
    let chain = vec![
        target("backup", "backup-model"),
        target("primary", "primary-model"),
        target("third", "third-model"),
    ];
    let mut f = fixture(
        chain,
        vec![Step::Transient, Step::Transient, Step::Reply("done")],
    );
    let (result, _) = f.run().await;
    result.unwrap();
    // primary -> backup -> (primary is listed but already failed) -> third.
    let models: Vec<_> = f.asked().into_iter().map(|(model, _)| model).collect();
    assert_eq!(models, ["primary-model", "backup-model", "third-model"]);
    assert_eq!(f.router.active_profile_name(), "third");
}

#[tokio::test]
async fn an_exhausted_chain_ends_the_run_with_the_original_failure() {
    let mut f = fixture(
        vec![target("backup", "backup-model")],
        vec![Step::Transient, Step::Transient],
    );
    let (result, _) = f.run().await;
    let error = result.unwrap_err();
    assert!(error.is::<TransientFailure>(), "{error:#}");
    assert_eq!(f.asked().len(), 2);
    // The chain state is the router's and survives the run: the session does
    // not go back to the target that failed first.
    f.agent.submit(&mut f.store, "again").unwrap();
    let (result, _) = f.run().await;
    assert!(result.is_err());
    assert_eq!(f.asked().last().unwrap().0, "backup-model");
}

#[tokio::test]
async fn a_chain_the_session_would_refuse_says_why_next_to_the_original_failure() {
    let mut f = fixture(
        vec![target("backup", "backup-model")],
        vec![Step::Transient, Step::Reply("done")],
    );
    f.router
        .set_admission(builder_core::config::Admission::new(|name, _, _| {
            anyhow::bail!("max_cost_usd is set but '{name}' has no pricing")
        }));
    let (result, _) = f.run().await;
    let error = result.unwrap_err();
    // Still the failure that ended the run...
    assert!(error.is::<TransientFailure>(), "{error:#}");
    // ...and the reason the configured fallback was not used.
    let said = format!("{error:#}");
    assert!(
        said.contains("backup") && said.contains("has no pricing"),
        "{said}"
    );
    assert_eq!(f.asked().len(), 1);
    assert_eq!(f.router.active_profile_name(), "primary");
}

#[tokio::test]
async fn a_switch_that_fails_leaves_the_router_where_it_was() {
    let mut f = fixture(
        vec![target("backup", "backup-model")],
        vec![Step::Transient, Step::Reply("done")],
    );
    *f.agent.provider.switch_failures.lock().unwrap() = 1;
    let (result, _) = f.run().await;
    let error = format!("{:#}", result.unwrap_err());
    assert!(
        error.contains("The fallback failed too") && error.contains("refused the switch"),
        "{error}"
    );
    assert_eq!(f.router.active_profile_name(), "primary");
    assert_eq!(f.router.profile_switches(), 0);
    assert_eq!(f.agent.profile.model, "primary-model");
    // Nothing was committed, so the next run proposes the fallback again.
    f.agent.submit(&mut f.store, "again").unwrap();
    *f.agent.provider.steps.lock().unwrap() =
        VecDeque::from([Some(Step::Transient), Some(Step::Reply("done"))]);
    let (result, _) = f.run().await;
    result.unwrap();
    assert_eq!(f.router.active_profile_name(), "backup");
}
