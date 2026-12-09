//! Integration tests for git worktree write-subagents, optional model override,
//! approval/plan-mode gating, and concurrent workspace isolation.

use builder::agent::{
    Agent, AgentEvent, ApprovalMode, RunOptions, SYSTEM,
    worktree::{IsolatedWorktree, WorktreeManager},
};
use builder_core::{
    config::{Profile, SessionRuntimeConfig},
    protocol::{Function, Message, Role, ToolCall},
    store::{Store, ToolOutcome},
};
use builder_provider::{Event, Provider};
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
}

impl Provider for WorktreeRouter {
    async fn switch_model(&self, model: &str) -> anyhow::Result<bool> {
        self.switches.lock().unwrap().push(model.to_owned());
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
                Workspace::new(root.path()).unwrap().root(),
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
        Agent {
            calibration: Default::default(),
            extensions: None,
            provider: router,
            memory: None,
            profile,
            workspace: Workspace::new(self.root.path()).unwrap(),
            session: self.session.clone(),
            approval,
            max_rounds: Some(6),
        }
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
    assert!(result.contains("ERROR:"), "{result}");
    assert!(result.contains("parent drifted"), "{result}");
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

    let mut agent = f.agent(ApprovalMode::Trust, Profile::default(), router);
    agent
        .run_with_options(
            &mut f.store,
            &mut |_| {},
            &mut |_| true,
            RunOptions {
                plan_mode: true,
                router: None,
            },
        )
        .await
        .unwrap();

    let outcomes = f.store.tool_outcomes(&f.session).unwrap();
    assert_eq!(outcomes["plan-ro"], ToolOutcome::Succeeded);
    assert_eq!(outcomes["plan-wt"], ToolOutcome::Failed);

    let wt_result = f.store.tool_result(&f.session, "plan-wt").unwrap().unwrap();
    assert!(
        wt_result.starts_with(builder::agent::PLAN_MODE_REFUSAL_PREFIX),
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

#[test]
fn apply_to_parent_refuses_sensitive_paths_atomically() {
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

        let err = wt.apply_to_parent().unwrap_err().to_string();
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
#[test]
fn apply_to_parent_refuses_parent_symlink_directory_and_target() {
    use std::os::unix::fs::symlink;

    let repo = tempfile::tempdir().unwrap();
    init_git_repo(repo.path());
    let outside = tempfile::tempdir().unwrap();

    // Parent repository has a symlinked directory pointing outside the repo.
    symlink(outside.path(), repo.path().join("linked_dir")).unwrap();

    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::create_dir_all(wt.path().join("linked_dir")).unwrap();
    fs::write(wt.path().join("linked_dir/pwned.txt"), "escaped!\n").unwrap();

    let err = wt.apply_to_parent().unwrap_err().to_string();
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
    use builder::agent::undo::UndoManager;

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
