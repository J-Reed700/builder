//! Integration tests for swap-minimizing macro-phase orchestration,
//! `/plan` mode, mid-session `/profile` & `/escalate` switching, and
//! `[permissions]` allowlists under `ApprovalMode` ceilings.

use axum::{
    Json, Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_app::agent::{
    Agent, AgentEvent, ApprovalMode, MacroPhase, MacroPhaseRouter, PLAN_MODE_NOTICE,
    PLAN_MODE_REFUSAL_PREFIX, RunOptions,
};
use builder_config::{
    Config, PermissionsConfig, Profile, RoleRouting, RoleTarget, SessionRuntimeConfig, ToolChoice,
};
use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_provider::{Endpoint, Event, Provider};
use builder_store::Store;
use builder_tools::Workspace;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct ScriptedState {
    replies: VecDeque<Message>,
    models_seen: Vec<String>,
    tool_schemas_seen: Vec<Vec<Value>>,
    messages_seen: Vec<Vec<Message>>,
    switch_model_calls: Vec<String>,
    switch_profile_calls: Vec<String>,
    tool_choices_seen: Vec<ToolChoice>,
    /// Profile switches that fail before one succeeds.
    failing_profile_switches: usize,
    /// Model calls (counted from 0, failed ones included) cut off at the
    /// output limit.
    output_limit_on_calls: Vec<usize>,
    /// After a profile switch the capacity probe never answers.
    hang_capacity_after_switch: bool,
    /// Notified when the capacity probe starts to hang.
    hung: Arc<tokio::sync::Notify>,
}

struct RecordingProvider {
    state: Arc<Mutex<ScriptedState>>,
}

impl RecordingProvider {
    fn new(replies: Vec<Message>) -> (Self, Arc<Mutex<ScriptedState>>) {
        let state = Arc::new(Mutex::new(ScriptedState {
            replies: replies.into(),
            ..Default::default()
        }));
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

impl Provider for RecordingProvider {
    async fn switch_model(&self, model: &str) -> anyhow::Result<bool> {
        self.state
            .lock()
            .unwrap()
            .switch_model_calls
            .push(model.to_owned());
        Ok(true)
    }

    async fn parallel_capacity(&self) -> Option<usize> {
        let hung = {
            let state = self.state.lock().unwrap();
            (state.hang_capacity_after_switch && !state.switch_profile_calls.is_empty())
                .then(|| Arc::clone(&state.hung))
        };
        if let Some(hung) = hung {
            hung.notify_one();
            std::future::pending::<()>().await;
        }
        None
    }

    async fn switch_profile(&mut self, profile: &Profile) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.failing_profile_switches > 0 {
            state.failing_profile_switches -= 1;
            anyhow::bail!("the endpoint refused the switch");
        }
        state.switch_profile_calls.push(profile.model.clone());
        Ok(())
    }

    async fn complete_with_runtime(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        _max_output_tokens: usize,
        _emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        let mut state = self.state.lock().unwrap();
        let call = state.models_seen.len();
        state.models_seen.push(runtime.model.clone());
        if state.output_limit_on_calls.contains(&call) {
            return Err(builder_provider::OutputLimit.into());
        }
        state.tool_choices_seen.push(runtime.tool_choice);
        state.tool_schemas_seen.push(tools.to_vec());
        state.messages_seen.push(messages.to_vec());
        state
            .replies
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("no scripted reply remaining"))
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

fn tool_call_msg(id: &str, name: &str, args: Value) -> Message {
    Message {
        images: vec![],
        role: Role::Assistant,
        content: None,
        reasoning: None,
        tool_calls: vec![ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: args.to_string(),
            },
        }],
        tool_call_id: None,
        provider_state: None,
    }
}

fn answer_msg(text: &str) -> Message {
    Message::text(Role::Assistant, text)
}

#[tokio::test]
async fn macro_phase_planner_to_implementer_swaps_once_and_keeps_schemas_static() {
    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("hello.txt"), "hello world\n").unwrap();

    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::unenforced(&ws_dir).unwrap();
    let session = store.create("routing", "local", &ws_dir, "system").unwrap();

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
        base_url: "https://api.anthropic.com/v1".into(),
        model: "claude-sonnet-4-5".into(),
        ..Profile::default()
    };
    let profiles = BTreeMap::from([("local".into(), local.clone()), ("claude".into(), claude)]);
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles);

    let (provider, state) = RecordingProvider::new(vec![
        // Round 0 (Plan): read file
        tool_call_msg("c1", "read_file", json!({"path": "hello.txt"})),
        // Round 1 (Plan): write todo list -> triggers SINGLE swap to implementer before Round 2!
        tool_call_msg(
            "c2",
            "todo_write",
            json!({"todos": [{"content": "Update hello.txt", "status": "in_progress"}]}),
        ),
        // Round 2 (Implement): edit file
        tool_call_msg(
            "c3",
            "edit_file",
            json!({"path": "hello.txt", "old": "hello world", "new": "hello routing"}),
        ),
        // Round 3 (Implement - sticky!): read file again -> must NOT ping-pong back to planner!
        tool_call_msg("c4", "read_file", json!({"path": "hello.txt"})),
        // Round 4 (Implement - sticky!): edit file again
        tool_call_msg(
            "c5",
            "edit_file",
            json!({"path": "hello.txt", "old": "hello routing", "new": "hello macro-phase"}),
        ),
        // Round 5 (Implement - sticky!): finish
        answer_msg("Updated hello.txt cleanly."),
    ]);

    let mut agent = Agent::new(
        provider,
        local,
        workspace,
        session,
        ApprovalMode::Trust,
        Some(10),
    );
    agent.submit(&mut store, "Update hello.txt").unwrap();

    let mut routed_events = Vec::new();
    let mut loading = Vec::new();
    let mut emit = |event: AgentEvent| match event {
        AgentEvent::PhaseRouted {
            phase,
            profile,
            model,
            same_endpoint,
            ..
        } => routed_events.push((phase, profile, model, same_endpoint)),
        // Said before the host loads the model, while the run is quiet.
        AgentEvent::ModelLoading { model } => {
            assert!(routed_events.is_empty(), "the load is announced first");
            loading.push(model);
        }
        _ => {}
    };
    let mut approve = |_: &builder_app::agent::Approval<'_>| true;

    agent
        .run_with_options(
            &mut store,
            &mut emit,
            &mut approve,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await
        .unwrap();

    let recorded = state.lock().unwrap();
    assert_eq!(
        recorded.models_seen,
        vec![
            "qwen4-27b",
            "qwen4-27b",
            "qwen4-35b-a3b",
            "qwen4-35b-a3b",
            "qwen4-35b-a3b",
            "qwen4-35b-a3b",
        ]
    );
    assert_eq!(recorded.switch_model_calls, vec!["qwen4-35b-a3b"]);
    assert_eq!(loading, ["qwen4-35b-a3b"]);
    // The host swaps its model, then the agent adopts the profile through the
    // same validated swap every profile change uses.
    assert_eq!(recorded.switch_profile_calls, vec!["qwen4-35b-a3b"]);
    assert_eq!(router.model_swaps(), 1);
    assert_eq!(router.profile_switches(), 0);
    assert_eq!(router.phase(), MacroPhase::Implement);
    assert_eq!(
        routed_events,
        vec![(
            MacroPhase::Implement,
            "local".into(),
            "qwen4-35b-a3b".into(),
            true
        )]
    );
    // KV-cache invariant: tool JSON schemas are 100% static across all rounds.
    let first_schema = &recorded.tool_schemas_seen[0];
    assert!(!first_schema.is_empty());
    for (idx, schema) in recorded.tool_schemas_seen.iter().enumerate() {
        assert_eq!(
            schema, first_schema,
            "tool JSON schemas mutated on round {idx}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(ws_dir.join("hello.txt")).unwrap(),
        "hello macro-phase\n"
    );
}

#[tokio::test]
async fn stall_escalation_switches_to_cloud_profile_without_a_model_swap() {
    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("data.txt"), "actual content\n").unwrap();

    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::unenforced(&ws_dir).unwrap();
    let session = store
        .create("escalate", "local", &ws_dir, "system")
        .unwrap();

    let mut local = Profile {
        base_url: "http://127.0.0.1:8080/v1".into(),
        model: "qwen4-35b-a3b".into(),
        routing: RoleRouting {
            planner: None,
            implementer: None,
            reviewer: Some(RoleTarget {
                profile: Some("claude".into()),
                model: None,
            }),
            escalate_on_stall: true,
            ..Default::default()
        },
        ..Profile::default()
    };
    local.pipeline.failure_check_calls = 2;

    let claude = Profile {
        base_url: "https://api.anthropic.com/v1".into(),
        model: "claude-sonnet-4-5".into(),
        ..Profile::default()
    };
    let profiles = BTreeMap::from([("local".into(), local.clone()), ("claude".into(), claude)]);
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles);

    let (provider, state) = RecordingProvider::new(vec![
        // Inspect file so Workspace records observed_hash for OCC edit safety
        tool_call_msg("r0", "read_file", json!({"path": "data.txt"})),
        // Fail #1 on local
        tool_call_msg(
            "f1",
            "edit_file",
            json!({"path": "data.txt", "old": "wrong1", "new": "fixed"}),
        ),
        // Fail #2 on local -> triggers failure_recoveries = 1 (local gets 1 recovery round)
        tool_call_msg(
            "f2",
            "edit_file",
            json!({"path": "data.txt", "old": "wrong2", "new": "fixed"}),
        ),
        // Fail #3 on local -> triggers failure_recoveries = 2 -> escalates to claude (0 local swaps!)
        tool_call_msg(
            "f3",
            "edit_file",
            json!({"path": "data.txt", "old": "wrong3", "new": "fixed"}),
        ),
        // Round 4 runs on claude and succeeds!
        tool_call_msg(
            "ok1",
            "edit_file",
            json!({"path": "data.txt", "old": "actual content", "new": "fixed by cloud"}),
        ),
        answer_msg("Fixed after escalating to cloud reviewer."),
    ]);

    let mut agent = Agent::new(
        provider,
        local,
        workspace,
        session,
        ApprovalMode::Trust,
        Some(10),
    );
    agent.submit(&mut store, "Fix data.txt").unwrap();

    let mut routed_events = Vec::new();
    let mut emit = |event: AgentEvent| {
        if let AgentEvent::PhaseRouted {
            phase,
            profile,
            model,
            same_endpoint,
            ..
        } = event
        {
            routed_events.push((phase, profile, model, same_endpoint));
        }
    };
    let mut approve = |_: &builder_app::agent::Approval<'_>| true;

    agent
        .run_with_options(
            &mut store,
            &mut emit,
            &mut approve,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await
        .unwrap();

    let recorded = state.lock().unwrap();
    assert_eq!(
        recorded.models_seen,
        vec![
            "qwen4-35b-a3b",
            "qwen4-35b-a3b",
            "qwen4-35b-a3b",
            "qwen4-35b-a3b",
            "claude-sonnet-4-5",
            "claude-sonnet-4-5",
        ]
    );
    // No model swap on the local host.
    assert!(recorded.switch_model_calls.is_empty());
    assert_eq!(recorded.switch_profile_calls, vec!["claude-sonnet-4-5"]);
    assert_eq!(router.model_swaps(), 0);
    assert_eq!(router.profile_switches(), 1);
    assert_eq!(router.phase(), MacroPhase::Review);
    assert_eq!(
        routed_events,
        vec![(
            MacroPhase::Review,
            "claude".into(),
            "claude-sonnet-4-5".into(),
            false
        )]
    );
    assert_eq!(
        std::fs::read_to_string(ws_dir.join("data.txt")).unwrap(),
        "fixed by cloud\n"
    );
}

#[tokio::test]
async fn plan_mode_blocks_writes_and_shell_then_plan_off_enables_them() {
    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("notes.txt"), "context info\n").unwrap();

    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::unenforced(&ws_dir).unwrap();
    let session = store.create("plan", "local", &ws_dir, "system").unwrap();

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
            reviewer: None,
            escalate_on_stall: false,
            ..Default::default()
        },
        ..Profile::default()
    };
    let profiles = BTreeMap::from([("local".into(), local.clone())]);
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles);
    let proposal = router.propose_plan_mode(true).unwrap();
    router.commit(proposal).unwrap();

    let (provider, state) = RecordingProvider::new(vec![
        // Turn 1 (plan_mode = true):
        // 1) Read succeeds
        tool_call_msg("p1", "read_file", json!({"path": "notes.txt"})),
        // 2) Write + Shell are mechanically blocked!
        Message {
            images: vec![],
            role: Role::Assistant,
            content: None,
            reasoning: None,
            tool_calls: vec![
                ToolCall {
                    id: "p2".into(),
                    kind: "function".into(),
                    function: Function {
                        name: "write_file".into(),
                        arguments: json!({"path": "blocked.txt", "content": "nope"}).to_string(),
                    },
                },
                ToolCall {
                    id: "p3".into(),
                    kind: "function".into(),
                    function: Function {
                        name: "shell".into(),
                        arguments: json!({"command": "touch should_not_exist"}).to_string(),
                    },
                },
            ],
            tool_call_id: None,
            provider_state: None,
        },
        // 3) Model outputs plan prose
        answer_msg("Plan: create out.txt with final content."),
        // Turn 2 (plan_mode = false):
        // 4) Write succeeds!
        tool_call_msg(
            "e1",
            "write_file",
            json!({"path": "out.txt", "content": "created after plan off\n"}),
        ),
        // 5) Shell succeeds!
        tool_call_msg("e2", "shell", json!({"command": "printf ok"})),
        // 6) Final answer
        answer_msg("Executed the plan."),
    ]);

    let mut agent = Agent::new(
        provider,
        local,
        workspace,
        session,
        ApprovalMode::Trust,
        Some(10),
    );

    // Turn 1: /plan on
    agent
        .submit(&mut store, "Plan how to update files")
        .unwrap();
    let mut emit = |_: AgentEvent| {};
    let mut approve = |_: &builder_app::agent::Approval<'_>| true;
    agent
        .run_with_options(
            &mut store,
            &mut emit,
            &mut approve,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await
        .unwrap();

    assert!(!ws_dir.join("blocked.txt").exists());
    assert!(!ws_dir.join("should_not_exist").exists());
    // Verify plan-mode refusal was recorded and completion assessment does not mark turn Failed.
    let history = store.history_messages(&agent.session).unwrap();
    let refusal_count = history
        .iter()
        .filter(|m| {
            m.role == Role::Tool
                && m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(PLAN_MODE_REFUSAL_PREFIX))
        })
        .count();
    assert_eq!(refusal_count, 2);
    let outcome = builder_app::agent::completion::assess(
        &store,
        &agent.session,
        &agent.workspace,
        &agent.profile.pipeline,
    )
    .unwrap();
    assert!(
        !outcome.requires_attention(),
        "unexpected outcome: {outcome:?}"
    );

    // Verify trailing runtime_context contained PLAN_MODE_NOTICE and tool schemas stayed static!
    {
        let recorded = state.lock().unwrap();
        let saw_plan_notice = recorded.messages_seen[0].iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains(PLAN_MODE_NOTICE))
        });
        assert!(
            saw_plan_notice,
            "expected PLAN_MODE_NOTICE in runtime context"
        );
        assert_eq!(
            recorded.models_seen,
            vec!["qwen4-27b", "qwen4-27b", "qwen4-27b"]
        );
    }

    // Transition: /plan off -> transitions router to MacroPhase::Implement!
    let proposal = router.propose_plan_mode(false).unwrap();
    let transition = proposal
        .transition()
        .cloned()
        .expect("exiting plan mode should transition to implementer");
    assert_eq!(transition.to_model, "qwen4-35b-a3b");
    agent.profile = transition.target_profile;
    router.commit(proposal).unwrap();

    // Turn 2: /plan off (execute)
    agent.submit(&mut store, "Execute the plan").unwrap();
    agent
        .run_with_options(
            &mut store,
            &mut emit,
            &mut approve,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(ws_dir.join("out.txt")).unwrap(),
        "created after plan off\n"
    );
    let recorded = state.lock().unwrap();
    // Schemas must remain identical between plan mode and execution mode!
    let baseline = &recorded.tool_schemas_seen[0];
    for schema in &recorded.tool_schemas_seen {
        assert_eq!(schema, baseline);
    }
    assert_eq!(router.phase(), MacroPhase::Implement);
    assert_eq!(
        recorded.models_seen[3..],
        vec!["qwen4-35b-a3b", "qwen4-35b-a3b", "qwen4-35b-a3b"]
    );
}

/// Planning needs documentation and code navigation, so those are put to the
/// user as usual; a command is refused without asking.
#[tokio::test]
async fn plan_mode_asks_about_a_lookup_and_refuses_a_command() {
    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::unenforced(&ws_dir).unwrap();
    let session = store.create("plan", "local", &ws_dir, "system").unwrap();
    let profile = Profile::default();
    let profiles = BTreeMap::from([("local".into(), profile.clone())]);
    let mut router = MacroPhaseRouter::new("local".into(), profile.clone(), profiles);
    let proposal = router.propose_plan_mode(true).unwrap();
    router.commit(proposal).unwrap();
    let (provider, _) = RecordingProvider::new(vec![
        tool_call_msg("fetch", "web_fetch", json!({"url": "https://example.com"})),
        tool_call_msg(
            "lsp",
            "lsp",
            json!({"operation": "workspace_symbol", "query": "main"}),
        ),
        tool_call_msg("shell", "shell", json!({"command": "touch made"})),
        answer_msg("Plan: nothing to do."),
    ]);
    let mut agent = Agent::new(
        provider,
        profile,
        workspace,
        session,
        ApprovalMode::Ask,
        Some(10),
    );
    agent.submit(&mut store, "Plan it").unwrap();
    let mut asked = Vec::new();
    // Declined, so nothing is fetched and no server starts.
    let mut approve = |approval: &builder_app::agent::Approval<'_>| {
        asked.push(approval.action.tool_name().to_owned());
        false
    };
    agent
        .run_with_options(
            &mut store,
            &mut |_| {},
            &mut approve,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(asked, ["web_fetch", "lsp"]);
    let history = store.history_messages(&agent.session).unwrap();
    let results: Vec<_> = history
        .iter()
        .filter(|message| message.role == Role::Tool)
        .filter_map(|message| message.content.as_deref())
        .collect();
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(results[0].starts_with("DENIED: The user"), "{results:?}");
    assert!(results[1].starts_with("DENIED: The user"), "{results:?}");
    assert!(
        results[2].starts_with(PLAN_MODE_REFUSAL_PREFIX),
        "{results:?}"
    );
}

#[derive(Default)]
struct MockHttpState {
    chat_requests: Vec<Value>,
    switch_calls: Vec<String>,
    replies: VecDeque<String>,
}

fn sse_text_reply(text: &str) -> Response {
    let chunk = json!({
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": null
        }]
    });
    let done = json!({
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }]
    });
    let body = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    (StatusCode::OK, headers, body).into_response()
}

fn sse_shell_reply(call_id: &str, command: &str) -> Response {
    let args = json!({"command": command}).to_string();
    let chunk = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": "shell", "arguments": args}
                }]
            },
            "finish_reason": null
        }]
    });
    let done = json!({
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls"
        }]
    });
    let body = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    (StatusCode::OK, headers, body).into_response()
}

async fn spawn_mock_openai(
    replies: Vec<String>,
    gate_models: Option<(&'static str, Vec<&'static str>)>,
) -> (
    String,
    Arc<Mutex<MockHttpState>>,
    tokio::task::JoinHandle<()>,
) {
    let state = Arc::new(Mutex::new(MockHttpState {
        replies: replies.into(),
        ..Default::default()
    }));
    let active_gate = Arc::new(Mutex::new(gate_models.map(|(active, models)| {
        (
            active.to_owned(),
            models.into_iter().map(str::to_owned).collect::<Vec<_>>(),
        )
    })));
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post({
                let state = Arc::clone(&state);
                move |Json(body): Json<Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        let mut guard = state.lock().unwrap();
                        guard.chat_requests.push(body);
                        let reply = guard.replies.pop_front().unwrap_or_else(|| "ok".into());
                        if let Some(cmd) = reply.strip_prefix("SHELL:") {
                            let id = format!("call_{}", guard.chat_requests.len());
                            sse_shell_reply(&id, cmd)
                        } else {
                            sse_text_reply(&reply)
                        }
                    }
                }
            }),
        )
        .route(
            "/gate/status",
            get({
                let active_gate = Arc::clone(&active_gate);
                move || {
                    let active_gate = Arc::clone(&active_gate);
                    async move {
                        let guard = active_gate.lock().unwrap();
                        match guard.as_ref() {
                            Some((active, models)) => (
                                StatusCode::OK,
                                Json(json!({
                                    "switcher": {
                                        "active_model": active,
                                        "models": models
                                    },
                                    "backends": [{
                                        "id": 0,
                                        "slots": 1,
                                        "per_slot_context": 65536
                                    }]
                                })),
                            )
                                .into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                }
            }),
        )
        .route(
            "/gate/switch",
            post({
                let state = Arc::clone(&state);
                let active_gate = Arc::clone(&active_gate);
                move |Json(body): Json<Value>| {
                    let state = Arc::clone(&state);
                    let active_gate = Arc::clone(&active_gate);
                    async move {
                        let target = body["model"].as_str().unwrap_or("").to_owned();
                        state.lock().unwrap().switch_calls.push(target.clone());
                        if let Some((active, _)) = active_gate.lock().unwrap().as_mut() {
                            *active = target.clone();
                        }
                        Json(json!({
                            "status": "switched",
                            "model": target,
                            "elapsed_s": 0.1
                        }))
                    }
                }
            }),
        )
        .with_state(());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/v1"), state, handle)
}

#[tokio::test]
async fn mid_session_profile_switch_preserves_conversation_history_across_endpoints() {
    let (local_url, local_state, local_task) = spawn_mock_openai(
        vec!["Noted codeword ALPHA-42.".into()],
        Some(("qwen4-27b", vec!["qwen4-27b", "qwen4-35b-a3b"])),
    )
    .await;
    let (cloud_url, cloud_state, cloud_task) =
        spawn_mock_openai(vec!["Your codeword is ALPHA-42.".into()], None).await;

    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::unenforced(&ws_dir).unwrap();
    let session = store
        .create("profile-switch", "local", &ws_dir, "system")
        .unwrap();

    let local_profile = Profile {
        base_url: local_url,
        model: "qwen4-27b".into(),
        ..Profile::default()
    };
    let cloud_profile = Profile {
        base_url: cloud_url,
        model: "claude-sonnet-4-5".into(),
        ..Profile::default()
    };

    let mut agent = Agent::new(
        Endpoint::new(local_profile.clone()).unwrap(),
        local_profile,
        workspace,
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(4),
    );

    let mut emit = |_: AgentEvent| {};
    let mut approve = |_: &builder_app::agent::Approval<'_>| false;

    // Turn 1 on local endpoint
    agent
        .submit(&mut store, "Remember codeword ALPHA-42")
        .unwrap();
    agent
        .run(&mut store, &mut emit, &mut approve)
        .await
        .unwrap();

    // Mid-session profile switch to cloud endpoint (0 local VRAM swaps!)
    agent.switch_profile(cloud_profile).await.unwrap();
    assert_eq!(agent.session, session);
    assert_eq!(agent.profile.model, "claude-sonnet-4-5");

    // Turn 2 on cloud endpoint — must receive full Turn 1 history!
    agent.submit(&mut store, "What was the codeword?").unwrap();
    agent
        .run(&mut store, &mut emit, &mut approve)
        .await
        .unwrap();

    {
        let local = local_state.lock().unwrap();
        let cloud = cloud_state.lock().unwrap();
        assert_eq!(local.chat_requests.len(), 1);
        assert!(
            local.switch_calls.is_empty(),
            "profile switch must not trigger local VRAM swap"
        );
        assert_eq!(cloud.chat_requests.len(), 1);
        assert_eq!(cloud.chat_requests[0]["model"], "claude-sonnet-4-5");
        let serialized = cloud.chat_requests[0]["messages"].to_string();
        assert!(
            serialized.contains("ALPHA-42"),
            "cloud request must preserve prior conversation history: {serialized}"
        );
    }

    local_task.abort();
    cloud_task.abort();
}

#[tokio::test]
async fn config_shell_prefix_allowlist_works_in_ask_mode_but_never_overrides_readonly() {
    let (url, state, server) = spawn_mock_openai(
        vec![
            "SHELL:printf allowed-by-prefix".into(),
            "Shell command completed.".into(),
            "SHELL:printf allowed-by-prefix".into(),
            "Shell command was denied.".into(),
        ],
        None,
    )
    .await;

    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let config = Config {
        memory: Default::default(),
        permissions: PermissionsConfig {
            allow_shell_prefixes: vec!["printf".into()],
            allow_tools: vec![],
            ..Default::default()
        },
        trusted_workspaces: Default::default(),
        default_profile: "local".into(),
        profiles: BTreeMap::from([(
            "local".into(),
            Profile {
                base_url: url,
                model: "test-model".into(),
                ..Profile::default()
            },
        )]),
        ..Default::default()
    };
    config.save(home.path()).unwrap();

    // 1) --approval ask (non-TTY): allowlisted `printf` runs automatically!
    let ask_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"))
        .args([
            "--home",
            home.path().to_str().unwrap(),
            "-C",
            ws.path().to_str().unwrap(),
            "--approval",
            "ask",
            "run",
            "print greeting",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        ask_out.status.success(),
        "allowlisted command should succeed under ask: stderr={}",
        String::from_utf8_lossy(&ask_out.stderr)
    );
    let ask_req_2 = state.lock().unwrap().chat_requests[1]["messages"].to_string();
    assert!(
        ask_req_2.contains("allowed-by-prefix"),
        "expected allowlisted shell output in follow-up request: {ask_req_2}"
    );

    // 2) --approval read-only: ReadOnly is an ABSOLUTE CEILING -> denied despite allowlist!
    let ro_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"))
        .args([
            "--home",
            home.path().to_str().unwrap(),
            "-C",
            ws.path().to_str().unwrap(),
            "--approval",
            "read-only",
            "run",
            "print greeting",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        !ro_out.status.success(),
        "ReadOnly must remain an absolute ceiling and reject denied tool runs"
    );
    let ro_req_2 = state.lock().unwrap().chat_requests[3]["messages"].to_string();
    assert!(
        ro_req_2.contains("DENIED"),
        "expected DENIED tool message under ReadOnly: {ro_req_2}"
    );

    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn a_trusted_projects_deny_rule_refuses_a_tool_in_a_chat_run() {
    // `--approval trust` asks nothing, so only the project's deny rule can stop
    // `touch`: the chat start must open its workspace from the stack that
    // carries the project, not from the user's config alone.
    let run = |project: Option<&'static str>| async move {
        let (url, _state, server) =
            spawn_mock_openai(vec!["SHELL:touch marker".into(), "Finished.".into()], None).await;
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let mut config = Config {
            default_profile: "local".into(),
            profiles: BTreeMap::from([(
                "local".into(),
                Profile {
                    base_url: url,
                    model: "test-model".into(),
                    ..Profile::default()
                },
            )]),
            ..Default::default()
        };
        if let Some(project) = project {
            std::fs::write(ws.path().join(".buildog.toml"), project).unwrap();
            config
                .trusted_workspaces
                .push(builder_config::TrustedWorkspace::Path(
                    dunce::canonicalize(ws.path()).unwrap(),
                ));
        }
        config.save(home.path()).unwrap();
        tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"))
            .args([
                "--home",
                home.path().to_str().unwrap(),
                "-C",
                ws.path().to_str().unwrap(),
                "--approval",
                "trust",
                "run",
                "make a marker",
            ])
            .output()
            .await
            .unwrap();
        server.abort();
        ws.path().join("marker").exists()
    };
    assert!(
        run(None).await,
        "without the project's rule the command runs"
    );
    assert!(
        !run(Some("[permissions]\ndeny_shell_prefixes = [\"touch\"]\n")).await,
        "the trusted project's deny rule must refuse it"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn interactive_pty_profile_plan_and_escalate_end_to_end() {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PTY_BRIDGE_PY: &str = r#"
import os, pty, select, subprocess, sys, termios

master, slave = pty.openpty()
attrs = termios.tcgetattr(slave)
attrs[3] &= ~termios.ECHO
termios.tcsetattr(slave, termios.TCSANOW, attrs)

proc = subprocess.Popen(
    sys.argv[1:],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    start_new_session=True,
    close_fds=True,
)
os.close(slave)

stdin_fd = sys.stdin.fileno()
stdout_fd = sys.stdout.fileno()
os.set_blocking(stdin_fd, False)
os.set_blocking(master, False)

stdin_open = True
master_open = True

while master_open:
    rlist = [master] + ([stdin_fd] if stdin_open else [])
    readable, _, _ = select.select(rlist, [], [], 0.2)
    if master in readable:
        try:
            data = os.read(master, 4096)
        except OSError:
            data = b""
        if not data:
            master_open = False
        else:
            os.write(stdout_fd, data)
    if stdin_open and stdin_fd in readable:
        try:
            inp = os.read(stdin_fd, 4096)
        except OSError:
            inp = b""
        if not inp:
            stdin_open = False
        else:
            os.write(master, inp)
    if proc.poll() is not None and not master_open:
        break

try:
    os.close(master)
except OSError:
    pass
sys.exit(proc.wait())
"#;

    let (local_url, local_state, local_task) = spawn_mock_openai(
        vec![
            "SHELL:touch blocked_in_plan".into(),
            "Here is my concrete plan without executing commands.".into(),
        ],
        Some(("qwen4-27b", vec!["qwen4-27b", "qwen4-35b-a3b"])),
    )
    .await;
    let (cloud_url, cloud_state, cloud_task) =
        spawn_mock_openai(vec!["Cloud reviewer sees the full plan.".into()], None).await;

    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let config = Config {
        memory: Default::default(),
        permissions: PermissionsConfig::default(),
        trusted_workspaces: Default::default(),
        default_profile: "local".into(),
        profiles: BTreeMap::from([
            (
                "local".into(),
                Profile {
                    base_url: local_url,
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
                            profile: Some("cloud".into()),
                            model: None,
                        }),
                        escalate_on_stall: true,
                        ..Default::default()
                    },
                    ..Profile::default()
                },
            ),
            (
                "cloud".into(),
                Profile {
                    base_url: cloud_url,
                    model: "claude-sonnet-4-5".into(),
                    ..Profile::default()
                },
            ),
        ]),
        ..Default::default()
    };
    config.save(home.path()).unwrap();

    let mut child = tokio::process::Command::new("python3")
        .arg("-u")
        .arg("-c")
        .arg(PTY_BRIDGE_PY)
        .arg(env!("CARGO_BIN_EXE_buildog"))
        .args([
            "--home",
            home.path().to_str().unwrap(),
            "-C",
            ws.path().to_str().unwrap(),
            "--plain",
            "--auto",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let script = concat!(
        "/profile\n",
        "/plan on\n",
        "Design the change for TOKEN-99\n",
        "/plan off\n",
        "/escalate\n",
        "Review TOKEN-99\n",
        "/profile local\n",
        "/exit\n",
    );
    stdin.write_all(script.as_bytes()).await.unwrap();
    stdin.flush().await.unwrap();
    drop(stdin);

    let status = tokio::time::timeout(Duration::from_secs(20), child.wait())
        .await
        .expect("interactive session timed out")
        .unwrap();
    let output = reader.await.unwrap();
    assert!(status.success(), "PTY exit failed:\n{output}");

    // 1) /profile listed both profiles
    assert!(
        output.contains("local") && output.contains("cloud"),
        "{output}"
    );
    // 2) /plan on blocked shell execution
    assert!(output.contains("Plan mode ON"), "{output}");
    assert!(!ws.path().join("blocked_in_plan").exists());
    // 3) /plan off transitioned to implementer with a model swap
    assert!(output.contains("Plan mode OFF"), "{output}");
    assert!(output.contains("qwen4-35b-a3b"), "{output}");
    // 4) /escalate switched to the cloud profile and preserved history!
    assert!(output.contains("Escalated to reviewer"), "{output}");
    assert!(output.contains("profile switch"), "{output}");
    // 5) /profile local switched back cleanly
    assert!(
        output.contains("Switched profile: cloud → local"),
        "{output}"
    );

    let local = local_state.lock().unwrap();
    let cloud = cloud_state.lock().unwrap();
    assert_eq!(local.switch_calls, vec!["qwen4-35b-a3b"]);
    assert_eq!(cloud.chat_requests.len(), 1);
    let cloud_msgs = cloud.chat_requests[0]["messages"].to_string();
    assert!(
        cloud_msgs.contains("TOKEN-99"),
        "cloud reviewer must receive preserved history: {cloud_msgs}"
    );

    local_task.abort();
    cloud_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn interactive_pty_permission_prefix_prompt_allows_subsequent_matching_commands() {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PTY_BRIDGE_PY: &str = r#"
import os, pty, select, subprocess, sys, termios

master, slave = pty.openpty()
attrs = termios.tcgetattr(slave)
attrs[3] &= ~termios.ECHO
termios.tcsetattr(slave, termios.TCSANOW, attrs)

proc = subprocess.Popen(
    sys.argv[1:],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    start_new_session=True,
    close_fds=True,
)
os.close(slave)

stdin_fd = sys.stdin.fileno()
stdout_fd = sys.stdout.fileno()
os.set_blocking(stdin_fd, False)
os.set_blocking(master, False)

stdin_open = True
master_open = True

while master_open:
    rlist = [master] + ([stdin_fd] if stdin_open else [])
    readable, _, _ = select.select(rlist, [], [], 0.2)
    if master in readable:
        try:
            data = os.read(master, 4096)
        except OSError:
            data = b""
        if not data:
            master_open = False
        else:
            os.write(stdout_fd, data)
    if stdin_open and stdin_fd in readable:
        try:
            inp = os.read(stdin_fd, 4096)
        except OSError:
            inp = b""
        if not inp:
            stdin_open = False
        else:
            os.write(master, inp)
    if proc.poll() is not None and not master_open:
        break

try:
    os.close(master)
except OSError:
    pass
sys.exit(proc.wait())
"#;

    let (url, state, task) = spawn_mock_openai(
        vec![
            "SHELL:printf first-run".into(),
            "SHELL:printf second-run".into(),
            "Both printf commands succeeded.".into(),
        ],
        None,
    )
    .await;

    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let config = Config {
        memory: Default::default(),
        permissions: PermissionsConfig::default(),
        trusted_workspaces: Default::default(),
        default_profile: "local".into(),
        profiles: BTreeMap::from([(
            "local".into(),
            Profile {
                base_url: url,
                model: "test-model".into(),
                ..Profile::default()
            },
        )]),
        ..Default::default()
    };
    config.save(home.path()).unwrap();

    let mut child = tokio::process::Command::new("python3")
        .arg("-u")
        .arg("-c")
        .arg(PTY_BRIDGE_PY)
        .arg(env!("CARGO_BIN_EXE_buildog"))
        .args([
            "--home",
            home.path().to_str().unwrap(),
            "-C",
            ws.path().to_str().unwrap(),
            "--plain",
            "--approval",
            "ask",
        ])
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    // Send prompt, then answer ONLY ONCE with `p` (prefix) for `printf`, then /exit.
    // The second `printf second-run` MUST run without a second prompt!
    stdin
        .write_all(b"run two printf commands\np\n/exit\n")
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    drop(stdin);

    let status = tokio::time::timeout(Duration::from_secs(20), child.wait())
        .await
        .expect("interactive permission test timed out")
        .unwrap();
    let output = reader.await.unwrap();
    assert!(status.success(), "PTY exit failed:\n{output}");
    assert!(
        output.contains("[p] Prefix (`printf` with any arguments)"),
        "expected granular prefix prompt:\n{output}"
    );
    assert!(
        !output.contains("[a] Always"),
        "a shell command never offers [a] Always:\n{output}"
    );
    assert_eq!(
        output.matches("Approval required").count(),
        1,
        "second printf must be auto-approved by session prefix:\n{output}"
    );
    let requests = &state.lock().unwrap().chat_requests;
    assert_eq!(requests.len(), 3);
    assert!(requests[2]["messages"].to_string().contains("second-run"));

    task.abort();
}

fn routed_local_profile() -> Profile {
    Profile {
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
    }
}

fn routed_profiles(local: &Profile) -> BTreeMap<String, Profile> {
    let claude = Profile {
        base_url: "https://api.anthropic.com/v1".into(),
        model: "claude-sonnet-4-5".into(),
        ..Profile::default()
    };
    BTreeMap::from([("local".into(), local.clone()), ("claude".into(), claude)])
}

struct RoutedFixture {
    _dir: tempfile::TempDir,
    store: Store,
    agent: Agent<RecordingProvider>,
    state: Arc<Mutex<ScriptedState>>,
}

fn routed_fixture(profile: Profile, replies: Vec<Message>) -> RoutedFixture {
    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("a.txt"), "alpha\n").unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let session = store.create("routed", "local", &ws_dir, "system").unwrap();
    let (provider, state) = RecordingProvider::new(replies);
    let agent = Agent::new(
        provider,
        profile,
        Workspace::unenforced(&ws_dir).unwrap(),
        session,
        ApprovalMode::Trust,
        Some(12),
    );
    agent.submit(&mut store, "work").unwrap();
    RoutedFixture {
        _dir: dir,
        store,
        agent,
        state,
    }
}

impl RoutedFixture {
    async fn run(&mut self, router: &mut MacroPhaseRouter) -> anyhow::Result<Vec<AgentEvent>> {
        let mut events = Vec::new();
        self.agent
            .run_with_options(
                &mut self.store,
                &mut |event| events.push(event),
                &mut |_| true,
                RunOptions {
                    router: Some(router),
                    subagents: None,
                },
            )
            .await?;
        Ok(events)
    }
}

fn read_a() -> Value {
    json!({"path": "a.txt"})
}

#[tokio::test]
async fn a_failed_route_switch_leaves_the_router_unchanged_and_is_retried() {
    let local = routed_local_profile();
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), routed_profiles(&local));
    let mut fixture = routed_fixture(
        local,
        vec![
            tool_call_msg("c1", "read_file", read_a()),
            tool_call_msg(
                "c2",
                "todo_write",
                json!({"todos": [{"content": "Do it", "status": "in_progress"}]}),
            ),
            answer_msg("done"),
        ],
    );
    fixture.state.lock().unwrap().failing_profile_switches = 1;

    let error = fixture.run(&mut router).await.unwrap_err();
    assert!(
        error.to_string().contains("refused the switch"),
        "{error:#}"
    );
    // The router did not believe a swap happened that did not.
    assert_eq!(router.phase(), MacroPhase::Plan);
    assert_eq!(router.active_model(), "qwen4-27b");
    assert_eq!(router.model_swaps(), 0);
    assert_eq!(fixture.agent.profile.model, "qwen4-27b");

    // The next run proposes the switch again and this time completes it.
    let events = fixture.run(&mut router).await.unwrap();
    assert_eq!(router.phase(), MacroPhase::Implement);
    assert_eq!(router.active_model(), "qwen4-35b-a3b");
    assert_eq!(router.model_swaps(), 1);
    assert_eq!(fixture.agent.profile.model, "qwen4-35b-a3b");
    let routed = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::PhaseRouted { .. }))
        .count();
    assert_eq!(routed, 1);
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.models_seen.last().unwrap(), "qwen4-35b-a3b");
}

#[tokio::test]
async fn an_escalation_chosen_in_plan_mode_is_not_undone_by_the_next_round() {
    let local = routed_local_profile();
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), routed_profiles(&local));
    let proposal = router.propose_plan_mode(true).unwrap();
    router.commit(proposal).unwrap();
    // `/escalate`, as the interactive layer carries it out.
    let proposal = router.propose_escalation(None).unwrap();
    let target = proposal.transition().unwrap().target_profile.clone();
    router.commit(proposal).unwrap();
    let mut fixture = routed_fixture(
        target,
        vec![
            tool_call_msg("c1", "read_file", read_a()),
            tool_call_msg("c2", "list_files", json!({})),
            answer_msg("plan"),
        ],
    );
    let events = fixture.run(&mut router).await.unwrap();
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.models_seen, vec!["claude-sonnet-4-5"; 3]);
    assert!(state.switch_profile_calls.is_empty());
    assert_eq!(router.active_profile_name(), "claude");
    assert_eq!(router.profile_switches(), 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::PhaseRouted { .. }))
    );
}

#[tokio::test]
async fn a_reviewer_edits_files_itself_without_a_model_switch() {
    let local = routed_local_profile();
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), routed_profiles(&local));
    let proposal = router.propose_escalation(None).unwrap();
    let target = proposal.transition().unwrap().target_profile.clone();
    router.commit(proposal).unwrap();
    let mut fixture = routed_fixture(
        target,
        vec![
            tool_call_msg("c1", "read_file", read_a()),
            tool_call_msg(
                "c2",
                "edit_file",
                json!({"path": "a.txt", "old": "alpha", "new": "beta"}),
            ),
            tool_call_msg("c3", "list_files", json!({})),
            answer_msg("fixed one defect, nothing else found"),
        ],
    );
    let events = fixture.run(&mut router).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(fixture.agent.workspace.root().join("a.txt")).unwrap(),
        "beta\n"
    );
    let state = fixture.state.lock().unwrap();
    assert!(
        state
            .models_seen
            .iter()
            .all(|model| model == "claude-sonnet-4-5"),
        "{:?}",
        state.models_seen
    );
    assert!(state.switch_profile_calls.is_empty());
    assert!(state.switch_model_calls.is_empty());
    assert!(router.reviewing());
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::PhaseRouted { .. }))
    );
}

#[tokio::test]
async fn an_explicit_model_in_implement_is_not_reverted_by_routing() {
    let local = routed_local_profile();
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), routed_profiles(&local));
    let mut fixture = routed_fixture(
        local,
        vec![
            tool_call_msg("c1", "read_file", read_a()),
            tool_call_msg(
                "c2",
                "todo_write",
                json!({"todos": [{"content": "Do it", "status": "in_progress"}]}),
            ),
            tool_call_msg("c3", "read_file", read_a()),
            answer_msg("done"),
        ],
    );
    // The run reaches Implement on the implementer; the user then picks a
    // model of their own with /model and keeps working.
    fixture.state.lock().unwrap().replies.truncate(2);
    // The script ends there, which is how this run stops.
    let error = fixture.run(&mut router).await.unwrap_err();
    assert!(
        error.to_string().contains("no scripted reply remaining"),
        "{error:#}"
    );
    assert_eq!(router.active_model(), "qwen4-35b-a3b");
    fixture.agent.profile.model = "my-own-model".into();
    router.sync_external_model("my-own-model".into());
    {
        let mut state = fixture.state.lock().unwrap();
        state.models_seen.clear();
        state.replies.extend([
            tool_call_msg("c3", "read_file", read_a()),
            answer_msg("done"),
        ]);
    }
    fixture
        .agent
        .submit(&mut fixture.store, "keep going")
        .unwrap();
    fixture.run(&mut router).await.unwrap();
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.models_seen, vec!["my-own-model"; 2]);
    assert_eq!(router.model_swaps(), 1, "no swap back to the implementer");
}

#[tokio::test]
async fn a_stall_escalation_gives_the_reviewer_a_fresh_prompt_with_tools() {
    let mut local = routed_local_profile();
    local.routing.planner = None;
    local.routing.implementer = None;
    local.pipeline.progress_check_calls = 2;
    let reads = (1..=4).map(|n| tool_call_msg(&format!("r{n}"), "read_file", read_a()));
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), routed_profiles(&local));
    let mut fixture = routed_fixture(local, reads.chain([answer_msg("reviewed")]).collect());
    fixture.run(&mut router).await.unwrap();
    let state = fixture.state.lock().unwrap();
    assert_eq!(
        state.models_seen,
        [
            "qwen4-27b",
            "qwen4-27b",
            "qwen4-27b",
            "qwen4-27b",
            "claude-sonnet-4-5"
        ]
    );
    // The second stall round withheld tools from the local model and told it
    // so. The reviewer, brought in by that stall, is not told tools are
    // unavailable, and may use them.
    let conclusion = "Tools are unavailable";
    let text = |round: usize| {
        state.messages_seen[round]
            .iter()
            .filter_map(|message| message.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        !text(3).contains(conclusion),
        "the local model still had tools"
    );
    assert!(!text(4).contains(conclusion), "{}", text(4));
    assert_eq!(state.tool_choices_seen[4], ToolChoice::Auto);
}

#[tokio::test]
async fn a_reviewer_brought_in_by_a_batched_stall_is_not_forced_to_conclude() {
    // One response pushes the stalled model's streak to the hard stop, and
    // the next round escalates to a reviewer whose own hard stop is as low. It
    // inherits the history, not the stall: it may use tools, and its own tool
    // calls are not refused for the streak the stalled model built.
    let local = stalling_profile();
    let mut profiles = routed_profiles(&local);
    // The reviewer's thresholds are as tight as the local model's.
    profiles.get_mut("claude").unwrap().pipeline = local.pipeline.clone();
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles);
    let mut batch = tool_call_msg("b0", "read_file", read_a());
    for n in 1..2 {
        batch
            .tool_calls
            .extend(tool_call_msg(&format!("b{n}"), "read_file", read_a()).tool_calls);
    }
    let mut replies = identical_read_replies(3);
    replies.extend([
        batch,
        tool_call_msg("reviewer", "list_files", json!({})),
        answer_msg("reviewed"),
    ]);
    let mut fixture = routed_fixture(local, replies);
    fixture.run(&mut router).await.unwrap();
    let state = fixture.state.lock().unwrap();
    assert_eq!(
        state.models_seen,
        [
            "qwen4-27b",
            "qwen4-27b",
            "qwen4-27b",
            "qwen4-27b",
            "claude-sonnet-4-5",
            "claude-sonnet-4-5"
        ]
    );
    assert_eq!(state.tool_choices_seen[4], ToolChoice::Auto);
    assert_eq!(router.profile_switches(), 1);
}

#[tokio::test]
async fn an_interrupted_reviewer_that_is_retried_still_does_not_inherit_the_stall() {
    // The reviewer came in on a batched stall and its run stops at a round
    // limit, as an interrupt would stop it. The retry is a new run on the same
    // session and router: the reviewer still inherits the history, not the
    // stall, so it keeps its tools and may call them.
    let local = stalling_profile();
    let mut profiles = routed_profiles(&local);
    profiles.get_mut("claude").unwrap().pipeline = local.pipeline.clone();
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles);
    let mut batch = tool_call_msg("b0", "read_file", read_a());
    batch
        .tool_calls
        .extend(tool_call_msg("b1", "read_file", read_a()).tool_calls);
    let mut replies = identical_read_replies(3);
    replies.extend([
        batch,
        tool_call_msg("reviewer", "list_files", json!({})),
        tool_call_msg("reviewer2", "list_files", json!({"path": "."})),
        answer_msg("reviewed"),
    ]);
    let mut fixture = routed_fixture(local, replies);
    // Four local rounds, then the reviewer's first.
    fixture.agent.max_rounds = Some(5);
    assert!(
        fixture.run(&mut router).await.is_err(),
        "stopped at the limit"
    );
    assert_eq!(router.profile_switches(), 1);

    fixture.agent.max_rounds = Some(12);
    fixture.run(&mut router).await.unwrap();

    let state = fixture.state.lock().unwrap();
    assert_eq!(
        state.models_seen[5..],
        ["claude-sonnet-4-5", "claude-sonnet-4-5"]
    );
    assert_eq!(
        state.tool_choices_seen[5..],
        [ToolChoice::Auto, ToolChoice::Auto]
    );
    let journal = fixture.store.messages(&fixture.agent.session).unwrap();
    assert!(
        journal.iter().all(|message| !message
            .content
            .as_deref()
            .is_some_and(|text| text.starts_with("NOT RUN"))),
        "the reviewer's calls ran"
    );
}

#[tokio::test]
async fn a_stall_never_withholds_tool_use() {
    let mut local = routed_local_profile();
    local.routing = RoleRouting::default();
    local.pipeline.progress_check_calls = 1;
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), routed_profiles(&local));
    let mut batch = tool_call_msg("b0", "read_file", read_a());
    for n in 1..5 {
        batch
            .tool_calls
            .extend(tool_call_msg(&format!("b{n}"), "read_file", read_a()).tool_calls);
    }
    let mut fixture = routed_fixture(local, vec![batch, answer_msg("concluded")]);
    fixture.run(&mut router).await.unwrap();
    let state = fixture.state.lock().unwrap();
    assert_eq!(
        state.tool_choices_seen,
        [ToolChoice::Auto, ToolChoice::Auto]
    );
}

#[tokio::test]
async fn one_stalled_batch_is_one_stall_round_not_a_pile_of_them() {
    // Five identical reads in one response pass the stall count in a single
    // round. That must count as one stall round for routing, not five, so it
    // does not by itself escalate to the cloud.
    let mut local = routed_local_profile();
    local.routing.planner = None;
    local.routing.implementer = None;
    local.pipeline.progress_check_calls = 1;
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), routed_profiles(&local));
    let mut batch = tool_call_msg("b0", "read_file", read_a());
    for n in 1..5 {
        batch
            .tool_calls
            .extend(tool_call_msg(&format!("b{n}"), "read_file", read_a()).tool_calls);
    }
    let mut fixture = routed_fixture(local, vec![batch, answer_msg("concluded")]);
    fixture.run(&mut router).await.unwrap();
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.models_seen, ["qwen4-27b", "qwen4-27b"]);
    assert_eq!(router.profile_switches(), 0);
}

/// The profile of the stall tests: only a reviewer is routed, and two stall
/// rounds ask for it.
fn stalling_profile() -> Profile {
    let mut local = routed_local_profile();
    local.routing.planner = None;
    local.routing.implementer = None;
    local.pipeline.progress_check_calls = 2;
    local
}

fn identical_read_replies(count: usize) -> Vec<Message> {
    (1..=count)
        .map(|n| tool_call_msg(&format!("r{n}"), "read_file", read_a()))
        .collect()
}

#[tokio::test]
async fn a_stall_round_that_retries_at_the_output_limit_counts_once() {
    let local = stalling_profile();
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), routed_profiles(&local));
    let mut replies = identical_read_replies(3);
    replies.push(answer_msg("concluded"));
    let mut fixture = routed_fixture(local, replies);
    // The fourth model call is the first stall round's; it is cut off and
    // retried, which is the same round and not a second stall.
    fixture.state.lock().unwrap().output_limit_on_calls = vec![3];
    fixture.run(&mut router).await.unwrap();
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.models_seen, ["qwen4-27b"; 5]);
    assert_eq!(router.profile_switches(), 0);
}

#[tokio::test]
async fn a_reviewer_that_cannot_be_resolved_at_a_stall_does_not_abort_the_run() {
    let local = stalling_profile();
    // The reviewer's profile is not in the config the router was given.
    let profiles = BTreeMap::from([("local".to_owned(), local.clone())]);
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles);
    let mut replies = identical_read_replies(4);
    replies.push(answer_msg("concluded without the reviewer"));
    let mut fixture = routed_fixture(local, replies);
    let events = fixture.run(&mut router).await.unwrap();
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::MemoryNotice(text)
                if text.contains("Escalation to the reviewer was skipped")
                    && text.contains("'claude' does not exist")
        )),
        "the skipped escalation is reported"
    );
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.models_seen, ["qwen4-27b"; 5]);
    assert_eq!(router.profile_switches(), 0);
}

#[tokio::test]
async fn a_run_cancelled_after_its_switch_leaves_the_router_with_the_agent() {
    let local = routed_local_profile();
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), routed_profiles(&local));
    let mut fixture = routed_fixture(
        local,
        vec![
            tool_call_msg("c1", "read_file", read_a()),
            tool_call_msg(
                "c2",
                "todo_write",
                json!({"todos": [{"content": "Do it", "status": "in_progress"}]}),
            ),
            answer_msg("done"),
        ],
    );
    // Once the agent has switched, the probe that follows never answers: the
    // run is cancelled there, as Ctrl-C does. It waits for the hang and not a
    // fixed time, which a slow machine spends before the switch.
    let hung = {
        let mut state = fixture.state.lock().unwrap();
        state.hang_capacity_after_switch = true;
        Arc::clone(&state.hung)
    };
    let finished = tokio::select! {
        result = fixture.run(&mut router) => Some(result),
        () = hung.notified() => None,
    };
    assert!(finished.is_none(), "the run was cancelled mid-switch");
    assert_eq!(fixture.agent.profile.model, "qwen4-35b-a3b");
    assert_eq!(router.active_model(), "qwen4-35b-a3b");
    assert_eq!(router.phase(), MacroPhase::Implement);
    assert_eq!(router.model_swaps(), 1);
}

#[tokio::test]
async fn automated_plan_workflow_hands_off_implement_review_rework_and_blocks_reviewer_writes() {
    use builder_app::agent::{
        AutomatedPlanWorkflow, REVIEW_MODE_WRITE_REFUSAL, TransitionReason, pending,
    };
    use builder_core::domain::execution::ExecutionRepository;

    let mut local = routed_local_profile();
    local.model = "qwen4-35b-a3b".into();
    let profiles = routed_profiles(&local);
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles);
    // Start in Implement phase on implementer model (as after `/plan execute --auto`).
    let exit_plan = router.propose_plan_mode(false).unwrap();
    router.commit(exit_plan).unwrap();
    assert_eq!(router.phase(), MacroPhase::Implement);

    let mut fixture = routed_fixture(
        local,
        vec![
            // Cycle 1 — Implementer writes file, then signals ready_for_review.
            tool_call_msg(
                "w1",
                "write_file",
                json!({"path": "out.txt", "content": "hello"}),
            ),
            tool_call_msg(
                "h1",
                "phase_handoff",
                json!({"outcome": "ready_for_review", "summary": "Created out.txt"}),
            ),
            // Cycle 1 — Reviewer tries to write (must be blocked!), reads file,
            // runs a verification command (allowed), then requests changes.
            tool_call_msg(
                "rev-write",
                "write_file",
                json!({"path": "out.txt", "content": "reviewer-edit"}),
            ),
            tool_call_msg("rev-read", "read_file", json!({"path": "out.txt"})),
            tool_call_msg("rev-shell", "shell", json!({"command": "echo verified"})),
            tool_call_msg(
                "h2",
                "phase_handoff",
                json!({"outcome": "needs_changes", "summary": "Add trailing newline to out.txt"}),
            ),
            // Cycle 2 — Implementer applies fix and hands back to reviewer.
            tool_call_msg(
                "w2",
                "write_file",
                json!({"path": "out.txt", "content": "hello\n"}),
            ),
            tool_call_msg(
                "h3",
                "phase_handoff",
                json!({"outcome": "ready_for_review", "summary": "Added trailing newline"}),
            ),
            // Cycle 2 — Reviewer approves.
            tool_call_msg(
                "h4",
                "phase_handoff",
                json!({"outcome": "approved", "summary": "Clean and verified."}),
            ),
        ],
    );

    let mut events = Vec::new();
    router.start_workflow(AutomatedPlanWorkflow::new(3, true));
    fixture
        .agent
        .run_with_options(
            &mut fixture.store,
            &mut |event| events.push(event),
            &mut |_| true,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await
        .unwrap();
    assert!(
        router.workflow().is_none(),
        "the workflow ends with the turn it drove"
    );

    // Reviewer's write attempt was mechanically refused, while its read & shell ran.
    let blocked_out = fixture
        .store
        .tool_result(&fixture.agent.session, "rev-write")
        .unwrap()
        .unwrap();
    assert_eq!(blocked_out, REVIEW_MODE_WRITE_REFUSAL);
    let shell_out = fixture
        .store
        .tool_result(&fixture.agent.session, "rev-shell")
        .unwrap()
        .unwrap();
    assert!(
        shell_out.contains("verified"),
        "shell should run in review: {shell_out}"
    );

    // Final file reflects implementer's cycle 2 fix, never reviewer's blocked edit.
    assert_eq!(
        std::fs::read_to_string(fixture.agent.workspace.root().join("out.txt")).unwrap(),
        "hello\n"
    );

    // Verify exact model switches: Implement -> Review -> Implement -> Review.
    let routed: Vec<(MacroPhase, String, TransitionReason)> = events
        .iter()
        .filter_map(|ev| match ev {
            AgentEvent::PhaseRouted {
                phase,
                model,
                reason,
                ..
            } => Some((*phase, model.clone(), *reason)),
            _ => None,
        })
        .collect();
    assert_eq!(
        routed,
        vec![
            (
                MacroPhase::Review,
                "claude-sonnet-4-5".to_owned(),
                TransitionReason::AutoReviewStarted,
            ),
            (
                MacroPhase::Implement,
                "qwen4-35b-a3b".to_owned(),
                TransitionReason::ReviewReworkRequested,
            ),
            (
                MacroPhase::Review,
                "claude-sonnet-4-5".to_owned(),
                TransitionReason::AutoReviewStarted,
            ),
            // The review over, the chat goes on with the model that implements.
            (
                MacroPhase::Implement,
                "qwen4-35b-a3b".to_owned(),
                TransitionReason::WorkflowEnded,
            ),
        ]
    );

    // Workflow finished cleanly and session is no longer pending.
    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::WorkflowStageChanged { stage, cycle: 2, max_cycles: 3, .. }
            if stage == "done"
    )));
    let messages = fixture.store.messages(&fixture.agent.session).unwrap();
    assert!(!pending(&messages));
    assert!(
        messages
            .last()
            .and_then(|m| m.content.as_deref())
            .is_some_and(|c| c.contains("approved by reviewer (cycle 2/3)"))
    );
}

#[tokio::test]
async fn automated_plan_workflow_preserves_review_stage_across_interrupted_run_and_retry() {
    use builder_app::agent::{AutomatedPlanWorkflow, WorkflowStage, pending};
    use builder_core::domain::routing::RoutingRepository;

    let mut local = routed_local_profile();
    local.model = "qwen4-35b-a3b".into();
    let profiles = routed_profiles(&local);
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles.clone());
    let restarted_profile = local.clone();
    let exit_plan = router.propose_plan_mode(false).unwrap();
    router.commit(exit_plan).unwrap();

    // First run hands off to Review (cycle 1), then stops after max_rounds=2
    // while the reviewer is still pending (simulating a mid-review pause).
    let mut fixture = routed_fixture(
        local,
        vec![
            tool_call_msg(
                "h1",
                "phase_handoff",
                json!({"outcome": "ready_for_review", "summary": "Implemented change."}),
            ),
            tool_call_msg("rev-read", "read_file", json!({"path": "out.txt"})),
            tool_call_msg(
                "h2",
                "phase_handoff",
                json!({"outcome": "approved", "summary": "Looks good after retry."}),
            ),
        ],
    );
    fixture.agent.max_rounds = Some(2);

    router.start_workflow(AutomatedPlanWorkflow::new(3, true));
    let paused = fixture
        .agent
        .run_with_options(
            &mut fixture.store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await;
    assert!(
        paused.is_err(),
        "first run pauses at max_rounds=2 mid-review"
    );

    let workflow = router
        .workflow()
        .expect("workflow stays active after mid-review pause");
    assert!(!workflow.is_finished());
    assert_eq!(workflow.stage(), WorkflowStage::Reviewing { cycle: 1 });
    assert!(workflow.blocks_writes());
    assert!(pending(
        &fixture.store.messages(&fixture.agent.session).unwrap()
    ));

    // The stage is saved with the session's routing, so a new process
    // (`builder resume`, then `/retry`) finishes from Reviewing cycle 1.
    let saved = fixture
        .store
        .routing(&fixture.agent.session)
        .unwrap()
        .expect("routing saved at the pause");
    assert_eq!(
        saved.workflow.map(|record| record.stage),
        Some(WorkflowStage::Reviewing { cycle: 1 })
    );
    let mut router = MacroPhaseRouter::new("local".into(), restarted_profile, profiles);
    router.restore(&saved);
    fixture.agent.max_rounds = Some(6);
    fixture
        .agent
        .run_with_options(
            &mut fixture.store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await
        .unwrap();

    assert!(router.workflow().is_none());
    assert_eq!(
        fixture
            .store
            .routing(&fixture.agent.session)
            .unwrap()
            .and_then(|record| record.workflow),
        None
    );
    let messages = fixture.store.messages(&fixture.agent.session).unwrap();
    assert!(!pending(&messages));
    assert!(
        messages
            .last()
            .and_then(|m| m.content.as_deref())
            .is_some_and(|c| c.contains("approved by reviewer (cycle 1/3)"))
    );
}
