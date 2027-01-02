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
            Role::User if message.starts_work() => failures = 0,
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
                    // Consecutive failures only: any call that worked ends
                    // the streak.
                    Some(ToolOutcome::Changed | ToolOutcome::Succeeded) => failures = 0,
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

/// Rounds in a row that only repeat calls already made, with the results they
/// already had, at which a run stops. Checking on a slow job every half
/// minute stays under it for most of an hour.
pub(super) const MAX_REPEATED_ROUNDS: usize = 100;

/// The model rounds at the end of `history` in which every call was one made
/// before and got the result it got before. A file change or a message from
/// the user starts over: the same call can then mean something new.
pub(super) fn repeated_rounds(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> usize {
    let mut calls = std::collections::HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut count = 0;
    for message in history {
        if message.role == Role::User {
            count = 0;
            seen.clear();
        }
        if !message.tool_calls.is_empty() {
            count += 1;
            for call in &message.tool_calls {
                calls.insert(call.id.as_str(), &call.function);
            }
        }
        let Some((id, function)) = message
            .tool_call_id
            .as_deref()
            .and_then(|id| Some((id, calls.remove(id)?)))
        else {
            continue;
        };
        let result = message.content.as_deref().unwrap_or_default();
        if outcomes.get(id) == Some(&ToolOutcome::Changed) {
            count = 0;
            seen.clear();
        } else if !result.starts_with(super::read_dedup::POINTER_PREFIX)
            && seen.insert((&function.name, &function.arguments, result))
        {
            count = 0;
        }
    }
    count
}

type InspectionEvidence = (String, String);

fn fresh_inspection_evidence(
    call: &ToolCall,
    result: &str,
    outcome: Option<&ToolOutcome>,
) -> Option<InspectionEvidence> {
    // A pointer to an earlier result is a repeat, whatever its text.
    if outcome != Some(&ToolOutcome::Succeeded)
        || result.trim().is_empty()
        || result.starts_with(super::read_dedup::POINTER_PREFIX)
    {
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
        .rposition(Message::starts_work)
        .map_or(0, |position| position + 1);
    phase_of(&history[start..], outcomes)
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
        // A file change handed to the implementer started implementation as
        // surely as one that ran.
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

#[cfg(test)]
#[derive(Debug)]
pub(super) struct GuardedCall {
    pub(super) signature: String,
}

#[derive(Debug)]
struct TrackedCall {
    signature: String,
    name: String,
    shell: bool,
    blockable: bool,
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

fn tracked_call(call: &ToolCall) -> Option<TrackedCall> {
    let action = Action::from_call(call).ok()?;
    let blockable = action.risk() != Risk::Read || matches!(&action, Action::MemoryUpsert { .. });
    let signature = match &action {
        // A timeout changes only how long Builder waits, not the command whose
        // side effects may already have happened.
        Action::Shell { command, .. } => format!(
            "shell\0{}",
            serde_json::to_string(command).unwrap_or_else(|_| command.clone())
        ),
        _ => serde_json::to_string(&action).unwrap_or_else(|_| tool_signature(call)),
    };
    Some(TrackedCall {
        signature,
        name: call.function.name.clone(),
        shell: matches!(action, Action::Shell { .. }),
        blockable,
    })
}

/// Calls that can carry binding `Denied`/`Uncertain` execution constraints:
/// mutations, executions, and memory writes only.
#[cfg(test)]
pub(super) fn guarded_call(call: &ToolCall) -> Option<GuardedCall> {
    let tracked = tracked_call(call)?;
    if !tracked.blockable {
        return None;
    }
    Some(GuardedCall {
        signature: tracked.signature,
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
        let Some(tracked) = tracked_call(call) else {
            continue;
        };
        if tracked.blockable
            && let Some(outcome) = state.blocked.get(&tracked.signature)
        {
            return Some(ToolGuardViolation::Blocked {
                call,
                outcome: *outcome,
            });
        }
        let count = projected.entry(tracked.signature).or_default();
        if *count >= identical_shell_calls {
            return Some(ToolGuardViolation::Repeated {
                call,
                prior_count: *count,
            });
        }
        if tracked.shell {
            *count += 1;
        }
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
        if message.starts_work() {
            pending.clear();
            state = ToolGuardState::default();
        }
        for call in &message.tool_calls {
            pending.insert(call.id.as_str(), tracked_call(call));
        }
        let Some(id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let Some(Some(call)) = pending.remove(id) else {
            continue;
        };
        let outcome = outcomes.get(id).copied().unwrap_or(ToolOutcome::Unknown);
        // A call Builder refused never ran, so it repeats nothing.
        let refused = outcome == ToolOutcome::Failed
            && message
                .content
                .as_deref()
                .is_some_and(|text| text.starts_with(super::REFUSAL_PREFIX));
        // A denied call that changes nothing is not blocked outright, since the
        // rule may allow it with other arguments, but the same request again is
        // a repeat like any other.
        let denied_read = !call.blockable && outcome == ToolOutcome::Denied;
        if outcome == ToolOutcome::Changed {
            state.repetitions.clear();
        } else if !refused && (call.shell || denied_read || outcome == ToolOutcome::Failed) {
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
        if call.blockable && matches!(outcome, ToolOutcome::Denied | ToolOutcome::Uncertain) {
            state.blocked.insert(call.signature, outcome);
        }
    }
    state
}

/// The most repeated call that the newest round asked for and that has run
/// `limit` times. Earlier rounds do not count: a model that went on to other
/// work repeats nothing, however often it ran a call before.
pub(super) fn repeated_in_newest_round<'a>(
    history: &[Message],
    state: &'a ToolGuardState,
    limit: usize,
) -> Option<&'a ToolRepetition> {
    let round = history.iter().rfind(|m| m.role == Role::Assistant)?;
    round
        .tool_calls
        .iter()
        .filter_map(|call| state.repetitions.get(&tracked_call(call)?.signature))
        .filter(|repetition| repetition.count >= limit)
        .max_by_key(|repetition| repetition.count)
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
    fn repeated_failing_non_shell_tools_are_detected_and_blocked() {
        let make_call = |id: &str, name: &str, args: serde_json::Value| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: args.to_string(),
            },
        };
        let mut history = vec![Message::text(Role::User, "fix it")];
        let mut outcomes = std::collections::HashMap::new();
        let bad_edit = serde_json::json!({"path": "a.rs", "old": "missing", "new": "x"});
        for i in 0..3 {
            let id = format!("e{i}");
            let mut msg = Message::text(Role::Assistant, "");
            msg.tool_calls
                .push(make_call(&id, "edit_file", bad_edit.clone()));
            history.push(msg);
            history.push(Message::tool(&id, "ERROR: old text not found".into()));
            outcomes.insert(id, ToolOutcome::Failed);
        }
        let state = tool_guard_state(&history, &outcomes);
        let next = make_call("e3", "edit_file", bad_edit);
        assert!(matches!(
            tool_guard_violation([&next], &state, 3),
            Some(ToolGuardViolation::Repeated { prior_count: 3, .. })
        ));

        // Succeeding read_file repeats are never blocked by failing-tool repetition.
        let mut read_history = vec![Message::text(Role::User, "inspect")];
        let mut read_outcomes = std::collections::HashMap::new();
        let read_args = serde_json::json!({"path": "a.rs"});
        for i in 0..5 {
            let id = format!("r{i}");
            let mut msg = Message::text(Role::Assistant, "");
            msg.tool_calls
                .push(make_call(&id, "read_file", read_args.clone()));
            read_history.push(msg);
            read_history.push(Message::tool(&id, "ok".into()));
            read_outcomes.insert(id, ToolOutcome::Succeeded);
        }
        let read_state = tool_guard_state(&read_history, &read_outcomes);
        let next_read = make_call("r5", "read_file", read_args);
        assert!(tool_guard_violation([&next_read], &read_state, 3).is_none());
    }

    #[test]
    fn only_rounds_that_repeat_a_call_and_its_result_count_as_repeated() {
        let mut history = vec![Message::text(Role::User, "look")];
        let mut outcomes = std::collections::HashMap::new();
        let mut round = |history: &mut Vec<Message>, path: &str, result: &str, outcome| {
            let id = format!("c{}", history.len());
            let mut call = Message::text(Role::Assistant, "");
            call.tool_calls.push(ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: Function {
                    name: "read_file".into(),
                    arguments: serde_json::json!({ "path": path }).to_string(),
                },
            });
            history.push(call);
            history.push(Message::tool(&id, result.into()));
            outcomes.insert(id, outcome);
            repeated_rounds(history, &outcomes)
        };
        let ok = ToolOutcome::Succeeded;
        assert_eq!(round(&mut history, "a", "one", ok), 0);
        assert_eq!(round(&mut history, "b", "two", ok), 0);
        // Going back and forth between known answers is a repeat.
        assert_eq!(round(&mut history, "a", "one", ok), 1);
        assert_eq!(round(&mut history, "b", "two", ok), 2);
        // A new result of an old call is news, and so is any file change.
        assert_eq!(round(&mut history, "a", "three", ok), 0);
        assert_eq!(round(&mut history, "a", "three", ok), 1);
        assert_eq!(round(&mut history, "x", "", ToolOutcome::Changed), 0);
        assert_eq!(round(&mut history, "a", "three", ok), 0);
        assert_eq!(round(&mut history, "a", "three", ok), 1);
        history.push(Message::text(Role::User, "again"));
        assert_eq!(round(&mut history, "a", "three", ok), 0);
    }
}
