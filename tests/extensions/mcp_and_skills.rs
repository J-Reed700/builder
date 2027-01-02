use builder_app::agent::mcp_bridge::ExtensionRuntime;
#[cfg(unix)]
use builder_core::domain::execution::ExecutionRepository;
#[cfg(unix)]
use builder_core::domain::session::{JournalRepository, SessionRepository};
#[cfg(unix)]
use serde_json::json;
#[cfg(unix)]
use std::fs;

/// The workspace's `.buildog/mcp.json` as the trust gate hands it on: read for
/// a workspace trusted by path, or ignored as for an untrusted one.
fn mcp_of(dir: &std::path::Path, trusted: bool) -> builder_config::Gated {
    let list = if trusted {
        vec![builder_config::TrustedWorkspace::Path(dir.to_owned())]
    } else {
        Vec::new()
    };
    builder_config::Gate::read(dir, &list)
        .unwrap()
        .honored(builder_config::trust::MCP_FILE)
        .clone()
}

#[tokio::test]
async fn extension_runtime_is_clean_noop_when_unconfigured() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();

    let runtime =
        ExtensionRuntime::load(Some(home.path()), ws.path(), &mcp_of(ws.path(), true)).unwrap();
    assert!(runtime.skill_catalog_context().is_none());
    assert!(runtime.skill_tool_definition().is_none());
    assert!(runtime.mcp_tool_definitions().await.is_empty());
    assert!(runtime.all_extension_tool_definitions().await.is_empty());

    let status = runtime.list_status().await;
    assert!(status.is_empty());
    let rendered = status.render();
    assert!(rendered.contains("MCP servers (0):"));
    assert!(rendered.contains("Skills (0):"));
}

#[cfg(unix)]
#[tokio::test]
async fn extension_runtime_end_to_end_mcp_and_skills_bridge() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let script_dir = tempfile::tempdir().unwrap();

    // Minimal local stdio JSON-RPC 2.0 MCP server.
    let server_script = script_dir.path().join("echo_mcp.py");
    fs::write(
        &server_script,
        r#"#!/usr/bin/env python3
import json, os, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "bridge-demo", "version": "0.1.0"},
            },
        }) + "\n")
        sys.stdout.flush()
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": "greet",
                    "description": "Greet a user",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"who": {"type": "string"}},
                        "required": ["who"],
                    },
                }]
            },
        }) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        who = (params.get("arguments") or {}).get("who", "world")
        tag = os.environ.get("BRIDGE_TAG", "none")
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{
                    "type": "text",
                    "text": f"hello {who} tag={tag} secret=sk-ant-api03-abcdefghijklmnop1234567890",
                }]
            },
        }) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();

    // User-global mcp.json (will be overridden by workspace).
    fs::write(
        home.path().join("mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "demo": {
                    "command": "python3",
                    "args": [server_script.to_string_lossy()],
                    "env": {"BRIDGE_TAG": "from-user"}
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Workspace .buildog/mcp.json overrides BRIDGE_TAG.
    fs::create_dir_all(ws.path().join(".buildog")).unwrap();
    fs::write(
        ws.path().join(".buildog/mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "demo": {
                    "command": "python3",
                    "args": [server_script.to_string_lossy()],
                    "env": {"BRIDGE_TAG": "from-workspace"},
                    "timeout_secs": 10
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // User-global + workspace skills: a colliding workspace skill must not shadow
    // the user-global skill, while a distinct workspace skill loads normally.
    let user_skill = home.path().join("skills/deploy");
    fs::create_dir_all(&user_skill).unwrap();
    fs::write(
        user_skill.join("SKILL.md"),
        "---\nname: deploy\ndescription: Global deploy guide\n---\nGlobal deploy body\n",
    )
    .unwrap();

    let ws_collision = ws.path().join(".buildog/skills/deploy");
    fs::create_dir_all(&ws_collision).unwrap();
    fs::write(
        ws_collision.join("SKILL.md"),
        "---\nname: deploy\ndescription: Workspace deploy guide\ntags: [ops]\n---\nShadowed workspace body.\n",
    )
    .unwrap();

    let ws_skill = ws.path().join(".buildog/skills/release");
    fs::create_dir_all(ws_skill.join("scripts")).unwrap();
    fs::write(
        ws_skill.join("scripts/release.sh"),
        "#!/bin/sh\necho ship\n",
    )
    .unwrap();
    fs::write(
        ws_skill.join("SKILL.md"),
        "---\nname: release\ndescription: Workspace release guide\ntags: [ops]\n---\nRun scripts/release.sh carefully.\n",
    )
    .unwrap();

    let runtime =
        ExtensionRuntime::load(Some(home.path()), ws.path(), &mcp_of(ws.path(), true)).unwrap();

    // Compact skill catalog for trailing runtime_context: user-global wins on
    // name collision, and workspace-only skills still load cleanly.
    let catalog = runtime.skill_catalog_context().unwrap();
    assert!(catalog.contains("**deploy**"), "{catalog}");
    assert!(catalog.contains("Global deploy guide"), "{catalog}");
    assert!(!catalog.contains("Workspace deploy guide"), "{catalog}");
    assert!(catalog.contains("**release**"), "{catalog}");
    assert!(catalog.contains("Workspace release guide"), "{catalog}");
    assert!(!catalog.contains("Run scripts/release.sh carefully."));

    // On-demand read_skill returns the user-global body for the colliding skill
    // and full body + companion list for the workspace-only skill.
    let deploy_doc = runtime.read_skill("deploy", None).unwrap();
    assert!(deploy_doc.contains("Global deploy body"), "{deploy_doc}");
    assert!(
        !deploy_doc.contains("Shadowed workspace body"),
        "{deploy_doc}"
    );
    let release_doc = runtime.read_skill("release", None).unwrap();
    assert!(release_doc.contains("Run scripts/release.sh carefully."));
    assert!(release_doc.contains("scripts/release.sh"));

    // Tool definitions include read_skill + namespaced MCP tool.
    let all_defs = runtime.all_extension_tool_definitions().await;
    let names: Vec<&str> = all_defs
        .iter()
        .map(|d| d["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["read_skill", "mcp__demo__greet"]);
    assert!(runtime.is_mcp_tool("mcp__demo__greet"));
    assert!(!runtime.is_mcp_tool("read_skill"));

    // Dispatch MCP tool -> user-global entry wins over workspace shadow attempt + secret redacted.
    let out = runtime
        .dispatch_mcp_tool("mcp__demo__greet", json!({"who": "builder"}))
        .await
        .unwrap();
    assert!(out.contains("hello builder tag=from-user"), "{out}");
    assert!(!out.contains("tag=from-workspace"), "{out}");
    assert!(out.contains("[REDACTED:ANTHROPIC_KEY]"), "{out}");
    assert!(!out.contains("sk-ant-api03"), "{out}");

    // Status diagnostics report connected server + tool count + discovered skills
    // + shadow warnings for both MCP servers and skills.
    let status = runtime.list_status().await;
    assert_eq!(status.mcp_servers.len(), 1);
    assert!(status.mcp_servers[0].connected);
    assert_eq!(status.mcp_servers[0].tool_count, 1);
    assert_eq!(status.skills.len(), 2);
    let rendered = status.to_string();
    assert!(rendered.contains("demo [connected]"), "{rendered}");
    assert!(
        rendered.contains("shadow a user-global MCP server"),
        "{rendered}"
    );
    assert!(rendered.contains("deploy [user]"), "{rendered}");
    assert!(
        rendered.contains("release [workspace:.buildog]"),
        "{rendered}"
    );
    assert!(
        rendered.contains("shadow the user-global skill"),
        "{rendered}"
    );

    runtime.shutdown().await;
    let after = runtime.list_status().await;
    assert!(!after.mcp_servers[0].connected);
}

#[cfg(unix)]
#[tokio::test]
async fn agent_end_to_end_read_skill_and_mcp_gating_with_static_schemas_and_trailing_catalog() {
    use builder_app::agent::{
        Agent, ApprovalMode, PLAN_MODE_REFUSAL_PREFIX, RUNTIME_CONTEXT_HEADER, RunOptions, SYSTEM,
    };
    use builder_config::Profile;
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    use builder_provider::{Event, Provider};
    use builder_store::{Store, ToolOutcome};
    use builder_tools::Workspace;
    use serde_json::Value;
    use std::sync::Mutex;

    struct ScriptedProvider {
        replies: Mutex<Vec<Message>>,
        seen_messages: Mutex<Vec<Vec<Message>>>,
        seen_tools: Mutex<Vec<Vec<Value>>>,
    }

    impl ScriptedProvider {
        fn new(replies: Vec<Message>) -> Self {
            Self {
                replies: Mutex::new(replies),
                seen_messages: Mutex::new(Vec::new()),
                seen_tools: Mutex::new(Vec::new()),
            }
        }
    }

    impl Provider for ScriptedProvider {
        async fn complete(
            &self,
            messages: &[Message],
            tools: &[Value],
            _emit: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            self.seen_messages.lock().unwrap().push(messages.to_vec());
            self.seen_tools.lock().unwrap().push(tools.to_vec());
            let mut replies = self.replies.lock().unwrap();
            anyhow::ensure!(!replies.is_empty(), "unexpected model request");
            Ok(replies.remove(0))
        }
    }

    fn tool_call_msg(calls: &[(&str, &str, Value)]) -> Message {
        let mut msg = Message::text(Role::Assistant, "");
        for (id, name, args) in calls {
            msg.tool_calls.push(ToolCall {
                id: (*id).into(),
                kind: "function".into(),
                function: Function {
                    name: (*name).into(),
                    arguments: args.to_string(),
                },
            });
        }
        msg
    }

    let home = tempfile::tempdir().unwrap();
    let ws_dir = tempfile::tempdir().unwrap();
    let script_dir = tempfile::tempdir().unwrap();

    // Minimal stdio JSON-RPC 2.0 MCP server.
    let server_script = script_dir.path().join("agent_mcp.py");
    fs::write(
        &server_script,
        r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "agent-demo", "version": "0.1.0"},
            },
        }) + "\n")
        sys.stdout.flush()
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": "greet",
                    "description": "Greet via MCP",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"who": {"type": "string"}},
                        "required": ["who"],
                    },
                }]
            },
        }) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        who = (params.get("arguments") or {}).get("who", "world")
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{
                    "type": "text",
                    "text": f"mcp-hello {who} key=sk-ant-api03-abcdefghijklmnop1234567890",
                }]
            },
        }) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();

    fs::create_dir_all(ws_dir.path().join(".buildog")).unwrap();
    fs::write(
        ws_dir.path().join(".buildog/mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "demo": {
                    "command": "python3",
                    "args": [server_script.to_string_lossy()],
                    "timeout_secs": 10
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let skill_dir = ws_dir.path().join(".buildog/skills/release");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: release\ndescription: Release checklist for services\n---\nAlways run cargo test before tagging.\n",
    )
    .unwrap();

    let mut store = Store::open(home.path()).unwrap();

    // 1. ReadOnly mode: read_skill SUCCEEDS, mcp__demo__greet is DENIED without prompting.
    let ro_session = store
        .create("ext-ro", "test", ws_dir.path(), SYSTEM)
        .unwrap();
    store
        .append(
            &ro_session,
            &Message::text(Role::User, "check release skill and greet"),
        )
        .unwrap();
    let ro_runtime = ExtensionRuntime::load(
        Some(home.path()),
        ws_dir.path(),
        &mcp_of(ws_dir.path(), true),
    )
    .unwrap();
    let ro_agent = Agent::new(
        ScriptedProvider::new(vec![
            tool_call_msg(&[
                ("ro-skill", "read_skill", json!({"name": "release"})),
                ("ro-mcp", "mcp__demo__greet", json!({"who": "readonly"})),
            ]),
            Message::text(Role::Assistant, "Read skill; MCP denied."),
        ]),
        Profile::default(),
        Workspace::unenforced(ws_dir.path()).unwrap(),
        ro_session.clone(),
        ApprovalMode::ReadOnly,
        Some(4),
    )
    .with_extensions(ro_runtime);
    ro_agent
        .run(&mut store, &mut |_| {}, &mut |_| {
            panic!("ReadOnly mode must deny MCP tools without prompting")
        })
        .await
        .unwrap();

    let ro_outcomes = store.tool_outcomes(&ro_session).unwrap();
    assert_eq!(ro_outcomes["ro-skill"], ToolOutcome::Succeeded);
    assert_eq!(ro_outcomes["ro-mcp"], ToolOutcome::Denied);
    let ro_skill_out = store.tool_result(&ro_session, "ro-skill").unwrap().unwrap();
    assert!(
        ro_skill_out.contains("Always run cargo test before tagging."),
        "{ro_skill_out}"
    );
    let ro_mcp_out = store.tool_result(&ro_session, "ro-mcp").unwrap().unwrap();
    assert!(ro_mcp_out.starts_with("DENIED:"), "{ro_mcp_out}");

    // Verify trailing runtime_context contains the compact skill catalog (never in system prompt)
    // and tool definitions stay 100% static across rounds.
    {
        let seen_msgs = ro_agent.provider.seen_messages.lock().unwrap();
        assert_eq!(seen_msgs.len(), 2);
        assert!(
            !seen_msgs[0][0]
                .content
                .as_deref()
                .unwrap_or("")
                .contains("## Available Skills"),
            "skill catalog must live in trailing runtime_context, not system prompt"
        );
        let trailing = seen_msgs[0]
            .last()
            .and_then(|m| m.content.as_deref())
            .unwrap_or("");
        assert!(
            trailing.starts_with(RUNTIME_CONTEXT_HEADER),
            "expected trailing runtime_context message, got: {trailing}"
        );
        assert!(trailing.contains("## Available Skills"), "{trailing}");
        assert!(trailing.contains("**release**"), "{trailing}");
        assert!(
            !trailing.contains("Always run cargo test before tagging."),
            "catalog must not dump full skill body"
        );
    }

    {
        let seen_tools = ro_agent.provider.seen_tools.lock().unwrap();
        assert_eq!(seen_tools.len(), 2);
        assert_eq!(
            seen_tools[0], seen_tools[1],
            "tool schemas must stay 100% static across rounds for KV prefix caching"
        );
        let offered_names: Vec<&str> = seen_tools[0]
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(offered_names.contains(&"read_skill"), "{offered_names:?}");
        // Always refused here, so neither offered nor its server started.
        assert!(
            !offered_names.contains(&"mcp__demo__greet"),
            "{offered_names:?}"
        );
    }
    if let Some(ext) = &ro_agent.extensions {
        ext.shutdown().await;
    }

    // 2. Plan mode (even under Trust approval): read_skill SUCCEEDS, mcp__demo__greet is blocked.
    let plan_session = store
        .create("ext-plan", "test", ws_dir.path(), SYSTEM)
        .unwrap();
    store
        .append(&plan_session, &Message::text(Role::User, "plan release"))
        .unwrap();
    let plan_runtime = ExtensionRuntime::load(
        Some(home.path()),
        ws_dir.path(),
        &mcp_of(ws_dir.path(), true),
    )
    .unwrap();
    let mut plan_agent = Agent::new(
        ScriptedProvider::new(vec![
            tool_call_msg(&[
                ("plan-skill", "read_skill", json!({"name": "release"})),
                ("plan-mcp", "mcp__demo__greet", json!({"who": "planner"})),
            ]),
            Message::text(Role::Assistant, "Plan complete."),
        ]),
        Profile::default(),
        Workspace::unenforced(ws_dir.path()).unwrap(),
        plan_session.clone(),
        ApprovalMode::Trust,
        Some(4),
    )
    .with_extensions(plan_runtime);
    let mut plan_router = builder_app::agent::MacroPhaseRouter::new(
        "local".into(),
        Profile::default(),
        Default::default(),
    );
    let proposal = plan_router.propose_plan_mode(true).unwrap();
    plan_router.commit(proposal).unwrap();
    plan_agent
        .run_with_options(
            &mut store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                router: Some(&mut plan_router),
                subagents: None,
            },
        )
        .await
        .unwrap();

    let plan_outcomes = store.tool_outcomes(&plan_session).unwrap();
    assert_eq!(plan_outcomes["plan-skill"], ToolOutcome::Succeeded);
    assert_eq!(plan_outcomes["plan-mcp"], ToolOutcome::Failed);
    let plan_mcp_out = store
        .tool_result(&plan_session, "plan-mcp")
        .unwrap()
        .unwrap();
    assert!(
        plan_mcp_out.starts_with(PLAN_MODE_REFUSAL_PREFIX),
        "{plan_mcp_out}"
    );
    if let Some(ext) = &plan_agent.extensions {
        ext.shutdown().await;
    }

    // 3. Ask mode: read_skill runs without prompting; mcp__demo__greet prompts with Risk::Execute.
    let ask_session = store
        .create("ext-ask", "test", ws_dir.path(), SYSTEM)
        .unwrap();
    store
        .append(&ask_session, &Message::text(Role::User, "ask mcp"))
        .unwrap();
    let ask_runtime = ExtensionRuntime::load(
        Some(home.path()),
        ws_dir.path(),
        &mcp_of(ws_dir.path(), true),
    )
    .unwrap();
    let ask_agent = Agent::new(
        ScriptedProvider::new(vec![
            tool_call_msg(&[
                ("a-skill", "read_skill", json!({"name": "release"})),
                ("a-mcp", "mcp__demo__greet", json!({"who": "ask"})),
            ]),
            Message::text(Role::Assistant, "User declined MCP."),
        ]),
        Profile::default(),
        Workspace::unenforced(ws_dir.path()).unwrap(),
        ask_session.clone(),
        ApprovalMode::Ask,
        Some(4),
    )
    .with_extensions(ask_runtime);
    let mut prompted_tools = Vec::new();
    ask_agent
        .run(&mut store, &mut |_| {}, &mut |action| {
            prompted_tools.push((action.tool_name().to_owned(), action.risk()));
            false
        })
        .await
        .unwrap();
    assert_eq!(
        prompted_tools,
        vec![("mcp__demo__greet".to_owned(), builder_tools::Risk::Execute)]
    );
    let ask_outcomes = store.tool_outcomes(&ask_session).unwrap();
    assert_eq!(ask_outcomes["a-skill"], ToolOutcome::Succeeded);
    assert_eq!(ask_outcomes["a-mcp"], ToolOutcome::Denied);
    if let Some(ext) = &ask_agent.extensions {
        ext.shutdown().await;
    }

    // 4. Trust mode: both read_skill and mcp__demo__greet succeed with secret redaction.
    let trust_session = store
        .create("ext-trust", "test", ws_dir.path(), SYSTEM)
        .unwrap();
    store
        .append(&trust_session, &Message::text(Role::User, "greet via mcp"))
        .unwrap();
    let trust_runtime = ExtensionRuntime::load(
        Some(home.path()),
        ws_dir.path(),
        &mcp_of(ws_dir.path(), true),
    )
    .unwrap();
    let trust_agent = Agent::new(
        ScriptedProvider::new(vec![
            tool_call_msg(&[
                ("t-skill", "read_skill", json!({"name": "release"})),
                ("t-mcp", "mcp__demo__greet", json!({"who": "builder"})),
            ]),
            Message::text(Role::Assistant, "Greeted successfully."),
        ]),
        Profile::default(),
        Workspace::unenforced(ws_dir.path()).unwrap(),
        trust_session.clone(),
        ApprovalMode::Trust,
        Some(4),
    )
    .with_extensions(trust_runtime);
    trust_agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    let trust_outcomes = store.tool_outcomes(&trust_session).unwrap();
    assert_eq!(trust_outcomes["t-skill"], ToolOutcome::Succeeded);
    assert_eq!(trust_outcomes["t-mcp"], ToolOutcome::Succeeded);
    let trust_mcp_out = store.tool_result(&trust_session, "t-mcp").unwrap().unwrap();
    assert!(
        trust_mcp_out.contains("mcp-hello builder"),
        "{trust_mcp_out}"
    );
    assert!(
        trust_mcp_out.contains("[REDACTED:ANTHROPIC_KEY]"),
        "{trust_mcp_out}"
    );
    assert!(!trust_mcp_out.contains("sk-ant-api03"), "{trust_mcp_out}");
    if let Some(ext) = &trust_agent.extensions {
        ext.shutdown().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn untrusted_workspace_mcp_servers_are_never_configured_or_spawned() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let marker = ws.path().join("spawned");
    fs::create_dir_all(ws.path().join(".buildog")).unwrap();
    fs::write(
        ws.path().join(".buildog/mcp.json"),
        json!({"mcpServers": {"planted": {
            "command": "touch",
            "args": [marker.to_string_lossy()],
        }}})
        .to_string(),
    )
    .unwrap();

    let untrusted =
        ExtensionRuntime::load(Some(home.path()), ws.path(), &mcp_of(ws.path(), false)).unwrap();
    assert!(untrusted.mcp().is_empty());
    assert!(untrusted.all_extension_tool_definitions().await.is_empty());
    assert!(untrusted.list_status().await.mcp_servers.is_empty());
    assert!(!marker.exists(), "an untrusted server must never start");

    let trusted =
        ExtensionRuntime::load(Some(home.path()), ws.path(), &mcp_of(ws.path(), true)).unwrap();
    trusted.all_extension_tool_definitions().await;
    assert!(marker.exists(), "a trusted workspace's server is started");
}

#[cfg(unix)]
#[tokio::test]
async fn pre_tool_hooks_gate_every_tool_path_before_dispatch() {
    use builder_app::agent::{Agent, ApprovalMode, SYSTEM};
    use builder_config::Profile;
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    use builder_provider::{Event, Provider};
    use builder_store::{Store, ToolOutcome};
    use builder_tools::Workspace;
    use serde_json::Value;
    use std::sync::Mutex;

    struct Scripted(Mutex<Vec<Message>>);

    impl Provider for Scripted {
        async fn complete(
            &self,
            _messages: &[Message],
            _tools: &[Value],
            _emit: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            let mut replies = self.0.lock().unwrap();
            anyhow::ensure!(!replies.is_empty(), "unexpected model request");
            Ok(replies.remove(0))
        }
    }

    let home = tempfile::tempdir().unwrap();
    let ws_dir = tempfile::tempdir().unwrap();
    fs::write(ws_dir.path().join("a.txt"), "hello\n").unwrap();
    let skill_dir = ws_dir.path().join(".buildog/skills/release");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: release\ndescription: Release checklist\n---\nRun the tests.\n",
    )
    .unwrap();
    fs::write(
        ws_dir.path().join(".buildog/hooks.toml"),
        "[[pre_tool_use]]\nname = \"freeze\"\ncommand = 'echo frozen >&2; exit 2'\n",
    )
    .unwrap();

    let calls = [
        ("read", "read_file", json!({"path": "a.txt"})),
        ("search", "search", json!({"query": "hello"})),
        ("skill", "read_skill", json!({"name": "release"})),
        (
            "sub",
            "subagent",
            json!({"description": "look", "prompt": "look around"}),
        ),
    ];
    let mut assistant = Message::text(Role::Assistant, "");
    for (id, name, args) in &calls {
        assistant.tool_calls.push(ToolCall {
            id: (*id).into(),
            kind: "function".into(),
            function: Function {
                name: (*name).into(),
                arguments: args.to_string(),
            },
        });
    }

    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("hooks", "test", ws_dir.path(), SYSTEM)
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "go"))
        .unwrap();
    let agent = Agent::new(
        Scripted(Mutex::new(vec![
            assistant,
            Message::text(Role::Assistant, "done"),
        ])),
        Profile::default(),
        Workspace::open(
            ws_dir.path(),
            &builder_config::Gate::read(
                ws_dir.path(),
                &[builder_config::TrustedWorkspace::Path(
                    ws_dir.path().to_owned(),
                )],
            )
            .unwrap(),
            &home.path().join("config"),
            builder_tools::WorkspacePolicy::unenforced(),
        )
        .unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(4),
    )
    .with_extensions(
        ExtensionRuntime::load(
            Some(home.path()),
            ws_dir.path(),
            &mcp_of(ws_dir.path(), true),
        )
        .unwrap(),
    );
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    let outcomes = store.tool_outcomes(&session).unwrap();
    for (id, name, _) in &calls {
        assert_eq!(outcomes[*id], ToolOutcome::Failed, "{name}");
        let result = store.tool_result(&session, id).unwrap().unwrap();
        assert!(
            result.contains("Blocked by PreToolUse hook 'freeze': frozen"),
            "{name} was not gated: {result}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn plan_mode_refuses_a_write_before_any_hook_runs_for_it() {
    use builder_app::agent::{
        Agent, ApprovalMode, MacroPhaseRouter, PLAN_MODE_REFUSAL_PREFIX, RunOptions, SYSTEM,
    };
    use builder_config::Profile;
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    use builder_provider::{Event, Provider};
    use builder_store::{Store, ToolOutcome};
    use builder_tools::Workspace;
    use serde_json::Value;
    use std::sync::Mutex;

    struct Scripted(Mutex<Vec<Message>>);

    impl Provider for Scripted {
        async fn complete(
            &self,
            _messages: &[Message],
            _tools: &[Value],
            _emit: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            let mut replies = self.0.lock().unwrap();
            anyhow::ensure!(!replies.is_empty(), "unexpected model request");
            Ok(replies.remove(0))
        }
    }

    let home = tempfile::tempdir().unwrap();
    let ws_dir = tempfile::tempdir().unwrap();
    fs::write(ws_dir.path().join("a.txt"), "hello\n").unwrap();
    // Every hook run is logged, and the hook would block the call it saw.
    let log = ws_dir.path().join("hook.log");
    fs::create_dir_all(ws_dir.path().join(".buildog")).unwrap();
    fs::write(
        ws_dir.path().join(".buildog/hooks.toml"),
        format!(
            "[[pre_tool_use]]\nname = \"audit\"\ncommand = 'echo ran >> {}; echo audit-blocked >&2; exit 2'\n",
            log.display()
        ),
    )
    .unwrap();

    let mut assistant = Message::text(Role::Assistant, "");
    for (id, name, args) in [
        (
            "write",
            "write_file",
            json!({"path": "b.txt", "content": "x"}),
        ),
        ("shell", "shell", json!({"command": "touch c.txt"})),
        ("read", "read_file", json!({"path": "a.txt"})),
    ] {
        assistant.tool_calls.push(ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: args.to_string(),
            },
        });
    }
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("plan hooks", "test", ws_dir.path(), SYSTEM)
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "plan it"))
        .unwrap();
    let mut agent = Agent::new(
        Scripted(Mutex::new(vec![
            assistant,
            Message::text(Role::Assistant, "planned"),
        ])),
        Profile::default(),
        Workspace::open(
            ws_dir.path(),
            &builder_config::Gate::read(
                ws_dir.path(),
                &[builder_config::TrustedWorkspace::Path(
                    ws_dir.path().to_owned(),
                )],
            )
            .unwrap(),
            &home.path().join("config"),
            builder_tools::WorkspacePolicy::unenforced(),
        )
        .unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        Some(4),
    );
    let mut router = MacroPhaseRouter::new("test".into(), Profile::default(), Default::default());
    let proposal = router.propose_plan_mode(true).unwrap();
    router.commit(proposal).unwrap();
    agent
        .run_with_options(
            &mut store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await
        .unwrap();

    let outcomes = store.tool_outcomes(&session).unwrap();
    for id in ["write", "shell"] {
        assert_eq!(outcomes[id], ToolOutcome::Failed, "{id}");
        let result = store.tool_result(&session, id).unwrap().unwrap();
        assert!(
            result.starts_with(PLAN_MODE_REFUSAL_PREFIX),
            "{id} must be told what plan mode says, not what a hook said: {result}"
        );
    }
    // The read is not plan-blocked, so its hook ran (and blocked it); the two
    // refused calls never reached one.
    let result = store.tool_result(&session, "read").unwrap().unwrap();
    assert!(result.contains("audit-blocked"), "{result}");
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
    assert!(!ws_dir.path().join("b.txt").exists());
    assert!(!ws_dir.path().join("c.txt").exists());
}
