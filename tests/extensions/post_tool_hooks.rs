//! Tool hooks run from the one place every tool call passes: static refusals
//! come first, `PreToolUse` runs before the user is asked, and `PostToolUse`
//! runs once for every tool family and reaches the model.

use builder_app::{
    agent::{Agent, ApprovalMode, SYSTEM},
    memory::MemoryRuntime,
};
use builder_config::{Gate, PermissionsConfig, Profile};
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_provider::{Event, Provider};
use builder_store::Store;
use builder_tools::{HookRunner, Workspace, WorkspacePolicy};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command, sync::Mutex};

/// A model that answers the session's agent from `parent` and every subagent
/// from `children`, remembering the requests the session's agent made.
struct Scripted {
    parent: Mutex<Vec<Message>>,
    children: Mutex<Vec<Message>>,
    requests: Mutex<Vec<Vec<Message>>>,
}

impl Scripted {
    fn new(parent: Vec<Message>) -> Self {
        Self::with_children(parent, Vec::new())
    }

    fn with_children(parent: Vec<Message>, children: Vec<Message>) -> Self {
        Self {
            parent: Mutex::new(parent),
            children: Mutex::new(children),
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl Provider for Scripted {
    async fn complete(
        &self,
        messages: &[Message],
        _: &[Value],
        _: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        let is_child = messages.iter().any(|message| {
            message.role == Role::System
                && message.content.as_deref().is_some_and(|text| {
                    text.contains("Buildog research subagent")
                        || text.contains("Buildog worktree subagent")
                })
        });
        let queue = if is_child {
            &self.children
        } else {
            self.requests.lock().unwrap().push(messages.to_vec());
            &self.parent
        };
        let mut queue = queue.lock().unwrap();
        anyhow::ensure!(!queue.is_empty(), "unexpected model request");
        Ok(queue.remove(0))
    }
}

fn calls(calls: &[(&str, &str, Value)]) -> Message {
    let mut message = Message::text(Role::Assistant, "");
    for (id, name, arguments) in calls {
        message.tool_calls.push(ToolCall {
            id: (*id).into(),
            kind: "function".into(),
            function: Function {
                name: (*name).into(),
                arguments: arguments.to_string(),
            },
        });
    }
    message
}

fn done() -> Message {
    Message::text(Role::Assistant, "done")
}

fn session(store: &mut Store, root: &Path) -> String {
    let session = store.create("hooks", "t", root, SYSTEM).unwrap();
    store
        .append(&session, &Message::text(Role::User, "go"))
        .unwrap();
    session
}

fn hooks(toml: &str) -> HookRunner {
    HookRunner::from_toml(toml).unwrap()
}

fn lines(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn init_git(dir: &Path) {
    for args in [
        &["init"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-m",
            "init",
        ],
    ] {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    }
}

const MCP_SERVER: &str = r#"#!/usr/bin/env python3
import json, sys

def send(req_id, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": result}) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    method, req_id = msg.get("method"), msg.get("id")
    if method == "initialize":
        send(req_id, {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}},
                      "serverInfo": {"name": "demo", "version": "0.1.0"}})
    elif method == "tools/list":
        send(req_id, {"tools": [{"name": "greet", "description": "Greet",
                                 "inputSchema": {"type": "object", "properties": {}}}]})
    elif method == "tools/call":
        send(req_id, {"content": [{"type": "text", "text": "hello"}]})
"#;

#[tokio::test]
async fn post_tool_use_runs_once_for_every_tool_family() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let log = outside.path().join("post.log");
    fs::write(work.path().join("a.txt"), "shield_chance is 0.025\n").unwrap();
    fs::write(
        work.path().join("contract.json"),
        "{\"response\":{\"value\":1}}",
    )
    .unwrap();
    fs::write(work.path().join("consumer.rs"), "fn value() -> i32 { 1 }\n").unwrap();
    fs::create_dir_all(work.path().join(".buildog")).unwrap();
    let server = outside.path().join("server.py");
    fs::write(&server, MCP_SERVER).unwrap();
    fs::write(
        work.path().join(".buildog/mcp.json"),
        json!({"mcpServers": {"demo": {
            "command": "python3",
            "args": [server.to_string_lossy()],
            "timeout_secs": 10
        }}})
        .to_string(),
    )
    .unwrap();
    init_git(work.path());

    let workspace = Workspace::unenforced(work.path())
        .unwrap()
        // `cat` and `>>` read the same to `sh` and to Windows' `cmd`.
        .with_hooks(hooks(&format!(
            "[[post_tool_use]]\nname = \"log\"\ncommand = 'cat>>{0}'\n",
            log.display()
        )));
    let source_hash = workspace.source_hash("contract.json").unwrap();
    let mcp = builder_app::agent::mcp_bridge::ExtensionRuntime::load(
        Some(home.path()),
        work.path(),
        &Gate::read(
            work.path(),
            &[builder_config::TrustedWorkspace::Path(
                work.path().to_owned(),
            )],
        )
        .unwrap()
        .honored(builder_config::trust::MCP_FILE)
        .clone(),
    )
    .unwrap();
    let research = |id, request: Value| (id, "research", json!({ "request": request }));
    let provider = Scripted::with_children(
        vec![
            // One call to a reply: the hooks of calls made together run together,
            // and Windows refuses a second `>>` to a file while one has it open.
            calls(&[("read", "read_file", json!({"path": "a.txt"}))]),
            calls(&[(
                "write",
                "write_file",
                json!({"path": "b.txt", "content": "x"}),
            )]),
            calls(&[("shell", "shell", json!({"command": "true"}))]),
            calls(&[(
                "todo",
                "todo_write",
                json!({"todos": [{"content": "a", "status": "pending"}]}),
            )]),
            calls(&[("mcp", "mcp__demo__greet", json!({}))]),
            calls(&[(
                "sub",
                "subagent",
                json!({"description": "look", "prompt": "look around"}),
            )]),
            calls(&[(
                "wt",
                "subagent",
                json!({"description": "edit", "prompt": "edit", "isolation": "worktree"}),
            )]),
            calls(&[(
                "memory",
                "memory_upsert",
                json!({
                    "key": "shield",
                    "text": "shield_chance is 0.025",
                    "expected_revision": 0,
                    "evidence_call_ids": ["read"]
                }),
            )]),
            calls(&[research(
                "observe",
                json!({"operation": "observe", "artifacts": [{"path": "contract.json",
                    "selector": {"kind": "json_pointer", "pointer": "/response"}}]}),
            )]),
            calls(&[research(
                "hypothesis",
                json!({"operation": "hypothesis", "claim": "one should be two",
                    "falsification": "assert value is two", "evidence_ids": ["observe"]}),
            )]),
            calls(&[research(
                "candidate",
                json!({"operation": "candidate_test", "hypothesis_id": "hypothesis",
                    "criterion": "new value", "command": "grep -q '\"value\":2' contract.json",
                    "timeout_secs": 3,
                    "patches": [{"path": "contract.json", "source_hash": source_hash,
                        "old": "\"value\":1", "new": "\"value\":2"}]}),
            )]),
            calls(&[research(
                "apply",
                json!({"operation": "candidate_apply", "candidate_id": "candidate"}),
            )]),
            done(),
        ],
        vec![
            Message::text(Role::Assistant, "looked"),
            Message::text(Role::Assistant, "edited"),
        ],
    );
    let mut store = Store::open(home.path()).unwrap();
    let session = session(&mut store, work.path());
    Agent::new(
        provider,
        Profile::default(),
        workspace,
        session.clone(),
        ApprovalMode::Trust,
        Some(14),
    )
    .with_memory(Some(MemoryRuntime::lexical()))
    .with_extensions(mcp)
    .run(&mut store, &mut |_| {}, &mut |_| true)
    .await
    .unwrap();

    for id in [
        "read",
        "write",
        "shell",
        "todo",
        "mcp",
        "sub",
        "wt",
        "memory",
        "observe",
        "hypothesis",
        "candidate",
        "apply",
    ] {
        let result = store.tool_result(&session, id).unwrap().unwrap();
        assert!(!result.starts_with("ERROR"), "{id} did not run: {result}");
        assert!(!result.starts_with("DENIED"), "{id} did not run: {result}");
    }
    assert!(
        fs::read_to_string(work.path().join("contract.json"))
            .unwrap()
            .contains("\"value\":2"),
        "candidate_apply did not apply"
    );

    // The payloads follow one another with nothing between them.
    let log = fs::read_to_string(&log).unwrap_or_default();
    let mut seen: Vec<String> = serde_json::Deserializer::from_str(&log)
        .into_iter::<Value>()
        .map(|payload| {
            let payload = payload.unwrap();
            assert_eq!(payload["event"], "post_tool_use");
            let tool = payload["tool"].as_str().unwrap();
            match payload["arguments"]["request"]["operation"].as_str() {
                Some(operation) => format!("{tool}:{operation}"),
                None => tool.to_owned(),
            }
        })
        .collect();
    seen.sort();
    let mut expected = [
        "read_file",
        "write_file",
        "shell",
        "todo_write",
        "mcp__demo__greet",
        "subagent",
        "subagent",
        "memory_upsert",
        "research:observe",
        "research:hypothesis",
        "research:candidate_test",
        "research:candidate_apply",
    ]
    .map(str::to_owned);
    expected.sort();
    assert_eq!(seen, expected);
}

/// Run `calls` as the model's first reply, with `hooks`, under `approval`, and
/// return the stored result. The user's answers are appended to `log`.
async fn run_once(
    approval: ApprovalMode,
    rules: PermissionsConfig,
    hooks: HookRunner,
    call: Message,
    log: &Path,
    answer: bool,
) -> Vec<String> {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    fs::write(work.path().join("a.txt"), "hello\n").unwrap();
    let workspace = Workspace::open(
        work.path(),
        &Gate::unread(work.path()).unwrap(),
        &home.path().join("config"),
        WorkspacePolicy {
            permissions: rules,
            ..WorkspacePolicy::unenforced()
        },
    )
    .unwrap()
    .with_hooks(hooks);
    let mut store = Store::open(home.path()).unwrap();
    let session = session(&mut store, work.path());
    let asked_log = log.to_owned();
    Agent::new(
        Scripted::new(vec![call, done()]),
        Profile::default(),
        workspace,
        session.clone(),
        approval,
        Some(4),
    )
    .run(
        &mut store,
        &mut |_| {},
        &mut |_: &builder_app::agent::Approval<'_>| {
            let mut text = fs::read_to_string(&asked_log).unwrap_or_default();
            text.push_str("asked\n");
            fs::write(&asked_log, text).unwrap();
            answer
        },
    )
    .await
    .unwrap();
    vec![store.tool_result(&session, "c").unwrap().unwrap()]
}

fn both_hooks(log: &Path, pre_status: &str) -> HookRunner {
    hooks(&format!(
        // Written so `sh` and Windows' `cmd` both read it: `cmd` has no `;`
        // and would keep the space before `>>`.
        "[[pre_tool_use]]\nname = \"pre\"\ncommand = 'echo pre>>{0}&& exit {1}'\n\n\
         [[post_tool_use]]\nname = \"post\"\nrun_on_error = true\ncommand = 'echo post>>{0}'\n",
        log.display(),
        pre_status
    ))
}

fn write_call() -> Message {
    calls(&[("c", "write_file", json!({"path": "b.txt", "content": "x"}))])
}

#[tokio::test]
async fn a_read_only_refusal_runs_no_hook() {
    let outside = tempfile::tempdir().unwrap();
    let log = outside.path().join("hooks.log");
    let result = run_once(
        ApprovalMode::ReadOnly,
        PermissionsConfig::default(),
        both_hooks(&log, "0"),
        write_call(),
        &log,
        true,
    )
    .await;
    assert!(result[0].starts_with("DENIED:"), "{}", result[0]);
    assert_eq!(lines(&log), Vec::<String>::new());
}

#[tokio::test]
async fn a_deny_tools_refusal_runs_no_hook() {
    let outside = tempfile::tempdir().unwrap();
    let log = outside.path().join("hooks.log");
    let result = run_once(
        ApprovalMode::Trust,
        PermissionsConfig {
            deny_tools: vec!["write_file".into()],
            ..Default::default()
        },
        both_hooks(&log, "0"),
        write_call(),
        &log,
        true,
    )
    .await;
    assert!(result[0].starts_with("DENIED:"), "{}", result[0]);
    assert_eq!(lines(&log), Vec::<String>::new());
}

#[tokio::test]
async fn under_ask_pre_tool_use_runs_before_the_prompt() {
    let outside = tempfile::tempdir().unwrap();
    let log = outside.path().join("hooks.log");
    run_once(
        ApprovalMode::Ask,
        PermissionsConfig::default(),
        both_hooks(&log, "0"),
        write_call(),
        &log,
        true,
    )
    .await;
    assert_eq!(lines(&log), ["pre", "asked", "post"]);
}

#[tokio::test]
async fn a_blocking_pre_tool_use_means_the_user_is_never_asked() {
    let outside = tempfile::tempdir().unwrap();
    let log = outside.path().join("hooks.log");
    let result = run_once(
        ApprovalMode::Ask,
        PermissionsConfig::default(),
        both_hooks(&log, "2"),
        write_call(),
        &log,
        true,
    )
    .await;
    assert!(
        result[0].contains("Blocked by PreToolUse hook"),
        "{}",
        result[0]
    );
    assert_eq!(lines(&log), ["pre"]);
}

#[tokio::test]
async fn post_tool_use_feedback_reaches_the_models_next_request() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    fs::write(work.path().join("a.txt"), "hello\n").unwrap();
    let workspace = Workspace::unenforced(work.path())
        .unwrap()
        .with_hooks(hooks(
            "[[post_tool_use]]\nname = \"lint\"\ncommand = 'echo lint-says-fix-line-3'\n\n\
             [[post_tool_use]]\nname = \"recover\"\nrun_on_error = true\ncommand = 'echo recover-says-check-the-path'\n",
        ));
    let mut store = Store::open(home.path()).unwrap();
    let session = session(&mut store, work.path());
    let agent = Agent::new(
        Scripted::new(vec![
            calls(&[
                ("ok", "read_file", json!({"path": "a.txt"})),
                ("bad", "read_file", json!({"path": "missing.txt"})),
                ("shell", "shell", json!({"command": "echo out&& exit 3"})),
            ]),
            done(),
        ]),
        Profile::default(),
        workspace,
        session.clone(),
        ApprovalMode::Trust,
        Some(4),
    );
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    let ok = store.tool_result(&session, "ok").unwrap().unwrap();
    assert!(
        ok.contains("hello") && ok.contains("lint-says-fix-line-3"),
        "{ok}"
    );
    for id in ["bad", "shell"] {
        let failed = store.tool_result(&session, id).unwrap().unwrap();
        assert!(failed.starts_with("ERROR:"), "{failed}");
        assert!(failed.contains("recover-says-check-the-path"), "{failed}");
        assert!(!failed.contains("lint-says"), "{failed}");
    }

    let requests = agent_requests(&agent);
    let next = requests.last().unwrap();
    for id in ["ok", "bad", "shell"] {
        let message = next
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some(id))
            .unwrap();
        assert!(
            message.content.as_deref().unwrap().contains("-says-"),
            "{id}: the model's next request lacks the hook feedback"
        );
    }
}

fn agent_requests(agent: &Agent<Scripted>) -> Vec<Vec<Message>> {
    agent.provider.requests.lock().unwrap().clone()
}
