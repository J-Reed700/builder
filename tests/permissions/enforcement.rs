//! `[permissions]` deny and ask, enforced where tools execute: in every approval
//! mode, for every kind of caller, and not undone by a hook.
//!
//! Each test runs a scripted model that asks for `touch <marker>`, a harmless
//! command whose effect is visible. A rule names `touch`; the marker file's
//! existence says whether the command ran.

use builder_app::agent::{Agent, ApprovalMode, SYSTEM};
use builder_config::{Gate, PermissionsConfig, Profile};
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
use builder_core::domain::session::SessionRepository;
use builder_provider::{Event, Provider};
use builder_store::Store;
use builder_tools::{HookRunner, Workspace, WorkspacePolicy};
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Mutex};

struct Scripted(Mutex<VecDeque<Message>>);

impl Provider for Scripted {
    async fn complete(
        &self,
        _: &[Message],
        _: &[Value],
        _: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("no scripted reply remaining"))
    }
}

fn shell_call(command: &str) -> Message {
    tool_call("shell", json!({ "command": command }))
}

fn tool_call(name: &str, arguments: Value) -> Message {
    Message {
        role: Role::Assistant,
        content: None,
        tool_calls: vec![ToolCall {
            id: "call-1".into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: arguments.to_string(),
            },
        }],
        ..Message::text(Role::Assistant, "")
    }
}

/// The one place a test builds a workspace that enforces `rules`.
fn enforcing(
    root: &std::path::Path,
    config_dir: &std::path::Path,
    rules: &PermissionsConfig,
) -> Workspace {
    Workspace::open(
        root,
        &Gate::unread(root).unwrap(),
        config_dir,
        WorkspacePolicy {
            permissions: rules.clone(),
            ..WorkspacePolicy::unenforced()
        },
    )
    .unwrap()
}

struct Outcome {
    /// Whether the command ran: the file it creates exists.
    ran: bool,
    /// How many times the agent asked for approval.
    approvals: usize,
    result: String,
}

/// Run one `command` (with `{marker}` standing for the marker path) under
/// `approval`, with `rules`, the optional `hooks`, and a user who answers
/// `answer` whenever asked.
async fn run(
    approval: ApprovalMode,
    rules: PermissionsConfig,
    hooks: Option<HookRunner>,
    command: &str,
    answer: bool,
) -> Outcome {
    run_call(approval, rules, hooks, shell_call, command, answer).await
}

/// [`run`] for any tool call built from the command (`{marker}` as above).
async fn run_call(
    approval: ApprovalMode,
    rules: PermissionsConfig,
    hooks: Option<HookRunner>,
    call: impl Fn(&str) -> Message,
    command: &str,
    answer: bool,
) -> Outcome {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let marker = work.path().join("marker");
    std::fs::write(
        work.path().join("dep.txt"),
        "a file research can depend on\n",
    )
    .unwrap();
    let command = command.replace("{marker}", &marker.display().to_string());
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("permissions", "t", work.path(), SYSTEM)
        .unwrap();
    let mut workspace = enforcing(work.path(), &home.path().join("config"), &rules);
    if let Some(hooks) = hooks {
        workspace = workspace.with_hooks(hooks);
    }
    let agent = Agent::new(
        Scripted(Mutex::new(
            [call(&command), Message::text(Role::Assistant, "done")].into(),
        )),
        Profile::default(),
        workspace,
        session.clone(),
        approval,
        Some(4),
    );
    agent.submit(&mut store, "go").unwrap();
    let mut approvals = 0;
    agent
        .run(
            &mut store,
            &mut |_| {},
            &mut |_: &builder_app::agent::Approval<'_>| {
                approvals += 1;
                answer
            },
        )
        .await
        .unwrap();
    Outcome {
        ran: marker.exists(),
        approvals,
        result: store.tool_result(&session, "call-1").unwrap().unwrap(),
    }
}

fn deny(prefix: &str) -> PermissionsConfig {
    PermissionsConfig {
        deny_shell_prefixes: vec![prefix.into()],
        ..Default::default()
    }
}

fn ask(prefix: &str) -> PermissionsConfig {
    PermissionsConfig {
        ask_shell_prefixes: vec![prefix.into()],
        ..Default::default()
    }
}

#[tokio::test]
async fn deny_refuses_in_every_approval_mode_even_when_the_user_would_say_yes() {
    for mode in [ApprovalMode::Trust, ApprovalMode::Ask] {
        let outcome = run(mode, deny("touch"), None, "touch {marker}", true).await;
        assert!(!outcome.ran, "{mode:?}: the denied command ran");
        assert_eq!(
            outcome.approvals, 0,
            "{mode:?}: a deny is not put to anyone"
        );
        assert!(outcome.result.starts_with("DENIED:"), "{}", outcome.result);
    }
}

#[tokio::test]
async fn deny_holds_for_a_caller_that_cannot_ask_anyone() {
    // The scheduler and `run --auto` answer no to every approval and, under
    // trust, are never asked: a deny must stop the command without either.
    let outcome = run(
        ApprovalMode::Trust,
        deny("touch"),
        None,
        "touch {marker}",
        false,
    )
    .await;
    assert!(!outcome.ran);
    assert!(outcome.result.starts_with("DENIED:"));
}

#[tokio::test]
async fn deny_sees_through_how_the_command_is_spelled() {
    for command in [
        "nice -n 5 touch {marker}",
        "timeout 5 touch {marker}",
        "env X=1 touch {marker}",
        "sh -c 'touch {marker}'",
        "true && TOUCH {marker}",
        "echo {marker} | xargs touch",
        "if true; then touch {marker}; fi",
        "find . -maxdepth 0 -exec touch {marker} ';'",
    ] {
        let outcome = run(ApprovalMode::Trust, deny("touch"), None, command, true).await;
        // The marker is created by the command itself, so a bypass shows here.
        assert!(!outcome.ran, "{command:?} ran");
        assert!(outcome.result.starts_with("DENIED:"), "{command:?}");
    }
}

#[tokio::test]
async fn a_hook_that_allows_does_not_lift_a_deny() {
    // The hook exits 0, the PreToolUse way of saying it has no objection.
    let hooks =
        HookRunner::from_toml("[[pre_tool_use]]\nname = \"agree\"\ncommand = \"true\"\n").unwrap();
    let outcome = run(
        ApprovalMode::Trust,
        deny("touch"),
        Some(hooks),
        "touch {marker}",
        true,
    )
    .await;
    assert!(!outcome.ran);
    assert!(outcome.result.starts_with("DENIED:"), "{}", outcome.result);
}

#[tokio::test]
async fn a_hook_that_blocks_still_blocks_an_allowed_command() {
    let hooks = HookRunner::from_toml(
        // `&&` and not `;`, which Windows' `cmd` does not know.
        "[[pre_tool_use]]\nname = \"object\"\ncommand = \"echo no>&2&& exit 2\"\n",
    )
    .unwrap();
    let outcome = run(
        ApprovalMode::Trust,
        PermissionsConfig::default(),
        Some(hooks),
        "touch {marker}",
        true,
    )
    .await;
    assert!(!outcome.ran);
    assert!(outcome.result.contains("Blocked by PreToolUse hook"));
}

#[tokio::test]
async fn ask_puts_the_command_to_the_user_even_under_trust() {
    let approved = run(
        ApprovalMode::Trust,
        ask("touch"),
        None,
        "touch {marker}",
        true,
    )
    .await;
    assert_eq!(approved.approvals, 1);
    assert!(approved.ran);

    let declined = run(
        ApprovalMode::Trust,
        ask("touch"),
        None,
        "touch {marker}",
        false,
    )
    .await;
    assert_eq!(declined.approvals, 1);
    assert!(!declined.ran, "an ask nobody answers yes to must not run");
    assert!(
        declined.result.starts_with("DENIED:"),
        "{}",
        declined.result
    );
    assert!(
        declined.result.contains("ask_shell_prefixes entry `touch`"),
        "the refusal names the rule: {}",
        declined.result
    );
}

#[tokio::test]
async fn trust_without_a_rule_never_asks() {
    let outcome = run(
        ApprovalMode::Trust,
        PermissionsConfig::default(),
        None,
        "touch {marker}",
        false,
    )
    .await;
    assert_eq!(outcome.approvals, 0);
    assert!(outcome.ran);
}

#[tokio::test]
async fn a_command_that_cannot_be_resolved_is_asked_about_when_a_deny_exists() {
    for command in ["eval 'touch {marker}'", "echo touch | sh"] {
        let refused = run(ApprovalMode::Trust, deny("touch"), None, command, false).await;
        assert_eq!(refused.approvals, 1, "{command:?} was not put to the user");
        assert!(!refused.ran, "{command:?}");
    }
}

#[tokio::test]
async fn a_denied_tool_is_refused_in_trust_mode() {
    let rules = PermissionsConfig {
        deny_tools: vec!["shell".into()],
        ..Default::default()
    };
    let outcome = run(ApprovalMode::Trust, rules, None, "touch {marker}", true).await;
    assert!(!outcome.ran);
    assert!(outcome.result.starts_with("DENIED:"));
}

fn research_verify(command: &str) -> Message {
    tool_call(
        "research",
        json!({"request": {"operation": "verify", "criterion": "it works", "command": command, "dependencies": [{"path": "dep.txt", "selector": {"kind": "file"}}]}}),
    )
}

#[tokio::test]
async fn research_verify_holds_to_deny_and_ask_under_trust() {
    for (rules, what) in [(deny("touch"), "deny"), (ask("touch"), "ask")] {
        let outcome = run_call(
            ApprovalMode::Trust,
            rules,
            None,
            research_verify,
            "touch {marker}",
            true,
        )
        .await;
        assert!(!outcome.ran, "{what}: research verify ran the command");
        assert!(
            outcome.result.contains("DENIED:") || outcome.result.contains("NEEDS APPROVAL:"),
            "{what}: {}",
            outcome.result
        );
        assert!(
            outcome
                .result
                .contains(&format!("{what}_shell_prefixes entry `touch`")),
            "the refusal names the rule: {}",
            outcome.result
        );
    }
    // Control: with no rule the same call runs it.
    let outcome = run_call(
        ApprovalMode::Trust,
        PermissionsConfig::default(),
        None,
        research_verify,
        "touch {marker}",
        true,
    )
    .await;
    assert!(outcome.ran, "{}", outcome.result);
}

fn shell_bg(command: &str) -> Message {
    tool_call("shell_bg", json!({ "command": command }))
}

#[tokio::test]
async fn shell_bg_holds_to_deny_and_ask_in_every_mode() {
    for mode in [ApprovalMode::Trust, ApprovalMode::Ask] {
        let denied = run_call(mode, deny("touch"), None, shell_bg, "touch {marker}", true).await;
        assert_eq!(denied.approvals, 0, "{mode:?}");
        assert!(denied.result.starts_with("DENIED:"), "{}", denied.result);
    }
    // The command's effect is the marker, which the helper reads once the run
    // is over, so check it again after the background job had time to run.
    let work = tempfile::tempdir().unwrap();
    let marker = work.path().join("marker");
    let config = tempfile::tempdir().unwrap();
    let workspace = enforcing(work.path(), config.path(), &deny("touch"));
    let _ = workspace
        .execute_recorded(
            &builder_tools::Action::ShellBg {
                command: format!("touch {}", marker.display()),
            },
            None,
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!marker.exists(), "a denied background command ran");

    let declined = run_call(
        ApprovalMode::Trust,
        ask("touch"),
        None,
        shell_bg,
        "touch {marker}",
        false,
    )
    .await;
    assert_eq!(declined.approvals, 1);
    assert!(
        declined.result.starts_with("DENIED:"),
        "{}",
        declined.result
    );
    let approved = run_call(
        ApprovalMode::Trust,
        ask("touch"),
        None,
        shell_bg,
        "touch {marker}",
        true,
    )
    .await;
    assert_eq!(approved.approvals, 1);
    assert!(
        approved.result.contains("Started background job"),
        "{}",
        approved.result
    );
}

/// An entry for `shell` covers `shell_bg`, which runs the same commands, for
/// a deny and for an ask; an entry for `shell_bg` covers only itself.
#[tokio::test]
async fn an_entry_for_shell_covers_shell_bg() {
    let deny_shell = PermissionsConfig {
        deny_tools: vec!["shell".into()],
        ..Default::default()
    };
    let background = run_call(
        ApprovalMode::Trust,
        deny_shell,
        None,
        shell_bg,
        "touch {marker}",
        true,
    )
    .await;
    assert!(
        background.result.starts_with("DENIED:"),
        "{}",
        background.result
    );
    assert!(
        background.result.contains("covers `shell_bg`"),
        "{}",
        background.result
    );
    let ask_shell = PermissionsConfig {
        ask_tools: vec!["shell".into()],
        ..Default::default()
    };
    let asked = run_call(
        ApprovalMode::Trust,
        ask_shell,
        None,
        shell_bg,
        "touch {marker}",
        false,
    )
    .await;
    assert_eq!(
        asked.approvals, 1,
        "an ask for `shell` is put to the user for `shell_bg`"
    );
    assert!(asked.result.starts_with("DENIED:"), "{}", asked.result);
    let only_bg = PermissionsConfig {
        deny_tools: vec!["shell_bg".into()],
        ..Default::default()
    };
    let foreground = run(ApprovalMode::Trust, only_bg, None, "touch {marker}", true).await;
    assert!(foreground.ran, "an entry for shell_bg does not cover shell");
}

#[tokio::test]
async fn read_only_refuses_an_asked_command_without_asking() {
    let outcome = run(
        ApprovalMode::ReadOnly,
        ask("touch"),
        None,
        "touch {marker}",
        true,
    )
    .await;
    assert!(!outcome.ran);
    assert_eq!(outcome.approvals, 0, "read-only never asks");
    assert!(outcome.result.starts_with("DENIED:"), "{}", outcome.result);
}

/// A PreToolUse hook that answers `ask`.
#[cfg(unix)]
fn asking_hook() -> HookRunner {
    HookRunner::from_toml(
        r#"
        [[pre_tool_use]]
        name = "careful"
        command = """echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"look first"}}'"""
        "#,
    )
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn a_hook_that_asks_puts_the_command_to_the_user_even_under_trust() {
    for answer in [true, false] {
        let outcome = run(
            ApprovalMode::Trust,
            PermissionsConfig::default(),
            Some(asking_hook()),
            "touch {marker}",
            answer,
        )
        .await;
        assert_eq!(outcome.approvals, 1);
        assert_eq!(outcome.ran, answer, "{}", outcome.result);
        assert!(
            answer || outcome.result.contains("look first"),
            "{}",
            outcome.result
        );
    }
}

/// Reads are never put to the user, so a hook that wants one asked about gets
/// it refused instead of run.
#[cfg(unix)]
#[tokio::test]
async fn a_hook_that_asks_about_a_read_refuses_it() {
    let outcome = run_call(
        ApprovalMode::Trust,
        PermissionsConfig::default(),
        Some(asking_hook()),
        |_| tool_call("read_file", json!({ "path": "dep.txt" })),
        "",
        true,
    )
    .await;
    assert_eq!(outcome.approvals, 0);
    assert!(
        !outcome.result.contains("a file research can depend on"),
        "{}",
        outcome.result
    );
    assert!(outcome.result.contains("look first"), "{}", outcome.result);
}
