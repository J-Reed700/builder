//! Plain activity, model/gate, and session descriptions shared across terminal,
//! CLI, and remote adapters, and the one table of slash commands they list. No
//! terminal ANSI codes, HTTP calls, or runtime state belong here.
pub mod command_table;
use builder_app::agent::SubagentActivity;
use builder_core::domain::protocol::Message;
use builder_provider::{GateStatus, ModelEntry};
use builder_store::Session;

/// What a subagent is doing, as a lowercase phrase.
pub fn subagent_activity(activity: &SubagentActivity) -> String {
    match activity {
        SubagentActivity::Tool { name, detail } => format!("{} {detail}", name.replace('_', " ")),
        SubagentActivity::Waiting => "waiting for the model".into(),
        SubagentActivity::Reading { processed, total } => format!(
            "reading {} of {} prompt tokens",
            count(*processed),
            count(*total)
        ),
        SubagentActivity::Thinking => "thinking".into(),
        SubagentActivity::Preparing => "preparing actions".into(),
        SubagentActivity::Writing => "writing".into(),
        SubagentActivity::Compacting { fraction } => format!(
            "summarizing its context {}%",
            (fraction.clamp(0.0, 1.0) * 100.0).round()
        ),
    }
}

/// How far a subagent has got: its round, or its report once tools are done.
pub fn subagent_round(round: usize, reporting: bool) -> String {
    if reporting {
        "writing its report".into()
    } else if round == 0 {
        "starting".into()
    } else {
        format!("round {round}")
    }
}

fn count(value: u64) -> String {
    if value < 1000 {
        value.to_string()
    } else {
        format!("{:.1}k", value as f64 / 1000.0)
    }
}

/// The user-facing record of outbound context trimming. Shared with remote
/// clients.
pub fn context_trimmed_line(
    before: usize,
    after: usize,
    superseded_reads: usize,
    folded_outputs: usize,
) -> String {
    let mut shed = Vec::new();
    if superseded_reads > 0 {
        shed.push(plural(superseded_reads, "superseded read"));
    }
    if folded_outputs > 0 {
        shed.push(plural(folded_outputs, "aged output"));
    }
    let mut line = format!(
        "Trimmed context {} → {} tokens",
        count(before as u64),
        count(after as u64)
    );
    if !shed.is_empty() {
        line.push_str(&format!(" · folded {}", shed.join(" and ")));
    }
    line.push_str(" · saved history keeps the originals");
    line
}

fn plural(n: usize, noun: &str) -> String {
    match n {
        1 => format!("1 {noun}"),
        _ => format!("{n} {noun}s"),
    }
}

/// The line for a retried model request: why, and when it goes again.
pub fn retry_line(reason: &str, delay_ms: u64) -> String {
    format!(
        "Reconnecting: {reason} · retry in {:.1}s, partial output discarded, conversation preserved",
        delay_ms as f64 / 1000.0
    )
}

/// The line for a later attempt at one model request.
pub fn attempt_line(number: u32, maximum: u32) -> String {
    format!("Model request attempt {number}/{maximum}")
}

/// The live line while the server reads the prompt. Whole percents in steps of
/// five, so a client that polls does not see a new line for every chunk.
pub fn prompt_progress_line(processed: u64, total: u64) -> String {
    let percent = (processed.min(total) * 100)
        .checked_div(total)
        .map_or(0, |whole| whole / 5 * 5);
    format!("Reading prompt · {percent}%")
}

/// The live line while a tool call's arguments stream in, sized to the tenth
/// of a thousand characters.
pub fn tool_progress_line(name: &str, calls: usize, bytes: usize) -> String {
    let action = if name.is_empty() {
        "an action".to_owned()
    } else {
        name.replace('_', " ")
    };
    let batch = if calls > 1 {
        format!(" (action {calls})")
    } else {
        String::new()
    };
    let written = if bytes < 1000 {
        bytes.to_string()
    } else {
        format!("{:.1}k", bytes as f64 / 1000.0)
    };
    format!("Preparing {action}{batch} · {written} chars written")
}

/// The user-facing record of a progress nudge. Shared with remote clients.
pub fn edit_focus_line(calls: usize, step: (usize, usize), reads: bool) -> String {
    let (number, total) = step;
    let paused = if reads {
        "search paused until it edits"
    } else {
        "only edits, shell, checks and plan updates allowed"
    };
    format!("{calls} actions on todo step {number} of {total} without a file change · {paused}")
}

pub fn nudge_line(
    calls: usize,
    step: Option<(usize, usize)>,
    repeated_reads: usize,
    planning: bool,
) -> String {
    let mut line = format!("{calls} actions without new evidence or a file change");
    if repeated_reads > 0 {
        line.push_str(&format!(
            " · {repeated_reads} repeated read{}",
            if repeated_reads == 1 { "" } else { "s" }
        ));
    }
    match step {
        Some((number, total)) => {
            line.push_str(&format!(" · nudged back to todo step {number} of {total}"))
        }
        None if planning => line.push_str(" · no plan yet, nudged to write a todo list"),
        None => line.push_str(" · nudged to act on what it found"),
    }
    line
}

/// Format a context window compactly for badges and status lines (e.g. `254k ctx`).
pub fn format_context_compact(tokens: usize) -> String {
    if tokens >= 1024 && tokens.is_multiple_of(1024) {
        format!("{}k ctx", tokens / 1024)
    } else if tokens >= 1000 {
        format!("{}k ctx", tokens / 1000)
    } else {
        format!("{tokens} ctx")
    }
}

/// Format concise status badges for a model entry (e.g. `[loaded] (current) 256k ctx`).
pub fn format_model_badges(
    active: bool,
    switching: bool,
    is_current: bool,
    context_tokens: Option<usize>,
) -> String {
    let mut parts = Vec::new();
    if active {
        parts.push("[loaded]".to_owned());
    }
    if switching {
        parts.push("[switching]".to_owned());
    }
    if is_current {
        parts.push("(current)".to_owned());
    }
    if let Some(ctx) = context_tokens {
        parts.push(format_context_compact(ctx));
    }
    parts.join(" ")
}

/// Format one plain model catalog line with optional status badges.
pub fn format_model_entry_line(entry: &ModelEntry, current_model: &str) -> String {
    let badges = format_model_badges(
        entry.active,
        entry.switching,
        entry.id.eq_ignore_ascii_case(current_model),
        entry.context_tokens,
    );
    if badges.is_empty() {
        entry.id.clone()
    } else {
        format!("{}  {badges}", entry.id)
    }
}

/// The facts about a `llama-gate` that every presentation shares, after the
/// active model: an in-progress switch, how many models can be switched to
/// (when `switchable` is requested), slots, and per-slot context.
fn gate_parts(gate: &GateStatus, switchable: bool) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(target) = gate.switching_to.as_deref() {
        parts.push(format!("switching -> {target}"));
    }
    if switchable && !gate.switcher_models.is_empty() {
        parts.push(format!("{} switchable", gate.switcher_models.len()));
    }
    if let Some(slots) = gate.total_slots {
        parts.push(format!("{slots} slot{}", if slots == 1 { "" } else { "s" }));
    }
    if let Some(ctx) = gate.per_slot_context {
        parts.push(format_context_compact(ctx));
    }
    parts
}

/// Format a single-line `llama-gate` status summary for CLI diagnostics (`models`, `doctor`).
pub fn format_gate_status_line(gate: &GateStatus) -> String {
    let active = gate.active_model.as_deref().unwrap_or("none");
    let extras = gate_parts(gate, false);
    if extras.is_empty() {
        format!("llama-gate: active {active}")
    } else {
        format!("llama-gate: active {active} · {}", extras.join(" · "))
    }
}

/// Format a concise `llama-gate` subtitle for the interactive model picker.
pub fn format_gate_subtitle(gate: &GateStatus) -> String {
    let mut parts = vec!["llama-gate".to_owned()];
    parts.extend(
        gate.active_model
            .iter()
            .map(|active| format!("active: {active}")),
    );
    parts.extend(gate_parts(gate, false));
    parts.join(" · ")
}

/// The `llama-gate` row of `/status`: the subtitle's facts plus the switchable
/// model count, or `None` for a gate that reports nothing worth a row.
pub fn format_gate_status_row(gate: &GateStatus) -> Option<String> {
    if gate.switcher_models.is_empty() && gate.active_model.is_none() {
        return None;
    }
    let mut parts: Vec<String> = gate
        .active_model
        .iter()
        .map(|active| format!("active: {active}"))
        .collect();
    parts.extend(gate_parts(gate, true));
    Some(parts.join(" · "))
}

/// Format one row of `builder sessions` output safely for arbitrary ID/timestamp lengths.
pub fn format_session_row(session: &Session) -> String {
    let id: String = session.id.chars().take(8).collect();
    let updated: String = session.updated_at.chars().take(19).collect();
    format!(
        "{id}  {:<12}  {updated}  {}",
        session.profile, session.title
    )
}

/// Format a session transcript as plain Markdown (unsanitized; callers targeting a
/// terminal should pass output through `ui::safe`).
pub fn format_session_markdown(session: &Session, messages: &[Message]) -> String {
    let mut out = format!("# {}\n\n", session.title);
    for message in messages {
        out.push_str(&format!(
            "## {}\n\n{}\n\n",
            message.role,
            message.content.as_deref().unwrap_or("")
        ));
        for call in &message.tool_calls {
            out.push_str(&format!(
                "Tool: {}\n\n```json\n{}\n```\n\n",
                call.function.name, call.function.arguments
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::{Function, Role, ToolCall};
    use std::path::PathBuf;

    #[test]
    fn subagent_activity_reads_as_a_lowercase_phrase() {
        assert_eq!(
            subagent_activity(&SubagentActivity::Tool {
                name: "read_file".into(),
                detail: "src/main.rs".into()
            }),
            "read file src/main.rs"
        );
        assert_eq!(
            subagent_activity(&SubagentActivity::Waiting),
            "waiting for the model"
        );
        assert_eq!(subagent_activity(&SubagentActivity::Thinking), "thinking");
        assert_eq!(
            subagent_activity(&SubagentActivity::Preparing),
            "preparing actions"
        );
        assert_eq!(subagent_activity(&SubagentActivity::Writing), "writing");
    }

    #[test]
    fn prompt_progress_counts_in_thousands_from_a_thousand_up() {
        assert_eq!(
            subagent_activity(&SubagentActivity::Reading {
                processed: 999,
                total: 1000
            }),
            "reading 999 of 1.0k prompt tokens"
        );
        assert_eq!(
            subagent_activity(&SubagentActivity::Reading {
                processed: 12_345,
                total: 131_072
            }),
            "reading 12.3k of 131.1k prompt tokens"
        );
        assert_eq!(
            subagent_activity(&SubagentActivity::Reading {
                processed: 0,
                total: 0
            }),
            "reading 0 of 0 prompt tokens"
        );
    }

    #[test]
    fn compaction_fraction_is_clamped_and_rounded_to_a_percentage() {
        assert_eq!(
            subagent_activity(&SubagentActivity::Compacting { fraction: 0.456 }),
            "summarizing its context 46%"
        );
        assert_eq!(
            subagent_activity(&SubagentActivity::Compacting { fraction: -1.0 }),
            "summarizing its context 0%"
        );
        assert_eq!(
            subagent_activity(&SubagentActivity::Compacting { fraction: 7.0 }),
            "summarizing its context 100%"
        );
    }

    #[test]
    fn subagent_round_distinguishes_starting_rounds_and_reporting() {
        assert_eq!(subagent_round(0, false), "starting");
        assert_eq!(subagent_round(3, false), "round 3");
        assert_eq!(subagent_round(0, true), "writing its report");
        assert_eq!(subagent_round(9, true), "writing its report");
    }

    #[test]
    fn focus_line_names_the_step_and_what_is_paused() {
        assert_eq!(
            edit_focus_line(16, (9, 12), true),
            "16 actions on todo step 9 of 12 without a file change · search paused until it edits"
        );
        assert_eq!(
            edit_focus_line(32, (1, 1), false),
            "32 actions on todo step 1 of 1 without a file change · only edits, shell, checks and plan updates allowed"
        );
    }

    #[test]
    fn nudge_line_reports_repeats_and_where_the_model_was_sent() {
        assert_eq!(
            nudge_line(12, Some((2, 5)), 0, true),
            "12 actions without new evidence or a file change · nudged back to todo step 2 of 5"
        );
        assert_eq!(
            nudge_line(12, None, 1, true),
            "12 actions without new evidence or a file change · 1 repeated read · no plan yet, nudged to write a todo list"
        );
        assert_eq!(
            nudge_line(24, None, 3, false),
            "24 actions without new evidence or a file change · 3 repeated reads · nudged to act on what it found"
        );
    }

    #[test]
    fn context_and_model_presenters_match_canonical_formats() {
        assert_eq!(format_context_compact(512), "512 ctx");
        assert_eq!(format_context_compact(131_072), "128k ctx");
        assert_eq!(format_context_compact(260_096), "254k ctx");
        assert_eq!(format_context_compact(200_000), "200k ctx");

        let entry = ModelEntry {
            id: "qwen4-35b".into(),
            owned_by: Some("llama-gate".into()),
            active: true,
            switching: false,
            switchable: true,
            context_tokens: Some(260_096),
            max_output_tokens: None,
        };
        assert_eq!(
            format_model_entry_line(&entry, "QWEN4-35B"),
            "qwen4-35b  [loaded] (current) 254k ctx"
        );
        let bare = ModelEntry {
            id: "plain-model".into(),
            owned_by: None,
            active: false,
            switching: false,
            switchable: false,
            context_tokens: None,
            max_output_tokens: None,
        };
        assert_eq!(format_model_entry_line(&bare, "other"), "plain-model");
    }

    #[test]
    fn gate_presenters_include_active_switching_slots_and_context() {
        let gate = GateStatus {
            active_model: Some("qwen4-35b".into()),
            switching_to: Some("qwen4-27b".into()),
            switcher_models: vec!["qwen4-35b".into(), "qwen4-27b".into()],
            total_slots: Some(2),
            per_slot_context: Some(131_072),
            backend_aliases: vec![],
        };
        assert_eq!(
            format_gate_status_line(&gate),
            "llama-gate: active qwen4-35b · switching -> qwen4-27b · 2 slots · 128k ctx"
        );
        assert_eq!(
            format_gate_subtitle(&gate),
            "llama-gate · active: qwen4-35b · switching -> qwen4-27b · 2 slots · 128k ctx"
        );
        assert_eq!(
            format_gate_status_row(&gate).as_deref(),
            Some("active: qwen4-35b · switching -> qwen4-27b · 2 switchable · 2 slots · 128k ctx")
        );

        let minimal = GateStatus {
            active_model: None,
            switching_to: None,
            switcher_models: vec![],
            total_slots: None,
            per_slot_context: None,
            backend_aliases: vec![],
        };
        assert_eq!(format_gate_status_line(&minimal), "llama-gate: active none");
        assert_eq!(format_gate_subtitle(&minimal), "llama-gate");
        assert_eq!(format_gate_status_row(&minimal), None);
        let one_slot = GateStatus {
            total_slots: Some(1),
            ..minimal
        };
        assert_eq!(
            format_gate_status_line(&one_slot),
            "llama-gate: active none · 1 slot"
        );
    }

    #[test]
    fn session_presenters_handle_short_fields_and_tool_calls() {
        let short = Session {
            id: "abc".into(),
            title: "Quick check".into(),
            profile: "local".into(),
            workspace: PathBuf::from("/tmp/ws"),
            updated_at: "2026-12-09".into(),
        };
        assert_eq!(
            format_session_row(&short),
            "abc  local         2026-12-09  Quick check"
        );

        let full = Session {
            id: "12345678-90ab-cdef".into(),
            title: "Refactor".into(),
            profile: "claude".into(),
            workspace: PathBuf::from("/tmp/ws"),
            updated_at: "2026-12-09T13:15:52+00:00".into(),
        };
        assert_eq!(
            format_session_row(&full),
            "12345678  claude        2026-12-09T13:15:52  Refactor"
        );

        let messages = vec![
            Message::text(Role::User, "Inspect files"),
            Message {
                images: vec![],
                role: Role::Assistant,
                content: Some("Checking".into()),
                reasoning: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    kind: "function".into(),
                    function: Function {
                        name: "read_file".into(),
                        arguments: "{\"path\":\"src/lib.rs\"}".into(),
                    },
                }],
                tool_call_id: None,
                provider_state: None,
            },
        ];
        let md = format_session_markdown(&full, &messages);
        assert!(md.starts_with("# Refactor\n\n## user\n\nInspect files\n\n"));
        assert!(md.contains("Tool: read_file\n\n```json\n{\"path\":\"src/lib.rs\"}\n```"));
    }
}
