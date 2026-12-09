//! The profile's context window is a ceiling: a server that reports a
//! smaller per-request window lowers it for the session, nothing raises it.
use builder::agent::{Agent, ApprovalMode, ContextFit};
use builder_core::{config::Profile, protocol::Message};
use builder_provider::{Event, Provider};
use builder_tools::Workspace;
use serde_json::Value;

struct Reports(Option<usize>);

impl Provider for Reports {
    async fn context_capacity(&self) -> Option<usize> {
        self.0
    }
    async fn complete(
        &self,
        _messages: &[Message],
        _tools: &[Value],
        _emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        unreachable!("fitting the context never generates")
    }
}

fn agent(server: Option<usize>, context_tokens: usize, max_output_tokens: usize) -> Agent<Reports> {
    let dir = tempfile::tempdir().unwrap();
    Agent {
        extensions: None,
        provider: Reports(server),
        memory: None,
        profile: Profile {
            context_tokens,
            max_output_tokens,
            ..Profile::default()
        },
        workspace: Workspace::new(dir.path()).unwrap(),
        session: "test".into(),
        approval: ApprovalMode::ReadOnly,
        max_rounds: None,
    }
}

#[tokio::test]
async fn a_smaller_server_window_lowers_the_profile() {
    let mut agent = agent(Some(131_072), 163_840, 8192);
    assert_eq!(
        agent.fit_context().await,
        Some(ContextFit {
            configured: 163_840,
            server: 131_072,
            max_output_tokens: None,
        })
    );
    assert_eq!(agent.profile.context_tokens, 131_072);
    assert_eq!(agent.profile.max_output_tokens, 8192);
}

#[tokio::test]
async fn the_output_budget_shrinks_only_when_the_window_no_longer_covers_it() {
    let mut agent = agent(Some(8192), 32_768, 8192);
    let fit = agent.fit_context().await.unwrap();
    assert_eq!(fit.max_output_tokens, Some(2048));
    assert_eq!(agent.profile.context_tokens, 8192);
    assert_eq!(agent.profile.max_output_tokens, 2048);
    assert!(agent.profile.context_tokens - agent.profile.max_output_tokens > 1024);
}

#[tokio::test]
async fn nothing_raises_the_configured_window() {
    for (server, configured) in [
        (None, 32_768),
        (Some(262_144), 32_768),
        (Some(32_768), 32_768),
    ] {
        let mut agent = agent(server, configured, 4096);
        assert_eq!(agent.fit_context().await, None, "{server:?}");
        assert_eq!(agent.profile.context_tokens, configured);
    }
}

#[tokio::test]
async fn an_implausibly_small_report_is_ignored() {
    let mut agent = agent(Some(512), 32_768, 4096);
    assert_eq!(agent.fit_context().await, None);
    assert_eq!(agent.profile.context_tokens, 32_768);
}

/// A server that reports a window, records what it is asked for, and answers
/// every request with a short text.
struct Window {
    capacity: usize,
    requests: std::sync::Mutex<Vec<(Vec<Message>, usize)>>,
}

impl Window {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            requests: Default::default(),
        }
    }
}

impl Provider for Window {
    async fn context_capacity(&self) -> Option<usize> {
        Some(self.capacity)
    }
    async fn complete_with_budget(
        &self,
        messages: &[Message],
        _tools: &[Value],
        max_output_tokens: usize,
        _emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        self.requests
            .lock()
            .unwrap()
            .push((messages.to_vec(), max_output_tokens));
        Ok(Message::text(builder_core::protocol::Role::Assistant, "ok"))
    }
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        self.complete_with_budget(messages, tools, 0, emit).await
    }
}

fn windowed(
    capacity: usize,
    profile: Profile,
    home: &std::path::Path,
) -> (Agent<Window>, builder_core::store::Store) {
    let mut store = builder_core::store::Store::open(home).unwrap();
    let session = store.create("window", "local", home, "system").unwrap();
    let agent = Agent {
        extensions: None,
        provider: Window::new(capacity),
        memory: None,
        profile,
        workspace: Workspace::new(home).unwrap(),
        session,
        approval: ApprovalMode::ReadOnly,
        max_rounds: Some(4),
    };
    (agent, store)
}

#[tokio::test]
async fn a_run_lowers_its_output_allowance_to_a_window_the_server_shrank_to() {
    // The profile was configured for a large window; the server now reports
    // 8,192, which leaves no room for the configured 8,192 output tokens.
    let home = tempfile::tempdir().unwrap();
    let profile = Profile {
        context_tokens: 32_768,
        max_output_tokens: 8192,
        tools: false,
        ..Profile::default()
    };
    let (agent, mut store) = windowed(8192, profile, home.path());
    agent.submit(&mut store, "hello").unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    let requests = agent.provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].1, 2048, "a quarter of the server's window");
}

#[tokio::test]
async fn compaction_sizes_its_requests_to_the_servers_window_not_the_configured_one() {
    use builder_core::protocol::Role;
    const SERVER: usize = 12_000;
    let home = tempfile::tempdir().unwrap();
    let profile = Profile {
        context_tokens: 100_000,
        max_output_tokens: 2000,
        ..Profile::default()
    };
    let (agent, mut store) = windowed(SERVER, profile, home.path());
    for turn in 0..12 {
        store
            .append(
                &agent.session,
                &Message::text(Role::User, format!("question {turn}")),
            )
            .unwrap();
        store
            .append(
                &agent.session,
                &Message::text(Role::Assistant, "older evidence ".repeat(1500)),
            )
            .unwrap();
    }
    agent.submit(&mut store, "latest question").unwrap();
    assert!(agent.compact(&mut store, &mut |_| {}).await.unwrap());
    let requests = agent.provider.requests.lock().unwrap();
    assert!(requests.len() > 1, "the history needs several fragments");
    for (messages, budget) in requests.iter() {
        let size = builder::agent::estimate_tokens(messages) + budget;
        assert!(
            size <= SERVER,
            "request of {size} tokens in a {SERVER} window"
        );
    }
}
