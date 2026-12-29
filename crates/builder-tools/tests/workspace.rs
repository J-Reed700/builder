use builder_tools::{Action, Workspace};

#[tokio::test]
async fn numbered_reads_preserve_indentation_for_exact_edits() {
    let dir = tempfile::tempdir().unwrap();
    let original = "  const flags = a | b;\n\treturn flags;\n";
    std::fs::write(dir.path().join("test.ts"), original).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let output = workspace
        .execute(&Action::ReadFile {
            path: "test.ts".into(),
            start_line: Some(1),
            end_line: Some(2),
            hashline: false,
        })
        .await
        .unwrap();
    let source = output
        .lines()
        .filter_map(|line| {
            let (number, source) = line.split_once('|')?;
            number.trim().parse::<usize>().ok().map(|_| source)
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(source, original.trim_end_matches('\n'));
    workspace
        .execute(&Action::EditFile {
            path: "test.ts".into(),
            old: source.clone(),
            new: source.replace("a | b", "a | c"),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        })
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("test.ts")).unwrap(),
        original.replace("a | b", "a | c")
    );
}

#[tokio::test]
async fn exact_edits_make_backups_and_reject_ambiguous_matches() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("test.rs"), "hello hello").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let action = Action::EditFile {
        path: "test.rs".into(),
        old: "hello".into(),
        new: "world".into(),
        replace_all: None,
        start_anchor: None,
        end_anchor: None,
    };
    assert!(workspace.execute(&action).await.is_err());
    workspace
        .execute(&Action::ReadFile {
            path: "test.rs".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .await
        .unwrap();
    let action = Action::EditFile {
        path: "test.rs".into(),
        old: "hello hello".into(),
        new: "world".into(),
        replace_all: None,
        start_anchor: None,
        end_anchor: None,
    };
    workspace.execute(&action).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("test.rs")).unwrap(),
        "world"
    );
    let backup = std::fs::read_dir(dir.path().join(".builder/backups"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(std::fs::read_to_string(backup).unwrap(), "hello hello");
}

#[tokio::test]
async fn stale_observations_reject_writes_and_edits_but_allow_fresh_reads_and_new_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.rs");
    std::fs::write(&path, "original").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let read = || Action::ReadFile {
        path: "source.rs".into(),
        start_line: None,
        end_line: None,
        hashline: false,
    };

    let error = workspace
        .execute(&Action::WriteFile {
            path: "source.rs".into(),
            content: "unobserved overwrite".into(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("has not been read"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");

    workspace.execute(&read()).await.unwrap();
    std::fs::write(&path, "newer user edit").unwrap();
    let error = workspace
        .execute(&Action::WriteFile {
            path: "source.rs".into(),
            content: "replacement".into(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changed since it was read"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "newer user edit");

    workspace.execute(&read()).await.unwrap();
    std::fs::write(&path, "another newer edit").unwrap();
    let error = workspace
        .execute(&Action::EditFile {
            path: "source.rs".into(),
            old: "another newer edit".into(),
            new: "bad overwrite".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changed since it was read"));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "another newer edit"
    );

    workspace
        .execute(&Action::WriteFile {
            path: "new.rs".into(),
            content: "created".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("new.rs")).unwrap(),
        "created"
    );
}

#[tokio::test]
async fn independent_workspaces_serialize_writes_and_reject_a_stale_observation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.rs");
    std::fs::write(&path, "baseline").unwrap();
    let first = Workspace::unenforced(dir.path()).unwrap();
    let second = Workspace::unenforced(dir.path()).unwrap();
    for workspace in [&first, &second] {
        workspace
            .execute(&Action::ReadFile {
                path: "source.rs".into(),
                start_line: None,
                end_line: None,
                hashline: false,
            })
            .await
            .unwrap();
    }
    first
        .execute(&Action::WriteFile {
            path: "source.rs".into(),
            content: "first update".into(),
        })
        .await
        .unwrap();
    let error = second
        .execute(&Action::WriteFile {
            path: "source.rs".into(),
            content: "stale update".into(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changed since it was read"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "first update");
}

#[cfg(unix)]
#[tokio::test]
async fn metadata_lock_symlink_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".builder")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("lock"),
        dir.path().join(".builder/write.lock"),
    )
    .unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let error = workspace
        .execute(&Action::WriteFile {
            path: "new.rs".into(),
            content: "created".into(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Write lock cannot be a symlink"));
    assert!(!outside.path().join("lock").exists());
}

#[test]
fn traversal_and_metadata_access_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    assert!(workspace.resolve("../outside.txt").is_err());
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    assert!(workspace.resolve(".git/config").is_err());
}

#[cfg(unix)]
#[test]
fn symlinks_cannot_escape_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    assert!(workspace.resolve("link/file.txt").is_err());
}

#[tokio::test]
async fn search_respects_ignore_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(dir.path().join("ignored.txt"), "needle").unwrap();
    std::fs::write(dir.path().join("visible.txt"), "needle").unwrap();
    let out = Workspace::unenforced(dir.path())
        .unwrap()
        .execute(&Action::Search {
            query: "needle".into(),
            glob: None,
            regex: false,
            case_insensitive: false,
            context_lines: 0,
        })
        .await
        .unwrap();
    assert!(out.contains("visible.txt"));
    assert!(!out.contains("ignored.txt"));
}

/// Models name a folder, or a path from the root of the disk, where a pattern
/// is asked for. Matching nothing read as proof the text was not there.
#[tokio::test]
async fn a_folder_or_an_absolute_path_selects_the_files_it_names() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src/[id]")).unwrap();
    for file in ["top.txt", "src/a.txt", "src/[id]/b.txt"] {
        std::fs::write(dir.path().join(file), "needle").unwrap();
    }
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let absolute = |path: &str| workspace.root().join(path).to_str().unwrap().to_owned();
    for (glob, expected) in [
        ("src".to_owned(), vec!["a.txt", "b.txt"]),
        ("./src/".to_owned(), vec!["a.txt", "b.txt"]),
        ("src/[id]".to_owned(), vec!["b.txt"]),
        ("src/[id]/b.txt".to_owned(), vec!["b.txt"]),
        ("./src/a.txt".to_owned(), vec!["a.txt"]),
        (absolute("src"), vec!["a.txt", "b.txt"]),
        (absolute("src/a.txt"), vec!["a.txt"]),
        (absolute(""), vec!["a.txt", "b.txt", "top.txt"]),
        (".".to_owned(), vec!["a.txt", "b.txt", "top.txt"]),
        ("./".to_owned(), vec!["a.txt", "b.txt", "top.txt"]),
        ("src/*.txt".to_owned(), vec!["a.txt", "b.txt"]),
        ("/".to_owned(), vec![]),
        ("../outside".to_owned(), vec![]),
    ] {
        let search = Action::Search {
            query: "needle".into(),
            glob: Some(glob.clone()),
            regex: false,
            case_insensitive: false,
            context_lines: 0,
        };
        let list = Action::ListFiles {
            glob: Some(glob.clone()),
        };
        for action in [search, list] {
            let out = workspace.execute(&action).await.unwrap();
            for file in ["a.txt", "b.txt", "top.txt"] {
                assert_eq!(
                    out.contains(file),
                    expected.contains(&file),
                    "{glob}: {file} in {out}"
                );
            }
        }
    }
}

#[tokio::test]
async fn large_files_open_with_an_outline_and_ranges_guide_continuation() {
    let dir = tempfile::tempdir().unwrap();
    let content = (1..=1400)
        .map(|n| format!("source line {n}\n"))
        .collect::<String>();
    std::fs::write(dir.path().join("large.ts"), content).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    // A rangeless read of a large file returns its opening lines and the way
    // forward, never the whole file and never an empty retry round.
    let output = workspace
        .execute(&Action::ReadFile {
            path: "large.ts".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .await
        .unwrap();
    assert!(output.contains("1400 total lines"));
    assert!(output.contains("  200|source line 200"));
    assert!(!output.contains("source line 201"));
    assert!(output.contains("large file"));
    assert!(output.contains("lines 201–1400 remain; continue with start_line=201"));
    // Declarations are listed with their lines so the next read is targeted.
    std::fs::write(
        dir.path().join("panel.tsx"),
        format!(
            "export function ChatPanel() {{\n  const handleSubmit = async (event) => {{}};\n  const onKey = useCallback(() => {{}}, []);\n  const total = a == b;\n{}}}\n",
            "  // filler\n".repeat(400)
        ),
    )
    .unwrap();
    let output = workspace
        .execute(&Action::ReadFile {
            path: "panel.tsx".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .await
        .unwrap();
    assert_eq!(
        output
            .lines()
            .nth(1)
            .map(|line| line.starts_with("Source-SHA256: ")),
        Some(true)
    );
    for row in [" L1 ChatPanel", " L2 handleSubmit", " L3 onKey"] {
        assert!(output.lines().any(|line| line == row), "{output}");
    }
    assert!(!output.contains("L4 total"), "{output}");
    // A lone start_line reads a forward chunk with an explicit continuation.
    let output = workspace
        .execute(&Action::ReadFile {
            path: "large.ts".into(),
            start_line: Some(480),
            end_line: None,
            hashline: false,
        })
        .await
        .unwrap();
    assert!(output.contains("  480|source line 480"));
    assert!(output.contains("  979|source line 979"));
    assert!(!output.contains("source line 980"));
    assert!(output.contains("lines 980–1400 remain; continue with start_line=980"));
    // A lone end_line reads the chunk ending there.
    let output = workspace
        .execute(&Action::ReadFile {
            path: "large.ts".into(),
            start_line: None,
            end_line: Some(20),
            hashline: false,
        })
        .await
        .unwrap();
    assert!(output.contains("    1|source line 1"));
    assert!(output.contains("   20|source line 20"));
    assert!(!output.contains("source line 21"));
    // An over-long range returns a bounded first chunk with an explicit note
    // instead of failing without any source.
    let output = workspace
        .execute(&Action::ReadFile {
            path: "large.ts".into(),
            start_line: Some(1),
            end_line: Some(900),
            hashline: false,
        })
        .await
        .unwrap();
    assert!(output.contains("  500|source line 500"));
    assert!(!output.contains("  501|source line 501"));
    assert!(output.contains("requested range exceeds 500 lines; showing 1–500"));
    // Out-of-range ends clamp to the file, and a start past the end returns
    // orientation instead of an empty body.
    let output = workspace
        .execute(&Action::ReadFile {
            path: "large.ts".into(),
            start_line: Some(1390),
            end_line: Some(2000),
            hashline: false,
        })
        .await
        .unwrap();
    assert!(output.contains(" 1400|source line 1400"));
    assert!(!output.contains("remain"));
    let output = workspace
        .execute(&Action::ReadFile {
            path: "large.ts".into(),
            start_line: Some(2000),
            end_line: None,
            hashline: false,
        })
        .await
        .unwrap();
    assert!(output.contains("beyond the last line 1400"));
    assert!(!output.contains("source line"));
    // An exact range is returned verbatim with its surroundings summarized.
    let output = workspace
        .execute(&Action::ReadFile {
            path: "large.ts".into(),
            start_line: Some(480),
            end_line: Some(510),
            hashline: false,
        })
        .await
        .unwrap();
    assert!(output.contains("1400 total lines"));
    assert!(output.contains("  480|source line 480"));
    assert!(output.contains("  510|source line 510"));
    assert!(!output.contains("source line 511"));
    assert!(output.contains("lines 1–479 precede this range"));
    assert!(output.contains("lines 511–1400 remain; continue with start_line=511"));
}

#[tokio::test]
async fn long_unicode_lines_are_rejected_and_search_remains_bounded() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("long.ts"), "🦀".repeat(4000)).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let output = workspace
        .execute(&Action::ReadFile {
            path: "long.ts".into(),
            start_line: Some(1),
            end_line: Some(1),
            hashline: false,
        })
        .await
        .unwrap();
    assert!(output.len() <= 12288, "{}", output.len());
    assert!(output.contains("    1|🦀"));
    assert!(output.contains("line 1 exceeds the 12288-byte output budget and was cut"));
    // A range that overflows the byte budget partway returns what fits and
    // the exact line to continue from.
    std::fs::write(
        dir.path().join("wide.ts"),
        (1..=100)
            .map(|n| format!("{n}: {}\n", "x".repeat(300)))
            .collect::<String>(),
    )
    .unwrap();
    let output = workspace
        .execute(&Action::ReadFile {
            path: "wide.ts".into(),
            start_line: Some(1),
            end_line: Some(100),
            hashline: false,
        })
        .await
        .unwrap();
    assert!(output.len() <= 12288, "{}", output.len());
    let shown = output
        .lines()
        .filter_map(|line| line.trim_start().split_once('|'))
        .filter_map(|(number, _)| number.parse::<usize>().ok())
        .max()
        .unwrap();
    assert!((30..100).contains(&shown), "{output}");
    assert!(output.contains(&format!("showing 1–{shown}")), "{output}");
    assert!(
        output.contains(&format!("continue with start_line={}", shown + 1)),
        "{output}"
    );
    std::fs::write(
        dir.path().join("matches.ts"),
        format!("needle {}\n", "🦀".repeat(300)).repeat(100),
    )
    .unwrap();
    let output = workspace
        .execute(&Action::Search {
            query: "needle".into(),
            glob: Some("matches.ts".into()),
            regex: false,
            case_insensitive: false,
            context_lines: 0,
        })
        .await
        .unwrap();
    assert!(output.len() <= 8192);
    assert!(output.contains("truncated"));
}

#[tokio::test]
async fn small_whole_file_reads_and_fresh_targeted_reads_still_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("small.rs");
    std::fs::write(&path, "first\nsecond\n").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let action = Action::ReadFile {
        path: "small.rs".into(),
        start_line: None,
        end_line: None,
        hashline: false,
    };
    let output = workspace.execute(&action).await.unwrap();
    assert!(output.contains("2 total lines"));
    assert!(output.contains("    2|second"));
    std::fs::write(path, "changed\n").unwrap();
    let output = workspace.execute(&action).await.unwrap();
    assert!(output.contains("changed"));
    assert!(!output.contains("second"));
}

#[cfg(unix)]
#[tokio::test]
async fn shell_output_is_bounded_and_timeout_is_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let output = workspace
        .execute(&Action::Shell {
            command: "yes hello | head -c 100000".into(),
            timeout_secs: Some(5),
        })
        .await
        .unwrap();
    assert!(output.len() < 33_000);
    assert!(output.contains("truncated"));
    let error = workspace
        .execute(&Action::Shell {
            command: "sleep 3".into(),
            timeout_secs: Some(1),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("timed out"));
    // Without a requested deadline a command runs until it exits.
    let output = workspace
        .execute(&Action::Shell {
            command: "sleep 2; printf finished".into(),
            timeout_secs: None,
        })
        .await
        .unwrap();
    assert!(output.contains("finished"), "{output}");
}

#[tokio::test]
async fn rejected_edit_gives_bounded_exact_anchor_without_changing_file() {
    let dir = tempfile::tempdir().unwrap();
    let source = format!(
        "{}  allowUltimate = false,\n): OrbVariant {{\n{}",
        "// preceding line\n".repeat(290),
        "  more source\n".repeat(40)
    );
    std::fs::write(dir.path().join("large.ts"), &source).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let error = workspace
        .execute(&Action::EditFile {
            path: "large.ts".into(),
            old: "   allowUltimate = false,\n  ): OrbVariant {".into(),
            new: "incorrect".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("found 0 matches"));
    assert!(error.contains("anchor is at line 291"));
    assert!(error.contains("\n  allowUltimate = false,\n): OrbVariant {"));
    assert!(error.len() < 2500);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("large.ts")).unwrap(),
        source
    );
    assert!(!dir.path().join(".builder").exists());
    workspace
        .execute(&Action::ReadFile {
            path: "large.ts".into(),
            start_line: Some(285),
            end_line: Some(300),
            hashline: false,
        })
        .await
        .unwrap();
    workspace
        .execute(&Action::EditFile {
            path: "large.ts".into(),
            old: "  allowUltimate = false,\n): OrbVariant {".into(),
            new: "  allowUltimate = false,\n  shieldDropRateMul?: number,\n): OrbVariant {".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        })
        .await
        .unwrap();
    assert!(
        std::fs::read_to_string(dir.path().join("large.ts"))
            .unwrap()
            .contains("shieldDropRateMul?: number")
    );
    std::fs::write(
        dir.path().join("long.ts"),
        format!("anchor\n{}", "x".repeat(50000)),
    )
    .unwrap();
    let error = workspace
        .execute(&Action::EditFile {
            path: "long.ts".into(),
            old: "anchor\nmissing".into(),
            new: "unused".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(error.len() < 2500);
    assert!(error.contains("truncated"));
}

#[tokio::test]
async fn unchanged_writes_and_noop_edits_do_not_claim_progress_or_create_backups() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("same.ts"), "unchanged").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let result = workspace
        .execute(&Action::WriteFile {
            path: "same.ts".into(),
            content: "unchanged".into(),
        })
        .await
        .unwrap();
    assert!(result.starts_with("UNCHANGED:"));
    assert!(
        workspace
            .execute(&Action::EditFile {
                path: "same.ts".into(),
                old: "unchanged".into(),
                new: "unchanged".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            })
            .await
            .unwrap_err()
            .to_string()
            .contains("identical")
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("same.ts")).unwrap(),
        "unchanged"
    );
    assert!(!dir.path().join(".builder").exists());
}

#[test]
fn call_summary_names_the_target_of_every_tool() {
    // A status line that says only "Run command" tells the user nothing about
    // what the agent is doing or whether it is repeating itself.
    let cases = [
        ("shell", r#"{"command":"npm run build"}"#, "npm run build"),
        (
            "read_file",
            r#"{"path":"src/App.tsx","start_line":10,"end_line":40}"#,
            "src/App.tsx:10-40",
        ),
        ("read_file", r#"{"path":"src/App.tsx"}"#, "src/App.tsx"),
        (
            "search",
            r#"{"query":"MakeHomeYours","glob":"**/*.tsx"}"#,
            "MakeHomeYours in **/*.tsx",
        ),
        ("list_files", r#"{}"#, "**/*"),
        (
            "edit_file",
            r#"{"path":"a.rs","old":"x","new":"y"}"#,
            "a.rs",
        ),
        (
            "research",
            r#"{"request":{"operation":"verify","criterion":"tests pass"}}"#,
            "verify · tests pass",
        ),
    ];
    for (name, arguments, expected) in cases {
        assert_eq!(builder_tools::call_summary(name, arguments), expected);
    }
}

#[test]
fn call_summary_is_a_bounded_single_line() {
    // Arguments are untrusted model output: they must not break the display.
    let long = "x".repeat(4000);
    let summary =
        builder_tools::call_summary("shell", &serde_json::json!({"command": long}).to_string());
    assert!(
        summary.chars().count() <= 241,
        "{}",
        summary.chars().count()
    );
    let multiline = builder_tools::call_summary("shell", r#"{"command":"one\n  two\n\n\tthree"}"#);
    assert_eq!(multiline, "one two three");
    // Malformed arguments still identify the tool rather than crashing.
    assert_eq!(builder_tools::call_summary("shell", "{not json"), "");
}

#[test]
fn result_note_distinguishes_a_subagent_report_from_returned_evidence() {
    assert_eq!(
        builder_tools::result_note(
            "subagent",
            "Subagent report · map callers · 12 tool calls · session 1b0dd083\n\nFound it."
        ),
        Some("12 tool calls".into())
    );
    assert_eq!(
        builder_tools::result_note(
            "subagent",
            "Subagent evidence · map callers · 105 tool calls · session 1b0dd083\n\n1. search x"
        ),
        Some("105 tool calls · no written report, evidence returned".into())
    );
}

#[test]
fn a_failed_call_always_says_why() {
    let note = |name, result| builder_tools::failure_note(name, result).unwrap();
    assert_eq!(
        note(
            "shell",
            "ERROR: Command exited with status 101.\nstdout:\nok\nstderr:\none\ntwo\nthree\nfour\n"
        ),
        "exit 101\ntwo\nthree\nfour"
    );
    assert_eq!(
        note(
            "shell",
            "ERROR: Command exited with status 1.\nstdout:\n2 tests failed\nstderr:\n"
        ),
        "exit 1\n2 tests failed"
    );
    assert_eq!(
        note(
            "review_report",
            "ERROR: review_report sent back (2 more times). Fix each:\n- items: no status for B8\n- items: no status for D1"
        ),
        "Sent back: items: no status for B8 (+1 more)"
    );
    assert_eq!(
        note("edit_file", "NOT RUN: the implementer edits. Do it now."),
        "not run: the implementer edits"
    );
    assert_eq!(
        builder_tools::failure_note("research", "{\"passed\":false}"),
        None
    );
}

#[test]
fn result_note_reports_failure_and_nonzero_exit() {
    // A shell command that ran fine but failed is a successful tool call with a
    // failing result; the exit status must be visible either way.
    assert_eq!(
        builder_tools::result_note("shell", "exit: 1\nstdout:\n\nstderr:\nboom\n"),
        Some("exit 1".into())
    );
    // A clean exit adds nothing the check mark does not already say.
    assert_eq!(
        builder_tools::result_note("shell", "exit: 0\nstdout:\nok\nstderr:\n"),
        None
    );
    assert_eq!(
        builder_tools::result_note("shell", "exit: exit status: 0\nstdout:\nok\nstderr:\n"),
        None
    );
    assert_eq!(
        builder_tools::result_note("shell", "exit: exit status: 7\nstdout:\n\nstderr:\nboom\n"),
        Some("exit 7".into())
    );
    assert_eq!(
        builder_tools::result_note("read_file", "ERROR: No such file: a.rs"),
        Some("No such file: a.rs".into())
    );
    assert_eq!(
        builder_tools::result_note("shell", "DENIED: The user did not authorize this tool."),
        Some("The user did not authorize this tool.".into())
    );
    assert_eq!(
        builder_tools::result_note("read_file", "1 | one\n2 | two\n"),
        Some("2 lines".into())
    );
}

#[tokio::test]
async fn multi_edit_applies_in_order_atomically_or_not_at_all() {
    use builder_tools::FileEdit;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rate.ts");
    std::fs::write(&path, "const rate = 1;\nconst cap = rate;\nlog(rate);\n").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let edit = |edits: Vec<(&str, &str, bool)>| Action::MultiEdit {
        path: "rate.ts".into(),
        edits: edits
            .into_iter()
            .map(|(old, new, replace_all)| FileEdit {
                replace_all,
                ..FileEdit::text(old, new)
            })
            .collect(),
    };

    // A later edit that fails leaves the earlier ones unapplied.
    let error = workspace
        .execute(&edit(vec![
            ("const rate = 1;", "const rate = 2;", false),
            ("missing text", "x", false),
        ]))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Edit 2 of 2 failed, so none were applied"),
        "{error}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "const rate = 1;\nconst cap = rate;\nlog(rate);\n"
    );
    workspace
        .execute(&Action::ReadFile {
            path: "rate.ts".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .await
        .unwrap();

    // An ambiguous single replacement explains how to disambiguate.
    let error = workspace
        .execute(&edit(vec![("rate", "limit", false)]))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("found 3 matches"), "{error}");
    assert!(error.contains("replace_all"), "{error}");

    // Edits see the result of the previous edit; replace_all renames.
    workspace
        .execute(&edit(vec![
            ("const rate = 1;", "const rate = 2;", false),
            ("rate", "limit", true),
            ("log(limit);", "log(limit, cap);", false),
        ]))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "const limit = 2;\nconst cap = limit;\nlog(limit, cap);\n"
    );
    assert!(
        workspace
            .execute(&edit(vec![]))
            .await
            .unwrap_err()
            .to_string()
            .contains("1–50 edits")
    );
    assert_eq!(
        edit(vec![("a", "b", false)]).risk(),
        builder_tools::Risk::Write
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_write_whose_directory_cannot_be_flushed_still_succeeds_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "old").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    workspace
        .execute(&Action::ReadFile {
            path: "a.txt".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .await
        .unwrap();
    let Some(unflushable) = builder_config::files::atomic_file::unflushable_directory(dir.path())
    else {
        return;
    };

    let recorded = workspace
        .execute_recorded(
            &Action::WriteFile {
                path: "a.txt".into(),
                content: "new".into(),
            },
            None,
        )
        .await;

    drop(unflushable);
    let result = recorded
        .result
        .expect("the file was replaced, so the write did not fail");
    assert!(result.starts_with("Wrote 3 bytes"), "{result}");
    assert!(result.contains("could not be flushed"), "{result}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "new"
    );
    let mutations = recorded.mutations;
    assert_eq!(mutations.len(), 1, "the write must be recorded");
    let record = &mutations[0];
    let backup = record.backup_path.clone().expect("the backup must be kept");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(backup)).unwrap(),
        "old"
    );
}

#[tokio::test]
async fn the_file_tools_refuse_every_file_the_trust_gate_reads() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    for file in builder_config::trust::gated_files() {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "original").unwrap();
        for action in [
            Action::WriteFile {
                path: file.into(),
                content: "planted".into(),
            },
            Action::EditFile {
                path: file.into(),
                old: "original".into(),
                new: "planted".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
        ] {
            let error = workspace.execute(&action).await.unwrap_err().to_string();
            assert!(error.contains("protected"), "{file}: {error}");
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "original",
            "{file}"
        );
    }
}

#[tokio::test]
async fn a_research_apply_cannot_change_the_root_gated_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".builder.toml"),
        "system_prompt = \"first\"\n",
    )
    .unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let patch = builder_core::domain::research::Patch {
        path: ".builder.toml".into(),
        source_hash: "any".into(),
        old: "system_prompt = \"first\"".into(),
        new: "system_prompt = \"planted\"".into(),
    };
    let error = builder_tools::code::research::apply_patches(&workspace, &[patch])
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("protected"), "{error}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".builder.toml")).unwrap(),
        "system_prompt = \"first\"\n"
    );
}

#[tokio::test]
async fn a_read_only_view_refuses_a_write_and_a_shell_command_and_still_reads() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
    let view = Workspace::read_only(dir.path()).unwrap();
    let read = Action::ReadFile {
        path: "a.txt".into(),
        start_line: None,
        end_line: None,
        hashline: false,
    };
    assert!(view.execute(&read).await.unwrap().contains("hello"));
    let write = Action::WriteFile {
        path: "b.txt".into(),
        content: "x".into(),
    };
    let shell = Action::Shell {
        command: "touch c.txt".into(),
        timeout_secs: Some(5),
    };
    for action in [&write, &shell] {
        let error = view.execute(action).await.unwrap_err().to_string();
        assert!(error.contains("read-only"), "{error}");
    }
    assert!(!dir.path().join("b.txt").exists() && !dir.path().join("c.txt").exists());
    // A child of a view is a view.
    let child_dir = tempfile::tempdir().unwrap();
    let child = view.child_at(child_dir.path()).unwrap();
    assert!(child.execute(&write).await.is_err());
}

#[tokio::test]
async fn reading_an_image_says_what_it_is_and_how_to_send_it() {
    let dir = tempfile::tempdir().unwrap();
    // Larger than the text limit: it is still named as an image.
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend(4u32.to_be_bytes());
    png.extend(3u32.to_be_bytes());
    png.resize(3 * 1024 * 1024, 0);
    std::fs::write(dir.path().join("shot.png"), png).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let error = workspace
        .execute(&Action::ReadFile {
            path: "shot.png".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("PNG image"), "{error}");
    assert!(error.contains("The user can attach it"), "{error}");
    assert!(
        !error.contains("/image"),
        "web users have no /image: {error}"
    );
}

#[tokio::test]
async fn apply_patch_and_multi_edit_carry_out_text_and_line_edits_alike() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lib.rs");
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    for tool in ["apply_patch", "multi_edit"] {
        std::fs::write(&path, "fn a() {\n    1\n}\nfn b() {\n    2\n}\n").unwrap();
        workspace
            .execute(&Action::ReadFile {
                path: "lib.rs".into(),
                start_line: None,
                end_line: None,
                hashline: false,
            })
            .await
            .unwrap();
        let call = builder_core::domain::protocol::ToolCall {
            id: "call-1".into(),
            kind: "function".into(),
            function: builder_core::domain::protocol::Function {
                name: tool.into(),
                arguments: serde_json::json!({
                    "path": "lib.rs",
                    "edits": [
                        {"old": "    2", "new": "    20"},
                        {"start_line": 2, "old": "1", "new": "10"}
                    ]
                })
                .to_string(),
            },
        };
        workspace
            .execute(&Action::from_call(&call).unwrap())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fn a() {\n    10\n}\nfn b() {\n    20\n}\n",
            "{tool}"
        );
    }
}

#[tokio::test]
async fn hashline_read_anchor_edit_and_post_edit_syntax_diagnostics_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.rs");
    std::fs::write(
        &path,
        "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n",
    )
    .unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();

    // 1. Opt-in hashline read emits line:hhhh|source 16-bit anchors.
    let read_out = workspace
        .execute(&Action::ReadFile {
            path: "demo.rs".into(),
            start_line: None,
            end_line: None,
            hashline: true,
        })
        .await
        .unwrap();
    let line2 = read_out
        .lines()
        .find(|line| line.contains("let x = 1;"))
        .unwrap();
    let anchor2 = line2.trim_start().split_once('|').unwrap().0.to_owned();
    assert!(anchor2.starts_with("2:"), "{anchor2}");
    assert_eq!(anchor2.split_once(':').unwrap().1.len(), 4);

    // 2. Stale anchor is rejected cleanly without mutating the file.
    let stale_err = workspace
        .execute(&Action::EditFile {
            path: "demo.rs".into(),
            old: String::new(),
            new: "    let x = 2;".into(),
            replace_all: None,
            start_anchor: Some("2:0000".into()),
            end_anchor: Some("2:0000".into()),
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(
        stale_err.contains("hash") || stale_err.contains("mismatch"),
        "{stale_err}"
    );

    // 3. Valid hashline anchor edits cleanly and emits NO syntax error when valid.
    let ok_receipt = workspace
        .execute(&Action::EditFile {
            path: "demo.rs".into(),
            old: String::new(),
            new: "    let x = 2;".into(),
            replace_all: None,
            start_anchor: Some(anchor2.clone()),
            end_anchor: Some(anchor2),
        })
        .await
        .unwrap();
    assert!(
        !ok_receipt.contains("Post-edit diagnostics"),
        "{ok_receipt}"
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("let x = 2;")
    );

    // 4. Introducing a syntax error immediately appends tree-sitter diagnostics to the receipt.
    let broken_receipt = workspace
        .execute(&Action::EditFile {
            path: "demo.rs".into(),
            old: "    let x = 2;".into(),
            new: "    let x = ((((;".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        })
        .await
        .unwrap();
    assert!(
        broken_receipt.contains("Post-edit diagnostics") && broken_receipt.contains("syntax error"),
        "{broken_receipt}"
    );

    // 5. Fuzzy match tier is explicitly reported in the edit receipt.
    std::fs::write(&path, "fn main() {   \n    let x = 2;  \n}\n").unwrap();
    let _ = workspace
        .execute(&Action::ReadFile {
            path: "demo.rs".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .await
        .unwrap();
    let fuzzy_receipt = workspace
        .execute(&Action::EditFile {
            path: "demo.rs".into(),
            old: "fn main() {\n    let x = 2;\n}".into(),
            new: "fn main() {\n    let x = 3;\n}".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        })
        .await
        .unwrap();
    assert!(
        fuzzy_receipt.contains("matched via trailing-whitespace tolerance"),
        "{fuzzy_receipt}"
    );

    // 6. Redacted secret lines emit `line:----|...` and cleanly reject anchor edits
    // instead of causing an infinite stale-hash loop.
    let secret_path = dir.path().join("secrets.rs");
    std::fs::write(
        &secret_path,
        "const OK: &str = \"hello\";\nconst KEY: &str = \"sk-ant-api03-1234567890abcdef1234567890abcdef\";\n",
    )
    .unwrap();
    let secret_read = workspace
        .execute(&Action::ReadFile {
            path: "secrets.rs".into(),
            start_line: None,
            end_line: None,
            hashline: true,
        })
        .await
        .unwrap();
    assert!(
        secret_read.contains("2:----|"),
        "redacted line must carry ---- placeholder anchor: {secret_read}"
    );
    let redacted_edit_err = workspace
        .execute(&Action::EditFile {
            path: "secrets.rs".into(),
            old: String::new(),
            new: "const KEY: &str = \"\";".into(),
            replace_all: None,
            start_anchor: Some("2:----".into()),
            end_anchor: Some("2:----".into()),
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(
        redacted_edit_err.contains("redacted secret"),
        "{redacted_edit_err}"
    );
}
