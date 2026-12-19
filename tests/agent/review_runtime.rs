//! A `/review` run ends only with an accepted `review_report`: the tool is
//! offered only then, every request lists the calls the report may cite, a
//! final answer before the report is sent back, a report citing calls the
//! review never made is sent back, each finding is checked against the
//! output it cites before the report is accepted, and file writes are
//! refused whatever the approval mode.
use builder_app::agent::{Agent, AgentEvent, ApprovalMode, SYSTEM};
use builder_app::review::{Brief, HEADER, Item, Source};
use builder_config::Profile;
use builder_core::domain::{
    execution::{ExecutionRepository, ToolOutcome},
    protocol::{Function, Message, Role, ToolCall},
    session::{JournalRepository, SessionRepository},
};
use builder_provider::{Event, Provider};
use builder_store::Store;
use builder_tools::Workspace;
use serde_json::{Value, json};
use std::sync::Mutex;

struct Replies {
    replies: Mutex<Vec<Message>>,
    requests: Mutex<Vec<(Vec<Message>, Vec<Value>)>>,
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

fn offers_report(tools: &[Value]) -> bool {
    tools
        .iter()
        .any(|tool| tool["function"]["name"] == builder_tools::REVIEW_TOOL)
}

#[tokio::test]
async fn a_review_ends_only_with_a_report_whose_findings_its_own_calls_show() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("picker.rs"),
        "let shown = updated_at; // UTC\n",
    )
    .unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let workspace = Workspace::unenforced(root.path()).unwrap();
    let session = store
        .create("review", "test", workspace.root(), SYSTEM)
        .unwrap();
    store
        .append(
            &session,
            &Message::text(
                Role::User,
                format!("{HEADER} branch picker\nChecklist:\nB1. claims"),
            ),
        )
        .unwrap();
    let report = |evidence: &str| {
        json!({
            "summary": "One problem.",
            "items": [{"id":"B1","status":"checked","evidence_call_ids":[evidence]}],
            "findings": [{"title":"Picker shows UTC","severity":"major","claim":"updated_at is shown as stored, in UTC","location":"picker.rs:1","evidence_call_ids":[evidence]}]
        })
    };
    let replies = vec![
        call("s1", "search", json!({"query":"updated_at"})),
        call(
            "w1",
            "write_file",
            json!({"path":"picker.rs","content":"let shown = local(updated_at);\n"}),
        ),
        Message::text(Role::Assistant, "Looks fine to me."),
        call("bad", builder_tools::REVIEW_TOOL, report("invented")),
        call("good", builder_tools::REVIEW_TOOL, report("s1")),
        Message::text(
            Role::Assistant,
            r#"{"supported": true, "reason": "the search shows updated_at shown as stored with a UTC comment"}"#,
        ),
        Message::text(
            Role::Assistant,
            "Review: one major finding, the picker shows UTC.",
        ),
    ];
    let mut agent = Agent::new(
        Replies {
            replies: Mutex::new(replies),
            requests: Mutex::new(vec![]),
        },
        Profile::default(),
        workspace,
        session.clone(),
        ApprovalMode::Trust,
        Some(10),
    );
    agent.review = Some(Brief {
        label: "branch picker".into(),
        items: Item::numbered(Source::Builtin, ["claims".to_owned()]),
    });
    let mut notices = Vec::new();
    agent
        .run(
            &mut store,
            &mut |event| {
                if let AgentEvent::MemoryNotice(text) = event {
                    notices.push(text);
                }
            },
            &mut |_| true,
        )
        .await
        .unwrap();

    assert!(
        notices
            .iter()
            .any(|text| text.contains("The review ends with review_report")),
        "{notices:?}"
    );
    let outcomes = store.tool_outcomes(&session).unwrap();
    assert_eq!(outcomes["bad"], ToolOutcome::Failed);
    assert_eq!(outcomes["good"], ToolOutcome::Succeeded);
    let history = store.history_messages(&session).unwrap();
    let result = |id: &str| {
        history
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some(id))
            .and_then(|message| message.content.clone())
            .unwrap()
    };
    // Trusted approvals, and still no write.
    assert!(
        result("w1").contains("BLOCKED (code review)"),
        "{}",
        result("w1")
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("picker.rs")).unwrap(),
        "let shown = updated_at; // UTC\n"
    );
    assert!(
        result("bad").contains("not calls this review made: invented"),
        "{}",
        result("bad")
    );
    let accepted = result("good");
    assert!(
        accepted.starts_with("Review accepted: branch picker"),
        "{accepted}"
    );
    assert!(accepted.contains("Second check confirmed"), "{accepted}");
    assert!(
        history
            .iter()
            .all(|message| message.content.as_deref() != Some("Looks fine to me.")),
        "the answer before the report is not kept"
    );
    assert_eq!(
        history.last().unwrap().content.as_deref(),
        Some("Review: one major finding, the picker shows UTC.")
    );

    let requests = agent.provider.requests.lock().unwrap();
    let (first, tools) = &requests[0];
    assert!(offers_report(tools));
    let packet = |messages: &[Message]| {
        messages
            .iter()
            .filter_map(|message| message.content.as_deref())
            .find_map(|text| text.find("Code review").map(|at| text[at..].to_owned()))
            .unwrap()
    };
    assert!(packet(first).contains("none yet"), "{}", packet(first));
    assert!(
        packet(&requests[1].0).contains("s1 · search"),
        "{}",
        packet(&requests[1].0)
    );
    // The request after the rejected answer says it was sent back; without
    // that it would repeat the request that produced the answer.
    let sent_back = |messages: &[Message]| {
        messages.iter().any(|message| {
            message
                .content
                .as_deref()
                .is_some_and(|text| text.contains("Sent back 1 time"))
        })
    };
    assert!(!sent_back(&requests[2].0));
    assert!(sent_back(&requests[3].0));
    // The second check reads the finding and its evidence alone, without tools.
    let (check, check_tools) = &requests[5];
    assert!(check_tools.is_empty());
    assert_eq!(check.len(), 2);
    assert!(
        check[1]
            .content
            .as_deref()
            .unwrap()
            .contains("[call s1] search")
    );
    assert!(
        packet(&requests[6].0).contains("was accepted"),
        "{}",
        packet(&requests[6].0)
    );
}

#[tokio::test]
async fn without_a_review_the_report_is_not_offered() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let workspace = Workspace::unenforced(root.path()).unwrap();
    let session = store
        .create("plain", "test", workspace.root(), SYSTEM)
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "hello"))
        .unwrap();
    let agent = Agent::new(
        Replies {
            replies: Mutex::new(vec![Message::text(Role::Assistant, "Hi.")]),
            requests: Mutex::new(vec![]),
        },
        Profile::default(),
        workspace,
        session,
        ApprovalMode::Trust,
        Some(2),
    );
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();
    let requests = agent.provider.requests.lock().unwrap();
    assert!(!offers_report(&requests[0].1));
    assert!(requests[0].0.iter().all(|message| {
        !message
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("Code review in progress")
    }));
}

#[tokio::test]
async fn a_review_that_rereads_is_never_cut_short_and_files_its_report() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("picker.rs"), "let shown = updated_at;\n").unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let workspace = Workspace::unenforced(root.path()).unwrap();
    let session = store
        .create("review", "test", workspace.root(), SYSTEM)
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, format!("{HEADER} branch picker")),
        )
        .unwrap();
    let read = |id: &str| call(id, "read_file", json!({"path":"picker.rs"}));
    let mut profile = Profile::default();
    profile.pipeline.progress_check_calls = 1;
    let mut agent = Agent::new(
        Replies {
            replies: Mutex::new(vec![
                read("r1"),
                read("r2"),
                call(
                    "report",
                    builder_tools::REVIEW_TOOL,
                    json!({
                        "summary": "Nothing wrong.",
                        "items": [{"id":"B1","status":"checked","evidence_call_ids":["r1"]}],
                        "findings": []
                    }),
                ),
                Message::text(Role::Assistant, "No findings."),
            ]),
            requests: Mutex::new(vec![]),
        },
        profile,
        workspace,
        session.clone(),
        ApprovalMode::Trust,
        Some(10),
    );
    agent.review = Some(Brief {
        label: "branch picker".into(),
        items: Item::numbered(Source::Builtin, ["claims".to_owned()]),
    });
    agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    // The repeated read passes the stall count, which no longer cuts a
    // review short: the model files its report when it is ready.
    let requests = agent.provider.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request.0.iter().all(|message| !message
                .content
                .as_deref()
                .is_some_and(|text| text.contains("out of exploration")))),
        "no round tells the review it is out of exploration"
    );
    let outcomes = store.tool_outcomes(&session).unwrap();
    assert_eq!(outcomes["report"], ToolOutcome::Succeeded);
    assert_eq!(
        store
            .history_messages(&session)
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some("No findings.")
    );
}
