use crate::workspace::LineEdit;
use anyhow::Result;
use builder_core::domain::protocol::ToolCall;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
        #[serde(default)]
        glob: Option<String>,
    },
    ReadFile {
        path: String,
        #[serde(default)]
        start_line: Option<usize>,
        #[serde(default)]
        end_line: Option<usize>,
    },
    Search {
        query: String,
        #[serde(default)]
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
        /// and agents give it.
        #[serde(alias = "old_text", alias = "old_string")]
        old: String,
        /// Also read as `new_text` (`apply_patch`'s name) or `new_string`.
        #[serde(alias = "new_text", alias = "new_string")]
        new: String,
    },
    MultiEdit {
        path: String,
        edits: Vec<Replacement>,
    },
    ApplyPatch {
        path: String,
        #[serde(default)]
        patch: Option<String>,
        #[serde(default)]
        edits: Option<Vec<LineEdit>>,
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
    McpTool {
        name: String,
        arguments: Value,
    },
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

/// One exact-text replacement within a `multi_edit`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Replacement {
    /// Also read as `old_text` or `old_string`, as in `edit_file`.
    #[serde(alias = "old_text", alias = "old_string")]
    pub old: String,
    /// Also read as `new_text` or `new_string`, as in `edit_file`.
    #[serde(alias = "new_text", alias = "new_string")]
    pub new: String,
    #[serde(default)]
    pub replace_all: bool,
}

pub const MAX_EDITS: usize = 50;
pub const SUBAGENT_TOOL: &str = "subagent";
/// The tool a `/review` ends with, offered only during one.
pub const REVIEW_TOOL: &str = "review_report";
pub const PHASE_HANDOFF_TOOL: &str = "phase_handoff";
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
        if call.function.name == "research" {
            place_research_operation(&mut arguments)?;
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
            Self::MemoryForget { .. } => Risk::Write,
            Self::Shell { .. }
            | Self::ShellBg { .. }
            | Self::ShellStop { .. }
            | Self::McpTool { .. } => Risk::Execute,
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
            Self::EditFile { path, old, new } => {
                format!("edit · {path}\n--- old\n{old}\n+++ new\n{new}")
            }
            Self::MultiEdit { path, edits } => {
                let mut text = format!("edit · {path} ({} edits)", edits.len());
                for (index, edit) in edits.iter().enumerate() {
                    let all = if edit.replace_all {
                        " (every match)"
                    } else {
                        ""
                    };
                    text.push_str(&format!(
                        "\n[{}]{all}\n--- old\n{}\n+++ new\n{}",
                        index + 1,
                        edit.old,
                        edit.new
                    ));
                }
                text
            }
            Self::ApplyPatch { path, patch, edits } => {
                if let Some(diff) = patch {
                    format!("patch · {path}\n{diff}")
                } else if let Some(edits) = edits {
                    let mut text = format!("patch · {path} ({} line edits)", edits.len());
                    for (index, edit) in edits.iter().enumerate() {
                        text.push_str(&format!(
                            "\n[{}] lines {}–{}\n+++ new\n{}",
                            index + 1,
                            edit.start_line,
                            edit.end_line,
                            edit.new_text
                        ));
                    }
                    text
                } else {
                    format!("patch · {path}")
                }
            }
            Self::Shell { command, .. } => format!("shell · {command}"),
            Self::ShellBg { command } => format!("shell background · {command}"),
            Self::ShellLogs { id, tail_lines } => match tail_lines {
                Some(n) => format!("shell logs · {id} (tail {n})"),
                None => format!("shell logs · {id}"),
            },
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
