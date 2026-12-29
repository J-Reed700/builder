use crate::{code::semantic::LspOperation, security::redact, workspace::FileEdit};
use anyhow::{Result, ensure};
use builder_core::domain::protocol::ToolCall;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

fn default_allow_other() -> bool {
    true
}

/// One structured clarification question posed to the user by `ask_user`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserQuestion {
    pub question: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default = "default_allow_other")]
    pub allow_other: bool,
}

/// The user's structured answer to one [`UserQuestion`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct UserQuestionAnswer {
    pub question: String,
    pub selected: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
}

/// Validate a batch of `ask_user` questions (1–4 questions, bounded non-empty
/// prompt text and options).
pub fn validate_user_questions(questions: &[UserQuestion]) -> Result<()> {
    ensure!(
        !questions.is_empty() && questions.len() <= MAX_USER_QUESTIONS,
        "ask_user accepts between 1 and {MAX_USER_QUESTIONS} questions (got {})",
        questions.len()
    );
    for (idx, q) in questions.iter().enumerate() {
        let num = idx + 1;
        let text = q.question.trim();
        ensure!(!text.is_empty(), "Question {num} text must not be empty");
        ensure!(
            text.chars().count() <= MAX_USER_QUESTION_CHARS,
            "Question {num} exceeds {MAX_USER_QUESTION_CHARS} characters"
        );
        let min_opts = if q.allow_other { 1 } else { 2 };
        ensure!(
            q.options.len() >= min_opts && q.options.len() <= MAX_USER_QUESTION_OPTIONS,
            "Question {num} must provide between {min_opts} and {MAX_USER_QUESTION_OPTIONS} options"
        );
        for (opt_idx, opt) in q.options.iter().enumerate() {
            let trimmed = opt.trim();
            ensure!(
                !trimmed.is_empty(),
                "Question {num} option {} must not be empty",
                opt_idx + 1
            );
            ensure!(
                trimmed.chars().count() <= MAX_USER_OPTION_CHARS,
                "Question {num} option {} exceeds {MAX_USER_OPTION_CHARS} characters",
                opt_idx + 1
            );
        }
    }
    Ok(())
}

/// Format structured user answers for the model, with mechanical secret redaction.
pub fn format_user_answers(answers: &[UserQuestionAnswer]) -> String {
    let mut out = String::from("User clarification answers:");
    for (idx, ans) in answers.iter().enumerate() {
        out.push_str(&format!("\n{}. {}", idx + 1, ans.question.trim()));
        if !ans.selected.is_empty() {
            out.push_str(&format!("\n   Selected: {}", ans.selected.join(", ")));
        }
        if let Some(other) = ans
            .other
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push_str(&format!("\n   Other: {other}"));
        }
        if ans.selected.is_empty() && ans.other.as_deref().is_none_or(|s| s.trim().is_empty()) {
            out.push_str("\n   (no selection)");
        }
    }
    redact::redact_secrets(&out).into_owned()
}

/// A tool call as the runtime carries it out. Every tool's schema says
/// `additionalProperties: false`, and so does parsing: an argument the tool
/// does not take is an error naming the ones it does, never silently
/// dropped (a `read_file` given `offset` would otherwise read from the top).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Action {
    Research {
        request: builder_core::domain::research::Request,
    },
    ListFiles {
        /// Also read as `path`, the name `read_file` gives it.
        #[serde(default, alias = "path")]
        glob: Option<String>,
    },
    ReadFile {
        path: String,
        #[serde(default)]
        start_line: Option<usize>,
        #[serde(default)]
        end_line: Option<usize>,
        #[serde(default)]
        hashline: bool,
    },
    Search {
        query: String,
        /// Also read as `path`, the name `read_file` gives it.
        #[serde(default, alias = "path")]
        glob: Option<String>,
        #[serde(default)]
        regex: bool,
        #[serde(default)]
        case_insensitive: bool,
        #[serde(default)]
        context_lines: usize,
    },
    CodeSearch {
        query: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    WriteFile {
        path: String,
        content: String,
    },
    EditFile {
        path: String,
        /// Also read as `old_text` or `old_string`, the names other tools
        /// and agents give it. May be omitted when `start_anchor` / `end_anchor`
        /// identify the target line range.
        #[serde(default, alias = "old_text", alias = "old_string")]
        old: String,
        /// Also read as `new_text` (`apply_patch`'s name) or `new_string`.
        #[serde(alias = "new_text", alias = "new_string")]
        new: String,
        #[serde(default)]
        replace_all: Option<bool>,
        #[serde(default)]
        start_anchor: Option<String>,
        #[serde(default)]
        end_anchor: Option<String>,
    },
    /// Its edits and `apply_patch`'s are the same [`FileEdit`]: by text or
    /// by line, whichever the model sends (see [`place_edits`]).
    MultiEdit {
        path: String,
        edits: Vec<FileEdit>,
    },
    ApplyPatch {
        path: String,
        #[serde(default)]
        patch: Option<String>,
        #[serde(default)]
        edits: Option<Vec<FileEdit>>,
    },
    MemorySearch {
        query: String,
    },
    MemoryGet {
        key: String,
        #[serde(default)]
        revision: Option<i64>,
    },
    MemoryUpsert {
        key: String,
        text: String,
        expected_revision: i64,
        evidence_call_ids: Vec<String>,
    },
    MemoryForget {
        key: String,
        expected_revision: i64,
    },
    TodoWrite {
        todos: builder_core::domain::todo::List,
    },
    Subagent {
        description: String,
        prompt: String,
        #[serde(default, deserialize_with = "deserialize_subagent_isolation")]
        isolation: Option<String>,
        #[serde(default)]
        apply_patch: bool,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        background: Option<bool>,
    },
    Shell {
        command: String,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    ShellBg {
        command: String,
    },
    ShellLogs {
        id: String,
        #[serde(default)]
        tail_lines: Option<usize>,
        /// Wait this long for the job to finish before reading its logs.
        #[serde(default)]
        wait_secs: Option<u64>,
    },
    ShellStop {
        id: String,
    },
    ReadSkill {
        name: String,
        #[serde(default)]
        file: Option<String>,
    },
    /// The report a `/review` ends with. Entries stay JSON so the runtime can
    /// name each malformed one instead of refusing the whole call.
    ReviewReport {
        #[serde(default)]
        summary: String,
        #[serde(default)]
        items: Vec<Value>,
        #[serde(default)]
        findings: Vec<Value>,
    },
    PhaseHandoff {
        outcome: PhaseHandoffOutcome,
        summary: String,
    },
    WebFetch {
        url: String,
        #[serde(default)]
        max_bytes: Option<usize>,
        #[serde(default)]
        focus: Option<String>,
    },
    WebSearch {
        query: String,
        #[serde(default)]
        max_results: Option<usize>,
        #[serde(default)]
        domains: Option<Vec<String>>,
    },
    AskUser {
        questions: Vec<UserQuestion>,
    },
    Lsp {
        operation: LspOperation,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        line: Option<usize>,
        #[serde(default)]
        character: Option<usize>,
        #[serde(default)]
        query: Option<String>,
    },
    McpTool {
        name: String,
        arguments: Value,
    },
}

/// Each edit as the approval prompt shows it: where it applies, then the
/// old text (when given) and the new.
fn describe_edits(edits: &[FileEdit]) -> String {
    let mut text = String::new();
    for (index, edit) in edits.iter().enumerate() {
        let lines = match edit.line_range() {
            Some((start, end)) if start != end => format!(" lines {start}–{end}"),
            Some((line, _)) => format!(" line {line}"),
            None => String::new(),
        };
        let all = if edit.replace_all {
            " (every match)"
        } else {
            ""
        };
        text.push_str(&format!("\n[{}]{lines}{all}", index + 1));
        if let Some(old) = &edit.old {
            text.push_str(&format!("\n--- old\n{old}"));
        }
        text.push_str(&format!("\n+++ new\n{}", edit.new));
    }
    text
}

/// Outcome signaled by the model when calling `phase_handoff` during an
/// automated `/plan execute --auto` Implement <-> Review workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseHandoffOutcome {
    ReadyForReview,
    Approved,
    NeedsChanges,
    Blocked,
}

impl PhaseHandoffOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadyForReview => "ready_for_review",
            Self::Approved => "approved",
            Self::NeedsChanges => "needs_changes",
            Self::Blocked => "blocked",
        }
    }
}

pub const MAX_EDITS: usize = crate::MAX_PATCH_EDITS;
pub const SUBAGENT_TOOL: &str = "subagent";
/// The tool a `/review` ends with, offered only during one.
pub const REVIEW_TOOL: &str = "review_report";
pub const PHASE_HANDOFF_TOOL: &str = "phase_handoff";
pub const ASK_USER_TOOL: &str = "ask_user";

/// Every built-in tool, whether or not a session offers it. An MCP server's
/// tools are named `mcp__<server>__<tool>`.
pub const TOOL_NAMES: [&str; 26] = [
    "research",
    "list_files",
    "read_file",
    "search",
    "code_search",
    "write_file",
    "edit_file",
    "multi_edit",
    "apply_patch",
    "memory_search",
    "memory_get",
    "memory_upsert",
    "memory_forget",
    builder_core::domain::todo::TOOL,
    SUBAGENT_TOOL,
    "shell",
    "shell_bg",
    "shell_logs",
    "shell_stop",
    "read_skill",
    REVIEW_TOOL,
    PHASE_HANDOFF_TOOL,
    "web_fetch",
    "web_search",
    ASK_USER_TOOL,
    "lsp",
];
pub const MAX_USER_QUESTIONS: usize = 4;
pub const MAX_USER_QUESTION_OPTIONS: usize = 10;
const MAX_USER_QUESTION_CHARS: usize = 500;
const MAX_USER_OPTION_CHARS: usize = 200;
/// First header field of a subagent result that carries its gathered
/// evidence because the model did not write a report.
pub const SUBAGENT_EVIDENCE: &str = "Subagent evidence";
pub const SUBAGENT_DESCRIPTION_BYTES: usize = 80;
pub const SUBAGENT_PROMPT_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    Read,
    Write,
    Execute,
}

/// `research` takes its operation inside `request`. One given beside
/// `request` instead names the operation all the same, and is moved in (a
/// request that names its own keeps it, and the stray one is refused as any
/// unknown argument is). A request that names none is refused with where it
/// goes, which serde's "missing field" does not say.
fn place_research_operation(arguments: &mut Value) -> Result<()> {
    let Some(object) = arguments.as_object_mut() else {
        return Ok(());
    };
    let named = |object: &serde_json::Map<String, Value>| {
        object
            .get("request")
            .and_then(Value::as_object)
            .map(|request| request.contains_key("operation"))
    };
    if named(object) == Some(false)
        && let Some(operation) = object.remove("operation")
        && let Some(Value::Object(request)) = object.get_mut("request")
    {
        request.insert("operation".into(), operation);
    }
    anyhow::ensure!(
        named(object) != Some(false),
        "research request needs \"operation\" inside request, naming the operation: {{\"request\":{{\"operation\":\"verify\",\"criterion\":...}}}}"
    );
    Ok(())
}

/// The argument names a [`FileEdit`] reads.
const EDIT_FIELDS: [&str; 12] = [
    "start_line",
    "end_line",
    "start_anchor",
    "end_anchor",
    "old",
    "old_text",
    "old_string",
    "expected_old",
    "new",
    "new_text",
    "new_string",
    "replace_all",
];

/// `multi_edit` and `apply_patch` take a list of edits of one file. The
/// shapes models send instead are read as that list:
///
/// * one edit's fields beside `path` (as `edit_file` takes them), or a lone
///   edit object as `edits`, is a list of one;
/// * a `path` inside each edit is the call's path: it fills a missing one,
///   and is dropped when it names the same file. Edits naming different
///   files are refused, since one call writes one file.
/// * an empty `patch` or `edits` beside the other is left out.
fn place_edits(tool: &str, arguments: &mut Value) -> Result<()> {
    let Some(object) = arguments.as_object_mut() else {
        return Ok(());
    };
    let empty = |value: Option<&Value>| match value {
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Null) => true,
        _ => false,
    };
    for (key, other) in [("patch", "edits"), ("edits", "patch")] {
        if object.contains_key(other) && empty(object.get(key)) && !empty(object.get(other)) {
            object.remove(key);
        }
    }
    if let Some(Value::Object(_)) = object.get("edits") {
        let edit = object.remove("edits").unwrap_or_default();
        object.insert("edits".into(), Value::Array(vec![edit]));
    }
    if !object.contains_key("edits") && !object.contains_key("patch") {
        let edit: serde_json::Map<String, Value> = EDIT_FIELDS
            .iter()
            .filter_map(|key| object.remove(*key).map(|value| ((*key).to_owned(), value)))
            .collect();
        if !edit.is_empty() {
            object.insert("edits".into(), Value::Array(vec![Value::Object(edit)]));
        }
    }
    let Some(Value::Array(edits)) = object.get_mut("edits") else {
        return Ok(());
    };
    let mut named: Vec<(usize, String)> = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        if let Some(raw_path) = edit.get("path") {
            let Some(path) = raw_path.as_str() else {
                anyhow::bail!("{tool} edit {} has a non-string `path`", index + 1);
            };
            named.push((index, path.to_owned()));
        }
    }
    if named.is_empty() {
        return Ok(());
    }
    for edit in edits.iter_mut() {
        if let Some(edit) = edit.as_object_mut() {
            edit.remove("path");
        }
    }
    let path = match object.get("path") {
        Some(Value::String(path)) => path.clone(),
        Some(Value::Null) | None => {
            let path = named[0].1.clone();
            object.insert("path".into(), Value::String(path.clone()));
            path
        }
        Some(_) => anyhow::bail!("{tool} `path` must be a string"),
    };
    let same = |a: &str, b: &str| {
        let parts = |p: &str| {
            std::path::Path::new(p)
                .components()
                .filter(|c| !matches!(c, std::path::Component::CurDir))
                .map(|c| c.as_os_str().to_owned())
                .collect::<Vec<_>>()
        };
        parts(a) == parts(b)
    };
    if let Some((index, other)) = named.iter().find(|(_, other)| !same(other, &path)) {
        anyhow::bail!(
            "{tool} writes one file per call: edit {} names {other}, but the call is for {path}. Make one call per file.",
            index + 1
        );
    }
    Ok(())
}

impl Action {
    pub fn from_call(call: &ToolCall) -> Result<Self> {
        if crate::extensions::mcp::is_mcp_tool_name(&call.function.name) {
            let arguments: Value = serde_json::from_str(&call.function.arguments)?;
            anyhow::ensure!(
                arguments.is_object(),
                "MCP tool arguments must be a JSON object"
            );
            return Ok(Self::McpTool {
                name: call.function.name.clone(),
                arguments,
            });
        }
        anyhow::ensure!(call.function.name != "mcp_tool", "Unknown tool: mcp_tool");
        let mut arguments = serde_json::from_str::<Value>(&call.function.arguments)?;
        match call.function.name.as_str() {
            "research" => place_research_operation(&mut arguments)?,
            tool @ ("multi_edit" | "apply_patch") => place_edits(tool, &mut arguments)?,
            _ => {}
        }
        Ok(serde_json::from_value(json!({
            "name": call.function.name,
            "arguments": arguments
        }))?)
    }

    /// Canonical tool name for this action (snake_case built-in or `mcp__<server>__<tool>`).
    pub fn tool_name(&self) -> &str {
        match self {
            Self::Research { .. } => "research",
            Self::ListFiles { .. } => "list_files",
            Self::ReadFile { .. } => "read_file",
            Self::Search { .. } => "search",
            Self::CodeSearch { .. } => "code_search",
            Self::WriteFile { .. } => "write_file",
            Self::EditFile { .. } => "edit_file",
            Self::MultiEdit { .. } => "multi_edit",
            Self::ApplyPatch { .. } => "apply_patch",
            Self::MemorySearch { .. } => "memory_search",
            Self::MemoryGet { .. } => "memory_get",
            Self::MemoryUpsert { .. } => "memory_upsert",
            Self::MemoryForget { .. } => "memory_forget",
            Self::TodoWrite { .. } => builder_core::domain::todo::TOOL,
            Self::Subagent { .. } => SUBAGENT_TOOL,
            Self::Shell { .. } => "shell",
            Self::ShellBg { .. } => "shell_bg",
            Self::ShellLogs { .. } => "shell_logs",
            Self::ShellStop { .. } => "shell_stop",
            Self::ReadSkill { .. } => "read_skill",
            Self::ReviewReport { .. } => REVIEW_TOOL,
            Self::PhaseHandoff { .. } => PHASE_HANDOFF_TOOL,
            Self::WebFetch { .. } => "web_fetch",
            Self::WebSearch { .. } => "web_search",
            Self::AskUser { .. } => ASK_USER_TOOL,
            Self::Lsp { .. } => "lsp",
            Self::McpTool { name, .. } => name.as_str(),
        }
    }

    /// Workspace-relative file path targeted by this action, if any.
    pub fn target_path(&self) -> Option<&str> {
        match self {
            Self::ReadFile { path, .. }
            | Self::WriteFile { path, .. }
            | Self::EditFile { path, .. }
            | Self::MultiEdit { path, .. }
            | Self::ApplyPatch { path, .. } => Some(path.as_str()),
            Self::Lsp { path, .. } => path.as_deref(),
            _ => None,
        }
    }

    /// Reads the workspace or the installed skills without changing anything:
    /// safe to run beside other inspections and to close as retryable if
    /// interrupted.
    pub fn is_inspection(&self) -> bool {
        matches!(
            self,
            Self::ListFiles { .. }
                | Self::ReadFile { .. }
                | Self::Search { .. }
                | Self::ReadSkill { .. }
        )
    }

    /// Whether this action is a pure read-only tool call (including code-index
    /// search, memory reads, background shell logs, and read-only research ops)
    /// that can safely execute concurrently alongside other parallel-safe reads.
    pub fn is_parallel_safe_read(&self) -> bool {
        self.is_inspection()
            || matches!(
                self,
                Self::CodeSearch { .. }
                    | Self::MemorySearch { .. }
                    | Self::MemoryGet { .. }
                    | Self::ShellLogs { .. }
                    | Self::WebSearch { .. }
            )
            || matches!(
                self,
                Self::Research { request }
                    if matches!(
                        request,
                        builder_core::domain::research::Request::Observe { .. }
                            | builder_core::domain::research::Request::Symbols { .. }
                            | builder_core::domain::research::Request::HistorySearch { .. }
                            | builder_core::domain::research::Request::HistoryRead { .. }
                            | builder_core::domain::research::Request::Status
                            | builder_core::domain::research::Request::Recall { .. }
                    )
            )
    }

    /// Whether this action checks work rather than reads or changes it: a
    /// research verification, recheck, review or finish.
    pub fn is_verification(&self) -> bool {
        matches!(self, Self::Research { request } if request.is_verification())
    }

    /// Whether this action rewrites a workspace file. Every edit tool is
    /// listed here, so a new one cannot be forgotten by a caller that
    /// matches on tool names.
    pub fn is_file_mutation(&self) -> bool {
        matches!(
            self,
            Self::WriteFile { .. }
                | Self::EditFile { .. }
                | Self::MultiEdit { .. }
                | Self::ApplyPatch { .. }
        )
    }

    /// Whether this action only looks something up, though it needs approval for
    /// how it does so: `web_fetch` tells a server what is asked of it, and `lsp`
    /// starts a language server. Plan mode lets both through to be approved.
    pub fn is_lookup(&self) -> bool {
        matches!(self, Self::WebFetch { .. } | Self::Lsp { .. })
    }

    /// Whether this action is a `subagent` call requesting git worktree isolation.
    pub fn is_worktree_subagent(&self) -> bool {
        matches!(
            self,
            Self::Subagent {
                isolation: Some(mode),
                ..
            } if mode == "worktree"
        )
    }

    pub fn risk(&self) -> Risk {
        if self.is_file_mutation() {
            return Risk::Write;
        }
        match self {
            Self::Research { request } => match request {
                builder_core::domain::research::Request::Semantic { .. }
                | builder_core::domain::research::Request::Verify { .. }
                | builder_core::domain::research::Request::Recheck { .. }
                | builder_core::domain::research::Request::CandidateTest { .. } => Risk::Execute,
                builder_core::domain::research::Request::CandidateApply { .. }
                | builder_core::domain::research::Request::Retire { .. } => Risk::Write,
                _ => Risk::Read,
            },
            Self::Subagent {
                isolation,
                apply_patch,
                ..
            } => {
                if isolation.as_deref() == Some("worktree") {
                    Risk::Execute
                } else if *apply_patch {
                    Risk::Write
                } else {
                    Risk::Read
                }
            }
            Self::MemoryUpsert { .. } | Self::MemoryForget { .. } => Risk::Write,
            Self::Shell { .. }
            | Self::ShellBg { .. }
            | Self::ShellStop { .. }
            | Self::McpTool { .. } => Risk::Execute,
            // The model picks the address, so a fetch can send what it has
            // read to any server.
            Self::WebFetch { .. } => Risk::Execute,
            // Starts a language server, which may run the project's own code
            // (build scripts, plugins).
            Self::Lsp { .. } => Risk::Execute,
            Self::ReadSkill { .. } => Risk::Read,
            _ => Risk::Read,
        }
    }

    pub fn description(&self) -> String {
        match self {
            Self::Research { request } => format!(
                "research · {}",
                serde_json::to_string(request).unwrap_or_default()
            ),
            Self::MemorySearch { query } => format!("recall · {query}"),
            Self::MemoryGet { key, .. } => format!("memory · {key}"),
            Self::MemoryUpsert { key, .. } => format!("remember finding · {key}"),
            Self::MemoryForget { key, .. } => format!("forget memory · {key}"),
            Self::TodoWrite { todos } => format!("todo list\n{}", todos.checklist()),
            Self::Subagent {
                description,
                prompt,
                isolation,
                apply_patch,
                model,
                background,
            } => {
                let mut tags = Vec::new();
                if isolation.as_deref() == Some("worktree") {
                    tags.push("worktree".to_owned());
                }
                if *apply_patch {
                    tags.push("apply_patch".to_owned());
                }
                if *background == Some(true) {
                    tags.push("background".to_owned());
                }
                if let Some(model) = model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
                    tags.push(format!("model={model}"));
                }
                if tags.is_empty() {
                    format!("subagent · {description}\n{prompt}")
                } else {
                    format!("subagent [{}] · {description}\n{prompt}", tags.join(", "))
                }
            }
            Self::ListFiles { glob } => {
                format!("list files · {}", glob.as_deref().unwrap_or("**/*"))
            }
            Self::ReadFile { path, .. } => format!("read · {path}"),
            Self::Search { query, .. } => format!("search · {query}"),
            Self::CodeSearch { query, .. } => format!("code index · {query}"),
            Self::WriteFile { path, content } => {
                format!("write · {path} ({} bytes)\n{content}", content.len())
            }
            Self::EditFile {
                path,
                old,
                new,
                replace_all,
                start_anchor,
                end_anchor,
            } => {
                let all = if *replace_all == Some(true) {
                    " (every match)"
                } else {
                    ""
                };
                let anchors = match (start_anchor.as_deref(), end_anchor.as_deref()) {
                    (Some(s), Some(e)) => format!(" [{s}..={e}]"),
                    (Some(s), None) => format!(" [{s}]"),
                    (None, Some(e)) => format!(" [..={e}]"),
                    (None, None) => String::new(),
                };
                format!("edit · {path}{anchors}{all}\n--- old\n{old}\n+++ new\n{new}")
            }
            Self::MultiEdit { path, edits } => {
                format!(
                    "edit · {path} ({} edits){}",
                    edits.len(),
                    describe_edits(edits)
                )
            }
            Self::ApplyPatch { path, patch, edits } => {
                if let Some(diff) = patch {
                    format!("patch · {path}\n{diff}")
                } else if let Some(edits) = edits {
                    format!(
                        "patch · {path} ({} edits){}",
                        edits.len(),
                        describe_edits(edits)
                    )
                } else {
                    format!("patch · {path}")
                }
            }
            Self::Shell { command, .. } => format!("shell · {command}"),
            Self::ShellBg { command } => format!("shell background · {command}"),
            Self::ShellLogs {
                id,
                tail_lines,
                wait_secs,
            } => {
                let tail = tail_lines.map_or_else(String::new, |n| format!(" (tail {n})"));
                let wait = wait_secs.map_or_else(String::new, |n| format!(" (wait {n}s)"));
                format!("shell logs · {id}{tail}{wait}")
            }
            Self::ShellStop { id } => format!("shell stop · {id}"),
            Self::ReadSkill { name, file } => match file {
                Some(file) => format!("skill · {name} · {file}"),
                None => format!("skill · {name}"),
            },
            Self::ReviewReport {
                items, findings, ..
            } => format!(
                "review report · {} items, {} findings",
                items.len(),
                findings.len()
            ),
            Self::PhaseHandoff { outcome, summary } => {
                format!("phase handoff · {} · {summary}", outcome.as_str())
            }
            Self::WebFetch { url, focus, .. } => match focus.as_deref().map(str::trim) {
                Some(focus) if !focus.is_empty() => format!("web fetch · {url} (focus: {focus})"),
                _ => format!("web fetch · {url}"),
            },
            Self::WebSearch { query, domains, .. } => match domains.as_deref() {
                Some(domains) if !domains.is_empty() => {
                    format!("web search · {query} [{}]", domains.join(", "))
                }
                _ => format!("web search · {query}"),
            },
            Self::AskUser { questions } => {
                format!(
                    "ask user · {} question{}",
                    questions.len(),
                    if questions.len() == 1 { "" } else { "s" }
                )
            }
            Self::Lsp {
                operation,
                path,
                line,
                character,
                query,
            } => {
                let op = operation.as_str();
                match (path.as_deref(), line, character, query.as_deref()) {
                    (Some(p), Some(l), Some(c), _) => format!("lsp · {op} · {p}:{l}:{c}"),
                    (Some(p), _, _, _) => format!("lsp · {op} · {p}"),
                    (_, _, _, Some(q)) => format!("lsp · {op} · {q}"),
                    _ => format!("lsp · {op}"),
                }
            }
            Self::McpTool { name, arguments } => format!("mcp · {name}\n{arguments}"),
        }
    }
}

fn deserialize_subagent_isolation<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value: Option<String> = Option::deserialize(deserializer)?;
    match value.as_deref() {
        None | Some("readonly") | Some("worktree") => Ok(value),
        Some(other) => Err(serde::de::Error::custom(format!(
            "invalid subagent isolation {other:?}; expected \"readonly\" or \"worktree\""
        ))),
    }
}
