//! Human-readable formatting and snapshot helpers for subagent state.

use super::types::{LiveEntry, SubagentCompletion, SubagentSnapshot};
use crate::agent::SubagentActivity;
use builder_core::domain::subagent::SubagentStatus;

/// Maximum summary excerpt stored on a finished subagent record.
const SUMMARY_EXCERPT_BYTES: usize = 240;

pub(super) fn live_snapshot(entry: &LiveEntry) -> SubagentSnapshot {
    let mut snap = entry.snapshot.clone();
    if snap.status.is_active() {
        snap.elapsed_ms = entry.started_at.elapsed().as_millis() as u64;
    }
    snap
}

pub(super) fn excerpt(text: &str) -> String {
    let one_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if one_line.len() <= SUMMARY_EXCERPT_BYTES {
        one_line.to_owned()
    } else {
        let mut end = SUMMARY_EXCERPT_BYTES;
        while end > 0 && !one_line.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &one_line[..end])
    }
}

/// Human-readable one-line summary of a subagent's current activity.
pub fn format_activity(activity: &SubagentActivity) -> String {
    match activity {
        SubagentActivity::Tool { name, detail } if detail.is_empty() => name.clone(),
        SubagentActivity::Tool { name, detail } => format!("{name} {detail}"),
        SubagentActivity::Waiting => "waiting".to_owned(),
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

/// Format one or more completed background subagent reports into the automatic
/// follow-up message delivered to the parent agent.
/// What [`format_completion_prompt`] puts between two reports.
pub(super) const COMPLETION_SEPARATOR: &str = "\n\n---\n\n";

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
            &item.session_id[..8.min(item.session_id.len())],
            item.actions,
            item.total_tokens,
            secs,
            item.report
        ));
    }
    out
}
