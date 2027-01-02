//! Completion is derived from durable execution facts, never assistant prose.
use anyhow::Result;
use builder_core::domain::research::{Request as ResearchRequest, ResearchRepository};
use builder_core::{
    domain::execution::{ExecutionRepository, ToolOutcome},
    domain::protocol::{Message, ToolCall},
    domain::session::JournalRepository,
};
use builder_tools::{Action, Workspace};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Verified,
    Unverified,
    Failed,
    Blocked,
    Pending,
}

impl Outcome {
    pub fn requires_attention(self) -> bool {
        matches!(self, Self::Failed | Self::Blocked | Self::Pending)
    }
}

/// The outcome, and the failed calls behind it worth a look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub outcome: Outcome,
    /// The checks and edits that make it [`Outcome::Failed`], named like
    /// [`Self::failed_calls`].
    pub failed_work: Vec<String>,
    /// Calls since the latest user message that failed and were not run
    /// again successfully, other than the checks and edits that decide
    /// [`Outcome::Failed`]: a command that exited nonzero, a read of a file
    /// that is not there. They keep a task from counting as verified, but
    /// they are said, not judged: a search that finds nothing exits nonzero,
    /// and an investigation routes around a dead end with another command.
    /// In call order, each named by its tool and command or path.
    pub failed_calls: Vec<String>,
    /// Calls a read-only run refused ([`crate::agent::READ_ONLY_REFUSAL`]),
    /// when they alone make it [`Outcome::Blocked`]: the answer was still
    /// given, without them.
    pub refused_read_only: Vec<String>,
}

impl Assessment {
    /// Whether the run should stop for a person to look: for
    /// [`Outcome::Failed`], [`Outcome::Blocked`] and [`Outcome::Pending`]
    /// always, and for any of [`Self::failed_calls`] when nobody is watching
    /// (`attended` false: a schedule, a noninteractive run), since nobody
    /// reads the note there and a missed failure costs more than a pause.
    pub fn requires_attention(&self, attended: bool) -> bool {
        self.outcome.requires_attention() || (!attended && !self.failed_calls.is_empty())
    }

    /// Whether an unattended read-only run did what it could: nothing failed,
    /// and only calls that need more than reading were refused. Nobody is
    /// there to allow them, and the next run would meet the same refusal.
    pub fn finished_read_only(&self) -> bool {
        !self.refused_read_only.is_empty()
            && self.failed_work.is_empty()
            && self.failed_calls.is_empty()
    }

    /// One line naming [`Self::failed_work`], [`Self::failed_calls`] and
    /// [`Self::refused_read_only`], if there are any.
    pub fn note(&self) -> Option<String> {
        let work = named(&self.failed_work).map(|names| match self.failed_work.len() {
            1 => format!("1 edit or check failed and was not redone: {names}"),
            count => format!("{count} edits or checks failed and were not redone: {names}"),
        });
        let calls = named(&self.failed_calls).map(|names| match self.failed_calls.len() {
            1 => format!("1 call failed and was not rerun successfully: {names}"),
            count => format!("{count} calls failed and were not rerun successfully: {names}"),
        });
        let refused = named(&self.refused_read_only)
            .map(|names| format!("Not run, because this task is read-only: {names}"));
        let notes: Vec<String> = [work, calls, refused].into_iter().flatten().collect();
        (!notes.is_empty()).then(|| notes.join(". "))
    }
}

/// Whether a `ToolOutcome::Failed` tool result is a mechanical mode or phase
/// redirection rather than a failed execution: `/plan` mode blocks,
/// planner-to-implementer handoffs, and automated review write blocks.
pub(super) fn is_mechanical_refusal(outcome: ToolOutcome, result: Option<&str>) -> bool {
    outcome == ToolOutcome::Failed
        && result.is_some_and(|text| {
            text.starts_with(crate::agent::PLAN_MODE_REFUSAL_PREFIX)
                || crate::agent::handed_off(text)
                || text.starts_with(crate::agent::REVIEW_MODE_WRITE_REFUSAL)
        })
}

/// The calls as a list, each distinct name once with how often it failed: a
/// script retried under the same first line is one thing to look at.
fn named(calls: &[String]) -> Option<String> {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for call in calls {
        match counts.iter_mut().find(|(name, _)| name == call) {
            Some((_, count)) => *count += 1,
            None => counts.push((call, 1)),
        }
    }
    (!counts.is_empty()).then(|| {
        counts
            .into_iter()
            .map(|(name, count)| match count {
                1 => format!("`{name}`"),
                count => format!("`{name}` ×{count}"),
            })
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// What a failure of the call means for the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Weight {
    /// A recorded research check or review: its failure fails the task.
    Check,
    /// A file edit: a failure fails the task until the file is changed.
    Edit,
    /// Anything else: a failure is reported, not judged.
    Other,
}

struct CallEntry {
    weight: Weight,
    outcome: ToolOutcome,
    position: usize,
    label: String,
}

#[derive(Default)]
struct TurnLedger {
    latest: HashMap<(String, String), CallEntry>,
    denied: bool,
    refused_read_only: Vec<String>,
    last_uncertain: Option<usize>,
    last_finish: Option<usize>,
}

pub fn assess(
    store: &(impl JournalRepository + ExecutionRepository + ResearchRepository),
    session: &str,
    workspace: &Workspace,
    settings: &builder_config::PipelineSettings,
) -> Result<Outcome> {
    Ok(assess_in_detail(store, session, workspace, settings)?.outcome)
}

/// Judge the task from its tool record since the latest user message.
///
/// - [`Outcome::Pending`]: calls are still waiting to run.
/// - [`Outcome::Blocked`]: a call was denied, or the research finish says
///   blocked, or a call's outcome is uncertain (it timed out, or was cut off)
///   and no verified finish was recorded after it.
/// - [`Outcome::Failed`]: the newest run of a recorded check's command failed,
///   whether a verify or a recheck ran it, or a review asked for more work and
///   no identical review passed since, or an edit failed and the file was not
///   changed since. A verified finish recorded after the failure
///   clears it. An edit of a path outside the workspace is no such edit: the
///   file tools never write there, so nothing of the task was left half done
///   and no later edit could redo it. It is named with the other calls.
/// - [`Outcome::Verified`]: a valid verified research finish, and no failed
///   call after it.
/// - [`Outcome::Unverified`]: otherwise. A final answer proves only that
///   generation ended.
pub fn assess_in_detail(
    store: &(impl JournalRepository + ExecutionRepository + ResearchRepository),
    session: &str,
    workspace: &Workspace,
    settings: &builder_config::PipelineSettings,
) -> Result<Assessment> {
    let history = store.messages(session)?;
    if crate::agent::pending(&history) {
        return Ok(empty_assessment(Outcome::Pending));
    }
    // Full history survives automatic compaction; old turns cannot poison a
    // new instruction. A call run again with the same arguments, apart from
    // options that only shape how it runs or what it shows, or a file edited
    // again, replaces what its earlier attempt said.
    let history = store.history_messages(session)?;
    let outcomes = store.tool_outcomes(session)?;
    let slice = active_turn_slice(&history);
    let results = tool_results_index(slice);

    let mut ledger = TurnLedger::default();
    for (position, message) in slice.iter().enumerate() {
        for call in &message.tool_calls {
            let Some(&outcome) = outcomes.get(&call.id) else {
                continue;
            };
            record_turn_call(
                &mut ledger,
                call,
                position,
                outcome,
                results.get(call.id.as_str()).copied(),
                workspace,
            );
        }
    }
    if ledger.denied {
        return Ok(empty_assessment(Outcome::Blocked));
    }
    let research = crate::research::status_with_settings(store, session, workspace, settings)?;
    let finished = |outcome| research["finish_valid"] == true && research["outcome"] == outcome;
    let verified = finished("verified");
    // The finish was judged on the workspace as such a call left it.
    let settled = verified && ledger.last_finish > ledger.last_uncertain;
    if finished("blocked") || (ledger.last_uncertain.is_some() && !settled) {
        return Ok(empty_assessment(Outcome::Blocked));
    }
    let mut assessment = summarize_assessment(ledger.latest, verified, ledger.last_finish);
    if !ledger.refused_read_only.is_empty() {
        if assessment.outcome != Outcome::Failed {
            assessment.outcome = Outcome::Blocked;
        }
        assessment.refused_read_only = ledger.refused_read_only;
    }
    Ok(assessment)
}

fn empty_assessment(outcome: Outcome) -> Assessment {
    Assessment {
        outcome,
        failed_work: Vec::new(),
        failed_calls: Vec::new(),
        refused_read_only: Vec::new(),
    }
}

fn active_turn_slice(history: &[Message]) -> &[Message] {
    let start = history
        .iter()
        .rposition(Message::starts_work)
        .map_or(0, |i| i + 1);
    &history[start..]
}

fn tool_results_index(slice: &[Message]) -> HashMap<&str, &str> {
    slice
        .iter()
        .filter_map(|message| {
            message
                .tool_call_id
                .as_deref()
                .map(|id| (id, message.content.as_deref().unwrap_or_default()))
        })
        .collect()
}

fn record_turn_call(
    ledger: &mut TurnLedger,
    call: &ToolCall,
    position: usize,
    mut outcome: ToolOutcome,
    result_text: Option<&str>,
    workspace: &Workspace,
) {
    if is_mechanical_refusal(outcome, result_text) {
        return;
    }
    let action = Action::from_call(call).ok();
    let call_label = label(&call.function.name, action.as_ref());
    match outcome {
        ToolOutcome::Denied
            if result_text
                .is_some_and(|text| text.starts_with(crate::agent::READ_ONLY_REFUSAL)) =>
        {
            ledger.refused_read_only.push(call_label);
            return;
        }
        ToolOutcome::Denied => ledger.denied = true,
        ToolOutcome::Uncertain => ledger.last_uncertain = Some(position),
        _ => {}
    }
    let mut weight = Weight::Other;

    if let Some(Action::Research { request }) = &action
        && outcome == ToolOutcome::Succeeded
    {
        if matches!(request, ResearchRequest::Finish { .. }) {
            ledger.last_finish = Some(position);
        }
        classify_research_result(
            ledger,
            request,
            result_text,
            position,
            &call_label,
            &mut weight,
            &mut outcome,
        );
    }

    let (edit_weight, key) = call_dedup_key(call, action.as_ref(), workspace);
    if let Some(edit_weight) = edit_weight {
        weight = edit_weight;
    }
    let entry = CallEntry {
        weight,
        outcome,
        position,
        label: call_label,
    };

    if matches!(
        &action,
        Some(Action::Research {
            request: ResearchRequest::Review { .. }
        })
    ) {
        insert_review_entry(&mut ledger.latest, entry);
    } else {
        ledger.latest.insert(key, entry);
    }
}

fn classify_research_result(
    ledger: &mut TurnLedger,
    request: &ResearchRequest,
    result_text: Option<&str>,
    position: usize,
    call_label: &str,
    weight: &mut Weight,
    outcome: &mut ToolOutcome,
) {
    let Some(result) =
        result_text.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
    else {
        return;
    };
    // A check's command is one fact however it was run, by a verify or a
    // recheck: its newest run stands, so a passing recheck redoes the failed
    // verify it reruns. The call itself succeeded, and is recorded as such below.
    if let Some(run) = crate::research::Run::of(request, &result) {
        let measured = if run.passed() {
            ToolOutcome::Succeeded
        } else {
            ToolOutcome::Failed
        };
        ledger.latest.insert(
            ("research check".to_owned(), run.command().to_string()),
            CallEntry {
                weight: Weight::Check,
                outcome: measured,
                position,
                label: call_label.to_owned(),
            },
        );
    } else if result["passed"] == false || result["verdict"] == "needs_work" {
        *weight = Weight::Check;
        *outcome = ToolOutcome::Failed;
    }
}

/// Deduplication key for a tool call, plus `Some(Weight::Edit)` when it is an
/// in-workspace file mutation.
fn call_dedup_key(
    call: &ToolCall,
    action: Option<&Action>,
    workspace: &Workspace,
) -> (Option<Weight>, (String, String)) {
    // An edit is redone by any later edit of the same file, which seldom
    // repeats the failed one's arguments.
    if let Some(edit) = action.filter(|action| action.is_file_mutation()) {
        let path = edit.target_path().unwrap_or_default();
        let weight = (!workspace.is_outside(path)).then_some(Weight::Edit);
        return (weight, ("file edit".to_owned(), path.to_owned()));
    }
    let mut arguments = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
        .unwrap_or(serde_json::Value::Null);
    if let Some(object) = arguments.as_object_mut() {
        for option in shaping_options(&call.function.name) {
            object.remove(*option);
        }
    }
    arguments.sort_all_objects();
    // A review report sent back is settled by the next one, whatever it says,
    // as an accepted report replaces the one before.
    let key = if call.function.name == builder_tools::REVIEW_TOOL {
        String::new()
    } else {
        arguments.to_string()
    };
    (None, (call.function.name.clone(), key))
}

/// The newest review stands for the work, whichever checks it cites, as it
/// does for a verified finish. One that ended without a verdict never erases
/// an active objection, while still recording its own failure after an earlier
/// pass.
fn insert_review_entry(latest: &mut HashMap<(String, String), CallEntry>, entry: CallEntry) {
    let key = ("research review".to_owned(), String::new());
    let keeps_objection = matches!(entry.weight, Weight::Other)
        && entry.outcome == ToolOutcome::Failed
        && latest.get(&key).is_some_and(|prev| {
            matches!(prev.weight, Weight::Check) && prev.outcome == ToolOutcome::Failed
        });
    if !keeps_objection {
        latest.insert(key, entry);
    }
}

fn summarize_assessment(
    latest: HashMap<(String, String), CallEntry>,
    verified: bool,
    last_finish: Option<usize>,
) -> Assessment {
    // A verified finish answers the failures recorded before it.
    let mut failures = latest
        .into_values()
        .filter(|entry| {
            entry.outcome == ToolOutcome::Failed
                && !(verified && last_finish.is_some_and(|finish| finish > entry.position))
        })
        .collect::<Vec<_>>();
    failures.sort_by_key(|entry| entry.position);
    let (judged, said): (Vec<_>, Vec<_>) = failures
        .into_iter()
        .partition(|entry| matches!(entry.weight, Weight::Check | Weight::Edit));
    let failed_work: Vec<String> = judged.into_iter().map(|entry| entry.label).collect();
    let failed_calls: Vec<String> = said.into_iter().map(|entry| entry.label).collect();
    let outcome = if !failed_work.is_empty() {
        Outcome::Failed
    } else if verified && failed_calls.is_empty() {
        Outcome::Verified
    } else {
        Outcome::Unverified
    };
    Assessment {
        outcome,
        failed_work,
        failed_calls,
        refused_read_only: Vec::new(),
    }
}

/// Arguments that shape how a call runs or what it shows, not what it is
/// for. A call rerun with only these changed is the same call run again: a
/// search refused for its `context_lines` and rerun with fewer, or a read
/// whose line range ran past the end and was read again whole.
fn shaping_options(tool: &str) -> &'static [&'static str] {
    match tool {
        "shell" => &["timeout_secs"],
        "search" => &["context_lines", "regex", "case_insensitive"],
        "read_file" => &["start_line", "end_line"],
        "code_search" => &["limit"],
        _ => &[],
    }
}

/// A failed call as the user would recognize it: a command by its first line,
/// a file tool by its path, a search by its query, a research step by its
/// operation.
fn label(name: &str, action: Option<&Action>) -> String {
    const LIMIT: usize = 80;
    let detail = match action {
        Some(Action::Shell { command, .. }) | Some(Action::ShellBg { command, .. }) => {
            return clip(command.lines().next().unwrap_or_default().trim(), LIMIT);
        }
        Some(Action::Research { request }) => Some(request.operation()),
        Some(Action::Search { query, .. } | Action::CodeSearch { query, .. }) => {
            query.lines().next()
        }
        Some(action) => action.target_path(),
        None => None,
    };
    match detail {
        Some(detail) => clip(&format!("{name} {detail}"), LIMIT),
        None => name.to_owned(),
    }
}

fn clip(text: &str, limit: usize) -> String {
    builder_core::text::clip_marked(text, limit, builder_core::text::ELLIPSIS).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{
        IMPLEMENTATION_HANDOFF_FOLLOWUP, IMPLEMENTATION_HANDOFF_REFUSAL, PLAN_MODE_REFUSAL,
        REVIEW_MODE_WRITE_REFUSAL,
    };

    #[test]
    fn mechanical_refusals_cover_plan_handoff_and_review_blocks_only() {
        for text in [
            PLAN_MODE_REFUSAL,
            IMPLEMENTATION_HANDOFF_REFUSAL,
            IMPLEMENTATION_HANDOFF_FOLLOWUP,
            REVIEW_MODE_WRITE_REFUSAL,
        ] {
            assert!(
                is_mechanical_refusal(ToolOutcome::Failed, Some(text)),
                "expected refusal to be ignored: {text}"
            );
            assert!(
                !is_mechanical_refusal(ToolOutcome::Succeeded, Some(text)),
                "non-failed outcome must not match refusal"
            );
        }
        for genuine_error in [
            "ERROR: old text not found",
            "DENIED: invalid token",
            "exit status 1",
        ] {
            assert!(
                !is_mechanical_refusal(ToolOutcome::Failed, Some(genuine_error)),
                "genuine error must not be ignored: {genuine_error}"
            );
        }
        assert!(!is_mechanical_refusal(ToolOutcome::Failed, None));
    }
}
