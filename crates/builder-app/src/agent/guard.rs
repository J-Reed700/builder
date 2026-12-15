//! Durable tool-state interpretation and replay/liveness guards.

use builder_core::{
    domain::execution::ToolOutcome,
    domain::protocol::{Message, Role, ToolCall},
};
use builder_tools::{Action, Risk};

pub(super) fn failed_tool_streak(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> usize {
    let mut failures = 0;
    for message in history {
        match message.role {
            Role::User => failures = 0,
            Role::Tool => {
                match message
                    .tool_call_id
                    .as_ref()
                    .and_then(|id| outcomes.get(id))
                {
                    // A call handed to the implementer did not fail.
                    Some(ToolOutcome::Failed)
                        if !message.content.as_deref().is_some_and(super::handed_off) =>
                    {
                        failures += 1;
                    }
                    Some(ToolOutcome::Changed) => failures = 0,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    failures
}

/// Consecutive tool calls without new inspection evidence or a file change,
/// counted over `history[since..]`. A run that hands the conversation to a
/// fresh model (a stall escalation) passes the journal length at the handoff
/// as `since`, so the new model starts a budget of its own.
pub(super) fn no_progress_streak(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
    since: usize,
) -> usize {
    let history = &history[since.min(history.len())..];
    let mut calls = std::collections::HashMap::new();
    let mut seen_evidence = std::collections::HashSet::new();
    let mut count = 0;
    for message in history {
        // A new message restarts the budget, but evidence already seen stays
        // seen: re-reading a file after "continue" is not a new finding.
        if message.role == Role::User {
            count = 0;
            calls.clear();
        }
        for call in &message.tool_calls {
            calls.insert(call.id.as_str(), call);
        }
        let Some(id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let Some(call) = calls.remove(id) else {
            continue;
        };
        if outcomes.get(id) == Some(&ToolOutcome::Changed) {
            count = 0;
            seen_evidence.clear();
        } else {
            let fresh_inspection = message
                .content
                .as_deref()
                .and_then(|result| fresh_inspection_evidence(call, result, outcomes.get(id)));
            if let Some(evidence) = fresh_inspection {
                if seen_evidence.insert(evidence) {
                    count = 0;
                } else {
                    count += 1;
                }
            } else {
                // Failed, denied, uncertain, and non-inspection calls consume
                // the liveness budget. Repeated evidence does too.
                count += 1;
            }
        }
    }
    count
}

/// Calls spent on the current todo item since the plan last moved: a file
/// change, a completed item, a new current item, or a new user instruction.
/// Reads never reset it, so paging through new ranges cannot look like
/// progress, and neither does a bare "continue", which asks for the same work.
/// Anything else the user says may change what the step needs, and a model
/// stripped of its tools cannot look at what the user just pointed to.
/// Checking work (verify, recheck, review, finish) is not spent on the item:
/// it neither counts nor resets, so measuring a finished step cannot push the
/// model into an edit the step does not need. The no-progress guard still
/// bounds it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct StepFocus {
    pub(super) calls: usize,
    /// The latest result was a failed file mutation; retrying it needs the
    /// file's current text.
    pub(super) edit_failed: bool,
}

pub(super) fn step_focus(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> StepFocus {
    use builder_core::domain::todo::List;
    let current = |list: &List| {
        list.current()
            .map(|(_, item)| item.content.trim().to_owned())
    };
    let mut calls = std::collections::HashMap::new();
    let mut plan: Option<List> = None;
    let mut focus = StepFocus::default();
    for message in history {
        if message.role == Role::User && !resumes(message) {
            focus = StepFocus::default();
        }
        for call in &message.tool_calls {
            calls.insert(call.id.as_str(), call);
        }
        let Some(id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let Some(call) = calls.remove(id) else {
            continue;
        };
        let action = Action::from_call(call);
        if action.as_ref().is_ok_and(Action::is_verification) {
            continue;
        }
        let outcome = outcomes.get(id);
        focus.edit_failed = false;
        if outcome == Some(&ToolOutcome::Changed) {
            focus.calls = 0;
            continue;
        }
        if outcome == Some(&ToolOutcome::Succeeded)
            && let Some(list) = List::from_call(call)
        {
            let moved = plan.as_ref().is_none_or(|old| {
                list.completed() > old.completed() || current(&list) != current(old)
            });
            plan = Some(list);
            if moved {
                focus.calls = 0;
                continue;
            }
        }
        focus.edit_failed = outcome == Some(&ToolOutcome::Failed)
            && action.is_ok_and(|action| action.is_file_mutation());
        focus.calls += 1;
    }
    focus
}

/// A message that only asks to resume, as typed after an interruption.
fn resumes(message: &Message) -> bool {
    let text = message
        .content
        .as_deref()
        .unwrap_or_default()
        .trim()
        .trim_end_matches(['.', '!'])
        .to_ascii_lowercase();
    matches!(
        text.as_str(),
        "continue" | "go on" | "keep going" | "carry on" | "resume" | "proceed"
    )
}

type InspectionEvidence = (String, String);

fn fresh_inspection_evidence(
    call: &ToolCall,
    result: &str,
    outcome: Option<&ToolOutcome>,
) -> Option<InspectionEvidence> {
    if outcome != Some(&ToolOutcome::Succeeded) || result.trim().is_empty() {
        return None;
    }
    let action = Action::from_call(call).ok()?;
    if !(action.is_inspection()
        || matches!(action, Action::CodeSearch { .. } | Action::Subagent { .. }))
    {
        return None;
    }
    Some((
        tool_signature(call),
        builder_core::domain::memory::digest(result.as_bytes()),
    ))
}

/// Select the smallest useful research schema from typed, durable activity
/// after the latest user instruction. This does not inspect prompt wording,
/// endpoint identity, or model output prose.
pub(super) fn tool_phase(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> builder_core::domain::research::Phase {
    let start = history
        .iter()
        .rposition(|message| message.role == Role::User)
        .map_or(0, |position| position + 1);
    phase_of(&history[start..], outcomes)
}

/// Whether the newest model response since the latest user instruction
/// changed a file, or asked for a change that was handed to the implementer
/// (its results follow it). Only that round counts: what came before it is
/// the routing's past, already acted on.
pub(super) fn round_changed_files(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> bool {
    let Some(start) = history
        .iter()
        .rposition(|message| matches!(message.role, Role::Assistant | Role::User))
    else {
        return false;
    };
    let round = &history[start..];
    round[0].role == Role::Assistant
        && (round[0]
            .tool_calls
            .iter()
            .any(|call| outcomes.get(&call.id) == Some(&ToolOutcome::Changed))
            || round[1..].iter().any(|message| {
                message.role == Role::Tool
                    && message
                        .content
                        .as_deref()
                        .is_some_and(super::hands_change_off)
            }))
}

/// Whether `history`, a session's active original messages, shows that its
/// implementation started: a todo list was saved, or a file changed (or was
/// handed to the implementer), at any point. The router enters
/// implementation on either and never goes back to planning by itself, so a
/// session that shows one was implementing when it was left.
pub(crate) fn implementation_started(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> bool {
    use builder_core::domain::research::Phase;
    builder_core::domain::todo::List::latest(history, outcomes).is_some()
        || matches!(
            phase_of(history, outcomes),
            Phase::Implement | Phase::Verify
        )
}

/// The furthest phase the tool calls in `messages` reached.
fn phase_of(
    messages: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> builder_core::domain::research::Phase {
    use builder_core::domain::research::{Phase, Request};
    let mut phase = Phase::Locate;
    for message in messages {
        // A file change the planner or a review asked for, handed to the
        // implementer, started implementation as surely as one that ran.
        if message.role == Role::Tool
            && message
                .content
                .as_deref()
                .is_some_and(super::hands_change_off)
            && phase_rank(&Phase::Implement) > phase_rank(&phase)
        {
            phase = Phase::Implement;
        }
        for call in &message.tool_calls {
            let Some(outcome) = outcomes.get(&call.id) else {
                continue;
            };
            if *outcome == ToolOutcome::Changed {
                phase = Phase::Verify;
                continue;
            }
            if *outcome != ToolOutcome::Succeeded {
                continue;
            }
            let Ok(action) = Action::from_call(call) else {
                continue;
            };
            let candidate = match action {
                Action::ReadFile { .. }
                | Action::Search { .. }
                | Action::CodeSearch { .. }
                | Action::ListFiles { .. }
                | Action::Subagent { .. } => Some(Phase::Diagnose),
                Action::Research { request } => match request {
                    Request::CandidateApply { .. }
                    | Request::Verify { .. }
                    | Request::Recheck { .. } => Some(Phase::Verify),
                    Request::Hypothesis { .. } | Request::CandidateTest { .. } => {
                        Some(Phase::Implement)
                    }
                    Request::Observe { .. }
                    | Request::Symbols { .. }
                    | Request::Semantic { .. }
                    | Request::Analyze { .. } => Some(Phase::Diagnose),
                    _ => None,
                },
                _ => None,
            };
            if let Some(candidate) = candidate
                && phase_rank(&candidate) > phase_rank(&phase)
            {
                phase = candidate;
            }
        }
    }
    phase
}

fn phase_rank(phase: &builder_core::domain::research::Phase) -> u8 {
    match phase {
        builder_core::domain::research::Phase::Locate => 0,
        builder_core::domain::research::Phase::Diagnose => 1,
        builder_core::domain::research::Phase::Implement => 2,
        builder_core::domain::research::Phase::Verify => 3,
    }
}

#[derive(Debug)]
pub(super) struct ToolRepetition {
    pub(super) name: String,
    pub(super) count: usize,
}

#[derive(Debug, Default)]
pub(super) struct ToolGuardState {
    pub(super) repetitions: std::collections::HashMap<String, ToolRepetition>,
    pub(super) blocked: std::collections::HashMap<String, ToolOutcome>,
}

#[derive(Debug)]
pub(super) struct GuardedCall {
    pub(super) signature: String,
    name: String,
    shell: bool,
}

pub(super) enum ToolGuardViolation<'a> {
    Blocked {
        call: &'a ToolCall,
        outcome: ToolOutcome,
    },
    Repeated {
        call: &'a ToolCall,
        prior_count: usize,
    },
}

pub(super) fn tool_signature(call: &ToolCall) -> String {
    let arguments = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
        .and_then(|mut value| {
            // Tool schemas preserve declaration order for constrained decoding;
            // action identity must still ignore argument object ordering.
            value.sort_all_objects();
            serde_json::to_string(&value)
        })
        .unwrap_or_else(|_| call.function.arguments.clone());
    format!("{}\0{arguments}", call.function.name)
}

pub(super) fn invalid_tool_call_id(calls: &[ToolCall]) -> Option<&str> {
    let mut seen = std::collections::HashSet::new();
    calls.iter().find_map(|call| {
        (call.id.is_empty() || !seen.insert(call.id.as_str())).then_some(call.id.as_str())
    })
}

pub(super) fn structurally_valid_tool_call(call: &ToolCall) -> bool {
    call.kind == "function"
        && !call.function.name.is_empty()
        && serde_json::from_str::<serde_json::Value>(&call.function.arguments)
            .is_ok_and(|arguments| arguments.is_object())
}

pub(super) fn guarded_call(call: &ToolCall) -> Option<GuardedCall> {
    let action = Action::from_call(call).ok()?;
    if action.risk() == Risk::Read && !matches!(&action, Action::MemoryUpsert { .. }) {
        return None;
    }
    let signature = match &action {
        // A timeout changes only how long Builder waits, not the command whose
        // side effects may already have happened.
        Action::Shell { command, .. } => format!(
            "shell\0{}",
            serde_json::to_string(command).unwrap_or_else(|_| command.clone())
        ),
        _ => serde_json::to_string(&action).unwrap_or_else(|_| tool_signature(call)),
    };
    Some(GuardedCall {
        signature,
        name: call.function.name.clone(),
        shell: matches!(action, Action::Shell { .. }),
    })
}

pub(super) fn tool_guard_violation<'a>(
    calls: impl IntoIterator<Item = &'a ToolCall>,
    state: &ToolGuardState,
    identical_shell_calls: usize,
) -> Option<ToolGuardViolation<'a>> {
    let mut projected = state
        .repetitions
        .iter()
        .map(|(signature, repetition)| (signature.clone(), repetition.count))
        .collect::<std::collections::HashMap<_, _>>();
    for call in calls {
        let Some(guarded) = guarded_call(call) else {
            continue;
        };
        if let Some(outcome) = state.blocked.get(&guarded.signature) {
            return Some(ToolGuardViolation::Blocked {
                call,
                outcome: *outcome,
            });
        }
        if !guarded.shell {
            continue;
        }
        let count = projected.entry(guarded.signature).or_default();
        if *count >= identical_shell_calls {
            return Some(ToolGuardViolation::Repeated {
                call,
                prior_count: *count,
            });
        }
        *count += 1;
    }
    None
}

pub(super) fn tool_guard_state(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> ToolGuardState {
    let mut pending = std::collections::HashMap::new();
    let mut state = ToolGuardState::default();
    for message in history {
        if message.role == Role::User {
            pending.clear();
            state = ToolGuardState::default();
        }
        for call in &message.tool_calls {
            pending.insert(call.id.as_str(), guarded_call(call));
        }
        let Some(id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let Some(Some(call)) = pending.remove(id) else {
            continue;
        };
        let outcome = outcomes.get(id).copied().unwrap_or(ToolOutcome::Unknown);
        if outcome == ToolOutcome::Changed {
            state.repetitions.clear();
        } else if call.shell {
            let repetition =
                state
                    .repetitions
                    .entry(call.signature.clone())
                    .or_insert(ToolRepetition {
                        name: call.name,
                        count: 0,
                    });
            repetition.count += 1;
        }
        if matches!(outcome, ToolOutcome::Denied | ToolOutcome::Uncertain) {
            state.blocked.insert(call.signature, outcome);
        }
    }
    state
}

pub(super) fn blocked_outcome_name(outcome: ToolOutcome) -> &'static str {
    match outcome {
        ToolOutcome::Denied => "denied",
        ToolOutcome::Uncertain => "uncertain",
        _ => "blocked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::Function;

    #[test]
    fn a_new_instruction_gives_a_stalled_step_its_tools_back() {
        let mut history = vec![Message::text(Role::User, "fix the course cascade")];
        let outcomes = std::collections::HashMap::new();
        for id in ["r1", "r2", "r3"] {
            let mut request = Message::text(Role::Assistant, "");
            request.tool_calls.push(ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: Function {
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "a.sql"}).to_string(),
                },
            });
            history.push(request);
            history.push(Message::tool(id, "create table".into()));
        }
        for resume in ["continue", "Continue.", " keep going! "] {
            history.push(Message::text(Role::User, resume));
            assert_eq!(
                step_focus(&history, &outcomes).calls,
                3,
                "{resume:?} asks for the same work"
            );
        }
        history.push(Message::text(
            Role::User,
            "hold on, I have existing data... make sure you're accounting for this",
        ));
        assert_eq!(step_focus(&history, &outcomes), StepFocus::default());
    }

    #[test]
    fn checking_work_neither_spends_nor_resets_the_step_budget() {
        let mut history = vec![Message::text(Role::User, "fix the course cascade")];
        let outcomes = std::collections::HashMap::new();
        let mut answer = |id: &str, name: &str, arguments: serde_json::Value| {
            let mut request = Message::text(Role::Assistant, "");
            request.tool_calls.push(ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: Function {
                    name: name.into(),
                    arguments: arguments.to_string(),
                },
            });
            history.push(request);
            history.push(Message::tool(id, "ok".into()));
            step_focus(&history, &outcomes).calls
        };
        assert_eq!(
            answer("r1", "read_file", serde_json::json!({"path": "a.sql"})),
            1
        );
        let recheck = builder_core::domain::research::Request::Recheck {
            verification_id: "check".into(),
        };
        assert_eq!(
            answer("v1", "research", serde_json::json!({"request": recheck})),
            1,
            "a recheck is not a step's work"
        );
        assert_eq!(
            answer("r2", "read_file", serde_json::json!({"path": "b.sql"})),
            2
        );
    }

    #[test]
    fn only_the_newest_round_of_a_turn_tells_whether_files_changed() {
        let call = |id: &str| {
            let mut request = Message::text(Role::Assistant, "");
            request.tool_calls.push(ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: Function {
                    name: "write_file".into(),
                    arguments: serde_json::json!({"path": "a.rs", "content": ""}).to_string(),
                },
            });
            request
        };
        let mut outcomes = std::collections::HashMap::new();
        let mut history = vec![Message::text(Role::User, "review it adversarially")];
        assert!(!round_changed_files(&history, &outcomes));

        // A change handed to the implementer from the plan (as journals kept
        // before reviews handed changes over have it) or from a review.
        for refusal in [
            super::super::IMPLEMENTATION_HANDOFF_REFUSAL,
            super::super::REVIEW_HANDOFF_REFUSAL,
        ] {
            let mut handed = history.clone();
            handed.push(call("w1"));
            handed.push(Message::tool("w1", refusal.into()));
            assert!(round_changed_files(&handed, &outcomes), "{refusal}");
        }

        history.push(call("w2"));
        history.push(Message::tool("w2", "wrote a.rs".into()));
        assert!(!round_changed_files(&history, &outcomes), "no change made");
        outcomes.insert("w2".to_owned(), ToolOutcome::Changed);
        assert!(round_changed_files(&history, &outcomes));

        // The next round's response, and the next turn, start afresh.
        let mut answered = history.clone();
        answered.push(Message::text(Role::Assistant, "Found two defects."));
        assert!(!round_changed_files(&answered, &outcomes));
        history.push(Message::text(Role::User, "and the tests?"));
        assert!(!round_changed_files(&history, &outcomes));
    }
}
