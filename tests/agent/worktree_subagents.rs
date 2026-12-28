//! Integration tests for git worktree write-subagents, optional model override,
//! approval/plan-mode gating, and concurrent workspace isolation.

use builder_app::agent::{
    Agent, AgentEvent, ApprovalMode, RunOptions, SYSTEM,
    worktree::{IsolatedWorktree, WorktreeManager},
};
use builder_config::{Profile, SessionRuntimeConfig};
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
use builder_core::domain::session::{
    FileCheckpointRepository, JournalRepository, SessionRepository,
};
use builder_provider::{Event, Provider};
use builder_store::{Store, ToolOutcome};
use builder_tools::Workspace;
use serde_json::{Value, json};
use std::{collections::HashMap, fs, path::Path, process::Command, sync::Mutex};

struct RecordedRequest {
    is_child: bool,
    model: String,
    messages: Vec<Message>,
    tools: Vec<Value>,
}

struct WorktreeRouter {
    parent: Mutex<Vec<Message>>,
    children: Mutex<HashMap<String, Vec<Message>>>,
    requests: Mutex<Vec<RecordedRequest>>,
    switches: Mutex<Vec<String>>,
    /// Ordered log of child requests, their replies and model switches.
    events: Mutex<Vec<String>>,
    switch_returns_true: bool,
}

impl WorktreeRouter {
    fn new(parent: Vec<Message>, children: Vec<(&str, Vec<Message>)>) -> Self {
        Self {
            parent: Mutex::new(parent),
            children: Mutex::new(
                children
                    .into_iter()
                    .map(|(prompt, replies)| (prompt.to_owned(), replies))
                    .collect(),
            ),
            requests: Mutex::new(Vec::new()),
            switches: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            switch_returns_true: false,
        }
    }

    fn with_active_switcher(mut self) -> Self {
        self.switch_returns_true = true;
        self
    }

    fn child_requests(&self) -> Vec<(String, Vec<Message>, Vec<Value>)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|req| req.is_child)
            .map(|req| (req.model.clone(), req.messages.clone(), req.tools.clone()))
            .collect()
    }

    fn switches(&self) -> Vec<String> {
        self.switches.lock().unwrap().clone()
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

impl Provider for WorktreeRouter {
    async fn switch_model(&self, model: &str) -> anyhow::Result<bool> {
        self.switches.lock().unwrap().push(model.to_owned());
        self.events.lock().unwrap().push(format!("switch:{model}"));
        Ok(self.switch_returns_true)
    }

    async fn complete_with_runtime(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        _max_output_tokens: usize,
        _emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        let prompt = messages
            .iter()
            .find(|message| message.role == Role::User)
            .and_then(|message| message.content.clone())
            .unwrap_or_default();
        let is_child = messages.iter().any(|message| {
            message.role == Role::System
                && message.content.as_deref().is_some_and(|text| {
                    text.contains("Builder research subagent")
                        || text.contains("Builder worktree subagent")
                })
        });
        self.requests.lock().unwrap().push(RecordedRequest {
            is_child,
            model: runtime.model.clone(),
            messages: messages.to_vec(),
            tools: tools.to_vec(),
        });
        if is_child {
            self.events.lock().unwrap().push(format!("req:{prompt}"));
            // Let concurrent children interleave.
            tokio::task::yield_now().await;
            self.events.lock().unwrap().push(format!("reply:{prompt}"));
            let mut children = self.children.lock().unwrap();
            let script = children
                .get_mut(&prompt)
                .ok_or_else(|| anyhow::anyhow!("no script for subagent prompt {prompt:?}"))?;
            anyhow::ensure!(!script.is_empty(), "unexpected subagent request");
            Ok(script.remove(0))
        } else {
            let mut parent = self.parent.lock().unwrap();
            anyhow::ensure!(!parent.is_empty(), "unexpected parent request");
            Ok(parent.remove(0))
        }
    }

    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        let runtime = SessionRuntimeConfig::from_profile(&Profile::default());
        self.complete_with_runtime(&runtime, messages, tools, runtime.max_output_tokens, emit)
            .await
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

fn tool_names(tools: &[Value]) -> Vec<&str> {
    tools
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect()
}

fn init_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Builder Test")
            .env("GIT_AUTHOR_EMAIL", "test@builder.local")
            .env("GIT_COMMITTER_NAME", "Builder Test")
            .env("GIT_COMMITTER_EMAIL", "test@builder.local")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init"]);
    // The tests compare bytes, so the runner's own line-ending setting (Git for
    // Windows checks text out with CRLF) must not apply.
    run(&["config", "core.autocrlf", "false"]);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn answer() -> i32 {\n    41\n}\n",
    )
    .unwrap();
    fs::write(dir.join("README.md"), "# Test Repo\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);
}

fn git_worktree_count(repo: &Path) -> usize {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .matches("worktree ")
        .count()
}

fn git_branch_count(repo: &Path) -> usize {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["branch", "--list"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

struct Fixture {
    _home: tempfile::TempDir,
    root: tempfile::TempDir,
    store: Store,
    session: String,
}

impl Fixture {
    fn new_git() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        init_git_repo(root.path());
        Self::from_dirs(home, root)
    }

    /// A repository checked out as Git for Windows does by default: LF in the
    /// commits, CRLF in the working files.
    fn new_git_crlf() -> Self {
        let f = Self::new_git();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(f.root.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        git(&["config", "core.autocrlf", "true"]);
        fs::remove_file(f.root.path().join("src/lib.rs")).unwrap();
        git(&["checkout", "--", "src/lib.rs"]);
        assert_eq!(
            fs::read_to_string(f.root.path().join("src/lib.rs")).unwrap(),
            "pub fn answer() -> i32 {\r\n    41\r\n}\r\n"
        );
        f
    }

    fn new_non_git() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("notes.txt"), "plain directory\n").unwrap();
        Self::from_dirs(home, root)
    }

    fn from_dirs(home: tempfile::TempDir, root: tempfile::TempDir) -> Self {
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
            .append(&session, &Message::text(Role::User, "delegate work"))
            .unwrap();
        Self {
            _home: home,
            root,
            store,
            session,
        }
    }

    fn agent(
        &self,
        approval: ApprovalMode,
        profile: Profile,
        router: WorktreeRouter,
    ) -> Agent<WorktreeRouter> {
        Agent::new(
            router,
            profile,
            Workspace::unenforced(self.root.path()).unwrap(),
            self.session.clone(),
            approval,
            Some(6),
        )
    }
}

#[tokio::test]
async fn worktree_subagent_isolates_edits_captures_diff_and_cleans_up_with_zero_leaks() {
    let mut f = Fixture::new_git();
    let initial_branches = git_branch_count(f.root.path());

    let prompt = "Update answer() to 42 and add notes.txt in isolation.";
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "wt-1",
                "subagent",
                json!({
                    "description": "update answer",
                    "prompt": prompt,
                    "isolation": "worktree"
                }),
            )]),
            Message::text(Role::Assistant, "Reviewed isolated diff."),
        ],
        vec![(
            prompt,
            vec![
                calls(&[("c-read", "read_file", json!({"path": "src/lib.rs"}))]),
                calls(&[
                    (
                        "c-edit",
                        "edit_file",
                        json!({"path": "src/lib.rs", "old": "    41", "new": "    42"}),
                    ),
                    (
                        "c-write",
                        "write_file",
                        json!({"path": "added.txt", "content": "isolated note\n"}),
                    ),
                    ("c-shell", "shell", json!({"command": "echo worktree-ok"})),
                ]),
                Message::text(
                    Role::Assistant,
                    "Updated answer() to 42 and created added.txt.",
                ),
            ],
        )],
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    // Parent workspace is 100% untouched because apply_patch defaulted to false.
    assert_eq!(
        fs::read_to_string(f.root.path().join("src/lib.rs")).unwrap(),
        "pub fn answer() -> i32 {\n    41\n}\n"
    );
    assert!(!f.root.path().join("added.txt").exists());

    // Zero leaked worktrees and zero new branches.
    assert_eq!(git_worktree_count(f.root.path()), 1);
    assert_eq!(git_branch_count(f.root.path()), initial_branches);
    assert!(!f.root.path().join(".builder/worktrees").exists());

    // Child was offered write/edit/patch/shell tools, never nested subagents or bg daemons.
    let children = agent.provider.child_requests();
    assert!(!children.is_empty());
    let offered = tool_names(&children[0].2);
    for expected in [
        "read_file",
        "edit_file",
        "write_file",
        "apply_patch",
        "shell",
    ] {
        assert!(
            offered.contains(&expected),
            "missing {expected} in {offered:?}"
        );
    }
    for forbidden in ["subagent", "shell_bg", "shell_stop", "todo_write"] {
        assert!(
            !offered.contains(&forbidden),
            "forbidden tool {forbidden} offered in {offered:?}"
        );
    }

    // Structured report includes summary, changed files, diff, and applied status.
    let report = f.store.tool_result(&f.session, "wt-1").unwrap().unwrap();
    assert!(
        report.starts_with("Subagent report · update answer · worktree · 4 tool calls"),
        "{report}"
    );
    assert!(report.contains("Updated answer() to 42"), "{report}");
    assert!(report.contains("Applied to parent: no"), "{report}");
    assert!(report.contains("M src/lib.rs"), "{report}");
    assert!(report.contains("A added.txt"), "{report}");
    assert!(report.contains("-    41"), "{report}");
    assert!(report.contains("+    42"), "{report}");
    assert!(report.contains("+isolated note"), "{report}");
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap()["wt-1"],
        ToolOutcome::Succeeded
    );
}

#[tokio::test]
async fn worktree_subagent_apply_patch_applies_clean_changes_and_marks_changed() {
    let mut f = Fixture::new_git();
    let prompt = "Update answer() to 42 and create applied.txt.";
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "wt-apply",
                "subagent",
                json!({
                    "description": "apply answer fix",
                    "prompt": prompt,
                    "isolation": "worktree",
                    "apply_patch": true
                }),
            )]),
            Message::text(Role::Assistant, "Applied cleanly."),
        ],
        vec![(
            prompt,
            vec![
                calls(&[("r1", "read_file", json!({"path": "src/lib.rs"}))]),
                calls(&[
                    (
                        "e1",
                        "edit_file",
                        json!({"path": "src/lib.rs", "old": "41", "new": "42"}),
                    ),
                    (
                        "w1",
                        "write_file",
                        json!({"path": "applied.txt", "content": "from worktree\n"}),
                    ),
                ]),
                Message::text(Role::Assistant, "Done and verified."),
            ],
        )],
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    assert_eq!(
        fs::read_to_string(f.root.path().join("src/lib.rs")).unwrap(),
        "pub fn answer() -> i32 {\n    42\n}\n"
    );
    assert_eq!(
        fs::read_to_string(f.root.path().join("applied.txt")).unwrap(),
        "from worktree\n"
    );
    assert_eq!(git_worktree_count(f.root.path()), 1);
    assert!(!f.root.path().join(".builder/worktrees").exists());

    let report = f
        .store
        .tool_result(&f.session, "wt-apply")
        .unwrap()
        .unwrap();
    assert!(
        report.contains("Applied to parent: yes (2 files applied to parent workspace)"),
        "{report}"
    );
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap()["wt-apply"],
        ToolOutcome::Changed
    );
}

#[tokio::test]
async fn a_crlf_checkout_of_the_baseline_is_not_drift_and_takes_the_change() {
    let mut f = Fixture::new_git_crlf();
    let prompt = "Update answer() to 42.";
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "wt-crlf",
                "subagent",
                json!({
                    "description": "apply to a CRLF checkout",
                    "prompt": prompt,
                    "isolation": "worktree",
                    "apply_patch": true
                }),
            )]),
            Message::text(Role::Assistant, "Applied."),
        ],
        vec![(
            prompt,
            vec![
                calls(&[("r1", "read_file", json!({"path": "src/lib.rs"}))]),
                calls(&[(
                    "e1",
                    "edit_file",
                    json!({"path": "src/lib.rs", "old": "41", "new": "42"}),
                )]),
                Message::text(Role::Assistant, "Done."),
            ],
        )],
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    let report = f.store.tool_result(&f.session, "wt-crlf").unwrap().unwrap();
    assert!(
        report.contains("Applied to parent: yes (1 files applied to parent workspace)"),
        "{report}"
    );
    // The worktree checks out as the parent does, so the line endings stay.
    assert_eq!(
        fs::read_to_string(f.root.path().join("src/lib.rs")).unwrap(),
        "pub fn answer() -> i32 {\r\n    42\r\n}\r\n"
    );
}

#[tokio::test]
async fn worktree_apply_patch_refuses_drifted_parent_and_still_cleans_up() {
    let mut f = Fixture::new_git();
    // Introduce uncommitted drift in parent working tree.
    fs::write(
        f.root.path().join("src/lib.rs"),
        "pub fn answer() -> i32 {\n    99\n}\n",
    )
    .unwrap();

    let prompt = "Edit src/lib.rs and add extra.txt.";
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "wt-drift",
                "subagent",
                json!({
                    "description": "drifted apply",
                    "prompt": prompt,
                    "isolation": "worktree",
                    "apply_patch": true
                }),
            )]),
            Message::text(Role::Assistant, "Drift prevented overwrite."),
        ],
        vec![(
            prompt,
            vec![
                calls(&[("r1", "read_file", json!({"path": "src/lib.rs"}))]),
                calls(&[
                    (
                        "e1",
                        "edit_file",
                        json!({"path": "src/lib.rs", "old": "41", "new": "42"}),
                    ),
                    (
                        "w1",
                        "write_file",
                        json!({"path": "extra.txt", "content": "should not apply\n"}),
                    ),
                ]),
                Message::text(Role::Assistant, "Edited in worktree."),
            ],
        )],
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    // Parent drift preserved; extra.txt was not written; zero leaked worktrees.
    assert_eq!(
        fs::read_to_string(f.root.path().join("src/lib.rs")).unwrap(),
        "pub fn answer() -> i32 {\n    99\n}\n"
    );
    assert!(!f.root.path().join("extra.txt").exists());
    assert_eq!(git_worktree_count(f.root.path()), 1);

    let result = f
        .store
        .tool_result(&f.session, "wt-drift")
        .unwrap()
        .unwrap();
    // The refusal keeps the child's work: its report, changed files and diff.
    assert!(result.contains("Edited in worktree."), "{result}");
    assert!(result.contains("parent drifted"), "{result}");
    assert!(result.contains("Nothing was applied"), "{result}");
    assert!(result.contains("+    42"), "the diff is kept: {result}");
    assert!(result.contains("extra.txt"), "{result}");
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap()["wt-drift"],
        ToolOutcome::Failed
    );
}

#[tokio::test]
async fn non_git_workspace_returns_graceful_error_without_corrupting_workspace() {
    let mut f = Fixture::new_non_git();
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "wt-nongit",
                "subagent",
                json!({
                    "description": "try worktree",
                    "prompt": "Make an edit.",
                    "isolation": "worktree"
                }),
            )]),
            Message::text(Role::Assistant, "Worktree unavailable outside git."),
        ],
        vec![],
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    let result = f
        .store
        .tool_result(&f.session, "wt-nongit")
        .unwrap()
        .unwrap();
    assert!(result.contains("ERROR:"), "{result}");
    assert!(result.contains("not inside a git repository"), "{result}");
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap()["wt-nongit"],
        ToolOutcome::Failed
    );
    assert!(agent.provider.child_requests().is_empty());
    assert!(!f.root.path().join(".builder").exists());
}

#[tokio::test]
async fn readonly_approval_mode_blocks_worktree_subagents_but_allows_readonly_subagents() {
    let mut f = Fixture::new_git();
    let ro_prompt = "Read README.md.";
    let router = WorktreeRouter::new(
        vec![
            calls(&[
                (
                    "sub-ro",
                    "subagent",
                    json!({
                        "description": "read readme",
                        "prompt": ro_prompt
                    }),
                ),
                (
                    "sub-wt",
                    "subagent",
                    json!({
                        "description": "edit in worktree",
                        "prompt": "Change src/lib.rs.",
                        "isolation": "worktree"
                    }),
                ),
                (
                    "sub-wt-apply",
                    "subagent",
                    json!({
                        "description": "apply in worktree",
                        "prompt": "Change src/lib.rs.",
                        "isolation": "worktree",
                        "apply_patch": true
                    }),
                ),
            ]),
            Message::text(Role::Assistant, "Read-only succeeded; worktree blocked."),
        ],
        vec![(
            ro_prompt,
            vec![Message::text(Role::Assistant, "README says Test Repo.")],
        )],
    );

    let agent = f.agent(ApprovalMode::ReadOnly, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| {
            panic!("ReadOnly mode must deny without prompting")
        })
        .await
        .unwrap();

    let outcomes = f.store.tool_outcomes(&f.session).unwrap();
    assert_eq!(outcomes["sub-ro"], ToolOutcome::Succeeded);
    assert_eq!(outcomes["sub-wt"], ToolOutcome::Denied);
    assert_eq!(outcomes["sub-wt-apply"], ToolOutcome::Denied);

    let wt_result = f.store.tool_result(&f.session, "sub-wt").unwrap().unwrap();
    assert!(wt_result.starts_with("DENIED:"), "{wt_result}");
    assert_eq!(agent.provider.child_requests().len(), 1);
    assert_eq!(git_worktree_count(f.root.path()), 1);
}

#[tokio::test]
async fn plan_mode_blocks_worktree_subagents_while_allowing_readonly_subagents() {
    let mut f = Fixture::new_git();
    let ro_prompt = "Inspect README.md.";
    let router = WorktreeRouter::new(
        vec![
            calls(&[
                (
                    "plan-ro",
                    "subagent",
                    json!({
                        "description": "inspect readme",
                        "prompt": ro_prompt,
                        "isolation": "readonly"
                    }),
                ),
                (
                    "plan-wt",
                    "subagent",
                    json!({
                        "description": "implement fix",
                        "prompt": "Edit src/lib.rs.",
                        "isolation": "worktree",
                        "apply_patch": true
                    }),
                ),
            ]),
            Message::text(Role::Assistant, "Plan ready."),
        ],
        vec![(
            ro_prompt,
            vec![Message::text(Role::Assistant, "README inspected.")],
        )],
    );

    let mut plan_router = builder_app::agent::MacroPhaseRouter::new(
        "local".into(),
        Profile::default(),
        Default::default(),
    );
    let proposal = plan_router.propose_plan_mode(true).unwrap();
    plan_router.commit(proposal).unwrap();
    let mut agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run_with_options(
            &mut f.store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                router: Some(&mut plan_router),
                subagents: None,
            },
        )
        .await
        .unwrap();

    let outcomes = f.store.tool_outcomes(&f.session).unwrap();
    assert_eq!(outcomes["plan-ro"], ToolOutcome::Succeeded);
    assert_eq!(outcomes["plan-wt"], ToolOutcome::Failed);

    let wt_result = f.store.tool_result(&f.session, "plan-wt").unwrap().unwrap();
    assert!(
        wt_result.starts_with(builder_app::agent::PLAN_MODE_REFUSAL_PREFIX),
        "{wt_result}"
    );
    assert_eq!(agent.provider.child_requests().len(), 1);
    assert_eq!(git_worktree_count(f.root.path()), 1);
}

#[tokio::test]
async fn ask_approval_mode_prompts_for_worktree_subagents() {
    let mut f = Fixture::new_git();
    let mut prompted = Vec::new();
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "ask-wt",
                "subagent",
                json!({
                    "description": "try edit",
                    "prompt": "Edit README.md.",
                    "isolation": "worktree"
                }),
            )]),
            Message::text(Role::Assistant, "User declined."),
        ],
        vec![],
    );

    let agent = f.agent(ApprovalMode::Ask, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |action| {
            prompted.push(action.description());
            false
        })
        .await
        .unwrap();

    assert_eq!(prompted.len(), 1);
    assert!(prompted[0].contains("subagent [worktree]"), "{prompted:?}");
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap()["ask-wt"],
        ToolOutcome::Denied
    );
    assert!(agent.provider.child_requests().is_empty());
}

#[tokio::test]
async fn subagent_model_override_switches_only_when_explicitly_requested() {
    let mut f = Fixture::new_git();
    let profile = Profile {
        model: "qwen4-35b-default".into(),
        ..Profile::default()
    };

    let inherit_prompt = "Check README with inherited model.";
    let override_prompt = "Edit in worktree with overridden model.";
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "sub-inherit",
                "subagent",
                json!({
                    "description": "inherit model",
                    "prompt": inherit_prompt
                }),
            )]),
            calls(&[(
                "sub-override",
                "subagent",
                json!({
                    "description": "override model",
                    "prompt": override_prompt,
                    "isolation": "worktree",
                    "model": "qwen4-27b-planner"
                }),
            )]),
            Message::text(Role::Assistant, "Both completed."),
        ],
        vec![
            (
                inherit_prompt,
                vec![Message::text(Role::Assistant, "Inherited model answer.")],
            ),
            (
                override_prompt,
                vec![Message::text(Role::Assistant, "Overridden model answer.")],
            ),
        ],
    )
    .with_active_switcher();

    let agent = f.agent(ApprovalMode::Trust, profile, router);
    let mut progress_descriptions = Vec::new();
    agent
        .run(
            &mut f.store,
            &mut |event| {
                if let AgentEvent::SubagentProgress { description, .. } = event {
                    progress_descriptions.push(description);
                }
            },
            &mut |_| true,
        )
        .await
        .unwrap();

    let children = agent.provider.child_requests();
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].0, "qwen4-35b-default");
    assert_eq!(children[1].0, "qwen4-27b-planner");

    // First subagent omitted `model` -> zero switch calls.
    // Second subagent explicitly requested `qwen4-27b-planner` -> switched to it,
    // then restored parent's `qwen4-35b-default` afterwards.
    assert_eq!(
        agent.provider.switches(),
        vec!["qwen4-27b-planner", "qwen4-35b-default"]
    );
    assert_eq!(git_worktree_count(f.root.path()), 1);
}

#[test]
fn concurrent_isolated_worktrees_are_independent_and_clean_up_cleanly() {
    let repo = tempfile::tempdir().unwrap();
    init_git_repo(repo.path());

    let manager = WorktreeManager::new(repo.path()).unwrap();
    let wt_a = manager.create().unwrap();
    let wt_b = IsolatedWorktree::create(repo.path()).unwrap();

    assert_ne!(wt_a.path(), wt_b.path());
    assert_eq!(git_worktree_count(repo.path()), 3);

    fs::write(wt_a.path().join("only_a.txt"), "from a\n").unwrap();
    fs::write(wt_b.path().join("only_b.txt"), "from b\n").unwrap();

    assert!(wt_a.path().join("only_a.txt").exists());
    assert!(!wt_a.path().join("only_b.txt").exists());
    assert!(wt_b.path().join("only_b.txt").exists());
    assert!(!wt_b.path().join("only_a.txt").exists());

    // Dropping wt_a must not disturb wt_b.
    let path_a = wt_a.path().to_path_buf();
    drop(wt_a);
    assert!(!path_a.exists());
    assert!(wt_b.path().exists());
    assert_eq!(git_worktree_count(repo.path()), 2);

    // Dropping wt_b removes the last worktree and cleans up `.builder/worktrees`.
    let path_b = wt_b.path().to_path_buf();
    drop(wt_b);
    assert!(!path_b.exists());
    assert_eq!(git_worktree_count(repo.path()), 1);
    assert!(!repo.path().join(".builder/worktrees").exists());
}

#[tokio::test]
async fn apply_to_parent_refuses_sensitive_paths_atomically() {
    let repo = tempfile::tempdir().unwrap();
    init_git_repo(repo.path());

    for sensitive in [
        ".env",
        "certs/private.key",
        ".netrc",
        "config/credentials.json",
    ] {
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        // Also touch a benign file to prove refusal is atomic (zero parent writes).
        fs::write(wt.path().join("benign.txt"), "should not apply\n").unwrap();
        let target = wt.path().join(sensitive);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&target, "SECRET=top-secret\n").unwrap();

        let workspace = Workspace::unenforced(repo.path()).unwrap();
        let outcome = wt.apply_to_parent(&workspace, &mut |_| Ok(())).await;
        let err = outcome
            .error
            .expect("sensitive path must be refused")
            .to_string();
        assert!(outcome.applied.is_empty());
        assert!(
            err.contains("unsafe worktree path") && err.contains("secret/credential"),
            "expected sensitive path refusal for {sensitive}, got: {err}"
        );
        assert!(
            !repo.path().join(sensitive).exists(),
            "sensitive file {sensitive} must not exist in parent"
        );
        assert!(
            !repo.path().join("benign.txt").exists(),
            "benign file must not be written when sensitive file is rejected"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn apply_to_parent_refuses_parent_symlink_directory_and_target() {
    use std::os::unix::fs::symlink;

    let repo = tempfile::tempdir().unwrap();
    init_git_repo(repo.path());
    let outside = tempfile::tempdir().unwrap();

    // Parent repository has a symlinked directory pointing outside the repo.
    symlink(outside.path(), repo.path().join("linked_dir")).unwrap();

    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::create_dir_all(wt.path().join("linked_dir")).unwrap();
    fs::write(wt.path().join("linked_dir/pwned.txt"), "escaped!\n").unwrap();

    let workspace = Workspace::unenforced(repo.path()).unwrap();
    let err = wt
        .apply_to_parent(&workspace, &mut |_| Ok(()))
        .await
        .error
        .expect("symlink must be refused")
        .to_string();
    assert!(
        err.contains("symlink"),
        "expected symlink refusal, got: {err}"
    );
    assert!(
        !outside.path().join("pwned.txt").exists(),
        "must never write through parent symlink outside repo"
    );
}

#[test]
fn worktree_subagent_action_always_has_execute_risk() {
    use builder_tools::{Action, Risk, SUBAGENT_TOOL};

    for args in [
        json!({
            "description": "isolated inspect + shell",
            "prompt": "Run tests in worktree.",
            "isolation": "worktree"
        }),
        json!({
            "description": "isolated edit without apply",
            "prompt": "Try refactor.",
            "isolation": "worktree",
            "apply_patch": false
        }),
        json!({
            "description": "isolated edit with apply",
            "prompt": "Apply refactor.",
            "isolation": "worktree",
            "apply_patch": true
        }),
    ] {
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: Function {
                name: SUBAGENT_TOOL.into(),
                arguments: args.to_string(),
            },
        };
        let action = Action::from_call(&call).unwrap();
        assert_eq!(
            action.risk(),
            Risk::Execute,
            "worktree subagent must always be Risk::Execute: {args}"
        );
    }
}

#[tokio::test]
async fn undo_reverts_worktree_applied_modified_added_and_deleted_files() {
    use builder_app::agent::undo::UndoManager;

    let mut f = Fixture::new_git();
    let prompt = "Edit src/lib.rs, add created.txt, and delete README.md.";
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "wt-undo",
                "subagent",
                json!({
                    "description": "apply worktree edits",
                    "prompt": prompt,
                    "isolation": "worktree",
                    "apply_patch": true
                }),
            )]),
            Message::text(Role::Assistant, "Applied worktree changes."),
        ],
        vec![(
            prompt,
            vec![
                calls(&[("r1", "read_file", json!({"path": "src/lib.rs"}))]),
                calls(&[
                    (
                        "e1",
                        "edit_file",
                        json!({"path": "src/lib.rs", "old": "41", "new": "99"}),
                    ),
                    (
                        "w1",
                        "write_file",
                        json!({"path": "created.txt", "content": "new file from worktree\n"}),
                    ),
                    ("s1", "shell", json!({"command": "rm README.md"})),
                ]),
                Message::text(Role::Assistant, "Modified, created, and deleted files."),
            ],
        )],
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    // Confirm worktree changes were applied to the parent workspace.
    assert_eq!(
        fs::read_to_string(f.root.path().join("src/lib.rs")).unwrap(),
        "pub fn answer() -> i32 {\n    99\n}\n"
    );
    assert_eq!(
        fs::read_to_string(f.root.path().join("created.txt")).unwrap(),
        "new file from worktree\n"
    );
    assert!(!f.root.path().join("README.md").exists());

    // `/undo` must restore src/lib.rs, recreate README.md, and delete created.txt.
    let undo = UndoManager::new(&agent.workspace)
        .undo_turns(&mut f.store, &f.session, 1, true, false)
        .unwrap();
    assert_eq!(undo.turns_undone, 1);
    assert!(
        undo.files.warnings.is_empty(),
        "unexpected undo warnings: {:?}",
        undo.files.warnings
    );
    assert!(
        undo.files.restored.contains(&"src/lib.rs".to_owned()),
        "{:?}",
        undo.files.restored
    );
    assert!(
        undo.files.restored.contains(&"README.md".to_owned()),
        "{:?}",
        undo.files.restored
    );
    assert_eq!(undo.files.deleted, vec!["created.txt"]);

    assert_eq!(
        fs::read_to_string(f.root.path().join("src/lib.rs")).unwrap(),
        "pub fn answer() -> i32 {\n    41\n}\n"
    );
    assert_eq!(
        fs::read_to_string(f.root.path().join("README.md")).unwrap(),
        "# Test Repo\n"
    );
    assert!(!f.root.path().join("created.txt").exists());
}

#[tokio::test]
async fn a_subagent_that_switches_the_model_never_runs_beside_other_subagents() {
    let mut f = Fixture::new_git();
    let profile = Profile {
        model: "parent-model".into(),
        ..Profile::default()
    };
    let router = WorktreeRouter::new(
        vec![
            calls(&[
                (
                    "plain",
                    "subagent",
                    json!({"description": "plain", "prompt": "plain-task"}),
                ),
                (
                    "switching",
                    "subagent",
                    json!({"description": "other model", "prompt": "switching-task", "model": "other-model"}),
                ),
            ]),
            Message::text(Role::Assistant, "Both done."),
        ],
        vec![
            ("plain-task", vec![Message::text(Role::Assistant, "plain report")]),
            (
                "switching-task",
                vec![Message::text(Role::Assistant, "switched report")],
            ),
        ],
    )
    .with_active_switcher();

    let agent = f.agent(ApprovalMode::Trust, profile, router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    // Concurrent children would reach the model-switch before the plain
    // child's reply; serialized, the plain child finishes first.
    assert_eq!(
        agent.provider.events(),
        [
            "req:plain-task",
            "reply:plain-task",
            "switch:other-model",
            "req:switching-task",
            "reply:switching-task",
            "switch:parent-model",
        ]
    );
}

#[tokio::test]
async fn the_parent_model_is_restored_when_a_subagent_fails_before_it_starts() {
    let mut f = Fixture::new_git();
    // A subagent session cannot start another subagent, so `create_subagent`
    // fails after the model has already been switched for the child.
    let nested = f
        .store
        .create_subagent(&f.session, "seed", "nested", SYSTEM)
        .unwrap();
    f.store
        .append(&nested, &Message::text(Role::User, "delegate"))
        .unwrap();
    f.session = nested;
    let profile = Profile {
        model: "parent-model".into(),
        ..Profile::default()
    };
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "doomed",
                "subagent",
                json!({"description": "x", "prompt": "never runs", "model": "other-model"}),
            )]),
            Message::text(Role::Assistant, "It failed."),
        ],
        Vec::new(),
    )
    .with_active_switcher();

    let agent = f.agent(ApprovalMode::Trust, profile, router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    let result = f.store.tool_result(&f.session, "doomed").unwrap().unwrap();
    assert!(result.contains("cannot start another subagent"), "{result}");
    assert_eq!(
        agent.provider.switches(),
        ["other-model", "parent-model"],
        "the early failure must still switch back"
    );
}

/// A worktree child that adds a root file and a file under `src/`, plus whatever
/// else `shell` does.
fn adding_router(prompt: &str, call: &str, shell: Option<&str>) -> WorktreeRouter {
    let mut tools = vec![
        (
            "w1",
            "write_file",
            json!({"path": "a_small.txt", "content": "small\n"}),
        ),
        (
            "w2",
            "write_file",
            json!({"path": "src/z_new.txt", "content": "second\n"}),
        ),
    ];
    if let Some(command) = shell {
        tools.push(("s1", "shell", json!({"command": command})));
    }
    WorktreeRouter::new(
        vec![
            calls(&[(
                call,
                "subagent",
                json!({
                    "description": "apply",
                    "prompt": prompt,
                    "isolation": "worktree",
                    "apply_patch": true
                }),
            )]),
            Message::text(Role::Assistant, "Handled."),
        ],
        vec![(
            prompt,
            vec![calls(&tools), Message::text(Role::Assistant, "Wrote them.")],
        )],
    )
}

#[tokio::test]
async fn an_oversize_file_refuses_the_whole_apply_and_keeps_the_report_and_diff() {
    let mut f = Fixture::new_git();
    let prompt = "Add small files and an oversize one.";
    let router = adding_router(
        prompt,
        "wt-big",
        Some("head -c 3145728 /dev/zero > z_big.bin"),
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    let result = f.store.tool_result(&f.session, "wt-big").unwrap().unwrap();
    assert!(result.contains("Wrote them."), "{result}");
    assert!(
        result.contains("NO. Refused or failed") && result.contains("z_big.bin"),
        "{result}"
    );
    assert!(result.contains("+small"), "the diff is kept: {result}");
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap()["wt-big"],
        ToolOutcome::Failed
    );
    // Nothing was written, so there is nothing to undo.
    assert!(!f.root.path().join("a_small.txt").exists());
    assert!(!f.root.path().join("src/z_new.txt").exists());
    assert!(
        f.store
            .turn_file_checkpoints_for_session(&f.session)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_child_that_never_reported_is_not_applied() {
    let mut f = Fixture::new_git();
    let prompt = "Write a file, then die.";
    // The script ends after the write, so the child's next request, and the
    // report that follows it, both fail.
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "wt-dead",
                "subagent",
                json!({
                    "description": "dies",
                    "prompt": prompt,
                    "isolation": "worktree",
                    "apply_patch": true
                }),
            )]),
            Message::text(Role::Assistant, "Handled."),
        ],
        vec![(
            prompt,
            vec![calls(&[(
                "w1",
                "write_file",
                json!({"path": "half_done.txt", "content": "unfinished\n"}),
            )])],
        )],
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    let result = f.store.tool_result(&f.session, "wt-dead").unwrap().unwrap();
    assert!(
        result.contains("stopped before reporting") && result.contains("A half_done.txt"),
        "{result}"
    );
    assert!(!f.root.path().join("half_done.txt").exists());
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap()["wt-dead"],
        ToolOutcome::Failed
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_io_failure_midway_reports_the_files_applied_and_keeps_their_undo_records() {
    use builder_app::agent::undo::UndoManager;
    use std::os::unix::fs::PermissionsExt;

    let mut f = Fixture::new_git();
    let prompt = "Add a file at the root and one under src.";
    let router = adding_router(prompt, "wt-partial", None);
    // Validation cannot see this: the second file's temp file cannot be created.
    let src = f.root.path().join("src");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(src.join("probe"), "").is_ok() {
        // Running as a user the permission bits do not bind (root).
        return;
    }

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    let run = agent.run(&mut f.store, &mut |_| {}, &mut |_| true).await;
    fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
    run.unwrap();

    let result = f
        .store
        .tool_result(&f.session, "wt-partial")
        .unwrap()
        .unwrap();
    assert!(result.contains("Wrote them."), "{result}");
    assert!(result.contains("PARTIAL"), "{result}");
    assert!(result.contains("A a_small.txt"), "{result}");
    assert!(result.contains("src/z_new.txt"), "{result}");
    assert!(result.contains("+small"), "the diff is kept: {result}");
    assert_eq!(
        f.store.tool_outcomes(&f.session).unwrap()["wt-partial"],
        ToolOutcome::Changed
    );
    assert!(f.root.path().join("a_small.txt").exists());
    assert!(!f.root.path().join("src/z_new.txt").exists());

    // The record of the applied file was saved, and /undo covers it.
    let saved = f
        .store
        .turn_file_checkpoints_for_session(&f.session)
        .unwrap();
    assert_eq!(
        saved.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
        ["a_small.txt"]
    );
    let undo = UndoManager::new(&agent.workspace)
        .undo_turns(&mut f.store, &f.session, 1, true, false)
        .unwrap();
    assert_eq!(undo.files.deleted, vec!["a_small.txt"]);
    assert!(!f.root.path().join("a_small.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_cleanup_failure_after_apply_is_a_warning_and_keeps_the_checkpoints() {
    use builder_app::agent::undo::UndoManager;
    use std::os::unix::fs::PermissionsExt;

    // A read-only directory the worktree cannot delete; root ignores that.
    let uid = Command::new("id").arg("-u").output().unwrap();
    if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
        return;
    }
    let mut f = Fixture::new_git();
    let prompt = "Add a file, then make the worktree undeletable.";
    let router = WorktreeRouter::new(
        vec![
            calls(&[(
                "wt-clean",
                "subagent",
                json!({
                    "description": "cleanup",
                    "prompt": prompt,
                    "isolation": "worktree",
                    "apply_patch": true
                }),
            )]),
            Message::text(Role::Assistant, "Done."),
        ],
        vec![(
            prompt,
            vec![
                calls(&[
                    (
                        "w1",
                        "write_file",
                        json!({"path": "kept.txt", "content": "kept\n"}),
                    ),
                    (
                        "s1",
                        "shell",
                        json!({"command": "mkdir -p .builder/locked && touch .builder/locked/x && chmod 555 .builder/locked"}),
                    ),
                ]),
                Message::text(Role::Assistant, "Finished."),
            ],
        )],
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    let run = agent.run(&mut f.store, &mut |_| {}, &mut |_| true).await;
    // Let the temporary directory be removed whatever the assertions find.
    let unlock = || {
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(f.root.path().join(".builder"))
            .status();
        let _ = fs::set_permissions(
            f.root.path().join(".builder/worktrees"),
            fs::Permissions::from_mode(0o755),
        );
    };
    let result = f
        .store
        .tool_result(&f.session, "wt-clean")
        .unwrap()
        .unwrap();
    let outcome = f.store.tool_outcomes(&f.session).unwrap()["wt-clean"];
    let undo =
        UndoManager::new(&agent.workspace).undo_turns(&mut f.store, &f.session, 1, true, false);
    unlock();
    run.unwrap();

    assert!(
        result.contains("Warning: Worktree cleanup failed"),
        "{result}"
    );
    assert!(result.contains("yes (1 files applied"), "{result}");
    assert_eq!(outcome, ToolOutcome::Changed);
    assert_eq!(undo.unwrap().files.deleted, vec!["kept.txt"]);
}

#[tokio::test]
async fn an_unrecordable_checkpoint_is_reported_instead_of_swallowed() {
    let mut f = Fixture::new_git();
    // Make recording any checkpoint fail, as a full disk or locked journal would.
    rusqlite::Connection::open(f._home.path().join("builder.sqlite3"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_checkpoint BEFORE INSERT ON turn_file_checkpoints
             BEGIN SELECT RAISE(ABORT, 'journal is full'); END;",
        )
        .unwrap();
    let router = WorktreeRouter::new(
        vec![
            calls(&[("r1", "read_file", json!({"path": "src/lib.rs"}))]),
            calls(&[(
                "e1",
                "edit_file",
                json!({"path": "src/lib.rs", "old": "41", "new": "42"}),
            )]),
            Message::text(Role::Assistant, "Edited."),
        ],
        Vec::new(),
    );

    let agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run(&mut f.store, &mut |_| {}, &mut |_| true)
        .await
        .unwrap();

    assert!(
        fs::read_to_string(f.root.path().join("src/lib.rs"))
            .unwrap()
            .contains("42")
    );
    let result = f.store.tool_result(&f.session, "e1").unwrap().unwrap();
    assert!(
        result.contains("WARNING: /undo will not restore src/lib.rs")
            && result.contains("journal is full"),
        "{result}"
    );
}

#[tokio::test]
async fn cancelled_worktree_subagent_never_applies_edits_during_report_phase() {
    use builder_app::agent::subagent_manager::{SpawnSubagentRequest, SubagentManager};
    use builder_core::domain::subagent::{SubagentIsolation, SubagentMode, SubagentStatus};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;

    /// Writes a file in the worktree, then blocks during the report call until
    /// cancelled so we can prove cancellation during `conclude_child_run` never
    /// applies the worktree edit to the parent workspace.
    struct SlowReportProvider {
        in_report: Arc<AtomicBool>,
        step: Mutex<usize>,
    }

    impl Provider for SlowReportProvider {
        async fn complete(
            &self,
            _messages: &[Message],
            tools: &[Value],
            _emit: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            let n = {
                let mut s = self.step.lock().unwrap();
                let cur = *s;
                *s += 1;
                cur
            };
            if n == 0 && !tools.is_empty() {
                return Ok(calls(&[(
                    "w1",
                    "write_file",
                    json!({"path": "should_not_land.txt", "content": "leaked\n"}),
                )]));
            }
            if n == 1 && !tools.is_empty() {
                // Return empty assistant reply so the worker enters
                // `conclude_child_run` -> `child.report` (which has no tools).
                return Ok(Message::text(Role::Assistant, ""));
            }
            self.in_report.store(true, Ordering::SeqCst);
            std::future::pending::<anyhow::Result<Message>>().await
        }
    }

    let f = Fixture::new_git();
    let in_report = Arc::new(AtomicBool::new(false));
    let manager = SubagentManager::new(false);
    let child_store = builder_store::Store::open(f._home.path()).unwrap();
    let workspace = Workspace::unenforced(f.root.path()).unwrap();

    let (child_id, _fg_rx, _detach_rx) = manager
        .spawn_subagent(
            child_store,
            SpawnSubagentRequest {
                parent_session: f.session.clone(),
                call_id: "wt-cancel".into(),
                description: "worktree cancel test".into(),
                prompt: "Write a file in the worktree.".into(),
                isolation: SubagentIsolation::Worktree,
                apply_patch: true,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace,
                tool_filter: None,
                provider: Box::new(SlowReportProvider {
                    in_report: Arc::clone(&in_report),
                    step: Mutex::new(0),
                }),
                parallel_capacity: None,
                gate_active: false,
            },
        )
        .unwrap();

    // Wait until the child has written the file in its isolated worktree and
    // entered the reporting phase (`conclude_child_run`).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !in_report.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "worker never reached report phase"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(manager.stop(&f.session, "wt-cancel"));
    manager.wait_until_idle(Duration::from_secs(5)).await;
    assert_eq!(
        manager.active_count(Some(&f.session)),
        0,
        "cancelled worktree worker must stop promptly during report phase"
    );

    assert!(
        !f.root.path().join("should_not_land.txt").exists(),
        "cancelled worktree subagent must NEVER apply edits to parent workspace"
    );
    let snap = manager
        .snapshots_for_parent(&f.session)
        .into_iter()
        .find(|s| s.session_id == child_id)
        .expect("snapshot recorded");
    assert_eq!(snap.status, SubagentStatus::Stopped);
}
