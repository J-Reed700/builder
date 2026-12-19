//! The session usage ledger: every model call is recorded under the model that
//! answered.
use builder_app::agent::{Agent, ApprovalMode};
use builder_config::{Profile, SessionRuntimeConfig};
use builder_core::domain::protocol::{Message, Role, Usage};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_core::domain::usage::UsageRepository;
use builder_provider::{Event, Provider};
use builder_store::Store;
use builder_tools::Workspace;
use serde_json::Value;
use std::{collections::VecDeque, sync::Mutex};

/// Answers from a script, reporting `usage` with each answer.
struct Scripted {
    replies: Mutex<VecDeque<Message>>,
    usage: Usage,
    requests: Mutex<usize>,
}

impl Scripted {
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

impl Provider for Scripted {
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

fn a_million_each_way() -> Usage {
    Usage {
        prompt_tokens: Some(1_000_000),
        completion_tokens: Some(1_000_000),
        ..Usage::default()
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    agent: Agent<Scripted>,
}

fn fixture(profile: Profile, provider: Scripted) -> Fixture {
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
async fn a_round_is_recorded_under_the_model_that_answered() {
    let mut f = fixture(
        Profile::default(),
        Scripted::new(&["done"], a_million_each_way()),
    );
    f.run().await.unwrap();
    let usage = f.store.session_usage(&f.agent.session).unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].model, Profile::default().model);
    assert_eq!(
        (
            usage[0].calls,
            usage[0].prompt_tokens,
            usage[0].output_tokens
        ),
        (1, 1_000_000, 1_000_000),
        "{usage:?}"
    );
}

#[tokio::test]
async fn compaction_records_its_memory_handoff_and_its_summary() {
    let profile = Profile {
        context_tokens: Some(16384),
        max_output_tokens: 2048,
        ..Profile::default()
    };
    let mut f = fixture(
        profile,
        Scripted::new(
            &[r#"{"add":[],"retire":[]}"#, "handoff", "handoff", "handoff"],
            a_million_each_way(),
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
    let calls: u64 = f
        .store
        .session_usage(&f.agent.session)
        .unwrap()
        .iter()
        .map(|u| u.calls)
        .sum();
    assert!(calls >= 2, "the handoff and the summary: {calls}");
}

#[tokio::test]
async fn compaction_runs_on_the_utility_target_and_is_recorded_under_its_model() {
    let mut f = fixture(Profile::default(), Scripted::new(&[], a_million_each_way()));
    let small = Profile {
        model: "small-model".into(),
        context_tokens: Some(16384),
        max_output_tokens: 2048,
        ..Profile::default()
    };
    f.agent.profile.context_tokens = Some(16384);
    f.agent.profile.max_output_tokens = 2048;
    f.agent.utility = Some(Box::new(Agent::new(
        Scripted::new(
            &[r#"{"add":[],"retire":[]}"#, "handoff", "handoff", "handoff"],
            a_million_each_way(),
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
    let usage = f.store.session_usage(&f.agent.session).unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].model, "small-model");
}
