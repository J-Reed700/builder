//! Orthogonal, zero-LLM pre-completion stop gate evaluated before accepting
//! `ResponseOutcome::Done`.
//!
//! Operates strictly on durable, deterministic run facts (active todos,
//! workspace edits vs. subsequent verification commands, and unresolved failed
//! edits/verifications). Hard-capped at [`MAX_GATE_PASSES`] per user turn so it
//! can never loop indefinitely, and completely transparent on read-only Q&A
//! turns (zero edits, zero pending todos, zero failed verifications).

use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role},
    todo::List as TodoList,
};
use builder_tools::Action;
use std::collections::{HashMap, HashSet};

/// Hard cap on pre-completion gate interventions per user turn so the loop can
/// never cycle indefinitely if a blocker genuinely prevents verification.
pub const MAX_GATE_PASSES: usize = 2;

/// Outcome of evaluating [`CompletionGatePolicy`] before accepting a plain-text
/// final assistant response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    /// Run facts show no demonstrably unfinished or unverified work (or the
    /// per-turn intervention cap has been reached).
    Allow,
    /// Deterministic state indicates unfinished or unverified work; carries a
    /// concise factual status receipt for the next round's `RuntimeBlock`.
    Block(String),
}

/// Deterministic facts collected over the active user turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompletionGateFacts {
    /// Count of `pending` or `in_progress` items remaining in the active todo list.
    pub pending_todos: usize,
    /// Workspace files changed (`ToolOutcome::Changed`) in this turn with no
    /// subsequent passing verification command or research check.
    pub unverified_edits: Vec<String>,
    /// Files whose latest edit attempt in this turn ended in `ToolOutcome::Failed`.
    pub unresolved_failed_edits: Vec<String>,
    /// The file (or tool, when it names none) of the latest change the planner
    /// handed to the implementer in this turn, while no file has changed since:
    /// the refusal that hands a change over writes nothing, so the change is
    /// still to be made. The implementer may well make it in another file.
    pub unmade_handoff: Option<String>,
    /// Verification commands or research checks that failed in this turn with no
    /// subsequent passing verification.
    pub unresolved_failed_verifications: Vec<String>,
}

impl CompletionGateFacts {
    pub fn is_clean(&self) -> bool {
        self.pending_todos == 0
            && self.unverified_edits.is_empty()
            && self.unresolved_failed_edits.is_empty()
            && self.unmade_handoff.is_none()
            && self.unresolved_failed_verifications.is_empty()
    }
}

/// Pure, composable pre-completion stop-gate policy.
pub struct CompletionGatePolicy;

impl CompletionGatePolicy {
    /// Collect deterministic facts from the active user turn (everything after
    /// the latest real `Role::User` message).
    ///
    /// When `check_todos` is true, pending `todo_write` items are scoped
    /// strictly to todos created or updated within this active turn (never
    /// stale prior-turn lists). Denied or uncertain calls are excluded strictly
    /// by stored [`ToolOutcome::Denied`] / [`ToolOutcome::Uncertain`].
    pub fn collect_facts(
        history: &[Message],
        outcomes: &HashMap<String, ToolOutcome>,
        check_todos: bool,
    ) -> CompletionGateFacts {
        let turn_start = history
            .iter()
            .rposition(|m| {
                m.role == Role::User
                    && !m
                        .content
                        .as_deref()
                        .is_some_and(builder_core::domain::markers::is_runtime_synthesized)
            })
            .map_or(0, |idx| idx + 1);
        let slice = &history[turn_start..];
        let pending_todos = if check_todos {
            TodoList::latest(slice, outcomes)
                .map_or(0, |list| list.items.len().saturating_sub(list.completed()))
        } else {
            0
        };
        let results: HashMap<&str, &str> = slice
            .iter()
            .filter(|m| m.role == Role::Tool)
            .filter_map(|m| {
                Some((
                    m.tool_call_id.as_deref()?,
                    m.content.as_deref().unwrap_or_default(),
                ))
            })
            .collect();

        let mut last_pass_verify_pos: Option<usize> = None;
        let mut changed_files: Vec<(usize, String)> = Vec::new();
        let mut latest_edit_state: HashMap<String, (usize, bool)> = HashMap::new();
        let mut failed_verifications: Vec<(usize, String)> = Vec::new();
        let mut unmade_handoff: Option<String> = None;

        let mut seq = 0usize;
        for message in slice {
            for call in &message.tool_calls {
                seq += 1;
                let Some(&outcome) = outcomes.get(&call.id) else {
                    continue;
                };
                if matches!(outcome, ToolOutcome::Denied | ToolOutcome::Uncertain) {
                    continue;
                }
                let result = results.get(call.id.as_str()).copied();
                let Ok(action) = Action::from_call(call) else {
                    continue;
                };
                if super::completion::is_mechanical_refusal(outcome, result) {
                    if result.is_some_and(super::hands_change_off) {
                        unmade_handoff = Some(
                            action
                                .target_path()
                                .map(super::micro_compact::normalize_tool_path)
                                .filter(|path| !path.is_empty())
                                .unwrap_or_else(|| call.function.name.clone()),
                        );
                    }
                    continue;
                }
                if outcome == ToolOutcome::Changed {
                    unmade_handoff = None;
                }
                if action.is_file_mutation() {
                    let path = action
                        .target_path()
                        .map(super::micro_compact::normalize_tool_path)
                        .unwrap_or_default();
                    match outcome {
                        ToolOutcome::Changed if !path.is_empty() => {
                            if is_verifiable_code_path(&path) {
                                changed_files.push((seq, path.clone()));
                            }
                            latest_edit_state.insert(path, (seq, true));
                        }
                        ToolOutcome::Failed if !path.is_empty() => {
                            latest_edit_state.insert(path, (seq, false));
                        }
                        _ => {}
                    }
                    continue;
                }
                if matches!(
                    &action,
                    Action::Research {
                        request: builder_core::domain::research::Request::CandidateApply { .. }
                    }
                ) && outcome == ToolOutcome::Changed
                {
                    changed_files.push((seq, "candidate patch".to_owned()));
                    continue;
                }
                if let Some(status) = classify_verification(&action, outcome, result) {
                    match status {
                        VerificationStatus::Passed => {
                            last_pass_verify_pos = Some(seq);
                        }
                        VerificationStatus::Failed(label) => {
                            failed_verifications.push((seq, label));
                        }
                    }
                }
            }
        }

        let mut seen_unverified = HashSet::new();
        let unverified_edits: Vec<String> = changed_files
            .into_iter()
            .filter(|(pos, _)| last_pass_verify_pos.is_none_or(|pass| *pos > pass))
            .filter_map(|(_, path)| seen_unverified.insert(path.clone()).then_some(path))
            .collect();

        let mut failed_edits: Vec<(usize, String)> = latest_edit_state
            .into_iter()
            .filter_map(|(path, (pos, ok))| (!ok).then_some((pos, path)))
            .collect();
        failed_edits.sort_by_key(|(pos, _)| *pos);
        let unresolved_failed_edits: Vec<String> =
            failed_edits.into_iter().map(|(_, path)| path).collect();

        let mut seen_failed_verify = HashSet::new();
        let unresolved_failed_verifications: Vec<String> = failed_verifications
            .into_iter()
            .filter(|(pos, _)| last_pass_verify_pos.is_none_or(|pass| *pos > pass))
            .filter_map(|(_, label)| seen_failed_verify.insert(label.clone()).then_some(label))
            .collect();

        CompletionGateFacts {
            pending_todos,
            unverified_edits,
            unresolved_failed_edits,
            unmade_handoff,
            unresolved_failed_verifications,
        }
    }

    /// Evaluate whether the agent may conclude its turn now.
    pub fn evaluate(
        history: &[Message],
        outcomes: &HashMap<String, ToolOutcome>,
        check_todos: bool,
        passes_used: usize,
    ) -> GateDecision {
        if passes_used >= MAX_GATE_PASSES {
            return GateDecision::Allow;
        }
        let facts = Self::collect_facts(history, outcomes, check_todos);
        if facts.is_clean() {
            return GateDecision::Allow;
        }
        GateDecision::Block(format_receipt(&facts, passes_used + 1))
    }
}

enum VerificationStatus {
    Passed,
    Failed(String),
}

fn classify_verification(
    action: &Action,
    outcome: ToolOutcome,
    result_text: Option<&str>,
) -> Option<VerificationStatus> {
    match action {
        Action::Research { request } if request.is_verification() => {
            if outcome == ToolOutcome::Failed {
                return Some(VerificationStatus::Failed(format!(
                    "research {}",
                    request.operation()
                )));
            }
            if outcome != ToolOutcome::Succeeded {
                return None;
            }
            let failed_payload = result_text
                .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
                .is_some_and(|v| v["passed"] == false || v["verdict"] == "needs_work");
            if failed_payload {
                Some(VerificationStatus::Failed(format!(
                    "research {}",
                    request.operation()
                )))
            } else {
                Some(VerificationStatus::Passed)
            }
        }
        Action::Shell { command, .. } if is_verification_shell_command(command) => match outcome {
            ToolOutcome::Succeeded => Some(VerificationStatus::Passed),
            ToolOutcome::Failed => {
                let first_line = command.lines().next().unwrap_or(command).trim();
                let clipped = builder_core::text::clip_marked(first_line, 80, "...").into_owned();
                Some(VerificationStatus::Failed(clipped))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Recognize standard verification/test/typecheck/lint shell invocations using
/// exact tokenized word matching across Rust, Python, JS/TS, Go, .NET, Java,
/// C/C++, Ruby, Elixir, and Zig. Plain formatters and plain builds (`cargo fmt`,
/// `cargo build`, `make build`) do not count as verification.
pub fn is_verification_shell_command(command: &str) -> bool {
    for segment in split_shell_segments(command) {
        let tokens: Vec<&str> = segment
            .split_whitespace()
            .skip_while(|tok| is_env_assignment(tok) || *tok == "env")
            .collect();
        let Some(&first) = tokens.first() else {
            continue;
        };
        let bin = first.rsplit('/').next().unwrap_or(first);
        let second = tokens.get(1).copied().unwrap_or("");
        let third = tokens.get(2).copied().unwrap_or("");
        let is_verify = match bin {
            "cargo" => {
                // Support optional `+toolchain` selector (e.g. `cargo +nightly test`).
                let subcmd = if second.starts_with('+') {
                    third
                } else {
                    second
                };
                matches!(subcmd, "test" | "check" | "clippy" | "nextest")
            }
            "pytest" | "py.test" | "unittest" | "vitest" | "jest" | "mocha" | "ctest" | "rspec"
            | "tsc" | "mypy" | "pyright" | "basedpyright" | "eslint" | "flake8" | "run_tests"
            | "run-tests" => true,
            "python" | "python3" | "py" => {
                second == "-m" && matches!(third, "pytest" | "unittest" | "mypy" | "py_compile")
            }
            "uv" | "poetry" => {
                second == "run"
                    && matches!(
                        third,
                        "pytest" | "unittest" | "mypy" | "ruff" | "pyright" | "basedpyright"
                    )
            }
            "bundle" => {
                second == "exec"
                    && (third == "rspec"
                        || (third == "rake" && tokens.get(3).copied() == Some("test")))
            }
            "dotnet" => second == "test",
            "npm" | "pnpm" | "yarn" | "bun" => {
                matches!(second, "test" | "check" | "lint" | "typecheck")
                    || (second == "run" && matches!(third, "test" | "check" | "lint" | "typecheck"))
            }
            "npx" => matches!(second, "vitest" | "jest" | "tsc" | "eslint"),
            "go" => matches!(second, "test" | "vet"),
            "make" | "just" => matches!(second, "test" | "check" | "lint" | "verify"),
            "mvn" | "gradle" | "gradlew" => matches!(second, "test" | "check" | "verify"),
            "mix" | "zig" => matches!(second, "test" | "check"),
            "ruff" => second == "check",
            _ => false,
        };
        if is_verify {
            return true;
        }
    }
    false
}

fn split_shell_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let bytes = command.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b';' | b'\n' if !in_single && !in_double => {
                segments.push(&command[start..i]);
                start = i + 1;
            }
            b'&' if !in_single && !in_double && bytes.get(i + 1) == Some(&b'&') => {
                segments.push(&command[start..i]);
                i += 1;
                start = i + 1;
            }
            b'|' if !in_single && !in_double => {
                segments.push(&command[start..i]);
                if bytes.get(i + 1) == Some(&b'|') {
                    i += 1;
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < command.len() {
        segments.push(&command[start..]);
    }
    segments
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
}

fn format_receipt(facts: &CompletionGateFacts, pass: usize) -> String {
    let mut lines = vec![format!(
        "[Completion gate check {pass}/{MAX_GATE_PASSES}] Durable run state still has open items before finishing:"
    )];
    if facts.pending_todos > 0 {
        lines.push(format!(
            "- Todo list: {} pending/in-progress item{} remain. Complete them or update todo_write before finishing.",
            facts.pending_todos,
            if facts.pending_todos == 1 { "" } else { "s" }
        ));
    }
    if !facts.unverified_edits.is_empty() {
        lines.push(format!(
            "- Unverified edits: {} modified with no subsequent passing verification command (e.g. test/check/build).",
            facts.unverified_edits.join(", ")
        ));
    }
    if !facts.unresolved_failed_edits.is_empty() {
        lines.push(format!(
            "- Failed edits still unresolved: {}.",
            facts.unresolved_failed_edits.join(", ")
        ));
    }
    if let Some(target) = &facts.unmade_handoff {
        lines.push(format!(
            "- A file change handed to the implementer was not made: {target}."
        ));
    }
    if !facts.unresolved_failed_verifications.is_empty() {
        lines.push(format!(
            "- Failed verification still unresolved: {}.",
            facts.unresolved_failed_verifications.join(", ")
        ));
    }
    lines.push(
        "Resolve the open items with tools, or if genuinely blocked explain the exact blocker."
            .to_owned(),
    );
    lines.join("\n")
}

/// Whether a mutated workspace path is a source, script, or build/config file
/// whose correctness warrants post-edit verification (as opposed to plain-text
/// or markdown prose notes like `NOTES.md` or `result.txt`).
pub fn is_verifiable_code_path(path: &str) -> bool {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    if matches!(
        file_name,
        "Cargo.toml"
            | "package.json"
            | "pyproject.toml"
            | "setup.py"
            | "go.mod"
            | "Makefile"
            | "GNUmakefile"
            | "CMakeLists.txt"
            | "Dockerfile"
            | "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "tsconfig.json"
            | "Justfile"
            | "justfile"
    ) {
        return true;
    }
    let Some((_, ext)) = file_name.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "py"
            | "pyi"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "mts"
            | "cts"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "c"
            | "cc"
            | "cpp"
            | "cxx"
            | "h"
            | "hh"
            | "hpp"
            | "cs"
            | "fs"
            | "rb"
            | "php"
            | "swift"
            | "scala"
            | "zig"
            | "sh"
            | "bash"
            | "zsh"
            | "sql"
            | "csproj"
            | "sln"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::{Function, ToolCall};
    use serde_json::json;

    fn call_msg(id: &str, name: &str, args: serde_json::Value) -> Message {
        let mut msg = Message::text(Role::Assistant, "");
        msg.tool_calls.push(ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: args.to_string(),
            },
        });
        msg
    }

    #[test]
    fn read_only_qa_turn_passes_straight_through() {
        let history = vec![
            Message::text(Role::User, "What does main.rs do?"),
            call_msg("r1", "read_file", json!({"path": "src/main.rs"})),
            Message::tool("r1", "fn main() {}".into()),
        ];
        let outcomes = HashMap::from([("r1".into(), ToolOutcome::Succeeded)]);
        assert_eq!(
            CompletionGatePolicy::evaluate(&history, &outcomes, true, 0),
            GateDecision::Allow
        );
    }

    #[test]
    fn blocks_on_current_turn_todos_unverified_edits_and_failed_verifications() {
        let history = vec![
            Message::text(Role::User, "Fix the parser"),
            call_msg(
                "td1",
                "todo_write",
                json!({"todos": [
                    {"content": "edit parser", "status": "completed"},
                    {"content": "run tests", "status": "in_progress"}
                ]}),
            ),
            Message::tool("td1", "ok".into()),
            call_msg(
                "e1",
                "edit_file",
                json!({"path": "src/parser.rs", "old": "a", "new": "b"}),
            ),
            Message::tool("e1", "Wrote 10 bytes".into()),
        ];
        let outcomes = HashMap::from([
            ("td1".into(), ToolOutcome::Succeeded),
            ("e1".into(), ToolOutcome::Changed),
        ]);

        // Unverified edit + pending current-turn todo -> Block.
        let decision = CompletionGatePolicy::evaluate(&history, &outcomes, true, 0);
        let GateDecision::Block(receipt) = decision else {
            panic!("expected Block, got {decision:?}");
        };
        assert!(receipt.contains("1 pending/in-progress item"), "{receipt}");
        assert!(receipt.contains("src/parser.rs"), "{receipt}");

        // Hard-capped at MAX_GATE_PASSES.
        assert_eq!(
            CompletionGatePolicy::evaluate(&history, &outcomes, true, MAX_GATE_PASSES),
            GateDecision::Allow
        );

        // Passing verification clears unverified edits; completing todos clears todos.
        let mut verified_history = history;
        verified_history.push(call_msg(
            "t1",
            "shell",
            json!({"command": "CARGO_BUILD_JOBS=6 cargo test"}),
        ));
        verified_history.push(Message::tool("t1", "ok".into()));
        verified_history.push(call_msg(
            "td2",
            "todo_write",
            json!({"todos": [
                {"content": "edit parser", "status": "completed"},
                {"content": "run tests", "status": "completed"}
            ]}),
        ));
        verified_history.push(Message::tool("td2", "ok".into()));
        let mut verified_outcomes = outcomes;
        verified_outcomes.insert("t1".into(), ToolOutcome::Succeeded);
        verified_outcomes.insert("td2".into(), ToolOutcome::Succeeded);
        assert_eq!(
            CompletionGatePolicy::evaluate(&verified_history, &verified_outcomes, true, 0),
            GateDecision::Allow
        );

        // Failed verification blocks until a later verification passes.
        verified_outcomes.insert("t1".into(), ToolOutcome::Failed);
        let GateDecision::Block(failed_receipt) =
            CompletionGatePolicy::evaluate(&verified_history, &verified_outcomes, true, 0)
        else {
            panic!("expected failed verification block");
        };
        assert!(
            failed_receipt.contains("Failed verification still unresolved"),
            "{failed_receipt}"
        );
    }

    #[test]
    fn stale_prior_turn_todos_and_denied_calls_do_not_block_current_turn() {
        let history = vec![
            Message::text(Role::User, "Turn 1"),
            call_msg(
                "td_old",
                "todo_write",
                json!({"todos": [{"content": "stale task", "status": "pending"}]}),
            ),
            Message::tool("td_old", "ok".into()),
            Message::text(Role::Assistant, "done with turn 1"),
            Message::text(Role::User, "Turn 2: read-only question"),
            call_msg(
                "denied_edit",
                "edit_file",
                json!({"path": "src/main.rs", "old": "a", "new": "b"}),
            ),
            // Stored ToolOutcome::Denied governs — output text is irrelevant.
            Message::tool("denied_edit", "custom refusal without magic prefix".into()),
        ];
        let outcomes = HashMap::from([
            ("td_old".into(), ToolOutcome::Succeeded),
            ("denied_edit".into(), ToolOutcome::Denied),
        ]);
        assert_eq!(
            CompletionGatePolicy::evaluate(&history, &outcomes, true, 0),
            GateDecision::Allow
        );

        // Even if a Failed tool output happens to quote "DENIED:", its stored
        // ToolOutcome::Failed still counts (never suppressed by substring text).
        let mut failed_outcomes = outcomes;
        failed_outcomes.insert("denied_edit".into(), ToolOutcome::Failed);
        let mut history_with_quoted_text = history;
        history_with_quoted_text.last_mut().unwrap().content =
            Some("error matching line: \"DENIED: invalid token\"".into());
        assert!(matches!(
            CompletionGatePolicy::evaluate(&history_with_quoted_text, &failed_outcomes, true, 0),
            GateDecision::Block(_)
        ));
    }

    #[test]
    fn recognizes_polyglot_verification_shell_commands_by_exact_tokens() {
        for cmd in [
            "cargo test --workspace",
            "cargo +nightly test --lib",
            "CARGO_BUILD_JOBS=6 cargo clippy -- -D warnings",
            "cargo check",
            "cd repo && pytest -q",
            "poetry run pytest",
            "uv run pytest -q",
            "python3 -m unittest discover",
            "python -m pytest",
            "bundle exec rspec",
            "bundle exec rake test",
            "dotnet test",
            "npm test",
            "pnpm run typecheck",
            "npx vitest run",
            "go test ./...",
            "make test",
            "jest",
            "./run_tests",
            "./gradlew test",
        ] {
            assert!(is_verification_shell_command(cmd), "expected verify: {cmd}");
        }
        for cmd in [
            "ls -la",
            "git status",
            "cat src/main.rs",
            "echo hello",
            "python latest.py",
            "python3 contest.py",
            "cargo fmt --check",
            "cargo build --release",
            "make build",
            "go build ./...",
            "dotnet build",
            "npm run build",
        ] {
            assert!(
                !is_verification_shell_command(cmd),
                "expected non-verify: {cmd}"
            );
        }
    }

    #[test]
    fn prose_notes_do_not_trigger_unverified_edit_gate_while_code_files_do() {
        let history = vec![
            Message::text(Role::User, "write a summary to NOTES.md"),
            call_msg(
                "w1",
                "write_file",
                json!({"path": "NOTES.md", "content": "summary\n"}),
            ),
            Message::tool("w1", "Wrote 8 bytes".into()),
        ];
        let outcomes = HashMap::from([("w1".into(), ToolOutcome::Changed)]);
        assert_eq!(
            CompletionGatePolicy::evaluate(&history, &outcomes, true, 0),
            GateDecision::Allow
        );
        assert!(is_verifiable_code_path("src/lib.rs"));
        assert!(is_verifiable_code_path("Cargo.toml"));
        assert!(!is_verifiable_code_path("result.txt"));
        assert!(!is_verifiable_code_path("README.md"));
    }

    #[test]
    fn a_change_handed_to_the_implementer_holds_the_turn_until_a_file_changes() {
        let mut history = vec![
            Message::text(Role::User, "Fix it"),
            call_msg(
                "handoff",
                "edit_file",
                json!({"path": "src/lib.rs", "old": "a", "new": "b"}),
            ),
            Message::tool(
                "handoff",
                crate::agent::IMPLEMENTATION_HANDOFF_REFUSAL.into(),
            ),
        ];
        let mut outcomes = HashMap::from([("handoff".to_owned(), ToolOutcome::Failed)]);

        // The implementer only answered: nothing was written.
        let facts = CompletionGatePolicy::collect_facts(&history, &outcomes, true);
        assert_eq!(facts.unmade_handoff.as_deref(), Some("src/lib.rs"));
        let GateDecision::Block(receipt) =
            CompletionGatePolicy::evaluate(&history, &outcomes, true, 0)
        else {
            panic!("a turn must not end with the handed-off change unmade");
        };
        assert!(
            receipt.contains("handed to the implementer was not made: src/lib.rs"),
            "{receipt}"
        );

        // It makes the change, in the file it judged right.
        history.push(call_msg(
            "made",
            "edit_file",
            json!({"path": "docs/notes.md", "old": "a", "new": "b"}),
        ));
        history.push(Message::tool("made", "Edited".into()));
        outcomes.insert("made".to_owned(), ToolOutcome::Changed);
        assert_eq!(
            CompletionGatePolicy::evaluate(&history, &outcomes, true, 0),
            GateDecision::Allow
        );
    }

    #[test]
    fn mechanical_followup_plan_and_review_refusals_do_not_trigger_completion_gate() {
        use crate::agent::{
            IMPLEMENTATION_HANDOFF_FOLLOWUP, PLAN_MODE_REFUSAL, REVIEW_MODE_WRITE_REFUSAL,
        };

        let history = vec![
            Message::text(Role::User, "Implement and review the fix"),
            call_msg("handoff_test", "shell", json!({"command": "cargo test"})),
            Message::tool("handoff_test", IMPLEMENTATION_HANDOFF_FOLLOWUP.into()),
            call_msg(
                "review_write",
                "write_file",
                json!({"path": "src/other.rs", "content": "fn x() {}\n"}),
            ),
            Message::tool("review_write", REVIEW_MODE_WRITE_REFUSAL.into()),
            call_msg(
                "plan_edit",
                "edit_file",
                json!({"path": "src/plan.rs", "old": "a", "new": "b"}),
            ),
            Message::tool("plan_edit", PLAN_MODE_REFUSAL.into()),
        ];
        let outcomes = HashMap::from([
            ("handoff_test".into(), ToolOutcome::Failed),
            ("review_write".into(), ToolOutcome::Failed),
            ("plan_edit".into(), ToolOutcome::Failed),
        ]);

        let facts = CompletionGatePolicy::collect_facts(&history, &outcomes, true);
        assert!(facts.is_clean(), "expected clean facts, got {facts:?}");
        assert_eq!(
            CompletionGatePolicy::evaluate(&history, &outcomes, true, 0),
            GateDecision::Allow
        );

        // A genuine edit failure on the same turn still blocks completion.
        let mut with_real_failure = history;
        with_real_failure.push(call_msg(
            "real_fail",
            "edit_file",
            json!({"path": "src/real.rs", "old": "missing", "new": "fixed"}),
        ));
        with_real_failure.push(Message::tool(
            "real_fail",
            "ERROR: old text not found".into(),
        ));
        let mut outcomes_with_fail = outcomes;
        outcomes_with_fail.insert("real_fail".into(), ToolOutcome::Failed);
        let facts =
            CompletionGatePolicy::collect_facts(&with_real_failure, &outcomes_with_fail, true);
        assert_eq!(facts.unresolved_failed_edits, vec!["src/real.rs"]);
        assert!(matches!(
            CompletionGatePolicy::evaluate(&with_real_failure, &outcomes_with_fail, true, 0),
            GateDecision::Block(_)
        ));
    }
}
