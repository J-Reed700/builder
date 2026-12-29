//! Typed decoding of model tool calls, their risk class, and what the user sees.
use builder_core::domain::protocol::{Function, ToolCall};
use builder_tools::{Action, FileEdit, MAX_EDITS, Risk, SUBAGENT_TOOL};
use serde_json::{Value, json};

fn call(name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: "call-1".into(),
        kind: "function".into(),
        function: Function {
            name: name.into(),
            arguments: arguments.into(),
        },
    }
}

fn action(name: &str, arguments: Value) -> Action {
    Action::from_call(&call(name, &arguments.to_string())).unwrap()
}

fn research(request: Value) -> Action {
    action("research", json!({ "request": request }))
}

#[test]
fn every_tool_name_decodes_to_its_typed_action() {
    assert!(matches!(
        action("list_files", json!({})),
        Action::ListFiles { glob: None }
    ));
    assert!(matches!(
        action("list_files", json!({"glob":"*.rs"})),
        Action::ListFiles { glob: Some(glob) } if glob == "*.rs"
    ));
    assert!(matches!(
        action("read_file", json!({"path":"a.rs"})),
        Action::ReadFile { path, start_line: None, end_line: None, hashline: false } if path == "a.rs"
    ));
    assert!(matches!(
        action(
            "read_file",
            json!({"path":"a.rs","start_line":3,"end_line":9})
        ),
        Action::ReadFile {
            start_line: Some(3),
            end_line: Some(9),
            ..
        }
    ));
    assert!(matches!(
        action("search", json!({"query":"needle"})),
        Action::Search {
            query,
            glob: None,
            regex: false,
            case_insensitive: false,
            context_lines: 0
        } if query == "needle"
    ));
    assert!(matches!(
        action(
            "search",
            json!({"query":"foo.*bar","regex":true,"case_insensitive":true,"context_lines":2})
        ),
        Action::Search {
            regex: true,
            case_insensitive: true,
            context_lines: 2,
            ..
        }
    ));
    assert!(matches!(
        action("search", json!({"query":"needle","path":"src/a.rs"})),
        Action::Search { glob: Some(glob), .. } if glob == "src/a.rs"
    ));
    assert!(matches!(
        action("list_files", json!({"path":"src"})),
        Action::ListFiles { glob: Some(glob) } if glob == "src"
    ));
    assert!(matches!(
        action(
            "apply_patch",
            json!({"path":"a.rs","patch":"@@ -1,1 +1,1 @@\n-a\n+b\n"})
        ),
        Action::ApplyPatch {
            path,
            patch: Some(_),
            edits: None
        } if path == "a.rs"
    ));
    assert!(matches!(
        action(
            "apply_patch",
            json!({"path":"a.rs","edits":[{"start_line":1,"end_line":2,"new_text":"x"}]})
        ),
        Action::ApplyPatch {
            path,
            patch: None,
            edits: Some(edits)
        } if path == "a.rs" && edits.len() == 1
    ));
    assert!(matches!(
        action("shell_bg", json!({"command":"sleep 10"})),
        Action::ShellBg { command } if command == "sleep 10"
    ));
    assert!(matches!(
        action("shell_logs", json!({"id":"bg-1","tail_lines":50})),
        Action::ShellLogs { id, tail_lines: Some(50), wait_secs: None } if id == "bg-1"
    ));
    assert!(matches!(
        action("shell_stop", json!({"id":"bg-1"})),
        Action::ShellStop { id } if id == "bg-1"
    ));
    assert!(matches!(
        action("code_search", json!({"query":"needle","limit":5})),
        Action::CodeSearch { limit: Some(5), .. }
    ));
    assert!(matches!(
        action("write_file", json!({"path":"a.rs","content":"x"})),
        Action::WriteFile { .. }
    ));
    assert!(matches!(
        action("edit_file", json!({"path":"a.rs","old":"a","new":"b"})),
        Action::EditFile { .. }
    ));
    match action(
        "multi_edit",
        json!({"path":"a.rs","edits":[{"old":"a","new":"b"},{"old":"c","new":"d","replace_all":true}]}),
    ) {
        Action::MultiEdit { path, edits } => {
            assert_eq!(path, "a.rs");
            assert_eq!(edits.len(), 2);
            assert!(!edits[0].replace_all);
            assert!(edits[1].replace_all);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        action("memory_search", json!({"query":"q"})),
        Action::MemorySearch { .. }
    ));
    assert!(matches!(
        action("memory_get", json!({"key":"k"})),
        Action::MemoryGet { revision: None, .. }
    ));
    assert!(matches!(
        action("memory_get", json!({"key":"k","revision":3})),
        Action::MemoryGet {
            revision: Some(3),
            ..
        }
    ));
    assert!(matches!(
        action(
            "memory_upsert",
            json!({"key":"k","text":"t","expected_revision":0,"evidence_call_ids":["c1"]})
        ),
        Action::MemoryUpsert {
            expected_revision: 0,
            ..
        }
    ));
    assert!(matches!(
        action("memory_forget", json!({"key":"k","expected_revision":2})),
        Action::MemoryForget {
            expected_revision: 2,
            ..
        }
    ));
    match action(
        "todo_write",
        json!({"todos":[{"content":"step","status":"in_progress"}]}),
    ) {
        Action::TodoWrite { todos } => assert_eq!(todos.items.len(), 1),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        action(SUBAGENT_TOOL, json!({"description":"map","prompt":"find"})),
        Action::Subagent { .. }
    ));
    assert!(matches!(
        action("shell", json!({"command":"ls"})),
        Action::Shell {
            timeout_secs: None,
            ..
        }
    ));
    assert!(matches!(
        action("shell", json!({"command":"sleep 1","timeout_secs":5})),
        Action::Shell {
            timeout_secs: Some(5),
            ..
        }
    ));
    assert!(matches!(
        research(json!({"operation":"status"})),
        Action::Research { .. }
    ));
}

#[test]
fn malformed_calls_are_rejected_rather_than_guessed() {
    let bad = [
        ("read_file", "{not json"),
        ("read_file", "[]"),
        ("teleport", r#"{"path":"a.rs"}"#),
        ("edit_file", r#"{"path":"a.rs","old":"a"}"#),
        (
            "multi_edit",
            r#"{"path":"a.rs","edits":[{"old":"a","new":"b","extra":1}]}"#,
        ),
        ("multi_edit", r#"{"path":"a.rs","edits":[{"old":"a"}]}"#),
        ("shell", r#"{"command":"ls","timeout_secs":"soon"}"#),
        ("research", r#"{"request":{"operation":"teleport"}}"#),
        // An argument the tool does not take is refused, never dropped.
        ("read_file", r#"{"path":"a.rs","offset":40,"limit":20}"#),
        ("shell", r#"{"command":"ls","cwd":"/tmp"}"#),
    ];
    for (name, arguments) in bad {
        assert!(
            Action::from_call(&call(name, arguments)).is_err(),
            "{name} {arguments}"
        );
    }
}

#[test]
fn a_research_operation_beside_its_request_is_taken_as_the_requests() {
    let verify = json!({"criterion":"tests pass","command":"cargo test","dependencies":[]});
    let beside = action("research", json!({"operation":"verify","request":verify}));
    assert!(matches!(
        beside,
        Action::Research {
            request: builder_core::domain::research::Request::Verify { .. }
        }
    ));
    // One named in both places is a stray argument, refused as any is.
    let both = json!({"operation":"verify","request":{"operation":"verify","criterion":"tests pass","command":"cargo test","dependencies":[]}});
    assert!(Action::from_call(&call("research", &both.to_string())).is_err());
    // None named is refused with where it goes.
    let missing = json!({"request":verify}).to_string();
    let error = Action::from_call(&call("research", &missing))
        .unwrap_err()
        .to_string();
    assert!(error.contains("\"operation\" inside request"), "{error}");
}

#[test]
fn a_decoded_action_serializes_back_to_the_tool_call_shape() {
    let value =
        serde_json::to_value(action("read_file", json!({"path":"a.rs","start_line":2}))).unwrap();
    assert_eq!(value["name"], "read_file");
    assert_eq!(value["arguments"]["path"], "a.rs");
    assert_eq!(value["arguments"]["start_line"], 2);
    assert_eq!(value["arguments"]["end_line"], Value::Null);
}

#[test]
fn only_reads_of_the_workspace_and_skills_count_as_inspection() {
    for (name, arguments) in [
        ("list_files", json!({})),
        ("read_file", json!({"path":"a.rs"})),
        ("search", json!({"query":"q"})),
        ("read_skill", json!({"name":"deploy"})),
    ] {
        assert!(action(name, arguments).is_inspection(), "{name}");
    }
    for (name, arguments) in [
        ("code_search", json!({"query":"q"})),
        ("subagent", json!({"description":"d","prompt":"p"})),
        ("shell", json!({"command":"ls"})),
        ("write_file", json!({"path":"a","content":"b"})),
        ("memory_search", json!({"query":"q"})),
        ("todo_write", json!({"todos":[]})),
        ("research", json!({"request":{"operation":"status"}})),
    ] {
        assert!(!action(name, arguments).is_inspection(), "{name}");
    }
}

#[test]
fn every_edit_tool_is_a_file_mutation_and_nothing_else_is() {
    for (name, arguments) in [
        ("write_file", json!({"path":"a","content":"b"})),
        ("edit_file", json!({"path":"a","old":"b","new":"c"})),
        (
            "multi_edit",
            json!({"path":"a","edits":[{"old":"b","new":"c"}]}),
        ),
        ("apply_patch", json!({"path":"a","patch":"--- a\n+++ a\n"})),
    ] {
        let action = action(name, arguments);
        assert!(action.is_file_mutation(), "{name}");
        assert!(action.target_path().is_some(), "{name}");
    }
    for (name, arguments) in [
        ("read_file", json!({"path":"a.rs"})),
        ("shell", json!({"command":"ls"})),
        ("shell_bg", json!({"command":"ls"})),
        ("memory_forget", json!({"key":"k","expected_revision":1})),
        ("todo_write", json!({"todos":[]})),
    ] {
        assert!(!action(name, arguments).is_file_mutation(), "{name}");
    }
}

#[test]
fn risk_follows_what_the_action_can_change() {
    for (name, arguments) in [
        ("list_files", json!({})),
        ("read_file", json!({"path":"a"})),
        ("search", json!({"query":"q"})),
        ("code_search", json!({"query":"q"})),
        ("memory_search", json!({"query":"q"})),
        ("memory_get", json!({"key":"k"})),
        ("todo_write", json!({"todos":[]})),
        ("subagent", json!({"description":"d","prompt":"p"})),
        ("shell_logs", json!({"id":"bg-1"})),
    ] {
        assert_eq!(action(name, arguments).risk(), Risk::Read, "{name}");
    }
    for (name, arguments) in [
        ("write_file", json!({"path":"a","content":"b"})),
        ("edit_file", json!({"path":"a","old":"x","new":"y"})),
        (
            "multi_edit",
            json!({"path":"a","edits":[{"old":"x","new":"y"}]}),
        ),
        (
            "apply_patch",
            json!({"path":"a","patch":"@@ -1,1 +1,1 @@\n-x\n+y\n"}),
        ),
        (
            "memory_upsert",
            json!({"key":"k","text":"t","expected_revision":0,"evidence_call_ids":[]}),
        ),
        ("memory_forget", json!({"key":"k","expected_revision":1})),
    ] {
        assert_eq!(action(name, arguments).risk(), Risk::Write, "{name}");
    }
    for (name, arguments) in [
        ("shell", json!({"command":"ls"})),
        ("shell_bg", json!({"command":"sleep 1"})),
        ("shell_stop", json!({"id":"bg-1"})),
    ] {
        assert_eq!(action(name, arguments).risk(), Risk::Execute, "{name}");
    }
}

#[test]
fn research_risk_depends_on_the_operation() {
    for request in [
        json!({"operation":"status"}),
        json!({"operation":"plan","criteria":[]}),
        json!({"operation":"review","verification_ids":[]}),
        json!({"operation":"symbols","query":"q"}),
        json!({"operation":"observe","artifacts":[]}),
        json!({"operation":"analyze","question":"q","artifacts":[]}),
        json!({"operation":"hypothesis","claim":"c","falsification":"f","evidence_ids":[]}),
        json!({"operation":"history_search","query":"q","include_archived":false}),
        json!({"operation":"history_read","seq":2,"offset":0}),
    ] {
        assert_eq!(research(request.clone()).risk(), Risk::Read, "{request}");
    }
    for request in [
        json!({"operation":"candidate_apply","candidate_id":"c"}),
        json!({"operation":"retire","key":"k","reason":"r"}),
    ] {
        assert_eq!(research(request.clone()).risk(), Risk::Write, "{request}");
    }
    for request in [
        json!({"operation":"semantic","server":"rust-analyzer","args":[],"path":"a.rs","line":1,"character":1,"feature":"definition"}),
        json!({"operation":"verify","criterion":"c","command":"true","dependencies":[]}),
        json!({"operation":"candidate_test","hypothesis_id":"h","criterion":"c","patches":[],"command":"true"}),
    ] {
        assert_eq!(research(request.clone()).risk(), Risk::Execute, "{request}");
    }
}

#[test]
fn descriptions_show_the_user_what_each_action_will_do() {
    assert_eq!(
        action("list_files", json!({})).description(),
        "list files · **/*"
    );
    assert_eq!(
        action("list_files", json!({"glob":"src/**"})).description(),
        "list files · src/**"
    );
    assert_eq!(
        action("read_file", json!({"path":"a.rs","start_line":1})).description(),
        "read · a.rs"
    );
    assert_eq!(
        action("search", json!({"query":"needle","glob":"*.rs"})).description(),
        "search · needle"
    );
    assert_eq!(
        action("code_search", json!({"query":"needle"})).description(),
        "code index · needle"
    );
    assert_eq!(
        action("write_file", json!({"path":"a.rs","content":"héllo"})).description(),
        "write · a.rs (6 bytes)\nhéllo"
    );
    assert_eq!(
        action("edit_file", json!({"path":"a.rs","old":"a","new":"b"})).description(),
        "edit · a.rs\n--- old\na\n+++ new\nb"
    );
    assert_eq!(
        action(
            "multi_edit",
            json!({"path":"a.rs","edits":[{"old":"a","new":"b"},{"old":"c","new":"d","replace_all":true}]})
        )
        .description(),
        "edit · a.rs (2 edits)\n[1]\n--- old\na\n+++ new\nb\n[2] (every match)\n--- old\nc\n+++ new\nd"
    );
    assert_eq!(
        action("memory_search", json!({"query":"tabs"})).description(),
        "recall · tabs"
    );
    assert_eq!(
        action("memory_get", json!({"key":"style"})).description(),
        "memory · style"
    );
    assert_eq!(
        action(
            "memory_upsert",
            json!({"key":"style","text":"t","expected_revision":0,"evidence_call_ids":[]})
        )
        .description(),
        "remember finding · style"
    );
    assert_eq!(
        action(
            "memory_forget",
            json!({"key":"style","expected_revision":1})
        )
        .description(),
        "forget memory · style"
    );
    assert_eq!(
        action(
            "todo_write",
            json!({"todos":[{"content":"one","status":"completed"},{"content":"two","status":"in_progress"},{"content":" three ","status":"pending"}]})
        )
        .description(),
        "todo list\n[x] 1. one\n[>] 2. two\n[ ] 3. three"
    );
    assert_eq!(
        action(
            SUBAGENT_TOOL,
            json!({"description":"map DI","prompt":"find every container"})
        )
        .description(),
        "subagent · map DI\nfind every container"
    );
    assert_eq!(
        action("shell", json!({"command":"cargo test","timeout_secs":30})).description(),
        "shell · cargo test"
    );
    let text = research(json!({"operation":"status"})).description();
    let (prefix, body) = text.split_once(" · ").unwrap();
    assert_eq!(prefix, "research");
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({"operation":"status"})
    );
}

#[test]
fn replacements_default_to_one_match_and_reject_unknown_fields() {
    let one: FileEdit = serde_json::from_value(json!({"old":"a","new":"b"})).unwrap();
    assert_eq!(one, FileEdit::text("a", "b"));
    assert!(!one.replace_all);
    assert!(serde_json::from_value::<FileEdit>(json!({"old":"a","new":"b","all":true})).is_err());
    assert_eq!(MAX_EDITS, 50);
    assert_eq!(SUBAGENT_TOOL, "subagent");
}

#[test]
fn an_unknown_argument_names_the_ones_the_tool_takes() {
    let error = Action::from_call(&call("read_file", r#"{"path":"a.rs","offset":40}"#))
        .unwrap_err()
        .to_string();
    assert!(error.contains("offset"), "{error}");
    assert!(error.contains("start_line"), "{error}");
}

#[test]
fn edits_read_the_names_other_tools_give_old_and_new() {
    for (old, new) in [("old_text", "new_text"), ("old_string", "new_string")] {
        let Action::EditFile { old: o, new: n, .. } =
            action("edit_file", json!({"path": "a.rs", old: "a", new: "b"}))
        else {
            panic!("edit_file");
        };
        assert_eq!((o.as_str(), n.as_str()), ("a", "b"));
        let one: FileEdit = serde_json::from_value(json!({old: "a", new: "b"})).unwrap();
        assert_eq!(one, FileEdit::text("a", "b"));
    }
}

#[test]
fn subagent_isolation_apply_patch_and_model_decode_and_scale_risk() {
    // Backward-compatible default (omitted optional fields) stays Risk::Read.
    let default_sub = action(SUBAGENT_TOOL, json!({"description":"map","prompt":"find"}));
    assert_eq!(default_sub.risk(), Risk::Read);
    assert!(!default_sub.is_worktree_subagent());
    assert_eq!(default_sub.description(), "subagent · map\nfind");

    // Explicit readonly isolation stays Risk::Read.
    let ro_sub = action(
        SUBAGENT_TOOL,
        json!({"description":"map","prompt":"find","isolation":"readonly"}),
    );
    assert_eq!(ro_sub.risk(), Risk::Read);
    assert!(!ro_sub.is_worktree_subagent());

    // Worktree isolation always scales to Risk::Execute because the child runs
    // WORKTREE_TOOLS (including `shell`) regardless of `apply_patch`.
    let wt_sub = action(
        SUBAGENT_TOOL,
        json!({"description":"refactor","prompt":"fix bug","isolation":"worktree"}),
    );
    assert_eq!(wt_sub.risk(), Risk::Execute);
    assert!(wt_sub.is_worktree_subagent());
    assert_eq!(
        wt_sub.description(),
        "subagent [worktree] · refactor\nfix bug"
    );

    // Worktree + apply_patch scales to Risk::Execute.
    let wt_apply = action(
        SUBAGENT_TOOL,
        json!({
            "description": "refactor",
            "prompt": "fix bug",
            "isolation": "worktree",
            "apply_patch": true,
            "model": "qwen4-35b"
        }),
    );
    assert_eq!(wt_apply.risk(), Risk::Execute);
    assert!(wt_apply.is_worktree_subagent());
    assert_eq!(
        wt_apply.description(),
        "subagent [worktree, apply_patch, model=qwen4-35b] · refactor\nfix bug"
    );

    // Unknown isolation mode is rejected strictly.
    assert!(
        Action::from_call(&call(
            SUBAGENT_TOOL,
            r#"{"description":"d","prompt":"p","isolation":"container"}"#,
        ))
        .is_err()
    );

    // Registry schema preserves required fields and exposes optional parameters.
    let defs = builder_tools::definitions();
    let sub_def = defs
        .iter()
        .find(|tool| tool["function"]["name"] == SUBAGENT_TOOL)
        .expect("subagent tool definition missing");
    let params = &sub_def["function"]["parameters"];
    assert_eq!(params["required"], json!(["description", "prompt"]));
    assert_eq!(
        params["properties"]["isolation"]["enum"],
        json!(["readonly", "worktree"])
    );
    assert_eq!(params["properties"]["apply_patch"]["type"], "boolean");
    assert_eq!(params["properties"]["model"]["type"], "string");
}

#[test]
fn read_skill_and_mcp_tools_decode_with_expected_risk_and_names() {
    let skill = action("read_skill", json!({"name": "deploy"}));
    assert_eq!(skill.risk(), Risk::Read);
    assert_eq!(skill.tool_name(), "read_skill");
    assert_eq!(skill.description(), "skill · deploy");
    assert!(skill.is_inspection());

    let companion = action(
        "read_skill",
        json!({"name": "deploy", "file": "scripts/run.sh"}),
    );
    assert_eq!(companion.description(), "skill · deploy · scripts/run.sh");

    let mcp = action("mcp__demo__greet", json!({"who": "builder"}));
    assert_eq!(mcp.risk(), Risk::Execute);
    assert_eq!(mcp.tool_name(), "mcp__demo__greet");
    assert!(mcp.description().starts_with("mcp · mcp__demo__greet\n"));
    assert!(!mcp.is_inspection());

    // Non-object MCP arguments and literal `mcp_tool` must be rejected.
    assert!(Action::from_call(&call("mcp__demo__greet", "[]")).is_err());
    assert!(Action::from_call(&call("mcp_tool", r#"{"name":"x","arguments":{}}"#)).is_err());
}

#[test]
fn edit_tools_take_an_edit_by_text_or_by_line_in_whatever_shape_it_comes() {
    let edits = |tool: &str, arguments: Value| match action(tool, arguments) {
        Action::MultiEdit { path, edits } => (path, edits),
        Action::ApplyPatch {
            path,
            patch: None,
            edits: Some(edits),
        } => (path, edits),
        other => panic!("{other:?}"),
    };
    for tool in ["apply_patch", "multi_edit"] {
        // By text, the shape that once failed apply_patch with
        // "missing field `start_line`".
        assert_eq!(
            edits(tool, json!({"path":"a.rs","edits":[{"old":"a","new":"b"}]})),
            ("a.rs".into(), vec![FileEdit::text("a", "b")])
        );
        // By line, the shape that once failed multi_edit.
        assert_eq!(
            edits(
                tool,
                json!({"path":"a.rs","edits":[{"start_line":2,"end_line":3,"new_text":"x"}]})
            ),
            ("a.rs".into(), vec![FileEdit::lines(2, 3, "x")])
        );
        // One edit beside the path, as edit_file takes it.
        assert_eq!(
            edits(
                tool,
                json!({"path":"a.rs","old_string":"a","new_string":"b"})
            ),
            ("a.rs".into(), vec![FileEdit::text("a", "b")])
        );
        // A lone edit object as `edits`.
        assert_eq!(
            edits(tool, json!({"path":"a.rs","edits":{"old":"a","new":"b"}})),
            ("a.rs".into(), vec![FileEdit::text("a", "b")])
        );
        // A path in each edit: dropped when it is the call's, used when the
        // call has none.
        assert_eq!(
            edits(
                tool,
                json!({"path":"src/a.rs","edits":[{"path":"./src/a.rs","old":"a","new":"b"}]})
            ),
            ("src/a.rs".into(), vec![FileEdit::text("a", "b")])
        );
        assert_eq!(
            edits(
                tool,
                json!({"edits":[{"path":"a.rs","old":"a","new":"b"},{"path":"a.rs","old":"c","new":"d"}]})
            ),
            (
                "a.rs".into(),
                vec![FileEdit::text("a", "b"), FileEdit::text("c", "d")]
            )
        );
        // Edits of two files are refused with what to do instead.
        let error = Action::from_call(&call(
            tool,
            &json!({"path":"a.rs","edits":[{"old":"a","new":"b"},{"path":"b.rs","old":"c","new":"d"}]})
                .to_string(),
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("edit 2 names b.rs"), "{error}");
        assert!(error.contains("one call per file"), "{error}");
    }
    // An empty patch beside real edits, or empty edits beside a real patch,
    // is left out.
    assert_eq!(
        edits(
            "apply_patch",
            json!({"path":"a.rs","patch":"","edits":[{"old":"a","new":"b"}]})
        ),
        ("a.rs".into(), vec![FileEdit::text("a", "b")])
    );
    assert!(matches!(
        action(
            "apply_patch",
            json!({"path":"a.rs","patch":"@@ -1 +1 @@\n-a\n+b\n","edits":[]})
        ),
        Action::ApplyPatch {
            patch: Some(_),
            edits: None,
            ..
        }
    ));
}

#[test]
fn parallel_safe_reads_include_code_memory_logs_and_readonly_research() {
    for (name, args) in [
        ("list_files", json!({})),
        ("read_file", json!({"path": "a.rs"})),
        ("search", json!({"query": "foo"})),
        ("code_search", json!({"query": "foo"})),
        ("memory_search", json!({"query": "foo"})),
        ("memory_get", json!({"key": "k"})),
        ("shell_logs", json!({"id": "bg-1"})),
        ("research", json!({"request": {"operation": "status"}})),
        (
            "research",
            json!({"request": {"operation": "symbols", "query": "foo"}}),
        ),
        (
            "research",
            json!({"request": {"operation": "history_search", "query": "foo", "include_archived": false}}),
        ),
        ("web_search", json!({"query": "rust tokio"})),
    ] {
        assert!(
            action(name, args).is_parallel_safe_read(),
            "expected {name} to be parallel-safe read"
        );
    }
    for (name, args) in [
        ("write_file", json!({"path": "a.rs", "content": "x"})),
        ("edit_file", json!({"path": "a.rs", "old": "x", "new": "y"})),
        ("shell", json!({"command": "cargo test"})),
        ("shell_bg", json!({"command": "sleep 1"})),
        ("shell_stop", json!({"id": "bg-1"})),
        ("web_fetch", json!({"url": "https://example.com"})),
        (
            "lsp",
            json!({"operation": "hover", "path": "src/lib.rs", "line": 0, "character": 0}),
        ),
        ("memory_forget", json!({"key": "k", "expected_revision": 1})),
        (
            "ask_user",
            json!({"questions": [{"question": "Pick one?", "options": ["A", "B"]}]}),
        ),
        (
            "research",
            json!({"request": {"operation": "verify", "criterion": "c", "command": "true", "dependencies": []}}),
        ),
    ] {
        assert!(
            !action(name, args).is_parallel_safe_read(),
            "expected {name} NOT to be parallel-safe read"
        );
    }
}

#[test]
fn web_lsp_and_ask_user_actions_decode_validate_and_summarize() {
    let wf = action(
        "web_fetch",
        json!({"url": "https://example.com/docs", "max_bytes": 4096, "focus": "auth"}),
    );
    assert_eq!(wf.tool_name(), "web_fetch");
    assert_eq!(wf.risk(), Risk::Execute);
    assert!(wf.description().contains("https://example.com/docs"));

    let ws = action(
        "web_search",
        json!({"query": "rust async", "max_results": 5, "domains": ["docs.rs"]}),
    );
    assert_eq!(ws.tool_name(), "web_search");
    assert_eq!(ws.risk(), Risk::Read);
    assert!(ws.description().contains("docs.rs"));

    let lsp = action(
        "lsp",
        json!({"operation": "workspace_symbol", "query": "LspPool"}),
    );
    assert_eq!(lsp.tool_name(), "lsp");
    assert_eq!(lsp.risk(), Risk::Execute);
    assert_eq!(lsp.description(), "lsp · workspace_symbol · LspPool");

    let ask = action(
        "ask_user",
        json!({"questions": [{"question": "Target runtime?", "options": ["Tokio", "Async-std"], "multi_select": false}]}),
    );
    assert_eq!(ask.tool_name(), "ask_user");
    assert_eq!(ask.risk(), Risk::Read);
    assert!(!ask.is_parallel_safe_read());
    if let Action::AskUser { questions } = ask {
        builder_tools::validate_user_questions(&questions).unwrap();
        assert!(questions[0].allow_other);
    } else {
        panic!("expected AskUser");
    }

    // Reject 0 or >4 questions.
    assert!(builder_tools::validate_user_questions(&[]).is_err());
    let five: Vec<builder_tools::UserQuestion> = (0..5)
        .map(|i| builder_tools::UserQuestion {
            question: format!("Q{i}?"),
            options: vec!["A".into(), "B".into()],
            multi_select: false,
            allow_other: true,
        })
        .collect();
    assert!(builder_tools::validate_user_questions(&five).is_err());
}

/// `--allowed-tools` and `--disallowed-tools` accept exactly these names.
#[test]
fn every_tool_a_model_is_shown_is_a_known_tool_name() {
    let mut tools = builder_tools::definitions();
    tools.extend(builder_tools::memory_definitions());
    for tool in tools {
        let name = tool["function"]["name"].as_str().unwrap();
        assert!(builder_tools::TOOL_NAMES.contains(&name), "{name}");
    }
}

#[test]
fn a_status_line_names_what_each_call_works_on() {
    for (tool, arguments, expected) in [
        (
            "read_file",
            json!({"path":"a.rs","start_line":3,"end_line":9}),
            "a.rs:3-9",
        ),
        ("read_file", json!({"path":"a.rs","start_line":3}), "a.rs"),
        ("list_files", json!({}), "**/*"),
        ("list_files", json!({"glob":"src/**"}), "src/**"),
        ("search", json!({"query":"needle"}), "needle"),
        (
            "search",
            json!({"query":"needle","glob":"*.rs"}),
            "needle in *.rs",
        ),
        ("code_search", json!({"query":"needle"}), "needle"),
        (SUBAGENT_TOOL, json!({"description":"map DI"}), "map DI"),
        (
            SUBAGENT_TOOL,
            json!({"description":"map DI","isolation":"worktree"}),
            "map DI [worktree]",
        ),
        ("write_file", json!({"path":"a.rs"}), "a.rs"),
        ("edit_file", json!({"path":"a.rs"}), "a.rs"),
        (
            "multi_edit",
            json!({"path":"a.rs","edits":[{"old":"a","new":"b"},{"old":"c","new":"d"}]}),
            "a.rs · 2 edits",
        ),
        // The model may put the path in the edits, send a lone edit without a
        // list, or put its fields beside the path.
        (
            "apply_patch",
            json!({"edits":[{"path":"b.rs","old":"a","new":"b"}]}),
            "b.rs · 1 edits",
        ),
        (
            "apply_patch",
            json!({"edits":{"path":"c.rs","old":"a","new":"b"}}),
            "c.rs · 1 edits",
        ),
        (
            "apply_patch",
            json!({"path":"d.rs","new":"b"}),
            "d.rs · 1 edits",
        ),
        ("apply_patch", json!({"edits":[{},{}]}), "2 edits"),
        (
            "apply_patch",
            json!({"path":"e.rs","patch":"@@ -1 +1 @@"}),
            "e.rs",
        ),
        ("shell", json!({"command":"cargo\n  test"}), "cargo test"),
        ("shell_bg", json!({"command":"npm run dev"}), "npm run dev"),
        ("shell_logs", json!({"id":"bg-1"}), "bg-1"),
        (
            "shell_logs",
            json!({"id":"bg-1","wait_secs":600}),
            "bg-1 · wait 600s",
        ),
        ("shell_stop", json!({"id":"bg-1"}), "bg-1"),
        (
            "web_fetch",
            json!({"url":"https://a.example"}),
            "https://a.example",
        ),
        (
            "web_fetch",
            json!({"url":"https://a.example","focus":"auth"}),
            "https://a.example · auth",
        ),
        ("web_search", json!({"query":"rust async"}), "rust async"),
        ("ask_user", json!({"questions":[]}), "0 questions"),
        ("ask_user", json!({"questions":[{}]}), "1 question"),
        (
            "ask_user",
            json!({"questions":[{"question":"Which runtime?"}]}),
            "Which runtime?",
        ),
        (
            "ask_user",
            json!({"questions":[{"question":"Which runtime?"},{"question":"Why?"}]}),
            "2 questions · Which runtime?",
        ),
        (
            "lsp",
            json!({"operation":"hover","path":"a.rs","line":1,"character":2}),
            "hover · a.rs:1:2",
        ),
        (
            "lsp",
            json!({"operation":"document_symbol","path":"a.rs"}),
            "document_symbol · a.rs",
        ),
        (
            "lsp",
            json!({"operation":"workspace_symbol","query":"Pool"}),
            "workspace_symbol · Pool",
        ),
        (
            "lsp",
            json!({"operation":"workspace_symbol"}),
            "workspace_symbol",
        ),
        ("read_skill", json!({"name":"release"}), "release"),
        (
            "read_skill",
            json!({"name":"release","file":"steps.md"}),
            "release · steps.md",
        ),
        ("phase_handoff", json!({"outcome":"complete"}), "complete"),
        (
            "phase_handoff",
            json!({"outcome":"complete","summary":"parser done"}),
            "complete · parser done",
        ),
        (
            "review_report",
            json!({"items":[{},{}],"findings":[{}]}),
            "2 items · 1 findings",
        ),
        ("memory_search", json!({"query":"tabs"}), "tabs"),
        ("memory_get", json!({"key":"style"}), "style"),
        ("memory_upsert", json!({"key":"style"}), "style"),
        ("memory_forget", json!({"key":"style"}), "style"),
        ("todo_write", json!({"todos":[]}), "clear"),
        (
            "todo_write",
            json!({"todos":[{"content":"one","status":"completed"},{"content":"two","status":"in_progress"}]}),
            "1/2 · two",
        ),
        (
            "todo_write",
            json!({"todos":[{"content":"one","status":"completed"}]}),
            "1/1 done",
        ),
        ("todo_write", json!({"todos":"nonsense"}), ""),
        (
            "research",
            json!({"request":{"operation":"status"}}),
            "status",
        ),
        (
            "research",
            json!({"request":{"operation":"search","query":" cache "}}),
            "search · cache",
        ),
        (
            "research",
            json!({"operation":"status","request":{}}),
            "status",
        ),
        ("mcp__docs__find", json!({}), ""),
        ("mcp__docs__find", json!({"q":"x"}), r#"{"q":"x"}"#),
        ("no_such_tool", json!({"path":"a"}), ""),
    ] {
        assert_eq!(
            builder_tools::call_summary(tool, &arguments.to_string()),
            expected,
            "{tool} {arguments}"
        );
    }
    // Arguments that are not JSON still give a line, and a long one is cut.
    assert_eq!(builder_tools::call_summary("shell", "{\"command\":"), "");
    let long =
        builder_tools::call_summary("shell", &json!({"command":"x".repeat(500)}).to_string());
    assert_eq!(long.chars().count(), 241);
    assert!(long.ends_with('…'));
}

#[test]
fn an_approval_shows_where_and_how_a_call_acts() {
    for (tool, arguments, expected) in [
        (
            SUBAGENT_TOOL,
            json!({"description":"fix it","prompt":"do","isolation":"worktree","apply_patch":true,"background":true,"model":" fast "}),
            "subagent [worktree, apply_patch, background, model=fast] · fix it\ndo",
        ),
        (
            "edit_file",
            json!({"path":"a.rs","old":"a","new":"b","replace_all":true}),
            "edit · a.rs (every match)\n--- old\na\n+++ new\nb",
        ),
        (
            "apply_patch",
            json!({"path":"a.rs","patch":"@@ -1 +1 @@\n-a\n+b"}),
            "patch · a.rs\n@@ -1 +1 @@\n-a\n+b",
        ),
        (
            "apply_patch",
            json!({"path":"a.rs","edits":[{"old":"a","new":"b"}]}),
            "patch · a.rs (1 edits)\n[1]\n--- old\na\n+++ new\nb",
        ),
        (
            "shell_bg",
            json!({"command":"npm run dev"}),
            "shell background · npm run dev",
        ),
        ("shell_logs", json!({"id":"bg-1"}), "shell logs · bg-1"),
        (
            "shell_logs",
            json!({"id":"bg-1","tail_lines":5}),
            "shell logs · bg-1 (tail 5)",
        ),
        (
            "shell_logs",
            json!({"id":"bg-1","tail_lines":5,"wait_secs":600}),
            "shell logs · bg-1 (tail 5) (wait 600s)",
        ),
        ("shell_stop", json!({"id":"bg-1"}), "shell stop · bg-1"),
        ("read_skill", json!({"name":"release"}), "skill · release"),
        (
            "read_skill",
            json!({"name":"release","file":"steps.md"}),
            "skill · release · steps.md",
        ),
        (
            "web_fetch",
            json!({"url":"https://a.example"}),
            "web fetch · https://a.example",
        ),
        (
            "web_fetch",
            json!({"url":"https://a.example","focus":"auth"}),
            "web fetch · https://a.example (focus: auth)",
        ),
        ("web_search", json!({"query":"rust"}), "web search · rust"),
        (
            "ask_user",
            json!({"questions":[{"question":"Which?","options":["a","b"]}]}),
            "ask user · 1 question",
        ),
        (
            "lsp",
            json!({"operation":"hover","path":"a.rs","line":1,"character":2}),
            "lsp · hover · a.rs:1:2",
        ),
        (
            "lsp",
            json!({"operation":"document_symbol","path":"a.rs"}),
            "lsp · document_symbol · a.rs",
        ),
        (
            "lsp",
            json!({"operation":"workspace_symbol"}),
            "lsp · workspace_symbol",
        ),
    ] {
        assert_eq!(
            action(tool, arguments.clone()).description(),
            expected,
            "{tool} {arguments}"
        );
    }
    for (start, end, shown) in [
        (Some("3:ab"), Some("5:cd"), "edit · a.rs [3:ab..=5:cd]"),
        (Some("3:ab"), None, "edit · a.rs [3:ab]"),
        (None, Some("5:cd"), "edit · a.rs [..=5:cd]"),
    ] {
        let edit = Action::EditFile {
            path: "a.rs".into(),
            old: String::new(),
            new: "b".into(),
            replace_all: None,
            start_anchor: start.map(Into::into),
            end_anchor: end.map(Into::into),
        };
        assert_eq!(edit.description().lines().next(), Some(shown));
    }
}

#[test]
fn questions_for_the_user_are_bounded_and_answers_are_readable() {
    let question = |text: &str, options: &[&str], allow_other: bool| builder_tools::UserQuestion {
        question: text.into(),
        options: options.iter().map(|&o| o.to_owned()).collect(),
        multi_select: false,
        allow_other,
    };
    let long = "x".repeat(10_000);
    for (bad, says) in [
        (question("  ", &["a", "b"], true), "text must not be empty"),
        (question(&long, &["a", "b"], true), "exceeds"),
        (question("Q?", &[], true), "between 1 and"),
        (question("Q?", &["only"], false), "between 2 and"),
        (
            question("Q?", &["a", " "], true),
            "option 2 must not be empty",
        ),
        (question("Q?", &["a", &long], true), "option 2 exceeds"),
    ] {
        let error = builder_tools::validate_user_questions(&[bad]).unwrap_err();
        assert!(error.to_string().contains(says), "{error}");
    }
    let answer = |selected: &[&str], other: Option<&str>| builder_tools::UserQuestionAnswer {
        question: " Which? ".into(),
        selected: selected.iter().map(|&s| s.to_owned()).collect(),
        other: other.map(Into::into),
    };
    assert_eq!(
        builder_tools::format_user_answers(&[
            answer(&["a", "b"], None),
            answer(&[], Some(" neither ")),
            answer(&[], Some(" ")),
        ]),
        "User clarification answers:\
         \n1. Which?\n   Selected: a, b\
         \n2. Which?\n   Other: neither\
         \n3. Which?\n   (no selection)"
    );
}
