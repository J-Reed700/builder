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
        workspace: Workspace::unenforced(dir.path()).unwrap(),
        session: "test".into(),
        approval: ApprovalMode::ReadOnly,
        max_rounds: None,
        utility: None,
        notes_shown: Default::default(),
    }
}

#[tokio::test]
async fn a_smaller_server_window_lowers_the_window_not_the_profile() {
    let agent = agent(Some(131_072), 163_840, 8192);
    assert_eq!(
        agent.context_fit().await,
        Some(ContextFit {
            configured: 163_840,
            server: 131_072,
            max_output_tokens: None,
        })
    );
    assert_eq!(agent.effective_context().await, 131_072);
    // What was configured stays; the fit is derived each time it is needed.
    assert_eq!(agent.profile.context_tokens, 163_840);
    assert_eq!(agent.profile.max_output_tokens, 8192);
}

#[tokio::test]
async fn the_output_budget_shrinks_only_when_the_window_no_longer_covers_it() {
    let agent = agent(Some(8192), 32_768, 8192);
    let fit = agent.context_fit().await.unwrap();
    assert_eq!(fit.max_output_tokens, Some(2048));
    let window = agent.effective_context().await;
    assert_eq!(window, 8192);
    assert_eq!(agent.fitted_output(window), 2048);
    assert!(window - agent.fitted_output(window) > 1024);
    assert_eq!(agent.profile.max_output_tokens, 8192);
}

#[tokio::test]
async fn nothing_raises_the_configured_window() {
    for (server, configured) in [
        (None, 32_768),
        (Some(262_144), 32_768),
        (Some(32_768), 32_768),
    ] {
        let agent = agent(server, configured, 4096);
        assert_eq!(agent.context_fit().await, None, "{server:?}");
        assert_eq!(agent.effective_context().await, configured);
    }
}

#[tokio::test]
async fn an_implausibly_small_report_is_ignored() {
    let agent = agent(Some(512), 32_768, 4096);
    assert_eq!(agent.context_fit().await, None);
    assert_eq!(agent.effective_context().await, 32_768);
}

/// A server whose window depends on the model it has loaded.
struct Gate {
    loaded: std::sync::Mutex<String>,
    windows: std::collections::HashMap<&'static str, usize>,
}

impl Provider for Gate {
    async fn switch_model(&self, model: &str) -> anyhow::Result<bool> {
        *self.loaded.lock().unwrap() = model.to_owned();
        Ok(true)
    }
    async fn context_capacity(&self) -> Option<usize> {
        self.windows
            .get(self.loaded.lock().unwrap().as_str())
            .copied()
    }
    async fn complete(
        &self,
        _messages: &[Message],
        _tools: &[Value],
        _emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        unreachable!("switching models never generates")
    }
}

fn transition(
    from: &Profile,
    to_model: &str,
    same_endpoint: bool,
    target: Profile,
) -> builder::agent::RouteTransition {
    use builder::agent::{MacroPhase, RouteTransition, TransitionReason};
    RouteTransition {
        from_phase: MacroPhase::Plan,
        to_phase: MacroPhase::Implement,
        from_profile: "local".into(),
        from_model: from.model.clone(),
        to_profile: if same_endpoint { "local" } else { "cloud" }.into(),
        to_model: to_model.into(),
        target_profile: target,
        same_endpoint,
        reason: TransitionReason::ImplementationEntered,
    }
}

#[tokio::test]
async fn a_swap_to_a_model_with_a_larger_window_gets_the_larger_window() {
    let planner = Profile {
        model: "planner".into(),
        context_tokens: 131_072,
        max_output_tokens: 8192,
        ..Profile::default()
    };
    let mut agent = Agent {
        extensions: None,
        provider: Gate {
            loaded: "planner".to_owned().into(),
            windows: [("planner", 32_768), ("implementer", 131_072)].into(),
        },
        memory: None,
        profile: planner.clone(),
        workspace: Workspace::unenforced(tempfile::tempdir().unwrap().path()).unwrap(),
        session: "test".into(),
        approval: ApprovalMode::ReadOnly,
        max_rounds: None,
        utility: None,
        notes_shown: Default::default(),
    };
    assert_eq!(agent.effective_context().await, 32_768);
    agent
        .apply_transition(&transition(&planner, "implementer", true, planner.clone()))
        .await
        .unwrap();
    assert_eq!(agent.profile.model, "implementer");
    assert_eq!(
        agent.effective_context().await,
        131_072,
        "the previous model's smaller window must not carry over"
    );
    // And back: the smaller window applies to the smaller model again.
    agent
        .apply_transition(&transition(&planner, "planner", true, planner.clone()))
        .await
        .unwrap();
    assert_eq!(agent.effective_context().await, 32_768);
    // And forward again: a smaller window met on the way was never kept.
    agent
        .apply_transition(&transition(&planner, "implementer", true, planner.clone()))
        .await
        .unwrap();
    assert_eq!(agent.effective_context().await, 131_072);
}

#[tokio::test]
async fn a_same_endpoint_swap_keeps_the_sessions_settings_and_another_profile_is_taken_whole() {
    let mut local = Profile {
        model: "planner".into(),
        ..Profile::default()
    };
    // What `/set` changed this session.
    local.completion.temperature = Some(0.2);
    local.max_output_tokens = 3000;
    let mut cloud = Profile {
        model: "cloud-model".into(),
        ..Profile::default()
    };
    cloud.completion.temperature = Some(0.9);
    let mut agent = Agent {
        extensions: None,
        provider: Gate {
            loaded: "planner".to_owned().into(),
            windows: Default::default(),
        },
        memory: None,
        profile: local.clone(),
        workspace: Workspace::unenforced(tempfile::tempdir().unwrap().path()).unwrap(),
        session: "test".into(),
        approval: ApprovalMode::ReadOnly,
        max_rounds: None,
        utility: None,
        notes_shown: Default::default(),
    };
    // The target a router resolves is the configured profile, without the
    // session's overrides.
    let configured = Profile {
        model: "implementer".into(),
        ..Profile::default()
    };
    agent
        .apply_transition(&transition(&local, "implementer", true, configured))
        .await
        .unwrap();
    assert_eq!(agent.profile.model, "implementer");
    assert_eq!(agent.profile.completion.temperature, Some(0.2));
    assert_eq!(agent.profile.max_output_tokens, 3000);

    agent
        .apply_transition(&transition(&local, "cloud-model", false, cloud.clone()))
        .await
        .unwrap();
    assert_eq!(agent.profile.model, "cloud-model");
    assert_eq!(agent.profile.completion.temperature, Some(0.9));
    assert_eq!(agent.profile.max_output_tokens, cloud.max_output_tokens);
}

#[tokio::test]
async fn a_transition_is_validated_before_the_host_is_asked_to_swap() {
    let local = Profile {
        model: "planner".into(),
        ..Profile::default()
    };
    let provider = Gate {
        loaded: "planner".to_owned().into(),
        windows: Default::default(),
    };
    let mut agent = Agent {
        extensions: None,
        provider,
        memory: None,
        profile: local.clone(),
        workspace: Workspace::unenforced(tempfile::tempdir().unwrap().path()).unwrap(),
        session: "test".into(),
        approval: ApprovalMode::ReadOnly,
        max_rounds: None,
        utility: None,
        notes_shown: Default::default(),
    };
    // A same-endpoint swap to an unusable model name is refused by validation.
    let error = agent
        .apply_transition(&transition(&local, "   ", true, local.clone()))
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("Model cannot be empty"),
        "{error:#}"
    );
    assert_eq!(
        agent.provider.loaded.lock().unwrap().as_str(),
        "planner",
        "the host was never asked to load the refused model"
    );
    assert_eq!(agent.profile.model, "planner");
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
        workspace: Workspace::unenforced(home).unwrap(),
        session,
        approval: ApprovalMode::ReadOnly,
        max_rounds: Some(4),
        utility: None,
        notes_shown: Default::default(),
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
