//! Completion is derived from durable execution facts, never assistant prose.
use anyhow::Result;
use builder_core::domain::research::ResearchRepository;
use builder_core::{
    domain::execution::{ExecutionRepository, ToolOutcome},
    domain::protocol::Role,
    domain::session::JournalRepository,
};
use builder_tools::Workspace;
use serde::Serialize;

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

    /// One line naming [`Self::failed_work`] and then [`Self::failed_calls`],
    /// if there are any.
    pub fn note(&self) -> Option<String> {
        let work = named(&self.failed_work).map(|names| match self.failed_work.len() {
            1 => format!("1 edit or check failed and was not redone: {names}"),
            count => format!("{count} edits or checks failed and were not redone: {names}"),
        });
        let calls = named(&self.failed_calls).map(|names| match self.failed_calls.len() {
            1 => format!("1 call failed and was not rerun successfully: {names}"),
            count => format!("{count} calls failed and were not rerun successfully: {names}"),
        });
        match (work, calls) {
            (Some(work), Some(calls)) => Some(format!("{work}. {calls}")),
            (work, calls) => work.or(calls),
        }
    }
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
/// - [`Outcome::Blocked`]: a call was denied or its outcome is uncertain, or
///   the research finish says blocked.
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
        return Ok(Assessment {
            outcome: Outcome::Pending,
            failed_work: Vec::new(),
            failed_calls: Vec::new(),
        });
    }
    // Full history survives automatic compaction; old turns cannot poison a
    // new instruction. A call run again with the same arguments, apart from
    // options that only shape how it runs or what it shows, or a file edited
    // again, replaces what its earlier attempt said.
    let history = store.history_messages(session)?;
    let outcomes = store.tool_outcomes(session)?;
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .map_or(0, |i| i + 1);
    let mut latest = std::collections::HashMap::new();
    let mut blocked = false;
    let mut last_finish = None;
    let results: std::collections::HashMap<_, _> = history[start..]
        .iter()
        .filter_map(|message| {
            message
                .tool_call_id
                .as_deref()
                .map(|id| (id, message.content.as_deref().unwrap_or_default()))
        })
        .collect();
    for (position, message) in history[start..].iter().enumerate() {
        for call in &message.tool_calls {
            let Some(outcome) = outcomes.get(&call.id) else {
                continue;
            };
            if *outcome == ToolOutcome::Failed
                && results.get(call.id.as_str()).is_some_and(|text| {
                    text.starts_with(crate::agent::PLAN_MODE_REFUSAL_PREFIX)
                        || crate::agent::handed_off(text)
                })
            {
                // Mechanical refusal while /plan mode is active, or a change
                // handed to the implementer, is a redirection, not a failed
                // execution.
                continue;
            }
            let mut outcome = *outcome;
            blocked |= matches!(outcome, ToolOutcome::Denied | ToolOutcome::Uncertain);
            let action = builder_tools::Action::from_call(call).ok();
            let mut weight = Weight::Other;
            if let Some(builder_tools::Action::Research { request }) = &action
                && outcome == ToolOutcome::Succeeded
            {
                if matches!(
                    request,
                    builder_core::domain::research::Request::Finish { .. }
                ) {
                    last_finish = Some(position);
                }
                if let Some(result) = results
                    .get(call.id.as_str())
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                {
                    // A check's command is one fact however it was run, by a
                    // verify or a recheck: its newest run stands, so a passing
                    // recheck redoes the failed verify it reruns. The call
                    // itself succeeded, and is recorded as such below.
                    if let Some(run) = crate::research::Run::of(request, &result) {
                        let measured = if run.passed() {
                            ToolOutcome::Succeeded
                        } else {
                            ToolOutcome::Failed
                        };
                        latest.insert(
                            ("research check".to_owned(), run.command().to_string()),
                            (
                                Weight::Check,
                                measured,
                                position,
                                label(&call.function.name, action.as_ref()),
                            ),
                        );
                    } else if result["passed"] == false || result["verdict"] == "needs_work" {
                        weight = Weight::Check;
                        outcome = ToolOutcome::Failed;
                    }
                }
            }
            // An edit is redone by any later edit of the same file, which
            // seldom repeats the failed one's arguments.
            let key = match action.as_ref().filter(|action| action.is_file_mutation()) {
                Some(edit) => {
                    let path = edit.target_path().unwrap_or_default();
                    if !workspace.is_outside(path) {
                        weight = Weight::Edit;
                    }
                    ("file edit".to_owned(), path.to_owned())
                }
                None => {
                    let mut arguments =
                        serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                            .unwrap_or(serde_json::Value::Null);
                    if let Some(object) = arguments.as_object_mut() {
                        for option in shaping_options(&call.function.name) {
                            object.remove(*option);
                        }
                    }
                    arguments.sort_all_objects();
                    // A review report sent back is settled by the next one,
                    // whatever it says, as an accepted report replaces the
                    // one before.
                    let key = if call.function.name == builder_tools::REVIEW_TOOL {
                        String::new()
                    } else {
                        arguments.to_string()
                    };
                    (call.function.name.clone(), key)
                }
            };
            let label = label(&call.function.name, action.as_ref());
            let entry = (weight, outcome, position, label);
            // The newest review stands for the work, whichever checks it
            // cites, as it does for a verified finish. One that ended without
            // a verdict never erases an active objection, while still recording
            // its own failure after an earlier pass.
            if let Some(builder_tools::Action::Research {
                request: builder_core::domain::research::Request::Review { .. },
            }) = &action
            {
                let key = ("research review".to_owned(), String::new());
                let keeps_objection = matches!(entry.0, Weight::Other)
                    && outcome == ToolOutcome::Failed
                    && latest.get(&key).is_some_and(|(w, o, ..)| {
                        matches!(w, Weight::Check) && *o == ToolOutcome::Failed
                    });
                if !keeps_objection {
                    latest.insert(key, entry);
                }
                continue;
            }
            latest.insert(key, entry);
        }
    }
    if blocked {
        return Ok(Assessment {
            outcome: Outcome::Blocked,
            failed_work: Vec::new(),
            failed_calls: Vec::new(),
        });
    }
    let research = crate::research::status_with_settings(store, session, workspace, settings)?;
    if research["finish_valid"] == true && research["outcome"] == "blocked" {
        return Ok(Assessment {
            outcome: Outcome::Blocked,
            failed_work: Vec::new(),
            failed_calls: Vec::new(),
        });
    }
    let verified = research["finish_valid"] == true && research["outcome"] == "verified";
    // A verified finish answers the failures recorded before it.
    let mut failures = latest
        .into_values()
        .filter(|(_, outcome, position, _)| {
            *outcome == ToolOutcome::Failed
                && !(verified && last_finish.is_some_and(|finish| finish > *position))
        })
        .collect::<Vec<_>>();
    failures.sort_by_key(|(_, _, position, _)| *position);
    let (judged, said): (Vec<_>, Vec<_>) = failures
        .into_iter()
        .partition(|(weight, ..)| matches!(weight, Weight::Check | Weight::Edit));
    let labels = |calls: Vec<(Weight, ToolOutcome, usize, String)>| {
        calls
            .into_iter()
            .map(|(.., label)| label)
            .collect::<Vec<_>>()
    };
    let (failed_work, failed_calls) = (labels(judged), labels(said));
    let outcome = if !failed_work.is_empty() {
        Outcome::Failed
    } else if verified && failed_calls.is_empty() {
        Outcome::Verified
    } else {
        Outcome::Unverified
    };
    Ok(Assessment {
        outcome,
        failed_work,
        failed_calls,
    })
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
fn label(name: &str, action: Option<&builder_tools::Action>) -> String {
    const LIMIT: usize = 80;
    let detail = match action {
        Some(builder_tools::Action::Shell { command, .. })
        | Some(builder_tools::Action::ShellBg { command, .. }) => {
            return clip(command.lines().next().unwrap_or_default().trim(), LIMIT);
        }
        Some(builder_tools::Action::Research { request }) => Some(request.operation()),
        Some(
            builder_tools::Action::Search { query, .. }
            | builder_tools::Action::CodeSearch { query, .. },
        ) => query.lines().next(),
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
