//! Human-readable formatting and snapshot helpers for subagent state.

use super::types::{LiveEntry, SubagentCompletion, SubagentSnapshot};
use crate::agent::SubagentActivity;
use builder_core::domain::{markers::RUNTIME_PREFIX, subagent::SubagentStatus};

/// Maximum summary excerpt stored on a finished subagent record.
const SUMMARY_EXCERPT_BYTES: usize = 240;

pub(super) fn live_snapshot(entry: &LiveEntry) -> SubagentSnapshot {
    let mut snap = entry.snapshot.clone();
    match snap.status {
        SubagentStatus::WaitingForSlot => {
            snap.elapsed_ms = 0;
            snap.wait_elapsed_ms = entry.queued_at.elapsed().as_millis() as u64;
        }
        SubagentStatus::Running | SubagentStatus::WaitingApproval => {
            snap.elapsed_ms = entry
                .active_started_at
                .unwrap_or(entry.started_at)
                .elapsed()
                .as_millis() as u64;
        }
        SubagentStatus::Completed | SubagentStatus::Failed | SubagentStatus::Stopped => {}
    }
    snap
}

pub(super) fn excerpt(text: &str) -> String {
    let one_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    builder_core::text::clip_marked(
        one_line,
        SUMMARY_EXCERPT_BYTES,
        builder_core::text::ELLIPSIS,
    )
    .into_owned()
}

/// Human-readable one-line summary of a subagent's current activity.
pub fn format_activity(activity: &SubagentActivity) -> String {
    match activity {
        SubagentActivity::WaitingForSlot {
            in_use,
            limit,
            queue_position,
        } => {
            if *queue_position > 1 {
                format!("waiting for slot (#{queue_position}, {in_use}/{limit} busy)")
            } else {
                format!("waiting for slot ({in_use}/{limit} busy)")
            }
        }
        SubagentActivity::Tool { name, detail } if detail.is_empty() => name.clone(),
        SubagentActivity::Tool { name, detail } => format!("{name} {detail}"),
        SubagentActivity::Waiting => "waiting for model".to_owned(),
        SubagentActivity::Reading { processed, total } if *total > 0 => {
            format!("reading prompt ({processed}/{total})")
        }
        SubagentActivity::Reading { .. } => "reading prompt".to_owned(),
        SubagentActivity::Thinking => "thinking".to_owned(),
        SubagentActivity::Preparing => "preparing tool".to_owned(),
        SubagentActivity::Writing => "writing".to_owned(),
        SubagentActivity::Compacting { fraction } => {
            format!("compacting {}%", (fraction * 100.0).round() as usize)
        }
    }
}

/// What [`format_completion_prompt`] puts between two reports.
pub(super) const COMPLETION_SEPARATOR: &str = "\n\n---\n\n";

/// The note that hands reports to a parent in the middle of its turn.
pub(super) fn format_turn_note(completions: &[SubagentCompletion]) -> String {
    format!(
        "{RUNTIME_PREFIX}, not a new request] Background subagents you started have finished. Carry on with the current task, using what they report.\n\n{}",
        format_completion_prompt(completions)
    )
}

/// Format one or more completed background subagent reports into the automatic
/// follow-up message delivered to the parent agent.
pub fn format_completion_prompt(completions: &[SubagentCompletion]) -> String {
    let mut out = String::new();
    for (idx, item) in completions.iter().enumerate() {
        if idx > 0 {
            out.push_str(COMPLETION_SEPARATOR);
        }
        let secs = item.elapsed_ms / 1000;
        let status = match item.status {
            SubagentStatus::Completed => "completed",
            SubagentStatus::Failed => "failed",
            SubagentStatus::Stopped => "stopped",
            _ => "finished",
        };
        out.push_str(&format!(
            "[Background subagent {status}: {} · session {} · {} actions · {} tokens · {}s]\n\n{}",
            item.description,
            crate::short_id(&item.session_id),
            item.actions,
            item.total_tokens,
            secs,
            item.report
        ));
    }
    out
}
