//! Integration tests for swap-minimizing macro-phase orchestration,
//! `/plan` mode, mid-session `/profile` & `/escalate` switching, and
//! `[permissions]` allowlists under `ApprovalMode` ceilings.

use axum::{
    Json, Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder::agent::{
    Agent, AgentEvent, ApprovalMode, MacroPhase, MacroPhaseRouter, PLAN_MODE_NOTICE,
    PLAN_MODE_REFUSAL_PREFIX, RunOptions,
};
use builder_core::{
    config::{Config, PermissionsConfig, Profile, RoleRouting, RoleTarget, SessionRuntimeConfig},
    protocol::{Function, Message, Role, ToolCall},
    store::Store,
};
use builder_provider::{Endpoint, Event, Provider};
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

    async fn switch_profile(&mut self, profile: &Profile) -> anyhow::Result<()> {
        self.state
            .lock()
            .unwrap()
            .switch_profile_calls
            .push(profile.model.clone());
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
        state.models_seen.push(runtime.model.clone());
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
    let workspace = Workspace::new(&ws_dir).unwrap();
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

    let mut agent = Agent {
        extensions: None,
        provider,
        memory: None,
        profile: local,
        workspace,
        session,
        approval: ApprovalMode::Trust,
        max_rounds: Some(10),
    };
    agent.submit(&mut store, "Update hello.txt").unwrap();

    let mut routed_events = Vec::new();
    let mut emit = |event: AgentEvent| {
        if let AgentEvent::PhaseRouted {
            phase,
            profile,
            model,
            local_vram_swap,
            ..
        } = event
        {
            routed_events.push((phase, profile, model, local_vram_swap));
        }
    };
    let mut approve = |_: &builder_tools::Action| true;

    agent
        .run_with_options(
            &mut store,
            &mut emit,
            &mut approve,
            RunOptions {
                plan_mode: false,
                router: Some(&mut router),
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
    assert!(recorded.switch_profile_calls.is_empty());
    assert_eq!(router.local_swaps(), 1);
    assert_eq!(router.cloud_switches(), 0);
    assert_eq!(router.phase(), MacroPhase::Implement);
    assert_eq!(
        routed_events,
        vec![(
            "implement".into(),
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
async fn stall_escalation_switches_to_cloud_profile_with_zero_local_vram_swaps() {
    let dir = tempfile::tempdir().unwrap();
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("data.txt"), "actual content\n").unwrap();

    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::new(&ws_dir).unwrap();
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

    let mut agent = Agent {
        extensions: None,
        provider,
        memory: None,
        profile: local,
        workspace,
        session,
        approval: ApprovalMode::Trust,
        max_rounds: Some(10),
    };
    agent.submit(&mut store, "Fix data.txt").unwrap();

    let mut routed_events = Vec::new();
    let mut emit = |event: AgentEvent| {
        if let AgentEvent::PhaseRouted {
            phase,
            profile,
            model,
            local_vram_swap,
            ..
        } = event
        {
            routed_events.push((phase, profile, model, local_vram_swap));
        }
    };
    let mut approve = |_: &builder_tools::Action| true;

    agent
        .run_with_options(
            &mut store,
            &mut emit,
            &mut approve,
            RunOptions {
                plan_mode: false,
                router: Some(&mut router),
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
    // ZERO local VRAM swaps!
    assert!(recorded.switch_model_calls.is_empty());
    assert_eq!(recorded.switch_profile_calls, vec!["claude-sonnet-4-5"]);
    assert_eq!(router.local_swaps(), 0);
    assert_eq!(router.cloud_switches(), 1);
    assert_eq!(router.phase(), MacroPhase::Review);
    assert_eq!(
        routed_events,
        vec![(
            "review".into(),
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
    let workspace = Workspace::new(&ws_dir).unwrap();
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
        },
        ..Profile::default()
    };
    let profiles = BTreeMap::from([("local".into(), local.clone())]);
    let mut router = MacroPhaseRouter::new("local".into(), local.clone(), profiles);
    router.set_plan_mode(true).unwrap();

    let (provider, state) = RecordingProvider::new(vec![
        // Turn 1 (plan_mode = true):
        // 1) Read succeeds
        tool_call_msg("p1", "read_file", json!({"path": "notes.txt"})),
        // 2) Write + Shell are mechanically blocked!
        Message {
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

    let mut agent = Agent {
        extensions: None,
        provider,
        memory: None,
        profile: local,
        workspace,
        session,
        approval: ApprovalMode::Trust,
        max_rounds: Some(10),
    };

    // Turn 1: /plan on
    agent
        .submit(&mut store, "Plan how to update files")
        .unwrap();
    let mut emit = |_: AgentEvent| {};
    let mut approve = |_: &builder_tools::Action| true;
    agent
        .run_with_options(
            &mut store,
            &mut emit,
            &mut approve,
            RunOptions {
                plan_mode: true,
                router: Some(&mut router),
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
    let outcome = builder::completion::assess(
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
    let transition = router
        .set_plan_mode(false)
        .unwrap()
        .expect("exiting plan mode should transition to implementer");
    assert_eq!(transition.to_model, "qwen4-35b-a3b");
    agent.profile = transition.target_profile;

    // Turn 2: /plan off (execute)
    agent.submit(&mut store, "Execute the plan").unwrap();
    agent
        .run_with_options(
            &mut store,
            &mut emit,
            &mut approve,
            RunOptions {
                plan_mode: false,
                router: Some(&mut router),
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
    let workspace = Workspace::new(&ws_dir).unwrap();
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

    let mut agent = Agent {
        extensions: None,
        provider: Endpoint::new(local_profile.clone()).unwrap(),
        memory: None,
        profile: local_profile,
        workspace,
        session: session.clone(),
        approval: ApprovalMode::ReadOnly,
        max_rounds: Some(4),
    };

    let mut emit = |_: AgentEvent| {};
    let mut approve = |_: &builder_tools::Action| false;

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
    };
    config.save(home.path()).unwrap();

    // 1) --approval ask (non-TTY): allowlisted `printf` runs automatically!
    let ask_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_builder"))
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
    let ro_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_builder"))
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
    };
    config.save(home.path()).unwrap();

    let mut child = tokio::process::Command::new("python3")
        .arg("-u")
        .arg("-c")
        .arg(PTY_BRIDGE_PY)
        .arg(env!("CARGO_BIN_EXE_builder"))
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
    // 3) /plan off transitioned to implementer with 1 local swap
    assert!(output.contains("Plan mode OFF"), "{output}");
    assert!(output.contains("qwen4-35b-a3b"), "{output}");
    // 4) /escalate switched to cloud with 0 local VRAM swaps and preserved history!
    assert!(output.contains("Escalated to reviewer"), "{output}");
    assert!(output.contains("0 local VRAM swaps"), "{output}");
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
    };
    config.save(home.path()).unwrap();

    let mut child = tokio::process::Command::new("python3")
        .arg("-u")
        .arg("-c")
        .arg(PTY_BRIDGE_PY)
        .arg(env!("CARGO_BIN_EXE_builder"))
        .args([
            "--home",
            home.path().to_str().unwrap(),
            "-C",
            ws.path().to_str().unwrap(),
            "--plain",
            "--approval",
            "ask",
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
        output.contains("[p]refix (`printf` with any arguments)"),
        "expected granular prefix prompt:\n{output}"
    );
    assert!(
        !output.contains("[a]lways"),
        "a shell command never offers [a]lways:\n{output}"
    );
    assert_eq!(
        output.matches("approval required").count(),
        1,
        "second printf must be auto-approved by session prefix:\n{output}"
    );
    let requests = &state.lock().unwrap().chat_requests;
    assert_eq!(requests.len(), 3);
    assert!(requests[2]["messages"].to_string().contains("second-run"));

    task.abort();
}
