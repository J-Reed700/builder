//! Subagents: parallel, read-only, durable child sessions whose reports are
//! the only thing the parent's context receives.
use builder_app::agent::{Agent, AgentEvent, ApprovalMode, SYSTEM};
use builder_config::Profile;
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::protocol::{Function, Message, Role, ToolCall, Usage};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_provider::{Event, Provider};
use builder_store::{Store, ToolOutcome};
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
                    .is_some_and(|text| text.contains("Buildog research subagent"))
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
            let raw = builder_app::agent::estimate_tokens(messages)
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
        Agent::new(
            provider,
            profile,
            Workspace::unenforced(self.root.path()).unwrap(),
            self.session.clone(),
            ApprovalMode::Trust,
            Some(6),
        )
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
    assert!(prompt.contains("server takes 4 requests at once"));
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
            hashline: false,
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
    for tool in ["write_file", "shell"] {
        let refusal = format!("DENIED: tool '{tool}' is not available in this run");
        assert!(child_context.contains(&refusal), "{child_context}");
    }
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

#[tokio::test]
async fn a_run_that_only_repeats_itself_stops() {
    let mut f = Fixture::new();
    std::fs::write(f.root.path().join("a.txt"), "one\n").unwrap();
    let script = (0..150)
        .map(|n| calls(&[(&format!("r{n}"), "read_file", json!({ "path": "a.txt" }))]))
        .collect();
    let mut agent = f.agent(Profile::default(), Router::new(script, vec![]));
    agent.max_rounds = None;
    let error = f.run(&agent).await.0.unwrap_err().to_string();
    assert!(error.contains("only repeated earlier calls"), "{error}");
    // The first read was news; a hundred repeats of it were enough.
    assert_eq!(f.store.tool_outcomes(&f.session).unwrap().len(), 101);
}

/// A 24k-token context that two 10 KiB reads fill past `compact_at_percent`
/// when paired with tool definitions and reserved output, so a subagent must
/// report instead of compacting.
fn crowded(f: &Fixture) -> Profile {
    let line = format!("{}\n", "evidence ".repeat(8));
    for name in ["a.txt", "b.txt"] {
        std::fs::write(f.root.path().join(name), line.repeat(150)).unwrap();
    }
    Profile {
        context_tokens: Some(24576),
        max_output_tokens: 4096,
        compact_at_percent: 72,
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
async fn subagent_is_not_cut_off_at_25_percent_when_max_output_is_half_the_window() {
    let mut f = Fixture::new();
    let line = format!("{}\n", "evidence ".repeat(8));
    std::fs::write(f.root.path().join("a.txt"), line.repeat(150)).unwrap();
    std::fs::write(f.root.path().join("b.txt"), "small file\n").unwrap();
    // 32k window with max_output_tokens = 16k and compact_at_percent = 75:
    // Previously `largest_output().min(window / 2)` reserved 16k (50%), cutting
    // off subagents as soon as history exceeded 25% (~8k tokens). With actual
    // reserved output (25% = 8,192), reading `a.txt` (~6k) leaves plenty of
    // room for a second tool round before reporting.
    let profile = Profile {
        context_tokens: Some(32_768),
        max_output_tokens: 16_384,
        compact_at_percent: 75,
        ..Profile::default()
    };
    let task = delegate("sub", "read both", "Read a.txt then b.txt.");
    let router = Router::new(
        vec![
            calls(&[(&task.0, task.1, task.2)]),
            Message::text(Role::Assistant, "Done."),
        ],
        vec![(
            "Read a.txt then b.txt.",
            vec![
                calls(&[("a", "read_file", json!({"path":"a.txt"}))]),
                calls(&[("b", "read_file", json!({"path":"b.txt"}))]),
                Message::text(Role::Assistant, "Read both a.txt and b.txt."),
            ],
        )],
    );
    let agent = f.agent(profile, router);
    f.run(&agent).await.0.unwrap();
    let report = f.store.tool_result(&f.session, "sub").unwrap().unwrap();
    assert!(
        report.contains("Read both a.txt and b.txt."),
        "subagent should not be cut off early after one 6k read: {report}"
    );
    // All 3 child requests ran with tools (never cut off into forced report).
    let children = agent.provider.child_requests();
    assert_eq!(children.len(), 3);
    assert!(children.iter().all(|(_, tools)| !tools.is_empty()));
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
    let raw = builder_app::agent::estimate_tokens(&[
        Message::text(Role::System, builder_app::agent::subagent::SYSTEM),
        Message::text(Role::User, prompt),
    ]);
    let (context_tokens, compact_at_percent) = (20_000, 20);
    let threshold = context_tokens * compact_at_percent / 100;
    // The allowance is doubled for the retry, so reserve half of what is left.
    let max_output_tokens = (threshold - raw).div_ceil(2);
    let reserved = 2 * max_output_tokens;
    let profile = Profile {
        context_tokens: Some(context_tokens),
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
    rusqlite::Connection::open(f.home.path().join("buildog.sqlite3"))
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
                // The run's response is cut off until the window has no more
                // to give, and the run stops.
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                // The report starts from half the window, so it may grow.
                Message::text(Role::Assistant, OUTPUT_LIMIT),
                Message::text(Role::Assistant, "Report written with more room."),
            ],
        )],
    );
    let profile = Profile {
        context_tokens: Some(32_768),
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
    // Parent, cut-off round and its retries, the report, its larger retry,
    // parent.
    let budgets = agent.provider.budgets.lock().unwrap().clone();
    assert_eq!(budgets[1..4], [default, default * 2, default * 4]);
    assert!((20_000..32_768).contains(&budgets[4]), "{budgets:?}");
    assert_eq!(budgets[5], 16_384, "{budgets:?}");
    assert!((20_000..32_768).contains(&budgets[6]), "{budgets:?}");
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

#[derive(Clone)]
struct ManagedChildScript {
    steps: std::sync::Arc<Mutex<std::collections::VecDeque<ManagedChildStep>>>,
    models_seen: std::sync::Arc<Mutex<Vec<String>>>,
}

type ManagedChildStep = Box<dyn Fn(&[Message]) -> anyhow::Result<Message> + Send + Sync>;

struct ManagedChildDyn {
    model: String,
    script: ManagedChildScript,
}

impl Provider for ManagedChildDyn {
    async fn context_capacity_for(&self, _model: &str) -> Option<usize> {
        Some(131_072)
    }

    async fn complete(
        &self,
        messages: &[Message],
        _tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        self.script
            .models_seen
            .lock()
            .unwrap()
            .push(self.model.clone());
        emit(Event::Usage(Usage {
            prompt_tokens: Some(150),
            completion_tokens: Some(50),
            ..Usage::default()
        }));
        let step = self
            .script
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Box::new(|_| Ok(Message::text(Role::Assistant, "done"))));
        step(messages)
    }
}

struct ManagedProvider {
    parent_steps: Mutex<std::collections::VecDeque<Message>>,
    child_script: ManagedChildScript,
    gate_model: Mutex<Option<String>>,
    switches: Mutex<Vec<String>>,
}

impl ManagedProvider {
    fn new(
        parent_steps: Vec<Message>,
        child_steps: Vec<ManagedChildStep>,
        gate_model: Option<&str>,
    ) -> Self {
        Self {
            parent_steps: Mutex::new(parent_steps.into()),
            child_script: ManagedChildScript {
                steps: std::sync::Arc::new(Mutex::new(child_steps.into())),
                models_seen: std::sync::Arc::new(Mutex::new(Vec::new())),
            },
            gate_model: Mutex::new(gate_model.map(str::to_owned)),
            switches: Mutex::new(Vec::new()),
        }
    }
}

impl Provider for ManagedProvider {
    async fn parallel_capacity(&self) -> Option<usize> {
        Some(4)
    }

    async fn gate_status(&self) -> Option<builder_provider::GateStatus> {
        self.gate_model
            .lock()
            .unwrap()
            .clone()
            .map(|active_model| builder_provider::GateStatus {
                active_model: Some(active_model),
                switching_to: None,
                switcher_models: vec!["planner-model".into(), "implementer-model".into()],
                per_slot_context: Some(131_072),
                total_slots: Some(4),
                backend_aliases: Vec::new(),
            })
    }

    async fn switch_model(&self, model: &str) -> anyhow::Result<bool> {
        let mut gate = self.gate_model.lock().unwrap();
        if gate.is_some() {
            *gate = Some(model.to_owned());
            self.switches.lock().unwrap().push(model.to_owned());
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn background_provider(
        &self,
        profile: &Profile,
    ) -> anyhow::Result<Option<Box<dyn builder_provider::DynProvider + Send + Sync>>> {
        Ok(Some(Box::new(ManagedChildDyn {
            model: profile.model.clone(),
            script: self.child_script.clone(),
        })))
    }

    async fn complete(
        &self,
        _messages: &[Message],
        _tools: &[Value],
        _emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        Ok(self
            .parent_steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Message::text(Role::Assistant, "Parent finished.")))
    }
}

#[tokio::test]
async fn managed_background_subagent_returns_immediately_and_queues_completion_report() {
    use builder_app::agent::{RunOptions, SubagentManager};
    use builder_core::domain::subagent::{SubagentRepository, SubagentStatus};

    let mut f = Fixture::new();
    std::fs::write(f.root.path().join("notes.txt"), "secret-finding-42\n").unwrap();

    let manager = SubagentManager::new(true);
    // Held until the parent has answered: a report that finishes sooner goes
    // into the running turn instead of the queue.
    let answered = std::sync::Arc::new(std::sync::Barrier::new(2));
    let parent_answered = std::sync::Arc::clone(&answered);
    let provider = ManagedProvider::new(
        vec![
            calls(&[(
                "bg-1",
                "subagent",
                json!({
                    "description": "read notes",
                    "prompt": "inspect notes.txt",
                    "background": true
                }),
            )]),
            Message::text(Role::Assistant, "Continuing while background agent works."),
        ],
        vec![
            Box::new(move |_| {
                parent_answered.wait();
                Ok(calls(&[("r1", "read_file", json!({"path": "notes.txt"}))]))
            }),
            Box::new(|msgs| {
                let saw_file = msgs.iter().any(|m| {
                    m.content
                        .as_deref()
                        .is_some_and(|c| c.contains("secret-finding-42"))
                });
                assert!(saw_file, "child should have read notes.txt");
                Ok(Message::text(
                    Role::Assistant,
                    "Found secret-finding-42 in notes.txt.",
                ))
            }),
        ],
        None,
    );

    let mut agent = Agent::new(
        provider,
        Profile::default(),
        Workspace::unenforced(f.root.path()).unwrap(),
        f.session.clone(),
        ApprovalMode::Trust,
        None,
    );
    agent
        .run_with_options(
            &mut f.store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                router: None,
                subagents: Some(std::sync::Arc::clone(&manager)),
            },
        )
        .await
        .unwrap();

    answered.wait();

    let tool_out = f.store.tool_result(&f.session, "bg-1").unwrap().unwrap();
    assert!(
        tool_out.contains("Subagent started in background"),
        "expected immediate background launch reply, got: {tool_out}"
    );

    // Wait for the background worker to finish and enqueue its completion.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !manager.has_pending_completions(Some(&f.session)) && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let completions = manager.take_completions(Some(&f.session));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, SubagentStatus::Completed);
    assert_eq!(completions[0].actions, 1);
    assert!(completions[0].report.contains("secret-finding-42"));

    let persisted = f.store.list_subagents(&f.session).unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].status, SubagentStatus::Completed);
}

#[tokio::test]
async fn a_report_that_finishes_during_a_turn_reaches_its_next_request() {
    use builder_app::agent::{RunOptions, SubagentManager};
    use builder_core::domain::{
        session::TurnRepository,
        subagent::{SavedReport, SubagentFinishMeta, SubagentRepository, SubagentStatus},
    };

    let mut f = Fixture::new();
    let request = f.store.latest_user_seq(&f.session).unwrap();
    let router = Router::new(
        vec![
            calls(&[("read", "read_file", json!({"path": "notes.txt"}))]),
            Message::text(Role::Assistant, "The lock is the cause."),
        ],
        vec![],
    );
    let mut agent = f.agent(Profile::default(), router);
    let manager = SubagentManager::new(true);
    let mut notices = Vec::new();
    let (home, session) = (f.home.path().to_owned(), f.session.clone());
    agent
        .run_with_options(
            &mut f.store,
            &mut |event| match event {
                AgentEvent::ToolFinished { .. } => {
                    let mut store = Store::open(&home).unwrap();
                    let child = store
                        .create_subagent(&session, "sub", "find the cause", "system")
                        .unwrap();
                    let report = SavedReport {
                        text: "lock.rs:7 holds the lock.",
                        delivered: false,
                    };
                    store
                        .finish_subagent(
                            &child,
                            &SubagentFinishMeta {
                                status: SubagentStatus::Completed,
                                actions: 1,
                                context_used: 0,
                                context_window: None,
                                total_tokens: 0,
                                elapsed_ms: 0,
                                summary: None,
                                error: None,
                                report: Some(report),
                            },
                        )
                        .unwrap();
                    assert_eq!(manager.recover(&mut store, &session).unwrap(), 1);
                }
                AgentEvent::SubagentNotice(notice) => notices.push(notice),
                _ => {}
            },
            &mut |_| true,
            RunOptions {
                router: None,
                subagents: Some(std::sync::Arc::clone(&manager)),
            },
        )
        .await
        .unwrap();

    let requests = agent.provider.parent_requests();
    assert_eq!(requests.len(), 2);
    let has_report = |messages: &[Message]| {
        messages.iter().any(|message| {
            message
                .content
                .as_deref()
                .is_some_and(|text| text.contains("lock.rs:7 holds the lock."))
        })
    };
    assert!(!has_report(&requests[0].0));
    assert!(has_report(&requests[1].0));
    assert_eq!(notices, ["Subagent report received: find the cause"]);

    // Delivered once, and still the turn the user started.
    assert!(!manager.has_pending_completions(None));
    assert!(f.store.undelivered_reports(&f.session).unwrap().is_empty());
    assert_eq!(f.store.latest_user_seq(&f.session).unwrap(), request);
    assert_eq!(
        f.store.active_user_turn_seqs(&f.session).unwrap(),
        [request]
    );
}

#[tokio::test]
async fn managed_foreground_subagent_crash_reports_failure_not_backgrounded() {
    use builder_app::agent::{RunOptions, SubagentManager};

    let mut f = Fixture::new();
    let manager = SubagentManager::new(false);
    let provider = ManagedProvider::new(
        vec![
            calls(&[(
                "fg-crash",
                "subagent",
                json!({
                    "description": "crashing task",
                    "prompt": "trigger panic",
                    "background": false
                }),
            )]),
            Message::text(Role::Assistant, "Observed subagent failure."),
        ],
        vec![Box::new(|_| panic!("boom in foreground subagent"))],
        None,
    );

    let mut agent = Agent::new(
        provider,
        Profile::default(),
        Workspace::unenforced(f.root.path()).unwrap(),
        f.session.clone(),
        ApprovalMode::Trust,
        None,
    );
    agent
        .run_with_options(
            &mut f.store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                router: None,
                subagents: Some(std::sync::Arc::clone(&manager)),
            },
        )
        .await
        .unwrap();

    let tool_out = f
        .store
        .tool_result(&f.session, "fg-crash")
        .unwrap()
        .unwrap();
    assert!(
        tool_out.contains("boom in foreground subagent"),
        "expected crash error, got: {tool_out}"
    );
    assert!(
        !tool_out.contains("moved to background"),
        "crashed foreground subagent must never report moved to background: {tool_out}"
    );
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap().get("fg-crash"),
        Some(&ToolOutcome::Failed)
    );
    assert_eq!(manager.active_count(Some(&f.session)), 0);
}

#[tokio::test]
async fn managed_gate_model_switch_defers_while_subagent_runs_and_pins_subsequent_subagents() {
    use builder_app::agent::{
        MacroPhase, RouteTransition, RunOptions, SubagentManager, TransitionReason,
    };
    use std::sync::{Arc, Barrier};

    let mut f = Fixture::new();
    let manager = SubagentManager::new(true);
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let entered_c = Arc::clone(&entered);
    let release_c = Arc::clone(&release);

    let profile = Profile {
        model: "planner-model".into(),
        base_url: "http://127.0.0.1:8099/v1".into(),
        ..Profile::default()
    };

    let provider = ManagedProvider::new(
        vec![
            // Round 1: launch background subagent on planner-model
            calls(&[(
                "bg-plan",
                "subagent",
                json!({
                    "description": "scan repo",
                    "prompt": "inspect code",
                    "background": true
                }),
            )]),
            Message::text(Role::Assistant, "Waiting on plan."),
        ],
        vec![
            Box::new(move |_| {
                entered_c.wait();
                release_c.wait();
                Ok(Message::text(Role::Assistant, "Plan scan complete."))
            }),
            Box::new(|_| Ok(Message::text(Role::Assistant, "Second scan complete."))),
        ],
        Some("planner-model"),
    );

    let mut agent = Agent::new(
        provider,
        profile.clone(),
        Workspace::unenforced(f.root.path()).unwrap(),
        f.session.clone(),
        ApprovalMode::Trust,
        None,
    );
    agent
        .run_with_options(
            &mut f.store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                router: None,
                subagents: Some(Arc::clone(&manager)),
            },
        )
        .await
        .unwrap();

    // Wait until the background subagent is definitely running on planner-model.
    entered.wait();

    // Attempt a routed same-endpoint switch to implementer-model while subagent runs.
    let transition = RouteTransition {
        from_phase: MacroPhase::Plan,
        to_phase: MacroPhase::Implement,
        from_profile: "local".into(),
        to_profile: "local".into(),
        from_model: "planner-model".into(),
        to_model: "implementer-model".into(),
        same_endpoint: true,
        target_profile: {
            let mut p = profile.clone();
            p.model = "implementer-model".into();
            p
        },
        reason: TransitionReason::ImplementationEntered,
    };
    // A switch the round can do without is put off at once.
    let deferrable = RouteTransition {
        reason: TransitionReason::PlanModeExited,
        ..transition.clone()
    };
    let mut notices = Vec::new();
    let applied = tokio::time::timeout(
        Duration::from_millis(500),
        agent.apply_transition_gated(&deferrable, Some(&manager), &mut |ev| {
            if let AgentEvent::SubagentNotice(msg) = ev {
                notices.push(msg);
            }
        }),
    )
    .await
    .expect("routed switch must defer immediately instead of hanging")
    .unwrap();
    assert!(!applied, "switch must defer while planner subagent runs");
    assert!(
        notices.iter().any(|n| n.contains("Deferring model switch")),
        "expected deferral notice, got: {notices:?}"
    );

    // The move to the implementer cannot be put off (the planner would be
    // refused every edit): it waits for the subagent, and cancelling the run
    // ends the wait without a switch.
    let mut notices = Vec::new();
    let waited = tokio::time::timeout(
        Duration::from_millis(300),
        agent.apply_transition_gated(&transition, Some(&manager), &mut |ev| {
            if let AgentEvent::SubagentNotice(msg) = ev {
                notices.push(msg);
            }
        }),
    )
    .await;
    assert!(
        waited.is_err(),
        "the implementation move waits for the subagent"
    );
    assert_eq!(
        notices,
        [
            "Waiting for 1 subagent on this endpoint to finish before switching to implementer-model (a todo list or a change started implementation)."
        ]
    );
    assert!(
        agent.provider.switches.lock().unwrap().is_empty(),
        "must not invoke switch_model while subagent is running"
    );

    // Let the planner subagent finish.
    release.wait();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.active_count(Some(&f.session)) > 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Now the same transition succeeds and pins implementer-model on this gate endpoint.
    let applied = agent
        .apply_transition_gated(&transition, Some(&manager), &mut |_| {})
        .await
        .unwrap();
    assert!(applied);
    assert_eq!(
        *agent.provider.switches.lock().unwrap(),
        vec!["implementer-model".to_owned()]
    );

    // A newly spawned background subagent requesting planner-model must be pinned
    // to implementer-model so it never reloads llama-gate back!
    let _ = manager.take_completions(Some(&f.session));
    agent.submit(&mut f.store, "spawn another check").unwrap();
    agent
        .provider
        .parent_steps
        .lock()
        .unwrap()
        .push_back(calls(&[(
            "bg-after",
            "subagent",
            json!({
                "description": "post-switch check",
                "prompt": "check",
                "model": "planner-model",
                "background": true
            }),
        )]));
    agent
        .provider
        .parent_steps
        .lock()
        .unwrap()
        .push_back(Message::text(Role::Assistant, "Done."));
    agent
        .run_with_options(
            &mut f.store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                router: None,
                subagents: Some(Arc::clone(&manager)),
            },
        )
        .await
        .unwrap();

    let after_out = f
        .store
        .tool_result(&f.session, "bg-after")
        .unwrap()
        .unwrap();
    assert!(
        after_out.contains("running on loaded model implementer-model instead of planner-model"),
        "expected pinning note in tool output, got: {after_out}"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while manager.active_count(Some(&f.session)) > 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let models_seen = agent
        .provider
        .child_script
        .models_seen
        .lock()
        .unwrap()
        .clone();
    assert_eq!(
        models_seen.last().map(String::as_str),
        Some("implementer-model")
    );
}
