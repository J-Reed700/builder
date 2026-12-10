//! `[permissions]` deny and ask, enforced where tools execute: in every approval
//! mode, for every kind of caller, and not undone by a hook.
//!
//! Each test runs a scripted model that asks for `touch <marker>`, a harmless
//! command whose effect is visible. A rule names `touch`; the marker file's
//! existence says whether the command ran.

use builder::agent::{Agent, ApprovalMode, SYSTEM};
use builder_core::{
    config::{Gate, PermissionsConfig, Profile},
    protocol::{Function, Message, Role, ToolCall},
    store::Store,
};
use builder_provider::{Event, Provider};
use builder_tools::{Action, HookRunner, Workspace, WorkspacePolicy};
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
    Message {
        role: Role::Assistant,
        content: None,
        tool_calls: vec![ToolCall {
            id: "call-1".into(),
            kind: "function".into(),
            function: Function {
                name: "shell".into(),
                arguments: json!({ "command": command }).to_string(),
            },
        }],
        ..Message::text(Role::Assistant, "")
    }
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
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let marker = work.path().join("marker");
    let command = command.replace("{marker}", &marker.display().to_string());
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("permissions", "t", work.path(), SYSTEM)
        .unwrap();
    let mut workspace = Workspace::open(
        work.path(),
        &Gate::unread(work.path()).unwrap(),
        &home.path().join("config"),
        WorkspacePolicy {
            permissions: rules,
            ..WorkspacePolicy::unenforced()
        },
    )
    .unwrap();
    if let Some(hooks) = hooks {
        workspace = workspace.with_hooks(hooks);
    }
    let agent = Agent {
        provider: Scripted(Mutex::new(
            [shell_call(&command), Message::text(Role::Assistant, "done")].into(),
        )),
        memory: None,
        extensions: None,
        profile: Profile::default(),
        workspace,
        session: session.clone(),
        approval,
        max_rounds: Some(4),
        utility: None,
        notes_shown: Default::default(),
    };
    agent.submit(&mut store, "go").unwrap();
    let mut approvals = 0;
    agent
        .run(&mut store, &mut |_| {}, &mut |_: &Action| {
            approvals += 1;
            answer
        })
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
        "[[pre_tool_use]]\nname = \"object\"\ncommand = \"echo no >&2; exit 2\"\n",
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
