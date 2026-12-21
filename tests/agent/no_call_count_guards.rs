//! No call count pauses a tool, nudges the model or ends its run: a long
//! investigation, or a todo step that takes many calls before its edit, keeps
//! every tool and gets no runtime note for it.
use builder_app::agent::{Agent, AgentEvent, ApprovalMode, MacroPhaseRouter, RunOptions, SYSTEM};
use builder_config::{Profile, RoleRouting, RoleTarget};
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_provider::{Event, Provider};
use builder_store::{Store, ToolOutcome};
use builder_tools::Workspace;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Mutex;

type Request = (Vec<Message>, Vec<Value>);

struct Replies {
    replies: Mutex<Vec<Message>>,
    requests: Mutex<Vec<Request>>,
}
impl Provider for Replies {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        _: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        self.requests
            .lock()
            .unwrap()
            .push((messages.to_vec(), tools.to_vec()));
        let mut replies = self.replies.lock().unwrap();
        anyhow::ensure!(!replies.is_empty(), "Unexpected model call");
        Ok(replies.remove(0))
    }
}

fn call(id: &str, name: &str, arguments: Value) -> Message {
    let mut message = Message::text(Role::Assistant, "");
    message.tool_calls.push(ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: Function {
            name: name.into(),
            arguments: arguments.to_string(),
        },
    });
    message
}

struct Fixture {
    _home: tempfile::TempDir,
    root: tempfile::TempDir,
    store: Store,
    session: String,
    calls: usize,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "alpha\n").unwrap();
        std::fs::write(root.path().join("b.txt"), "beta\n").unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create(
                "nudge",
                "test",
                Workspace::unenforced(root.path()).unwrap().root(),
                SYSTEM,
            )
            .unwrap();
        store
            .append(&session, &Message::text(Role::User, "change a.txt"))
            .unwrap();
        Self {
            _home: home,
            root,
            store,
            session,
            calls: 0,
        }
    }

    /// Record a completed call as if an earlier run had executed it.
    fn record(&mut self, name: &str, arguments: Value, outcome: ToolOutcome) {
        self.calls += 1;
        let id = format!("seed_{}", self.calls);
        self.store
            .append(&self.session, &call(&id, name, arguments))
            .unwrap();
        self.store.claim_tool(&self.session, &id).unwrap();
        self.store
            .complete_tool_with_outcome(&self.session, &id, "recorded", outcome)
            .unwrap();
    }

    fn say(&mut self, text: &str) {
        self.store
            .append(&self.session, &Message::text(Role::User, text))
            .unwrap();
    }

    fn plan(&mut self, current: usize) {
        let todos = (1..=3)
            .map(|n| {
                let status = match n.cmp(&current) {
                    std::cmp::Ordering::Less => "completed",
                    std::cmp::Ordering::Equal => "in_progress",
                    std::cmp::Ordering::Greater => "pending",
                };
                json!({"content": format!("edit part {n}"), "status": status})
            })
            .collect::<Vec<_>>();
        self.record(
            "todo_write",
            json!({ "todos": todos }),
            ToolOutcome::Succeeded,
        );
    }

    /// Reads of files never read before, so every one is new evidence.
    fn fresh_reads(&mut self, count: usize) {
        for _ in 0..count {
            let path = format!("src/file{}.rs", self.calls);
            self.record("read_file", json!({ "path": path }), ToolOutcome::Succeeded);
        }
    }

    fn reads(&mut self, path: &str, count: usize) {
        for _ in 0..count {
            self.record("read_file", json!({ "path": path }), ToolOutcome::Succeeded);
        }
    }

    async fn run(
        &mut self,
        approval: ApprovalMode,
        replies: Vec<Message>,
    ) -> (Vec<Request>, Vec<AgentEvent>) {
        self.run_routed(approval, replies, None).await
    }

    /// Run as `/escalate` leaves the session: on the reviewer, which here is
    /// the session's own profile, so no model changes.
    async fn run_reviewing(&mut self, replies: Vec<Message>) -> (Vec<Request>, Vec<AgentEvent>) {
        let profile = Profile {
            routing: RoleRouting {
                reviewer: Some(RoleTarget {
                    profile: Some("local".into()),
                    model: None,
                }),
                ..RoleRouting::default()
            },
            ..Profile::default()
        };
        let profiles = BTreeMap::from([("local".to_owned(), profile.clone())]);
        let mut router = MacroPhaseRouter::new("local".into(), profile, profiles);
        let proposal = router.propose_escalation(None).unwrap();
        router.commit(proposal).unwrap();
        assert!(router.reviewing());
        self.run_routed(ApprovalMode::Trust, replies, Some(&mut router))
            .await
    }

    async fn run_routed(
        &mut self,
        approval: ApprovalMode,
        replies: Vec<Message>,
        router: Option<&mut MacroPhaseRouter>,
    ) -> (Vec<Request>, Vec<AgentEvent>) {
        let mut profile = Profile::default();
        profile.pipeline.completion_gate = false;
        let mut agent = Agent::new(
            Replies {
                replies: Mutex::new(replies),
                requests: Mutex::new(Vec::new()),
            },
            profile,
            Workspace::unenforced(self.root.path()).unwrap(),
            self.session.clone(),
            approval,
            // Above the final-rounds budget notice, which varies per round.
            Some(20),
        );
        let mut events = Vec::new();
        agent
            .run_with_options(
                &mut self.store,
                &mut |event| {
                    if matches!(event, AgentEvent::ExplorationRecovery { .. }) {
                        events.push(event);
                    }
                },
                &mut |_| true,
                RunOptions {
                    router,
                    subagents: None,
                },
            )
            .await
            .unwrap();
        (agent.provider.requests.into_inner().unwrap(), events)
    }
}

fn done() -> Message {
    Message::text(Role::Assistant, "done")
}

fn tool_names(request: &Request) -> Vec<&str> {
    request
        .1
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect()
}

const EVERY_TOOL: [&str; 9] = [
    "list_files",
    "search",
    "subagent",
    "read_file",
    "write_file",
    "edit_file",
    "multi_edit",
    "todo_write",
    "shell",
];

fn assert_every_tool(request: &Request) {
    let tools = tool_names(request);
    for name in EVERY_TOOL {
        assert!(tools.contains(&name), "{name} missing from {tools:?}");
    }
}

/// No message after the saved history mentions a call count, a pause or a
/// conclusion.
fn assert_no_guard_note(request: &Request) {
    let text = serde_json::to_string(&request.0).unwrap();
    for phrase in [
        "Builder runtime note",
        "Progress check",
        "without a file change",
        "is paused",
        "Conclude",
        "without new inspection evidence",
    ] {
        assert!(!text.contains(phrase), "{phrase:?} in {text}");
    }
}

#[tokio::test]
async fn repeated_reads_with_no_plan_keep_every_tool_and_get_no_note() {
    let mut fixture = Fixture::new();
    // Far past the retired 12-call check and 100-call conclusion.
    fixture.reads("a.txt", 120);
    let replies = vec![
        call("search", "search", json!({"query":"alpha"})),
        call("list", "list_files", json!({})),
        call("read", "read_file", json!({"path":"a.txt"})),
        done(),
    ];
    let (requests, events) = fixture.run(ApprovalMode::Trust, replies).await;
    assert_eq!(requests.len(), 4);
    assert!(events.is_empty(), "{events:?}");
    for request in &requests {
        assert_eq!(request.1, requests[0].1, "tool schemas stay static");
        assert_every_tool(request);
        assert_no_guard_note(request);
    }
    let outcomes = fixture.store.tool_outcomes(&fixture.session).unwrap();
    for id in ["search", "list", "read"] {
        assert_eq!(outcomes[id], ToolOutcome::Succeeded, "{id}");
    }
    assert_eq!(
        fixture
            .store
            .messages(&fixture.session)
            .unwrap()
            .last()
            .and_then(|message| message.content.as_deref()),
        Some("done")
    );
}

#[tokio::test]
async fn a_todo_step_that_takes_many_calls_before_its_edit_keeps_every_tool() {
    for approval in [ApprovalMode::Trust, ApprovalMode::ReadOnly] {
        let mut fixture = Fixture::new();
        fixture.plan(2);
        // Past both retired edit-focus stages (16 and 32 calls).
        fixture.fresh_reads(40);
        fixture.say("continue");
        fixture.reads("a.txt", 10);
        let (requests, events) = fixture
            .run(
                approval,
                vec![
                    call("search", "search", json!({"query":"alpha"})),
                    call("read", "read_file", json!({"path":"b.txt"})),
                    call(
                        "symbols",
                        "research",
                        json!({"request": {"operation": "symbols", "query": "alpha"}}),
                    ),
                    done(),
                ],
            )
            .await;
        assert!(events.is_empty(), "{events:?}");
        for request in &requests {
            assert_no_guard_note(request);
        }
        if approval == ApprovalMode::Trust {
            assert_every_tool(&requests[0]);
        }
        let outcomes = fixture.store.tool_outcomes(&fixture.session).unwrap();
        for id in ["search", "read"] {
            assert_eq!(
                outcomes[id],
                ToolOutcome::Succeeded,
                "{id} under {approval:?}"
            );
        }
        let symbols = fixture
            .store
            .tool_result(&fixture.session, "symbols")
            .unwrap()
            .unwrap();
        assert!(!symbols.starts_with("NOT RUN"), "{symbols}");
        // The current item is still named, without telling the model to stop
        // reading.
        let packet = requests[0].0.last().unwrap().content.as_deref().unwrap();
        assert!(packet.contains("Current item: 2. edit part 2"), "{packet}");
        assert!(!packet.contains("re-read"), "{packet}");
    }
}

#[tokio::test]
async fn a_requested_review_reads_and_searches_freely() {
    let mut fixture = Fixture::new();
    fixture.plan(1);
    fixture.fresh_reads(40);
    let (requests, events) = fixture
        .run_reviewing(vec![
            call("review_search", "search", json!({"query": "alpha"})),
            call("review_read", "read_file", json!({"path": "a.txt"})),
            done(),
        ])
        .await;
    assert!(events.is_empty(), "{events:?}");
    let outcomes = fixture.store.tool_outcomes(&fixture.session).unwrap();
    assert_eq!(outcomes["review_search"], ToolOutcome::Succeeded);
    assert_eq!(outcomes["review_read"], ToolOutcome::Succeeded);
    for request in &requests {
        assert_no_guard_note(request);
    }
}

#[tokio::test]
async fn a_run_has_no_round_budget_unless_one_is_requested() {
    let mut f = Fixture::new();
    // Twenty more rounds than the retired default of 100, each with new
    // evidence, so only a round budget could stop the run.
    let rounds = 120;
    let mut replies = Vec::new();
    for n in 0..rounds {
        let path = format!("part{n}.txt");
        std::fs::write(f.root.path().join(&path), format!("part {n}\n")).unwrap();
        replies.push(call(&format!("r{n}"), "read_file", json!({ "path": path })));
    }
    replies.push(done());
    let agent = Agent::new(
        Replies {
            replies: Mutex::new(replies),
            requests: Mutex::new(Vec::new()),
        },
        Profile {
            context_tokens: Some(400_000),
            auto_compact: false,
            ..Profile::default()
        },
        Workspace::unenforced(f.root.path()).unwrap(),
        f.session.clone(),
        ApprovalMode::Trust,
        None,
    );
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    assert_eq!(agent.provider.requests.lock().unwrap().len(), rounds + 1);
    assert_eq!(
        f.store
            .messages(&f.session)
            .unwrap()
            .last()
            .and_then(|message| message.content.as_deref()),
        Some("done")
    );
}

/// The saved history is a prefix of every request. Request-only context
/// (packets, budget notice, continuation) is regenerated per round, so it
/// trails the history; placing it first would change the prompt prefix every
/// round and defeat a server's prompt cache.
#[tokio::test]
async fn saved_history_is_the_prefix_of_every_request() {
    let mut fixture = Fixture::new();
    fixture.plan(1);
    fixture.reads("a.txt", 3);
    fixture.reads("./b.txt", 7);
    let history = fixture.store.messages(&fixture.session).unwrap();
    let (requests, _) = fixture.run(ApprovalMode::Trust, vec![done()]).await;
    let request = &requests[0].0;
    assert!(
        request.len() > history.len(),
        "the todo packet was expected"
    );
    // Only stable, per-session system notices may precede the history (they
    // merge into the system block); the history itself is contiguous and
    // untouched; everything after it is request-only.
    let start = request.iter().position(|m| m == &history[0]).unwrap();
    assert!(request[..start].iter().all(|m| m.role == Role::System));
    assert_eq!(&request[start..start + history.len()], &history[..]);
    assert_eq!(history[0].content.as_deref(), Some(SYSTEM));
    assert!(
        request[start + history.len()..]
            .iter()
            .all(|m| m.tool_call_id.is_none())
    );
}
