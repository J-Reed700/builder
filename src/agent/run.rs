//! Model-round orchestration. Persist only complete, validated responses.
use super::guard::{
    failed_tool_streak, invalid_tool_call_id, no_progress_streak, step_focus,
    structurally_valid_tool_call, tool_guard_state, tool_phase,
};
use super::progress::{
    Focus, FocusStage, Nudge, ReadLog, edit_focus, planning_reminder, progress_guidance,
    progress_nudge, todo_continuation, todo_packet,
};
use super::routing::{RoundSignal, RouteTransition, TransitionReason, has_implementation_activity};
use super::{
    Agent, AgentEvent, ApprovalMode, CONTEXT_HEADROOM, MIN_PROBED_CONTEXT, PLAN_MODE_REFUSAL,
    RunOptions, allowance::OutputAllowance, pending, request::RequestContext, subagent_slots,
};
use crate::instructions::ReportedWarnings;
use anyhow::{Result, bail, ensure};
use builder_core::{
    config::{Profile, SessionRuntimeConfig},
    protocol::{Message, Role, ToolCall},
    research::Phase,
    store::{AttemptOutcome, Store, ToolOutcome},
    todo::List as TodoList,
};
use builder_provider::{Event, OutputLimit, Provider};
use builder_tools::{Action, Risk};
use serde_json::Value;
use std::collections::HashMap;

/// How a run ends at an explicit round cap or, for a reporting run, a full
/// context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BudgetEnd {
    /// Stop with the last requested calls saved for `/retry`.
    Pause,
    /// Run the last round's calls and return, leaving the caller to ask for
    /// the answer. A run whose only product is that answer, such as a
    /// subagent's report, returns where it would otherwise compact:
    /// summarizing costs a slow local model many minutes and drops the detail
    /// the answer needs. Its profile should disable automatic compaction.
    Report,
}

enum AgentAccess<'a, P> {
    Shared(&'a Agent<P>),
    Mutable(&'a mut Agent<P>),
}

impl<P> AgentAccess<'_, P> {
    fn as_ref(&self) -> &Agent<P> {
        match self {
            Self::Shared(agent) => agent,
            Self::Mutable(agent) => agent,
        }
    }

    fn as_mut(&mut self) -> Option<&mut Agent<P>> {
        match self {
            Self::Shared(_) => None,
            Self::Mutable(agent) => Some(agent),
        }
    }
}

#[derive(Default)]
struct LoopState {
    exploration_rounds: usize,
    verification_recoveries: usize,
    failure_recoveries: usize,
    conclusion_rejections: usize,
    nudged: usize,
    focused: Option<FocusStage>,
}

struct RoundPlan {
    phase: Phase,
    no_progress_calls: usize,
    max_no_progress_calls: usize,
    has_todo_list: bool,
    has_implementation_activity: bool,
    focus_meta: Option<FocusMeta>,
    force_conclusion: bool,
    restrict_discovery: bool,
    guidance: Option<Message>,
    continuation: Option<Message>,
    todo_packet: Option<Message>,
}

struct FocusMeta {
    stage: FocusStage,
    step: (usize, usize),
    item: String,
    edit_failed: bool,
}

impl<P: Provider> Agent<P> {
    pub async fn run(
        &self,
        store: &mut Store,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Action) -> bool,
    ) -> Result<()> {
        let mut allowance = OutputAllowance::new(self.profile.max_output_tokens);
        self.run_until(store, emit, approve, BudgetEnd::Pause, &mut allowance)
            .await
    }

    /// Run with interactive options such as `/plan` mode and swap-minimizing
    /// [`MacroPhaseRouter`] orchestration.
    pub async fn run_with_options(
        &mut self,
        store: &mut Store,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Action) -> bool,
        options: RunOptions<'_>,
    ) -> Result<()> {
        let mut allowance = OutputAllowance::new(self.profile.max_output_tokens);
        run_loop(
            AgentAccess::Mutable(self),
            store,
            emit,
            approve,
            BudgetEnd::Pause,
            &mut allowance,
            options,
        )
        .await
    }

    pub(super) async fn run_until(
        &self,
        store: &mut Store,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Action) -> bool,
        budget_end: BudgetEnd,
        allowance: &mut OutputAllowance,
    ) -> Result<()> {
        run_loop(
            AgentAccess::Shared(self),
            store,
            emit,
            approve,
            budget_end,
            allowance,
            RunOptions::default(),
        )
        .await
    }
}

async fn run_loop<P: Provider>(
    mut access: AgentAccess<'_, P>,
    store: &mut Store,
    emit: &mut dyn FnMut(AgentEvent),
    approve: &mut dyn FnMut(&Action) -> bool,
    budget_end: BudgetEnd,
    allowance: &mut OutputAllowance,
    mut options: RunOptions<'_>,
) -> Result<()> {
    let plan_mode = options.plan_mode;
    if !pending(&store.messages(&access.as_ref().session)?) {
        return Ok(());
    }
    if let Some(memory) = &access.as_ref().memory {
        memory.reset_network();
    }
    let capacity = {
        let agent = access.as_ref();
        if agent.profile.tools && agent.profile.pipeline.subagents {
            agent.provider.parallel_capacity().await
        } else {
            None
        }
    };
    let parallel_notice = build_parallel_notice(&access.as_ref().profile, capacity);
    // Build tool JSON schemas ONCE per run and NEVER mutate or filter them
    // mid-session. Filtering schemas on phase_routing, plan_mode,
    // restrict_discovery, edit_focus, or force_conclusion invalidates
    // Strata/llama.cpp and Anthropic KV prefix caches; all constraints are
    // enforced via trailing runtime context and runtime call guards.
    let mut definitions =
        build_static_tool_definitions(&access.as_ref().profile, access.as_ref().memory.is_some());
    if access.as_ref().profile.tools
        && let Some(extensions) = &access.as_ref().extensions
    {
        definitions.extend(extensions.all_extension_tool_definitions().await);
    }
    let mut runtime = SessionRuntimeConfig::from_profile(&access.as_ref().profile);
    let mut state = LoopState::default();
    let mut reported_warnings = ReportedWarnings::default();

    for round in 0.. {
        if access.as_ref().max_rounds.is_some_and(|cap| round >= cap) {
            break;
        }
        access
            .as_ref()
            .recover_tools(store, emit, approve, plan_mode)
            .await?;
        let messages = store.messages(&access.as_ref().session)?;
        if !pending(&messages) {
            return Ok(());
        }
        let history = store.history_messages(&access.as_ref().session)?;
        let outcomes = store.tool_outcomes(&access.as_ref().session)?;
        let mut round_plan = analyze_round(
            access.as_ref(),
            &messages,
            &history,
            &outcomes,
            plan_mode,
            &mut state,
            emit,
        );

        // Evaluate swap-minimizing macro-phase routing BEFORE dispatching the
        // model request so Planner → (single swap) → Implementer and optional
        // zero-VRAM cloud escalation happen cleanly on phase boundaries.
        if let Some(router) = options.router.as_deref_mut() {
            let signal = RoundSignal {
                tool_phase: round_plan.phase.clone(),
                has_todo_list: round_plan.has_todo_list,
                has_implementation_activity: round_plan.has_implementation_activity,
                stall_recoveries: state.exploration_rounds,
                failure_recoveries: state.failure_recoveries,
            };
            if let Some(transition) = router.observe_round(signal)? {
                if let Some(agent_mut) = access.as_mut() {
                    apply_route_transition(agent_mut, &transition, emit).await?;
                    runtime = SessionRuntimeConfig::from_profile(&agent_mut.profile);
                    *allowance = OutputAllowance::new(agent_mut.profile.max_output_tokens);
                }
                if transition.reason == TransitionReason::StallEscalation
                    && round_plan.no_progress_calls < round_plan.max_no_progress_calls
                {
                    // Give the escalated cloud reviewer tools to unstick the task.
                    round_plan.force_conclusion = false;
                }
            }
        }

        // Re-check server context capacity on each round so that if a lazy or
        // macro-phase llama-gate swap completed, we respect the loaded model's
        // real context limit.
        let effective_context_tokens = {
            let agent = access.as_ref();
            match agent.provider.context_capacity().await {
                Some(server)
                    if server >= MIN_PROBED_CONTEXT && server < agent.profile.context_tokens =>
                {
                    if server.saturating_sub(allowance.tokens()) <= CONTEXT_HEADROOM {
                        allowance.lower_to(server / 4);
                    }
                    server
                }
                _ => agent.profile.context_tokens,
            }
        };
        // Room for the answer and its one larger retry.
        if budget_end == BudgetEnd::Report
            && access
                .as_ref()
                .tool_free_tokens(store, &messages)
                .saturating_add(allowance.largest_output())
                >= effective_context_tokens
                    * usize::from(access.as_ref().profile.compact_at_percent)
                    / 100
        {
            return Ok(());
        }

        let remaining = access.as_ref().max_rounds.map(|cap| cap - round);
        let (request_messages, raw) = access
            .as_ref()
            .prepare_request(
                store,
                RequestContext {
                    messages,
                    definitions: &definitions,
                    parallel_notice: parallel_notice.as_ref(),
                    remaining,
                    phase: &round_plan.phase,
                    guidance: round_plan.guidance.take(),
                    continuation: round_plan.continuation.take(),
                    todo_packet: round_plan.todo_packet.take(),
                    effective_context_tokens,
                    plan_mode,
                    reported_warnings: &mut reported_warnings,
                },
                allowance.tokens(),
                emit,
            )
            .await?;
        let attempt = store.begin_attempt(&access.as_ref().session)?;
        let mut reported = None;
        let force_conclusion = round_plan.force_conclusion;
        let result = access
            .as_ref()
            .provider
            .complete_with_runtime(
                &runtime,
                &request_messages,
                &definitions,
                allowance.tokens(),
                &mut |event| {
                    // A later report without prompt tokens, such as an
                    // output-only delta, must not erase an earlier count.
                    if let Event::Usage(usage) = &event
                        && let Some(tokens) = usage.effective_prompt_tokens()
                    {
                        reported = Some(usize::try_from(tokens).unwrap_or(usize::MAX));
                    }
                    if force_conclusion {
                        match event {
                            Event::Delta(_) | Event::ToolProgress { .. } => {}
                            event => emit(AgentEvent::Model(event)),
                        }
                    } else {
                        emit(AgentEvent::Model(event));
                    }
                },
            )
            .await;
        // Even a response cut off at the output limit reports its prompt.
        // Calibration is advisory: failing to save it must not lose the
        // response.
        let recorded = reported.and_then(|reported| {
            match access.as_ref().record_usage(store, raw, reported) {
                Ok(calibration) => Some(calibration),
                Err(error) => {
                    emit(AgentEvent::MemoryNotice(format!(
                        "Prompt-size calibration not saved: {error:#}"
                    )));
                    None
                }
            }
        });

        match result {
            Ok(message) => {
                match handle_model_response(
                    access.as_ref(),
                    store,
                    attempt,
                    message,
                    &definitions,
                    &round_plan,
                    plan_mode,
                    remaining,
                    budget_end,
                    &mut state,
                    emit,
                )? {
                    ResponseOutcome::Continue => continue,
                    ResponseOutcome::Done => return Ok(()),
                    ResponseOutcome::Committed => allowance.next_response(),
                }
            }
            Err(error) => {
                store.finish_attempt(attempt, AttemptOutcome::Failed, &error.to_string())?;
                // One bounded retry per response with more generation room.
                // Partial text and tool calls from the failed attempt stay
                // discarded.
                if error.is::<OutputLimit>()
                    && let Some(budget) = allowance.grow(
                        effective_context_tokens.saturating_sub(
                            recorded
                                .unwrap_or_else(|| access.as_ref().load_calibration(store))
                                .count(raw)
                                .total()
                                .saturating_add(CONTEXT_HEADROOM),
                        ),
                    )
                {
                    emit(AgentEvent::OutputRecovery { budget });
                    continue;
                }
                return Err(error);
            }
        }
    }
    if budget_end == BudgetEnd::Report {
        access
            .as_ref()
            .recover_tools(store, emit, approve, plan_mode)
            .await?;
        return Ok(());
    }
    bail!(
        "Stopped at the requested limit of {} model rounds. Work remains pending and saved; /retry continues it.",
        access.as_ref().max_rounds.unwrap_or_default()
    )
}

fn build_parallel_notice(profile: &Profile, capacity: Option<usize>) -> Option<Message> {
    (profile.tools && profile.pipeline.subagents).then(|| {
        let slots = subagent_slots(profile, capacity);
        let source = capacity.map_or_else(
            || "The server does not report its parallel capacity".to_owned(),
            |n| format!("The current model server reports {n} parallel inference slots"),
        );
        Message::text(
            Role::System,
            format!(
                "Subagent capacity: {source}. Builder can run up to {slots} research subagents concurrently with the current settings. The main agent waits while they run, so it does not consume an additional inference slot. Delegate independent, substantial investigations together in one tool response to gather information faster and preserve your context; only their reports return. Give each a bounded question and required evidence, then use the reports to continue the task. Avoid delegation for trivial reads or dependent work. Slots are shared with other server clients and are not guaranteed to be idle."
            ),
        )
    })
}

fn build_static_tool_definitions(profile: &Profile, has_memory: bool) -> Vec<Value> {
    if !profile.tools {
        return vec![];
    }
    let mut tool_pipeline = profile.pipeline.clone();
    if !has_memory {
        tool_pipeline.procedures = false;
    }
    let mut tools = builder_tools::definitions_with_pipeline_and_phase(&tool_pipeline, None);
    if has_memory {
        tools.extend(crate::memory::definitions());
    }
    tools
}

fn analyze_round<P>(
    agent: &Agent<P>,
    messages: &[Message],
    history: &[Message],
    outcomes: &HashMap<String, ToolOutcome>,
    plan_mode: bool,
    state: &mut LoopState,
    emit: &mut dyn FnMut(AgentEvent),
) -> RoundPlan {
    let phase = tool_phase(history, outcomes);
    let no_progress_calls = no_progress_streak(history, outcomes);
    let progress_check_calls = agent.profile.pipeline.progress_check_calls;
    let progress_recovery_rounds = agent.profile.pipeline.progress_recovery_rounds;
    let max_no_progress_calls = agent.profile.pipeline.max_no_progress_calls();
    let identical_shell_calls = agent.profile.pipeline.identical_shell_calls;
    let tool_guards = tool_guard_state(history, outcomes);
    let repeated = tool_guards
        .repetitions
        .values()
        .filter(|repetition| repetition.count >= identical_shell_calls)
        .max_by_key(|repetition| repetition.count);
    let failed_calls = failed_tool_streak(history, outcomes);
    if failed_calls < agent.profile.pipeline.failure_check_calls {
        // A streak that ends (a file change, a new message) closes
        // its recovery; the next streak is announced afresh.
        state.failure_recoveries = 0;
    }
    let todos: Option<TodoList> = (agent.profile.tools && agent.profile.pipeline.todos)
        .then(|| TodoList::latest(history, outcomes))
        .flatten()
        .filter(|list| !list.is_finished());
    let has_todo_list = todos.is_some();
    let has_impl_activity = has_implementation_activity(history, outcomes);
    let reads = ReadLog::new(history, outcomes, messages);
    let can_edit = agent.approval != ApprovalMode::ReadOnly && !plan_mode;
    let step = step_focus(history, outcomes);
    let edit_focus_calls = agent.profile.pipeline.edit_focus_calls;
    let focus = todos
        .as_ref()
        .filter(|_| can_edit && step.calls >= edit_focus_calls)
        .and_then(|list| {
            let (number, item) = list.current()?;
            let stage = if step.calls >= edit_focus_calls.saturating_mul(2) {
                FocusStage::Edit
            } else {
                FocusStage::Read
            };
            Some(Focus {
                stage,
                calls: step.calls,
                step: (number, list.items.len()),
                item: item.content.trim(),
                edit_failed: step.edit_failed,
                reads: &reads,
            })
        });
    if let Some(focus) = &focus
        && Some(focus.stage) > state.focused
    {
        emit(AgentEvent::EditFocus {
            calls: focus.calls,
            step: focus.step,
            reads: focus.stage == FocusStage::Read,
        });
    }
    state.focused = focus.as_ref().map(|focus| focus.stage);

    let mut force_conclusion = false;
    let mut guidance = if no_progress_calls >= max_no_progress_calls {
        force_conclusion = true;
        state.exploration_rounds = progress_recovery_rounds;
        Some(progress_guidance(
            no_progress_calls,
            true,
            state.conclusion_rejections > 0,
        ))
    } else if failed_calls >= agent.profile.pipeline.failure_check_calls
        && state.exploration_rounds == 0
    {
        if state.failure_recoveries == 0 {
            emit(AgentEvent::ExplorationRecovery {
                calls: failed_calls,
            });
        }
        state.failure_recoveries += 1;
        Some(Message::text(
            Role::System,
            "Runtime tool failure recovery: repeated calls have failed. Read the recorded error and the operation-specific schema before trying again. For a failed exact-text edit, use current source from a targeted read to rebuild a minimal replacement; historical snippets are not current source. Preserve unrelated current values. A successful read does not erase earlier edit failures. Do not repeat identical invalid arguments. For research finish, supply only operation, outcome and explanation; verification_ids belong to review/learn. If no research plan is active, report completed work and actual results directly. A tool error is not successful evidence. If unable to correct the request, report unfinished work and the concrete blocker. Denials and uncertain outcomes remain binding.",
        ))
    } else if no_progress_calls >= progress_check_calls {
        let bucket = no_progress_calls / progress_check_calls;
        if bucket > state.nudged && focus.is_none() {
            state.nudged = bucket;
            emit(AgentEvent::ProgressNudge {
                calls: no_progress_calls,
                step: todos
                    .as_ref()
                    .and_then(|list| list.current().map(|(n, _)| (n, list.items.len()))),
                repeated_reads: reads.repeats(),
                planning: todos.is_none()
                    && agent.profile.tools
                    && agent.profile.pipeline.todos
                    && can_edit,
            });
        }
        force_conclusion = no_progress_calls >= max_no_progress_calls
            || state.exploration_rounds + 1 >= progress_recovery_rounds;
        state.exploration_rounds = state
            .exploration_rounds
            .saturating_add(1)
            .min(progress_recovery_rounds);
        Some(progress_guidance(
            no_progress_calls,
            force_conclusion,
            state.conclusion_rejections > 0,
        ))
    } else {
        state.exploration_rounds = 0;
        None
    };

    if let Some(repeated) = repeated {
        emit(AgentEvent::RepetitionNotice {
            name: repeated.name.clone(),
            count: repeated.count,
            limit: identical_shell_calls,
        });
        let warning = format!(
            "Runtime repetition check: the identical {} request already completed {} times since the latest user instruction or successful file edit. Do not request it again. Use its recorded result, choose a materially different action, or answer the user. A further identical request will not be run.",
            repeated.name, repeated.count
        );
        guidance = Some(match guidance {
            Some(mut message) => {
                let content = message.content.get_or_insert_with(String::new);
                content.push_str("\n\n");
                content.push_str(&warning);
                message
            }
            None => Message::text(Role::System, warning),
        });
    }

    let restrict_discovery = !force_conclusion && no_progress_calls >= progress_check_calls;
    let planning = agent.profile.tools && agent.profile.pipeline.todos && can_edit;
    let continuation = if let Some(focus) = focus.as_ref().filter(|_| !force_conclusion) {
        Some(Message::text(Role::User, edit_focus(focus)))
    } else if guidance.is_some() {
        let mut text = if force_conclusion {
            "[Builder runtime continuation, not a new user request] Conclude the original task now using only the recorded evidence. Tools are unavailable in this request. Honor the user's requested final-answer format, including JSON-only when requested: do not output tool-call tags, function syntax, XML control markup, or a proposed tool request. State honestly what was completed, what remains unresolved, and any concrete blocker.".to_owned()
        } else if restrict_discovery {
            progress_nudge(&Nudge {
                calls: no_progress_calls,
                check: progress_check_calls,
                todos: todos.as_ref(),
                planning,
                can_edit,
                reads: &reads,
            })
        } else {
            "[Builder runtime continuation, not a new user request] Continue the unfinished task from the handoff and existing results. The original user instruction above is preserved verbatim; it is not a request to start the investigation again. Follow its actual constraints, not contradictory interpretations in a lossy summary. Take the single next action identified in the handoff. If exact source is needed, read only that location, then apply the justified change. All configured tools remain available, including reads and verification. Never make placeholder or unrelated edits merely to demonstrate progress. Preserve the original user's requested final-answer format. If you cannot proceed, explain the specific blocker within that format.".to_owned()
        };
        if let Some(list) = &todos
            && (force_conclusion || !restrict_discovery)
        {
            text.push_str(&todo_continuation(list, force_conclusion));
        }
        Some(Message::text(Role::User, text))
    } else if planning && todos.is_none() && no_progress_calls >= (progress_check_calls / 2).max(1)
    {
        Some(Message::text(
            Role::User,
            planning_reminder(no_progress_calls, progress_check_calls, &reads),
        ))
    } else {
        None
    };

    let todo_packet = todos
        .as_ref()
        .map(|list| todo_packet(list, force_conclusion));
    let focus_meta = focus.map(|focus| FocusMeta {
        stage: focus.stage,
        step: focus.step,
        item: focus.item.to_owned(),
        edit_failed: focus.edit_failed,
    });

    RoundPlan {
        phase,
        no_progress_calls,
        max_no_progress_calls,
        has_todo_list,
        has_implementation_activity: has_impl_activity,
        focus_meta,
        force_conclusion,
        restrict_discovery,
        guidance,
        continuation,
        todo_packet,
    }
}

async fn apply_route_transition<P: Provider>(
    agent: &mut Agent<P>,
    transition: &RouteTransition,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<()> {
    if transition.local_vram_swap {
        let _ = agent.provider.switch_model(&transition.to_model).await?;
        agent.profile = transition.target_profile.clone();
        agent
            .provider
            .sync_runtime(&SessionRuntimeConfig::from_profile(&agent.profile));
        let _ = agent.fit_context().await;
    } else {
        // Cross-profile switch (e.g. cloud reviewer): 0 local VRAM swaps.
        let _ = agent
            .switch_profile(transition.target_profile.clone())
            .await?;
    }
    emit(AgentEvent::PhaseRouted {
        phase: transition.to_phase.label().to_owned(),
        profile: transition.to_profile.clone(),
        model: transition.to_model.clone(),
        local_vram_swap: transition.local_vram_swap,
        reason: transition.reason.label().to_owned(),
    });
    Ok(())
}

enum ResponseOutcome {
    Continue,
    Done,
    Committed,
}

#[allow(clippy::too_many_arguments)]
fn handle_model_response<P: Provider>(
    agent: &Agent<P>,
    store: &mut Store,
    attempt: i64,
    message: Message,
    definitions: &[Value],
    round_plan: &RoundPlan,
    plan_mode: bool,
    remaining: Option<usize>,
    budget_end: BudgetEnd,
    state: &mut LoopState,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<ResponseOutcome> {
    if round_plan.force_conclusion
        && (!message.tool_calls.is_empty()
            || message
                .content
                .as_deref()
                .is_some_and(looks_like_tool_control_markup))
    {
        store.finish_attempt(
            attempt,
            AttemptOutcome::Failed,
            "Enforced conclusion returned tool-control syntax",
        )?;
        state.conclusion_rejections += 1;
        if state.conclusion_rejections == 1 && remaining.is_none_or(|left| left > 1) {
            emit(AgentEvent::MemoryNotice(
                "The model returned a tool request during the tool-free conclusion; it was not shown or executed. Retrying once for plain prose."
                    .into(),
            ));
            return Ok(ResponseOutcome::Continue);
        }
        if budget_end == BudgetEnd::Report {
            bail!("The model requested tools in a tool-free conclusion round");
        }
        let fallback = Message::text(
            Role::Assistant,
            "Builder stopped this response because the model kept requesting tools after the no-progress safety boundary. No calls from the rejected response were executed. I could not verify that the requested task was completed.",
        );
        if let Some(content) = fallback.content.clone() {
            emit(AgentEvent::Model(Event::Delta(content)));
        }
        store.append(&agent.session, &fallback)?;
        return Ok(ResponseOutcome::Done);
    }
    if message.tool_calls.len() > agent.profile.pipeline.tool_calls_per_response {
        store.finish_attempt(
            attempt,
            AttemptOutcome::Failed,
            "Model returned an oversized tool batch",
        )?;
        bail!(
            "Model returned {} tool calls in one response; the configured limit is {}. The entire batch was rejected before execution. Session remains pending; send a follow-up or /retry.",
            message.tool_calls.len(),
            agent.profile.pipeline.tool_calls_per_response
        );
    }
    if message
        .tool_calls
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
    // A call to a tool not offered or paused in this phase/focus/plan step is
    // answered with a crisp redirection once the response is saved; it does not
    // end the run and keeps tool schemas 100% static for KV prefix caching.
    let unavailable: Vec<(ToolCall, String)> = message
        .tool_calls
        .iter()
        .filter_map(|call| {
            disallowed_tool_reason(
                call,
                definitions,
                round_plan.focus_meta.as_ref(),
                round_plan.restrict_discovery,
                plan_mode,
            )
            .map(|reason| (call.clone(), reason))
        })
        .collect();
    if let Some(id) = invalid_tool_call_id(&message.tool_calls) {
        store.finish_attempt(
            attempt,
            AttemptOutcome::Failed,
            "Model used an empty or duplicate tool call ID within one response",
        )?;
        bail!(
            "Model used an empty or duplicate tool call ID {id:?} within one response. The entire batch was rejected before persistence or execution. Session remains pending; send a follow-up or /retry."
        );
    }
    // Never accept reuse of a call ID from an earlier generation.
    let old_ids = store.used_call_ids(&agent.session)?;
    if message.tool_calls.iter().any(|c| old_ids.contains(&c.id)) {
        store.finish_attempt(attempt, AttemptOutcome::Failed, "Reused tool call ID")?;
        bail!("Model reused a previous tool call ID; refusing ambiguous execution");
    }
    if !message.tool_calls.is_empty()
        && round_plan.no_progress_calls >= round_plan.max_no_progress_calls
    {
        store.finish_attempt(
            attempt,
            AttemptOutcome::Failed,
            "Durable no-progress tool execution limit reached",
        )?;
        bail!(
            "Stopped tool execution after {} calls without new inspection evidence or a successful file edit since the latest user instruction. The configured limit is {}; the entire response was rejected before execution. Existing evidence is preserved. Retry only to let the model answer without tools, or send a new instruction to continue a narrowed task.",
            round_plan.no_progress_calls,
            round_plan.max_no_progress_calls
        );
    }
    if message.tool_calls.is_empty()
        && agent.profile.tools
        && agent.profile.pipeline.enabled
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
            store.finish_attempt(
                attempt,
                AttemptOutcome::Failed,
                &format!(
                    "Verification gate rejected final proposal: {}",
                    serde_json::to_string(&message)?
                ),
            )?;
            state.verification_recoveries += 1;
            emit(AgentEvent::MemoryNotice(
                "Completion needs a research finish record: verify and review the criteria, or explicitly finish unverified/blocked."
                    .into(),
            ));
            ensure!(
                state.verification_recoveries <= agent.profile.pipeline.completion_retries,
                "Completion remains unverified after {} corrective rounds. Session is pending; inspect research status and finish with an honest outcome.",
                agent.profile.pipeline.completion_retries
            );
            return Ok(ResponseOutcome::Continue);
        }
    }
    if round_plan.force_conclusion
        && let Some(content) = message.content.clone()
    {
        emit(AgentEvent::Model(Event::Delta(content)));
    }
    store.append(&agent.session, &message)?;
    store.finish_attempt(attempt, AttemptOutcome::Complete, "")?;
    for (call, reason) in &unavailable {
        agent.refuse_call(store, call, reason.clone(), emit)?;
    }
    if message.tool_calls.is_empty() {
        return Ok(ResponseOutcome::Done);
    }
    Ok(ResponseOutcome::Committed)
}

fn is_plan_blocked_call(call: &ToolCall) -> bool {
    match Action::from_call(call) {
        Ok(action) => matches!(action.risk(), Risk::Write | Risk::Execute),
        Err(_) => {
            builder_tools::mcp::is_mcp_tool_name(&call.function.name)
                || matches!(
                    call.function.name.as_str(),
                    "write_file"
                        | "edit_file"
                        | "multi_edit"
                        | "apply_patch"
                        | "shell"
                        | "shell_bg"
                        | "shell_stop"
                        | "memory_forget"
                )
        }
    }
}

fn disallowed_tool_reason(
    call: &ToolCall,
    definitions: &[Value],
    focus: Option<&FocusMeta>,
    restrict_discovery: bool,
    plan_mode: bool,
) -> Option<String> {
    let name = call.function.name.as_str();
    let known = definitions
        .iter()
        .any(|d| d["function"]["name"].as_str() == Some(name));
    if !known {
        return Some(format!(
            "NOT RUN: {name} is not available for this step. Use one of the tools you were given; the step's instructions say which are paused and why."
        ));
    }
    if plan_mode && is_plan_blocked_call(call) {
        return Some(PLAN_MODE_REFUSAL.to_owned());
    }
    if let Some(focus) = focus {
        let reads = focus.stage == FocusStage::Read || focus.edit_failed;
        if !(focus.stage.offers(name) || (reads && name == "read_file")) {
            let reads_note = if reads {
                " (read_file is also allowed for targeted ranges)"
            } else {
                ""
            };
            return Some(format!(
                "NOT RUN: {name} is paused during edit focus for todo item {} of {} ({}). Make the change with edit_file, multi_edit, or write_file, update the plan with todo_write, or run builds/tests with shell{reads_note}.",
                focus.step.0, focus.step.1, focus.item
            ));
        }
    } else if restrict_discovery
        && matches!(name, "list_files" | "search" | builder_tools::SUBAGENT_TOOL)
    {
        return Some(format!(
            "NOT RUN: {name} is paused during progress recovery because broad discovery has stalled. Use read_file on an established path, make an edit, write a plan with todo_write, or answer the user."
        ));
    }
    None
}

fn looks_like_tool_control_markup(content: &str) -> bool {
    let content = content.trim_start();
    (content.starts_with("<tool_call>") || content.starts_with("<function="))
        && content.contains("<function=")
}
