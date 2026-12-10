//! End-to-end integration tests for turn-linked file `/undo` & `/rewind`,
//! backup retention/pruning, and deterministic micro-compaction before full
//! LLM summarization.

use axum::{Json, Router, routing::post};
use builder::agent::{Agent, AgentEvent, ApprovalMode, undo::UndoManager};
use builder_core::{
    config::Profile,
    protocol::{Function, Message, Role, ToolCall},
    store::{Store, ToolOutcome},
};
use builder_provider::Endpoint;
use builder_tools::{BackupRetentionPolicy, Workspace};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

struct MockServer {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_mock_server(responses: Vec<Value>) -> MockServer {
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let q_clone = queue.clone();
    let r_clone = requests.clone();

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let queue = q_clone.clone();
            let requests = r_clone.clone();
            async move {
                requests.lock().unwrap().push(body);
                let reply = queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| text_response("fallback"));
                Json(reply)
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    MockServer {
        url,
        requests,
        handle,
    }
}

fn text_response(content: &str) -> Value {
    json!({
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": content },
            "finish_reason": "stop"
        }]
    })
}

fn tool_calls_response(calls: &[(&str, &str, Value)]) -> Value {
    let list: Vec<Value> = calls
        .iter()
        .map(|(id, name, args)| {
            json!({
                "id": id,
                "type": "function",
                "function": { "name": name, "arguments": args.to_string() }
            })
        })
        .collect();
    json!({
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": null, "tool_calls": list },
            "finish_reason": "tool_calls"
        }]
    })
}

fn test_profile(url: &str, context_tokens: usize) -> Profile {
    let mut profile = Profile {
        base_url: url.into(),
        model: "test-model".into(),
        stream: false,
        context_tokens,
        max_output_tokens: 1024,
        auto_compact: true,
        compact_at_percent: 75,
        ..Profile::default()
    };
    profile.pipeline.enabled = false;
    profile.pipeline.code_index = false;
    profile.pipeline.todos = false;
    profile.pipeline.planning = false;
    profile.pipeline.phase_routing = false;
    profile
}

#[tokio::test]
async fn agent_turn_linked_checkpoints_support_undo_rewind_and_backup_pruning() {
    let server = start_mock_server(vec![
        // Turn 1: read lib.rs -> edit lib.rs -> multi_edit lib.rs -> write created.txt -> finish
        tool_calls_response(&[("t1_read", "read_file", json!({"path": "lib.rs"}))]),
        tool_calls_response(&[(
            "t1_edit",
            "edit_file",
            json!({"path": "lib.rs", "old": "alpha", "new": "beta"}),
        )]),
        tool_calls_response(&[
            (
                "t1_multi",
                "multi_edit",
                json!({
                    "path": "lib.rs",
                    "edits": [
                        {"old": "beta", "new": "gamma"},
                        {"old": "one", "new": "two"}
                    ]
                }),
            ),
            (
                "t1_create",
                "write_file",
                json!({"path": "sub/created.txt", "content": "brand new file\n"}),
            ),
        ]),
        text_response("Turn 1 complete."),
        // Turn 2: apply_patch to lib.rs -> finish
        tool_calls_response(&[(
            "t2_patch",
            "apply_patch",
            json!({
                "path": "lib.rs",
                "edits": [{
                    "start_line": 1,
                    "end_line": 1,
                    "new_text": "delta",
                    "expected_old": "gamma"
                }]
            }),
        )]),
        text_response("Turn 2 complete."),
    ])
    .await;

    let home = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(workspace_dir.path().join("lib.rs"), "alpha\none\n").unwrap();

    let workspace = Workspace::unenforced(workspace_dir.path())
        .unwrap()
        .with_backup_policy(BackupRetentionPolicy {
            max_count: 2,
            max_bytes: 1024 * 1024,
        });
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("undo-e2e", "local", workspace_dir.path(), "system")
        .unwrap();
    let profile = test_profile(&server.url, 64_000);
    let agent = Agent {
        extensions: None,
        provider: Endpoint::new(profile.clone()).unwrap(),
        memory: None,
        profile,
        workspace: workspace.clone(),
        session: session.clone(),
        approval: ApprovalMode::Trust,
        max_rounds: Some(10),
        utility: None,
        notes_shown: Default::default(),
    };

    // Execute Turn 1.
    agent
        .submit(&mut store, "Transform lib.rs and add file")
        .unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace_dir.path().join("lib.rs")).unwrap(),
        "gamma\ntwo\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace_dir.path().join("sub/created.txt")).unwrap(),
        "brand new file\n"
    );

    // Execute Turn 2.
    agent
        .submit(&mut store, "Patch first line to delta")
        .unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace_dir.path().join("lib.rs")).unwrap(),
        "delta\ntwo\n"
    );

    // Verify only 2 backups remain (bounded by max_count=2): the unreferenced
    // intermediate Turn 1 multi_edit backup was pruned while the 2 turn-linked
    // checkpoint backups (Turn 1 earliest + Turn 2 earliest) survived!
    let backup_dir = workspace_dir.path().join(".builder/backups");
    let backup_files: Vec<_> = std::fs::read_dir(&backup_dir)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert_eq!(
        backup_files.len(),
        2,
        "unreferenced intermediate backup should be pruned to max_count=2"
    );

    // Undo 2 turns at once: lib.rs must return all the way to "alpha\none\n"
    // and sub/created.txt must be deleted!
    let outcome = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 2, true, false)
        .unwrap();
    assert_eq!(outcome.turns_undone, 2);
    assert_eq!(outcome.prompt, "Transform lib.rs and add file");
    assert_eq!(outcome.files.restored, vec!["lib.rs"]);
    assert_eq!(outcome.files.deleted, vec!["sub/created.txt"]);
    assert!(outcome.files.warnings.is_empty());

    assert_eq!(
        std::fs::read_to_string(workspace_dir.path().join("lib.rs")).unwrap(),
        "alpha\none\n"
    );
    assert!(!workspace_dir.path().join("sub/created.txt").exists());
    assert!(
        store
            .turn_file_checkpoints_for_session(&session)
            .unwrap()
            .is_empty()
    );
}

fn assistant_tool_call(id: &str, name: &str, args: Value) -> Message {
    let mut msg = Message::text(Role::Assistant, "");
    msg.tool_calls.push(ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: Function {
            name: name.into(),
            arguments: args.to_string(),
        },
    });
    msg
}

#[tokio::test]
async fn micro_compaction_avoids_full_llm_compaction_and_keeps_sqlite_history_lossless() {
    micro_compaction_scenario(true).await;
}

/// Without the `research` tool the folded output must not promise one.
#[tokio::test]
async fn micro_compaction_names_no_tool_when_history_read_is_not_offered() {
    micro_compaction_scenario(false).await;
}

async fn micro_compaction_scenario(research: bool) {
    // Only 1 response needed because micro-compaction prevents full LLM summarization!
    let server = start_mock_server(vec![text_response("Final verified answer.")]).await;

    let home = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("micro-e2e", "local", workspace_dir.path(), "system prompt")
        .unwrap();

    // Budget: 16_000 tokens, threshold at 75% = 12_000 tokens.
    let mut profile = test_profile(&server.url, 16_000);
    profile.pipeline.enabled = research;
    let agent = Agent {
        extensions: None,
        provider: Endpoint::new(profile.clone()).unwrap(),
        memory: None,
        profile,
        workspace: Workspace::unenforced(workspace_dir.path()).unwrap(),
        session: session.clone(),
        approval: ApprovalMode::Trust,
        max_rounds: Some(3),
        utility: None,
        notes_shown: Default::default(),
    };

    store
        .append(
            &session,
            &Message::text(Role::User, "User pin: keep foo intact"),
        )
        .unwrap();

    // Seed 2 aged bulky tool rounds (~9,000 est. tokens each? Let's make ~10 KiB each = ~5K tokens each -> 10K tokens aged)
    // plus 4 small recent rounds -> raw total > 12_000 threshold, micro-compacted total << 12_000!
    let aged_body_1 = format!(
        "AGED_HEAD_1\n{}AGED_TAIL_1\n",
        "verbose cargo test output line for round one padding\n".repeat(260)
    );
    let aged_body_2 = format!(
        "AGED_HEAD_2\n{}AGED_TAIL_2\n",
        "verbose cargo test output line for round two padding\n".repeat(260)
    );

    for (id, body) in [("aged_1", &aged_body_1), ("aged_2", &aged_body_2)] {
        store
            .append(
                &session,
                &assistant_tool_call(id, "shell", json!({"command": "cargo test"})),
            )
            .unwrap();
        store.claim_tool(&session, id).unwrap();
        store
            .complete_tool_with_outcome(&session, id, body, ToolOutcome::Succeeded)
            .unwrap();
    }

    for i in 1..=4 {
        let id = format!("recent_{i}");
        store
            .append(
                &session,
                &assistant_tool_call(&id, "shell", json!({"command": format!("echo {i}")})),
            )
            .unwrap();
        store.claim_tool(&session, &id).unwrap();
        store
            .complete_tool(&session, &id, &format!("recent output {i}"))
            .unwrap();
    }

    store
        .append(&session, &Message::text(Role::User, "Summarize status now"))
        .unwrap();

    let seqs = store.tool_result_seqs(&session).unwrap();
    let aged_1_seq = seqs["aged_1"];

    let mut full_compacted = false;
    let mut saw_micro_notice = false;
    agent
        .run(
            &mut store,
            &mut |event| match event {
                AgentEvent::Compacted { .. } | AgentEvent::AutoCompact { .. } => {
                    full_compacted = true;
                }
                AgentEvent::MemoryNotice(note) if note.contains("Micro-compacted") => {
                    saw_micro_notice = true;
                }
                _ => {}
            },
            &mut |_| true,
        )
        .await
        .unwrap();

    assert!(saw_micro_notice, "expected micro-compaction notice");
    assert!(
        !full_compacted,
        "full LLM compaction should NOT run when micro-compaction frees enough budget"
    );

    // Exactly 1 LLM request was made (zero LLM compaction calls!).
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let outbound = requests[0]["messages"].as_array().unwrap();
    let aged_outbound = outbound
        .iter()
        .find(|m| m["tool_call_id"] == "aged_1")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(aged_outbound.contains("AGED_HEAD_1"));
    assert!(aged_outbound.contains("AGED_TAIL_1"));
    if research {
        assert!(aged_outbound.contains(&format!(
            "research tool with request {{\"operation\":\"history_read\",\"seq\":{aged_1_seq},\"offset\":0}}"
        )));
    } else {
        assert!(!aged_outbound.contains("history_read"), "{aged_outbound}");
        assert!(aged_outbound.contains("saved history"), "{aged_outbound}");
    }

    // Recent rounds stay verbatim in outbound request.
    let recent_outbound = outbound
        .iter()
        .find(|m| m["tool_call_id"] == "recent_4")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert_eq!(recent_outbound, "recent output 4");

    // SQLite journal remains 100% lossless via history_read (`evidence_page`).
    let page = store.evidence_page(&session, aged_1_seq, 0).unwrap();
    assert!(
        page["original_json_page"]
            .as_str()
            .unwrap()
            .contains("verbose cargo test output line for round one padding")
    );
}
