//! End-to-end integration tests for turn-linked file `/undo` & `/rewind`,
//! backup retention/pruning, and deterministic micro-compaction before full
//! LLM summarization.

use axum::{Json, Router, routing::post};
use builder_app::agent::{Agent, AgentEvent, ApprovalMode, undo::UndoManager};
use builder_config::Profile;
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
use builder_core::domain::research::ResearchRepository;
use builder_core::domain::session::{
    FileCheckpointRepository, JournalRepository, SessionRepository,
};
use builder_provider::Endpoint;
use builder_store::{Store, ToolOutcome};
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
        context_tokens: Some(context_tokens),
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
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        workspace.clone(),
        session.clone(),
        ApprovalMode::Trust,
        Some(10),
    );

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

    // Budget: 20_000 tokens, threshold at 75% = 15_000 tokens. With research
    // on, tool definitions alone take about 10K tokens, so the trimmed request
    // sits clearly under the threshold rather than on a schema-sized edge,
    // while the untrimmed one is far over it in both modes.
    let mut profile = test_profile(&server.url, 20_000);
    profile.pipeline.enabled = research;
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(workspace_dir.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );

    store
        .append(
            &session,
            &Message::text(Role::User, "User pin: keep foo intact"),
        )
        .unwrap();

    // Seed 2 aged bulky tool rounds (~9,000 est. tokens each? Let's make ~10 KiB each = ~5K tokens each -> 10K tokens aged)
    // plus 4 small recent rounds -> raw total > 15_000 threshold, micro-compacted total well under it.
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
                AgentEvent::ContextTrimmed { before, after, .. } => {
                    assert!(after < before, "trimming reports a smaller history");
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

#[tokio::test]
async fn active_turn_evidence_triggers_real_checkpoint_instead_of_folding_live_reads() {
    // 1st server response is the LLM compaction handoff; 2nd is the final review.
    let server = start_mock_server(vec![
        text_response(
            "Factual handoff: inspected handlers.rs and routes.rs; ready to write review.",
        ),
        text_response("Here is the complete review."),
    ])
    .await;

    let home = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create(
            "active-turn-checkpoint",
            "local",
            workspace_dir.path(),
            "system prompt",
        )
        .unwrap();

    // Window 16_000, threshold 75% = 12_000 tokens.
    let profile = test_profile(&server.url, 16_000);
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(workspace_dir.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );

    // Single active user turn containing 6 rounds of bulky reads (> recent_rounds=4).
    store
        .append(&session, &Message::text(Role::User, "review pls"))
        .unwrap();
    let big_read = |path: &str| {
        let mut out = format!(
            "File: \"{path}\" · 12000 bytes\nSource-SHA256: deadbeef\nLine format: number|source.\n"
        );
        for line in 1..=140 {
            out.push_str(&format!(
                "{line:>5}|pub fn reviewed_symbol_{line}() {{ let payload = \"padding-{line:04}\"; }}\n"
            ));
        }
        out
    };
    for i in 1..=6 {
        let id = format!("read_{i}");
        let path = format!("src/file_{i}.rs");
        store
            .append(
                &session,
                &assistant_tool_call(&id, "read_file", json!({"path": path})),
            )
            .unwrap();
        store.claim_tool(&session, &id).unwrap();
        store
            .complete_tool_with_outcome(&session, &id, &big_read(&path), ToolOutcome::Succeeded)
            .unwrap();
    }

    let mut saw_auto_compact = false;
    let mut saw_compacted = false;
    let mut saw_micro_notice = false;
    agent
        .run(
            &mut store,
            &mut |event| match event {
                AgentEvent::AutoCompact { .. } => saw_auto_compact = true,
                AgentEvent::Compacted { .. } => saw_compacted = true,
                AgentEvent::ContextTrimmed { .. } => saw_micro_notice = true,
                _ => {}
            },
            &mut |_| true,
        )
        .await
        .unwrap();

    assert!(
        !saw_micro_notice,
        "micro-compaction must not silently fold non-superseded active-turn reads"
    );
    assert!(
        saw_auto_compact && saw_compacted,
        "when active-turn evidence genuinely exceeds the threshold, full LLM checkpoint compaction must run"
    );
}

#[tokio::test]
async fn a_checkpoint_measures_and_summarizes_the_history_as_the_model_sees_it() {
    let server = start_mock_server(vec![
        text_response("Factual handoff: the log was read and six files inspected."),
        text_response("Factual handoff: the log was read and six files inspected."),
        text_response("done"),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("folded", "local", workspace_dir.path(), "system prompt")
        .unwrap();
    // The threshold is 18,000 of 24,000. The log goes first and is folded; the
    // reads of the turn in progress are kept, and are over it on their own.
    let profile = test_profile(&server.url, 24_000);
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(workspace_dir.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(3),
    );
    let finished = |store: &mut Store, id: &str, name: &str, args: Value, result: String| {
        store
            .append(&session, &assistant_tool_call(id, name, args))
            .unwrap();
        store.claim_tool(&session, id).unwrap();
        store
            .complete_tool_with_outcome(&session, id, &result, ToolOutcome::Succeeded)
            .unwrap();
    };
    let log = format!(
        "exit: 0\n{0}MIDDLE_OF_THE_LOG\n{0}",
        "a line of build output\n".repeat(400)
    );
    store
        .append(&session, &Message::text(Role::User, "build it"))
        .unwrap();
    finished(&mut store, "log", "shell", json!({"command": "make"}), log);
    store
        .append(&session, &Message::text(Role::Assistant, "built"))
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "review it"))
        .unwrap();
    for i in 1..=6 {
        let path = format!("src/file_{i}.rs");
        let mut body = format!(
            "File: \"{path}\" · 7000 bytes\nSource-SHA256: deadbeef\nLine format: number|source.\n"
        );
        for line in 1..=120 {
            body.push_str(&format!(
                "{line:>5}|pub fn symbol_{line}() {{ call_{line}(); }} // pad\n"
            ));
        }
        finished(
            &mut store,
            &format!("read_{i}"),
            "read_file",
            json!({"path": path}),
            body,
        );
    }
    let (mut triggered, mut summarizing, mut compacted) = (None, None, None);
    agent
        .run(
            &mut store,
            &mut |event| match event {
                AgentEvent::AutoCompact { conversation, .. } => triggered = Some(conversation),
                AgentEvent::Compacting { before, .. } => summarizing = Some(before),
                AgentEvent::Compacted { before, .. } => compacted = Some(before),
                _ => {}
            },
            &mut |_| true,
        )
        .await
        .unwrap();
    // One size from the trigger to the end, and it is the folded one.
    assert!(triggered.is_some());
    assert_eq!(summarizing, triggered);
    assert_eq!(compacted, triggered);
    let requests = server.requests.lock().unwrap();
    let summary = requests[0]["messages"].to_string();
    assert!(summary.contains("folded shell output"), "{summary}");
    assert!(!summary.contains("MIDDLE_OF_THE_LOG"));
    // The saved history still holds the whole log.
    assert!(
        store
            .history_messages(&session)
            .unwrap()
            .iter()
            .filter_map(|m| m.content.as_deref())
            .any(|text| text.contains("MIDDLE_OF_THE_LOG"))
    );
}

#[tokio::test]
async fn agent_deduplicates_unchanged_subrange_reread_in_the_same_turn() {
    let server = start_mock_server(vec![
        tool_calls_response(&[(
            "r_wide",
            "read_file",
            json!({"path": "handlers.rs", "start_line": 1, "end_line": 80}),
        )]),
        tool_calls_response(&[(
            "r_sub",
            "read_file",
            json!({"path": "handlers.rs", "start_line": 20, "end_line": 60}),
        )]),
        tool_calls_response(&[(
            "e_change",
            "edit_file",
            json!({
                "path": "handlers.rs",
                "old": "pub fn handler_25() -> usize { /* payload-line-0025 */ 25 }",
                "new": "pub fn handler_25() -> usize { /* edited-line-0025 */ 25 }"
            }),
        )]),
        tool_calls_response(&[(
            "r_after_edit",
            "read_file",
            json!({"path": "handlers.rs", "start_line": 20, "end_line": 60}),
        )]),
        text_response("Done reviewing and editing."),
    ])
    .await;

    let home = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let mut source = String::new();
    for line in 1..=80 {
        source.push_str(&format!(
            "pub fn handler_{line}() -> usize {{ /* payload-line-{line:04} */ {line} }}\n"
        ));
    }
    std::fs::write(workspace_dir.path().join("handlers.rs"), &source).unwrap();

    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("dedup-e2e", "local", workspace_dir.path(), "system prompt")
        .unwrap();
    let profile = test_profile(&server.url, 64_000);
    let agent = Agent::new(
        Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(workspace_dir.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(10),
    );

    agent
        .submit(&mut store, "Inspect and update handlers.rs")
        .unwrap();
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    let messages = store.messages(&session).unwrap();
    let tool_body = |id: &str| {
        messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id))
            .and_then(|m| m.content.as_deref())
            .unwrap()
    };

    assert!(tool_body("r_wide").contains("Source-SHA256:"));
    assert!(
        tool_body("r_sub")
            .contains("Already in context: handlers.rs (lines 20-60, covered by lines 1-80)"),
        "redundant sub-range re-read should return a compact pointer, got: {}",
        tool_body("r_sub")
    );
    assert!(
        tool_body("r_after_edit").contains("edited-line-0025"),
        "read after edit must return fresh verbatim source, got: {}",
        tool_body("r_after_edit")
    );
}

#[tokio::test]
async fn clear_mask_watermark_removes_superseded_read_tombstones_after_undo() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("wm", "local", dir.path(), "sys").unwrap();

    // Simulate a pinned superseded-read mask on an earlier read call.
    let agent = Agent::new(
        Endpoint::new(Profile::default()).unwrap(),
        Profile::default(),
        workspace,
        session.clone(),
        ApprovalMode::ReadOnly,
        None,
    );
    let mut msgs = vec![
        Message::text(Role::User, "turn 1"),
        Message {
            role: Role::Assistant,
            content: None,
            reasoning: None,
            provider_state: None,
            images: Vec::new(),
            tool_calls: vec![ToolCall {
                id: "r1".into(),
                kind: "function".into(),
                function: Function {
                    name: "read_file".into(),
                    arguments: json!({"path": "lib.rs"}).to_string(),
                },
            }],
            tool_call_id: None,
        },
        Message {
            role: Role::Tool,
            content: Some("lib.rs\nSource-SHA256: abc\n    1|pub fn v() -> u32 { 1 }\n".repeat(10)),
            reasoning: None,
            provider_state: None,
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some("r1".into()),
        },
        Message {
            role: Role::Assistant,
            content: None,
            reasoning: None,
            provider_state: None,
            images: Vec::new(),
            tool_calls: vec![ToolCall {
                id: "e1".into(),
                kind: "function".into(),
                function: Function {
                    name: "edit_file".into(),
                    arguments: json!({"path": "lib.rs", "old": "1", "new": "2"}).to_string(),
                },
            }],
            tool_call_id: None,
        },
        Message {
            role: Role::Tool,
            content: Some("Edited lib.rs".into()),
            reasoning: None,
            provider_state: None,
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some("e1".into()),
        },
    ];
    for i in 0..5 {
        msgs.push(Message::text(Role::Assistant, format!("step {i}")));
    }
    let outcomes = std::collections::HashMap::from([
        ("r1".to_owned(), ToolOutcome::Succeeded),
        ("e1".to_owned(), ToolOutcome::Changed),
    ]);
    let mut outbound = msgs.clone();
    agent.mask_watermark.lock().unwrap().plan_and_pin_batch(
        &msgs,
        &mut outbound,
        &std::collections::HashMap::new(),
        &outcomes,
        100,
    );
    assert!(
        !agent.mask_watermark.lock().unwrap().is_empty(),
        "r1 should be pinned as a superseded read"
    );

    // Clearing the watermark on /undo removes the tombstone so r1 is readable again.
    agent.clear_mask_watermark();
    assert!(agent.mask_watermark.lock().unwrap().is_empty());
    let mut after_undo = vec![msgs[0].clone(), msgs[1].clone(), msgs[2].clone()];
    assert_eq!(
        agent.mask_watermark.lock().unwrap().apply(&mut after_undo),
        0
    );
    assert!(
        after_undo[2]
            .content
            .as_deref()
            .unwrap()
            .contains("pub fn v() -> u32 { 1 }")
    );
}
