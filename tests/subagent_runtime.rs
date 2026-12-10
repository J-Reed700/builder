//! Subagents: parallel, read-only, durable child sessions whose reports are
//! the only thing the parent's context receives.
use builder::agent::{Agent, AgentEvent, ApprovalMode, SYSTEM};
use builder_core::{
    config::Profile,
    protocol::{Function, Message, Role, ToolCall, Usage},
    store::{Store, ToolOutcome},
};
use builder_provider::{Event, Provider};
use builder_tools::{Action, Workspace};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Mutex, time::Duration};

/// Each model request: whether a subagent sent it, its messages and tools.
type Recorded = Vec<(bool, Vec<Message>, Vec<Value>)>;

/// Answers the parent from a script and each subagent from a script keyed
/// by its delegated prompt. Children can be required to overlap.
struct Router {
    parent: Mutex<Vec<Message>>,
    children: Mutex<HashMap<String, Vec<Message>>>,
    requests: Mutex<Recorded>,
    /// Output allowance of each request, in order.
    budgets: Mutex<Vec<usize>>,
    overlap: Option<tokio::sync::Barrier>,
    /// When set, the parent's replies report this share of its request
    /// (numerator, denominator), as a server does after counting the prompt.
    parent_usage: Option<(usize, usize)>,
}

/// A scripted reply with this content fails as a truncated response.
const OUTPUT_LIMIT: &str = "<output limit>";

impl Router {
    fn new(parent: Vec<Message>, children: Vec<(&str, Vec<Message>)>) -> Self {
        Self {
            parent: Mutex::new(parent),
            children: Mutex::new(
                children
                    .into_iter()
                    .map(|(prompt, replies)| (prompt.to_owned(), replies))
                    .collect(),
            ),
            requests: Mutex::new(vec![]),
            budgets: Mutex::new(vec![]),
            overlap: None,
            parent_usage: None,
        }
    }
    fn child_requests(&self) -> Vec<(Vec<Message>, Vec<Value>)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(child, _, _)| *child)
            .map(|(_, messages, tools)| (messages.clone(), tools.clone()))
            .collect()
    }
    fn parent_requests(&self) -> Vec<(Vec<Message>, Vec<Value>)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(child, _, _)| !*child)
            .map(|(_, messages, tools)| (messages.clone(), tools.clone()))
            .collect()
    }
}

impl Provider for Router {
    async fn parallel_capacity(&self) -> Option<usize> {
        Some(4)
    }

    async fn complete_with_budget(
        &self,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        self.budgets.lock().unwrap().push(max_output_tokens);
        self.complete(messages, tools, emit).await
    }

    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        let prompt = messages
            .iter()
            .find(|message| message.role == Role::User)
            .and_then(|message| message.content.clone())
            .unwrap_or_default();
        let child = messages.iter().any(|message| {
            message.role == Role::System
                && message
                    .content
                    .as_deref()
                    .is_some_and(|text| text.contains("Builder research subagent"))
        });
        let first_child_request = child
            && !messages
                .iter()
                .any(|message| message.role == Role::Assistant);
        self.requests
            .lock()
            .unwrap()
            .push((child, messages.to_vec(), tools.to_vec()));
        if first_child_request && let Some(overlap) = &self.overlap {
            tokio::time::timeout(Duration::from_secs(5), overlap.wait())
                .await
                .map_err(|_| anyhow::anyhow!("subagents did not run concurrently"))?;
        }
        let reply = if child {
            let mut children = self.children.lock().unwrap();
            let script = children
                .get_mut(&prompt)
                .ok_or_else(|| anyhow::anyhow!("no script for subagent prompt {prompt:?}"))?;
            anyhow::ensure!(!script.is_empty(), "unexpected subagent request");
            script.remove(0)
        } else {
            let mut parent = self.parent.lock().unwrap();
            anyhow::ensure!(!parent.is_empty(), "unexpected parent request");
            parent.remove(0)
        };
        if reply.content.as_deref() == Some(OUTPUT_LIMIT) {
            return Err(builder_provider::OutputLimit.into());
        }
        if let (false, Some((share, of))) = (child, self.parent_usage) {
            let raw = builder::agent::estimate_tokens(messages)
                + serde_json::to_vec(tools).unwrap().len() / 2;
            emit(Event::Usage(Usage {
                prompt_tokens: Some((raw * share / of) as u64),
                ..Usage::default()
            }));
        }
        Ok(reply)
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

fn delegate(id: &str, description: &str, prompt: &str) -> (String, &'static str, Value) {
    (
        id.to_owned(),
        "subagent",
        json!({"description": description, "prompt": prompt}),
    )
}

struct Fixture {
    home: tempfile::TempDir,
    root: tempfile::TempDir,
    store: Store,
    session: String,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("notes.txt"), "RAW-FILE-CONTENT\n").unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create(
                "parent",
                "test",
                Workspace::unenforced(root.path()).unwrap().root(),
                SYSTEM,
            )
            .unwrap();
        store
            .append(
                &session,
                &Message::text(Role::User, "investigate the notes"),
            )
            .unwrap();
        Self {
            home,
            root,
            store,
            session,
        }
    }

    fn agent(&self, profile: Profile, provider: Router) -> Agent<Router> {
        Agent {
            extensions: None,
            provider,
            memory: None,
            profile,
            workspace: Workspace::unenforced(self.root.path()).unwrap(),
            session: self.session.clone(),
            approval: ApprovalMode::Trust,
            max_rounds: Some(6),
            utility: None,
            notes_shown: Default::default(),
        }
    }

    async fn run(&mut self, agent: &Agent<Router>) -> (anyhow::Result<()>, Vec<String>) {
        let mut events = Vec::new();
        let result = agent
            .run(
                &mut self.store,
                &mut |event| match event {
                    AgentEvent::ToolStarted { name, detail } => {
                        events.push(format!("start {name} {detail}"))
                    }
                    AgentEvent::ToolFinished {
                        name, note, failed, ..
                    } => events.push(format!(
                        "finish {name} failed={failed} {}",
                        note.unwrap_or_default()
                    )),
                    AgentEvent::SubagentProgress {
                        description,
                        actions,
                        ..
                    } => events.push(format!("progress {description} {actions}")),
                    AgentEvent::MemoryNotice(text) => events.push(format!("notice {text}")),
                    _ => {}
                },
                &mut |_| panic!("subagents and reads need no approval"),
            )
            .await;
        (result, events)
    }
}

fn tool_names(tools: &[Value]) -> Vec<&str> {
    tools
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect()
}

#[tokio::test]
async fn parallel_subagents_return_reports_without_their_raw_reads() {
    let mut f = Fixture::new();
    let (a, b) = (
        delegate("sub-a", "read the notes", "Report what notes.txt says."),
        delegate("sub-b", "check the layout", "List the workspace files."),
    );
    let mut router = Router::new(
        vec![
            calls(&[(&a.0, a.1, a.2), (&b.0, b.1, b.2)]),
            Message::text(Role::Assistant, "Both investigations are done."),
        ],
        vec![
            (
                "Report what notes.txt says.",
                vec![
                    calls(&[("a-read", "read_file", json!({"path":"notes.txt"}))]),
                    Message::text(Role::Assistant, "notes.txt:1 holds the marker."),
                ],
            ),
            (
                "List the workspace files.",
                vec![Message::text(Role::Assistant, "Only notes.txt exists.")],
            ),
        ],
    );
    router.overlap = Some(tokio::sync::Barrier::new(2));
    let agent = f.agent(Profile::default(), router);
    let (result, events) = f.run(&agent).await;
    result.unwrap();
    assert_eq!(
        events,
        [
            "start subagent read the notes",
            "start subagent check the layout",
            "progress read the notes 1",
            "finish subagent failed=false 1 tool calls",
            "finish subagent failed=false 0 tool calls",
        ]
    );

    let parent = agent.provider.parent_requests();
    assert!(tool_names(&parent[0].1).contains(&"subagent"));
    let prompt = serde_json::to_string(&parent[0].0).unwrap();
    assert!(prompt.contains("server reports 4 parallel inference slots"));
    assert!(prompt.contains("up to 4 research subagents concurrently"));
    let context = serde_json::to_string(&parent[1].0).unwrap();
    assert!(context.contains("notes.txt:1 holds the marker."));
    assert!(context.contains("Only notes.txt exists."));
    assert!(
        !context.contains("RAW-FILE-CONTENT"),
        "a subagent's reads must stay in its own context"
    );

    let children = agent.provider.child_requests();
    assert_eq!(children.len(), 3);
    for (_, tools) in &children {
        for name in tool_names(tools) {
            assert!(
                ["list_files", "read_file", "search", "code_search"].contains(&name),
                "subagent was offered {name}"
            );
        }
    }
    assert!(
        serde_json::to_string(&children)
            .unwrap()
            .contains("RAW-FILE-CONTENT")
    );

    let outcomes = f.store.tool_outcomes(&f.session).unwrap();
    assert_eq!(outcomes["sub-a"], ToolOutcome::Succeeded);
    assert_eq!(outcomes["sub-b"], ToolOutcome::Succeeded);

    // Child sessions are durable and inspectable, but never listed as chats.
    let listed = f.store.sessions().unwrap();
    assert_eq!(listed.len(), 1);
    let report = f.store.tool_result(&f.session, "sub-a").unwrap().unwrap();
    let child = report
        .lines()
        .next()
        .unwrap()
        .rsplit("session ")
        .next()
        .unwrap();
    let resolved = f.store.resolve(child).unwrap();
    assert!(resolved.title.starts_with("subagent · read the notes"));
    assert!(f.store.is_subagent(&resolved.id).unwrap());
    let reopened = Store::open(f.home.path()).unwrap();
    assert_eq!(reopened.sessions().unwrap().len(), 1);
    assert!(
        reopened
            .history_messages(&resolved.id)
            .unwrap()
            .iter()
            .any(|message| message.content.as_deref() == Some("notes.txt:1 holds the marker."))
    );
}

#[tokio::test]
async fn child_read_does_not_refresh_the_parents_stale_write_observation() {
    let mut f = Fixture::new();
    let task = delegate(
        "sub",
        "read the latest notes",
        "Read notes.txt and report its contents.",
    );
    let router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "The child reported the latest notes."),
        ],
        vec![(
            "Read notes.txt and report its contents.",
            vec![
                calls(&[("read", "read_file", json!({"path":"notes.txt"}))]),
                Message::text(Role::Assistant, "The latest notes say newer user content."),
            ],
        )],
    );
    let agent = f.agent(Profile::default(), router);
    agent
        .workspace
        .execute(&Action::ReadFile {
            path: "notes.txt".into(),
            start_line: None,
            end_line: None,
        })
        .await
        .unwrap();

    std::fs::write(f.root.path().join("notes.txt"), "newer user content\n").unwrap();
    let (result, _) = f.run(&agent).await;
    result.unwrap();
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(report.contains("newer user content"));

    let error = agent
        .workspace
        .execute(&Action::WriteFile {
            path: "notes.txt".into(),
            content: "stale parent overwrite".into(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changed since it was read"));
    assert_eq!(
        std::fs::read_to_string(f.root.path().join("notes.txt")).unwrap(),
        "newer user content\n"
    );
}

#[tokio::test]
async fn a_subagent_cannot_change_the_workspace_even_when_it_asks() {
    let mut f = Fixture::new();
    let task = delegate("sub", "look around", "Inspect the workspace.");
    let router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Reported."),
        ],
        vec![(
            "Inspect the workspace.",
            vec![
                calls(&[
                    (
                        "w",
                        "write_file",
                        json!({"path":"created.txt","content":"x"}),
                    ),
                    ("s", "shell", json!({"command":"touch shell.txt"})),
                ]),
                Message::text(Role::Assistant, "I could only read."),
            ],
        )],
    );
    // Even a parent trusted with every tool delegates read-only work.
    let agent = f.agent(Profile::default(), router);
    let (result, _) = f.run(&agent).await;
    result.unwrap();
    assert!(!f.root.path().join("created.txt").exists());
    assert!(!f.root.path().join("shell.txt").exists());
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(report.contains("I could only read."), "{report}");
    let child_context = serde_json::to_string(&agent.provider.child_requests()[1].0).unwrap();
    assert!(child_context.contains("DENIED"), "{child_context}");
}

#[tokio::test]
async fn a_subagent_has_no_round_budget() {
    let mut f = Fixture::new();
    // Ten more rounds than the retired default of 30, each with new evidence.
    let reads = 40;
    let mut script = Vec::new();
    for n in 0..reads {
        let name = format!("part{n}.txt");
        std::fs::write(f.root.path().join(&name), format!("part {n}\n")).unwrap();
        script.push(calls(&[(
            &format!("r{n}"),
            "read_file",
            json!({ "path": name }),
        )]));
    }
    script.push(Message::text(Role::Assistant, "All 40 parts read."));
    let task = delegate("sub", "read every part", "Read every part.");
    let router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Done."),
        ],
        vec![("Read every part.", script)],
    );
    let agent = f.agent(Profile::default(), router);
    f.run(&agent).await.0.unwrap();
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(
        report.starts_with("Subagent report · read every part · 40 tool calls"),
        "{report}"
    );
    assert!(report.contains("All 40 parts read."), "{report}");
    let children = agent.provider.child_requests();
    assert_eq!(children.len(), reads + 1);
    assert!(children.iter().all(|(_, tools)| !tools.is_empty()));
}

/// A 24k-token context that two 10 KiB reads fill to the point where a
/// subagent must report.
fn crowded(f: &Fixture) -> Profile {
    let line = format!("{}\n", "evidence ".repeat(8));
    for name in ["a.txt", "b.txt"] {
        std::fs::write(f.root.path().join(name), line.repeat(150)).unwrap();
    }
    Profile {
        context_tokens: 24576,
        max_output_tokens: 4096,
        ..Profile::default()
    }
}

#[tokio::test]
async fn a_full_subagent_reports_instead_of_compacting() {
    let mut f = Fixture::new();
    let profile = crowded(&f);
    let task = delegate("sub", "read big files", "Read the big files.");
    let router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Used the report."),
        ],
        vec![(
            "Read the big files.",
            vec![
                calls(&[
                    ("a", "read_file", json!({"path":"a.txt"})),
                    ("b", "read_file", json!({"path":"b.txt"})),
                ]),
                Message::text(Role::Assistant, "Both files repeat one evidence line."),
            ],
        )],
    );
    let agent = f.agent(profile, router);
    f.run(&agent).await.0.unwrap();
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(
        report.contains("Both files repeat one evidence line."),
        "{report}"
    );
    // No summarization request: the report follows the round that filled it.
    let children = agent.provider.child_requests();
    assert_eq!(children.len(), 2);
    assert!(children[1].1.is_empty());
    assert!(
        serde_json::to_string(&children[1].0)
            .unwrap()
            .contains("Stop investigating")
    );
}

#[tokio::test]
async fn a_truncated_report_is_retried_with_more_room() {
    let mut f = Fixture::new();
    let task = delegate("sub", "dig deep", "Keep reading.");
    let router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Used the report."),
        ],
        vec![(
            "Keep reading.",
            vec![
                calls(&[
                    ("a", "read_file", json!({"path":"a.txt"})),
                    ("b", "read_file", json!({"path":"b.txt"})),
                ]),
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                Message::text(Role::Assistant, "Report written with more room."),
            ],
        )],
    );
    let profile = crowded(&f);
    let default = profile.max_output_tokens;
    let agent = f.agent(profile, router);
    f.run(&agent).await.0.unwrap();
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(report.starts_with("Subagent report"), "{report}");
    assert!(
        report.contains("Report written with more room."),
        "{report}"
    );
    // Parent, tool round, truncated report, larger report, parent.
    let budgets = agent.provider.budgets.lock().unwrap().clone();
    assert_eq!(budgets[2..4], [default, default * 2]);
}

#[tokio::test]
async fn a_subagent_starts_from_the_parents_prompt_calibration() {
    let mut f = Fixture::new();
    let prompt = "Read notes.";
    // A subagent that fills its window reports instead of investigating. Its
    // first request is judged on the conversation alone: its system prompt
    // plus the task, which the estimator counts as `raw`. The window below
    // puts the report threshold where `raw` plus the room reserved for a
    // response and its retry just reaches it, so the raw estimate ends the
    // run before it starts. The server counted the parent's request at half
    // its estimate, and the parent's measurement carries over to the child
    // (whose conversation is shorter than the parent's), so the child's first
    // request is about half of `raw` and fits with room to spare.
    let raw = builder::agent::estimate_tokens(&[
        Message::text(Role::System, builder::agent::subagent::SYSTEM),
        Message::text(Role::User, prompt),
    ]);
    let (context_tokens, compact_at_percent) = (20_000, 20);
    let threshold = context_tokens * compact_at_percent / 100;
    // The allowance is doubled for the retry, so reserve half of what is left.
    let max_output_tokens = (threshold - raw).div_ceil(2);
    let reserved = 2 * max_output_tokens;
    let profile = Profile {
        context_tokens,
        max_output_tokens,
        compact_at_percent: compact_at_percent as u8,
        auto_compact: false,
        ..Profile::default()
    };
    assert!(
        raw + reserved >= threshold && raw * 3 / 4 + reserved < threshold,
        "premise: raw {raw} + {reserved} must reach {threshold}; three quarters of it must not"
    );
    let task = delegate("sub", "look", prompt);
    let mut router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Used the report."),
        ],
        vec![(prompt, vec![Message::text(Role::Assistant, "Looked.")])],
    );
    router.parent_usage = Some((1, 2));
    let agent = f.agent(profile, router);
    f.run(&agent).await.0.unwrap();
    // It investigated (with tools) rather than going straight to a report.
    let children = agent.provider.child_requests();
    assert_eq!(children.len(), 1);
    assert!(!children[0].1.is_empty(), "the first request had no tools");
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(report.contains("Looked."), "{report}");
}

#[tokio::test]
async fn a_subagent_still_runs_when_the_parents_calibration_cannot_be_copied() {
    let mut f = Fixture::new();
    // The parent's own sample saves; only the child's insert is refused.
    rusqlite::Connection::open(f.home.path().join("builder.sqlite3"))
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER refuse_child_samples BEFORE INSERT ON usage_samples
             WHEN NEW.session_id != '{}'
             BEGIN SELECT RAISE(ABORT, 'read-only'); END;",
            f.session
        ))
        .unwrap();
    let task = delegate("sub", "look", "Look around.");
    let mut router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Used the report."),
        ],
        vec![(
            "Look around.",
            vec![Message::text(Role::Assistant, "Nothing odd.")],
        )],
    );
    router.parent_usage = Some((1, 2));
    let agent = f.agent(Profile::default(), router);
    let (result, events) = f.run(&agent).await;
    result.unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("notice Prompt-size calibration not copied")),
        "{events:?}"
    );
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(report.contains("Nothing odd."), "{report}");
}

#[tokio::test]
async fn a_report_starts_from_the_allowance_its_run_grew_to() {
    let mut f = Fixture::new();
    let task = delegate("sub", "dig deep", "Keep reading.");
    let router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Used the report."),
        ],
        vec![(
            "Keep reading.",
            vec![
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                calls(&[
                    ("a", "read_file", json!({"path":"a.txt"})),
                    ("b", "read_file", json!({"path":"b.txt"})),
                ]),
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                Message::text(Role::Assistant, "Report written with more room."),
            ],
        )],
    );
    let profile = crowded(&f);
    let default = profile.max_output_tokens;
    let agent = f.agent(profile, router);
    f.run(&agent).await.0.unwrap();
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(
        report.contains("Report written with more room."),
        "{report}"
    );
    // Parent, cut-off round, larger round, report from that allowance, its
    // larger retry, parent. The run's last response succeeded, which already
    // re-armed the allowance, so the report may grow once more even though
    // the run itself had grown.
    let budgets = agent.provider.budgets.lock().unwrap().clone();
    assert_eq!(budgets[1..4], [default, default * 2, default * 2]);
    // The report's retry would double 8,192 to 16,384, but only 10,787 fits:
    // the 24,576 window less the 1,024 headroom and the child's 12,765-token
    // history.
    assert_eq!(budgets[4], 10_787, "{budgets:?}");
}

#[tokio::test]
async fn a_subagent_starts_from_its_profiles_allowance_even_after_the_parent_grew() {
    let mut f = Fixture::new();
    let task = delegate("sub", "look", "Look around.");
    let router = Router::new(
        vec![
            Message::text(Role::Assistant, OUTPUT_LIMIT),
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Used the report."),
        ],
        vec![(
            "Look around.",
            vec![Message::text(Role::Assistant, "Nothing odd.")],
        )],
    );
    let profile = Profile::default();
    let default = profile.max_output_tokens;
    let agent = f.agent(profile, router);
    f.run(&agent).await.0.unwrap();
    // Parent, its larger retry, which delegates, then the child.
    let budgets = agent.provider.budgets.lock().unwrap().clone();
    assert_eq!(budgets[..3], [default, default * 2, default], "{budgets:?}");
}

#[tokio::test]
async fn a_report_gets_its_own_growth_step_after_a_run_that_retried_in_vain() {
    let mut f = Fixture::new();
    let task = delegate("sub", "dig deep", "Keep reading.");
    let router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Used the report."),
        ],
        vec![(
            "Keep reading.",
            vec![
                // The run's response is cut off, its one larger retry is cut
                // off too, and the run stops with the allowance spent.
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                // The report is a new response: cut off once, it may grow.
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                Message::text(Role::Assistant, "Report written with more room."),
            ],
        )],
    );
    // A small starting allowance keeps every doubling well inside the window.
    let profile = Profile {
        max_output_tokens: 4096,
        ..Profile::default()
    };
    let default = profile.max_output_tokens;
    let agent = f.agent(profile, router);
    f.run(&agent).await.0.unwrap();
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(
        report.contains("Report written with more room."),
        "{report}"
    );
    // Parent, cut-off round, its retry, report from the grown allowance, the
    // report's own larger retry, parent.
    let budgets = agent.provider.budgets.lock().unwrap().clone();
    assert_eq!(
        budgets[1..5],
        [default, default * 2, default * 2, default * 4]
    );
}

#[tokio::test]
async fn a_subagent_that_cannot_write_a_report_returns_its_evidence() {
    let mut f = Fixture::new();
    let task = delegate("sub", "dig deep", "Keep reading.");
    let router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Used the evidence."),
        ],
        vec![(
            "Keep reading.",
            vec![
                calls(&[
                    ("a", "read_file", json!({"path":"a.txt"})),
                    ("b", "read_file", json!({"path":"b.txt"})),
                    ("s1", "search", json!({"query":"RAW", "glob":"*.txt"})),
                ]),
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                Message::text(Role::Assistant, OUTPUT_LIMIT),
            ],
        )],
    );
    let profile = crowded(&f);
    let agent = f.agent(profile, router);
    let (result, events) = f.run(&agent).await;
    result.unwrap();
    assert!(
        events.contains(
            &"finish subagent failed=false 3 tool calls · no written report, evidence returned"
                .to_owned()
        ),
        "{events:?}"
    );
    let evidence = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(
        evidence.starts_with("Subagent evidence · dig deep · 3 tool calls · session "),
        "{evidence}"
    );
    assert!(evidence.contains("output limit"), "{evidence}");
    // Reads are listed by path; what searches found is quoted.
    assert!(evidence.contains("Read (2): a.txt, b.txt"), "{evidence}");
    assert!(
        evidence.contains("1. search RAW in *.txt → 1 line\n   notes.txt:1: RAW-FILE-CONTENT"),
        "{evidence}"
    );
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap()["sub"],
        ToolOutcome::Succeeded
    );
    // The parent continued with the evidence instead of an error.
    let context = serde_json::to_string(&agent.provider.parent_requests()[1].0).unwrap();
    assert!(context.contains("Subagent evidence"));
}

#[tokio::test]
async fn disabled_subagents_are_hidden_and_reject_queued_calls() {
    let mut f = Fixture::new();
    let task = delegate("queued", "anything", "Anything.");
    f.store
        .append(&f.session, &calls(&[(&task.0, task.1, task.2)]))
        .unwrap();
    let mut profile = Profile::default();
    profile.pipeline.subagents = false;
    let agent = f.agent(
        profile,
        Router::new(
            vec![Message::text(Role::Assistant, "Worked without delegation.")],
            vec![],
        ),
    );
    let (result, events) = f.run(&agent).await;
    result.unwrap();
    assert_eq!(
        events[1],
        "finish subagent failed=true Subagents are disabled by pipeline configuration"
    );
    assert!(
        f.store
            .tool_result(&f.session, "queued")
            .unwrap()
            .unwrap()
            .contains("disabled by pipeline configuration")
    );
    assert!(!tool_names(&agent.provider.parent_requests()[0].1).contains(&"subagent"));
    assert!(agent.provider.child_requests().is_empty());
}

#[tokio::test]
async fn advertised_four_slots_run_four_subagents_together() {
    let mut f = Fixture::new();
    let prompts = [
        "Investigate A",
        "Investigate B",
        "Investigate C",
        "Investigate D",
    ];
    let args: Vec<_> = prompts
        .iter()
        .enumerate()
        .map(|(i, prompt)| delegate(&format!("capacity-{i}"), prompt, prompt))
        .collect();
    let batch: Vec<_> = args
        .iter()
        .map(|(id, name, args)| (id.as_str(), *name, args.clone()))
        .collect();
    let mut router = Router::new(
        vec![
            calls(&batch),
            Message::text(Role::Assistant, "All four reports received."),
        ],
        prompts
            .iter()
            .map(|prompt| {
                (
                    *prompt,
                    vec![Message::text(Role::Assistant, "Investigation complete.")],
                )
            })
            .collect(),
    );
    router.overlap = Some(tokio::sync::Barrier::new(4));
    let agent = f.agent(Profile::default(), router);
    f.run(&agent).await.0.unwrap();
    assert_eq!(agent.provider.child_requests().len(), 4);
}
