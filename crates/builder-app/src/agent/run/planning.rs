//! Round-level journal analysis, stall/repetition/failure guidance, and
//! macro-phase routing evaluation before model dispatch.

use super::{Access, Counters, LoopState, loop_turn::Turn};
use crate::agent::{
    Agent, AgentEvent, Repositories,
    guard::{
        failed_tool_streak, no_progress_streak, repeated_in_newest_round, tool_guard_state,
        tool_phase,
    },
    progress::{todo_continuation, todo_packet},
    routing::{RoundSignal, TransitionReason},
};
use anyhow::Result;
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role},
    research::Phase,
    todo::List as TodoList,
};
use builder_provider::Provider;
use std::collections::HashMap;

/// The durable facts about a round that both routing and the round's guidance
/// read, computed once.
pub(super) struct RoundFacts<'a> {
    pub(super) history: &'a [Message],
    pub(super) outcomes: &'a HashMap<String, ToolOutcome>,
    pub(super) phase: Phase,
    pub(super) todos: Option<TodoList>,
    /// Where the stall count starts (see [`Access::stall_handoff`]): a
    /// reviewer inherits the evidence, not the stall that brought it in.
    pub(super) stall_handoff: usize,
}

impl<'a> RoundFacts<'a> {
    pub(super) fn new<P>(
        agent: &Agent<P>,
        history: &'a [Message],
        outcomes: &'a HashMap<String, ToolOutcome>,
        stall_handoff: usize,
    ) -> Self {
        Self {
            history,
            outcomes,
            stall_handoff,
            phase: tool_phase(history, outcomes),
            todos: (agent.profile.tools && agent.profile.pipeline.todos)
                .then(|| TodoList::latest(history, outcomes))
                .flatten()
                .filter(|list| !list.is_finished()),
        }
    }

    fn signal(&self, state: &LoopState) -> RoundSignal {
        RoundSignal {
            tool_phase: self.phase.clone(),
            has_todo_list: self.todos.is_some(),
            stall_recoveries: state.counters.stall_recoveries,
            failure_recoveries: state.counters.failure_recoveries,
        }
    }
}

pub(super) struct RoundPlan {
    pub(super) guidance: Option<Message>,
    pub(super) continuation: Option<Message>,
    pub(super) todo_packet: Option<Message>,
}

/// What analyzing a round decided, with nothing yet announced: the plan for
/// the request, the counters the round leaves behind, and the events the
/// caller emits (or drops, when the round was analyzed before).
struct Analysis {
    plan: RoundPlan,
    counters: Counters,
    events: Vec<AgentEvent>,
}

impl<P: Provider, S: Repositories> Turn<'_, '_, P, S> {
    /// Analyze the round against the journal, and route it first when the
    /// router would have another profile answer it.
    pub(super) async fn plan_round<'m>(
        &mut self,
        history: &'m [Message],
        outcomes: &'m HashMap<String, ToolOutcome>,
    ) -> Result<(RoundFacts<'m>, RoundPlan)> {
        let mut facts = RoundFacts::new(
            self.access.agent(),
            history,
            outcomes,
            self.access.stall_handoff(),
        );
        // A round analyzed again, after an output-limit retry or a rejected
        // response, starts from the counters its first analysis started from
        // and does not repeat the events that analysis announced; otherwise
        // one stalled round would count as several.
        let reentered = self
            .state
            .round
            .is_some_and(|(len, _)| len == history.len());
        let round_start = match self.state.round {
            Some((len, counters)) if len == history.len() => counters,
            _ => self.state.counters,
        };
        self.state.round = Some((history.len(), round_start));
        let analysis = analyze_round(
            self.access.agent(),
            &facts,
            round_start,
            self.state.markup_rejections > 0,
        );
        self.state.counters = analysis.counters;
        if !reentered {
            analysis.events.into_iter().for_each(&mut *self.emit);
        }
        let mut round_plan = analysis.plan;

        // Evaluate swap-minimizing macro-phase routing BEFORE dispatching the
        // model request, so Planner → (single swap) → Implementer and optional
        // cloud escalation happen cleanly on phase boundaries.
        let Access::Routed { router, .. } = &self.access else {
            return Ok((facts, round_plan));
        };
        let proposal = router.propose_round(facts.signal(&self.state))?;
        let stall_escalation = proposal
            .transition()
            .is_some_and(|transition| transition.reason == TransitionReason::StallEscalation);
        if Box::pin(self.route(proposal)).await? {
            // The round's guidance, tools and thresholds must describe the
            // profile that will answer it. Analyze again from the counters
            // the round began with; its events were already announced. A
            // reviewer brought in by a stall starts from a clean slate, not
            // from the stall that brought it.
            let mut counters = round_start;
            if stall_escalation {
                counters.stall_recoveries = 0;
                counters.failure_recoveries = 0;
                if let Access::Routed { router, .. } = &mut self.access {
                    router.record_stall_handoff(history.len());
                }
                self.access.save_routing(self.store)?;
            }
            facts = RoundFacts::new(
                self.access.agent(),
                history,
                outcomes,
                self.access.stall_handoff(),
            );
            let reanalysis = analyze_round(
                self.access.agent(),
                &facts,
                counters,
                self.state.markup_rejections > 0,
            );
            self.state.counters = reanalysis.counters;
            round_plan = reanalysis.plan;
        }
        Ok((facts, round_plan))
    }

    /// A review that still owes its report ends with that report: if a prose
    /// answer was sent back, remind the model to call `review_report`.
    pub(super) fn ask_for_report(
        &self,
        round_plan: &mut RoundPlan,
        history: &[Message],
        outcomes: &HashMap<String, ToolOutcome>,
    ) {
        let owes_report = self.access.agent().review.is_some()
            && !crate::review::report::standing(history, outcomes).1;
        if owes_report && self.state.review_answers_rejected > 0 {
            // The rejected answer left the journal as it was: without this
            // the request would be the one that produced it.
            let rejected = self.state.review_answers_rejected;
            let note = Message::text(
                Role::System,
                format!(
                    "Sent back {rejected} time{}: a final answer does not end a review. Call review_report.",
                    if rejected == 1 { "" } else { "s" }
                ),
            );
            round_plan.guidance = combine_guidance(Some(note), round_plan.guidance.take());
        }
    }
}

/// Work out a round's guidance from the journal and the counters it starts
/// from. Pure: it announces nothing and changes nothing, so a round can be
/// analyzed again for another profile and the first result dropped. Nothing
/// here takes a tool away from the model: guidance answers real signals
/// (failed calls, an identical repeated request, a tool call written as
/// text), and the stall count only informs opt-in stall escalation routing.
fn analyze_round<P>(
    agent: &Agent<P>,
    facts: &RoundFacts,
    mut counters: Counters,
    markup_rejected: bool,
) -> Analysis {
    let mut events = Vec::new();
    let RoundFacts {
        history, outcomes, ..
    } = *facts;
    let pipeline = &agent.profile.pipeline;
    if no_progress_streak(history, outcomes, facts.stall_handoff) >= pipeline.progress_check_calls {
        counters.stall_recoveries += 1;
    } else {
        counters.stall_recoveries = 0;
    }
    let identical_shell_calls = pipeline.identical_shell_calls;
    let tool_guards = tool_guard_state(history, outcomes);
    let repeated = repeated_in_newest_round(history, &tool_guards, identical_shell_calls);
    let failed_calls = failed_tool_streak(history, outcomes);
    let todos = facts.todos.as_ref();

    let mut guidance = if failed_calls >= pipeline.failure_check_calls {
        if counters.failure_recoveries == 0 {
            events.push(AgentEvent::ExplorationRecovery {
                calls: failed_calls,
            });
        }
        counters.failure_recoveries += 1;
        Some(Message::text(
            Role::System,
            "Runtime tool failure recovery: repeated calls have failed. Read the recorded error and the operation-specific schema before trying again. For a failed exact-text edit, use current source from a targeted read to rebuild a minimal replacement; historical snippets are not current source. Preserve unrelated current values. A successful read does not erase earlier edit failures. Do not repeat identical invalid arguments. For research finish, supply only operation, outcome and explanation; verification_ids belong to review/learn. If no research plan is active, report completed work and actual results directly. A tool error is not successful evidence. If unable to correct the request, report unfinished work and the concrete blocker. Denials and uncertain outcomes remain binding.",
        ))
    } else {
        // A streak that ends (any successful call, a file change, or a new
        // message) closes its recovery; the next streak is announced afresh.
        counters.failure_recoveries = 0;
        None
    };

    if let Some(repeated) = repeated {
        events.push(AgentEvent::RepetitionNotice {
            name: repeated.name.clone(),
            count: repeated.count,
            limit: identical_shell_calls,
        });
        let warning = format!(
            "Runtime repetition check: the identical {} request already completed {} times since the latest user instruction or successful file edit. Do not request it again. Use its recorded result, choose a materially different action, or answer the user. A further identical request will not be run.",
            repeated.name, repeated.count
        );
        guidance = Some(append_guidance(guidance, &warning));
    }

    if markup_rejected {
        let warning = "Runtime tool-call check: your previous response wrote a tool call as text (<tool_call> or <function=...> markup), so it was not run and was not shown. Request tools only through the tool-calling interface, or answer in plain prose without tool markup.";
        guidance = Some(append_guidance(guidance, warning));
    }

    let continuation = guidance.is_some().then(|| {
        let mut text = "[Builder runtime continuation, not a new user request] Continue the unfinished task from the existing results. The original user instruction above is preserved verbatim; it is not a request to start the investigation again. Follow its actual constraints, not contradictory interpretations in a lossy summary. All configured tools remain available, including reads and verification. Never make placeholder or unrelated edits merely to demonstrate progress. Preserve the original user's requested final-answer format. If you cannot proceed, explain the specific blocker within that format.".to_owned();
        if let Some(list) = todos {
            text.push_str(&todo_continuation(list));
        }
        Message::text(Role::User, text)
    });

    Analysis {
        plan: RoundPlan {
            guidance,
            continuation,
            todo_packet: todos.map(todo_packet),
        },
        counters,
        events,
    }
}

pub(super) fn combine_guidance(
    workflow: Option<Message>,
    round: Option<Message>,
) -> Option<Message> {
    match (workflow, round) {
        (Some(w), Some(r)) => Some(Message::text(
            Role::System,
            format!(
                "{}\n\n{}",
                w.content.unwrap_or_default(),
                r.content.unwrap_or_default()
            ),
        )),
        (w, r) => w.or(r),
    }
}

/// `guidance` with `warning` appended, or `warning` alone.
fn append_guidance(guidance: Option<Message>, warning: &str) -> Message {
    match guidance {
        Some(mut message) => {
            let content = message.content.get_or_insert_with(String::new);
            content.push_str("\n\n");
            content.push_str(warning);
            message
        }
        None => Message::text(Role::System, warning),
    }
}
