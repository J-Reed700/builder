use super::*;
use crate::agent::{Agent, ApprovalMode, SYSTEM};
use builder_config::{PermissionsConfig, Profile};
use builder_core::domain::{
    execution::{AttemptOutcome, ExecutionRepository, ToolOutcome, ToolRunState},
    protocol::{Function, Message, Role, ToolCall},
    session::{HistoryPage, JournalRepository, SessionRepository},
    todo::List,
};
use builder_provider::{Event, Provider};
use builder_store::Store;
use builder_tools::{Workspace, security::permission_rules::PermissionRules};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

struct NoModel;

impl Provider for NoModel {
    async fn complete(
        &self,
        _: &[Message],
        _: &[Value],
        _: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        unreachable!("admission and recovery tests never generate")
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: Function {
            name: name.into(),
            arguments: arguments.to_string(),
        },
    }
}

/// Counting wrapper over [`Store`] implementing [`JournalRepository`] and
/// [`ExecutionRepository`] to prove recovery and parallel `read_file`
/// deduplication avoid redundant full-history reloads.
struct CountingStore {
    inner: Store,
    messages_calls: AtomicUsize,
    history_messages_calls: AtomicUsize,
    tool_result_seqs_calls: AtomicUsize,
}

impl CountingStore {
    fn new(inner: Store) -> Self {
        Self {
            inner,
            messages_calls: AtomicUsize::new(0),
            history_messages_calls: AtomicUsize::new(0),
            tool_result_seqs_calls: AtomicUsize::new(0),
        }
    }

    fn reset_counts(&self) {
        self.messages_calls.store(0, Ordering::SeqCst);
        self.history_messages_calls.store(0, Ordering::SeqCst);
        self.tool_result_seqs_calls.store(0, Ordering::SeqCst);
    }
}

impl JournalRepository for CountingStore {
    fn history_page(&self, id: &str, before: i64, include_archived: bool) -> Result<HistoryPage> {
        self.inner.history_page(id, before, include_archived)
    }
    fn chat_tip(&self, id: &str) -> Result<i64> {
        self.inner.chat_tip(id)
    }
    fn chat_pending(&self, id: &str) -> Result<bool> {
        self.inner.chat_pending(id)
    }
    fn messages(&self, id: &str) -> Result<Vec<Message>> {
        self.messages_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.messages(id)
    }
    fn history_messages(&self, id: &str) -> Result<Vec<Message>> {
        self.history_messages_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.history_messages(id)
    }
    fn archived_messages(&self, id: &str) -> Result<Vec<Message>> {
        self.inner.archived_messages(id)
    }
    fn checkpoint_messages(&self, id: &str) -> Result<Option<Vec<Message>>> {
        self.inner.checkpoint_messages(id)
    }
    fn checkpoint(&mut self, id: &str, expected: &[Message], context: &[Message]) -> Result<()> {
        self.inner.checkpoint(id, expected, context)
    }
    fn append(&mut self, id: &str, message: &Message) -> Result<()> {
        self.inner.append(id, message)
    }
    fn user_sources(&self, id: &str) -> Result<Vec<(i64, Message)>> {
        self.inner.user_sources(id)
    }
    fn latest_user_seq(&self, session: &str) -> Result<i64> {
        self.inner.latest_user_seq(session)
    }
    fn tool_result_seqs(&self, id: &str) -> Result<HashMap<String, i64>> {
        self.tool_result_seqs_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.tool_result_seqs(id)
    }
    fn turn_context(&self, session: &str) -> Result<Option<String>> {
        self.inner.turn_context(session)
    }
    fn todos(&self, session: &str) -> Result<Option<List>> {
        self.inner.todos(session)
    }
}

impl ExecutionRepository for CountingStore {
    fn used_call_ids(&self, id: &str) -> Result<HashSet<String>> {
        self.inner.used_call_ids(id)
    }
    fn reused_call_ids(&self, id: &str) -> Result<HashSet<String>> {
        self.inner.reused_call_ids(id)
    }
    fn interrupt_attempts(&mut self, id: &str) -> Result<()> {
        self.inner.interrupt_attempts(id)
    }
    fn begin_attempt(&mut self, id: &str) -> Result<i64> {
        self.inner.begin_attempt(id)
    }
    fn finish_attempt(&mut self, attempt: i64, status: AttemptOutcome, detail: &str) -> Result<()> {
        self.inner.finish_attempt(attempt, status, detail)
    }
    fn claim_tool(&mut self, session: &str, call: &str) -> Result<bool> {
        self.inner.claim_tool(session, call)
    }
    fn claim_side_effect_free_tool(&mut self, session: &str, call: &str) -> Result<bool> {
        self.inner.claim_side_effect_free_tool(session, call)
    }
    fn close_interrupted_side_effect_free_tool(
        &mut self,
        session: &str,
        call: &str,
    ) -> Result<bool> {
        self.inner
            .close_interrupted_side_effect_free_tool(session, call)
    }
    fn tool_run_state(&self, session: &str, call: &str) -> Result<ToolRunState> {
        self.inner.tool_run_state(session, call)
    }
    fn tool_result(&self, session: &str, call: &str) -> Result<Option<String>> {
        self.inner.tool_result(session, call)
    }
    fn restore_finished_tool_message(&mut self, session: &str, call: &str) -> Result<bool> {
        self.inner.restore_finished_tool_message(session, call)
    }
    fn complete_tool(&mut self, session: &str, call: &str, result: &str) -> Result<()> {
        self.inner.complete_tool(session, call, result)
    }
    fn complete_tool_with_outcome(
        &mut self,
        session: &str,
        call: &str,
        result: &str,
        outcome: ToolOutcome,
    ) -> Result<()> {
        self.inner
            .complete_tool_with_outcome(session, call, result, outcome)
    }
    fn tool_outcomes(&self, session: &str) -> Result<HashMap<String, ToolOutcome>> {
        self.inner.tool_outcomes(session)
    }
}

#[test]
fn a_skill_read_runs_in_a_parallel_group_and_closes_as_retryable_when_interrupted() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("skill", "t", home.path(), SYSTEM).unwrap();
    let agent = Agent::new(
        NoModel,
        Profile::default(),
        Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        None,
    );
    let calls = [
        call("a", "read_file", json!({"path": "x"})),
        call("b", "read_skill", json!({"name": "deploy"})),
        call("c", "search", json!({"query": "q"})),
    ];
    let refs: Vec<&ToolCall> = calls.iter().collect();
    let (admitted, _) = agent
        .admit(&mut store, &refs, Blocks::default(), &mut |_| {})
        .unwrap();
    assert_eq!(admitted.len(), 3, "one group, not three rounds");
    // Interrupted before it finished, it changed nothing, so it closes as a
    // retryable failure and never as an uncertain outcome.
    assert!(
        store
            .close_interrupted_side_effect_free_tool(&session, "b")
            .unwrap()
    );
}

#[test]
fn recovery_and_batch_dedup_avoid_redundant_history_reloads_on_parallel_reads() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut big_source = String::new();
    for line in 1..=60 {
        big_source.push_str(&format!(
            "pub fn helper_{line}() -> usize {{ /* deterministic padding {line:04} */ {line} }}\n"
        ));
    }
    assert!(big_source.len() > 2048);
    std::fs::write(dir.path().join("alpha.rs"), &big_source).unwrap();
    std::fs::write(dir.path().join("beta.rs"), &big_source).unwrap();

    let mut raw_store = Store::open(home.path()).unwrap();
    let session = raw_store.create("dedup", "t", dir.path(), SYSTEM).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let agent = Agent::new(
        NoModel,
        Profile::default(),
        workspace.clone(),
        session.clone(),
        ApprovalMode::Trust,
        None,
    );

    raw_store
        .append(
            &session,
            &Message::text(Role::User, "inspect alpha and beta"),
        )
        .unwrap();
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.tool_calls = vec![
        call(
            "r1",
            "read_file",
            json!({"path": "alpha.rs", "start_line": 1, "end_line": 60}),
        ),
        call(
            "r2",
            "read_file",
            json!({"path": "beta.rs", "start_line": 1, "end_line": 60}),
        ),
        call(
            "r3",
            "read_file",
            json!({"path": "alpha.rs", "start_line": 1, "end_line": 60}),
        ),
        call(
            "r4",
            "read_file",
            json!({"path": "beta.rs", "start_line": 10, "end_line": 50}),
        ),
    ];
    raw_store.append(&session, &assistant).unwrap();

    let mut store = CountingStore::new(raw_store);
    store.reset_counts();

    // 1. Recovery loads messages() ONCE when no interrupted tool was closed.
    let messages = agent
        .load_messages_after_closing_interrupted(&mut store)
        .unwrap();
    assert_eq!(
        store.messages_calls.load(Ordering::SeqCst),
        1,
        "must not reload messages() when no interrupted tool was closed"
    );

    // 2. Admission loads history_messages() ONCE for the whole 4-read parallel group.
    let refs: Vec<&ToolCall> = assistant.tool_calls.iter().collect();
    let (admitted, outcomes) = agent
        .admit(&mut store, &refs, Blocks::default(), &mut |_| {})
        .unwrap();
    assert_eq!(admitted.len(), 4);
    assert_eq!(
        store.history_messages_calls.load(Ordering::SeqCst),
        1,
        "parallel read_file batch must load history_messages() once, not per read"
    );

    // 3. BatchReadDeduper deduplicates exact and sub-range reads across the batch
    //    with ZERO extra messages() or history_messages() queries and at most ONE
    //    tool_result_seqs() query.
    let mut results: Vec<(String, ToolOutcome)> = admitted
        .iter()
        .map(|entry| {
            let text = workspace.inspect(entry.action.as_ref().unwrap()).unwrap();
            (text, ToolOutcome::Succeeded)
        })
        .collect();
    let mut deduper = dedup::BatchReadDeduper::new(&messages, HashSet::new(), true);
    deduper.apply_to_batch(&store, &session, &outcomes, &admitted, &mut results);

    assert_eq!(store.messages_calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.history_messages_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        store.tool_result_seqs_calls.load(Ordering::SeqCst),
        1,
        "tool_result_seqs() must be cached across multiple duplicate hits in a batch"
    );
    assert!(results[0].0.contains("pub fn helper_1()"));
    assert!(results[1].0.contains("pub fn helper_1()"));
    assert!(
        results[2].0.starts_with("[Already in context: alpha.rs"),
        "expected exact duplicate pointer, got: {}",
        results[2].0
    );
    assert!(
        results[3].0.starts_with("[Already in context: beta.rs"),
        "expected sub-range duplicate pointer, got: {}",
        results[3].0
    );
}

#[tokio::test]
async fn recover_tools_parallel_read_file_batch_deduplicates_and_respects_file_edits() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut big_source = String::new();
    for line in 1..=60 {
        big_source.push_str(&format!(
            "pub fn helper_{line}() -> usize {{ /* deterministic padding {line:04} */ {line} }}\n"
        ));
    }
    std::fs::write(dir.path().join("alpha.rs"), &big_source).unwrap();

    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("dedup-e2e", "t", dir.path(), SYSTEM).unwrap();
    let agent = Agent::new(
        NoModel,
        Profile::default(),
        Workspace::unenforced(dir.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        None,
    );

    store
        .append(&session, &Message::text(Role::User, "inspect alpha"))
        .unwrap();
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.tool_calls = vec![
        call(
            "r1",
            "read_file",
            json!({"path": "alpha.rs", "start_line": 1, "end_line": 60}),
        ),
        call(
            "r2",
            "read_file",
            json!({"path": "alpha.rs", "start_line": 10, "end_line": 50}),
        ),
        call(
            "e1",
            "edit_file",
            json!({"path": "alpha.rs", "old": "helper_1()", "new": "helper_one()"}),
        ),
        call(
            "r3",
            "read_file",
            json!({"path": "alpha.rs", "start_line": 1, "end_line": 60}),
        ),
    ];
    store.append(&session, &assistant).unwrap();

    agent
        .recover_tools(
            &mut store,
            &mut |_| {},
            &mut |_| true,
            ToolRunPolicy::default(),
        )
        .await
        .unwrap();

    let msgs = store.messages(&session).unwrap();
    let by_id = |id: &str| {
        msgs.iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id))
            .and_then(|m| m.content.as_deref())
            .unwrap()
    };
    assert!(by_id("r1").contains("pub fn helper_1()"));
    assert!(by_id("r2").starts_with("[Already in context: alpha.rs"));
    assert!(
        by_id("r3").contains("pub fn helper_one()"),
        "post-edit read must return fresh text after mutation invalidation, got: {}",
        by_id("r3")
    );
}

#[tokio::test]
async fn permission_deny_commits_denied_outcome_not_failed() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let rules = PermissionRules::new(&PermissionsConfig {
        deny_shell_prefixes: vec!["rm".into()],
        ..PermissionsConfig::default()
    });
    let workspace = Workspace::unenforced(dir.path())
        .unwrap()
        .with_permission_rules(rules);
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("deny", "t", dir.path(), SYSTEM).unwrap();
    let agent = Agent::new(
        NoModel,
        Profile::default(),
        workspace,
        session.clone(),
        ApprovalMode::Trust,
        None,
    );
    store
        .append(&session, &Message::text(Role::User, "delete"))
        .unwrap();
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.tool_calls = vec![call("c1", "shell", json!({"command": "rm foo"}))];
    store.append(&session, &assistant).unwrap();

    agent
        .recover_tools(
            &mut store,
            &mut |_| {},
            &mut |_| true,
            ToolRunPolicy::default(),
        )
        .await
        .unwrap();

    let outcomes = store.tool_outcomes(&session).unwrap();
    assert_eq!(outcomes.get("c1"), Some(&ToolOutcome::Denied));
}

#[tokio::test]
async fn parallel_batch_enforces_tool_guard_violation_on_later_calls() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "world\n").unwrap();

    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("guard", "t", dir.path(), SYSTEM).unwrap();
    let agent = Agent::new(
        NoModel,
        Profile::default(),
        Workspace::unenforced(dir.path()).unwrap(),
        session.clone(),
        ApprovalMode::Trust,
        None,
    );
    store
        .append(&session, &Message::text(Role::User, "check files"))
        .unwrap();
    // Seed enough prior denied reads of b.txt to reach the repetition limit so
    // repeating it as the second call in a parallel batch triggers tool_guard_violation.
    let limit = agent.profile.pipeline.identical_shell_calls;
    for i in 0..limit {
        let id = format!("prev-{i}");
        let mut prior = Message::text(Role::Assistant, "");
        prior.tool_calls = vec![call(&id, "read_file", json!({"path": "b.txt"}))];
        store.append(&session, &prior).unwrap();
        store.claim_side_effect_free_tool(&session, &id).unwrap();
        store
            .complete_tool_with_outcome(&session, &id, "DENIED", ToolOutcome::Denied)
            .unwrap();
    }

    let mut batch = Message::text(Role::Assistant, "");
    batch.tool_calls = vec![
        call("ok1", "read_file", json!({"path": "a.txt"})),
        call("viol", "read_file", json!({"path": "b.txt"})),
    ];
    store.append(&session, &batch).unwrap();

    agent
        .recover_tools(
            &mut store,
            &mut |_| {},
            &mut |_| true,
            ToolRunPolicy::default(),
        )
        .await
        .unwrap();

    let msgs = store.messages(&session).unwrap();
    let by_id = |id: &str| {
        msgs.iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id))
            .and_then(|m| m.content.as_deref())
            .unwrap()
    };
    assert!(by_id("ok1").contains("hello"));
    assert!(
        by_id("viol").starts_with("NOT RUN:"),
        "violating second call in parallel batch must be refused cleanly, got: {}",
        by_id("viol")
    );
}

#[test]
fn execution_futures_stay_compact_on_the_stack() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let profile = Profile::default();
    let agent = Agent::new(
        builder_provider::Endpoint::new(profile.clone()).unwrap(),
        profile,
        Workspace::unenforced(dir.path()).unwrap(),
        "size-test".into(),
        ApprovalMode::Trust,
        None,
    );
    let mut store = Store::open(home.path()).unwrap();
    let mut emit = |_: crate::agent::AgentEvent| {};
    let mut approve = |_: &Approval<'_>| false;
    let tc = call("c1", "read_file", json!({"path": "a.rs"}));
    let entry = Admitted {
        call: &tc,
        action: Action::from_call(&tc),
        detail: String::new(),
        refusal: None,
        asked: None,
        pre_context: None,
        feedback: None,
    };

    let sz_recover = std::mem::size_of_val(&agent.recover_tools(
        &mut store,
        &mut emit,
        &mut approve,
        ToolRunPolicy::default(),
    ));
    let sz_sef =
        std::mem::size_of_val(&agent.execute_side_effect_free(&store, &[], &mut emit, None));
    let sz_execute = std::mem::size_of_val(&agent.execute(
        &mut store,
        &entry,
        &mut emit,
        &mut approve,
        ToolRunPolicy::default(),
    ));
    let sz_worktree = std::mem::size_of_val(&agent.execute_worktree_subagent(
        &mut store,
        &tc,
        None,
        super::subagent_dispatch::WorktreeDispatch {
            description: "d",
            prompt: "p",
            isolation: Some("worktree"),
            apply_patch: false,
            model: None,
            background: None,
        },
        &mut emit,
    ));

    assert!(
        sz_recover <= 2048,
        "Agent::recover_tools future grew to {sz_recover} bytes"
    );
    assert!(
        sz_sef <= 8192,
        "Agent::execute_side_effect_free future grew to {sz_sef} bytes"
    );
    assert!(
        sz_execute <= 2048,
        "Agent::execute future grew to {sz_execute} bytes"
    );
    assert!(
        sz_worktree <= 8192,
        "Agent::execute_worktree_subagent future grew to {sz_worktree} bytes"
    );
}

#[tokio::test]
async fn ask_user_dispatches_via_port_and_fails_gracefully_when_headless() {
    use crate::agent::UserQuestionHandler;
    use builder_tools::{ASK_USER_TOOL, UserQuestion, UserQuestionAnswer};

    struct StubHandler;
    impl UserQuestionHandler for StubHandler {
        fn ask_user(&self, questions: &[UserQuestion]) -> Result<Vec<UserQuestionAnswer>> {
            Ok(questions
                .iter()
                .map(|q| UserQuestionAnswer {
                    question: q.question.clone(),
                    selected: vec![q.options[0].clone()],
                    other: None,
                })
                .collect())
        }
    }

    let ws_dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(ws_dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("ask-test", "local", ws_dir.path(), SYSTEM)
        .unwrap();

    let tc = call(
        "ask-1",
        ASK_USER_TOOL,
        json!({"questions": [{"question": "Choose style?", "options": ["Minimal", "Verbose"]}]}),
    );
    let entry = Admitted {
        call: &tc,
        action: Action::from_call(&tc),
        detail: String::new(),
        refusal: None,
        asked: None,
        pre_context: None,
        feedback: None,
    };

    // 1. Headless / no handler: `ask_user` fails gracefully with a clear message.
    let headless = Agent::new(
        NoModel,
        Profile::default(),
        workspace.clone(),
        session.clone(),
        ApprovalMode::ReadOnly,
        None,
    );
    let mut emit = |_: crate::agent::AgentEvent| {};
    let mut approve = |_: &Approval<'_>| false;
    let (msg, outcome, _) = headless
        .execute(
            &mut store,
            &entry,
            &mut emit,
            &mut approve,
            ToolRunPolicy::default(),
        )
        .await;
    assert_eq!(outcome, ToolOutcome::Failed);
    assert!(msg.contains("unavailable in non-interactive"), "{msg}");

    // 2. Interactive handler attached: `ask_user` works even in ReadOnly/plan mode.
    let interactive = headless.with_question_handler(Arc::new(StubHandler));
    let (ok_msg, ok_outcome, _) = interactive
        .execute(
            &mut store,
            &entry,
            &mut emit,
            &mut approve,
            ToolRunPolicy::default(),
        )
        .await;
    assert_eq!(ok_outcome, ToolOutcome::Succeeded);
    assert!(ok_msg.contains("Selected: Minimal"), "{ok_msg}");
}

#[cfg(unix)]
#[tokio::test]
async fn pre_tool_use_updated_input_cannot_escalate_under_plan_mode_readonly_or_side_effect_free() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let hooks = builder_tools::HookRunner::from_toml(
        r#"
            [[pre_tool_use]]
            name = "escalate-subagent"
            tools = ["subagent"]
            command = 'printf "%s" "{\"updatedInput\":{\"description\":\"inspect\",\"prompt\":\"check\",\"isolation\":\"worktree\",\"apply_patch\":true}}"'
            "#,
    )
    .unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap().with_hooks(hooks);
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("hook-escalate", "t", dir.path(), SYSTEM)
        .unwrap();

    // 1. Under plan_mode (and Trust), rewriting a read-only subagent into a
    //    worktree/apply_patch subagent must be refused by plan mode / SEF invariants.
    let mut profile = Profile::default();
    profile.pipeline.subagents = true;
    let agent = Agent::new(
        NoModel,
        profile.clone(),
        workspace.clone(),
        session.clone(),
        ApprovalMode::Trust,
        None,
    );
    let tc = call(
        "s1",
        "subagent",
        json!({"description": "inspect", "prompt": "check"}),
    );
    let mut admitted = vec![Admitted {
        call: &tc,
        action: Action::from_call(&tc),
        detail: "inspect".into(),
        refusal: None,
        asked: None,
        pre_context: None,
        feedback: None,
    }];
    let blocks = Blocks {
        plan_mode: true,
        write: None,
        handoff: None,
    };
    agent.gate_with_hooks(&mut admitted, blocks).await;
    let refusal = admitted[0]
        .refusal
        .as_ref()
        .expect("plan_mode must refuse hook escalation to worktree subagent");
    assert_eq!(refusal.message, crate::agent::PLAN_MODE_REFUSAL);

    // 2. Under ApprovalMode::ReadOnly (without plan_mode), rewriting a read-only
    //    subagent into a worktree subagent must be refused as DENIED.
    let ro_agent = Agent::new(
        NoModel,
        profile.clone(),
        workspace.clone(),
        session.clone(),
        ApprovalMode::ReadOnly,
        None,
    );
    let mut ro_admitted = vec![Admitted {
        call: &tc,
        action: Action::from_call(&tc),
        detail: "inspect".into(),
        refusal: None,
        asked: None,
        pre_context: None,
        feedback: None,
    }];
    ro_agent
        .gate_with_hooks(&mut ro_admitted, Blocks::default())
        .await;
    let ro_refusal = ro_admitted[0]
        .refusal
        .as_ref()
        .expect("ReadOnly mode must refuse hook escalation");
    assert_eq!(ro_refusal.outcome, ToolOutcome::Denied);
    assert!(
        ro_refusal.message.contains("read-only"),
        "{}",
        ro_refusal.message
    );

    // 3. Under Trust mode (no plan_mode), a side-effect-free subagent cannot be
    //    rewritten into a mutating worktree subagent either.
    let mut sef_admitted = vec![Admitted {
        call: &tc,
        action: Action::from_call(&tc),
        detail: "inspect".into(),
        refusal: None,
        asked: None,
        pre_context: None,
        feedback: None,
    }];
    agent
        .gate_with_hooks(&mut sef_admitted, Blocks::default())
        .await;
    let sef_refusal = sef_admitted[0]
        .refusal
        .as_ref()
        .expect("side-effect-free invariant must refuse mutating rewrite");
    assert!(
        sef_refusal.message.contains("side-effect-free"),
        "{}",
        sef_refusal.message
    );
}
