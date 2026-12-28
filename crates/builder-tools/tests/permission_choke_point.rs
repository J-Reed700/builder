//! `[permissions]` deny and ask hold at the one place every shell execution
//! passes, so a caller that never consults the rules (`research` verify and
//! candidate_test, a worktree child, `shell_bg`) cannot run a command they
//! refuse. Each test runs `touch <marker>`: harmless, and its effect is visible.

use builder_config::{Gate, PermissionsConfig};
use builder_core::domain::{memory::digest, research::Patch};
use builder_tools::{
    Action, Workspace, WorkspacePolicy, code::research, security::permission_rules::UserApproval,
};

/// The one place a test builds a workspace that enforces `rules`.
fn workspace(dir: &std::path::Path, rules: PermissionsConfig) -> Workspace {
    Workspace::open(
        dir,
        &Gate::unread(dir).unwrap(),
        &dir.join(".config-home"),
        WorkspacePolicy {
            permissions: rules,
            ..WorkspacePolicy::unenforced()
        },
    )
    .unwrap()
}

fn yes() -> UserApproval {
    UserApproval::from_answer(true).unwrap()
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

fn shell(command: &str) -> Action {
    Action::Shell {
        command: command.into(),
        timeout_secs: Some(10),
    }
}

/// A patch the candidate test can apply to `file.txt`.
fn patch(dir: &std::path::Path) -> Vec<Patch> {
    std::fs::write(dir.join("file.txt"), "before\n").unwrap();
    vec![Patch {
        path: "file.txt".into(),
        source_hash: digest(b"before\n"),
        old: "before".into(),
        new: "after".into(),
    }]
}

#[tokio::test]
async fn research_verify_cannot_run_a_denied_command() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    let workspace = workspace(dir.path(), deny("touch"));
    let error = research::check(&workspace, &format!("touch {}", marker.display()), Some(10))
        .await
        .unwrap_err();
    assert!(error.to_string().starts_with("DENIED:"), "{error}");
    assert!(!marker.exists(), "the denied command ran");
}

#[tokio::test]
async fn research_verify_cannot_run_a_command_that_needs_asking() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    let workspace = workspace(dir.path(), ask("touch"));
    let error = research::check(&workspace, &format!("touch {}", marker.display()), Some(10))
        .await
        .unwrap_err();
    assert!(error.to_string().starts_with("NEEDS APPROVAL:"), "{error}");
    assert!(
        error
            .to_string()
            .contains("ask_shell_prefixes entry `touch`"),
        "{error}"
    );
    assert!(!marker.exists(), "an unanswered ask ran");
}

#[tokio::test]
async fn research_candidate_test_cannot_run_a_denied_or_asked_command() {
    for rules in [deny("touch"), ask("touch")] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let patches = patch(dir.path());
        let workspace = workspace(dir.path(), rules);
        let command = format!("touch {}", marker.display());
        let error = research::candidate(&workspace, &patches, &command, Some(10))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with("DENIED:") || message.starts_with("NEEDS APPROVAL:"),
            "{message}"
        );
        assert!(!marker.exists(), "the copy's command ran");
    }
    // Control: the same candidate runs when no rule names it.
    let dir = tempfile::tempdir().unwrap();
    let patches = patch(dir.path());
    let workspace = workspace(dir.path(), deny("rm"));
    research::candidate(&workspace, &patches, "true", Some(10))
        .await
        .unwrap();
}

#[tokio::test]
async fn research_still_runs_a_command_no_rule_names() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = workspace(dir.path(), deny("rm"));
    let output = research::check(&workspace, "echo fine", Some(10))
        .await
        .unwrap();
    assert!(
        research::passed(&output) || output.contains("fine"),
        "{output}"
    );
}

#[tokio::test]
async fn a_worktree_child_cannot_run_what_its_parent_refuses() {
    let parent_dir = tempfile::tempdir().unwrap();
    let child_dir = tempfile::tempdir().unwrap();
    let marker = child_dir.path().join("marker");
    for rules in [deny("touch"), ask("touch")] {
        let parent = workspace(parent_dir.path(), rules);
        let child = parent.child_at(child_dir.path()).unwrap();
        let command = format!("touch {}", marker.display());
        assert!(child.execute(&shell(&command)).await.is_err());
        assert!(
            child
                .execute_recorded(&shell(&command), None)
                .await
                .result
                .is_err()
        );
        assert!(!marker.exists());
    }
}

#[tokio::test]
async fn shell_bg_is_refused_like_shell() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    let command = format!("touch {}", marker.display());
    for rules in [deny("touch"), ask("touch")] {
        let workspace = workspace(dir.path(), rules);
        let action = Action::ShellBg {
            command: command.clone(),
        };
        assert!(workspace.execute(&action).await.is_err());
        assert!(
            workspace
                .execute_recorded(&action, None)
                .await
                .result
                .is_err()
        );
    }
    // `deny_tools = ["shell"]` names the tool, not a program.
    let workspace = workspace(
        dir.path(),
        PermissionsConfig {
            deny_tools: vec!["shell_bg".into(), "shell".into()],
            ..Default::default()
        },
    );
    assert!(
        workspace
            .execute(&Action::ShellBg {
                command: command.clone()
            })
            .await
            .is_err()
    );
    assert!(workspace.execute(&shell(&command)).await.is_err());
    assert!(!marker.exists(), "a refused background command ran");
}

#[tokio::test]
async fn an_answered_ask_runs_but_a_deny_never_does() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    let command = format!("touch {}", marker.display());

    let asked = workspace(dir.path(), ask("touch"));
    asked
        .execute_recorded(&shell(&command), Some(yes()))
        .await
        .result
        .unwrap();
    assert!(marker.exists(), "an approved ask did not run");
    std::fs::remove_file(&marker).unwrap();

    let denied = workspace(dir.path(), deny("touch"));
    assert!(
        denied
            .execute_recorded(&shell(&command), Some(yes()))
            .await
            .result
            .is_err()
    );
    assert!(!marker.exists(), "approval lifted a deny");
}

/// `research` `candidate_apply` edits files through the workspace, so the tool
/// rules for the edit tools hold there too.
#[tokio::test]
async fn research_candidate_apply_answers_to_the_edit_tool_rules() {
    for rules in [
        PermissionsConfig {
            deny_tools: vec!["edit_file".into()],
            ..Default::default()
        },
        PermissionsConfig {
            ask_tools: vec!["edit_file".into()],
            ..Default::default()
        },
    ] {
        let dir = tempfile::tempdir().unwrap();
        let patches = patch(dir.path());
        let workspace = workspace(dir.path(), rules);
        let error = research::apply_patches(&workspace, &patches)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with("DENIED:") || message.starts_with("NEEDS APPROVAL:"),
            "{message}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("file.txt")).unwrap(),
            "before\n",
            "a refused edit changed the file"
        );
    }
    // Control: no rule, and the same patch applies.
    let dir = tempfile::tempdir().unwrap();
    let patches = patch(dir.path());
    let workspace = workspace(dir.path(), deny("rm"));
    research::apply_patches(&workspace, &patches).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("file.txt")).unwrap(),
        "after\n"
    );
}

#[tokio::test]
async fn an_ask_about_a_read_is_not_put_to_anyone_but_a_deny_refuses_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
    let read = Action::ReadFile {
        path: "a.txt".into(),
        start_line: None,
        end_line: None,
        hashline: false,
    };
    let asking = workspace(
        dir.path(),
        PermissionsConfig {
            ask_tools: vec!["read_file".into()],
            ..Default::default()
        },
    );
    asking.execute(&read).await.unwrap();
    let denying = workspace(
        dir.path(),
        PermissionsConfig {
            deny_tools: vec!["read_file".into()],
            ..Default::default()
        },
    );
    assert!(denying.execute(&read).await.is_err());
}

/// The agent runs inspections beside each other through `inspect`, which is
/// an entry to the workspace like `execute`: it judges the rules too.
#[test]
fn a_deny_refuses_an_inspection_made_directly() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
    let denying = workspace(
        dir.path(),
        PermissionsConfig {
            deny_tools: vec!["read_file".into(), "list_files".into(), "search".into()],
            ..Default::default()
        },
    );
    for action in [
        Action::ReadFile {
            path: "a.txt".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        },
        Action::ListFiles { glob: None },
        Action::Search {
            query: "x".into(),
            glob: None,
            regex: false,
            case_insensitive: false,
            context_lines: 0,
        },
    ] {
        let error = denying.inspect(&action).unwrap_err();
        assert!(format!("{error:#}").starts_with("DENIED"), "{error:#}");
    }
    let allowing = workspace(dir.path(), PermissionsConfig::default());
    allowing
        .inspect(&Action::ReadFile {
            path: "a.txt".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .unwrap();
}

/// An entry for `shell` covers `shell_bg` where it runs.
#[tokio::test]
async fn an_entry_for_shell_covers_shell_bg_at_the_choke_point() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    let action = Action::ShellBg {
        command: format!("touch {}", marker.display()),
    };
    for rules in [
        PermissionsConfig {
            deny_tools: vec!["shell".into()],
            ..Default::default()
        },
        PermissionsConfig {
            ask_tools: vec!["shell".into()],
            ..Default::default()
        },
    ] {
        let workspace = workspace(dir.path(), rules);
        assert!(
            workspace
                .execute_recorded(&action, None)
                .await
                .result
                .is_err()
        );
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!marker.exists(), "a covered background command ran");
}

/// A `Read(...)` deny covers the tools that would show the file without opening
/// it by name, and a path that goes through a link and back out.
#[tokio::test]
async fn a_path_that_may_not_be_read_is_not_searched_listed_or_reached_through_a_link() {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in [
        ("private/deep/note.txt", "marker"),
        ("private/plan.txt", "marker"),
        ("plan.txt", "marker"),
    ] {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let workspace = workspace(
        dir.path(),
        PermissionsConfig {
            deny_tools: vec!["Read(private/**)".into()],
            ..Default::default()
        },
    );
    let run = async |tool: &str, arguments: serde_json::Value| {
        let action = serde_json::json!({"name": tool, "arguments": arguments});
        workspace
            .execute(&serde_json::from_value::<Action>(action).unwrap())
            .await
    };
    let found = run("search", serde_json::json!({"query": "marker"}))
        .await
        .unwrap();
    assert!(found.contains("plan.txt:1: marker"), "{found}");
    assert!(!found.contains("private"), "{found}");
    let listed = run("list_files", serde_json::json!({})).await.unwrap();
    assert_eq!(listed, "plan.txt");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.path().join("private/deep"), dir.path().join("link"))
            .unwrap();
        // The system opens this as private/plan.txt, not as plan.txt.
        let read = run("read_file", serde_json::json!({"path": "link/../plan.txt"})).await;
        assert!(format!("{:#}", read.unwrap_err()).contains("Read(private/**)"));
    }
}
