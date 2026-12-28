//! Report rendering, evidence synthesis, and bounded clipping for subagent
//! outputs.

use super::spec::{EVIDENCE_REQUEST_BYTES, MAX_REPORT_BYTES, MAX_WORKTREE_DIFF_BYTES};
use crate::agent::worktree::{ApplyOutcome, ChangedFile};
use builder_core::{
    domain::protocol::{Message, Role},
    text::{clip_marked, one_line},
};

/// Everything a worktree subagent's result tells the parent.
pub(super) struct WorktreeReport<'a> {
    pub(super) header_prefix: &'a str,
    pub(super) description: &'a str,
    pub(super) calls: usize,
    pub(super) session: &'a str,
    pub(super) summary: &'a str,
    pub(super) changed_files: &'a [ChangedFile],
    pub(super) diff: &'a str,
    /// What happened to the parent workspace; see [`describe_apply`].
    pub(super) apply: String,
    pub(super) warnings: &'a [String],
}

impl WorktreeReport<'_> {
    pub(super) fn render(&self) -> String {
        let mut out = format!(
            "{} · {} · worktree · {} tool calls · session {}\n\n{}\n\n---\nWorktree changes:\n",
            self.header_prefix,
            self.description,
            self.calls,
            crate::short_id(self.session),
            self.summary.trim()
        );
        out.push_str(&format!("- Applied to parent: {}\n", self.apply));
        for warning in self.warnings {
            out.push_str(&format!("- Warning: {warning}\n"));
        }

        if self.changed_files.is_empty() {
            out.push_str("- Changed files: none\n");
        } else {
            out.push_str(&format!(
                "- Changed files ({}):\n",
                self.changed_files.len()
            ));
            for file in self.changed_files {
                out.push_str(&format!("  - {file}\n"));
            }
        }

        if !self.diff.trim().is_empty() {
            let bounded = clip_diff(self.diff.trim_end(), MAX_WORKTREE_DIFF_BYTES);
            out.push_str("\nUnified diff:\n```diff\n");
            out.push_str(&bounded);
            out.push_str("\n```\n");
        }
        out
    }
}

/// One line saying what an apply did to the parent workspace, including what
/// a refusal or failure left unapplied.
pub(super) fn describe_apply(
    requested: bool,
    changed: &[ChangedFile],
    apply: &ApplyOutcome,
) -> String {
    if let Some(error) = &apply.error {
        return if apply.applied.is_empty() {
            format!(
                "NO. Refused or failed: {error:#}. Nothing was applied to the parent workspace."
            )
        } else {
            let applied: Vec<String> = apply.applied.iter().map(ToString::to_string).collect();
            format!(
                "PARTIAL. The apply stopped: {error:#}. Only these {} file(s) were applied (covered by /undo unless the error says a record could not be saved): {}. The other {} change(s) were not applied.",
                applied.len(),
                applied.join(", "),
                changed.len().saturating_sub(applied.len())
            )
        };
    }
    if !apply.applied.is_empty() {
        format!(
            "yes ({} files applied to parent workspace)",
            apply.applied.len()
        )
    } else if changed.is_empty() {
        "no (no file changes)".to_owned()
    } else if requested {
        "no (apply_patch did not modify parent)".to_owned()
    } else {
        "no (isolated worktree cleaned up; parent workspace untouched)".to_owned()
    }
}

/// `diff` within `limit` bytes, a cut marked with the limit.
fn clip_diff(diff: &str, limit: usize) -> String {
    clip_marked(diff, limit, &format!("\n[diff truncated to {limit} bytes]")).into_owned()
}

/// The child's own answer, when its run ended with one.
pub(crate) fn final_answer(messages: &[Message]) -> Option<String> {
    messages
        .last()
        .filter(|message| message.role == Role::Assistant && message.tool_calls.is_empty())
        .and_then(|message| message.content.clone())
        .filter(|text| !text.trim().is_empty())
}

/// What the parent receives when no report could be written. Reads become a
/// list of paths, since their content can be read again; the size limit goes
/// to what searches and listings found, which is what the subagent learned.
pub(super) fn evidence(
    description: &str,
    session: &str,
    calls: usize,
    reason: &str,
    history: &[Message],
) -> String {
    let requests = history
        .iter()
        .flat_map(|message| &message.tool_calls)
        .map(|call| (call.id.as_str(), call))
        .collect::<std::collections::HashMap<_, _>>();
    let mut reads = Vec::new();
    let mut findings = Vec::new();
    for message in history.iter().filter(|message| message.role == Role::Tool) {
        let Some(call) = message
            .tool_call_id
            .as_deref()
            .and_then(|id| requests.get(id))
        else {
            continue;
        };
        let result = message.content.as_deref().unwrap_or_default().trim();
        if result.starts_with("CANCELLED:") {
            continue;
        }
        let name = call.function.name.as_str();
        let summary = builder_tools::call_summary(name, &call.function.arguments);
        if name == "read_file" && !result.starts_with("ERROR:") {
            if !reads.contains(&summary) {
                reads.push(summary);
            }
        } else {
            findings.push((
                one_line(&format!("{name} {summary}"), EVIDENCE_REQUEST_BYTES),
                result,
            ));
        }
    }
    let mut text = format!(
        "{} · {} · {calls} tool calls · session {}\n\nThe subagent did not write a report ({}). Builder returns the evidence it gathered so the work need not be repeated. Excerpts are clipped; read cited paths for exact current source.\n",
        builder_tools::SUBAGENT_EVIDENCE,
        description.trim(),
        crate::short_id(session),
        one_line(reason, 300)
    );
    if !reads.is_empty() {
        text.push_str(&format!("\nRead ({}): {}\n", reads.len(), reads.join(", ")));
    }
    if findings.is_empty() {
        return text;
    }
    text.push_str("\nSearches and listings, in order:\n");
    let found = findings
        .iter()
        .filter(|(_, result)| !result.is_empty() && !result.starts_with("ERROR:"))
        .count();
    let fixed = text.len()
        + findings
            .iter()
            .map(|(request, _)| request.len() + 24)
            .sum::<usize>();
    let share = MAX_REPORT_BYTES.saturating_sub(fixed) / found.max(1);
    for (number, (request, result)) in findings.iter().enumerate() {
        let lines = result
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        if lines.is_empty() {
            text.push_str(&format!("{}. {request} → no results\n", number + 1));
            continue;
        }
        if result.starts_with("ERROR:") {
            text.push_str(&format!(
                "{}. {request} → {}\n",
                number + 1,
                one_line(lines[0], 160)
            ));
            continue;
        }
        text.push_str(&format!(
            "{}. {request} → {} line{}\n",
            number + 1,
            lines.len(),
            if lines.len() == 1 { "" } else { "s" }
        ));
        let mut room = share;
        for (shown, line) in lines.iter().enumerate() {
            let line = one_line(line, 160);
            if line.len() + 4 > room {
                text.push_str(&format!("   … {} more\n", lines.len() - shown));
                break;
            }
            room -= line.len() + 4;
            text.push_str(&format!("   {line}\n"));
        }
    }
    text
}

/// A report within `limit` bytes, a cut marked with the limit.
pub(crate) fn clip(report: &str, limit: usize) -> String {
    clip_marked(
        report,
        limit,
        &format!("\n[report truncated to {limit} bytes]"),
    )
    .into_owned()
}
