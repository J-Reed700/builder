use builder_app::agent::completion::{Assessment, Outcome, assess, assess_in_detail};
use builder_config::PipelineSettings;
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_store::{Store, ToolOutcome};
use builder_tools::Workspace;

fn call(store: &mut Store, session: &str, id: &str, command: &str, outcome: ToolOutcome) {
    let mut message = Message::text(Role::Assistant, "");
    message.tool_calls.push(ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: Function {
            name: "shell".into(),
            arguments: serde_json::json!({"command":command,"timeout_secs":30}).to_string(),
        },
    });
    store.append(session, &message).unwrap();
    store.claim_tool(session, id).unwrap();
    store
        .complete_tool_with_outcome(session, id, "tool output", outcome)
        .unwrap();
}

/// Record a completed call of any tool with the result it returned.
fn record(
    store: &mut Store,
    session: &str,
    id: &str,
    name: &str,
    arguments: serde_json::Value,
    (result, outcome): (&str, ToolOutcome),
) {
    let mut message = Message::text(Role::Assistant, "");
    message.tool_calls.push(ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: Function {
            name: name.into(),
            arguments: arguments.to_string(),
        },
    });
    store.append(session, &message).unwrap();
    store.claim_tool(session, id).unwrap();
    store
        .complete_tool_with_outcome(session, id, result, outcome)
        .unwrap();
    store
        .append(session, &Message::text(Role::Assistant, "done"))
        .unwrap();
}

#[test]
fn only_a_failed_check_or_an_edit_never_redone_fails_the_task() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let session = store.create("test", "local", dir.path(), "system").unwrap();
    let settings = PipelineSettings::default();
    store
        .append(&session, &Message::text(Role::User, "fix it"))
        .unwrap();
    let outcome = |store: &Store| assess(store, &session, &workspace, &settings).unwrap();

    // An edit that failed fails the task until the file is changed again,
    // whatever the next edit's arguments.
    let edit = |old: &str| serde_json::json!({"path": "a.txt", "old": old, "new": "b"});
    record(
        &mut store,
        &session,
        "edit_failed",
        "edit_file",
        edit("stale"),
        ("ERROR: old text not found", ToolOutcome::Failed),
    );
    let failing = assess_in_detail(&store, &session, &workspace, &settings).unwrap();
    assert_eq!(failing.outcome, Outcome::Failed);
    assert_eq!(
        failing.note().as_deref(),
        Some("1 edit or check failed and was not redone: `edit_file a.txt`")
    );
    record(
        &mut store,
        &session,
        "edit_redone",
        "edit_file",
        edit("current"),
        ("edited", ToolOutcome::Changed),
    );
    assert_eq!(outcome(&store), Outcome::Unverified);

    // A recorded check that failed fails it until the same check passes.
    let verify = serde_json::json!({"request": {"operation": "verify", "criterion": "c", "command": "cargo test", "dependencies": []}});
    record(
        &mut store,
        &session,
        "check_failed",
        "research",
        verify.clone(),
        (r#"{"passed":false}"#, ToolOutcome::Succeeded),
    );
    assert_eq!(outcome(&store), Outcome::Failed);
    record(
        &mut store,
        &session,
        "check_passed",
        "research",
        verify,
        (r#"{"passed":true}"#, ToolOutcome::Succeeded),
    );
    assert_eq!(outcome(&store), Outcome::Unverified);

    // So does a review that asks for more work.
    let review = serde_json::json!({"request": {"operation": "review", "verification_ids": ["check_passed"]}});
    record(
        &mut store,
        &session,
        "review",
        "research",
        review.clone(),
        (r#"{"verdict":"needs_work"}"#, ToolOutcome::Succeeded),
    );
    assert_eq!(outcome(&store), Outcome::Failed);
    record(
        &mut store,
        &session,
        "review_again",
        "research",
        review,
        (r#"{"verdict":"approved"}"#, ToolOutcome::Succeeded),
    );
    assert_eq!(outcome(&store), Outcome::Unverified);

    // Reviews of other checks are one review done again: the newest verdict
    // stands, and one that ended without a verdict replaces none.
    let citing = |ids: &[&str]| serde_json::json!({"request": {"operation": "review", "verification_ids": ids}});
    for (id, checks) in [("cites_two", ["a", "b"]), ("cites_others", ["b", "c"])] {
        record(
            &mut store,
            &session,
            id,
            "research",
            citing(&checks),
            (r#"{"verdict":"needs_work"}"#, ToolOutcome::Succeeded),
        );
    }
    record(
        &mut store,
        &session,
        "stale_review",
        "research",
        citing(&["d"]),
        ("ERROR: recheck stale ones first", ToolOutcome::Failed),
    );
    let assessment = assess_in_detail(&store, &session, &workspace, &settings).unwrap();
    assert_eq!(assessment.failed_work, ["research review"]);
    assert_eq!(assessment.failed_calls, Vec::<String>::new());
    record(
        &mut store,
        &session,
        "cites_all",
        "research",
        citing(&["a", "b", "c"]),
        (r#"{"verdict":"adequate"}"#, ToolOutcome::Succeeded),
    );
    assert_eq!(outcome(&store), Outcome::Unverified);

    // A later review that fails without a verdict is still reported as a failed
    // call (not swallowed by the earlier pass), until a newer pass clears it.
    record(
        &mut store,
        &session,
        "stale_after_pass",
        "research",
        citing(&["e"]),
        ("ERROR: recheck stale ones first", ToolOutcome::Failed),
    );
    let assessment = assess_in_detail(&store, &session, &workspace, &settings).unwrap();
    assert_eq!(assessment.failed_work, Vec::<String>::new());
    assert_eq!(assessment.failed_calls, ["research review"]);
    record(
        &mut store,
        &session,
        "pass_after_stale",
        "research",
        citing(&["a", "b", "c", "e"]),
        (r#"{"verdict":"adequate"}"#, ToolOutcome::Succeeded),
    );
    let assessment = assess_in_detail(&store, &session, &workspace, &settings).unwrap();
    assert_eq!(assessment.failed_work, Vec::<String>::new());
    assert_eq!(assessment.failed_calls, Vec::<String>::new());

    // A failed read or command is named, not judged: an investigation that
    // hit a dead end and routed around it has not failed.
    record(
        &mut store,
        &session,
        "missing",
        "read_file",
        serde_json::json!({"path": "missing.txt"}),
        ("ERROR: not found", ToolOutcome::Failed),
    );
    record(
        &mut store,
        &session,
        "no_match",
        "shell",
        serde_json::json!({"command": "grep -rn needle src\nexit 1"}),
        ("Command exited with status 1", ToolOutcome::Failed),
    );
    record(
        &mut store,
        &session,
        "busy",
        "shell",
        serde_json::json!({"command": "git worktree add /tmp/pr pr-40"}),
        ("fatal: already used", ToolOutcome::Failed),
    );
    record(
        &mut store,
        &session,
        "detached",
        "shell",
        serde_json::json!({"command": "git worktree add --detach /tmp/pr f797477"}),
        ("Preparing worktree", ToolOutcome::Succeeded),
    );
    let assessment = assess_in_detail(&store, &session, &workspace, &settings).unwrap();
    assert_eq!(assessment.outcome, Outcome::Unverified);
    assert_eq!(
        assessment.failed_calls,
        [
            "read_file missing.txt",
            "grep -rn needle src",
            "git worktree add /tmp/pr pr-40"
        ]
    );
    assert_eq!(
        assessment.note().as_deref(),
        Some(
            "3 calls failed and were not rerun successfully: `read_file missing.txt`, `grep -rn needle src`, `git worktree add /tmp/pr pr-40`"
        )
    );
}

#[test]
fn a_call_rerun_with_only_its_options_changed_is_a_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let session = store.create("test", "local", dir.path(), "system").unwrap();
    let settings = PipelineSettings::default();
    store
        .append(&session, &Message::text(Role::User, "find it"))
        .unwrap();
    let failed_calls = |store: &Store| {
        assess_in_detail(store, &session, &workspace, &settings)
            .unwrap()
            .failed_calls
    };

    // A search refused for its options, then rerun with valid ones.
    let search = |context_lines: usize| serde_json::json!({"query": "fn refresh_config_from_disk", "context_lines": context_lines});
    record(
        &mut store,
        &session,
        "too_wide",
        "search",
        search(12),
        (
            "ERROR: context_lines must be at most 10",
            ToolOutcome::Failed,
        ),
    );
    assert_eq!(failed_calls(&store), ["search fn refresh_config_from_disk"]);
    record(
        &mut store,
        &session,
        "narrowed",
        "search",
        search(10),
        ("28 lines", ToolOutcome::Succeeded),
    );
    assert!(failed_calls(&store).is_empty());

    // A read whose range ran past the end, then read again whole.
    record(
        &mut store,
        &session,
        "past_end",
        "read_file",
        serde_json::json!({"path": "a.rs", "start_line": 900, "end_line": 950}),
        ("ERROR: start_line is past the end", ToolOutcome::Failed),
    );
    record(
        &mut store,
        &session,
        "whole",
        "read_file",
        serde_json::json!({"path": "a.rs"}),
        ("fn a() {}", ToolOutcome::Succeeded),
    );
    assert!(failed_calls(&store).is_empty());

    // A different query is a different call, and its failure stands.
    record(
        &mut store,
        &session,
        "other",
        "search",
        serde_json::json!({"query": "(", "regex": true}),
        ("ERROR: Invalid search regex", ToolOutcome::Failed),
    );
    record(
        &mut store,
        &session,
        "unrelated",
        "search",
        serde_json::json!({"query": "fn other"}),
        ("3 lines", ToolOutcome::Succeeded),
    );
    assert_eq!(failed_calls(&store), ["search ("]);
}

#[test]
fn an_edit_refused_outside_the_workspace_is_named_and_does_not_fail_the_task() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let session = store.create("test", "local", dir.path(), "system").unwrap();
    let settings = PipelineSettings::default();
    store
        .append(&session, &Message::text(Role::User, "fix it"))
        .unwrap();
    // A scratch script the model tried to write beside its temporary files,
    // then ran from the shell instead, over several tries.
    let script = outside.path().join("smoke.py").display().to_string();
    record(
        &mut store,
        &session,
        "scratch",
        "write_file",
        serde_json::json!({"path": script, "content": "print(1)"}),
        ("ERROR: Path escapes the workspace", ToolOutcome::Failed),
    );
    for (id, body) in [("first", "import x"), ("second", "import y")] {
        record(
            &mut store,
            &session,
            id,
            "shell",
            serde_json::json!({"command": format!("python3 - <<'EOF'\n{body}\nEOF")}),
            ("exit: 1", ToolOutcome::Failed),
        );
    }
    let assessment = assess_in_detail(&store, &session, &workspace, &settings).unwrap();
    assert_eq!(assessment.outcome, Outcome::Unverified);
    assert!(!assessment.requires_attention(true));
    assert!(
        assessment.requires_attention(false),
        "nobody reads the note"
    );
    let note = assessment.note().unwrap();
    assert!(note.starts_with("3 calls failed"), "{note}");
    assert!(note.ends_with("`python3 - <<'EOF'` ×2"), "{note}");

    // The same refusal inside the workspace is an edit the task still needs.
    record(
        &mut store,
        &session,
        "inside",
        "write_file",
        serde_json::json!({"path": "new/smoke.py", "content": "print(1)"}),
        ("ERROR: disk full", ToolOutcome::Failed),
    );
    let assessment = assess_in_detail(&store, &session, &workspace, &settings).unwrap();
    assert_eq!(assessment.outcome, Outcome::Failed);
    assert_eq!(assessment.failed_work, ["write_file new/smoke.py"]);
}

#[test]
fn completion_requires_evidence_and_tracks_recovery_without_prose_heuristics() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let session = store.create("test", "local", dir.path(), "system").unwrap();
    let settings = PipelineSettings::default();
    store
        .append(&session, &Message::text(Role::User, "test it"))
        .unwrap();
    assert_eq!(
        assess(&store, &session, &workspace, &settings).unwrap(),
        Outcome::Pending
    );
    call(
        &mut store,
        &session,
        "failed",
        "cargo test",
        ToolOutcome::Failed,
    );
    store
        .append(
            &session,
            &Message::text(Role::Assistant, "Everything passed!"),
        )
        .unwrap();
    // The prose does not make it verified, and the failed command is named.
    // A command's exit status is not a recorded check, so it is said, not
    // judged: a search that finds nothing exits nonzero too.
    let failing = Assessment {
        outcome: Outcome::Unverified,
        failed_work: Vec::new(),
        failed_calls: vec!["cargo test".into()],
        refused_read_only: Vec::new(),
    };
    assert_eq!(
        assess_in_detail(&store, &session, &workspace, &settings).unwrap(),
        failing
    );
    assert_eq!(
        failing.note().as_deref(),
        Some("1 call failed and was not rerun successfully: `cargo test`")
    );
    call(
        &mut store,
        &session,
        "unrelated",
        "pwd",
        ToolOutcome::Succeeded,
    );
    store
        .append(&session, &Message::text(Role::Assistant, "done"))
        .unwrap();
    assert_eq!(
        assess_in_detail(&store, &session, &workspace, &settings).unwrap(),
        failing,
        "another command does not answer the failure"
    );
    call(
        &mut store,
        &session,
        "recovered",
        "cargo test",
        ToolOutcome::Succeeded,
    );
    store
        .append(&session, &Message::text(Role::Assistant, "done"))
        .unwrap();
    let recovered = assess_in_detail(&store, &session, &workspace, &settings).unwrap();
    assert_eq!(recovered.outcome, Outcome::Unverified);
    assert!(recovered.failed_calls.is_empty());
    assert_eq!(recovered.note(), None);
    call(
        &mut store,
        &session,
        "timedout",
        "make deploy",
        ToolOutcome::Uncertain,
    );
    store
        .append(&session, &Message::text(Role::Assistant, "done"))
        .unwrap();
    assert_eq!(
        assess(&store, &session, &workspace, &settings).unwrap(),
        Outcome::Blocked
    );
    store
        .append(&session, &Message::text(Role::User, "new question"))
        .unwrap();
    store
        .append(&session, &Message::text(Role::Assistant, "answer"))
        .unwrap();
    assert_eq!(
        assess(&store, &session, &workspace, &settings).unwrap(),
        Outcome::Unverified
    );
}

struct NoModel;
impl builder_provider::Provider for NoModel {
    async fn complete(
        &self,
        _: &[Message],
        _: &[serde_json::Value],
        _: &mut dyn FnMut(builder_provider::Event),
    ) -> anyhow::Result<Message> {
        anyhow::bail!("No inference needed for completion checks")
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_real_timeout_blocks_identical_side_effects_under_a_new_call_id() {
    struct Retry(std::sync::atomic::AtomicUsize);
    impl builder_provider::Provider for Retry {
        async fn complete(
            &self,
            _: &[Message],
            _: &[serde_json::Value],
            _: &mut dyn FnMut(builder_provider::Event),
        ) -> anyhow::Result<Message> {
            let id = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut message = Message::text(Role::Assistant, "");
            message.tool_calls.push(ToolCall { id: format!("attempt_{id}"), kind: "function".into(), function: Function { name: "shell".into(), arguments: serde_json::json!({"command":"printf x >> marker; sleep 5", "timeout_secs":id + 1}).to_string() } });
            Ok(message)
        }
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let session = store
        .create("timeout", "local", dir.path(), "system")
        .unwrap();
    let mut profile = builder_config::Profile::default();
    profile.pipeline.subagents = false;
    profile.pipeline.code_index = false;
    let agent = builder_app::agent::Agent::new(
        Retry(std::sync::atomic::AtomicUsize::new(0)),
        profile,
        workspace,
        session.clone(),
        builder_app::agent::ApprovalMode::Trust,
        Some(3),
    );
    agent.submit(&mut store, "run the check").unwrap();
    // The guard answers the retry instead of ending the run, so the run goes
    // on to its round cap; the retry never runs, whatever its timeout.
    let error = agent
        .run(&mut store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("limit of 3 model rounds"),
        "{error:#}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("marker")).unwrap(),
        "x"
    );
    let outcomes = store.tool_outcomes(&session).unwrap();
    assert_eq!(outcomes["attempt_0"], ToolOutcome::Uncertain);
    assert_eq!(outcomes["attempt_1"], ToolOutcome::Failed);
    let refused = store.tool_result(&session, "attempt_1").unwrap().unwrap();
    assert!(
        refused.starts_with("NOT RUN") && refused.contains("uncertain"),
        "{refused}"
    );
}

#[tokio::test]
async fn verified_finish_requires_fresh_proof_and_cannot_hide_a_later_failure() {
    use builder_core::domain::research::{Artifact, Completion, Request, Selector};
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("source.txt"), "current").unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let session = store.create("test", "local", dir.path(), "system").unwrap();
    store
        .append(&session, &Message::text(Role::User, "verify"))
        .unwrap();
    let settings = PipelineSettings {
        review: false,
        ..Default::default()
    };
    call(
        &mut store,
        &session,
        "earlier_failure",
        "failed initial check",
        ToolOutcome::Failed,
    );
    call(
        &mut store,
        &session,
        "earlier_timeout",
        "slow check",
        ToolOutcome::Uncertain,
    );
    for (id, request) in [
        (
            "plan",
            Request::Plan {
                criteria: vec!["source verified".into()],
            },
        ),
        (
            "verify",
            Request::Verify {
                hypothesis_id: None,
                criterion: "source verified".into(),
                command: "echo check".into(),
                dependencies: vec![Artifact {
                    path: "source.txt".into(),
                    selector: Selector::File,
                }],
                timeout_secs: Some(5),
            },
        ),
        (
            "finish",
            Request::Finish {
                outcome: Completion::Verified,
                explanation: "fresh passing check".into(),
            },
        ),
    ] {
        let mut message = Message::text(Role::Assistant, "");
        message.tool_calls.push(ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: "research".into(),
                arguments: serde_json::json!({"request":request}).to_string(),
            },
        });
        store.append(&session, &message).unwrap();
        store.claim_tool(&session, id).unwrap();
        let output = builder_app::research::execute_with_settings(
            &NoModel, &store, &session, &workspace, &request, 32768, &settings,
        )
        .await
        .unwrap();
        store
            .complete_tool_with_outcome(&session, id, &output, ToolOutcome::Succeeded)
            .unwrap();
    }
    store
        .append(&session, &Message::text(Role::Assistant, "done"))
        .unwrap();
    assert_eq!(
        assess(&store, &session, &workspace, &settings).unwrap(),
        Outcome::Verified
    );
    call(
        &mut store,
        &session,
        "later_failure",
        "failed final check",
        ToolOutcome::Failed,
    );
    store
        .append(&session, &Message::text(Role::Assistant, "done"))
        .unwrap();
    assert_eq!(
        assess_in_detail(&store, &session, &workspace, &settings).unwrap(),
        Assessment {
            outcome: Outcome::Unverified,
            failed_work: Vec::new(),
            failed_calls: vec!["failed final check".into()],
            refused_read_only: Vec::new(),
        },
        "a failure after the finish keeps it from counting as verified"
    );
    call(
        &mut store,
        &session,
        "recovered_final",
        "failed final check",
        ToolOutcome::Succeeded,
    );
    store
        .append(&session, &Message::text(Role::Assistant, "done"))
        .unwrap();
    assert_eq!(
        assess(&store, &session, &workspace, &settings).unwrap(),
        Outcome::Verified
    );
    let mut later = |id, outcome| {
        call(&mut store, &session, id, id, outcome);
        store
            .append(&session, &Message::text(Role::Assistant, "done"))
            .unwrap();
        assess(&store, &session, &workspace, &settings).unwrap()
    };
    assert_eq!(later("ran", ToolOutcome::Succeeded), Outcome::Verified);
    std::fs::write(dir.path().join("source.txt"), "changed").unwrap();
    assert_eq!(later("stale", ToolOutcome::Succeeded), Outcome::Blocked);
    std::fs::write(dir.path().join("source.txt"), "current").unwrap();
    assert_eq!(later("fresh", ToolOutcome::Succeeded), Outcome::Verified);
    assert_eq!(later("timeout", ToolOutcome::Uncertain), Outcome::Blocked);
}
