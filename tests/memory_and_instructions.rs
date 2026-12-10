//! End-to-end integration tests for:
//! 1. Canonical instruction & rule hierarchy + KV-cache prefix stability
//! 2. Episodic memory extraction (file reads, user corrections, shell failure→fix,
//!    relevance-ranked 24-note existing context window)
//! 3. Deterministic memory consolidation, deduplication & staleness decay
//! 4. Idle KV-cache & `llama-gate` model-swap guard

use axum::{
    Json, Router,
    routing::{get, post},
};
use builder::{
    agent::{Agent, AgentEvent, ApprovalMode, RUNTIME_CONTEXT_HEADER, SYSTEM},
    instructions::InstructionLoader,
    memory::{
        ConsolidationPolicy, EXTRACTION_EXISTING_NOTES_LIMIT, MemoryRuntime,
        check_idle_extraction_guard, consolidate_memories_at, resolve_extraction_profile,
    },
};
use builder_core::{
    config::{Api, Config, Profile},
    memory::{Evidence, EvidenceKind, Memory, MemoryKind, digest},
    protocol::{Function, Message, Role, ToolCall},
    store::Store,
};
use builder_provider::{Endpoint, Event, Provider};
use builder_tools::{Action, Workspace};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use std::sync::Mutex;

struct ScriptedProvider {
    replies: Mutex<Vec<Message>>,
    requests: Mutex<Vec<Vec<Message>>>,
}

impl ScriptedProvider {
    fn new(replies: Vec<Message>) -> Self {
        Self {
            replies: Mutex::new(replies),
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl Provider for ScriptedProvider {
    async fn complete(
        &self,
        messages: &[Message],
        _: &[Value],
        _: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        self.requests.lock().unwrap().push(messages.to_vec());
        let mut replies = self.replies.lock().unwrap();
        anyhow::ensure!(!replies.is_empty(), "unexpected model call");
        Ok(replies.remove(0))
    }
}

fn record_read(store: &mut Store, session: &str, call_id: &str, path: &str, output: &str) {
    let mut call = Message::text(Role::Assistant, "");
    call.tool_calls.push(ToolCall {
        id: call_id.into(),
        kind: "function".into(),
        function: Function {
            name: "read_file".into(),
            arguments: json!({"path": path}).to_string(),
        },
    });
    store.append(session, &call).unwrap();
    store.claim_tool(session, call_id).unwrap();
    store.complete_tool(session, call_id, output).unwrap();
}

fn record_shell(store: &mut Store, session: &str, call_id: &str, command: &str, output: &str) {
    let mut call = Message::text(Role::Assistant, "");
    call.tool_calls.push(ToolCall {
        id: call_id.into(),
        kind: "function".into(),
        function: Function {
            name: "shell".into(),
            arguments: json!({"command": command}).to_string(),
        },
    });
    store.append(session, &call).unwrap();
    store.claim_tool(session, call_id).unwrap();
    store.complete_tool(session, call_id, output).unwrap();
}

#[tokio::test]
async fn instruction_hierarchy_preserves_static_kv_prefix_and_injects_dynamic_rules_in_trailing_context()
 {
    let config_home = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();

    // 1. Static layer: user-global + root AGENTS.md + CLAUDE.md + .builder/AGENTS.md
    std::fs::write(
        config_home.path().join("AGENTS.md"),
        "USER_GLOBAL_RULE: prefer small cohesive commits.",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join("AGENTS.md"),
        "WORKSPACE_ROOT_AGENTS: run cargo fmt before review.",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join("CLAUDE.md"),
        "WORKSPACE_ROOT_CLAUDE: keep modules orthogonal.",
    )
    .unwrap();
    std::fs::create_dir_all(workspace_dir.path().join(".builder/rules")).unwrap();
    std::fs::write(
        workspace_dir.path().join(".builder/AGENTS.md"),
        "DOT_BUILDER_AGENTS: respect KV cache invariants.",
    )
    .unwrap();

    // 2. Dynamic layer: nested subdir AGENTS.md + CLAUDE.md + glob-matched rules
    std::fs::create_dir_all(workspace_dir.path().join("crates/engine/src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("crates/AGENTS.md"),
        "SUBDIR_CRATES_AGENTS: workspace crates forbid unsafe.",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join("crates/engine/CLAUDE.md"),
        "SUBDIR_ENGINE_CLAUDE: never panic in engine hot path.",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join("crates/engine/src/lib.rs"),
        "pub fn tick() -> u64 { 42 }\n",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join(".builder/rules/rust-engine.md"),
        "---\nglobs:\n  - \"crates/engine/**/*.rs\"\n---\nGLOB_RULE_ENGINE: emit structured metrics on every tick.",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join(".builder/rules/docs-only.md"),
        "---\npaths: [\"docs/**/*.md\"]\n---\nGLOB_RULE_DOCS: use active voice.",
    )
    .unwrap();

    let workspace = Workspace::unenforced(workspace_dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();

    let mut system = format!("{SYSTEM}\n\nWorkspace: {}", workspace.root().display());
    InstructionLoader::new(workspace.root(), Some(config_home.path()))
        .append_static_instructions(&mut system);

    assert!(system.contains("USER_GLOBAL_RULE"));
    assert!(system.contains("WORKSPACE_ROOT_AGENTS"));
    assert!(system.contains("WORKSPACE_ROOT_CLAUDE"));
    assert!(system.contains("DOT_BUILDER_AGENTS"));
    assert!(!system.contains("SUBDIR_CRATES_AGENTS"));
    assert!(!system.contains("GLOB_RULE_ENGINE"));

    let session = store
        .create("instructions test", "local", workspace.root(), &system)
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "Read crates/engine/src/lib.rs and explain it."),
        )
        .unwrap();

    // Round 1: model issues read_file on crates/engine/src/lib.rs
    // Round 2: model returns final answer
    let mut round1_reply = Message::text(Role::Assistant, "");
    round1_reply.tool_calls.push(ToolCall {
        id: "read_engine".into(),
        kind: "function".into(),
        function: Function {
            name: "read_file".into(),
            arguments: json!({"path": "crates/engine/src/lib.rs"}).to_string(),
        },
    });
    let round2_reply = Message::text(Role::Assistant, "tick returns 42.");

    let agent = Agent {
        extensions: None,
        provider: ScriptedProvider::new(vec![round1_reply, round2_reply]),
        memory: None,
        profile: Profile::default(),
        workspace,
        session,
        approval: ApprovalMode::ReadOnly,
        max_rounds: Some(4),
        utility: None,
        notes_shown: Default::default(),
    };

    agent
        .run(&mut store, &mut |_| {}, &mut |_| false)
        .await
        .unwrap();

    let requests = agent.provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);

    // KV-cache prefix invariant: system prompt (messages[0]) must stay 100% byte-identical across rounds!
    assert_eq!(requests[0][0], requests[1][0]);

    // Round 1 had no touched files yet -> no subdir or engine glob rules.
    let round1_trailing = requests[0]
        .iter()
        .find(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.starts_with(RUNTIME_CONTEXT_HEADER))
        })
        .and_then(|m| m.content.as_deref())
        .unwrap_or("");
    assert!(!round1_trailing.contains("SUBDIR_ENGINE_CLAUDE"));
    assert!(!round1_trailing.contains("GLOB_RULE_ENGINE"));

    // Round 2 touched crates/engine/src/lib.rs -> subdir AGENTS.md, CLAUDE.md, and matching glob rule
    // MUST be injected in the trailing runtime_context (NOT in messages[0]!).
    let round2_trailing = requests[1]
        .last()
        .and_then(|m| m.content.as_deref())
        .expect("round 2 trailing runtime context");
    assert!(round2_trailing.starts_with(RUNTIME_CONTEXT_HEADER));
    assert!(round2_trailing.contains("SUBDIR_CRATES_AGENTS"));
    assert!(round2_trailing.contains("SUBDIR_ENGINE_CLAUDE"));
    assert!(round2_trailing.contains("GLOB_RULE_ENGINE"));
    assert!(!round2_trailing.contains("GLOB_RULE_DOCS"));
}

#[tokio::test]
async fn episodic_extraction_learns_from_user_corrections_shell_fixes_and_ranks_24_existing_notes()
{
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("build.rs"), "fn main() {}\n").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let session = store
        .create("episodic", "local", workspace.root(), SYSTEM)
        .unwrap();

    // Seed 30 existing fresh notes to verify the extractor receives up to 24 (not 8).
    let scope = MemoryRuntime::scope(&workspace);
    store
        .append(&session, &Message::text(Role::User, "initial seed"))
        .unwrap();
    let seed_read = workspace
        .execute(&Action::ReadFile {
            path: "build.rs".into(),
            start_line: None,
            end_line: None,
        })
        .await
        .unwrap();
    record_read(&mut store, &session, "seed_read", "build.rs", &seed_read);
    let seed_seq = store.memory_latest_seq(&session).unwrap();
    let seed_ev = Evidence {
        session: session.clone(),
        seq: seed_seq,
        call_id: "seed_read".into(),
        path: "build.rs".into(),
        hash: workspace.source_hash("build.rs").unwrap(),
        kind: EvidenceKind::FileRead,
    };
    for idx in 0..30 {
        store
            .memory_put(
                &scope,
                0,
                Memory {
                    key: format!("existing_note_{idx:02}"),
                    revision: 0,
                    kind: MemoryKind::Finding,
                    text: format!("existing workspace note number {idx}"),
                    evidence: vec![seed_ev.clone()],
                    origin_session: session.clone(),
                    origin_seq: seed_seq,
                    created_at: String::new(),
                    pinned: false,
                    confidence: Some(0.8),
                    last_verified_at: None,
                },
            )
            .unwrap();
    }
    // Advance extraction cursor past the seed read so ONLY the user correction + shell fix are new!
    store.memory_extraction_done(&session, seed_seq).unwrap();

    // 1. Explicit user correction (no file read in this turn!).
    store
        .append(
            &session,
            &Message::text(
                Role::User,
                "Always pass --all-features when running cargo test in this repository.",
            ),
        )
        .unwrap();
    let user_corr_seq = store.memory_latest_seq(&session).unwrap();

    // 2. Shell failure paired with subsequent passing fix.
    record_shell(
        &mut store,
        &session,
        "sh_fail",
        "cargo test",
        "ERROR: Command exited with status 101.\nerror: feature `sqlite` required",
    );
    record_shell(
        &mut store,
        &session,
        "sh_pass",
        "cargo test --all-features",
        "exit: exit status: 0\nstdout:\ntest result: ok. 12 passed",
    );

    let extractor_reply = Message::text(
        Role::Assistant,
        json!({
            "findings": [
                {
                    "key": "pref_all_features",
                    "text": "User requires passing --all-features to cargo test.",
                    "evidence_call_ids": [format!("user:{user_corr_seq}")]
                },
                {
                    "key": "working_test_cmd",
                    "text": "cargo test fails without sqlite feature; run `cargo test --all-features`.",
                    "evidence_call_ids": ["sh_pass"]
                }
            ],
            "next_action": "no remaining action observed",
            "questions": []
        })
        .to_string(),
    );

    let provider = ScriptedProvider::new(vec![extractor_reply]);
    let memory = MemoryRuntime::lexical();
    let extracted = memory
        .extract(
            &provider,
            &mut store,
            &session,
            &workspace,
            false,
            (&window(65536), &mut |_| {}),
        )
        .await
        .unwrap();
    assert!(extracted);

    // Verify extractor prompt payload carried 24 existing notes + user_corrections + shell_resolutions!
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let payload: Value =
            serde_json::from_str(requests[0][1].content.as_deref().unwrap()).unwrap();
        assert_eq!(
            payload["existing_findings"].as_array().unwrap().len(),
            EXTRACTION_EXISTING_NOTES_LIMIT
        );
        assert_eq!(payload["user_corrections"].as_array().unwrap().len(), 1);
        assert_eq!(payload["shell_resolutions"].as_array().unwrap().len(), 1);
        assert_eq!(
            payload["shell_resolutions"][0]["failed_command"],
            "cargo test"
        );
        assert_eq!(
            payload["shell_resolutions"][0]["passed_command"],
            "cargo test --all-features"
        );
    }

    // Verify stored notes have proper EvidenceKind, pinning, and freshness!
    let pref = store
        .memory_get(&scope, "pref_all_features", None)
        .unwrap()
        .expect("user correction memory saved");
    assert!(pref.pinned);
    assert_eq!(pref.evidence[0].kind, EvidenceKind::UserCorrection);

    let shell_note = store
        .memory_get(&scope, "working_test_cmd", None)
        .unwrap()
        .expect("shell resolution memory saved");
    assert_eq!(shell_note.evidence[0].kind, EvidenceKind::ShellResolution);
    assert_eq!(shell_note.confidence, Some(0.85));

    // Searching retrieves both newly extracted notes as fresh.
    let search = memory
        .search(&store, &workspace, "cargo test all-features")
        .await
        .unwrap()
        .to_string();
    assert!(search.contains("pref_all_features"), "{search}");
    assert!(search.contains("working_test_cmd"), "{search}");
}

/// Every workspace served by one process reports its own instruction warning,
/// once per run however many rounds the run takes.
#[tokio::test]
async fn instruction_warnings_are_reported_once_per_run_in_every_workspace() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    for _ in 0..2 {
        let workspace_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace_dir.path().join(".builder/rules")).unwrap();
        std::fs::write(
            workspace_dir.path().join(".builder/rules/broken.md"),
            "no frontmatter at all",
        )
        .unwrap();
        std::fs::write(workspace_dir.path().join("a.txt"), "a\n").unwrap();
        let workspace = Workspace::unenforced(workspace_dir.path()).unwrap();
        let session = store
            .create("warnings", "local", workspace.root(), SYSTEM)
            .unwrap();
        store
            .append(&session, &Message::text(Role::User, "Read a.txt."))
            .unwrap();
        let mut read = Message::text(Role::Assistant, "");
        read.tool_calls.push(ToolCall {
            id: "read_a".into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: json!({"path": "a.txt"}).to_string(),
            },
        });
        let agent = Agent {
            extensions: None,
            provider: ScriptedProvider::new(vec![read, Message::text(Role::Assistant, "Done.")]),
            memory: None,
            profile: Profile::default(),
            workspace,
            session,
            approval: ApprovalMode::ReadOnly,
            max_rounds: Some(4),
            utility: None,
            notes_shown: Default::default(),
        };
        let mut notices = Vec::new();
        agent
            .run(
                &mut store,
                &mut |event| {
                    if let AgentEvent::MemoryNotice(text) = event {
                        notices.push(text);
                    }
                },
                &mut |_| false,
            )
            .await
            .unwrap();
        assert_eq!(agent.provider.requests.lock().unwrap().len(), 2);
        let broken: Vec<_> = notices.iter().filter(|n| n.contains("broken.md")).collect();
        assert_eq!(broken.len(), 1, "{notices:?}");
    }
}

#[test]
fn consolidation_deduplicates_decays_stale_notes_enforces_cap_and_preserves_pins() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "pub fn init() {}\n").unwrap();
    std::fs::write(dir.path().join("old.rs"), "pub fn legacy() {}\n").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let session = store
        .create("consolidation", "local", workspace.root(), SYSTEM)
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "Never bypass SQLite WAL mode."),
        )
        .unwrap();
    let seq = store.memory_latest_seq(&session).unwrap();
    let scope = MemoryRuntime::scope(&workspace);

    let lib_ev = Evidence {
        session: session.clone(),
        seq,
        call_id: "r_lib".into(),
        path: "lib.rs".into(),
        hash: workspace.source_hash("lib.rs").unwrap(),
        kind: EvidenceKind::FileRead,
    };
    let old_ev = Evidence {
        session: session.clone(),
        seq,
        call_id: "r_old".into(),
        path: "old.rs".into(),
        hash: workspace.source_hash("old.rs").unwrap(),
        kind: EvidenceKind::FileRead,
    };
    let pin_ev = Evidence {
        session: session.clone(),
        seq,
        call_id: format!("user:{seq}"),
        path: "@user_correction".into(),
        hash: digest(b"Never bypass SQLite WAL mode."),
        kind: EvidenceKind::UserCorrection,
    };

    // Pinned user correction (must never be pruned).
    store
        .memory_put(
            &scope,
            0,
            Memory {
                key: "wal_pin".into(),
                revision: 0,
                kind: MemoryKind::Finding,
                text: "Never bypass SQLite WAL mode.".into(),
                evidence: vec![pin_ev],
                origin_session: session.clone(),
                origin_seq: seq,
                created_at: String::new(),
                pinned: true,
                confidence: Some(1.0),
                last_verified_at: None,
            },
        )
        .unwrap();

    // Two near-duplicates -> should merge into 1.
    for (key, text, conf) in [
        (
            "init_entry",
            "lib.rs defines pub fn init() as workspace startup entry point",
            0.9,
        ),
        (
            "init_entry_dup",
            "lib.rs defines pub fn init() as workspace startup entry point!",
            0.6,
        ),
    ] {
        store
            .memory_put(
                &scope,
                0,
                Memory {
                    key: key.into(),
                    revision: 0,
                    kind: MemoryKind::Finding,
                    text: text.into(),
                    evidence: vec![lib_ev.clone()],
                    origin_session: session.clone(),
                    origin_seq: seq,
                    created_at: String::new(),
                    pinned: false,
                    confidence: Some(conf),
                    last_verified_at: None,
                },
            )
            .unwrap();
    }

    // Stale note whose backing file changes -> should be pruned.
    store
        .memory_put(
            &scope,
            0,
            Memory {
                key: "stale_legacy".into(),
                revision: 0,
                kind: MemoryKind::Finding,
                text: "old.rs contains legacy routine".into(),
                evidence: vec![old_ev],
                origin_session: session.clone(),
                origin_seq: seq,
                created_at: String::new(),
                pinned: false,
                confidence: Some(0.6),
                last_verified_at: None,
            },
        )
        .unwrap();
    std::fs::write(dir.path().join("old.rs"), "pub fn v2() {}\n").unwrap();

    // Add 4 extra distinct fresh notes and enforce a tight capacity ceiling (max_active_notes = 4).
    for idx in 0..4 {
        store
            .memory_put(
                &scope,
                0,
                Memory {
                    key: format!("distinct_topic_{idx}"),
                    revision: 0,
                    kind: MemoryKind::Finding,
                    text: format!("alpha_{idx} beta_{idx} gamma_{idx} unique subsystem fact"),
                    evidence: vec![lib_ev.clone()],
                    origin_session: session.clone(),
                    origin_seq: seq,
                    created_at: String::new(),
                    pinned: false,
                    confidence: Some(0.6 + (idx as f32) * 0.05),
                    last_verified_at: None,
                },
            )
            .unwrap();
    }

    let policy = ConsolidationPolicy {
        max_active_notes: 4,
        ..ConsolidationPolicy::default()
    };
    // Ten days on: past the 7-day stale-file TTL, which is what lets `stale_legacy` go.
    let report = consolidate_memories_at(
        &mut store,
        &workspace,
        Utc::now() + Duration::days(10),
        &policy,
    )
    .unwrap();
    assert_eq!(report.merged_duplicates, 1);
    assert_eq!(report.pruned_stale, 1);
    assert_eq!(report.pruned_capacity, 2);
    assert_eq!(report.preserved_pins, 1);

    let remaining = store.memory_list(&scope).unwrap();
    assert_eq!(remaining.len(), 4);
    assert!(remaining.iter().any(|m| m.key == "wal_pin"));
    assert!(remaining.iter().any(|m| m.key == "init_entry"));
    assert!(!remaining.iter().any(|m| m.key == "init_entry_dup"));
    assert!(!remaining.iter().any(|m| m.key == "stale_legacy"));
}

#[tokio::test]
async fn idle_kv_cache_and_gate_swap_guard_blocks_unsafe_and_permits_safe_endpoints() {
    // 1. Single-slot llama.cpp `/props` -> Defer
    let single_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let single_url = format!("http://{}/v1", single_listener.local_addr().unwrap());
    let single_app =
        Router::new().route("/props", get(|| async { Json(json!({"total_slots": 1})) }));
    let single_server =
        tokio::spawn(async move { axum::serve(single_listener, single_app).await.unwrap() });
    let single_profile = Profile {
        base_url: single_url,
        model: "qwen4-27b".into(),
        ..Default::default()
    };
    let single_endpoint = Endpoint::new(single_profile.clone()).unwrap();
    let decision = check_idle_extraction_guard(&single_endpoint, &single_profile, false).await;
    assert!(!decision.should_extract(), "{decision:?}");
    single_server.abort();

    // 2. Multi-slot llama-gate with matching model -> Allow; mismatched model -> Defer
    let gate_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gate_url = format!("http://{}/v1", gate_listener.local_addr().unwrap());
    let gate_app = Router::new()
        .route(
            "/gate/status",
            get(|| async {
                Json(json!({
                    "switcher": {
                        "active_model": "qwen4-35b-a3b",
                        "switching_to": null,
                        "models": ["qwen4-27b", "qwen4-35b-a3b"]
                    },
                    "backends": [{
                        "id": 1,
                        "up": true,
                        "reported_model": "qwen4-35b-a3b",
                        "slots": [{"id": 0}, {"id": 1}],
                        "layout": {"per_slot": 131072}
                    }]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async { Json(json!({"choices":[]})) }),
        );
    let gate_server =
        tokio::spawn(async move { axum::serve(gate_listener, gate_app).await.unwrap() });

    let matching_profile = Profile {
        base_url: gate_url.clone(),
        model: "qwen4-35b-a3b".into(),
        ..Default::default()
    };
    let matching_ep = Endpoint::new(matching_profile.clone()).unwrap();
    assert!(
        check_idle_extraction_guard(&matching_ep, &matching_profile, false)
            .await
            .should_extract()
    );

    let mismatched_profile = Profile {
        base_url: gate_url,
        model: "qwen4-27b".into(),
        ..Default::default()
    };
    let mismatched_ep = Endpoint::new(mismatched_profile.clone()).unwrap();
    assert!(
        !check_idle_extraction_guard(&mismatched_ep, &mismatched_profile, false)
            .await
            .should_extract()
    );
    gate_server.abort();

    // 3. Cloud Anthropic & dedicated extraction_profile -> Allow
    let cloud_profile = Profile {
        api: Api::Anthropic,
        base_url: builder_core::config::ANTHROPIC_BASE_URL.into(),
        model: "claude-sonnet-4-5".into(),
        api_key: Some(builder_core::config::Secret::Literal(
            "test-anthropic-key".into(),
        )),
        ..Default::default()
    };
    let mut config = Config::default();
    config
        .profiles
        .insert("claude".into(), cloud_profile.clone());
    config.memory.extraction_profile = Some("claude".into());
    let (resolved, separate_endpoint) =
        resolve_extraction_profile(&config, &single_profile, &single_profile).unwrap();
    assert!(separate_endpoint);
    assert_eq!(resolved.model, "claude-sonnet-4-5");
    let cloud_ep = Endpoint::new(resolved.clone()).unwrap();
    assert!(
        check_idle_extraction_guard(&cloud_ep, resolved, separate_endpoint)
            .await
            .should_extract()
    );
}

fn window(context_tokens: usize) -> Profile {
    Profile {
        context_tokens,
        ..Profile::default()
    }
}
