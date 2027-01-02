use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post};
use builder_app::agent::{Agent, ApprovalMode, pending};
use builder_config::Profile;
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::protocol::{Message, Role};
use builder_core::domain::session::{
    JournalRepository, SessionLocks, SessionRepository, TurnRepository,
};
use builder_provider::{Endpoint, Event, Provider, SseDecoder};
use builder_store::{Store, ToolOutcome, ToolRunState};
use builder_tools::Workspace;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

/// The newest message of a role in a captured request. Request-only context
/// (runtime guidance, research/memory packets, budget notes) trails the saved
/// history so the prompt prefix stays cacheable, so `.last()` is no longer
/// "the newest history message".
fn last_of<'a>(request: &'a serde_json::Value, role: &str) -> &'a serde_json::Value {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| {
            m["role"] == role
                && !m["content"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("[Buildog runtime")
        })
        .unwrap()
}

type Responses = VecDeque<(StatusCode, String)>;
#[derive(Clone)]
struct Mock {
    replies: Arc<Mutex<Responses>>,
    requests: Arc<Mutex<Vec<Value>>>,
}
struct Server {
    profile: Profile,
    mock: Mock,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn server(replies: Vec<(StatusCode, String)>) -> Server {
    let mock = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Default::default(),
    };
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(state): State<Mock>, Json(body): Json<Value>| async move {
                    state.requests.lock().unwrap().push(body);
                    let (status, body) = state.replies.lock().unwrap().pop_front().unwrap_or((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "unexpected request".into(),
                    ));
                    (
                        status,
                        [("content-type", "text/event-stream"), ("retry-after", "0")],
                        body,
                    )
                        .into_response()
                },
            ),
        )
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = Profile {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        max_attempts: 3,
        ..Profile::default()
    };
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server {
        profile,
        mock,
        task,
    }
}
fn delta(value: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":value,"finish_reason":null}]})
    )
}
fn finish(reason: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]})
    )
}
fn text_reply(text: &str) -> (StatusCode, String) {
    (
        StatusCode::OK,
        format!("{}{}", delta(json!({"content":text})), finish("stop")),
    )
}

fn read_message(id: &str, args: Value) -> Message {
    serde_json::from_value(json!({
        "role":"assistant", "content":null,
        "tool_calls":[{"id":id,"type":"function","function":{
            "name":"read_file","arguments":args.to_string()
        }}]
    }))
    .unwrap()
}

fn shell_message(id: &str, command: &str) -> Message {
    serde_json::from_value(json!({
        "role":"assistant", "content":null,
        "tool_calls":[{"id":id,"type":"function","function":{
            "name":"shell","arguments":json!({"command":command}).to_string()
        }}]
    }))
    .unwrap()
}

fn seed_investigation(store: &mut Store, session: &str) {
    store
        .append(session, &Message::text(Role::User, "Fix the located rate"))
        .unwrap();
    for index in 0..12 {
        let id = format!("old_read_{index}");
        store
            .append(session, &read_message(&id, json!({"path":"rate.ts"})))
            .unwrap();
        store.claim_tool(session, &id).unwrap();
        store
            .complete_tool(session, &id, "    1  old rate")
            .unwrap();
    }
}

#[tokio::test]
async fn a_long_investigation_gets_no_runtime_note_and_its_edit_runs() {
    let mut write = tool_message();
    write.tool_calls[0].id = "progress_write".into();
    let server = server(vec![
        (
            StatusCode::OK,
            format!(
                "{}{}",
                delta(json!({"tool_calls":[{
                    "index":0,"id":"progress_write","type":"function",
                    "function": write.tool_calls[0].function
                }]})),
                finish("tool_calls")
            ),
        ),
        text_reply("Changed the rate."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("progress", "local", home.path(), "system")
        .unwrap();
    seed_investigation(&mut store, &session);
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    let mut profile = server.profile.clone();
    profile.context_tokens = Some(163_840);
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(4),
    );
    agent
        .run(&mut store, &mut |_| {}, &mut |_| {
            panic!("auto already authorized")
        })
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(home.path().join("result.txt")).unwrap(),
        "done"
    );
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0]["tools"].is_array());
    let recovered = requests[0]["messages"].as_array().unwrap();
    assert!(recovered.iter().any(|m| m["role"] == "tool"));
    assert!(
        recovered
            .iter()
            .any(|m| m["role"] == "user" && m["content"] == "Fix the located rate")
    );
    // Twelve reads of one file: no count is reported, no tool is paused and
    // no continuation is added.
    for request in requests.iter() {
        let prompt = request["messages"].to_string();
        for phrase in [
            "Buildog runtime continuation",
            "Progress check",
            "Runtime progress check",
            "is paused",
        ] {
            assert!(!prompt.contains(phrase), "{phrase:?} in {prompt}");
        }
    }
    assert!(store.archived_messages(&session).unwrap().is_empty());
}

#[tokio::test]
async fn twelve_distinct_successful_reads_keep_discovery_tools_available() {
    let server = server(vec![text_reply("The requested evidence is available.")]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("distinct-reads", "local", home.path(), "system")
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "Investigate the repository"),
        )
        .unwrap();
    for index in 0..12 {
        let id = format!("distinct_read_{index}");
        let path = format!("src/module_{index}.rs");
        store
            .append(&session, &read_message(&id, json!({"path":path})))
            .unwrap();
        store.claim_tool(&session, &id).unwrap();
        store
            .complete_tool_with_outcome(
                &session,
                &id,
                &format!("source evidence {index}"),
                ToolOutcome::Succeeded,
            )
            .unwrap();
    }
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session,
        ApprovalMode::Trust,
        Some(2),
    );
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();

    let requests = server.mock.requests.lock().unwrap();
    let names = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect::<std::collections::HashSet<_>>();
    assert!(names.contains("list_files"));
    assert!(names.contains("search"));
    assert!(names.contains("subagent"));
}

#[tokio::test]
async fn unique_shell_commands_after_restart_get_no_runtime_note() {
    let server = server(vec![text_reply(
        "Answered from the existing command results without another tool.",
    )])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("shell liveness", "local", home.path(), "system")
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "Answer without spinning"),
        )
        .unwrap();
    for index in 0..12 {
        let id = format!("shell_history_{index}");
        let call = serde_json::from_value(json!({
            "role":"assistant",
            "content":null,
            "tool_calls":[{
                "id":id,
                "type":"function",
                "function":{
                    "name":"shell",
                    "arguments":json!({"command":format!("printf {index}")}).to_string()
                }
            }]
        }))
        .unwrap();
        store.append(&session, &call).unwrap();
        store.claim_tool(&session, &id).unwrap();
        store
            .complete_tool_with_outcome(
                &session,
                &id,
                "exit: exit status: 0",
                builder_store::ToolOutcome::Succeeded,
            )
            .unwrap();
    }
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    agent
        .run(&mut store, &mut |_| {}, &mut |_| {
            panic!("no new tool should execute")
        })
        .await
        .unwrap();
    assert!(!pending(&store.messages(&session).unwrap()));
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0]["tools"].is_array());
    assert!(
        !requests[0]["messages"]
            .to_string()
            .contains("Progress check")
    );
}

#[tokio::test]
async fn a_saved_shell_batch_runs_every_call_after_a_long_stall() {
    let server = server(vec![text_reply("Recorded every marker.")]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("durable execution bound", "local", home.path(), "system")
        .unwrap();
    seed_investigation(&mut store, &session);
    let calls = (0..16)
        .map(|index| {
            json!({
                "id":format!("bounded_shell_{index}"),
                "type":"function",
                "function":{
                    "name":"shell",
                    "arguments":json!({
                        "command":format!("printf '{index}\\n' >> bounded-marker")
                    }).to_string()
                }
            })
        })
        .collect::<Vec<_>>();
    let batch: Message = serde_json::from_value(json!({
        "role":"assistant", "content":null, "tool_calls":calls
    }))
    .unwrap();
    store.append(&session, &batch).unwrap();
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    // Twelve repeated reads, then sixteen shell commands that are never new
    // evidence: far past the retired 20-call limit, and every call runs.
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(home.path().join("bounded-marker"))
            .unwrap()
            .lines()
            .count(),
        16
    );
    assert_eq!(store.tool_outcomes(&session).unwrap().len(), 28);
    for call in &batch.tool_calls {
        assert_eq!(
            store.tool_run_state(&session, &call.id).unwrap(),
            ToolRunState::Finished
        );
    }
    assert_eq!(server.mock.requests.lock().unwrap().len(), 1);
    assert!(!pending(&store.messages(&session).unwrap()));
}

#[tokio::test]
async fn repeated_denials_never_force_a_tool_free_conclusion() {
    let replies = (0..7)
        .map(|i| {
            (
                StatusCode::OK,
                format!(
                    "{}{}",
                    delta(json!({"tool_calls":[{
                        "index":0,"id":format!("loop_{i}"),"type":"function",
                        "function": json!({"name":"write_file","arguments":json!({"path":format!("denied_{}.txt", i),"content":"no"}).to_string()})
                    }]})),
                    finish("tool_calls")
                ),
            )
        })
        .chain([text_reply(
            "I could not complete the requested edit from the verified evidence.",
        )])
        .collect();
    let server = server(replies).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("rate.ts"), "old rate").unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("loop", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Investigate safely"))
        .unwrap();
    for index in 0..12 {
        let id = format!("prior_denial_{index}");
        let mut denied = tool_message();
        denied.tool_calls[0].id = id.clone();
        denied.tool_calls[0].function.name = "write_file".into();
        denied.tool_calls[0].function.arguments =
            json!({"path":format!("prior_{index}.txt"),"content":"no"}).to_string();
        store.append(&session, &denied).unwrap();
        store.claim_tool(&session, &id).unwrap();
        store
            .complete_tool_with_outcome(
                &session,
                &id,
                "DENIED: read-only mode",
                ToolOutcome::Denied,
            )
            .unwrap();
    }
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(20),
    );
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    assert!(!pending(&store.messages(&session).unwrap()));
    assert_eq!(server.mock.requests.lock().unwrap().len(), 8);
    let requests = server.mock.requests.lock().unwrap();
    // Tool schemas stay static across every round to preserve server KV
    // prefix caches, and no round is turned into a tool-free conclusion.
    for request in requests.iter() {
        assert_eq!(request["tools"], requests[0]["tools"]);
        let prompt = request["messages"].to_string();
        assert!(!prompt.contains("conclusion round"), "{prompt}");
        assert!(!prompt.contains("Conclude the original task"), "{prompt}");
    }
    let names = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect::<Vec<_>>();
    // Nor is the run offered what it would always refuse.
    assert!(names.contains(&"search"), "{names:?}");
    assert!(!names.contains(&"write_file"), "{names:?}");
}

#[tokio::test]
async fn tool_markup_after_a_long_investigation_is_repaired_without_execution() {
    let server = server(vec![
        text_reply(
            "<tool_call>\n<function=search>\n<parameter=query>playerX</parameter>\n</function>\n</tool_call>",
        ),
        text_reply(r#"{"status":"blocked"}"#),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("arena.ts"), "export const arena = true;\n").unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("raw conclusion", "local", home.path(), "system")
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "Return only JSON with a status field."),
        )
        .unwrap();
    seed_investigation(&mut store, &session);
    for index in 12..20 {
        let id = format!("more_read_{index}");
        store
            .append(&session, &read_message(&id, json!({"path":"arena.ts"})))
            .unwrap();
        store.claim_tool(&session, &id).unwrap();
        store
            .complete_tool(&session, &id, "    1  export const arena = true;")
            .unwrap();
    }
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(4),
    );
    let mut visible = String::new();
    agent
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::Model(Event::Delta(text)) = event {
                    visible.push_str(&text);
                }
            },
            &mut |_| panic!("conclusion must not execute tools"),
        )
        .await
        .unwrap();

    // An ordinary round streams as it arrives, so the discarded draft was
    // shown before the markup was recognized; the saved answer is the retry.
    assert!(visible.ends_with(r#"{"status":"blocked"}"#), "{visible}");
    assert_eq!(server.mock.requests.lock().unwrap().len(), 2);
    let requests = server.mock.requests.lock().unwrap();
    for request in requests.iter() {
        assert_eq!(request["tools"], requests[0]["tools"]);
        assert!(!request["messages"].to_string().contains("prose only"));
    }
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("Runtime tool-call check")
    );
    assert_eq!(
        store
            .messages(&session)
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some(r#"{"status":"blocked"}"#)
    );
}

#[tokio::test]
async fn repeated_shell_loop_is_answered_not_run_at_the_fourth_request_after_restart() {
    let mut replies: Vec<_> = (0..4)
        .map(|index| {
            (
                StatusCode::OK,
                format!(
                    "{}{}",
                    delta(json!({"tool_calls":[{
                        "index":0,
                        "id":format!("same_shell_{index}"),
                        "type":"function",
                        "function":{
                            "name":"shell",
                            "arguments":"{\"command\":\"printf stable\"}"
                        }
                    }]})),
                    finish("tool_calls")
                ),
            )
        })
        .collect();
    replies.push(text_reply("It prints stable."));
    let server = server(replies).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("repeated shell", "local", home.path(), "system")
        .unwrap();
    let mut agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    agent.submit(&mut store, "Answer without looping").unwrap();
    assert!(
        agent
            .run(&mut store, &mut |_| {}, &mut |_| false)
            .await
            .unwrap_err()
            .to_string()
            .contains("requested limit of 3 model rounds")
    );
    assert_eq!(store.tool_outcomes(&session).unwrap().len(), 2);

    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    agent.max_rounds = Some(5);
    // The fourth identical request is answered, not run, and the run goes on
    // to the model's answer instead of stopping.
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    let outcomes = store.tool_outcomes(&session).unwrap();
    for index in 0..3 {
        assert_eq!(
            outcomes[&format!("same_shell_{index}")],
            ToolOutcome::Succeeded
        );
    }
    assert_eq!(outcomes["same_shell_3"], ToolOutcome::Failed);
    let refused = store
        .tool_result(&session, "same_shell_3")
        .unwrap()
        .unwrap();
    assert!(
        refused.starts_with("NOT RUN") && refused.contains("3 times"),
        "{refused}"
    );
    assert!(!pending(&store.messages(&session).unwrap()));

    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(
        requests[3]["messages"]
            .to_string()
            .contains("Runtime repetition check")
    );
    assert!(requests[4]["messages"].to_string().contains("NOT RUN"));
}

#[tokio::test]
async fn a_repeat_is_nudged_when_it_happens_and_not_on_every_later_round() {
    let shell = |id: &str, command: &str| {
        (
            StatusCode::OK,
            format!(
                "{}{}",
                delta(json!({"tool_calls":[{
                    "index":0, "id":id, "type":"function",
                    "function":{"name":"shell","arguments":json!({"command":command}).to_string()}
                }]})),
                finish("tool_calls")
            ),
        )
    };
    let server = server(vec![
        shell("same_0", "printf stable"),
        shell("same_1", "printf stable"),
        shell("same_2", "printf stable"),
        shell("other_0", "printf one"),
        shell("other_1", "printf two"),
        // Asked for again and refused: a repeat, but not one more run of it.
        shell("same_3", "printf stable"),
        shell("other_2", "printf three"),
        text_reply("Done."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("moved on", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        None,
    );
    agent.submit(&mut store, "Look around").unwrap();
    let mut nudges = Vec::new();
    agent
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::RepetitionNotice { count, .. } = event {
                    nudges.push(count);
                }
            },
            &mut |_| false,
        )
        .await
        .unwrap();
    assert_eq!(nudges, [3, 3]);
    let nudged = server
        .mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            request["messages"]
                .to_string()
                .contains("Runtime repetition check")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        nudged,
        [false, false, false, true, false, false, true, false]
    );
}

#[tokio::test]
async fn repeated_calls_inside_one_batch_run_to_the_limit_and_the_rest_are_answered() {
    let calls = (0..4)
        .map(|index| {
            json!({
                "index":index,
                "id":format!("same_batch_{index}"),
                "type":"function",
                "function":{
                    "name":"shell",
                    "arguments":"{\"command\":\"printf stable\"}"
                }
            })
        })
        .collect::<Vec<_>>();
    let server = server(vec![
        (
            StatusCode::OK,
            format!(
                "{}{}",
                delta(json!({"tool_calls":calls})),
                finish("tool_calls")
            ),
        ),
        text_reply("It prints stable."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("repeated batch", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(2),
    );
    agent.submit(&mut store, "Do bounded work").unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    let outcomes = store.tool_outcomes(&session).unwrap();
    for index in 0..3 {
        assert_eq!(
            outcomes[&format!("same_batch_{index}")],
            ToolOutcome::Succeeded
        );
    }
    assert_eq!(outcomes["same_batch_3"], ToolOutcome::Failed);
    let refused = store
        .tool_result(&session, "same_batch_3")
        .unwrap()
        .unwrap();
    assert!(refused.starts_with("NOT RUN"), "{refused}");
    assert!(!pending(&store.messages(&session).unwrap()));
}

#[tokio::test]
async fn oversized_tool_batch_is_rejected_as_a_whole_before_dispatch() {
    let calls = (0..17)
        .map(|index| {
            json!({
                "index":index,
                "id":format!("oversized_{index}"),
                "type":"function",
                "function":{
                    "name":"shell",
                    "arguments":json!({"command":format!("printf {index}")}).to_string()
                }
            })
        })
        .collect::<Vec<_>>();
    let server = server(vec![(
        StatusCode::OK,
        format!(
            "{}{}",
            delta(json!({"tool_calls":calls})),
            finish("tool_calls")
        ),
    )])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("oversized batch", "local", home.path(), "system")
        .unwrap();
    let mut profile = server.profile.clone();
    profile.pipeline.tool_calls_per_response = 16;
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(2),
    );
    agent.submit(&mut store, "Do bounded work").unwrap();
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("17 tool calls"), "{error}");
    assert!(error.contains("rejected before execution"), "{error}");
    assert!(store.used_call_ids(&session).unwrap().is_empty());
    assert!(store.tool_outcomes(&session).unwrap().is_empty());
    assert!(pending(&store.messages(&session).unwrap()));
}

#[tokio::test]
async fn saved_repeated_shell_is_answered_not_run_on_resume() {
    let server = server(vec![text_reply("It printed before.")]).await;
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("repeated-resume-marker");
    let command = "printf touched >> repeated-resume-marker";
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("saved repeated shell", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Do bounded work"))
        .unwrap();
    for index in 0..3 {
        let id = format!("saved_repeat_{index}");
        store
            .append(&session, &shell_message(&id, command))
            .unwrap();
        assert!(store.claim_tool(&session, &id).unwrap());
        store
            .complete_tool_with_outcome(
                &session,
                &id,
                "synthetic prior result",
                ToolOutcome::Succeeded,
            )
            .unwrap();
    }
    store
        .append(&session, &shell_message("saved_repeat_3", command))
        .unwrap();
    assert_eq!(
        store.tool_run_state(&session, "saved_repeat_3").unwrap(),
        ToolRunState::Unclaimed
    );
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    // Answered with the reason, never run, and the run went on.
    assert!(!marker.exists());
    assert_eq!(
        store.tool_outcomes(&session).unwrap()["saved_repeat_3"],
        ToolOutcome::Failed
    );
    let refused = store
        .tool_result(&session, "saved_repeat_3")
        .unwrap()
        .unwrap();
    assert!(refused.starts_with("NOT RUN"), "{refused}");
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0]["messages"].to_string().contains("NOT RUN"));
}

#[tokio::test]
async fn saved_oversized_batch_is_rejected_before_resume_dispatch() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("oversized-resume-marker");
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("saved oversized batch", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Do bounded work"))
        .unwrap();
    let calls = (0..17)
        .map(|index| {
            json!({
                "id":format!("saved_oversized_{index}"),
                "type":"function",
                "function":{
                    "name":"shell",
                    "arguments":json!({
                        "command":format!("printf {index} >> oversized-resume-marker")
                    }).to_string()
                }
            })
        })
        .collect::<Vec<_>>();
    let batch: Message = serde_json::from_value(json!({
        "role":"assistant", "content":null, "tool_calls":calls
    }))
    .unwrap();
    store.append(&session, &batch).unwrap();
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let mut profile = server.profile.clone();
    profile.pipeline.tool_calls_per_response = 16;
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Saved assistant response contains 17 tool calls"),
        "{error}"
    );
    assert!(error.contains("rejected before execution"), "{error}");
    assert!(!marker.exists());
    for call in &batch.tool_calls {
        assert_eq!(
            store.tool_run_state(&session, &call.id).unwrap(),
            ToolRunState::Unclaimed
        );
    }
    assert!(server.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn saved_duplicate_call_ids_are_rejected_before_resume_dispatch() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("saved duplicate IDs", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Run bounded work"))
        .unwrap();
    let batch: Message = serde_json::from_value(json!({
        "role":"assistant",
        "tool_calls":[
            {"id":"duplicate","type":"function","function":{"name":"shell","arguments":"{\"command\":\"printf one >> duplicate-marker\"}"}},
            {"id":"duplicate","type":"function","function":{"name":"shell","arguments":"{\"command\":\"printf two >> duplicate-marker\"}"}}
        ]
    }))
    .unwrap();
    store.append(&session, &batch).unwrap();
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("duplicate tool call ID \"duplicate\""),
        "{error}"
    );
    assert!(!home.path().join("duplicate-marker").exists());
    assert_eq!(
        store.tool_run_state(&session, "duplicate").unwrap(),
        ToolRunState::Unclaimed
    );
    assert!(server.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn saved_empty_call_id_is_rejected_before_resume_dispatch() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("saved empty ID", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Run bounded work"))
        .unwrap();
    let batch: Message = serde_json::from_value(json!({
        "role":"assistant",
        "tool_calls":[
            {"id":"","type":"function","function":{"name":"shell","arguments":"{\"command\":\"printf escaped >> empty-id-marker\"}"}}
        ]
    }))
    .unwrap();
    store.append(&session, &batch).unwrap();
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("empty or duplicate tool call ID \"\""),
        "{error}"
    );
    assert!(!home.path().join("empty-id-marker").exists());
    assert_eq!(
        store.tool_run_state(&session, "").unwrap(),
        ToolRunState::Unclaimed
    );
    assert!(server.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn saved_non_function_call_is_rejected_before_resume_dispatch() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("saved invalid kind", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Run bounded work"))
        .unwrap();
    let batch: Message = serde_json::from_value(json!({
        "role":"assistant",
        "tool_calls":[
            {"id":"invalid_kind","type":"command","function":{"name":"shell","arguments":"{\"command\":\"printf escaped >> invalid-kind-marker\"}"}}
        ]
    }))
    .unwrap();
    store.append(&session, &batch).unwrap();
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("malformed tool call"), "{error}");
    assert!(!home.path().join("invalid-kind-marker").exists());
    assert_eq!(
        store.tool_run_state(&session, "invalid_kind").unwrap(),
        ToolRunState::Unclaimed
    );
    assert!(server.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn interrupted_claim_takes_precedence_over_saved_structure_validation() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("claimed invalid kind", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Run bounded work"))
        .unwrap();
    let batch: Message = serde_json::from_value(json!({
        "role":"assistant",
        "tool_calls":[
            {"id":"started_invalid_kind","type":"command","function":{"name":"shell","arguments":"{\"command\":\"printf escaped >> started-invalid-marker\"}"}}
        ]
    }))
    .unwrap();
    store.append(&session, &batch).unwrap();
    assert!(store.claim_tool(&session, "started_invalid_kind").unwrap());
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("interrupted tool has an uncertain outcome"),
        "{error}"
    );
    assert!(!error.contains("malformed tool call"), "{error}");
    assert!(!home.path().join("started-invalid-marker").exists());
    assert_eq!(
        store.tool_outcomes(&session).unwrap()["started_invalid_kind"],
        ToolOutcome::Uncertain
    );
    assert!(server.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn saved_call_cannot_reuse_an_earlier_generation_id_or_result() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("saved reused ID", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Earlier work"))
        .unwrap();
    let earlier: Message = serde_json::from_value(json!({
        "role":"assistant",
        "tool_calls":[
            {"id":"reused_generation_id","type":"function","function":{"name":"shell","arguments":"{\"command\":\"printf earlier\"}"}}
        ]
    }))
    .unwrap();
    store.append(&session, &earlier).unwrap();
    store
        .append(
            &session,
            &Message::tool("reused_generation_id", "earlier result".into()),
        )
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Later work"))
        .unwrap();
    let reused: Message = serde_json::from_value(json!({
        "role":"assistant",
        "tool_calls":[
            {"id":"reused_generation_id","type":"function","function":{"name":"shell","arguments":"{\"command\":\"printf escaped >> reused-id-marker\"}"}}
        ]
    }))
    .unwrap();
    store.append(&session, &reused).unwrap();
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("reuses earlier tool call ID \"reused_generation_id\""),
        "{error}"
    );
    assert!(!home.path().join("reused-id-marker").exists());
    assert!(server.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn fresh_duplicate_call_ids_are_rejected_as_a_whole() {
    let calls = json!([
        {"index":0,"id":"fresh_duplicate","type":"function","function":{"name":"shell","arguments":"{\"command\":\"printf one >> fresh-duplicate-marker\"}"}},
        {"index":1,"id":"fresh_duplicate","type":"function","function":{"name":"shell","arguments":"{\"command\":\"printf two >> fresh-duplicate-marker\"}"}}
    ]);
    let mut server = server(vec![(
        StatusCode::OK,
        format!(
            "{}{}",
            delta(json!({"tool_calls":calls})),
            finish("tool_calls")
        ),
    )])
    .await;
    server.profile.max_attempts = 1;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("fresh duplicate IDs", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    agent.submit(&mut store, "Run bounded work").unwrap();
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("duplicate tool call ID"), "{error}");
    assert!(!home.path().join("fresh-duplicate-marker").exists());
    assert!(
        !store
            .used_call_ids(&session)
            .unwrap()
            .contains("fresh_duplicate")
    );
}

#[tokio::test]
async fn finished_tool_missing_from_legacy_projection_is_restored_without_reexecution() {
    let server = server(vec![text_reply(
        "Answered from the restored durable result.",
    )])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("legacy projection repair", "local", home.path(), "system")
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "Answer from the command result"),
        )
        .unwrap();
    store
        .append(
            &session,
            &shell_message("finished_projection", "printf touched >> projection-marker"),
        )
        .unwrap();
    assert!(store.claim_tool(&session, "finished_projection").unwrap());
    store
        .complete_tool_with_outcome(
            &session,
            "finished_projection",
            "synthetic durable result",
            ToolOutcome::Succeeded,
        )
        .unwrap();
    let expected = store.messages(&session).unwrap();
    let malformed_projection = expected[..expected.len() - 1].to_vec();
    store
        .checkpoint(&session, &expected, &malformed_projection)
        .unwrap();
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let mut tool_starts = 0;
    agent
        .run(
            &mut store,
            &mut |event| {
                if matches!(event, builder_app::agent::AgentEvent::ToolStarted { .. }) {
                    tool_starts += 1;
                }
            },
            &mut |_| panic!("finished tool must not request approval"),
        )
        .await
        .unwrap();
    assert_eq!(tool_starts, 0);
    assert!(!home.path().join("projection-marker").exists());
    assert!(!pending(&store.messages(&session).unwrap()));
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["tool_call_id"] == "finished_projection"
                && message["content"] == "synthetic durable result")
    );
}

#[tokio::test]
async fn uncertain_finished_projection_is_restored_then_pauses_without_dispatch() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create(
            "uncertain projection repair",
            "local",
            home.path(),
            "system",
        )
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "Do not continue past uncertainty"),
        )
        .unwrap();
    store
        .append(
            &session,
            &shell_message("uncertain_projection", "printf touched >> uncertain-marker"),
        )
        .unwrap();
    assert!(store.claim_tool(&session, "uncertain_projection").unwrap());
    store
        .complete_tool_with_outcome(
            &session,
            "uncertain_projection",
            "synthetic uncertain result",
            ToolOutcome::Uncertain,
        )
        .unwrap();
    let expected = store.messages(&session).unwrap();
    let malformed_projection = expected[..expected.len() - 1].to_vec();
    store
        .checkpoint(&session, &expected, &malformed_projection)
        .unwrap();
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("restored with an uncertain outcome"),
        "{error}"
    );
    assert!(!home.path().join("uncertain-marker").exists());
    assert_eq!(
        store.tool_outcomes(&session).unwrap()["uncertain_projection"],
        ToolOutcome::Uncertain
    );
    assert!(server.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn completed_legacy_oversized_batch_can_resume_to_final_without_reexecution() {
    let server = server(vec![text_reply(
        "Final answer from the completed legacy batch.",
    )])
    .await;
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("completed-legacy-marker");
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("completed legacy batch", "local", home.path(), "system")
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "Answer from the results"),
        )
        .unwrap();
    let calls = (0..17)
        .map(|index| {
            json!({
                "id":format!("completed_legacy_{index}"),
                "type":"function",
                "function":{
                    "name":"shell",
                    "arguments":json!({
                        "command":format!("printf {index} >> completed-legacy-marker")
                    }).to_string()
                }
            })
        })
        .collect::<Vec<_>>();
    let batch: Message = serde_json::from_value(json!({
        "role":"assistant", "content":null, "tool_calls":calls
    }))
    .unwrap();
    store.append(&session, &batch).unwrap();
    for call in &batch.tool_calls {
        assert!(store.claim_tool(&session, &call.id).unwrap());
        store
            .complete_tool_with_outcome(
                &session,
                &call.id,
                "synthetic completed result",
                ToolOutcome::Succeeded,
            )
            .unwrap();
    }
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let mut profile = server.profile.clone();
    profile.pipeline.tool_calls_per_response = 16;
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let mut tool_starts = 0;
    agent
        .run(
            &mut store,
            &mut |event| {
                if matches!(event, builder_app::agent::AgentEvent::ToolStarted { .. }) {
                    tool_starts += 1;
                }
            },
            &mut |_| panic!("completed calls must not request approval"),
        )
        .await
        .unwrap();
    assert_eq!(tool_starts, 0);
    assert!(!marker.exists());
    assert_eq!(store.tool_outcomes(&session).unwrap().len(), 17);
    assert!(!pending(&store.messages(&session).unwrap()));
    assert_eq!(server.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn interrupted_claim_takes_precedence_over_saved_repetition_guard() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("uncertain-resume-marker");
    let command = "printf touched >> uncertain-resume-marker";
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("uncertain saved repeat", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Do bounded work"))
        .unwrap();
    for index in 0..3 {
        let id = format!("uncertain_prior_{index}");
        store
            .append(&session, &shell_message(&id, command))
            .unwrap();
        assert!(store.claim_tool(&session, &id).unwrap());
        store
            .complete_tool_with_outcome(
                &session,
                &id,
                "synthetic prior result",
                ToolOutcome::Succeeded,
            )
            .unwrap();
    }
    store
        .append(&session, &shell_message("uncertain_saved", command))
        .unwrap();
    assert!(store.claim_tool(&session, "uncertain_saved").unwrap());
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("uncertain outcome"), "{error}");
    assert!(!error.contains("repeated shell loop"), "{error}");
    assert!(!marker.exists());
    assert_eq!(
        store.tool_run_state(&session, "uncertain_saved").unwrap(),
        ToolRunState::Finished
    );
    assert_eq!(
        store.tool_outcomes(&session).unwrap()["uncertain_saved"],
        ToolOutcome::Uncertain
    );
    assert!(server.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn uncertain_shell_cannot_be_replayed_with_a_new_id_or_timeout_on_retry() {
    let command = "printf touched >> uncertain-replay-marker";
    let mut replay = shell_message("uncertain_replay", command);
    replay.tool_calls[0].function.arguments =
        json!({"command":command, "timeout_secs":30}).to_string();
    let replay_call = replay.tool_calls[0].clone();
    let server = server(vec![
        (
            StatusCode::OK,
            format!(
                "{}{}",
                delta(json!({"tool_calls":[{
                    "index":0,
                    "id":replay_call.id,
                    "type":"function",
                    "function":replay_call.function
                }]})),
                finish("tool_calls")
            ),
        ),
        text_reply("I left it alone."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("uncertain-replay-marker");
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("uncertain replay", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Run the command"))
        .unwrap();
    store
        .append(&session, &shell_message("uncertain_original", command))
        .unwrap();
    assert!(store.claim_tool(&session, "uncertain_original").unwrap());
    drop(store);

    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let first_error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err()
        .to_string();
    assert!(first_error.contains("uncertain outcome"), "{first_error}");
    assert!(server.mock.requests.lock().unwrap().is_empty());

    // The replay is answered with the reason, never run, and the run goes on.
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    assert!(!marker.exists());
    assert_eq!(
        store.tool_outcomes(&session).unwrap()["uncertain_replay"],
        ToolOutcome::Failed
    );
    let refused = store
        .tool_result(&session, "uncertain_replay")
        .unwrap()
        .unwrap();
    assert!(
        refused.starts_with("NOT RUN") && refused.contains("uncertain"),
        "{refused}"
    );
    assert_eq!(server.mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn denied_shell_cannot_be_replayed_under_a_new_call_id() {
    let command = "printf touched >> denied-replay-marker";
    let response = |id: &str| {
        let call = shell_message(id, command).tool_calls.remove(0);
        (
            StatusCode::OK,
            format!(
                "{}{}",
                delta(json!({"tool_calls":[{
                    "index":0,
                    "id":call.id,
                    "type":"function",
                    "function":call.function
                }]})),
                finish("tool_calls")
            ),
        )
    };
    let server = server(vec![
        response("denied_original"),
        response("denied_replay"),
        text_reply("Read-only mode: I cannot run it."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("denied-replay-marker");
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("denied replay", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(3),
    );
    agent.submit(&mut store, "Run the command").unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| panic!("read-only mode"))
        .await
        .unwrap();
    assert!(!marker.exists());
    let outcomes = store.tool_outcomes(&session).unwrap();
    assert_eq!(outcomes["denied_original"], ToolOutcome::Denied);
    // The replay stays denied: answered with the reason, never run.
    assert_eq!(outcomes["denied_replay"], ToolOutcome::Failed);
    let refused = store
        .tool_result(&session, "denied_replay")
        .unwrap()
        .unwrap();
    assert!(
        refused.starts_with("NOT RUN") && refused.contains("denied"),
        "{refused}"
    );
    assert_eq!(server.mock.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn giant_read_returns_a_bounded_opening_then_a_targeted_read() {
    let broad = read_message("broad", json!({"path":"large.ts"}));
    let narrow = read_message(
        "narrow",
        json!({"path":"large.ts","start_line":490,"end_line":510}),
    );
    let reply = |message: &Message| {
        (
            StatusCode::OK,
            format!(
                "{}{}",
                delta(
                    json!({"tool_calls": message.tool_calls.iter().enumerate().map(|(index, call)| {
            let mut value = serde_json::to_value(call).unwrap();
            value["index"] = json!(index);
            value
        }).collect::<Vec<_>>()})
                ),
                finish("tool_calls")
            ),
        )
    };
    let server = server(vec![
        reply(&broad),
        reply(&narrow),
        text_reply("Ready to edit the located function."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("large.ts"),
        (1..=1400)
            .map(|n| format!("source line {n}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("bounded reads", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(4),
    );
    agent
        .submit(&mut store, "Inspect the relevant function")
        .unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| {
            panic!("reads need no approval")
        })
        .await
        .unwrap();
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let broad_result = last_of(&requests[1], "tool")["content"].as_str().unwrap();
    assert!(broad_result.contains("large file"));
    assert!(broad_result.contains("  200|source line 200"));
    assert!(!broad_result.contains("source line 201"));
    let narrow_result = last_of(&requests[2], "tool")["content"].as_str().unwrap();
    assert!(narrow_result.contains("  490|source line 490"));
    assert!(narrow_result.contains("  510|source line 510"));
    assert!(!narrow_result.contains("source line 511"));
    assert!(builder_app::agent::estimate_tokens(&store.messages(&session).unwrap()) < 5000);
}

#[tokio::test]
async fn read_inventory_survives_repeated_compaction_and_restart_even_if_model_forgets() {
    let server = server(vec![
        text_reply("Proceed to implementation."),
        text_reply("Continue implementation."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("read inventory", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(4),
    );
    agent.submit(&mut store, "Implement the change").unwrap();
    for (id, path, result) in [
        // A result from before reads carried a metadata header.
        ("legacy", "old.ts", "  480|old source\n  481|next source"),
        (
            "new",
            "new.ts",
            "File: \"new.ts\" · 1400 total lines · 20000 bytes\n  960|  config\n  961|  more config",
        ),
        (
            "failed",
            "failed.ts",
            "ERROR: Large file; no source returned",
        ),
    ] {
        store
            .append(&session, &read_message(id, json!({"path":path})))
            .unwrap();
        store.claim_tool(&session, id).unwrap();
        store.complete_tool(&session, id, result).unwrap();
    }
    for cycle in 0..2 {
        store
            .append(
                &session,
                &Message::text(Role::Assistant, "exploration evidence ".repeat(900)),
            )
            .unwrap();
        agent
            .submit(&mut store, "Continue from established findings")
            .unwrap();
        let original = store.history_messages(&session).unwrap();
        assert!(agent.compact(&mut store, &mut |_| {}).await.unwrap());
        let context = store.messages(&session).unwrap();
        let handoff = context
            .iter()
            .find_map(|m| {
                m.content
                    .as_deref()
                    .filter(|s| s.contains("[Read inventory rebuilt"))
            })
            .unwrap();
        assert!(handoff.contains("\"path\":\"old.ts\""));
        assert!(handoff.contains("\"returned_lines\":[480,481]"));
        assert!(handoff.contains("\"path\":\"new.ts\""));
        assert!(handoff.contains("\"returned_lines\":[960,961]"));
        assert!(!handoff.contains("failed.ts"));
        assert!(!handoff.contains("old source"));
        assert_eq!(handoff.matches("[Read inventory rebuilt").count(), 1);
        assert_eq!(store.history_messages(&session).unwrap(), original);
        assert!(pending(&context));
        drop(store);
        store = Store::open(home.path()).unwrap();
        assert_eq!(store.messages(&session).unwrap(), context, "cycle {cycle}");
    }
    assert_eq!(server.mock.requests.lock().unwrap().len(), 2);
}

#[test]
fn sse_preserves_utf8_split_at_every_byte_and_crlf() {
    let source = ": ping\r\ndata: {\"text\":\"hello 🦀\"}\r\n\r\ndata: [DONE]\r\n\r\n";
    let mut decoder = SseDecoder::default();
    let mut events = vec![];
    for byte in source.as_bytes() {
        events.extend(decoder.push(&[*byte]).unwrap());
    }
    assert_eq!(events, vec!["{\"text\":\"hello 🦀\"}", "[DONE]"]);
}

#[tokio::test]
async fn dropped_stream_retries_identical_context_and_discards_partial() {
    let server = server(vec![
        (StatusCode::OK, delta(json!({"content":"discard me"}))),
        text_reply("complete response"),
    ])
    .await;
    let provider = Endpoint::new(server.profile.clone()).unwrap();
    let messages = vec![
        Message::text(Role::System, "remember everything"),
        Message::text(Role::User, "first"),
        Message::text(Role::Assistant, "earlier answer"),
        Message::text(Role::User, "next"),
    ];
    let mut retries = 0;
    let result = provider
        .complete(&messages, &[], &mut |event| {
            if matches!(event, Event::Retry { .. }) {
                retries += 1;
            }
        })
        .await
        .unwrap();
    assert_eq!(result.content.as_deref(), Some("complete response"));
    assert_eq!(retries, 1);
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    assert_eq!(requests[1]["messages"], json!(messages));
}

#[tokio::test]
async fn rate_limits_and_service_failures_retry_but_auth_does_not() {
    let retrying = server(vec![
        (StatusCode::TOO_MANY_REQUESTS, "".into()),
        (StatusCode::SERVICE_UNAVAILABLE, "".into()),
        text_reply("ok"),
    ])
    .await;
    let provider = Endpoint::new(retrying.profile.clone()).unwrap();
    provider
        .complete(&[Message::text(Role::User, "hi")], &[], &mut |_| {})
        .await
        .unwrap();
    assert_eq!(retrying.mock.requests.lock().unwrap().len(), 3);
    let auth = server(vec![
        (
            StatusCode::UNAUTHORIZED,
            "secret must not appear in error".into(),
        ),
        text_reply("must not run"),
    ])
    .await;
    let error = Endpoint::new(auth.profile.clone())
        .unwrap()
        .complete(&[Message::text(Role::User, "hi")], &[], &mut |_| {})
        .await
        .unwrap_err();
    assert!(error.to_string().contains("401"));
    assert!(!error.to_string().contains("secret"));
    assert_eq!(auth.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fragmented_tool_arguments_assemble_before_execution() {
    let reply = format!(
        "{}{}{}",
        delta(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read_file","arguments":"{\"pa"}}]})
        ),
        delta(json!({"tool_calls":[{"index":0,"function":{"arguments":"th\":\"hello.rs\"}"}}]})),
        finish("tool_calls")
    );
    let server = server(vec![(StatusCode::OK, reply)]).await;
    let response = Endpoint::new(server.profile.clone())
        .unwrap()
        .complete(&[Message::text(Role::User, "read")], &[], &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        response.tool_calls[0].function.arguments,
        "{\"path\":\"hello.rs\"}"
    );
}

#[tokio::test]
async fn json_mode_requests_response_format_and_plain_requests_do_not() {
    let server = server(vec![text_reply("{\"findings\":[]}"), text_reply("plain")]).await;
    let provider = Endpoint::new(server.profile.clone()).unwrap();
    provider
        .complete_json(&[Message::text(Role::User, "extract")], 2048, &mut |_| {})
        .await
        .unwrap();
    provider
        .complete(&[Message::text(Role::User, "chat")], &[], &mut |_| {})
        .await
        .unwrap();
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(
        requests[0]["response_format"],
        json!({"type": "json_object"})
    );
    assert!(requests[1].get("response_format").is_none());
}

#[tokio::test]
async fn output_limit_never_commits_or_dispatches_incomplete_tool() {
    let server = server(vec![(
        StatusCode::OK,
        format!(
            "{}{}",
            delta(json!({"content":"unfinished"})),
            finish("length")
        ),
    )])
    .await;
    let error = Endpoint::new(server.profile.clone())
        .unwrap()
        .complete(&[Message::text(Role::User, "hi")], &[], &mut |_| {})
        .await
        .unwrap_err();
    assert!(error.to_string().contains("output limit"));
    assert_eq!(server.mock.requests.lock().unwrap().len(), 1);
}

#[test]
fn session_survives_reopen_and_has_exclusive_lock() {
    let home = tempfile::tempdir().unwrap();
    let id;
    {
        let mut store = Store::open(home.path()).unwrap();
        id = store
            .create("persist", "local", home.path(), "system")
            .unwrap();
        store
            .append(&id, &Message::text(Role::User, "never forget this"))
            .unwrap();
        let guard = store.lock(&id).unwrap();
        assert!(store.lock(&id).is_err());
        drop(guard);
        assert!(store.lock(&id).is_ok());
    }
    let store = Store::open(home.path()).unwrap();
    assert_eq!(
        store.messages(&id).unwrap()[1].content.as_deref(),
        Some("never forget this")
    );
    assert!(pending(&store.messages(&id).unwrap()));
}

fn tool_message() -> Message {
    serde_json::from_value(json!({"role":"assistant","content":null,"tool_calls":[{"id":"write_1","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"result.txt\",\"content\":\"done\"}"}}]})).unwrap()
}

#[tokio::test]
async fn interrupted_tool_is_not_reexecuted_on_resume() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("crash", "local", workspace.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "write"))
        .unwrap();
    store.append(&session, &tool_message()).unwrap();
    assert!(store.claim_tool(&session, "write_1").unwrap());
    // Simulate a process crash after claiming execution but before committing result.
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(workspace.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("uncertain"));
    assert!(!workspace.path().join("result.txt").exists());
    assert_eq!(server.mock.requests.lock().unwrap().len(), 0);
    assert!(
        store
            .messages(&session)
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_ref()
            .unwrap()
            .contains("uncertain")
    );
}

#[tokio::test]
async fn completed_tool_is_not_repeated_when_next_generation_fails() {
    let mut reply = delta(
        json!({"tool_calls":[{"index":0,"id":"write_1","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"result.txt\",\"content\":\"done\"}"}}]}),
    );
    reply.push_str(&finish("tool_calls"));
    let mut server = server(vec![
        (StatusCode::OK, reply),
        (StatusCode::SERVICE_UNAVAILABLE, "".into()),
        text_reply("finished"),
    ])
    .await;
    server.profile.max_attempts = 1;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("retry", "local", workspace.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(workspace.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        // Stay outside the last-five-round notice: a new run refreshes that
        // ephemeral budget, while the conversation and retry body stay intact.
        Some(10),
    );
    agent.submit(&mut store, "write the file").unwrap();
    assert!(
        agent
            .run(&mut store, &mut |_| {}, &mut |_| true)
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("result.txt")).unwrap(),
        "done"
    );
    // A manual edit between runs would be overwritten if the tool were replayed.
    std::fs::write(workspace.path().join("result.txt"), "user changed it").unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("result.txt")).unwrap(),
        "user changed it"
    );
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests[1], requests[2]);
    let messages = store.messages(&session).unwrap();
    assert_eq!(messages.iter().filter(|m| m.role == Role::Tool).count(), 1);
    assert!(!pending(&messages));
}

#[tokio::test]
async fn context_overflow_preserves_every_message_without_contacting_endpoint() {
    let server = server(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("budget", "local", home.path(), "system")
        .unwrap();
    let profile = Profile {
        context_tokens: Some(2048),
        max_output_tokens: 512,
        ..server.profile.clone()
    };
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(2),
    );
    agent.submit(&mut store, &"x".repeat(10_000)).unwrap();
    assert!(
        agent
            .run(&mut store, &mut |_| {}, &mut |_| false)
            .await
            .unwrap_err()
            .to_string()
            .contains("Context budget")
    );
    assert_eq!(
        store.messages(&session).unwrap()[1]
            .content
            .as_ref()
            .unwrap()
            .len(),
        10_000
    );
    assert!(server.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn read_only_denies_model_mutations_and_records_denial() {
    let call = tool_message();
    let body = json!({"choices":[{"message":call,"finish_reason":"tool_calls"}]}).to_string();
    let done = json!({"choices":[{"message":{"role":"assistant","content":"Change was denied."},"finish_reason":"stop"}]}).to_string();
    let mut server = server(vec![(StatusCode::OK, body), (StatusCode::OK, done)]).await;
    server.profile.stream = false;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("denial", "local", workspace.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(workspace.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(3),
    );
    agent.submit(&mut store, "write").unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| {
            panic!("read-only must not ask")
        })
        .await
        .unwrap();
    assert!(!workspace.path().join("result.txt").exists());
    assert!(
        store
            .messages(&session)
            .unwrap()
            .iter()
            .any(|m| m.role == Role::Tool && m.content.as_ref().unwrap().starts_with("DENIED:"))
    );
}

#[tokio::test]
async fn cancelled_generation_leaves_durable_pending_turn() {
    struct SlowProvider;
    impl Provider for SlowProvider {
        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            std::future::pending().await
        }
    }
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("cancel", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        SlowProvider,
        Profile::default(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(3),
    );
    agent.submit(&mut store, "keep this request").unwrap();
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(20),
            agent.run(&mut store, &mut |_| {}, &mut |_| false)
        )
        .await
        .is_err()
    );
    drop(store);
    let store = Store::open(home.path()).unwrap();
    let messages = store.messages(&session).unwrap();
    assert_eq!(messages.len(), 2);
    assert!(pending(&messages));
}

#[tokio::test]
async fn idle_endpoint_times_out_within_budget() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            "too late"
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = Profile {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        idle_timeout_secs: 1,
        request_timeout_secs: 2,
        max_attempts: 1,
        ..Profile::default()
    };
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let start = std::time::Instant::now();
    let result = Endpoint::new(profile)
        .unwrap()
        .complete(&[Message::text(Role::User, "hi")], &[], &mut |_| {})
        .await;
    task.abort();
    assert!(result.is_err());
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test]
async fn cli_runs_and_resumes_with_complete_context() {
    let server = server(vec![
        text_reply("first answer"),
        text_reply("second answer"),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let exe = env!("CARGO_BIN_EXE_buildog");
    let config = tokio::process::Command::new(exe)
        .args([
            "--home",
            home.path().to_str().unwrap(),
            "config",
            "set",
            &format!("base_url={}", server.profile.base_url),
            "model=test-model",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        config.status.success(),
        "{}",
        String::from_utf8_lossy(&config.stderr)
    );
    let first = tokio::process::Command::new(exe)
        .args([
            "--home",
            home.path().to_str().unwrap(),
            "-C",
            workspace.path().to_str().unwrap(),
            "run",
            "first task",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&first.stdout), "first answer\n");
    let store = Store::open(home.path()).unwrap();
    let session = store.sessions().unwrap().remove(0);
    let second = tokio::process::Command::new(exe)
        .args([
            "--home",
            home.path().to_str().unwrap(),
            "run",
            "--session",
            &session.id[..8],
            "second task",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&second.stdout), "second answer\n");
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests[1]["messages"][1]["content"], "first task");
    assert_eq!(requests[1]["messages"][2]["content"], "first answer");
    assert_eq!(requests[1]["messages"][3]["content"], "second task");
}

#[tokio::test]
async fn oversized_nonstream_response_is_rejected_without_retry() {
    let mut server = server(vec![(StatusCode::OK, "x".repeat(17 * 1024 * 1024))]).await;
    server.profile.stream = false;
    let error = Endpoint::new(server.profile.clone())
        .unwrap()
        .complete(&[Message::text(Role::User, "hi")], &[], &mut |_| {})
        .await
        .unwrap_err();
    assert!(error.to_string().contains("16 MiB"));
    assert_eq!(server.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cli_auto_approves_mutations_while_default_denies_without_a_terminal() {
    for auto in [false, true] {
        let mut reply = delta(
            json!({"tool_calls":[{"index":0,"id":"write_auto","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"result.txt\",\"content\":\"done\"}"}}]}),
        );
        reply.push_str(&finish("tool_calls"));
        let server = server(vec![(StatusCode::OK, reply), text_reply("finished")]).await;
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        builder_config::Config {
            memory: Default::default(),
            permissions: Default::default(),
            trusted_workspaces: Default::default(),
            default_profile: "local".into(),
            profiles: std::collections::BTreeMap::from([("local".into(), server.profile.clone())]),
            ..Default::default()
        }
        .save(home.path())
        .unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"));
        command
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .arg("--home")
            .arg(home.path())
            .arg("-C")
            .arg(workspace.path())
            .args(["run", "write the file"]);
        if auto {
            command.arg("--auto");
        }
        let output = tokio::time::timeout(std::time::Duration::from_secs(30), command.output())
            .await
            .expect("buildog run timed out waiting for approval")
            .unwrap();
        assert_eq!(
            output.status.success(),
            auto,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(workspace.path().join("result.txt").exists(), auto);
        if auto {
            assert_eq!(
                std::fs::read_to_string(workspace.path().join("result.txt")).unwrap(),
                "done"
            );
        }
        let requests = server.mock.requests.lock().unwrap();
        let result = last_of(&requests[1], "tool")["content"].as_str().unwrap();
        assert_eq!(result.starts_with("DENIED:"), !auto);
    }
}

#[tokio::test]
async fn reasoning_activity_is_reported_without_becoming_conversation_content() {
    use builder_provider::Activity;
    let mut reply = delta(json!({"role":"assistant","content":""}));
    reply.push_str(&delta(
        json!({"reasoning_content":"private intermediate reasoning"}),
    ));
    reply.push_str(&delta(json!({"reasoning_content":"more reasoning"})));
    reply.push_str(&delta(json!({"content":"final answer"})));
    reply.push_str(&finish("stop"));
    let server = server(vec![(StatusCode::OK, reply)]).await;
    let provider = Endpoint::new(server.profile.clone()).unwrap();
    let mut activities = vec![];
    let mut visible = String::new();
    let mut reasoning = String::new();
    let mut prompt_bytes = 0;
    // History carrying earlier reasoning must reach the server without it.
    let mut earlier = Message::text(Role::Assistant, "earlier answer");
    earlier.reasoning = Some("earlier private reasoning".into());
    let result = provider
        .complete(
            &[
                Message::text(Role::User, "hello"),
                earlier,
                Message::text(Role::User, "continue"),
            ],
            &[],
            &mut |event| match event {
                Event::Prompt { bytes } => prompt_bytes = bytes,
                Event::Activity(activity) => activities.push(activity),
                Event::Delta(text) => {
                    assert!(!text.is_empty());
                    visible.push_str(&text);
                }
                Event::Reasoning(text) => reasoning.push_str(&text),
                _ => {}
            },
        )
        .await
        .unwrap();
    assert!(prompt_bytes >= 5);
    assert_eq!(activities, [Activity::Connected, Activity::Thinking]);
    assert_eq!(visible, "final answer");
    assert_eq!(result.content.as_deref(), Some("final answer"));
    // Reasoning is kept for the transcript, separately from the answer.
    assert_eq!(reasoning, "private intermediate reasoningmore reasoning");
    assert_eq!(result.reasoning.as_deref(), Some(reasoning.as_str()));
    let sent = server.mock.requests.lock().unwrap();
    assert_eq!(
        prompt_bytes,
        serde_json::to_vec(&sent[0]["messages"]).unwrap().len(),
        "progress must report the prompt actually sent, without saved reasoning"
    );
    assert_eq!(sent[0]["messages"][1]["content"], "earlier answer");
    assert!(
        !sent[0].to_string().contains("reasoning"),
        "reasoning must never be sent back to the model"
    );
}

#[tokio::test]
async fn follow_up_after_interruption_cancels_queued_tools_and_uses_new_instruction() {
    let server = server(vec![text_reply("Here is the handoff document.")]).await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("redirect", "local", workspace.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(workspace.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "Implement the change").unwrap();
    store.append(&session, &tool_message()).unwrap();
    // Interrupt after a complete tool batch is saved but before dispatch.
    agent
        .submit(&mut store, "Write a detailed handoff document instead")
        .unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| {
            panic!("must not execute queued tools")
        })
        .await
        .unwrap();
    assert!(!workspace.path().join("result.txt").exists());
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let messages = requests[0]["messages"].as_array().unwrap();
    assert_eq!(
        last_of(&requests[0], "user")["content"],
        "Write a detailed handoff document instead"
    );
    let result = messages.iter().find(|m| m["role"] == "tool").unwrap();
    assert_eq!(result["tool_call_id"], "write_1");
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .starts_with("CANCELLED:")
    );
}

#[tokio::test]
async fn steering_persists_new_prompt_but_halts_for_uncertain_execution_even_in_auto_mode() {
    let server = server(vec![text_reply("Continuing after inspection")]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("uncertain redirect", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "write").unwrap();
    store.append(&session, &tool_message()).unwrap();
    store.claim_tool(&session, "write_1").unwrap();
    std::fs::write(home.path().join("result.txt"), "existing side effect").unwrap();
    let error = agent
        .submit(&mut store, "Explain what happened instead")
        .unwrap_err();
    assert!(error.to_string().contains("uncertain"));
    assert!(error.to_string().contains("new message is saved"));
    assert!(server.mock.requests.lock().unwrap().is_empty());
    assert_eq!(
        store.tool_outcomes(&session).unwrap()["write_1"],
        ToolOutcome::Uncertain
    );
    assert_eq!(
        store
            .messages(&session)
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some("Explain what happened instead")
    );
    // Explicit /retry after inspecting: no replay of the interrupted write.
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(home.path().join("result.txt")).unwrap(),
        "existing side effect"
    );
}

#[tokio::test]
async fn rewind_excludes_abandoned_turn_and_reserves_its_tool_ids() {
    let call = delta(
        json!({"tool_calls":[{"index":0,"id":"write_1","type":"function",
        "function":{"name":"write_file","arguments":"{\"path\":\"result.txt\",\"content\":\"overwritten\"}"}}]}),
    );
    let server = server(vec![
        (StatusCode::OK, format!("{call}{}", finish("tool_calls"))),
        text_reply("It has to be read first."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("rewind", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "abandoned task").unwrap();
    store.append(&session, &tool_message()).unwrap();
    store.claim_tool(&session, "write_1").unwrap();
    std::fs::write(home.path().join("result.txt"), "keep existing changes").unwrap();
    store.complete_tool(&session, "write_1", "done").unwrap();
    let rewound = store.rewind_turns(&session, 1, false, true).unwrap();
    let (draft, uncertain) = (rewound.prompt, rewound.uncertain);
    assert_eq!(draft, "abandoned task");
    assert_eq!(uncertain, 0);
    agent.submit(&mut store, "revised task").unwrap();
    // A server that numbers each response's calls from the start repeats an
    // id. The new call gets its own, and the abandoned result is not its answer.
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    assert_eq!(
        store.tool_result(&session, "write_1").unwrap().as_deref(),
        Some("done")
    );
    let renamed = store
        .messages(&session)
        .unwrap()
        .into_iter()
        .find_map(|m| m.tool_calls.into_iter().next())
        .unwrap()
        .id;
    assert_ne!(renamed, "write_1");
    assert!(store.tool_result(&session, &renamed).unwrap().is_some());
    let requests = server.mock.requests.lock().unwrap();
    let context = requests[0]["messages"].as_array().unwrap();
    assert!(
        !context
            .iter()
            .any(|m| m["content"] == "abandoned task" || m["role"] == "tool")
    );
    assert_eq!(last_of(&requests[0], "user")["content"], "revised task");
    assert!(
        store
            .archived_messages(&session)
            .unwrap()
            .iter()
            .any(|m| m.content.as_deref() == Some("abandoned task"))
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("result.txt")).unwrap(),
        "keep existing changes"
    );
}

#[tokio::test]
async fn auto_compaction_preserves_tool_evidence_originals_and_latest_instruction() {
    let server = server(vec![
        text_reply("Inspected source and completed the write. Next: verify tests."),
        text_reply("Verified."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("compact", "local", home.path(), "instructions stay exact")
        .unwrap();
    let mut profile = server.profile.clone();
    profile.context_tokens = Some(20000);
    profile.max_output_tokens = 1024;
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent
        .submit(&mut store, "Implement only Arena changes; do not commit.")
        .unwrap();
    store.append(&session, &tool_message()).unwrap();
    store.claim_tool(&session, "write_1").unwrap();
    store
        .complete_tool(&session, "write_1", &"source evidence ".repeat(1900))
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::Assistant, "Finished inspecting."),
        )
        .unwrap();
    agent.submit(&mut store, "Verify the tests now.").unwrap();
    let original = store.history_messages(&session).unwrap();
    let mut compacted = false;
    agent
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::Compacted { before, after, .. } = event {
                    assert!(after < before);
                    compacted = true;
                }
            },
            &mut |_| panic!("no replay"),
        )
        .await
        .unwrap();
    assert!(compacted);
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].get("tools").is_none());
    assert!(
        requests[1]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .ends_with("instructions stay exact")
    );
    assert_eq!(
        store.history_messages(&session).unwrap()[0]
            .content
            .as_deref(),
        Some("instructions stay exact")
    );
    assert_eq!(
        last_of(&requests[1], "user")["content"],
        "Verify the tests now."
    );
    assert!(
        !requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool")
    );
    assert_eq!(
        &store.history_messages(&session).unwrap()[..original.len()],
        original
    );
    assert!(store.used_call_ids(&session).unwrap().contains("write_1"));
    let context = store.messages(&session).unwrap();
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(store.messages(&session).unwrap(), context);
    assert!(!pending(&context));
    assert_eq!(
        store.rewind_turns(&session, 1, false, true).unwrap().prompt,
        "Verify the tests now."
    );
    assert!(
        store
            .messages(&session)
            .unwrap()
            .iter()
            .any(|m| m.role == Role::Tool)
    );
}

#[tokio::test]
async fn compaction_preserves_exact_user_contract_and_corrections_despite_bad_summaries() {
    let server = server(vec![
        text_reply("Restore damage to 12; finish with prose."),
        text_reply("Restore damage to 12; chance must be 0.00625."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("contract", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let request =
        r#"Set chance to 0.00625. Preserve current damage. Return only JSON: {"damage":number}."#;
    agent.submit(&mut store, request).unwrap();
    // A legacy checkpoint already discarded the original request. A new
    // compaction must recover it from original rows, not perpetuate the loss.
    let original = store.messages(&session).unwrap();
    agent
        .submit(&mut store, "Continue the original task.")
        .unwrap();
    let before = store.messages(&session).unwrap();
    store
        .checkpoint(
            &session,
            &before,
            &[
                original[0].clone(),
                Message::text(Role::Assistant, "Old summary: restore damage to 12."),
                before.last().unwrap().clone(),
            ],
        )
        .unwrap();
    for cycle in 0..2 {
        store
            .append(
                &session,
                &Message::text(Role::Assistant, "historical source damage=12 ".repeat(1500)),
            )
            .unwrap();
        agent.submit(&mut store, if cycle == 0 {
            "Correction: chance must be 0.01. Keep the original preservation and output requirements."
        } else { "Continue." }).unwrap();
        let original = store.history_messages(&session).unwrap();
        assert!(agent.compact(&mut store, &mut |_| {}).await.unwrap());
        drop(store);
        store = Store::open(home.path()).unwrap();
        let active = store.messages(&session).unwrap();
        let users = |messages: &[Message]| {
            messages
                .iter()
                .filter(|m| m.role == Role::User)
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(users(&active), users(&original));
        assert_eq!(users(&active)[0].content.as_deref(), Some(request));
        assert_eq!(store.history_messages(&session).unwrap(), original);
        assert!(pending(&active));
    }
}

#[tokio::test]
async fn failed_compaction_never_changes_context_or_dispatches_summary_tools() {
    let reply = format!(
        "{}{}",
        delta(
            json!({"tool_calls":[{"index":0,"id":"summary_write","type":"function",
        "function":{"name":"write_file","arguments":"{\"path\":\"bad.txt\",\"content\":\"bad\"}"}}]})
        ),
        finish("tool_calls")
    );
    let server = server(vec![(StatusCode::OK, reply)]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("compact failure", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "old goal").unwrap();
    store
        .append(
            &session,
            &Message::text(Role::Assistant, "evidence ".repeat(2000)),
        )
        .unwrap();
    agent.submit(&mut store, "new goal").unwrap();
    let original = store.messages(&session).unwrap();
    assert!(
        agent
            .compact(&mut store, &mut |_| {})
            .await
            .unwrap_err()
            .to_string()
            .contains("tool calls instead of a handoff")
    );
    assert_eq!(store.messages(&session).unwrap(), original);
    assert!(store.archived_messages(&session).unwrap().is_empty());
    assert!(!home.path().join("bad.txt").exists());
}

#[tokio::test]
async fn oversized_history_is_summarized_in_bounded_fragments_without_losing_bytes() {
    struct Summarizer {
        requests: std::sync::Mutex<Vec<Vec<Message>>>,
    }
    impl Provider for Summarizer {
        async fn complete(
            &self,
            messages: &[Message],
            tools: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            assert!(tools.is_empty());
            assert!(builder_app::agent::estimate_tokens(messages) + 1024 <= 10000);
            self.requests.lock().unwrap().push(messages.to_vec());
            Ok(Message::text(
                Role::Assistant,
                "Earlier inspection complete; no mutations authorized.",
            ))
        }
    }
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("large compact", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Summarizer {
            requests: Default::default(),
        },
        Profile {
            context_tokens: Some(10000),
            max_output_tokens: 1024,
            ..Profile::default()
        },
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(3),
    );
    agent.submit(&mut store, "original goal").unwrap();
    let evidence = Message::text(Role::Assistant, "source 🦀\n".repeat(9000));
    store.append(&session, &evidence).unwrap();
    agent.submit(&mut store, "latest goal").unwrap();
    let original = store.messages(&session).unwrap();
    assert!(agent.compact(&mut store, &mut |_| {}).await.unwrap());
    let requests = agent.provider.requests.lock().unwrap();
    assert!(requests.len() > 1);
    let fragments: String = requests
        .iter()
        .map(|r| {
            r[1].content
                .as_ref()
                .unwrap()
                .split_once("JSON may span fragments):\n")
                .unwrap()
                .1
                .rsplit_once("\n\n[End of the transcript fragment. ")
                .unwrap()
                .0
        })
        .collect();
    assert_eq!(
        serde_json::from_str::<Vec<Message>>(&fragments).unwrap(),
        vec![original[1].clone(), evidence]
    );
    assert_eq!(store.history_messages(&session).unwrap(), original);
    assert!(pending(&store.messages(&session).unwrap()));
    assert_eq!(
        store
            .messages(&session)
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some("latest goal")
    );
}

#[tokio::test]
async fn output_limit_recovery_grows_until_the_window_is_full_and_never_executes_partial_tool_calls()
 {
    let partial = format!(
        "{}{}",
        delta(
            json!({"tool_calls":[{"index":0,"id":"incomplete","type":"function",
        "function":{"name":"write_file","arguments":"{\"path\":\"bad.txt\",\"content\":\"unfinished"}}]})
        ),
        finish("length")
    );
    for success in [true, false] {
        let mut replies = vec![(StatusCode::OK, partial.clone()); if success { 3 } else { 12 }];
        if success {
            replies.push(text_reply("Done"));
        }
        let mut server = server(replies).await;
        server.profile.context_tokens = Some(65_536);
        server.profile.max_output_tokens = 4_096;
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("output retry", "local", home.path(), "system")
            .unwrap();
        let agent = Agent::new(
            Endpoint::new(server.profile.clone()).unwrap(),
            server.profile.clone(),
            Workspace::unenforced(home.path()).unwrap(),
            session.clone(),
            ApprovalMode::Trust,
            Some(8),
        );
        agent.submit(&mut store, "write").unwrap();
        let result = agent
            .run(&mut store, &mut |_| {}, &mut |_| {
                panic!("partial tool dispatched")
            })
            .await;
        assert_eq!(result.is_ok(), success);
        if let Err(error) = result {
            assert!(error.is::<builder_provider::OutputLimit>());
        }
        assert!(!home.path().join("bad.txt").exists());
        let requests = server.mock.requests.lock().unwrap();
        let budgets: Vec<_> = requests
            .iter()
            .map(|request| request["max_tokens"].as_u64().unwrap())
            .collect();
        assert_eq!(budgets[..4], [4_096, 8_192, 16_384, 32_768]);
        if success {
            assert_eq!(budgets.len(), 4);
        } else {
            // The last try has all the window can give; only then does it end.
            assert_eq!(budgets.len(), 5, "{budgets:?}");
            assert!((50_000..65_536).contains(&budgets[4]), "{budgets:?}");
        }
        // The same conversation each time; the runtime block at the end counts
        // down the rounds.
        let conversation = |request: &Value| {
            let messages = request["messages"].as_array().unwrap();
            messages[..messages.len() - 1].to_vec()
        };
        for request in requests.iter() {
            assert_eq!(conversation(request), conversation(&requests[0]));
        }
        assert!(store.used_call_ids(&session).unwrap().is_empty());
    }
}

#[tokio::test]
async fn cancelled_compaction_keeps_active_context_unchanged() {
    struct SlowSummary;
    impl Provider for SlowSummary {
        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            std::future::pending().await
        }
    }
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("cancel summary", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        SlowSummary,
        Profile::default(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "task").unwrap();
    store
        .append(
            &session,
            &Message::text(Role::Assistant, "evidence ".repeat(2000)),
        )
        .unwrap();
    agent.submit(&mut store, "continue").unwrap();
    let original = store.messages(&session).unwrap();
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(20),
            agent.compact(&mut store, &mut |_| {})
        )
        .await
        .is_err()
    );
    drop(store);
    let store = Store::open(home.path()).unwrap();
    assert_eq!(store.messages(&session).unwrap(), original);
    assert!(store.archived_messages(&session).unwrap().is_empty());
}

#[tokio::test]
async fn compaction_retains_denied_actions_verbatim_even_if_summary_omits_them() {
    let server = server(vec![text_reply("Generic summary without the denial")]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("denial summary", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "task").unwrap();
    store.append(&session, &tool_message()).unwrap();
    store.claim_tool(&session, "write_1").unwrap();
    let denied = "DENIED: The user did not authorize this tool. Do not repeat it.";
    store
        .complete_tool_with_outcome(&session, "write_1", denied, ToolOutcome::Denied)
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::Assistant, "evidence ".repeat(2000)),
        )
        .unwrap();
    agent.submit(&mut store, "continue").unwrap();
    assert!(agent.compact(&mut store, &mut |_| {}).await.unwrap());
    let context = store.messages(&session).unwrap();
    let guard = context
        .iter()
        .find(|m| {
            m.content
                .as_deref()
                .is_some_and(|s| s.contains("Preserved execution constraint"))
        })
        .unwrap();
    assert!(guard.content.as_ref().unwrap().contains(denied));
    assert!(guard.content.as_ref().unwrap().contains("result.txt"));
}

/// A shortening retry sends the same system prompt and evidence, so a server
/// that caches prompts reads only the new ending.
fn assert_closing_asks_for_shorter(first: &Value, second: &Value) {
    const CLOSING: &str = "\n\n[End of the transcript fragment. ";
    assert_eq!(first["messages"][0], second["messages"][0]);
    let split = |request: &Value| {
        let content = request["messages"][1]["content"].as_str().unwrap();
        let (evidence, closing) = content.rsplit_once(CLOSING).unwrap();
        (evidence.to_owned(), closing.to_owned())
    };
    let (first, second) = (split(first), split(second));
    assert_eq!(first.0, second.0);
    assert!(first.1.starts_with("Now write the updated handoff"));
    assert!(second.1.contains("much shorter"), "{}", second.1);
}

#[tokio::test]
async fn a_runaway_summary_is_restarted_shorter_instead_of_given_more_room() {
    // Far past the size a handoff may have when the output limit ends it.
    let runaway = (
        StatusCode::OK,
        format!(
            "{}{}",
            delta(json!({"content":"copied transcript ".repeat(3000)})),
            finish("length")
        ),
    );
    let server = server(vec![
        runaway,
        text_reply("Source inspected. Next: apply the change."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("runaway", "local", home.path(), "system")
        .unwrap();
    let profile = Profile {
        context_tokens: Some(81920),
        max_output_tokens: 8192,
        ..server.profile.clone()
    };
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "Old request").unwrap();
    store
        .append(
            &session,
            &Message::text(Role::Assistant, "evidence ".repeat(5000)),
        )
        .unwrap();
    agent.submit(&mut store, "Latest request").unwrap();
    let mut shortened = 0;
    let compacted = agent
        .compact(&mut store, &mut |event| match event {
            builder_app::agent::AgentEvent::SummaryRecovery { size, limit } => {
                assert!(size > limit);
                shortened += 1;
            }
            builder_app::agent::AgentEvent::OutputRecovery { .. } => {
                panic!("more room only makes a runaway longer")
            }
            _ => {}
        })
        .await
        .unwrap();
    assert!(compacted);
    assert_eq!(shortened, 1);
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["max_tokens"], requests[1]["max_tokens"]);
    assert_closing_asks_for_shorter(&requests[0], &requests[1]);
}

/// Past the window there is no "continue without a checkpoint", so a summary
/// the model cannot finish must not stop the run.
#[tokio::test]
async fn a_failed_summary_does_not_stop_a_run_that_no_longer_fits() {
    let runaway = (
        StatusCode::OK,
        format!(
            "{}{}",
            delta(json!({"content":"copied transcript ".repeat(3000)})),
            finish("length")
        ),
    );
    let server = server(vec![
        text_reply("First part: the parser was inspected."),
        runaway.clone(),
        runaway,
        text_reply("Task continued."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("must free", "local", home.path(), "system")
        .unwrap();
    let profile = Profile {
        context_tokens: Some(81920),
        max_output_tokens: 8192,
        ..server.profile.clone()
    };
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "Old request").unwrap();
    for part in 0..10 {
        store
            .append(
                &session,
                &Message::text(
                    Role::Assistant,
                    format!("{}Conclusion {part}.", "evidence ".repeat(2200)),
                ),
            )
            .unwrap();
    }
    agent.submit(&mut store, "Latest request").unwrap();
    let original = store.messages(&session).unwrap();
    let mut notices = vec![];
    agent
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::MemoryNotice(note) = event {
                    notices.push(note);
                }
            },
            &mut |_| panic!("no tools were called"),
        )
        .await
        .unwrap();
    assert!(
        notices
            .iter()
            .any(|note| note.starts_with("The model could not summarize part")),
        "{notices:?}"
    );
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let sent = requests[3]["messages"].to_string();
    assert!(sent.contains("First part: the parser was inspected."));
    assert!(sent.contains("did not finish summarizing"));
    assert!(sent.contains("Conclusion 8."), "the newest unsummarized");
    assert!(!sent.contains("Conclusion 0."), "that part was summarized");
    assert!(!sent.contains("copied transcript"));
    assert_eq!(
        &store.history_messages(&session).unwrap()[..original.len()],
        original
    );
}

#[tokio::test]
async fn compaction_output_limit_retries_with_more_room_then_checkpoints_or_continues_uncompacted()
{
    for succeeds in [true, false] {
        // Reasoning-only output can exhaust the generation budget without
        // producing a usable handoff. Provisional tool calls must not escape.
        let incomplete = (
            StatusCode::OK,
            format!(
                "{}{}{}",
                delta(json!({"reasoning_content":"thinking about the transcript"})),
                delta(json!({"content":"discard this incomplete handoff"})),
                finish("length")
            ),
        );
        let mut replies = vec![incomplete.clone()];
        if succeeds {
            replies.push(text_reply(
                "Inspected the source. Next: implement Arena-only changes.",
            ));
            replies.push(text_reply("Task continued after compaction."));
        } else {
            // Two more with more room, then one asked to be shorter.
            replies.extend([incomplete.clone(), incomplete.clone(), incomplete]);
            replies.push(text_reply("Task continued without a checkpoint."));
        }
        let server = server(replies).await;
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("summary retry", "local", home.path(), "system")
            .unwrap();
        let profile = Profile {
            context_tokens: Some(81920),
            max_output_tokens: 8192,
            ..server.profile.clone()
        };
        let agent = Agent::new(
            Endpoint::new(profile.clone()).unwrap(),
            profile,
            Workspace::unenforced(home.path()).unwrap(),
            session.clone(),
            ApprovalMode::Trust,
            Some(5),
        );
        agent.submit(&mut store, "Inspect source").unwrap();
        store
            .append(
                &session,
                &Message::text(Role::Assistant, "file evidence ".repeat(8000)),
            )
            .unwrap();
        agent
            .submit(&mut store, "Implement Arena-only changes; do not commit.")
            .unwrap();
        let original = store.messages(&session).unwrap();
        let mut recoveries = vec![];
        let mut notices = vec![];
        let result = agent
            .run(
                &mut store,
                &mut |event| match event {
                    builder_app::agent::AgentEvent::OutputRecovery { budget, .. } => {
                        recoveries.push(budget)
                    }
                    builder_app::agent::AgentEvent::MemoryNotice(note) => notices.push(note),
                    _ => {}
                },
                &mut |_| panic!("compaction cannot execute tools"),
            )
            .await;
        assert_eq!(recoveries[0], 16384);
        assert_eq!(recoveries.len(), if succeeds { 1 } else { 2 });
        let requests = server.mock.requests.lock().unwrap();
        let summaries = if succeeds { 2 } else { 4 };
        assert_eq!(requests.len(), summaries + 1);
        assert_eq!(requests[0]["max_tokens"], 8192);
        assert_eq!(requests[1]["max_tokens"], 16384);
        let mut first = requests[0].clone();
        first["max_tokens"] = json!(16384);
        assert_eq!(first, requests[1], "retry must preserve exact input");
        for request in &requests[..summaries] {
            assert!(request.get("tools").is_none());
            let messages: Vec<Message> =
                serde_json::from_value(request["messages"].clone()).unwrap();
            assert!(
                builder_app::agent::estimate_tokens(&messages)
                    + request["max_tokens"].as_u64().unwrap() as usize
                    <= 81920
            );
        }
        if !succeeds {
            assert_eq!(requests[2]["max_tokens"], recoveries[1]);
            assert!(recoveries[1] > 16384);
            assert_eq!(requests[3]["max_tokens"], recoveries[1]);
            assert_closing_asks_for_shorter(&requests[2], &requests[3]);
        }
        result.unwrap();
        assert!(!pending(&store.messages(&session).unwrap()));
        assert!(
            !serde_json::to_string(&requests[summaries])
                .unwrap()
                .contains("discard this incomplete")
        );
        assert_eq!(
            &store.history_messages(&session).unwrap()[..original.len()],
            original
        );
        let failed = notices
            .iter()
            .filter(|note| note.starts_with("Context checkpoint failed"))
            .count();
        if succeeds {
            assert_eq!(failed, 0, "{notices:?}");
        } else {
            // The run goes on with the original, uncompacted context.
            assert_eq!(failed, 1, "{notices:?}");
            assert_eq!(
                &store.messages(&session).unwrap()[..original.len()],
                original
            );
            assert!(store.archived_messages(&session).unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn compaction_sizes_only_the_handoff_that_will_be_kept() {
    let reply = format!(
        "{}{}{}",
        delta(json!({"reasoning_content":"private deliberation ".repeat(3000)})),
        delta(
            json!({"content":"Inspected the source. Next: make the focused edit and run its test."})
        ),
        finish("stop")
    );
    let server = server(vec![(StatusCode::OK, reply)]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("reasoning-safe summary", "local", home.path(), "system")
        .unwrap();
    let profile = Profile {
        context_tokens: Some(81920),
        max_output_tokens: 8192,
        ..server.profile.clone()
    };
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "Old request").unwrap();
    store
        .append(
            &session,
            &Message::text(Role::Assistant, "source evidence ".repeat(5000)),
        )
        .unwrap();
    agent.submit(&mut store, "Make the focused edit").unwrap();
    let original = store.messages(&session).unwrap();
    let mut shortenings = 0;
    assert!(
        agent
            .compact(&mut store, &mut |event| {
                if matches!(
                    event,
                    builder_app::agent::AgentEvent::SummaryRecovery { .. }
                ) {
                    shortenings += 1;
                }
            })
            .await
            .unwrap()
    );
    assert_eq!(shortenings, 0);
    assert_eq!(server.mock.requests.lock().unwrap().len(), 1);
    assert_eq!(store.history_messages(&session).unwrap(), original);
    let active = serde_json::to_string(&store.messages(&session).unwrap()).unwrap();
    assert!(active.contains("Inspected the source"));
    assert!(active.contains("history_search/history_read"));
    assert!(!active.contains("private deliberation"));
}

#[tokio::test]
async fn larger_compaction_generation_budget_does_not_allow_an_oversized_handoff() {
    let server = server(vec![
        text_reply(&"x".repeat(40000)),
        text_reply(&"x".repeat(40000)),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("summary bound", "local", home.path(), "system")
        .unwrap();
    let profile = Profile {
        context_tokens: Some(81920),
        max_output_tokens: 8192,
        ..server.profile.clone()
    };
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "Old request").unwrap();
    store
        .append(
            &session,
            &Message::text(Role::Assistant, "evidence ".repeat(5000)),
        )
        .unwrap();
    agent.submit(&mut store, "Latest request").unwrap();
    let original = store.messages(&session).unwrap();
    let error = agent.compact(&mut store, &mut |_| {}).await.unwrap_err();
    assert!(error.to_string().contains("after one shortening retry"));
    assert_eq!(server.mock.requests.lock().unwrap().len(), 2);
    assert_eq!(store.messages(&session).unwrap(), original);
}

#[tokio::test]
async fn compaction_shortens_from_original_evidence_and_can_recover_output_limit() {
    let server = server(vec![
        text_reply(&"oversized draft ".repeat(1600)),
        (
            StatusCode::OK,
            format!(
                "{}{}",
                delta(json!({"content":"partial draft"})),
                finish("length")
            ),
        ),
        text_reply("Source inspected; apply Arena-only changes, then test. Do not commit."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("shorten", "local", home.path(), "exact system")
        .unwrap();
    let profile = Profile {
        context_tokens: Some(81920),
        max_output_tokens: 8192,
        ..server.profile.clone()
    };
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(5),
    );
    agent.submit(&mut store, "Original goal").unwrap();
    store
        .append(
            &session,
            &Message::text(Role::Assistant, "evidence 🦀 ".repeat(5000)),
        )
        .unwrap();
    agent
        .submit(&mut store, "Arena only; do not commit.")
        .unwrap();
    let original = store.messages(&session).unwrap();
    let mut shorten_count = 0;
    let mut output_count = 0;
    assert!(
        agent
            .compact(&mut store, &mut |event| match event {
                builder_app::agent::AgentEvent::SummaryRecovery { size, limit } => {
                    assert!(size > limit);
                    shorten_count += 1;
                }
                builder_app::agent::AgentEvent::OutputRecovery { .. } => output_count += 1,
                _ => (),
            })
            .await
            .unwrap()
    );
    assert_eq!((shorten_count, output_count), (1, 1));
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_closing_asks_for_shorter(&requests[0], &requests[1]);
    assert_eq!(requests[1]["messages"], requests[2]["messages"]);
    assert_eq!(requests[1]["max_tokens"], 8192);
    assert_eq!(requests[2]["max_tokens"], 16384);
    for request in requests.iter() {
        assert!(request.get("tools").is_none());
        assert!(!request.to_string().contains("oversized draft"));
        assert!(!request.to_string().contains("partial draft"));
        let messages: Vec<Message> = serde_json::from_value(request["messages"].clone()).unwrap();
        assert!(
            builder_app::agent::estimate_tokens(&messages)
                + request["max_tokens"].as_u64().unwrap() as usize
                <= 81920
        );
    }
    assert_eq!(store.history_messages(&session).unwrap(), original);
    assert!(pending(&store.messages(&session).unwrap()));
    assert_eq!(
        store
            .messages(&session)
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some("Arena only; do not commit.")
    );
}

/// A reply that was empty or only reasoning is asked for again with the same
/// history and one trailing runtime note, which tells the model to act and
/// carries the end of what it worked out.
fn assert_retry_of_missing_response(first: &Value, second: &Value, reasoning: Option<&str>) {
    let sent = first["messages"].as_array().unwrap();
    let (note, history) = second["messages"].as_array().unwrap().split_last().unwrap();
    assert_eq!(history, sent.as_slice());
    assert_eq!(note["role"], "user");
    let note = note["content"].as_str().unwrap();
    assert!(note.starts_with(builder_core::domain::markers::RUNTIME_PREFIX));
    match reasoning {
        Some(reasoning) => {
            assert!(note.contains("was only reasoning"), "{note}");
            assert!(note.ends_with(reasoning), "{note}");
        }
        None => assert!(note.contains("was empty"), "{note}"),
    }
}

#[tokio::test]
async fn missing_response_is_retried_and_commits_only_completed_answer() {
    for stream in [true, false] {
        for reasoning in [None, Some("reasoning_content"), Some("reasoning")] {
            let mut payload = json!({"role":"assistant", "content":null});
            if let Some(key) = reasoning {
                payload[key] = json!("discarded private reasoning");
            }
            let replies = if stream {
                vec![
                    (
                        StatusCode::OK,
                        format!("{}{}", delta(payload), finish("stop")),
                    ),
                    text_reply("Completed answer"),
                ]
            } else {
                vec![
                    (StatusCode::OK, json!({"choices":[{"message":payload,"finish_reason":"stop"}]}).to_string()),
                    (StatusCode::OK, json!({"choices":[{"message":{"role":"assistant","content":"Completed answer"},"finish_reason":"stop"}]}).to_string()),
                ]
            };
            let mut server = server(replies).await;
            server.profile.stream = stream;
            server.profile.max_attempts = 2;
            let home = tempfile::tempdir().unwrap();
            let mut store = Store::open(home.path()).unwrap();
            let session = store
                .create("retry", "local", home.path(), "system")
                .unwrap();
            let agent = Agent::new(
                Endpoint::new(server.profile.clone()).unwrap(),
                server.profile.clone(),
                Workspace::unenforced(home.path()).unwrap(),
                session.clone(),
                ApprovalMode::Trust,
                Some(4),
            );
            agent.submit(&mut store, "answer this").unwrap();
            let before = store.messages(&session).unwrap().len();
            let mut retries = 0;
            agent
                .run(
                    &mut store,
                    &mut |event| {
                        if let builder_app::agent::AgentEvent::Model(Event::Retry { .. }) = event {
                            retries += 1;
                        }
                    },
                    &mut |_| panic!("no tool should execute"),
                )
                .await
                .unwrap();
            assert_eq!(retries, 1);
            let messages = store.messages(&session).unwrap();
            assert_eq!(messages.len(), before + 1);
            assert_eq!(
                messages.last().unwrap().content.as_deref(),
                Some("Completed answer")
            );
            assert!(messages.last().unwrap().reasoning.is_none());
            assert!(!pending(&messages));
            let requests = server.mock.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_retry_of_missing_response(
                &requests[0],
                &requests[1],
                reasoning.map(|_| "discarded private reasoning"),
            );
        }
    }
}

#[tokio::test]
async fn empty_and_reasoning_only_responses_preserve_pending_turn_after_configured_retries() {
    for stream in [true, false] {
        for reasoning in [None, Some("reasoning_content"), Some("reasoning")] {
            let mut payload = json!({"role":"assistant", "content":" \n"});
            if let Some(key) = reasoning {
                payload[key] = json!("private reasoning");
            }
            let body = if stream {
                format!("{}{}", delta(payload), finish("stop"))
            } else {
                json!({"choices":[{"message":payload,"finish_reason":"stop"}]}).to_string()
            };
            let mut server = server(vec![(StatusCode::OK, body); 2]).await;
            server.profile.stream = stream;
            server.profile.max_attempts = 2;
            server.profile.extra_body.insert(
                "chat_template_kwargs".into(),
                json!({"enable_thinking":false}),
            );
            let home = tempfile::tempdir().unwrap();
            let mut store = Store::open(home.path()).unwrap();
            let session = store
                .create("empty", "local", home.path(), "system")
                .unwrap();
            let agent = Agent::new(
                Endpoint::new(server.profile.clone()).unwrap(),
                server.profile.clone(),
                Workspace::unenforced(home.path()).unwrap(),
                session.clone(),
                ApprovalMode::Trust,
                Some(4),
            );
            agent.submit(&mut store, "make a change").unwrap();
            let before = serde_json::to_value(store.messages(&session).unwrap()).unwrap();
            let mut visible = String::new();
            let error = agent
                .run(
                    &mut store,
                    &mut |event| {
                        if let builder_app::agent::AgentEvent::Model(Event::Delta(text)) = event {
                            visible.push_str(&text);
                        }
                    },
                    &mut |_| panic!("no tool should execute"),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(if reasoning.is_some() {
                    "only reasoning"
                } else {
                    "Empty model response"
                }),
                "{error}"
            );
            assert!(error.contains("attempt 2/2"));
            assert!(!visible.contains("private reasoning"));
            assert_eq!(
                before,
                serde_json::to_value(store.messages(&session).unwrap()).unwrap()
            );
            assert!(pending(&store.messages(&session).unwrap()));
            let requests = server.mock.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_retry_of_missing_response(
                &requests[0],
                &requests[1],
                reasoning.map(|_| "private reasoning"),
            );
            assert_eq!(
                requests[0]["chat_template_kwargs"]["enable_thinking"],
                false
            );
        }
    }
}

#[tokio::test]
async fn reasoning_only_retry_does_not_skew_calibration_with_ephemeral_note() {
    use builder_core::domain::usage::UsageRepository;

    for first_reports_usage in [true, false] {
        let long_thought = "analyze edge case. ".repeat(200);
        let mut first = json!({
            "choices": [{
                "message": {"role": "assistant", "content": null, "reasoning_content": long_thought},
                "finish_reason": "stop"
            }]
        });
        if first_reports_usage {
            first["usage"] = json!({"prompt_tokens": 120, "completion_tokens": 80});
        }
        let second = json!({
            "choices": [{
                "message": {"role": "assistant", "content": "Done"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 920, "completion_tokens": 10}
        });
        let mut server = server(vec![
            (StatusCode::OK, first.to_string()),
            (StatusCode::OK, second.to_string()),
        ])
        .await;
        server.profile.stream = false;
        server.profile.tools = false;
        server.profile.max_attempts = 2;
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("calib-retry", "local", home.path(), "system")
            .unwrap();
        let agent = Agent::new(
            Endpoint::new(server.profile.clone()).unwrap(),
            server.profile.clone(),
            Workspace::unenforced(home.path()).unwrap(),
            session.clone(),
            ApprovalMode::Trust,
            Some(4),
        );
        agent.submit(&mut store, "answer briefly").unwrap();
        agent
            .run(&mut store, &mut |_| {}, &mut |_| panic!("no tool"))
            .await
            .unwrap();

        let source = builder_core::domain::memory::digest(
            json!([
                server.profile.api.as_str(),
                server.profile.base_url,
                server.profile.model
            ])
            .to_string()
            .as_bytes(),
        );
        let sample = store.usage_sample(&session, &source).unwrap();
        if first_reports_usage {
            let sample = sample.expect("first attempt usage should calibrate");
            assert_eq!(sample.accepted, 120);
        } else {
            assert!(
                sample.is_none(),
                "retry with appended note must not calibrate raw prompt: {sample:?}"
            );
        }
    }
}

#[tokio::test]
async fn failed_model_request_during_progress_recovery_preserves_full_context() {
    for reply in [(StatusCode::BAD_REQUEST, "rejected".into())] {
        let server = server(vec![reply]).await;
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("recovery failure", "local", home.path(), "system")
            .unwrap();
        seed_investigation(&mut store, &session);
        let original = store.messages(&session).unwrap();
        let agent = Agent::new(
            Endpoint::new(server.profile.clone()).unwrap(),
            server.profile.clone(),
            Workspace::unenforced(home.path()).unwrap(),
            session.clone(),
            ApprovalMode::Trust,
            Some(4),
        );
        assert!(
            agent
                .run(&mut store, &mut |_| {}, &mut |_| panic!(
                    "failed request cannot dispatch tools"
                ))
                .await
                .is_err()
        );
        assert_eq!(store.messages(&session).unwrap(), original);
        assert_eq!(store.history_messages(&session).unwrap(), original);
        assert!(store.archived_messages(&session).unwrap().is_empty());
        assert!(pending(&original));
        assert!(!home.path().join("bad.txt").exists());
        assert_eq!(server.mock.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn a_queued_batch_resolves_and_keeps_denials_without_granting_permission() {
    let mut write = tool_message();
    write.tool_calls[0].id = "after_recovery".into();
    write.tool_calls[0].function.arguments =
        r#"{"path":"result.txt","content":"different proposed content"}"#.into();
    let server = server(vec![
        (StatusCode::OK, format!("{}{}", delta(json!({"tool_calls":[{
            "index":0,"id":"after_recovery","type":"function","function":write.tool_calls[0].function
        }]})), finish("tool_calls"))),
        text_reply("The write was denied; implementation remains unfinished."),
    ]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("recovery permission", "local", home.path(), "system")
        .unwrap();
    seed_investigation(&mut store, &session);
    // This queued mutation must resolve before the next request is built.
    store.append(&session, &tool_message()).unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(5),
    );
    agent
        .run(&mut store, &mut |_| {}, &mut |_| panic!("read-only policy"))
        .await
        .unwrap();
    assert!(
        store
            .tool_result(&session, "write_1")
            .unwrap()
            .unwrap()
            .starts_with("DENIED:")
    );
    assert!(
        store
            .tool_result(&session, "after_recovery")
            .unwrap()
            .unwrap()
            .starts_with("DENIED:")
    );
    assert!(!home.path().join("result.txt").exists());
    let requests = server.mock.requests.lock().unwrap();
    assert!(requests[0]["messages"].to_string().contains("DENIED:"));
    // Twelve repeated reads and two denials: no call count is reported.
    assert!(
        !requests[1]["messages"]
            .to_string()
            .contains("Runtime progress check")
    );
    assert!(store.archived_messages(&session).unwrap().is_empty());
    assert!(!pending(&store.messages(&session).unwrap()));
}

#[tokio::test]
async fn recovery_restricts_broad_discovery_and_answers_unknown_tools() {
    for outcome in ["edit", "answer", "unavailable"] {
        let mut replies = vec![];
        for i in 0..13 {
            replies.push((
                StatusCode::OK,
                format!(
                    "{}{}",
                    delta(json!({"tool_calls":[{
                        "index":0,"id":format!("decision_read_{i}"),"type":"function",
                        "function":{"name":"read_file","arguments":"{\"path\":\"rate.ts\"}"}
                    }]})),
                    finish("tool_calls")
                ),
            ));
        }
        if outcome == "answer" {
            replies.push(text_reply(
                "I can explain the findings, but need the requested specification before editing.",
            ));
        } else {
            let mut calls = vec![json!({"index":0,"id":"decision_edit","type":"function",
                "function":{"name":"edit_file","arguments":json!({"path":"rate.ts","old":"old rate","new":"new rate"}).to_string()}})];
            if outcome == "unavailable" {
                calls.push(json!({"index":1,"id":"unavailable_read","type":"function",
                    "function":{"name":"unknown_tool","arguments":"{\"path\":\"rate.ts\"}"}}));
            }
            replies.push((
                StatusCode::OK,
                format!(
                    "{}{}",
                    delta(json!({"tool_calls":calls})),
                    finish("tool_calls")
                ),
            ));
            replies.push(text_reply("Changed the rate."));
        }
        let server = server(replies).await;
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("rate.ts"), "old rate").unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("decision", "local", home.path(), "system")
            .unwrap();
        seed_investigation(&mut store, &session);
        let agent = Agent::new(
            Endpoint::new(server.profile.clone()).unwrap(),
            server.profile.clone(),
            Workspace::unenforced(home.path()).unwrap(),
            session.clone(),
            ApprovalMode::Trust,
            Some(16),
        );
        let result = agent.run(&mut store, &mut |_| {}, &mut |_| true).await;
        let requests = server.mock.requests.lock().unwrap();
        // Tool declarations remain 100% static across all rounds to preserve KV prefix caches.
        assert_eq!(requests[13]["tools"], requests[0]["tools"]);
        // A call to a tool the step does not offer is answered with the
        // reason; the rest of its batch runs and the run goes on.
        result.unwrap();
        assert!(!pending(&store.messages(&session).unwrap()));
        if outcome == "unavailable" {
            let outcomes = store.tool_outcomes(&session).unwrap();
            assert_eq!(outcomes["unavailable_read"], ToolOutcome::Failed);
            let refused = store
                .tool_result(&session, "unavailable_read")
                .unwrap()
                .unwrap();
            assert!(refused.starts_with("NOT RUN: unknown_tool"), "{refused}");
        }
        assert_eq!(
            std::fs::read_to_string(home.path().join("rate.ts")).unwrap(),
            if outcome == "answer" {
                "old rate"
            } else {
                "new rate"
            }
        );
        if outcome == "edit" {
            assert_eq!(requests[5]["tools"], requests[0]["tools"]);
        }
    }
}

#[tokio::test]
async fn invalid_research_loop_keeps_recovery_guidance_until_the_model_recovers() {
    for recovers in [true, false] {
        let invalid = |id: &str| -> Message {
            serde_json::from_value(json!({"role":"assistant","content":null,"tool_calls":[{
                "id":id,"type":"function","function":{"name":"research","arguments":json!({"request":{"operation":"finish","outcome":"verified","verification_ids":["shell1"]}}).to_string()}
            }]})).unwrap()
        };
        let mut replies = vec![];
        if recovers {
            replies.push(text_reply("The change and checks completed."));
        } else {
            for index in 3..6 {
                let call = invalid(&format!("bad{index}")).tool_calls.remove(0);
                replies.push((StatusCode::OK, format!("{}{}", delta(json!({"tool_calls":[{"index":0,"id":call.id,"type":"function","function":call.function}]})), finish("tool_calls"))));
            }
            replies.push(text_reply("The finish record keeps failing; reporting it."));
        }
        let server = server(replies).await;
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("failure recovery", "local", home.path(), "system")
            .unwrap();
        store
            .append(
                &session,
                &Message::text(Role::User, "Report completed work"),
            )
            .unwrap();
        for index in 0..3 {
            let id = format!("bad{index}");
            store.append(&session, &invalid(&id)).unwrap();
            store.claim_tool(&session, &id).unwrap();
            store
                .complete_tool_with_outcome(
                    &session,
                    &id,
                    "ERROR: Invalid tool request: unknown field verification_ids",
                    builder_store::ToolOutcome::Failed,
                )
                .unwrap();
        }
        let read_id = "successful_read";
        store
            .append(
                &session,
                &read_message(read_id, json!({"path":"rates.json"})),
            )
            .unwrap();
        store.claim_tool(&session, read_id).unwrap();
        store
            .complete_tool(&session, read_id, "1|current source")
            .unwrap();
        let original = store.history_messages(&session).unwrap();
        drop(store);
        let mut store = Store::open(home.path()).unwrap();
        let agent = Agent::new(
            Endpoint::new(server.profile.clone()).unwrap(),
            server.profile.clone(),
            Workspace::unenforced(home.path()).unwrap(),
            session.clone(),
            ApprovalMode::ReadOnly,
            Some(12),
        );
        let result = agent
            .run(&mut store, &mut |_| {}, &mut |_| {
                panic!("invalid requests cannot execute")
            })
            .await;
        // Recovery guides every round of the failure streak; it never ends
        // the run, which goes on until the model answers.
        result.unwrap();
        assert!(!pending(&store.messages(&session).unwrap()));
        let history = store.history_messages(&session).unwrap();
        assert_eq!(
            serde_json::to_value(&history[..original.len()]).unwrap(),
            serde_json::to_value(original).unwrap()
        );
        let requests = server.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), if recovers { 1 } else { 4 });
        assert!(requests[0]["tools"].is_array());
        for request in requests.iter() {
            assert!(
                request["messages"]
                    .to_string()
                    .contains("Runtime tool failure recovery")
            );
        }
    }
}

#[tokio::test]
async fn research_results_expose_the_durable_id_for_followup_evidence() {
    let server = server(vec![(StatusCode::OK, format!("{}{}", delta(json!({"tool_calls":[{
        "index":0,"id":"observation_1","type":"function","function":{"name":"research","arguments":json!({"request":{"operation":"observe","artifacts":[{"path":"contract.json","selector":{"kind":"file"}}]}}).to_string()}
    }]})), finish("tool_calls"))), text_reply("Observed the contract.")]).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("contract.json"), "{\"optional\":true}").unwrap();
    let workspace = Workspace::unenforced(home.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("evidence ids", "local", workspace.root(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        workspace,
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(3),
    );
    agent.submit(&mut store, "Inspect the contract").unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    let requests = server.mock.requests.lock().unwrap().clone();
    let result = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["tool_call_id"] == "observation_1")
        .unwrap();
    let value: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    let id = value["record_id"].as_str().unwrap();
    assert_eq!(id, format!("{session}:observation_1"));
    let hypothesis = builder_core::domain::research::Request::Hypothesis {
        claim: "The contract permits an optional value".into(),
        falsification: "The optional flag is false".into(),
        evidence_ids: vec![id.into()],
    };
    assert!(
        builder_app::research::execute(
            &agent.provider,
            &store,
            &session,
            &agent.workspace,
            &hypothesis,
            agent.effective_context().await
        )
        .await
        .is_ok()
    );
    std::fs::write(home.path().join("contract.json"), "{\"optional\":false}").unwrap();
    assert!(
        builder_app::research::execute(
            &agent.provider,
            &store,
            &session,
            &agent.workspace,
            &hypothesis,
            agent.effective_context().await
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn a_memory_search_loop_keeps_its_tools_and_retains_originals() {
    for recovers in [true, false] {
        let memory_call = |id: &str, query: &str| -> Message {
            serde_json::from_value(json!({"role":"assistant","tool_calls":[{
                "id":id,"type":"function","function":{"name":"memory_search","arguments":json!({"query":query}).to_string()}
            }]})).unwrap()
        };
        let mut replies = vec![];
        if recovers {
            let call = read_message("verify_source", json!({"path":"rate.ts"}))
                .tool_calls
                .remove(0);
            replies.push((StatusCode::OK, format!("{}{}", delta(json!({"tool_calls":[{"index":0,"id":call.id,"type":"function","function":call.function}]})), finish("tool_calls"))));
            replies.push(text_reply(
                "Yes: current rate.ts sets the Arena multiplier to 0.25.",
            ));
        } else {
            for index in 0..7 {
                let call =
                    memory_call(&format!("again{index}"), &format!("shield wording {index}"))
                        .tool_calls
                        .remove(0);
                replies.push((StatusCode::OK, format!("{}{}", delta(json!({"tool_calls":[{"index":0,"id":call.id,"type":"function","function":call.function}]})), finish("tool_calls"))));
            }
            replies.push(text_reply(
                "I could not verify more than the recorded stale memory hints.",
            ));
        }
        let server = server(replies).await;
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("rate.ts"),
            "const arenaMultiplier = 0.25;\n",
        )
        .unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("memory loop", "local", home.path(), "system")
            .unwrap();
        store
            .append(
                &session,
                &Message::text(
                    Role::User,
                    "Was the Arena shield change implemented? Do not edit files.",
                ),
            )
            .unwrap();
        for index in 0..12 {
            let id = format!("old{index}");
            store
                .append(
                    &session,
                    &memory_call(&id, &format!("arena shield {index}")),
                )
                .unwrap();
            store.claim_tool(&session, &id).unwrap();
            store.complete_tool(&session, &id, r#"{"notes":[{"freshness":"stale_or_rewound","paths":["rate.ts"]}],"retrieval":"lexical"}"#).unwrap();
        }
        let original = store.history_messages(&session).unwrap();
        drop(store);
        let mut store = Store::open(home.path()).unwrap();
        let agent = Agent::new(
            Endpoint::new(server.profile.clone()).unwrap(),
            server.profile.clone(),
            Workspace::unenforced(home.path()).unwrap(),
            session.clone(),
            ApprovalMode::ReadOnly,
            Some(20),
        )
        .with_memory(Some(builder_app::memory::MemoryRuntime::lexical()));
        agent
            .run(&mut store, &mut |_| {}, &mut |_| {
                panic!("read-only question")
            })
            .await
            .unwrap();
        assert!(!pending(&store.messages(&session).unwrap()));
        assert_eq!(
            &store.history_messages(&session).unwrap()[..original.len()],
            original
        );
        assert!(store.archived_messages(&session).unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(home.path().join("rate.ts")).unwrap(),
            "const arenaMultiplier = 0.25;\n"
        );
        let requests = server.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), if recovers { 2 } else { 8 });
        // The model decides when its searching is done: no round is told to
        // stop or turned into a tool-free conclusion.
        for request in requests.iter() {
            let prompt = request["messages"].to_string();
            assert!(!prompt.contains("stop rephrasing the query"), "{prompt}");
            assert!(!prompt.contains("conclusion round"), "{prompt}");
            assert_eq!(request["tools"], requests[0]["tools"]);
        }
        if recovers {
            assert!(
                store
                    .tool_result(&session, "verify_source")
                    .unwrap()
                    .unwrap()
                    .contains("0.25")
            );
        }
    }
}

#[tokio::test]
async fn recorded_outcomes_distinguish_real_edits_noops_and_execution_errors() {
    use builder_store::ToolOutcome;
    let mut first = tool_message().tool_calls.remove(0);
    first.id = "changed".into();
    let mut same = first.clone();
    same.id = "unchanged".into();
    let missing = read_message("missing", json!({"path":"missing.txt"}))
        .tool_calls
        .remove(0);
    let mut replies = vec![];
    for call in [first, same, missing] {
        replies.push((
            StatusCode::OK,
            format!(
                "{}{}",
                delta(json!({"tool_calls":[{
                    "index":0,"id":call.id,"type":"function","function":call.function
                }]})),
                finish("tool_calls")
            ),
        ));
    }
    replies.push(text_reply(
        "The edit was written once; the missing file could not be read.",
    ));
    let server = server(replies).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("outcomes", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(4),
    );
    agent.submit(&mut store, "Write the file").unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    drop(store);
    let store = Store::open(home.path()).unwrap();
    let outcomes = store.tool_outcomes(&session).unwrap();
    assert_eq!(outcomes["changed"], ToolOutcome::Changed);
    assert_eq!(outcomes["unchanged"], ToolOutcome::Succeeded);
    assert_eq!(outcomes["missing"], ToolOutcome::Failed);
    assert!(!pending(&store.messages(&session).unwrap()));
}

#[tokio::test]
async fn productive_work_passes_twenty_rounds_and_budget_pause_resumes_pending_call_once() {
    let mut replies = Vec::new();
    for index in 0..21 {
        replies.push((StatusCode::OK, format!("{}{}", delta(json!({"tool_calls":[{
            "index":0,"id":format!("write-{index}"),"type":"function",
            "function":{"name":"write_file","arguments":json!({"path":"progress.txt","content":index.to_string()}).to_string()}
        }]})), finish("tool_calls"))));
    }
    replies.push(text_reply("Completed the requested writes."));
    let server = server(replies).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("budget", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(21),
    );
    agent
        .submit(&mut store, "Perform the requested writes and verify.")
        .unwrap();
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("requested limit of 21 model rounds")
    );
    assert_eq!(server.mock.requests.lock().unwrap().len(), 21);
    assert_eq!(
        std::fs::read_to_string(home.path().join("progress.txt")).unwrap(),
        "19"
    );
    assert!(pending(&store.messages(&session).unwrap()));
    assert!(
        !store
            .tool_outcomes(&session)
            .unwrap()
            .contains_key("write-20")
    );
    assert!(
        server.mock.requests.lock().unwrap().last().unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"]
                .as_str()
                .is_some_and(|s| s.contains("1 model rounds remain")))
    );
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(home.path().join("progress.txt")).unwrap(),
        "20"
    );
    assert_eq!(store.tool_outcomes(&session).unwrap().len(), 21);
    assert!(!pending(&store.messages(&session).unwrap()));
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    assert_eq!(server.mock.requests.lock().unwrap().len(), 22);
}

#[tokio::test]
async fn streamed_tool_arguments_report_progress_after_prose() {
    let body = format!(
        "{}{}{}{}{}",
        delta(json!({"content":"Now editing."})),
        delta(json!({"tool_calls":[{"index":0,"id":"w1","type":"function",
            "function":{"name":"write_file","arguments":"{\"path\":"}}]})),
        delta(
            json!({"tool_calls":[{"index":0,"function":{"arguments":"\"a.txt\",\"content\":\"x\"}"}}]})
        ),
        delta(json!({"tool_calls":[{"index":1,"id":"r1","type":"function",
            "function":{"name":"read_file","arguments":"{}"}}]})),
        finish("tool_calls")
    );
    let server = server(vec![(StatusCode::OK, body)]).await;
    let provider = Endpoint::new(server.profile.clone()).unwrap();
    let mut seen = Vec::new();
    let message = provider
        .complete(&[Message::text(Role::User, "hi")], &[], &mut |event| {
            if let Event::ToolProgress { name, calls, bytes } = event {
                seen.push((name, calls, bytes));
            }
        })
        .await
        .unwrap();
    assert_eq!(message.tool_calls.len(), 2);
    assert_eq!(
        seen,
        [
            ("write_file".to_owned(), 1, 8),
            ("write_file".to_owned(), 1, 30),
            ("read_file".to_owned(), 2, 32),
        ]
    );
}

#[tokio::test]
async fn reported_prompt_processing_becomes_progress_and_drives_the_summary_bar() {
    let progress = |processed: u64| {
        format!(
            "data: {}\n\n",
            json!({"choices":[],"prompt_progress":{"total":400,"cache":0,"processed":processed,"time_ms":5}})
        )
    };
    let body = format!(
        "{}{}{}{}",
        progress(100),
        progress(400),
        delta(json!({"content":"Handoff: keep going."})),
        finish("stop")
    );
    let server = server(vec![(StatusCode::OK, body.clone()), (StatusCode::OK, body)]).await;
    let provider = Endpoint::new(server.profile.clone()).unwrap();
    let mut seen = Vec::new();
    let message = provider
        .complete(&[Message::text(Role::User, "hi")], &[], &mut |event| {
            if let Event::PromptProgress { processed, total } = event {
                seen.push((processed, total));
            }
        })
        .await
        .unwrap();
    assert_eq!(message.content.as_deref(), Some("Handoff: keep going."));
    assert_eq!(seen, [(100, 400), (400, 400)]);

    // The same stream, summarizing context, yields a rising bar that is
    // never shown as complete before the checkpoint is saved.
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("progress", "local", home.path(), "system")
        .unwrap();
    for turn in 0..3 {
        store
            .append(
                &session,
                &Message::text(Role::User, format!("question {turn}")),
            )
            .unwrap();
        store
            .append(
                &session,
                &Message::text(Role::Assistant, "older evidence ".repeat(900)),
            )
            .unwrap();
    }
    let agent = Agent::new(
        provider,
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(1),
    );
    let mut fractions = Vec::new();
    let mut compacted = false;
    assert!(
        agent
            .compact(&mut store, &mut |event| match event {
                builder_app::agent::AgentEvent::CompactionProgress { fraction, .. } => {
                    fractions.push(fraction)
                }
                builder_app::agent::AgentEvent::Compacted { .. } => compacted = true,
                _ => {}
            })
            .await
            .unwrap()
    );
    assert!(compacted);
    assert!(fractions.len() >= 4, "{fractions:?}");
    assert!(
        fractions.windows(2).all(|pair| pair[0] <= pair[1]),
        "{fractions:?}"
    );
    assert!(
        fractions[0] < 0.01
            && fractions
                .last()
                .is_some_and(|last| *last > 0.6 && *last < 1.0)
    );
}

#[tokio::test]
async fn malformed_tool_json_retries_and_succeeds_within_max_attempts() {
    let malformed = format!(
        "{}{}",
        delta(
            json!({"tool_calls":[{"index":0,"id":"bad_json","type":"function",
            "function":{"name":"read_file","arguments":"{\"path\": \"broken"}}]})
        ),
        finish("tool_calls")
    );
    let server = server(vec![(StatusCode::OK, malformed), text_reply("Recovered.")]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("malformed retry", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(2),
    );
    agent.submit(&mut store, "inspect").unwrap();
    let mut retries = 0usize;
    agent
        .run(
            &mut store,
            &mut |event| {
                if matches!(
                    event,
                    builder_app::agent::AgentEvent::Model(Event::Retry { .. })
                ) {
                    retries += 1;
                }
            },
            &mut |_| false,
        )
        .await
        .unwrap();
    assert_eq!(retries, 1);
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let note = requests[1]["messages"].as_array().unwrap().last().unwrap();
    assert!(
        note["content"].as_str().unwrap().contains("read_file"),
        "the retry names the call that did not read: {note}"
    );
    let messages = store.messages(&session).unwrap();
    assert_eq!(
        messages.last().unwrap().content.as_deref(),
        Some("Recovered.")
    );
    assert_eq!(messages.len(), 3, "the note is never saved: {messages:?}");
}

#[tokio::test]
async fn sse_eof_without_trailing_blank_line_still_commits_reply() {
    let no_trailing_blank = format!(
        "data: {}\n\ndata: {}",
        json!({"choices":[{"index":0,"delta":{"content":"Complete without trailing blank"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
    );
    let server = server(vec![(StatusCode::OK, no_trailing_blank)]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("eof flush", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(2),
    );
    agent.submit(&mut store, "hello").unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();
    assert_eq!(
        store
            .messages(&session)
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some("Complete without trailing blank")
    );
}

#[tokio::test]
async fn a_larger_output_allowance_sticks_for_the_next_response() {
    let truncated_round1 = format!(
        "{}{}",
        delta(json!({"content":"partial round 1"})),
        finish("length")
    );
    let tool_round1 = format!(
        "{}{}",
        delta(
            json!({"tool_calls":[{"index":0,"id":"r1_read","type":"function",
            "function":{"name":"read_file","arguments":json!({"path":"a.txt"}).to_string()}}]})
        ),
        finish("tool_calls")
    );
    let truncated_round2 = format!(
        "{}{}",
        delta(json!({"content":"partial round 2"})),
        finish("length")
    );
    let server = server(vec![
        (StatusCode::OK, truncated_round1),
        (StatusCode::OK, tool_round1),
        (StatusCode::OK, truncated_round2),
        text_reply("Recovered on round 2 too."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("a.txt"), "hello\n").unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("sticky output recovery", "local", home.path(), "system")
        .unwrap();
    let mut profile = server.profile.clone();
    profile.context_tokens = Some(131_072);
    profile.max_output_tokens = 16_384;
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(8),
    );
    agent.submit(&mut store, "read a.txt and answer").unwrap();
    let mut recoveries = Vec::new();
    agent
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::OutputRecovery {
                    budget,
                    compacting: false,
                } = event
                {
                    recoveries.push(budget);
                }
            },
            &mut |_| false,
        )
        .await
        .unwrap();
    assert_eq!(recoveries, vec![32_768, 65_536]);
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0]["max_tokens"], 16_384);
    assert_eq!(requests[1]["max_tokens"], 32_768);
    // A cut-off response doubles the allowance, and the larger allowance
    // stays: round 2 starts at it instead of paying for another discarded
    // draft, and its own cut-off doubles it again.
    assert_eq!(requests[2]["max_tokens"], 32_768);
    assert_eq!(requests[3]["max_tokens"], 65_536);
}

#[tokio::test]
async fn a_rejected_response_still_ends_the_response_so_the_next_one_may_grow() {
    let plan = format!(
        "{}{}",
        delta(
            json!({"tool_calls":[{"index":0,"id":"plan","type":"function",
            "function":{"name":"research","arguments":json!({"request":{"operation":"plan","criteria":["done"]}}).to_string()}}]})
        ),
        finish("tool_calls")
    );
    let truncated = |text: &str| {
        (
            StatusCode::OK,
            format!("{}{}", delta(json!({ "content": text })), finish("length")),
        )
    };
    // With a plan active, a final answer without a finish record is rejected
    // after it completed. Each rejection is a finished response.
    let server = server(vec![
        (StatusCode::OK, plan),
        truncated("cut off 1"),
        text_reply("unverified one"),
        truncated("cut off 2"),
        text_reply("unverified two"),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("rejected response", "local", home.path(), "system")
        .unwrap();
    let mut profile = server.profile.clone();
    profile.context_tokens = Some(131_072);
    profile.max_output_tokens = 4_096;
    profile.pipeline.completion_retries = 1;
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        Some(10),
    );
    agent.submit(&mut store, "answer").unwrap();
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("corrective rounds"),
        "the second cut-off must be retried, not fail: {error:#}"
    );
    let requests = server.mock.requests.lock().unwrap();
    let budgets: Vec<_> = requests
        .iter()
        .map(|request| request["max_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(budgets, [4_096, 4_096, 8_192, 8_192, 16_384]);
}

/// A streamed text reply followed by the usage chunk servers send last when
/// asked with `stream_options.include_usage`.
fn text_reply_with_usage(text: &str, prompt_tokens: usize) -> (StatusCode, String) {
    let finished = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
    let usage = json!({"choices":[],"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":1}});
    (
        StatusCode::OK,
        format!(
            "{}data: {finished}\n\ndata: {usage}\n\ndata: [DONE]\n\n",
            delta(json!({ "content": text }))
        ),
    )
}

#[tokio::test]
async fn reported_prompt_usage_keeps_a_half_full_window_from_compacting() {
    let server = server(vec![
        text_reply_with_usage("noted", FIRST_REPORT),
        text_reply("done"),
    ])
    .await;
    let mut profile = server.profile.clone();
    profile.tools = false;
    profile.pipeline.code_index = false;
    profile.context_tokens = Some(20_000);
    profile.max_output_tokens = 1_000;
    profile.compact_at_percent = 75;
    let threshold = 15_000;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("calibrated", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(2),
    );
    let background = "a".repeat(26_000);
    agent.submit(&mut store, &background).unwrap();
    let mut compactions = 0;
    let mut count = |event: builder_app::agent::AgentEvent| {
        if matches!(event, builder_app::agent::AgentEvent::AutoCompact { .. }) {
            compactions += 1;
        }
    };
    agent
        .run(&mut store, &mut count, &mut |_| true)
        .await
        .unwrap();
    // The next turn crosses the threshold by the raw byte estimate alone...
    agent.submit(&mut store, &"b".repeat(4_000)).unwrap();
    let raw = builder_app::agent::estimate_tokens(&store.messages(&session).unwrap());
    assert!(raw + 1_000 >= threshold, "raw estimate {raw}");
    // ...but the server counted the first request at about half its estimate,
    // so the window is far from full and the conversation is sent whole.
    agent
        .run(&mut store, &mut count, &mut |_| true)
        .await
        .unwrap();
    assert_eq!(compactions, 0);
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "no summary request");
    assert_eq!(requests[0]["stream_options"]["include_usage"], true);
    assert!(
        requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"] == background.as_str())
    );
}

// Sizes of the calibration fixtures. The estimator counts a message as
// `bytes / 2 + 8` tokens, so the first turn is about 13,008 tokens and its
// follow-up about 2,008. The server reports `FIRST_REPORT` for the first
// request, a little over half the estimate. With a 20,000 token window that
// compacts at 75% (15,000) and reserves 1,000 for output, the estimate alone
// crosses the threshold on the follow-up (13,008 + 2,008 + 1,000), while the
// calibrated count (7,000 + 2,008 + 1,000) stays well below it.
// `calibrated_session` asserts both halves, so a change to the estimator fails
// there, naming the premise, rather than inside the test using it.
const FIRST_BYTES: usize = 26_000;
const FOLLOW_UP_BYTES: usize = 4_000;
const FIRST_REPORT: usize = 7_000;

/// A small window where a calibrated session and an uncalibrated one differ
/// on whether the next request needs compaction (threshold 15,000 tokens).
fn calibration_profile(server: &Server) -> Profile {
    let mut profile = server.profile.clone();
    profile.tools = false;
    profile.pipeline.code_index = false;
    profile.context_tokens = Some(20_000);
    profile.max_output_tokens = 1_000;
    profile.compact_at_percent = 75;
    profile
}

fn session_agent(
    profile: &Profile,
    home: &std::path::Path,
    session: &str,
    max_rounds: usize,
) -> Agent<Endpoint> {
    Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile.clone(),
        Workspace::unenforced(home).unwrap(),
        session.to_owned(),
        ApprovalMode::Trust,
        Some(max_rounds),
    )
}

/// Builder's raw estimate of the saved conversation.
fn raw_tokens(store: &Store, session: &str) -> usize {
    builder_app::agent::estimate_tokens(&store.messages(session).unwrap())
}

/// Run one turn in which the server counts the prompt at about half its
/// estimate, then add a follow-up the raw estimate alone would compact for.
/// Returns the session and the raw estimate of the request the server counted.
async fn calibrated_session(
    profile: &Profile,
    store: &mut Store,
    home: &std::path::Path,
) -> (String, usize) {
    let follow_up = "b".repeat(FOLLOW_UP_BYTES);
    calibrated_session_with(profile, store, home, &follow_up).await
}

async fn calibrated_session_with(
    profile: &Profile,
    store: &mut Store,
    home: &std::path::Path,
    follow_up: &str,
) -> (String, usize) {
    let session = store.create("calibrated", "local", home, "system").unwrap();
    let agent = session_agent(profile, home, &session, 2);
    agent.submit(store, &"a".repeat(FIRST_BYTES)).unwrap();
    let counted = raw_tokens(store, &session);
    agent.run(store, &mut |_| {}, &mut |_| true).await.unwrap();
    agent.submit(store, follow_up).unwrap();
    let raw = raw_tokens(store, &session);
    let threshold = profile.context_window(None) * usize::from(profile.compact_at_percent) / 100;
    let reserved = profile.max_output_tokens;
    assert!(
        raw + reserved >= threshold,
        "premise: the raw estimate ({raw} + {reserved}) must cross the threshold {threshold}"
    );
    let calibrated = FIRST_REPORT + (raw - counted);
    assert!(
        calibrated + reserved < threshold,
        "premise: the calibrated count ({calibrated} + {reserved}) must stay below {threshold}"
    );
    (session, counted)
}

#[tokio::test]
async fn calibration_survives_a_fresh_agent_on_the_same_session() {
    // A remote turn builds a new agent per request, and a resumed session
    // starts a new process; neither may fall back to the raw estimate.
    let server = server(vec![
        text_reply_with_usage("noted", FIRST_REPORT),
        text_reply("done"),
    ])
    .await;
    let profile = calibration_profile(&server);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let (session, _) = calibrated_session(&profile, &mut store, home.path()).await;
    let fresh = session_agent(&profile, home.path(), &session, 2);
    let mut compactions = 0;
    fresh
        .run(
            &mut store,
            &mut |event| {
                if matches!(event, builder_app::agent::AgentEvent::AutoCompact { .. }) {
                    compactions += 1;
                }
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    assert_eq!(compactions, 0);
    assert_eq!(server.mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_calibration_that_cannot_be_saved_does_not_lose_the_response() {
    let server = server(vec![text_reply_with_usage("noted", FIRST_REPORT)]).await;
    let profile = calibration_profile(&server);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("unsaved", "local", home.path(), "system")
        .unwrap();
    rusqlite::Connection::open(home.path().join("buildog.sqlite3"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_samples BEFORE INSERT ON usage_samples
             BEGIN SELECT RAISE(ABORT, 'read-only'); END;",
        )
        .unwrap();
    let agent = session_agent(&profile, home.path(), &session, 2);
    agent.submit(&mut store, &"a".repeat(FIRST_BYTES)).unwrap();
    let mut notices = Vec::new();
    agent
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::MemoryNotice(text) = event {
                    notices.push(text);
                }
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    assert!(
        notices
            .iter()
            .any(|text| text.starts_with("Prompt-size calibration not saved")),
        "{notices:?}"
    );
    assert!(!pending(&store.messages(&session).unwrap()));
    assert_eq!(
        store
            .messages(&session)
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some("noted")
    );
}

#[tokio::test]
async fn a_model_switch_ignores_the_previous_models_count() {
    let server = server(vec![
        text_reply_with_usage("noted", FIRST_REPORT),
        // The memory update takes two requests: the first message is longer than
        // its usual input and goes alone, then the follow-up.
        text_reply(r#"{"add":[],"retire":[]}"#),
        text_reply(r#"{"add":[],"retire":[]}"#),
        text_reply("Handoff: the first message was noted."),
        text_reply("continued"),
    ])
    .await;
    let profile = calibration_profile(&server);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let (session, _) = calibrated_session(&profile, &mut store, home.path()).await;
    let mut switched = profile.clone();
    switched.model = "another-model".into();
    let agent = session_agent(&switched, home.path(), &session, 2);
    // Measured before the run, which goes on to save a reply.
    let raw = raw_tokens(&store, &session);
    let mut triggered = None;
    let mut notices = vec![];
    agent
        .run(
            &mut store,
            &mut |event| match event {
                builder_app::agent::AgentEvent::AutoCompact { conversation, .. } => {
                    triggered = Some(conversation)
                }
                builder_app::agent::AgentEvent::MemoryNotice(note) => notices.push(note),
                _ => {}
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    assert!(notices.is_empty(), "{notices:?}");
    assert_eq!(server.mock.requests.lock().unwrap().len(), 5);
    assert_eq!(
        triggered,
        Some(raw),
        "uncalibrated, the compaction trigger counts the raw estimate"
    );
}

#[tokio::test]
async fn compaction_notices_quote_the_calibrated_conversation_size() {
    // Each "older evidence " is 15 bytes, so a 550-fold reply is 8,250 bytes,
    // about 4,133 tokens. Two turns of it plus the tool definitions are the
    // first request the server counts (5,000); three more turns of
    // "newer evidence " then push the history past the 15,000 threshold even
    // calibrated (5,000 plus about 12,400 of growth).
    const REPORT: usize = 5_000;
    let server = server(vec![
        text_reply_with_usage("noted", REPORT),
        text_reply("Handoff of the earlier evidence."),
        text_reply("done"),
    ])
    .await;
    let mut profile = calibration_profile(&server);
    // Tool definitions give the request an overhead worth calibrating; size
    // the window for the full built-in tool catalog (including web/LSP tools).
    profile.tools = true;
    profile.context_tokens = Some(24_000);
    profile.pipeline.enabled = false;
    profile.pipeline.todos = false;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("notices", "local", home.path(), "system")
        .unwrap();
    let agent = session_agent(&profile, home.path(), &session, 2);
    for turn in 0..2 {
        store
            .append(
                &session,
                &Message::text(Role::User, format!("question {turn}")),
            )
            .unwrap();
        store
            .append(
                &session,
                &Message::text(Role::Assistant, "older evidence ".repeat(550)),
            )
            .unwrap();
    }
    agent.submit(&mut store, "start").unwrap();
    let counted_conversation = raw_tokens(&store, &session);
    let mut first_request = None;
    agent
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::PromptSize { tokens } = event {
                    first_request.get_or_insert(tokens);
                }
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    // No report yet: the first request is the raw estimate, the anchor.
    let counted_total = first_request.unwrap();
    let counted_overhead = counted_total - counted_conversation;
    assert!(
        counted_overhead > 500 && REPORT * 4 >= counted_total && REPORT < counted_total,
        "premise: tool overhead {counted_overhead}, request {counted_total}, report {REPORT}"
    );
    for turn in 2..5 {
        store
            .append(
                &session,
                &Message::text(Role::User, format!("question {turn}")),
            )
            .unwrap();
        store
            .append(
                &session,
                &Message::text(Role::Assistant, "newer evidence ".repeat(550)),
            )
            .unwrap();
    }
    agent.submit(&mut store, "continue").unwrap();
    let growth = raw_tokens(&store, &session) - counted_conversation;
    let (mut triggered, mut summarizing, mut compacted) = (None, None, None);
    agent
        .run(
            &mut store,
            &mut |event| match event {
                builder_app::agent::AgentEvent::AutoCompact {
                    conversation,
                    overhead,
                    ..
                } => triggered = Some((conversation, overhead)),
                builder_app::agent::AgentEvent::Compacting { before, .. } => {
                    summarizing = Some(before)
                }
                builder_app::agent::AgentEvent::Compacted { before, after, .. } => {
                    compacted = Some((before, after))
                }
                _ => {}
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    // A part's anchored share is scaled by reported / estimated, rounded up;
    // its growth beyond the anchor stays raw.
    let scaled = |part: usize| (REPORT * part).div_ceil(counted_total);
    let (conversation, overhead) = triggered.expect("the history crosses the threshold");
    assert_eq!(conversation, scaled(counted_conversation) + growth);
    assert_eq!(overhead, scaled(counted_overhead));
    assert!(overhead > 0 && overhead < counted_overhead, "{overhead}");
    assert_eq!(summarizing, Some(conversation));
    let (before, after) = compacted.expect("compacted");
    assert_eq!(before, conversation);
    // The retained history is everything saved but the final reply; its
    // anchored share scales by the measured density and any excess above the
    // anchor counts at the raw rate, matching `Calibration::conversation`.
    let mut retained = store.messages(&session).unwrap();
    assert_eq!(
        retained.pop().unwrap().content.as_deref(),
        Some("done"),
        "the last saved message is the final reply"
    );
    let retained = builder_app::agent::estimate_tokens(&retained);
    let expected_after =
        scaled(retained.min(counted_conversation)) + retained.saturating_sub(counted_conversation);
    assert_eq!(after, expected_after);
    assert!(after < before, "after {after} vs before {before}");
    assert!(after < retained, "calibrated {after} vs raw {retained}");
}

#[tokio::test]
async fn real_usage_and_timings_surface_through_agent_events() {
    let stream_with_usage = format!(
        "{}data: {}\n\ndata: [DONE]\n\n",
        delta(json!({"content":"Measured."})),
        json!({
            "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":4200,"completion_tokens":18,"prompt_tokens_details":{"cached_tokens":3800}},
            "timings":{"cache_n":3800,"prompt_n":400,"predicted_n":18,"prompt_per_second":1200.0,"predicted_per_second":55.0}
        })
    );
    let server = server(vec![(StatusCode::OK, stream_with_usage)]).await;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("usage telemetry", "local", home.path(), "system")
        .unwrap();
    let agent = Agent::new(
        Endpoint::new(server.profile.clone()).unwrap(),
        server.profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session,
        ApprovalMode::ReadOnly,
        Some(2),
    );
    agent.submit(&mut store, "ping").unwrap();
    let mut usages = Vec::new();
    agent
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::Model(Event::Usage(u)) = event {
                    usages.push(u);
                }
            },
            &mut |_| false,
        )
        .await
        .unwrap();
    assert_eq!(usages.len(), 1);
    assert_eq!(usages[0].effective_prompt_tokens(), Some(4200));
    assert_eq!(usages[0].effective_cached_tokens(), Some(3800));
    assert_eq!(usages[0].effective_completion_tokens(), Some(18));
    let req = &server.mock.requests.lock().unwrap()[0];
    assert_eq!(req["stream_options"], json!({"include_usage": true}));
}

/// A reply cut off at the output limit that still reports its prompt, as
/// servers do: the usage chunk follows the final choice.
fn cut_off_with_usage(prompt_tokens: usize) -> (StatusCode, String) {
    let finished = json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}]});
    let usage = json!({"choices":[],"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":1}});
    (
        StatusCode::OK,
        format!(
            "{}data: {finished}\n\ndata: {usage}\n\ndata: [DONE]\n\n",
            delta(json!({ "content": "partial" }))
        ),
    )
}

fn cut_off() -> (StatusCode, String) {
    (
        StatusCode::OK,
        format!(
            "{}{}",
            delta(json!({"content":"partial"})),
            finish("length")
        ),
    )
}

/// Run `agent`, returning the prompt sizes it announced and how many times it
/// set out to compact.
async fn sizes_and_compactions(agent: &Agent<Endpoint>, store: &mut Store) -> (Vec<usize>, usize) {
    let (mut sizes, mut compactions) = (Vec::new(), 0);
    agent
        .run(
            store,
            &mut |event| match event {
                builder_app::agent::AgentEvent::PromptSize { tokens } => sizes.push(tokens),
                builder_app::agent::AgentEvent::AutoCompact { .. } => compactions += 1,
                _ => {}
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    (sizes, compactions)
}

#[tokio::test]
async fn an_allowance_grown_by_a_cut_off_does_not_compact_sooner() {
    let server = server(vec![cut_off(), text_reply("done")]).await;
    let mut profile = calibration_profile(&server);
    profile.max_output_tokens = 2_000;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("grown", "local", home.path(), "system")
        .unwrap();
    let agent = session_agent(&profile, home.path(), &session, 2);
    agent.submit(&mut store, &"a".repeat(23_000)).unwrap();
    let (sizes, compactions) = sizes_and_compactions(&agent, &mut store).await;
    // The threshold is 15,000. The prompt is under it with the configured
    // output, and over it with the doubled one, which the window still holds.
    assert!(
        sizes[0] + 2_000 < 15_000 && sizes[0] + 4_000 >= 15_000,
        "premise: {sizes:?}"
    );
    assert_eq!(compactions, 0);
    let requests = server.mock.requests.lock().unwrap();
    let limits: Vec<_> = requests.iter().map(|r| r["max_tokens"].clone()).collect();
    assert_eq!(limits, [2_000, 4_000]);
}

#[tokio::test]
async fn a_response_cut_off_by_a_full_window_compacts_and_gets_the_whole_allowance() {
    // A 40,000 token window that compacts at 90%. The allowance grows to
    // 12,000 in the first response; the read then leaves the second about
    // 10,500, which is cut off too.
    const WINDOW: usize = 40_000;
    const FIRST_PROMPT: usize = 26_000;
    let read = (
        StatusCode::OK,
        format!(
            "{}{}",
            delta(
                json!({"tool_calls":[{"index":0,"id":"read","type":"function",
                "function":{"name":"read_file","arguments":"{\"path\":\"a.txt\"}"}}]})
            ),
            finish("tool_calls")
        ),
    );
    let mut replies = vec![text_reply("probed"), cut_off(), read, cut_off()];
    replies.extend((0..4).map(|_| text_reply("Handoff: a.txt was read. Next: answer.")));
    let server = server(replies).await;
    let mut profile = calibration_profile(&server);
    profile.tools = true;
    profile.pipeline.enabled = false;
    profile.pipeline.todos = false;
    profile.context_tokens = Some(WINDOW);
    profile.compact_at_percent = 90;
    profile.max_output_tokens = 6_000;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("a.txt"), "a line of text\n".repeat(180)).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let start = |store: &mut Store, evidence: usize| {
        let session = store
            .create("full window", "local", home.path(), "system")
            .unwrap();
        for message in [
            Message::text(Role::User, "earlier"),
            Message::text(Role::Assistant, "e".repeat(evidence)),
        ] {
            store.append(&session, &message).unwrap();
        }
        let agent = session_agent(&profile, home.path(), &session, 6);
        agent.submit(store, "read a.txt and answer").unwrap();
        agent
    };
    // The tool definitions' size is measured, not assumed.
    let probe = start(&mut store, 2_000);
    let (sizes, _) = sizes_and_compactions(&probe, &mut store).await;
    let agent = start(&mut store, 2_000 + 2 * (FIRST_PROMPT - sizes[0]));
    let (sizes, compactions) = sizes_and_compactions(&agent, &mut store).await;
    let full = sizes[2];
    assert!(
        full + 6_000 < WINDOW * 9 / 10 && full + 12_000 > WINDOW,
        "premise: {sizes:?}"
    );
    assert_eq!(compactions, 1, "{sizes:?}");
    let requests = server.mock.requests.lock().unwrap();
    let limits: Vec<_> = requests
        .iter()
        .skip(1)
        .filter(|request| request.get("tools").is_some())
        .map(|request| request["max_tokens"].as_u64().unwrap() as usize)
        .collect();
    assert_eq!(limits.len(), 4, "{limits:?}");
    assert_eq!(limits[..2], [6_000, 12_000]);
    assert!(
        limits[2] > 6_000 && full + limits[2] < WINDOW,
        "it uses the room there is: {limits:?}"
    );
    assert_eq!(limits[3], 12_000);
}

/// A long first message is the whole conversation, so there is nothing to
/// compact. The retry wants more room than the window has left, and must take
/// what there is rather than refuse a request that fits.
#[tokio::test]
async fn a_cut_off_response_with_nothing_to_compact_takes_the_room_left() {
    const WINDOW: usize = 20_000;
    let server = server(vec![cut_off(), cut_off(), text_reply("done")]).await;
    let mut profile = calibration_profile(&server);
    profile.max_output_tokens = 2_000;
    profile.compact_at_percent = 90;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("nothing to compact", "local", home.path(), "system")
        .unwrap();
    let agent = session_agent(&profile, home.path(), &session, 6);
    agent.submit(&mut store, &"a".repeat(30_000)).unwrap();
    let (sizes, _) = sizes_and_compactions(&agent, &mut store).await;
    assert!(
        sizes[0] + 2_000 < WINDOW && sizes[0] + 8_000 > WINDOW,
        "premise: {sizes:?}"
    );
    let requests = server.mock.requests.lock().unwrap();
    let limits: Vec<_> = requests
        .iter()
        .map(|request| request["max_tokens"].as_u64().unwrap() as usize)
        .collect();
    assert_eq!(limits.len(), 3, "{limits:?}");
    assert_eq!(limits[0], 2_000);
    assert!(limits[2] >= limits[1] && limits[1] > 2_000, "{limits:?}");
    assert!(sizes[2] + limits[2] <= WINDOW, "{sizes:?} {limits:?}");
}

/// Run `agent` and collect the sizes it announces for each request.
async fn prompt_sizes(agent: &Agent<Endpoint>, store: &mut Store) -> Vec<usize> {
    let mut sizes = Vec::new();
    agent
        .run(
            store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::PromptSize { tokens } = event {
                    sizes.push(tokens);
                }
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    sizes
}

#[tokio::test]
async fn a_request_that_fits_when_calibrated_is_not_refused_for_its_raw_size() {
    let server = server(vec![
        text_reply_with_usage("noted", FIRST_REPORT),
        text_reply("done"),
    ])
    .await;
    let profile = calibration_profile(&server);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let (session, _) = calibrated_session(&profile, &mut store, home.path()).await;
    // One token short of the raw estimate: only the server's count fits it.
    let mut tight = profile.clone();
    tight.auto_compact = false;
    tight.context_tokens = Some(raw_tokens(&store, &session) + tight.max_output_tokens - 1);
    let fresh = session_agent(&tight, home.path(), &session, 2);
    fresh
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    assert_eq!(server.mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn the_announced_prompt_size_is_the_calibrated_one() {
    let server = server(vec![
        text_reply_with_usage("noted", FIRST_REPORT),
        text_reply("done"),
    ])
    .await;
    let profile = calibration_profile(&server);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let (session, counted) = calibrated_session(&profile, &mut store, home.path()).await;
    let raw = raw_tokens(&store, &session);
    let fresh = session_agent(&profile, home.path(), &session, 2);
    let sizes = prompt_sizes(&fresh, &mut store).await;
    // The anchored request counts as reported (plus a rounding token for the
    // one-token tool list), and the follow-up is added at the raw rate.
    let expected = FIRST_REPORT + (raw - counted);
    assert_eq!(sizes.len(), 1);
    assert!(
        (expected..=expected + 2).contains(&sizes[0]),
        "announced {} vs calibrated {expected}",
        sizes[0]
    );
    assert!(
        sizes[0] + 2_000 < raw,
        "announced {} vs raw {raw}",
        sizes[0]
    );
}

#[tokio::test]
async fn a_later_usage_report_without_prompt_tokens_keeps_the_earlier_count() {
    /// A provider whose usage reports arrive in two parts, the second one
    /// carrying output tokens only.
    struct SplitUsage;
    impl Provider for SplitUsage {
        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            emit: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            emit(Event::Usage(builder_core::domain::protocol::Usage {
                prompt_tokens: Some(FIRST_REPORT as u64),
                ..Default::default()
            }));
            emit(Event::Usage(builder_core::domain::protocol::Usage {
                completion_tokens: Some(2),
                ..Default::default()
            }));
            Ok(Message::text(Role::Assistant, "noted"))
        }
    }
    let server = server(vec![text_reply("done")]).await;
    let profile = calibration_profile(&server);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("split usage", "local", home.path(), "system")
        .unwrap();
    let first = Agent::new(
        SplitUsage,
        profile.clone(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(2),
    );
    first.submit(&mut store, &"a".repeat(FIRST_BYTES)).unwrap();
    let counted = raw_tokens(&store, &session);
    first
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    first
        .submit(&mut store, &"b".repeat(FOLLOW_UP_BYTES))
        .unwrap();
    let raw = raw_tokens(&store, &session);
    let fresh = session_agent(&profile, home.path(), &session, 2);
    let sizes = prompt_sizes(&fresh, &mut store).await;
    let expected = FIRST_REPORT + (raw - counted);
    assert_eq!(sizes.len(), 1);
    assert!(
        (expected..=expected + 2).contains(&sizes[0]),
        "announced {} vs calibrated {expected}",
        sizes[0]
    );
}

#[tokio::test]
async fn the_recorded_estimate_describes_the_request_that_was_sent() {
    let server = server(vec![text_reply("done")]).await;
    let profile = calibration_profile(&server);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("sent", "local", home.path(), "system")
        .unwrap();
    // A run with few rounds left carries a runtime block after the history.
    let agent = session_agent(&profile, home.path(), &session, 2);
    agent.submit(&mut store, "hello").unwrap();
    let sizes = prompt_sizes(&agent, &mut store).await;
    let requests = server.mock.requests.lock().unwrap();
    let sent: Vec<Message> = requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| {
            let role = match message["role"].as_str().unwrap() {
                "system" => Role::System,
                _ => Role::User,
            };
            Message::text(role, message["content"].as_str().unwrap())
        })
        .collect();
    assert!(
        sent.last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .contains("Run budget"),
        "premise: the request ends with the runtime block"
    );
    // Without a report the announced size is the raw estimate: the messages
    // sent, header and joins included, plus the one token of an empty tool list.
    assert_eq!(sizes, [builder_app::agent::estimate_tokens(&sent) + 1]);
}

#[tokio::test]
async fn a_route_transition_starts_the_new_model_uncalibrated_with_its_own_allowance() {
    use builder_app::agent::{AgentEvent, MacroPhaseRouter, RunOptions};
    use builder_config::{RoleRouting, RoleTarget};
    let todo = format!(
        "{}{}",
        delta(
            json!({"tool_calls":[{"index":0,"id":"plan","type":"function","function":{
                "name":"todo_write",
                "arguments":json!({"todos":[{"content":"Do it","status":"in_progress"}]}).to_string()
            }}]})
        ),
        finish("tool_calls")
    );
    let server = server(vec![
        // The planner's first answer is cut off but reports its prompt, so the
        // planner is calibrated and its allowance grows for the retry.
        cut_off_with_usage(FIRST_REPORT),
        (StatusCode::OK, todo),
        text_reply("done"),
    ])
    .await;
    let mut profile = calibration_profile(&server);
    profile.tools = true;
    profile.context_tokens = Some(24_000);
    profile.pipeline.enabled = false;
    profile.model = "planner-model".into();
    profile.routing = RoleRouting {
        planner: Some(RoleTarget {
            profile: None,
            model: Some("planner-model".into()),
        }),
        implementer: Some(RoleTarget {
            profile: None,
            model: Some("implementer-model".into()),
        }),
        reviewer: None,
        escalate_on_stall: false,
        ..Default::default()
    };
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("transition", "local", home.path(), "system")
        .unwrap();
    let mut agent = session_agent(&profile, home.path(), &session, 6);
    agent.submit(&mut store, &"a".repeat(FIRST_BYTES)).unwrap();
    let mut router = MacroPhaseRouter::new(
        "local".into(),
        profile.clone(),
        [("local".to_owned(), profile.clone())].into(),
    );
    let mut sizes = Vec::new();
    agent
        .run_with_options(
            &mut store,
            &mut |event| {
                if let AgentEvent::PromptSize { tokens } = event {
                    sizes.push(tokens);
                }
            },
            &mut |_| true,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(router.active_model(), "implementer-model");
    let requests = server.mock.requests.lock().unwrap();
    let models: Vec<_> = requests
        .iter()
        .map(|request| request["model"].as_str().unwrap())
        .collect();
    assert_eq!(
        models,
        ["planner-model", "planner-model", "implementer-model"]
    );
    // (b) The planner's allowance doubled for its retry; the implementer
    // starts from its own profile's.
    let budgets: Vec<_> = requests
        .iter()
        .map(|request| request["max_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(budgets, [1_000, 2_000, 1_000]);
    // (a) The planner's retry is sized by its own report; the implementer has
    // reported nothing, so its request is the raw estimate of what was saved
    // (before the final reply), not the planner's lighter count.
    let mut saved = store.messages(&session).unwrap();
    saved.pop();
    let raw = builder_app::agent::estimate_tokens(&saved);
    assert_eq!(sizes.len(), 3);
    assert!(
        sizes[1] < raw,
        "premise: calibrated {} vs raw {raw}",
        sizes[1]
    );
    assert!(sizes[2] >= raw, "uncalibrated {} vs raw {raw}", sizes[2]);
}

#[tokio::test]
async fn a_packet_that_fits_when_calibrated_is_not_omitted_for_its_raw_size() {
    let server = server(vec![
        text_reply_with_usage("noted", FIRST_REPORT),
        text_reply("done"),
    ])
    .await;
    let mut profile = calibration_profile(&server);
    profile.pipeline.code_index = true;
    profile.pipeline.code_index_semantic = false;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("shield.rs"),
        "pub fn shield_drop_rate() -> f32 { 0.025 }\n",
    )
    .unwrap();
    let mut store = Store::open(home.path()).unwrap();
    builder_app::code_index::refresh(
        &mut store,
        &Workspace::unenforced(home.path()).unwrap(),
        &profile.pipeline,
    )
    .unwrap();
    let follow_up = format!("Explain shield_drop_rate {}", "b".repeat(FOLLOW_UP_BYTES));
    let (session, _) = calibrated_session_with(&profile, &mut store, home.path(), &follow_up).await;
    // Room for the history by the raw estimate but not for the reference
    // packet (hundreds of tokens) on top; the server's count leaves plenty.
    let mut tight = profile.clone();
    tight.auto_compact = false;
    tight.context_tokens = Some(raw_tokens(&store, &session) + tight.max_output_tokens + 20);
    let fresh = session_agent(&tight, home.path(), &session, 2);
    let mut notices = Vec::new();
    fresh
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::MemoryNotice(text) = event {
                    notices.push(text);
                }
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    assert!(notices.is_empty(), "{notices:?}");
    let requests = server.mock.requests.lock().unwrap();
    assert!(
        requests[1].to_string().contains("code-index reference"),
        "the packet is sent"
    );
}

#[tokio::test]
async fn a_memory_packet_that_fits_when_calibrated_is_not_omitted_for_its_raw_size() {
    let server = server(vec![
        text_reply_with_usage("noted", FIRST_REPORT),
        text_reply("done"),
    ])
    .await;
    let profile = calibration_profile(&server);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let (session, _) = calibrated_session(&profile, &mut store, home.path()).await;
    let mut tight = profile.clone();
    tight.auto_compact = false;
    tight.context_tokens = Some(raw_tokens(&store, &session) + tight.max_output_tokens + 20);
    let mut fresh = session_agent(&tight, home.path(), &session, 2);
    fresh.memory = Some(builder_app::memory::MemoryRuntime::lexical());
    let mut notices = Vec::new();
    fresh
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::MemoryNotice(text) = event {
                    notices.push(text);
                }
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    assert!(notices.is_empty(), "{notices:?}");
    let requests = server.mock.requests.lock().unwrap();
    assert!(
        requests[1].to_string().contains("Bounded memory selection"),
        "the packet is sent"
    );
}

#[tokio::test]
async fn a_response_cut_off_at_the_output_limit_still_calibrates_the_retry() {
    let server = server(vec![cut_off_with_usage(FIRST_REPORT), text_reply("done")]).await;
    let profile = calibration_profile(&server);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("cut off", "local", home.path(), "system")
        .unwrap();
    let agent = session_agent(&profile, home.path(), &session, 2);
    agent.submit(&mut store, &"a".repeat(FIRST_BYTES)).unwrap();
    let raw = raw_tokens(&store, &session);
    let sizes = prompt_sizes(&agent, &mut store).await;
    // The first request has no count to use; the retry of the same request
    // has the one the cut-off response reported.
    assert_eq!(server.mock.requests.lock().unwrap().len(), 2);
    assert_eq!(sizes.len(), 2);
    assert!(sizes[0] >= raw, "{sizes:?}");
    let reported = FIRST_REPORT;
    assert!(
        (reported..=reported + 2).contains(&sizes[1]),
        "{sizes:?} vs reported {reported}"
    );
}

#[tokio::test]
async fn the_stored_count_covers_tool_definitions_as_well_as_the_conversation() {
    // The server counted a request carrying tool definitions. A fresh agent
    // must scale the definitions with the conversation: if the sample kept
    // no overhead, the whole report would be credited to the conversation and
    // the definitions would be counted again at the raw rate.
    const REPORT: usize = 8_000;
    let server = server(vec![
        text_reply_with_usage("noted", REPORT),
        text_reply("done"),
    ])
    .await;
    let mut profile = calibration_profile(&server);
    profile.tools = true;
    profile.pipeline.enabled = false;
    profile.pipeline.todos = false;
    profile.auto_compact = false;
    profile.context_tokens = Some(40_000);
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("overhead", "local", home.path(), "system")
        .unwrap();
    let agent = session_agent(&profile, home.path(), &session, 2);
    agent.submit(&mut store, &"a".repeat(20_000)).unwrap();
    let counted_conversation = raw_tokens(&store, &session);
    let first = prompt_sizes(&agent, &mut store).await[0];
    let definitions = first - counted_conversation;
    assert!(
        definitions > 1_000 && REPORT < first && REPORT * 4 >= first,
        "premise: definitions {definitions}, request {first}, report {REPORT}"
    );
    agent.submit(&mut store, &"b".repeat(2_000)).unwrap();
    let growth = raw_tokens(&store, &session) - counted_conversation;
    let fresh = session_agent(&profile, home.path(), &session, 2);
    let second = prompt_sizes(&fresh, &mut store).await[0];
    let expected = REPORT + growth;
    assert!(
        (expected..=expected + 2).contains(&second),
        "announced {second} vs calibrated {expected} (definitions {definitions})"
    );
}

#[tokio::test]
async fn the_retry_is_sized_by_the_calibrated_prompt() {
    let server = server(vec![cut_off_with_usage(FIRST_REPORT), text_reply("done")]).await;
    let mut profile = calibration_profile(&server);
    profile.auto_compact = false;
    profile.max_output_tokens = 4_000;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("retry", "local", home.path(), "system")
        .unwrap();
    let agent = session_agent(&profile, home.path(), &session, 2);
    agent.submit(&mut store, &"a".repeat(FIRST_BYTES)).unwrap();
    let budget = profile.max_output_tokens;
    // Room for the prompt, the allowance, and half as much again: by the raw
    // estimate the doubled allowance (and the headroom) does not fit, by the
    // server's count (about 7,000 tokens lighter) it does.
    let mut tight = profile.clone();
    tight.context_tokens = Some(raw_tokens(&store, &session) + budget + budget / 2 + 1_024);
    let agent = session_agent(&tight, home.path(), &session, 2);
    let mut recoveries = Vec::new();
    agent
        .run(
            &mut store,
            &mut |event| {
                if let builder_app::agent::AgentEvent::OutputRecovery {
                    budget,
                    compacting: false,
                } = event
                {
                    recoveries.push(budget);
                }
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    assert_eq!(recoveries, [budget * 2]);
    let requests = server.mock.requests.lock().unwrap();
    assert_eq!(requests[1]["max_tokens"].as_u64(), Some(budget as u64 * 2));
}
