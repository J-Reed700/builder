//! Model response validation, tool-call markup detection, completion gates,
//! and durable assistant message persistence.

use super::{BudgetEnd, LoopState};
use crate::agent::{
    Agent, AgentEvent, ApprovalMode,
    completion_gate::{CompletionGatePolicy, GateDecision},
    guard::{invalid_tool_call_id, structurally_valid_tool_call},
};
use anyhow::{Result, bail, ensure};
use builder_core::domain::{
    execution::{AttemptOutcome, ExecutionRepository, ToolOutcome},
    protocol::{Message, Role, ToolCall},
    research::ResearchRepository,
    session::JournalRepository,
};
use builder_provider::Provider;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// How many responses in a row may write a tool call as text before the run
/// stops and says the server is not parsing them.
const MARKUP_RETRIES: usize = 2;

pub(super) enum ResponseOutcome {
    Continue,
    Done,
    Committed,
}

/// A model's finished response and what it is judged against: the attempt it
/// belongs to, the tools offered, and the round facts needed by completion
/// gates.
pub(super) struct Response<'a> {
    pub(super) attempt: i64,
    pub(super) message: Message,
    pub(super) definitions: &'a [Value],
    pub(super) history: &'a [Message],
    pub(super) outcomes: &'a HashMap<String, ToolOutcome>,
    pub(super) plan_mode: bool,
    pub(super) budget_end: BudgetEnd,
    pub(super) remaining: Option<usize>,
}

struct GateRejection<'a> {
    audit_prefix: &'a str,
    notice: &'a str,
    exhausted_msg: String,
}

pub(super) fn handle_model_response<P: Provider>(
    agent: &Agent<P>,
    store: &mut (impl JournalRepository + ExecutionRepository + ResearchRepository),
    mut response: Response<'_>,
    state: &mut LoopState,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<ResponseOutcome> {
    validate_response_tool_calls(agent, store, response.attempt, &response.message.tool_calls)?;
    rename_reused_calls(&mut response.message, &store.used_call_ids(&agent.session)?);
    // A call to a tool not offered in this phase is answered with a crisp
    // redirection once the response is saved; it does not end the run and
    // keeps tool schemas 100% static for KV prefix caching.
    let unavailable: Vec<(ToolCall, String)> = response
        .message
        .tool_calls
        .iter()
        .filter_map(|call| {
            // A read-only run is not offered the tools it always refuses. A
            // call to one goes on to that refusal, which says why and counts
            // as denied, not as a mistake.
            let name = call.function.name.as_str();
            if agent.approval == ApprovalMode::ReadOnly && !builder_tools::offered_read_only(name) {
                return None;
            }
            disallowed_tool_reason(call, response.definitions).map(|reason| (call.clone(), reason))
        })
        .collect();
    // A tool call the server did not parse arrives as text. Taken as the
    // answer it would end the run with raw markup and the call never made.
    if response.message.tool_calls.is_empty()
        && agent.profile.tools
        && response
            .message
            .content
            .as_deref()
            .is_some_and(contains_tool_call_markup)
    {
        return reject_markup_response(store, response.attempt, state, emit);
    }
    state.markup_rejections = 0;

    if response.message.tool_calls.is_empty()
        && agent.profile.tools
        && let Some(outcome) = check_completion_gates(agent, store, &response, state, emit)?
    {
        return Ok(outcome);
    }

    store.append(&agent.session, &response.message)?;
    store.finish_attempt(response.attempt, AttemptOutcome::Complete, "")?;
    for (call, reason) in &unavailable {
        agent.refuse_call(store, call, reason.clone(), emit)?;
    }
    if response.message.tool_calls.is_empty() {
        return Ok(ResponseOutcome::Done);
    }
    Ok(ResponseOutcome::Committed)
}

fn validate_response_tool_calls<P: Provider>(
    agent: &Agent<P>,
    store: &mut impl ExecutionRepository,
    attempt: i64,
    tool_calls: &[ToolCall],
) -> Result<()> {
    if tool_calls.len() > agent.profile.pipeline.tool_calls_per_response {
        store.finish_attempt(
            attempt,
            AttemptOutcome::Failed,
            "Model returned an oversized tool batch",
        )?;
        bail!(
            "Model returned {} tool calls in one response; the configured limit is {}. The entire batch was rejected before execution. Session remains pending; send a follow-up or /retry.",
            tool_calls.len(),
            agent.profile.pipeline.tool_calls_per_response
        );
    }
    if tool_calls
        .iter()
        .any(|call| !structurally_valid_tool_call(call))
    {
        store.finish_attempt(
            attempt,
            AttemptOutcome::Failed,
            "Model returned a malformed tool call",
        )?;
        bail!(
            "Model returned a malformed tool call. The entire batch was rejected before persistence or execution. Session remains pending; send a follow-up or /retry."
        );
    }
    if let Some(id) = invalid_tool_call_id(tool_calls) {
        store.finish_attempt(
            attempt,
            AttemptOutcome::Failed,
            "Model used an empty or duplicate tool call ID within one response",
        )?;
        bail!(
            "Model used an empty or duplicate tool call ID {id:?} within one response. The entire batch was rejected before persistence or execution. Session remains pending; send a follow-up or /retry."
        );
    }
    Ok(())
}

/// Give every call whose id is in `used`, the ids of the session's earlier
/// calls, an id of its own. Some servers number the calls of each response
/// from zero; the journal finds a call's result by its id, so none may repeat.
/// The request a server gets back only has to pair each call with its result.
fn rename_reused_calls(message: &mut Message, used: &HashSet<String>) {
    for call in &mut message.tool_calls {
        if !used.contains(&call.id) {
            continue;
        }
        let fresh = format!("call_{}", uuid::Uuid::new_v4().simple());
        if let Some(state) = &mut message.provider_state {
            rename_in(&mut state.data, &call.id, &fresh);
        }
        call.id = fresh;
    }
}

/// Replace `old` by `new` wherever it is a whole string or key of `value`: the
/// state a provider wants back names the calls it belongs to.
fn rename_in(value: &mut Value, old: &str, new: &str) {
    match value {
        Value::String(text) if text == old => new.clone_into(text),
        Value::Array(items) => items.iter_mut().for_each(|item| rename_in(item, old, new)),
        Value::Object(fields) => {
            if let Some(field) = fields.remove(old) {
                fields.insert(new.to_owned(), field);
            }
            fields
                .iter_mut()
                .for_each(|(_, field)| rename_in(field, old, new));
        }
        _ => {}
    }
}

fn reject_markup_response(
    store: &mut impl ExecutionRepository,
    attempt: i64,
    state: &mut LoopState,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<ResponseOutcome> {
    store.finish_attempt(
        attempt,
        AttemptOutcome::Failed,
        "Model wrote a tool call as text instead of calling the tool",
    )?;
    state.markup_rejections += 1;
    ensure!(
        state.markup_rejections <= MARKUP_RETRIES,
        "The model kept writing tool calls as text instead of calling tools, so the server is not parsing its tool calls. Nothing was run. Check the server's tool-call support for this model (for llama.cpp: --jinja and a chat template with tools), then /retry. Session remains pending."
    );
    emit(AgentEvent::MemoryNotice(
        "The model wrote a tool call as text instead of calling the tool; it was not run. Asking again."
            .into(),
    ));
    Ok(ResponseOutcome::Continue)
}

fn check_completion_gates<P: Provider>(
    agent: &Agent<P>,
    store: &mut (impl JournalRepository + ExecutionRepository + ResearchRepository),
    response: &Response<'_>,
    state: &mut LoopState,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<Option<ResponseOutcome>> {
    let max_retries = agent.profile.pipeline.completion_retries;
    if agent.profile.pipeline.enabled
        && agent.profile.pipeline.planning
        && agent.profile.pipeline.completion_gate
    {
        let research_state = crate::research::status_with_settings(
            store,
            &agent.session,
            &agent.workspace,
            &agent.profile.pipeline,
        )?;
        if research_state["workflow_active"] == true && research_state["finish_valid"] != true {
            return reject_completion_gate(
                store,
                response.attempt,
                &response.message,
                state,
                max_retries,
                GateRejection {
                    audit_prefix: "Verification gate rejected final proposal",
                    notice: "Completion needs a research finish record: verify and review the criteria, or explicitly finish unverified/blocked.",
                    exhausted_msg: format!(
                        "Completion remains unverified after {max_retries} corrective rounds. Session is pending; inspect research status and finish with an honest outcome."
                    ),
                },
                emit,
            )
            .map(Some);
        }
    }
    if agent.review.is_some()
        && !crate::review::report::standing(response.history, response.outcomes).1
    {
        state.review_answers_rejected += 1;
        return reject_completion_gate(
            store,
            response.attempt,
            &response.message,
            state,
            max_retries,
            GateRejection {
                audit_prefix: "Review gate rejected final answer before an accepted review_report",
                notice: "The review ends with review_report: settle every checklist item and cite the calls behind each finding.",
                exhausted_msg: format!(
                    "The review still has no accepted review_report after {max_retries} corrective rounds. Session is pending; run /review again to restart it."
                ),
            },
            emit,
        )
        .map(Some);
    }
    if agent.profile.pipeline.enabled
        && agent.profile.pipeline.turn_completion_gate
        && !response.plan_mode
        && response.budget_end != BudgetEnd::Report
        && agent.approval != ApprovalMode::ReadOnly
        && agent.review.is_none()
        && response.remaining != Some(1)
        && let GateDecision::Block(receipt) = CompletionGatePolicy::evaluate(
            response.history,
            response.outcomes,
            agent.profile.pipeline.todos,
            state.completion_gate_passes,
        )
    {
        store.finish_attempt(
            response.attempt,
            AttemptOutcome::Failed,
            &format!("Completion gate blocked premature completion: {receipt}"),
        )?;
        state.completion_gate_passes += 1;
        state.completion_gate_notice = Some(Message::text(Role::System, receipt.clone()));
        emit(AgentEvent::MemoryNotice(receipt));
        return Ok(Some(ResponseOutcome::Continue));
    }
    Ok(None)
}

fn reject_completion_gate(
    store: &mut impl ExecutionRepository,
    attempt: i64,
    message: &Message,
    state: &mut LoopState,
    max_retries: usize,
    rejection: GateRejection<'_>,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<ResponseOutcome> {
    store.finish_attempt(
        attempt,
        AttemptOutcome::Failed,
        &format!(
            "{}: {}",
            rejection.audit_prefix,
            serde_json::to_string(message)?
        ),
    )?;
    state.verification_recoveries += 1;
    emit(AgentEvent::MemoryNotice(rejection.notice.into()));
    ensure!(
        state.verification_recoveries <= max_retries,
        "{}",
        rejection.exhausted_msg
    );
    Ok(ResponseOutcome::Continue)
}

/// Why a call to a tool not offered this round is not run. Plan mode is not
/// decided here: `Agent::execute` refuses a write or execute call, whatever
/// its source, at the one point where it would run.
fn disallowed_tool_reason(call: &ToolCall, definitions: &[Value]) -> Option<String> {
    let name = call.function.name.as_str();
    let known = definitions
        .iter()
        .any(|d| d["function"]["name"].as_str() == Some(name));
    (!known).then(|| {
        format!("NOT RUN: {name} is not available here. Use one of the tools you were given.")
    })
}

/// Whether `content` holds a tool call written out as text, in either form
/// chat templates use: Qwen's `<function=name>` followed by a
/// `<parameter=...>` or `</function>` (inside `<tool_call>` or bare), or
/// Hermes' `<tool_call>` followed by a JSON object naming the tool. Prose
/// that only mentions the tags has neither structure, and markup inside code
/// (a fenced block or a backtick span) is shown, not called.
pub(super) fn contains_tool_call_markup(content: &str) -> bool {
    let text = outside_code(content);
    let xml = text.match_indices("<function=").any(|(start, tag)| {
        let rest = &text[start + tag.len()..];
        rest.find('>').is_some_and(|end| {
            let body = rest[end + 1..].trim_start();
            is_tool_name(&rest[..end])
                && (body.starts_with("<parameter=") || body.starts_with("</function>"))
        })
    });
    let json = text.match_indices("<tool_call>").any(|(start, tag)| {
        let body = text[start + tag.len()..].trim_start();
        let first = serde_json::Deserializer::from_str(body)
            .into_iter::<serde_json::Value>()
            .next();
        matches!(
            first,
            Some(Ok(serde_json::Value::Object(call)))
                if call.get("name").and_then(serde_json::Value::as_str).is_some_and(is_tool_name)
        )
    });
    xml || json
}

/// Whether `name` could name a tool: a letter or `_`, then letters, digits,
/// `_`, `-` or `.`.
fn is_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// `content` with its code blanked out: fenced blocks (``` or ~~~) and
/// backtick spans within a line.
fn outside_code(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut fence: Option<&str> = None;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            }
            out.push('\n');
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fence = Some(&trimmed[..3]);
            out.push('\n');
            continue;
        }
        let mut rest = line;
        while let Some(open) = rest.find('`') {
            out.push_str(&rest[..open]);
            let span = &rest[open..];
            let ticks = span.len() - span.trim_start_matches('`').len();
            let body = &span[ticks..];
            match body.find(&span[..ticks]) {
                Some(close) => {
                    out.push(' ');
                    rest = &body[close + ticks..];
                }
                None => {
                    out.push_str(span);
                    rest = "";
                }
            }
        }
        out.push_str(rest);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_call_id_used_before_is_renamed_in_the_call_and_the_provider_state() {
        let mut message: Message = serde_json::from_value(json!({
            "role": "assistant",
            "tool_calls": [
                {"id": "call_0", "type": "function", "function": {"name": "a", "arguments": "{}"}},
                {"id": "call_1", "type": "function", "function": {"name": "b", "arguments": "{}"}}
            ]
        }))
        .unwrap();
        rename_reused_calls(&mut message, &HashSet::from(["call_0".to_owned()]));
        assert_ne!(message.tool_calls[0].id, "call_0");
        assert_eq!(message.tool_calls[1].id, "call_1");

        let mut state = json!({"items": [{"id": "call_0", "text": "call_0 ran"}], "call_0": 1});
        rename_in(&mut state, "call_0", "fresh");
        assert_eq!(
            state,
            json!({"items": [{"id": "fresh", "text": "call_0 ran"}], "fresh": 1})
        );
    }
}
