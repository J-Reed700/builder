//! The tool catalog: definitions and their schemas, the action a call
//! parses into, how a call is shown, and the memory tool schemas.
pub(crate) mod action;
pub(crate) mod display;
pub(crate) mod memory;

use crate::{
    MAX_EDITS, MAX_PATCH_EDITS, PHASE_HANDOFF_TOOL, REVIEW_TOOL, SUBAGENT_DESCRIPTION_BYTES,
    SUBAGENT_PROMPT_BYTES, SUBAGENT_TOOL,
};
use builder_config::PipelineSettings;
use serde_json::{Value, json};

pub fn definitions() -> Vec<Value> {
    definitions_with_pipeline(&PipelineSettings::default())
}

pub fn definitions_with_pipeline(settings: &PipelineSettings) -> Vec<Value> {
    definitions_with_pipeline_and_phase(settings, None)
}

pub fn definitions_with_pipeline_and_phase(
    settings: &PipelineSettings,
    phase: Option<&builder_core::domain::research::Phase>,
) -> Vec<Value> {
    let mut tools = vec![
        schema(
            "list_files",
            "List workspace files, respecting ignore files. Optional glob.",
            json!({"glob":{"type":"string"}}),
            &[],
        ),
        schema(
            "read_file",
            "Read a UTF-8 file with line numbers (max 500 lines, 12288 bytes). Files <=200 lines return whole; larger rangeless reads return a declaration outline plus opening lines. Pass start_line/end_line for targeted ranges, or hashline=true for line:hash|source anchors. Batch parallel reads.",
            json!({
                "path":{"type":"string"},
                "start_line":{"type":"integer","minimum":1},
                "end_line":{"type":"integer","minimum":1},
                "hashline":{"type":"boolean"}
            }),
            &["path"],
        ),
        schema(
            "search",
            "Search text in workspace files, respecting ignore files. Literal by default; set regex=true for regular expressions, with | between alternatives, case_insensitive=true for case-insensitive matching, and context_lines (0–10) for surrounding lines. At most 30 matches inline (large outputs spill to .builder/tool-outputs/). Narrow glob to the relevant file or folder; use returned line numbers for focused read_file calls.",
            json!({
                "query":{"type":"string"},
                "glob":{"type":"string"},
                "regex":{"type":"boolean"},
                "case_insensitive":{"type":"boolean"},
                "context_lines":{"type":"integer","minimum":0,"maximum":10}
            }),
            &["query"],
        ),
        schema(
            "write_file",
            "Create or replace a UTF-8 file. Requires approval; existing files are backed up. Missing parent directories inside the workspace are created automatically.",
            json!({"path":{"type":"string"},"content":{"type":"string"}}),
            &["path", "content"],
        ),
        schema(
            "edit_file",
            "Replace one unique occurrence of old with new (or all with replace_all=true), or replace a verified start_anchor/end_anchor line range (\"42:a3f9\" from read_file hashline=true). Requires approval; original is backed up.",
            json!({
                "path":{"type":"string"},
                "old":{"type":"string"},
                "new":{"type":"string"},
                "replace_all":{"type":"boolean"},
                "start_anchor":{"type":"string"},
                "end_anchor":{"type":"string"}
            }),
            &["path", "new"],
        ),
        schema(
            "multi_edit",
            "Apply several edits to one file in one atomic write; if any fails, none apply. Each edit is by text (old → new, matching exactly once unless replace_all) or by line (start_line–end_line → new; old, if given, must be those lines or occur in them). Line edits apply first (numbered against the original file), followed by text edits in order. Prefer this over several edit_file calls on one file. Requires approval; the original is backed up.",
            json!({"path":{"type":"string"},"edits":edits(MAX_EDITS)}),
            &["path", "edits"],
        ),
        schema(
            "apply_patch",
            "Atomically patch one file with a unified diff (`patch`, `@@` hunks) or `edits` as in multi_edit: by text (old → new) or by line (start_line–end_line → new, 1-based inclusive; old, if given, must be those lines or occur in them). Line edits apply first against original line numbers, then text edits in order. Applies nothing and explains on any mismatch. Requires approval; the original is backed up.",
            json!({"path":{"type":"string"},"patch":{"type":"string"},"edits":edits(MAX_PATCH_EDITS)}),
            &["path"],
        ),
        schema(
            "shell",
            "Execute a shell command in the workspace with scrubbed environment variables and secret redaction. Requires approval. It runs until it exits, however long a build or test suite takes; set timeout_secs only for a command that may never exit. Large outputs (>12 KiB) spill to .builder/tool-outputs/ so you can inspect specific lines with read_file.",
            json!({"command":{"type":"string"},"timeout_secs":{"type":"integer","minimum":1}}),
            &["command"],
        ),
        schema(
            "shell_bg",
            "Start a long-running background shell command (such as a dev server or watcher) in the workspace with scrubbed environment and secret-redacted ring-buffered logs. Returns a job ID for shell_logs and shell_stop. Requires approval.",
            json!({"command":{"type":"string","minLength":1}}),
            &["command"],
        ),
        schema(
            "shell_logs",
            "Inspect status and recent secret-redacted stdout/stderr output from a background job started with shell_bg.",
            json!({
                "id":{"type":"string","minLength":1},
                "tail_lines":{"type":"integer","minimum":1,"maximum":1000}
            }),
            &["id"],
        ),
        schema(
            "shell_stop",
            "Stop a running background job started with shell_bg and clean up its process group. Requires approval.",
            json!({"id":{"type":"string","minLength":1}}),
            &["id"],
        ),
    ];
    if settings.enabled {
        tools.push(match phase {
            Some(phase) => crate::code::research::definition_with_phase(settings, phase),
            None => crate::code::research::definition_with_settings(settings),
        });
    }
    if settings.todos {
        tools.push(schema(
            builder_core::domain::todo::TOOL,
            "Replace your ordered todo list; the user sees it as a board. For multi-step work, write the concrete steps in order as soon as you know which files to change, usually after a few reads; a detail still to confirm can be its own step. Then follow them instead of re-exploring. Keep exactly one item in_progress. When an item is done, mark it completed and set the next one in_progress in the same response as your next action. Rewrite the list when the user changes direction; an empty list clears it. Not needed for single-step or question-only requests. Writing the list is not progress by itself.",
            json!({"todos":{"type":"array","maxItems":builder_core::domain::todo::MAX_ITEMS,"items":{"type":"object","properties":{"content":{"type":"string","minLength":1,"maxLength":builder_core::domain::todo::MAX_ITEM_BYTES},"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["content","status"],"additionalProperties":false}}}),
            &["todos"],
        ));
    }
    if settings.subagents {
        tools.push(schema(
            SUBAGENT_TOOL,
            "Delegate a self-contained task to a subagent with its own fresh context. By default (`isolation: \"readonly\"`), it can only list, search, and read files (and use code_search) and several calls run in parallel. Set `isolation: \"worktree\"` to run a write-capable subagent whose working directory is an isolated temporary git worktree (with write/edit/patch/shell tools): its file tools stay inside the worktree and the parent tree is untouched unless you apply, but its shell is only confined when the OS sandbox is enabled; set `apply_patch: true` to cleanly apply its verified diff back to the parent workspace (gated by approval mode and refused in read-only or plan mode). Optionally pass `model` to override the subagent's model; omit to inherit the parent model. Only its final report (and diff summary for worktree mode) comes back to you. Do not delegate what one or two reads can answer.",
            json!({
                "description": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": SUBAGENT_DESCRIPTION_BYTES,
                    "description": "3–8 words shown to the user"
                },
                "prompt": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": SUBAGENT_PROMPT_BYTES
                },
                "isolation": {
                    "type": "string",
                    "enum": ["readonly", "worktree"],
                    "description": "Workspace isolation mode: \"readonly\" (default, inspection only) or \"worktree\" (isolated git worktree with write/shell tools)"
                },
                "apply_patch": {
                    "type": "boolean",
                    "description": "When isolation is \"worktree\", apply the clean diff back to the parent workspace after completion (default false)"
                },
                "model": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Optional model override for this subagent; omit to inherit the parent model"
                },
                "background": {
                    "type": "boolean",
                    "description": "Run in the background without blocking the main turn (its report arrives automatically when done). Omit to use the session default; set false to wait for the result before continuing"
                }
            }),
            &["description", "prompt"],
        ));
    }
    if settings.code_index {
        tools.push(schema(
            "code_search",
            "Search the current checkout's structural code index. Combines exact symbols and paths, FTS5 lexical ranking, symbol-reference graph expansion, and local semantic vectors when available. Results are source-hash validated, diversified, bounded navigation leads; read the returned current range before editing. If the index abstains, use a targeted literal search instead of repeating the same query.",
            json!({"query":{"type":"string","minLength":1,"maxLength":1000},"limit":{"type":"integer","minimum":1,"maximum":20}}),
            &["query"],
        ));
    }
    tools
}

/// The `edits` of `multi_edit` and `apply_patch`: one shape for both, by
/// text or by line (see [`crate::FileEdit`]).
fn edits(max: usize) -> Value {
    json!({
        "type":"array",
        "minItems":1,
        "maxItems":max,
        "items":{
            "type":"object",
            "properties":{
                "old":{"type":"string"},
                "new":{"type":"string"},
                "start_line":{"type":"integer","minimum":1},
                "end_line":{"type":"integer","minimum":1},
                "start_anchor":{"type":"string"},
                "end_anchor":{"type":"string"},
                "replace_all":{"type":"boolean"}
            },
            "required":["new"],
            "additionalProperties":false
        }
    })
}

/// The `review_report` tool, offered only while a `/review` runs.
pub fn review_definition() -> Value {
    let ids = json!({"type":"array","items":{"type":"string"}});
    schema(
        REVIEW_TOOL,
        "End the code review with its report. Settle every checklist item by id: checked (evidence_call_ids of the calls that checked it), not_applicable or not_checked (note says why). State each finding with the evidence_call_ids of the calls whose output shows it: Builder rejects ids this review did not make, then checks each finding against only the output it cites and sends back what that output does not show. Call it again with the whole corrected report when it is sent back. Once accepted, give the user the report it returns.",
        json!({
            "summary":{"type":"string","minLength":1,"description":"The verdict in a sentence or two"},
            "items":{"type":"array","items":{"type":"object","properties":{
                "id":{"type":"string","description":"Checklist id, such as B1"},
                "status":{"type":"string","enum":["checked","not_applicable","not_checked"]},
                "evidence_call_ids":ids,
                "note":{"type":"string"}
            },"required":["id","status"],"additionalProperties":false}},
            "findings":{"type":"array","items":{"type":"object","properties":{
                "title":{"type":"string","minLength":1},
                "severity":{"type":"string","enum":["blocker","major","minor","nit"]},
                "claim":{"type":"string","minLength":1,"description":"What is wrong, exactly as the evidence shows it"},
                "location":{"type":"string","description":"path:line"},
                "evidence_call_ids":ids
            },"required":["title","severity","claim","evidence_call_ids"],"additionalProperties":false}}
        }),
        &["summary", "items", "findings"],
    )
}

/// Tool definition for `phase_handoff`, offered only during automated
/// `/plan execute --auto` Implement <-> Review runs so normal chats pay zero
/// schema overhead.
pub fn phase_handoff_definition() -> Value {
    schema(
        PHASE_HANDOFF_TOOL,
        "Signal completion of the current automated workflow stage and hand off to the next stage. During implementation, call with outcome=\"ready_for_review\" once changes are implemented and verified (or \"blocked\" if user input is required). During review, call with outcome=\"approved\" if everything is clean, \"needs_changes\" with concrete actionable findings in summary to send back to the implementer, or \"blocked\" if user clarification is needed.",
        json!({
            "outcome": {
                "type": "string",
                "enum": ["ready_for_review", "approved", "needs_changes", "blocked"],
                "description": "Stage outcome: ready_for_review (implementer -> reviewer), approved (reviewer accepts), needs_changes (reviewer -> implementer rework), or blocked (needs user input)"
            },
            "summary": {
                "type": "string",
                "minLength": 1,
                "maxLength": 8192,
                "description": "Concise handoff summary: what was implemented/verified, concrete review findings to fix, or what is blocking progress"
            }
        }),
        &["outcome", "summary"],
    )
}

pub(crate) fn schema(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"type":"function","function":{"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}})
}
