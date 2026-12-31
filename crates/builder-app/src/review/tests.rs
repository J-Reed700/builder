use super::*;
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Function, ToolCall},
};
use builder_provider::{Event, Provider};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path, process::Command, sync::Mutex};

#[test]
fn bullets_are_items_and_their_continuation_lines_join_them() {
    let text = "# Review\n\nProse is not an item.\n\n- Check callers\n  of every new fn\n* Timezones\n1. Units\n12) Docs\n-not a bullet\n## Lessons\n\n+ Never switch branches\n";
    assert_eq!(
        checklist::bullets(text),
        [
            "Check callers of every new fn",
            "Timezones",
            "Units",
            "Docs",
            "Never switch branches"
        ]
    );
}

#[test]
fn the_checklist_numbers_built_in_project_and_diff_items_apart() {
    let root = tempfile::tempdir().unwrap();
    let mut notices = Vec::new();
    let items = checklist::items(root.path(), vec!["wired?".into()], &mut notices).unwrap();
    assert_eq!(items.len(), checklist::BUILTIN.len() + 1);
    assert_eq!(items.last().unwrap().id, "D1");
    std::fs::create_dir_all(root.path().join(".buildog")).unwrap();
    let many: String = (0..checklist::MAX_PROJECT_ITEMS + 2)
        .map(|n| format!("- rule {n}\n"))
        .collect();
    std::fs::write(root.path().join(checklist::PROJECT_FILE), many).unwrap();
    let items = checklist::items(root.path(), Vec::new(), &mut notices).unwrap();
    let project: Vec<&Item> = items
        .iter()
        .filter(|item| item.source == Source::Project)
        .collect();
    assert_eq!(project.len(), checklist::MAX_PROJECT_ITEMS);
    assert_eq!(
        (project[0].id.as_str(), project[0].text.as_str()),
        ("P1", "rule 0")
    );
    assert_eq!(notices.len(), 1, "{notices:?}");
    let brief = Brief {
        label: "x".into(),
        items,
    };
    assert_eq!(brief.item(" p2 ").unwrap().text, "rule 1");
}

#[test]
fn a_lesson_lands_at_the_end_of_the_lessons_section() {
    let created = checklist::with_lesson_for_test("", "check the timezone");
    assert!(
        created.contains("## Lessons\n\n- check the timezone\n"),
        "{created}"
    );
    assert_eq!(checklist::bullets(&created), ["check the timezone"]);

    let appended = checklist::with_lesson_for_test("- rule\n", "trace both branches");
    assert_eq!(appended, "- rule\n\n## Lessons\n\n- trace both branches\n");

    let between =
        checklist::with_lesson_for_test("## Lessons\n\n- first\n\n## Later\n\n- other\n", "second");
    assert_eq!(
        between,
        "## Lessons\n\n- first\n- second\n\n## Later\n\n- other\n"
    );

    let root = tempfile::tempdir().unwrap();
    let path = checklist::append_lesson(root.path(), "  grep   before claiming ").unwrap();
    assert_eq!(path, root.path().join(checklist::PROJECT_FILE));
    let path = checklist::append_lesson(root.path(), "units").unwrap();
    let text = std::fs::read_to_string(path).unwrap();
    assert_eq!(checklist::bullets(&text), ["grep before claiming", "units"]);
    assert!(checklist::append_lesson(root.path(), " ").is_err());
    assert!(
        checklist::append_lesson(root.path(), &"x".repeat(checklist::MAX_LESSON_BYTES + 1))
            .is_err()
    );
}

#[test]
fn the_diff_calls_for_wiring_items_for_what_it_adds_outside_tests() {
    let diff = r#"diff --git a/src/table.rs b/src/table.rs
+++ b/src/table.rs
+    row("/review", Conversation, "Review", "/review", false),
+pub fn find_for_help(name: &str) -> Option<&Command> {
+pub(crate) const fn limit() -> usize {
+fn private_helper() {}
+    let token = std::env::var("BUILDOG_REVIEW_TOKEN");
+    #[arg(long = "dry-run")]
+// pub fn commented_out()
 pub fn unchanged() {}
diff --git a/crates/builder-config/src/pipeline.rs b/crates/builder-config/src/pipeline.rs
+++ b/crates/builder-config/src/pipeline.rs
+    pub review_corrections: usize,
diff --git a/remote/web/js/areas/shell.js b/remote/web/js/areas/shell.js
+++ b/remote/web/js/areas/shell.js
+export function renderReview(state) {
diff --git a/tests/review.rs b/tests/review.rs
+++ b/tests/review.rs
+pub fn test_only_helper() {}
"#;
    let items = derive::items(diff);
    let joined = items.join("\n");
    for expected in [
        "New command `/review` (src/table.rs)",
        "New flag `--dry-run`",
        "New setting `review_corrections`",
        "New environment variable `BUILDOG_REVIEW_TOKEN`",
        "New `find_for_help` (src/table.rs)",
        "New `limit`",
        "New `renderReview` (remote/web/js/areas/shell.js)",
    ] {
        assert!(
            joined.contains(expected),
            "missing {expected:?} in\n{joined}"
        );
    }
    for absent in [
        "private_helper",
        "commented_out",
        "unchanged",
        "test_only_helper",
    ] {
        assert!(
            !joined.contains(absent),
            "{absent} should not be an item:\n{joined}"
        );
    }
    assert!(
        items[0].starts_with("New command"),
        "commands come first: {items:?}"
    );
}

#[test]
fn targets_read_as_working_changes_pull_requests_or_revisions() {
    use intake::Target;
    assert_eq!(Target::parse(" ").unwrap(), Target::Working);
    assert_eq!(Target::parse("37").unwrap(), Target::PullRequest(37));
    assert_eq!(Target::parse("#40").unwrap(), Target::PullRequest(40));
    assert_eq!(
        Target::parse("https://github.com/owner/repo/pull/41/files").unwrap(),
        Target::PullRequest(41)
    );
    assert_eq!(
        Target::parse("feature/x").unwrap(),
        Target::Revision("feature/x".into())
    );
    assert!(Target::parse("https://github.com/owner/repo/issues/3").is_err());
    assert!(Target::parse("--upload-pack=evil").is_err());
    assert!(Target::parse("two words").is_err());
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn repository() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    // The review's own `git worktree add` reads the repository's settings:
    // keep Windows from checking files out with CRLF endings.
    git(root, &["config", "core.autocrlf", "false"]);
    std::fs::write(root.join("lib.rs"), "pub fn old() {}\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "base"]);
    git(root, &["switch", "-q", "-c", "feature"]);
    std::fs::write(root.join("lib.rs"), "pub fn old() {}\npub fn added() {}\n").unwrap();
    git(root, &["commit", "-q", "-am", "add"]);
    git(root, &["switch", "-q", "main"]);
    dir
}

#[test]
fn a_branch_is_reviewed_in_its_own_checkout_and_the_users_is_never_touched() {
    let dir = repository();
    let root = dir.path();
    std::fs::write(
        root.join("lib.rs"),
        "pub fn old() {}\n// the user's own work\n",
    )
    .unwrap();
    let head_before = git(root, &["rev-parse", "HEAD"]);
    let status_before = git(root, &["status", "--porcelain"]);

    let gathered = intake::prepare(root, &intake::Target::Revision("feature".into())).unwrap();
    assert!(
        gathered.diff.contains("+pub fn added() {}"),
        "{}",
        gathered.diff
    );
    assert!(!gathered.diff.contains("the user's own work"));
    assert_eq!(gathered.head_spec, "HEAD");
    let worktree = gathered.worktree.as_ref().unwrap();
    let checkout = worktree.workspace_root();
    assert_eq!(
        std::fs::read_to_string(checkout.join("lib.rs")).unwrap(),
        "pub fn old() {}\npub fn added() {}\n"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"]), head_before);
    // While it runs the checkout sits in .buildog/worktrees, which a project
    // using Builder ignores; this repository does not.
    let status = git(root, &["status", "--porcelain"]);
    let status: Vec<&str> = status
        .lines()
        .filter(|line| *line != "?? .buildog/")
        .collect();
    assert_eq!(status, status_before.lines().collect::<Vec<_>>());
    assert_eq!(git(root, &["branch", "--show-current"]).trim(), "main");

    let brief = Brief {
        label: gathered.label.clone(),
        items: Item::numbered(Source::Diff, derive::items(&gathered.diff)),
    };
    assert!(brief.items[0].text.contains("`added`"), "{:?}", brief.items);
    let prompt = brief.prompt(&gathered, 40);
    assert!(prompt.starts_with(HEADER), "{prompt}");
    assert!(prompt.contains("D1. New `added`"));
    assert!(prompt.contains("[Diff cut at 40 bytes"), "{prompt}");

    drop(gathered);
    assert!(
        !checkout.exists(),
        "the review's checkout is removed with it"
    );
    assert_eq!(git(root, &["status", "--porcelain"]), status_before);
}

#[test]
fn a_pull_request_is_measured_from_its_base_as_origin_has_it_now() {
    let origin = tempfile::tempdir().unwrap();
    let url = origin.path().to_str().unwrap();
    git(origin.path(), &["init", "-q", "--bare", "-b", "main"]);
    let author = repository();
    let author = author.path();
    git(author, &["remote", "add", "origin", url]);
    git(
        author,
        &["push", "-q", "origin", "main", "feature:refs/pull/7/head"],
    );
    let reviewer = tempfile::tempdir().unwrap();
    git(
        reviewer.path(),
        &["clone", "-q", "-c", "core.autocrlf=false", url, "."],
    );
    // After the reviewer's last fetch, main moves on and the pull request
    // merges it in: the reviewer's origin/main is now stale.
    std::fs::write(author.join("other.rs"), "pub fn merged() {}\n").unwrap();
    git(author, &["add", "."]);
    git(author, &["commit", "-q", "-m", "merged elsewhere"]);
    git(author, &["switch", "-q", "feature"]);
    git(author, &["merge", "-q", "--no-edit", "main"]);
    git(
        author,
        &["push", "-q", "origin", "main", "feature:refs/pull/7/head"],
    );

    let gathered = intake::prepare(reviewer.path(), &intake::Target::PullRequest(7)).unwrap();
    assert!(
        gathered.diff.contains("pub fn added()"),
        "{}",
        gathered.diff
    );
    assert!(
        !gathered.diff.contains("merged()"),
        "main's own commits are not the pull request's: {}",
        gathered.diff
    );
    assert!(gathered.worktree.is_some());
}

#[test]
fn the_working_changes_are_reviewed_in_place_and_nothing_is_an_error() {
    let dir = repository();
    let root = dir.path();
    let nothing = intake::prepare(root, &intake::Target::Working).unwrap_err();
    assert!(
        format!("{nothing:#}").contains("No uncommitted changes"),
        "{nothing:#}"
    );
    std::fs::write(root.join("lib.rs"), "pub fn old() {}\npub fn edited() {}\n").unwrap();
    std::fs::write(root.join("new.rs"), "fn new() {}\n").unwrap();
    let gathered = intake::prepare(root, &intake::Target::Working).unwrap();
    assert!(gathered.worktree.is_none());
    assert!(gathered.diff.contains("+pub fn edited() {}"));
    assert!(
        gathered.diff.contains("new.rs"),
        "untracked files are named"
    );
    let same = intake::prepare(root, &intake::Target::Revision("main".into())).unwrap_err();
    assert!(
        format!("{same:#}").contains("nothing to review"),
        "{same:#}"
    );
}

/// Replies in order, as structured calls ask for them.
struct Scripted(Mutex<Vec<String>>);

impl Scripted {
    fn new(replies: &[&str]) -> Self {
        Self(Mutex::new(
            replies.iter().rev().map(|r| (*r).to_owned()).collect(),
        ))
    }
    fn left(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

impl Provider for Scripted {
    async fn complete(
        &self,
        _: &[Message],
        _: &[Value],
        _: &mut dyn FnMut(Event),
    ) -> anyhow::Result<Message> {
        let reply = self.0.lock().unwrap().pop().expect("a scripted reply");
        Ok(Message::text(Role::Assistant, reply))
    }
}

fn called(id: &str, name: &str, arguments: Value) -> Message {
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

/// A review that searched once (`s1`, which found nothing and exited 1)
/// and read once (`r1`), with `reports` earlier reports sent back.
fn journal(reports: usize) -> (Vec<Message>, HashMap<String, ToolOutcome>) {
    let mut history = vec![
        Message::text(Role::User, "earlier work"),
        called("before", "read_file", json!({"path":"old.rs"})),
        Message::tool("before", "old".into()),
        Message::text(Role::User, format!("{HEADER} pull request #37")),
        called("s1", "shell", json!({"command":"rg -n ALIASES src"})),
        Message::tool("s1", "exit 1".into()),
        called("r1", "read_file", json!({"path":"src/picker.rs"})),
        Message::tool("r1", "let shown = record.updated_at; // RFC3339 UTC".into()),
    ];
    let mut outcomes = HashMap::from([
        ("before".to_owned(), ToolOutcome::Succeeded),
        ("s1".to_owned(), ToolOutcome::Failed),
        ("r1".to_owned(), ToolOutcome::Succeeded),
    ]);
    for n in 0..reports {
        let id = format!("report{n}");
        history.push(called(&id, report::TOOL, json!({})));
        history.push(Message::tool(&id, "sent back".into()));
        outcomes.insert(id, ToolOutcome::Failed);
    }
    (history, outcomes)
}

fn brief() -> Brief {
    Brief {
        label: "pull request #37".into(),
        items: Item::numbered(Source::Builtin, ["claims".to_owned(), "values".to_owned()]),
    }
}

fn room(settings: &builder_config::PipelineSettings) -> report::Room<'_> {
    report::Room {
        context_tokens: 32_000,
        settings,
    }
}

fn utc_finding() -> Value {
    json!({"title":"Picker shows UTC","severity":"major","claim":"The picker prints updated_at as stored, in UTC","location":"src/picker.rs:1","evidence_call_ids":["r1"]})
}

#[test]
fn evidence_is_what_the_review_itself_called_and_the_packet_lists_it() {
    let (history, outcomes) = journal(1);
    let calls = report::evidence(&history, &outcomes);
    let ids: Vec<&str> = calls.iter().map(|call| call.id.as_str()).collect();
    assert_eq!(
        ids,
        ["s1", "r1", "report0"],
        "calls before the review are not its evidence"
    );
    assert_eq!(report::standing(&history, &outcomes), (1, false));
    let packet = report::packet(&brief(), &history, &outcomes)
        .content
        .unwrap();
    assert!(packet.contains("s1 · shell"), "{packet}");
    assert!(
        packet.contains("(failed)"),
        "a search that found nothing is citable"
    );
    assert!(packet.contains("r1 · read_file"));
    assert!(
        packet.contains("Checklist:\nB1. claims\nB2. values"),
        "{packet}"
    );
    assert!(!packet.contains("report0 ·"), "reports are not evidence");
    assert!(!packet.contains("before ·"));
    assert!(
        packet.contains("B1, B2") && packet.contains("1 of 2"),
        "{packet}"
    );
}

#[tokio::test]
async fn a_report_with_unknown_evidence_or_unsettled_items_is_sent_back_naming_each() {
    let (history, outcomes) = journal(0);
    let settings = builder_config::PipelineSettings::default();
    let provider = Scripted::new(&[]);
    let error = report::submit(
        &provider,
        room(&settings),
        &brief(),
        &history,
        &outcomes,
        report::Report { summary: "", items: &[
            json!({"id":"B1","status":"checked"}),
            json!({"id":"B9","status":"checked","evidence_call_ids":["r1"]}),
        ], findings: &[
            json!({"title":"Double call","severity":"major","claim":"run() is called twice","evidence_call_ids":["before","invented"]}),
            json!({"title":"x"}),
        ] },
    )
    .await
    .unwrap_err()
    .to_string();
    for expected in [
        "summary: required",
        "items[0].evidence_call_ids: checked needs",
        "items[1].id: no checklist item \"B9\"",
        "items: no status for B2",
        "findings[0].evidence_call_ids: not calls this review made: before, invented",
        "findings[1]: unreadable",
        "2 more times",
    ] {
        assert!(
            error.contains(expected),
            "missing {expected:?} in:\n{error}"
        );
    }
    assert_eq!(
        provider.left(),
        0,
        "no second check runs on a malformed report"
    );
}

#[tokio::test]
async fn a_finding_its_evidence_does_not_show_is_sent_back_then_marked_unconfirmed() {
    let settings = builder_config::PipelineSettings::default();
    let items = [
        json!({"id":"B1","status":"checked","evidence_call_ids":["s1","r1"]}),
        json!({"id":"B2","status":"not_checked","note":"no display code changed"}),
    ];
    let unsupported =
        r#"{"supported": false, "reason": "the read shows a comment, not the display"}"#;

    let (history, outcomes) = journal(0);
    let provider = Scripted::new(&[unsupported]);
    let error = report::submit(
        &provider,
        room(&settings),
        &brief(),
        &history,
        &outcomes,
        report::Report {
            summary: "Needs work.",
            items: &items,
            findings: &[utc_finding()],
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error
            .contains("findings[0]: the cited output does not show this (the read shows a comment"),
        "{error}"
    );

    let (history, outcomes) = journal(report::CORRECTIONS);
    let provider = Scripted::new(&[unsupported]);
    let accepted = report::submit(
        &provider,
        room(&settings),
        &brief(),
        &history,
        &outcomes,
        report::Report {
            summary: "Needs work.",
            items: &items,
            findings: &[utc_finding()],
        },
    )
    .await
    .unwrap();
    assert!(
        accepted.starts_with("Review accepted: pull request #37"),
        "{accepted}"
    );
    assert!(accepted.contains("UNCONFIRMED"), "{accepted}");
    assert!(
        accepted.contains("- B2 NOT CHECKED: values — no display code changed"),
        "{accepted}"
    );
}

#[tokio::test]
async fn a_settled_report_whose_findings_check_out_is_accepted() {
    let settings = builder_config::PipelineSettings::default();
    let (history, outcomes) = journal(0);
    let provider = Scripted::new(&[
        r#"{"supported": true, "reason": "updated_at is shown as stored, RFC3339 UTC"}"#,
    ]);
    let accepted = report::submit(
        &provider,
        room(&settings),
        &brief(),
        &history,
        &outcomes,
        report::Report {
            summary: "One real problem.",
            // As local models send them: nulls, an extra key, an id twice.
            items: &[
                json!({"id":"b1","status":"checked","evidence_call_ids":["r1"," r1"],"note":null}),
                json!({"id":"B2","status":"not_applicable","note":"nothing displayed","evidence_call_ids":null}),
            ],
            findings: &[json!({"title":"Picker shows UTC","severity":"major","claim":"The picker prints updated_at as stored, in UTC","location":"src/picker.rs:1","evidence_call_ids":["r1","r1"],"suggestion":"format in local time"})],
        },
    )
    .await
    .unwrap();
    assert!(
        accepted.contains("1. [Major] Picker shows UTC (src/picker.rs:1)"),
        "{accepted}"
    );
    assert!(
        accepted.contains("Second check confirmed: updated_at is shown as stored"),
        "{accepted}"
    );
    assert!(accepted.contains("- B1 checked: claims [r1]"), "{accepted}");
    assert!(!accepted.contains("problems left"));
    assert_eq!(provider.left(), 0);
}

#[test]
fn entering_a_review_moves_the_tools_to_its_checkout_and_leaving_puts_them_back() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let workspace = builder_tools::Workspace::unenforced(home.path()).unwrap();
    let original = workspace.root().to_path_buf();
    let mut agent = Agent::new(
        Scripted::new(&[]),
        builder_config::Profile::default(),
        workspace,
        "session".into(),
        crate::agent::ApprovalMode::Trust,
        None,
    );
    let saved = enter(&mut agent, brief(), Some(checkout.path())).unwrap();
    assert!(agent.review.is_some());
    assert_eq!(
        agent.workspace.root(),
        dunce::canonicalize(checkout.path()).unwrap()
    );
    leave(&mut agent, saved);
    assert!(agent.review.is_none());
    assert_eq!(agent.workspace.root(), original);

    let saved = enter(&mut agent, brief(), None).unwrap();
    assert_eq!(
        agent.workspace.root(),
        original,
        "working changes are reviewed in place"
    );
    leave(&mut agent, saved);
}

#[test]
fn review_guard_restores_workspace_and_memory_on_drop_and_unwind() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let workspace = builder_tools::Workspace::unenforced(home.path()).unwrap();
    let original = workspace.root().to_path_buf();
    let mut agent = Agent::new(
        Scripted::new(&[]),
        builder_config::Profile::default(),
        workspace,
        "session".into(),
        crate::agent::ApprovalMode::Trust,
        None,
    );
    agent.memory = Some(crate::memory::MemoryRuntime::lexical());

    // Normal scope drop restores everything.
    {
        let guard = ReviewGuard::enter(&mut agent, brief(), Some(checkout.path())).unwrap();
        assert!(guard.review.is_some());
        assert!(guard.memory.is_none());
        assert_eq!(
            guard.workspace.root(),
            dunce::canonicalize(checkout.path()).unwrap()
        );
    }
    assert!(agent.review.is_none());
    assert!(agent.memory.is_some());
    assert_eq!(agent.workspace.root(), original);

    // Panic unwind also restores workspace and memory cleanly.
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = ReviewGuard::enter(&mut agent, brief(), Some(checkout.path())).unwrap();
        panic!("simulated review abort");
    }));
    assert!(caught.is_err());
    assert!(agent.review.is_none());
    assert!(agent.memory.is_some());
    assert_eq!(agent.workspace.root(), original);
}
