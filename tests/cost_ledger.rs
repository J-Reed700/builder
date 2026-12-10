//! The session cost ledger: every model call is billed at the price of the
//! model that answered.
use builder::agent::{Agent, ApprovalMode};
use builder_core::{
    config::{ModelPricing, ModelSettings, Profile, SessionRuntimeConfig},
    protocol::{Message, Role, Usage},
    store::Store,
};
use builder_provider::{Event, Provider};
use builder_tools::Workspace;
use serde_json::Value;
use std::{collections::VecDeque, sync::Mutex};

/// Answers from a script, reporting `usage` with each answer.
struct Priced {
    replies: Mutex<VecDeque<Message>>,
    usage: Usage,
    requests: Mutex<usize>,
}

impl Priced {
    fn new(replies: &[&str], usage: Usage) -> Self {
        Self {
            replies: Mutex::new(
                replies
                    .iter()
                    .map(|text| Message::text(Role::Assistant, *text))
                    .collect(),
            ),
            usage,
            requests: Mutex::new(0),
        }
    }
}

impl Provider for Priced {
    async fn complete_with_runtime(
        &self,
        _: &SessionRuntimeConfig,
        _: &[Message],
        _: &[Value],
        _: usize,
        emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        *self.requests.lock().unwrap() += 1;
        emit(Event::Usage(self.usage.clone()));
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("no scripted reply"))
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

fn million_in_million_out() -> Usage {
    Usage {
        prompt_tokens: Some(1_000_000),
        completion_tokens: Some(1_000_000),
        ..Usage::default()
    }
}

fn priced_profile() -> Profile {
    Profile {
        pricing: Some(ModelPricing {
            input_per_million: 1.0,
            output_per_million: 2.0,
            ..ModelPricing::default()
        }),
        ..Profile::default()
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    agent: Agent<Priced>,
}

fn fixture(profile: Profile, provider: Priced) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let session = store.create("t", "p", dir.path(), "system").unwrap();
    let agent = Agent::new(
        provider,
        profile,
        Workspace::unenforced(dir.path()).unwrap(),
        session,
        ApprovalMode::Trust,
        None,
    );
    agent.submit(&mut store, "go").unwrap();
    Fixture {
        _dir: dir,
        store,
        agent,
    }
}

impl Fixture {
    async fn run(&mut self) -> anyhow::Result<()> {
        self.agent
            .run(&mut self.store, &mut |_| {}, &mut |_| true)
            .await
    }
}

#[tokio::test]
async fn a_round_is_billed_at_the_price_of_the_model_that_answered() {
    let mut f = fixture(
        priced_profile(),
        Priced::new(&["done"], million_in_million_out()),
    );
    f.run().await.unwrap();
    let costs = f.store.session_costs(&f.agent.session).unwrap();
    assert_eq!(costs.len(), 1);
    assert_eq!(costs[0].model, Profile::default().model);
    assert!((costs[0].usd - 3.0).abs() < 1e-9, "{costs:?}");
}

#[tokio::test]
async fn a_per_model_price_overrides_the_profiles() {
    let mut profile = priced_profile();
    let model = profile.model.clone();
    profile.models.insert(
        model,
        ModelSettings {
            pricing: Some(ModelPricing {
                input_per_million: 10.0,
                output_per_million: 20.0,
                ..ModelPricing::default()
            }),
            ..ModelSettings::default()
        },
    );
    let mut f = fixture(profile, Priced::new(&["done"], million_in_million_out()));
    f.run().await.unwrap();
    assert!((f.store.session_spend(&f.agent.session).unwrap() - 30.0).abs() < 1e-9);
}

#[tokio::test]
async fn a_model_with_no_price_is_counted_as_unpriced() {
    let mut f = fixture(
        Profile::default(),
        Priced::new(&["done"], million_in_million_out()),
    );
    f.run().await.unwrap();
    let costs = f.store.session_costs(&f.agent.session).unwrap();
    assert_eq!(
        (costs[0].calls, costs[0].unpriced_calls, costs[0].usd),
        (1, 1, 0.0)
    );
}

#[tokio::test]
async fn compaction_bills_its_memory_handoff_and_its_summary() {
    let mut profile = priced_profile();
    profile.context_tokens = 16384;
    profile.max_output_tokens = 2048;
    let mut f = fixture(
        profile,
        Priced::new(
            &[r#"{"add":[],"retire":[]}"#, "handoff", "handoff", "handoff"],
            million_in_million_out(),
        ),
    );
    for turn in 0..16 {
        f.store
            .append(
                &f.agent.session,
                &Message::text(Role::Assistant, "x".repeat(2000)),
            )
            .unwrap();
        f.store
            .append(
                &f.agent.session,
                &Message::text(Role::User, format!("turn {turn} {}", "y".repeat(300))),
            )
            .unwrap();
    }
    assert!(f.agent.compact(&mut f.store, &mut |_| {}).await.unwrap());
    assert!(f.store.session_spend(&f.agent.session).unwrap() >= 6.0);
}

#[tokio::test]
async fn compaction_runs_on_the_utility_target_and_is_billed_at_its_price() {
    let mut f = fixture(priced_profile(), Priced::new(&[], million_in_million_out()));
    let mut small = priced_profile();
    small.model = "small-model".into();
    small.context_tokens = 16384;
    small.max_output_tokens = 2048;
    f.agent.profile.context_tokens = 16384;
    f.agent.profile.max_output_tokens = 2048;
    f.agent.utility = Some(Box::new(Agent::new(
        Priced::new(
            &[r#"{"add":[],"retire":[]}"#, "handoff", "handoff", "handoff"],
            million_in_million_out(),
        ),
        small,
        f.agent.workspace.clone(),
        f.agent.session.clone(),
        ApprovalMode::Trust,
        None,
    )));
    for turn in 0..16 {
        f.store
            .append(
                &f.agent.session,
                &Message::text(Role::Assistant, "x".repeat(2000)),
            )
            .unwrap();
        f.store
            .append(
                &f.agent.session,
                &Message::text(Role::User, format!("turn {turn} {}", "y".repeat(300))),
            )
            .unwrap();
    }
    assert!(f.agent.compact(&mut f.store, &mut |_| {}).await.unwrap());
    assert_eq!(
        *f.agent.provider.requests.lock().unwrap(),
        0,
        "the session's own model was not asked"
    );
    let costs = f.store.session_costs(&f.agent.session).unwrap();
    assert_eq!(costs.len(), 1);
    assert_eq!(costs[0].model, "small-model");
}
