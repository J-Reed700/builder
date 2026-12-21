//! Model-round orchestration. Persist only complete, validated responses.
use super::calibration::{Calibration, RequestSize};
use super::completion_gate::{CompletionGatePolicy, GateDecision};
use super::execution::{ToolRunPolicy, WorkflowHandoffSignal};
use super::guard::{
    AgentGuard, failed_tool_streak, invalid_tool_call_id, no_progress_streak, round_changed_files,
    structurally_valid_tool_call, tool_guard_state, tool_phase,
};
use super::progress::{todo_continuation, todo_packet};
use super::routing::{MacroPhase, MacroPhaseRouter, RoundSignal, RouteProposal, TransitionReason};
use super::usage;
use super::workflow::{AutomatedPlanWorkflow, WorkflowDecision};
use super::{
    Agent, AgentEvent, Approval, ApprovalMode, CONTEXT_HEADROOM, Repositories, RunOptions,
    SubagentManager, allowance::OutputAllowance, pending, request::RequestContext, subagent_slots,
};
use crate::agent::instructions::ReportedWarnings;
use anyhow::{Result, bail, ensure};
use builder_config::{Profile, SessionRuntimeConfig};
use builder_core::domain::routing::RoutingRepository;
use builder_core::domain::{
    execution::{AttemptOutcome, ExecutionRepository, ToolOutcome},
    protocol::{Message, Role, ToolCall},
    research::{Phase, ResearchRepository},
    session::JournalRepository,
    todo::List as TodoList,
};
use builder_provider::{Event, OutputLimit, Provider, TransientFailure};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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

/// How a run reaches its agent. Only a routed run may switch the agent's
/// profile between rounds, and it always holds the router that decides to, so
/// a decision cannot be made that nothing is able to carry out.
enum Access<'a, P> {
    Fixed(&'a Agent<P>),
    Routed {
        agent: &'a mut Agent<P>,
        router: &'a mut MacroPhaseRouter,
    },
}

impl<P> Access<'_, P> {
    fn agent(&self) -> &Agent<P> {
        match self {
            Self::Fixed(agent) => agent,
            Self::Routed { agent, .. } => agent,
        }
    }

    /// The journal length the stall count starts from: the router's
    /// record of where a stall escalation handed over, so that an interrupted
    /// run on the reviewer, retried, does not hand it the stall again.
    fn stall_handoff(&self) -> usize {
        match self {
            Self::Fixed(_) => 0,
            Self::Routed { router, .. } => router.stall_handoff(),
        }
    }

    /// The `/plan execute --auto` workflow driving this run, which only a
    /// routed run has.
    fn workflow(&self) -> Option<&AutomatedPlanWorkflow> {
        match self {
            Self::Fixed(_) => None,
            Self::Routed { router, .. } => router.workflow(),
        }
    }

    /// The refusal a file change requested now meets when it goes to the
    /// implementer instead ([`MacroPhaseRouter::implementation_moves`]):
    /// from planning, or from a review the user asked for.
    fn implementation_handoff(&self) -> Option<&'static str> {
        match self {
            Self::Fixed(_) => None,
            Self::Routed { router, .. } => router.implementation_moves().then(|| {
                if router.phase() == MacroPhase::Review {
                    super::REVIEW_HANDOFF_REFUSAL
                } else {
                    super::IMPLEMENTATION_HANDOFF_REFUSAL
                }
            }),
        }
    }

    /// Keep where the router stands in the session's record, after it
    /// changed, so a session resumed after this moment goes on from here.
    fn save_routing(&self, store: &mut impl RoutingRepository) -> Result<()> {
        if let Self::Routed { agent, router } = self {
            store.save_routing(&agent.session, &router.record())?;
        }
        Ok(())
    }

    /// The turn ended on its own: an automated workflow that drove it ends
    /// with it.
    fn finish_turn(&mut self, store: &mut impl RoutingRepository) -> Result<()> {
        if let Self::Routed { router, .. } = self
            && router.workflow().is_some()
        {
            router.end_workflow();
            self.save_routing(store)?;
        }
        Ok(())
    }
}

/// What the analysis of a round advances. A round that is analyzed again
/// (after an output-limit retry or a rejected response) starts from the
/// counters it first started from, so each completed round counts once.
#[derive(Default, Clone, Copy)]
struct Counters {
    /// Consecutive rounds at or past `pipeline.progress_check_calls` without
    /// new evidence or a file change. Only stall escalation routing reads it;
    /// it never changes what the model may do.
    stall_recoveries: usize,
    failure_recoveries: usize,
}

#[derive(Default)]
struct LoopState {
    counters: Counters,
    /// The counters at the start of the round being analyzed, keyed by the
    /// length of the journal that round was analyzed against.
    round: Option<(usize, Counters)>,
    verification_recoveries: usize,
    /// Responses sent back since the last accepted one for writing a tool
    /// call as text ([`contains_tool_call_markup`]).
    markup_rejections: usize,
    /// Final answers a `/review` sent back for having no accepted report.
    review_answers_rejected: usize,
    /// Per-file SHA-256 history and thrash detector for the active turn.
    agent_guard: AgentGuard,
    /// Number of times [`CompletionGatePolicy`] has redirected a premature
    /// final answer during this user turn (hard-capped at `MAX_GATE_PASSES`).
    completion_gate_passes: usize,
    /// Pending factual receipt from [`CompletionGatePolicy`] to inject on the
    /// next round.
    completion_gate_notice: Option<Message>,
}

/// Stable provider prompt-cache key derived from the durable session ID
/// (capped at 64 ASCII characters for OpenAI Responses API compatibility).
fn prompt_cache_key_for_session(session: &str) -> String {
    let prefix = "builder-";
    let max_suffix = 64 - prefix.len();
    let suffix: String = session
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(max_suffix)
        .collect();
    format!("{prefix}{suffix}")
}

/// What a run derives from the agent's profile and keeps for its rounds.
/// Rebuilt when a route transition changes the profile.
struct RunSetup {
    runtime: SessionRuntimeConfig,
    /// Tool JSON schemas, built once per setup and never filtered or mutated
    /// within it. Filtering them on phase_routing or plan_mode would
    /// invalidate Strata/llama.cpp and Anthropic KV prefix caches; all
    /// constraints are enforced via trailing runtime context and runtime call
    /// guards. Only a change of profile, which changes the model and so the
    /// cache, rebuilds them.
    definitions: Vec<Value>,
    parallel_notice: Option<Message>,
}

impl RunSetup {
    async fn build<P: Provider>(agent: &Agent<P>, include_phase_handoff: bool) -> Self {
        let capacity = if agent.profile.tools && agent.profile.pipeline.subagents {
            agent.provider.parallel_capacity().await
        } else {
            None
        };
        let mut definitions = build_static_tool_definitions(&agent.profile, agent.memory.is_some());
        if agent.profile.tools && agent.review.is_some() {
            definitions.push(builder_tools::review_definition());
        }
        if agent.profile.tools && include_phase_handoff {
            definitions.push(builder_tools::phase_handoff_definition());
        }
        if agent.profile.tools
            && let Some(extensions) = &agent.extensions
        {
            definitions.extend(extensions.all_extension_tool_definitions().await);
        }
        let mut runtime = SessionRuntimeConfig::from_profile(&agent.profile);
        if !agent.session.is_empty() {
            runtime.prompt_cache_key = Some(prompt_cache_key_for_session(&agent.session));
        }
        Self {
            runtime,
            definitions,
            parallel_notice: build_parallel_notice(&agent.profile, capacity),
        }
    }
}

/// The durable facts about a round that both routing and the round's guidance
/// read, computed once.
struct RoundFacts<'a> {
    history: &'a [Message],
    outcomes: &'a HashMap<String, ToolOutcome>,
    phase: Phase,
    todos: Option<TodoList>,
    /// Where the stall count starts (see
    /// [`Access::stall_handoff`]): a reviewer inherits the evidence, not the
    /// stall that brought it in.
    stall_handoff: usize,
}

impl<'a> RoundFacts<'a> {
    fn new<P>(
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
            changed_files: round_changed_files(self.history, self.outcomes),
            stall_recoveries: state.counters.stall_recoveries,
            failure_recoveries: state.counters.failure_recoveries,
        }
    }
}

struct RoundPlan {
    guidance: Option<Message>,
    continuation: Option<Message>,
    todo_packet: Option<Message>,
    stagnation_notice: Option<Message>,
}

impl<P: Provider> Agent<P> {
    pub async fn run(
        &self,
        store: &mut impl Repositories,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
    ) -> Result<()> {
        let mut allowance = OutputAllowance::new(self.profile.max_output_tokens);
        self.run_until(store, emit, approve, BudgetEnd::Pause, &mut allowance)
            .await
    }

    /// Run with swap-minimizing [`MacroPhaseRouter`] orchestration. Plan mode
    /// is the router's: it has one source, which `/plan` changes.
    pub async fn run_with_options(
        &mut self,
        store: &mut impl Repositories,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
        options: RunOptions<'_>,
    ) -> Result<()> {
        let mut allowance = OutputAllowance::new(self.profile.max_output_tokens);
        let (access, mode) = match options.router {
            Some(router) => {
                let mode = Mode {
                    plan: router.plan_mode(),
                };
                (
                    Access::Routed {
                        agent: self,
                        router,
                    },
                    mode,
                )
            }
            None => (Access::Fixed(self), Mode::default()),
        };
        run_loop(
            access,
            store,
            emit,
            approve,
            &mut allowance,
            LoopConfig {
                budget_end: BudgetEnd::Pause,
                mode,
                subagents: options.subagents,
            },
        )
        .await
    }

    pub(super) async fn run_until(
        &self,
        store: &mut impl Repositories,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
        budget_end: BudgetEnd,
        allowance: &mut OutputAllowance,
    ) -> Result<()> {
        run_loop(
            Access::Fixed(self),
            store,
            emit,
            approve,
            allowance,
            LoopConfig {
                budget_end,
                mode: Mode::default(),
                subagents: None,
            },
        )
        .await
    }
}

/// What the user has set the session to do, as the router holds it. It
/// stands for the whole run: `/plan` is typed between runs.
#[derive(Debug, Clone, Copy, Default)]
struct Mode {
    /// `/plan`: writes and shell execution are refused.
    plan: bool,
}

/// Per-run loop configuration passed to [`run_loop`].
struct LoopConfig {
    budget_end: BudgetEnd,
    mode: Mode,
    subagents: Option<Arc<SubagentManager>>,
}

async fn run_loop<P: Provider, S: Repositories>(
    access: Access<'_, P>,
    store: &mut S,
    emit: &mut dyn FnMut(AgentEvent),
    approve: &mut dyn FnMut(&Approval<'_>) -> bool,
    allowance: &mut OutputAllowance,
    config: LoopConfig,
) -> Result<()> {
    if !pending(&store.messages(&access.agent().session)?) {
        return Ok(());
    }
    if let Some(memory) = &access.agent().memory {
        memory.reset_network();
    }
    let include_phase_handoff = access.workflow().is_some();
    let setup = RunSetup::build(access.agent(), include_phase_handoff).await;
    let window = access.agent().effective_context().await;
    super::request_notes::announce(
        &access.agent().notes_shown,
        &access.agent().profile,
        window,
        emit,
    );
    Turn {
        access,
        store,
        emit,
        approve,
        allowance,
        config,
        include_phase_handoff,
        setup,
        state: LoopState::default(),
        reported_warnings: ReportedWarnings::default(),
    }
    .run()
    .await
}

/// Whether the loop goes on to another round or the turn is over.
#[derive(PartialEq, Eq)]
enum Next {
    Round,
    Done,
}

/// One run of the loop: the agent, its journal and the caller's callbacks,
/// and what its rounds carry from one to the next.
struct Turn<'t, 'a, P, S> {
    access: Access<'a, P>,
    store: &'t mut S,
    emit: &'t mut dyn FnMut(AgentEvent),
    approve: &'t mut dyn FnMut(&Approval<'_>) -> bool,
    allowance: &'t mut OutputAllowance,
    config: LoopConfig,
    include_phase_handoff: bool,
    setup: RunSetup,
    state: LoopState,
    reported_warnings: ReportedWarnings,
}

impl<P: Provider, S: Repositories> Turn<'_, '_, P, S> {
    async fn run(mut self) -> Result<()> {
        for round in 0.. {
            if self
                .access
                .agent()
                .max_rounds
                .is_some_and(|cap| round >= cap)
            {
                break;
            }
            let handoff = self.recover_tools().await?;
            if self.hand_off(handoff).await? == Next::Done {
                return Ok(());
            }
            let messages = self.store.messages(&self.access.agent().session)?;
            if !pending(&messages) {
                self.access.finish_turn(self.store)?;
                return Ok(());
            }
            let history = self.store.history_messages(&self.access.agent().session)?;
            let outcomes = self.store.tool_outcomes(&self.access.agent().session)?;
            let (facts, mut round_plan) = self.plan_round(&history, &outcomes).await?;

            let effective_context_tokens = self.access.agent().effective_context().await;
            self.allowance.fit_to(effective_context_tokens);
            // Room for the answer and its one larger retry.
            if self.config.budget_end == BudgetEnd::Report
                && self
                    .access
                    .agent()
                    .tool_free_tokens(&*self.store, &messages)
                    .saturating_add(self.allowance.largest_output())
                    >= effective_context_tokens
                        * usize::from(self.access.agent().profile.compact_at_percent)
                        / 100
            {
                return Ok(());
            }

            let remaining = self.access.agent().max_rounds.map(|cap| cap - round);
            self.ask_for_report(&mut round_plan, &history, &outcomes);
            let workflow_guidance = self
                .access
                .workflow()
                .filter(|wf| !wf.is_finished())
                .map(AutomatedPlanWorkflow::runtime_guidance);
            let guidance = combine_guidance(workflow_guidance, round_plan.guidance.take());
            let (request_messages, raw) = self
                .access
                .agent()
                .prepare_request(
                    self.store,
                    RequestContext {
                        messages: messages.clone(),
                        history: &history,
                        outcomes: &outcomes,
                        definitions: &self.setup.definitions,
                        parallel_notice: self.setup.parallel_notice.as_ref(),
                        remaining,
                        phase: &facts.phase,
                        guidance,
                        continuation: round_plan.continuation.take(),
                        todo_packet: round_plan.todo_packet.take(),
                        stagnation_notice: round_plan.stagnation_notice.take(),
                        completion_gate_notice: self.state.completion_gate_notice.take(),
                        effective_context_tokens,
                        plan_mode: self.config.mode.plan,
                        reported_warnings: &mut self.reported_warnings,
                    },
                    self.allowance.tokens(),
                    self.emit,
                )
                .await?;
            let attempt = self.store.begin_attempt(&self.access.agent().session)?;
            let (result, reported) = self.complete(&request_messages).await;
            let recorded = self.calibrate(raw, reported);

            match result {
                Ok(message) => {
                    // A response that completes ends here, whether it is saved
                    // or rejected for another try: the next one earns its own
                    // retry.
                    self.allowance.next_response();
                    match handle_model_response(
                        self.access.agent(),
                        self.store,
                        Response {
                            attempt,
                            message,
                            definitions: &self.setup.definitions,
                            history: &history,
                            outcomes: &outcomes,
                            todos: facts.todos.as_ref(),
                            plan_mode: self.config.mode.plan,
                            remaining,
                        },
                        &mut self.state,
                        self.emit,
                    )? {
                        ResponseOutcome::Continue => continue,
                        ResponseOutcome::Done => {
                            if self.answered()? == Next::Done {
                                return Ok(());
                            }
                        }
                        ResponseOutcome::Committed => {}
                    }
                }
                Err(error) => {
                    self.retry(error, attempt, raw, recorded, effective_context_tokens)
                        .await?;
                }
            }
        }
        if self.config.budget_end == BudgetEnd::Report {
            self.recover_tools().await?;
            return Ok(());
        }
        bail!(
            "Stopped at the requested limit of {} model rounds. Work remains pending and saved; /retry continues it.",
            self.access.agent().max_rounds.unwrap_or_default()
        )
    }

    /// Settle the tool calls the journal left open; a workflow stage that one
    /// of them ended comes back as its handoff.
    async fn recover_tools(&mut self) -> Result<Option<WorkflowHandoffSignal>> {
        self.access
            .agent()
            .recover_tools(
                self.store,
                self.emit,
                self.approve,
                ToolRunPolicy {
                    plan_mode: self.config.mode.plan,
                    implementation_handoff: self.access.implementation_handoff(),
                    subagents: self.config.subagents.as_ref(),
                    workflow: self.access.workflow(),
                },
            )
            .await
    }

    /// Apply the router's proposal for this round. When it carries a transition,
    /// switch the agent through [`Agent::apply_transition_gated`] and commit the
    /// proposal the moment that succeeded, before anything slow that could be
    /// cancelled between the two. Then announce the switch, rebuild what the run
    /// derived from the old profile, and start the new profile's output
    /// allowance. Returns whether the profile changed.
    async fn route(&mut self, proposal: RouteProposal) -> Result<bool> {
        let Access::Routed { agent, router } = &mut self.access else {
            return Ok(false);
        };
        if let Some(notice) = proposal.notice() {
            (self.emit)(AgentEvent::MemoryNotice(notice.to_owned()));
        }
        let transition = proposal.transition().cloned();
        if let Some(transition) = &transition {
            // A server that hosts one model at a time loads the next before it
            // answers, which can take minutes: say why the run went quiet.
            if transition.same_endpoint {
                (self.emit)(AgentEvent::MemoryNotice(format!(
                    "Loading {} for the {} phase ({})…",
                    transition.to_model,
                    transition.to_phase,
                    transition.reason.label()
                )));
            }
            let applied = agent
                .apply_transition_gated(transition, self.config.subagents.as_deref(), self.emit)
                .await?;
            if !applied {
                // Deferred while subagents run on this llama-gate endpoint: do not
                // commit so the router re-proposes the switch once they finish.
                return Ok(false);
            }
        }
        router.commit(proposal)?;
        self.store.save_routing(&agent.session, &router.record())?;
        let Some(transition) = transition else {
            return Ok(false);
        };
        (self.emit)(AgentEvent::PhaseRouted {
            phase: transition.to_phase,
            profile: transition.to_profile,
            model: transition.to_model,
            same_endpoint: transition.same_endpoint,
            reason: transition.reason,
        });
        if let Some(fit) = agent.context_fit().await {
            (self.emit)(AgentEvent::MemoryNotice(fit.notice()));
        }
        self.setup = RunSetup::build(agent, self.include_phase_handoff).await;
        *self.allowance = OutputAllowance::new(agent.profile.max_output_tokens);
        let window = agent.effective_context().await;
        super::request_notes::announce(&agent.notes_shown, &agent.profile, window, self.emit);
        Ok(true)
    }

    /// Apply the handoff a workflow stage ended with: on to the workflow's
    /// next stage, or the turn's end with the workflow's final message.
    async fn hand_off(&mut self, handoff: Option<WorkflowHandoffSignal>) -> Result<Next> {
        let decided = match (handoff, &mut self.access) {
            (Some(signal), Access::Routed { router, .. }) => router.workflow_mut().map(|wf| {
                let decision = wf.apply_handoff(signal.outcome, signal.summary);
                (decision, wf.stage(), wf.max_review_cycles())
            }),
            _ => None,
        };
        let Some((decision, stage, max_cycles)) = decided else {
            return Ok(Next::Round);
        };
        match decision {
            Ok(WorkflowDecision::Transition {
                next_stage,
                phase,
                reason,
                handoff_prompt,
                banner,
                ..
            }) => {
                self.access.save_routing(self.store)?;
                (self.emit)(AgentEvent::WorkflowStageChanged {
                    stage: next_stage.label().to_owned(),
                    cycle: next_stage.cycle(),
                    max_cycles,
                    detail: banner,
                });
                if let Access::Routed { router, .. } = &self.access {
                    let proposal = router.propose_workflow_phase(phase, reason)?;
                    self.route(proposal).await?;
                }
                self.store.append(
                    &self.access.agent().session,
                    &Message::text(Role::User, handoff_prompt),
                )?;
                self.state.counters = Counters::default();
                self.state.round = None;
            }
            Ok(WorkflowDecision::Finish {
                banner,
                final_message,
                ..
            }) => {
                (self.emit)(AgentEvent::WorkflowStageChanged {
                    stage: "done".to_owned(),
                    cycle: stage.cycle(),
                    max_cycles,
                    detail: banner,
                });
                (self.emit)(AgentEvent::Model(Event::Delta(final_message.clone())));
                self.store.append(
                    &self.access.agent().session,
                    &Message::text(Role::Assistant, final_message),
                )?;
                self.access.finish_turn(self.store)?;
                return Ok(Next::Done);
            }
            Err(reason) => (self.emit)(AgentEvent::MemoryNotice(reason)),
        }
        Ok(Next::Round)
    }

    /// Analyze the round against the journal, and route it first when the
    /// router would have another profile answer it.
    async fn plan_round<'m>(
        &mut self,
        history: &'m [Message],
        outcomes: &'m HashMap<String, ToolOutcome>,
    ) -> Result<(RoundFacts<'m>, RoundPlan)> {
        self.state
            .agent_guard
            .sync_from_history(history, outcomes, &self.access.agent().workspace);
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
            &self.state.agent_guard,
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
        if self.route(proposal).await? {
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
                &self.state.agent_guard,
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
    fn ask_for_report(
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

    /// Send the round's request and stream its response, with the prompt
    /// size the server reported. What the response used is recorded even
    /// when it is then rejected or cut off.
    async fn complete(&mut self, request: &[Message]) -> (Result<Message>, Option<usize>) {
        let mut reported = None;
        let mut tally = usage::Tally::default();
        let emit = &mut *self.emit;
        let result = self
            .access
            .agent()
            .provider
            .complete_with_runtime(
                &self.setup.runtime,
                request,
                &self.setup.definitions,
                self.allowance.tokens(),
                &mut |event| {
                    tally.observe(&event);
                    // A later report without prompt tokens, such as an
                    // output-only delta, must not erase an earlier count.
                    if let Event::Usage(usage) = &event
                        && let Some(tokens) = usage.effective_prompt_tokens()
                    {
                        reported = Some(usize::try_from(tokens).unwrap_or(usize::MAX));
                    }
                    emit(AgentEvent::Model(event));
                },
            )
            .await;
        if let Err(error) = usage::record_usage(
            self.store,
            &self.access.agent().session,
            &self.access.agent().profile,
            tally,
        ) {
            (self.emit)(AgentEvent::MemoryNotice(format!(
                "Model usage not recorded: {error:#}"
            )));
        }
        (result, reported)
    }

    /// The calibration the prompt size the server `reported` makes. Even a
    /// response cut off at the output limit reports its prompt. Calibration
    /// is advisory: failing to save it must not lose the response.
    fn calibrate(&mut self, raw: RequestSize, reported: Option<usize>) -> Option<Calibration> {
        let reported = reported?;
        match self.access.agent().record_usage(self.store, raw, reported) {
            Ok(calibration) => Some(calibration),
            Err(error) => {
                (self.emit)(AgentEvent::MemoryNotice(format!(
                    "Prompt-size calibration not saved: {error:#}"
                )));
                None
            }
        }
    }

    /// The model answered and the turn is over, unless the workflow sends a
    /// plain-text answer back with a nudge.
    fn answered(&mut self) -> Result<Next> {
        let nudge = match &mut self.access {
            Access::Routed { router, .. } => router
                .workflow_mut()
                .and_then(AutomatedPlanWorkflow::take_plain_text_nudge),
            Access::Fixed(_) => None,
        };
        if let Some(nudge) = nudge {
            self.store.append(
                &self.access.agent().session,
                &Message::text(Role::User, nudge),
            )?;
            return Ok(Next::Round);
        }
        self.access.finish_turn(self.store)?;
        Ok(Next::Done)
    }

    /// Go round again after a failed request when another try can answer:
    /// without the pictures the server refused, with more room for output, or
    /// on a fallback target. Otherwise the failure ends the run.
    async fn retry(
        &mut self,
        error: anyhow::Error,
        attempt: i64,
        raw: RequestSize,
        recorded: Option<Calibration>,
        effective_context_tokens: usize,
    ) -> Result<()> {
        self.store
            .finish_attempt(attempt, AttemptOutcome::Failed, &error.to_string())?;
        // The server refused the pictures: remember it, say so once, and go
        // round again, which sends their markers instead. A request with no
        // pictures left cannot be refused for them.
        if error.is::<builder_provider::ImagesRejected>() && self.access.agent().refuse_images() {
            (self.emit)(super::images::refusal_notice(
                &self.access.agent().profile.model,
            ));
            return Ok(());
        }
        // One bounded retry per response with more generation room. Partial
        // text and tool calls from the failed attempt stay discarded.
        if error.is::<OutputLimit>() {
            let calibration =
                recorded.unwrap_or_else(|| self.access.agent().load_calibration(&*self.store));
            let used = calibration
                .count(raw)
                .total()
                .saturating_add(CONTEXT_HEADROOM);
            if let Some(budget) = self
                .allowance
                .grow(effective_context_tokens.saturating_sub(used))
            {
                (self.emit)(AgentEvent::OutputRecovery { budget });
                return Ok(());
            }
        }
        // The endpoint kept failing after its own retries: another target the
        // user configured may answer.
        if error.is::<TransientFailure>()
            && let Access::Routed { router, .. } = &self.access
        {
            match router.propose_fallback(&error) {
                Ok(Some(proposal)) => {
                    return match self.route(proposal).await {
                        Ok(_) => Ok(()),
                        Err(switch) => {
                            Err(error.context(format!("The fallback failed too: {switch:#}")))
                        }
                    };
                }
                Ok(None) => {}
                // The failure that ended the run stays the error; the reason
                // no fallback was used goes with it.
                Err(why) => return Err(error.context(format!("No fallback was used: {why:#}"))),
            }
        }
        Err(error)
    }
}

fn combine_guidance(workflow: Option<Message>, round: Option<Message>) -> Option<Message> {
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

/// The limits a tool batch runs under, from the profile as it stands: the
/// largest batch one response may request (a larger one is rejected whole,
/// so the model must know the number) and, with subagents, how many run at
/// once.
fn build_parallel_notice(profile: &Profile, capacity: Option<usize>) -> Option<Message> {
    profile.tools.then(|| {
        let limit = profile.pipeline.tool_calls_per_response;
        let mut text = format!(
            "Tool batches: one response may request at most {limit} tool calls; a larger batch is rejected before any of it runs."
        );
        if profile.pipeline.subagents {
            let slots = subagent_slots(profile, capacity);
            let source = capacity.map_or_else(
                || "The server does not report its parallel capacity".to_owned(),
                |n| format!("The current model server reports {n} parallel inference slots"),
            );
            text.push_str(&format!(
                "\n\nSubagent capacity: {source}. Builder can run up to {slots} research subagents concurrently with the current settings. The main agent waits while they run, so it does not consume an additional inference slot. Delegate independent, substantial investigations together in one tool response to gather information faster and preserve your context; only their reports return. Give each a bounded question and required evidence, then use the reports to continue the task. Avoid delegation for trivial reads or dependent work. Slots are shared with other server clients and are not guaranteed to be idle."
            ));
        }
        Message::text(Role::System, text)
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

/// What analyzing a round decided, with nothing yet announced: the plan for
/// the request, the counters the round leaves behind, and the events the
/// caller emits (or drops, when the round was analyzed before).
struct Analysis {
    plan: RoundPlan,
    counters: Counters,
    events: Vec<AgentEvent>,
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
    agent_guard: &AgentGuard,
    mut counters: Counters,
    markup_rejected: bool,
) -> Analysis {
    let mut events = Vec::new();
    let RoundFacts {
        history, outcomes, ..
    } = *facts;
    let pipeline = &agent.profile.pipeline;
    let streak = no_progress_streak(history, outcomes, facts.stall_handoff);
    let mut stagnation_parts = Vec::new();
    if streak >= pipeline.progress_check_calls {
        counters.stall_recoveries += 1;
        stagnation_parts.push(format!(
            "[Stagnation diagnostic] {streak} consecutive tool calls produced no new file edits or novel inspection results. Reassess your hypothesis, inspect a different path or run a diagnostic command, or state the concrete blocker."
        ));
    } else {
        counters.stall_recoveries = 0;
    }
    if let Some(thrash) = agent_guard.active_thrash() {
        stagnation_parts.push(thrash.diagnostic_message());
    }
    let stagnation_notice = (!stagnation_parts.is_empty())
        .then(|| Message::text(Role::System, stagnation_parts.join("\n\n")));
    let identical_shell_calls = pipeline.identical_shell_calls;
    let tool_guards = tool_guard_state(history, outcomes);
    let repeated = tool_guards
        .repetitions
        .values()
        .filter(|repetition| repetition.count >= identical_shell_calls)
        .max_by_key(|repetition| repetition.count);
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
            stagnation_notice,
        },
        counters,
        events,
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

enum ResponseOutcome {
    Continue,
    Done,
    Committed,
}

/// A model's finished response and what it is judged against: the attempt it
/// belongs to, the tools offered, and the round facts needed by completion
/// gates.
struct Response<'a> {
    attempt: i64,
    message: Message,
    definitions: &'a [Value],
    history: &'a [Message],
    outcomes: &'a HashMap<String, ToolOutcome>,
    todos: Option<&'a TodoList>,
    plan_mode: bool,
    remaining: Option<usize>,
}

/// Deterministically namespace any incoming provider tool-call ID that
/// collides with an ID already recorded in this session (e.g. local providers
/// that reset call IDs like `call_1` across rounds). Returns the number of
/// rewritten IDs.
pub(super) fn namespace_colliding_call_ids(
    tool_calls: &mut [ToolCall],
    used: &HashSet<String>,
) -> usize {
    if tool_calls.is_empty() || used.is_empty() {
        return 0;
    }
    let mut reserved = used.clone();
    for call in tool_calls.iter() {
        if !used.contains(&call.id) {
            reserved.insert(call.id.clone());
        }
    }
    let mut remapped = 0usize;
    for call in tool_calls.iter_mut() {
        if !used.contains(&call.id) {
            continue;
        }
        let mut suffix = 2usize;
        let fresh = loop {
            let candidate = format!("{}__r{suffix}", call.id);
            if !reserved.contains(&candidate) {
                break candidate;
            }
            suffix += 1;
        };
        reserved.insert(fresh.clone());
        call.id = fresh;
        remapped += 1;
    }
    remapped
}

fn validate_response_tool_calls<P: Provider>(
    agent: &Agent<P>,
    store: &mut impl ExecutionRepository,
    attempt: i64,
    tool_calls: &mut [ToolCall],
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
    // Providers (especially local OpenAI-compatible servers) occasionally reset
    // sequential IDs like `call_1` across rounds or after rewinds. Namespace
    // collisions deterministically on ingress so execution stays unambiguous
    // without aborting the turn.
    let old_ids = store.used_call_ids(&agent.session)?;
    let _ = namespace_colliding_call_ids(tool_calls, &old_ids);
    Ok(())
}

struct GateRejection<'a> {
    audit_prefix: &'a str,
    notice: &'a str,
    exhausted_msg: String,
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

fn handle_model_response<P: Provider>(
    agent: &Agent<P>,
    store: &mut (impl JournalRepository + ExecutionRepository + ResearchRepository),
    response: Response,
    state: &mut LoopState,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<ResponseOutcome> {
    let Response {
        attempt,
        mut message,
        definitions,
        history,
        outcomes,
        todos,
        plan_mode,
        remaining,
    } = response;
    validate_response_tool_calls(agent, store, attempt, &mut message.tool_calls)?;
    // A call to a tool not offered in this phase is answered with a crisp
    // redirection once the response is saved; it does not end the run and
    // keeps tool schemas 100% static for KV prefix caching.
    let unavailable: Vec<(ToolCall, String)> = message
        .tool_calls
        .iter()
        .filter_map(|call| {
            disallowed_tool_reason(call, definitions).map(|reason| (call.clone(), reason))
        })
        .collect();
    // A tool call the server did not parse arrives as text. Taken as the
    // answer it would end the run with raw markup and the call never made.
    if message.tool_calls.is_empty()
        && agent.profile.tools
        && message
            .content
            .as_deref()
            .is_some_and(contains_tool_call_markup)
    {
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
        return Ok(ResponseOutcome::Continue);
    }
    state.markup_rejections = 0;
    if message.tool_calls.is_empty() && agent.profile.tools {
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
                    attempt,
                    &message,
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
                );
            }
        }
        if agent.review.is_some()
            && !crate::review::report::standing(
                &store.history_messages(&agent.session)?,
                &store.tool_outcomes(&agent.session)?,
            )
            .1
        {
            state.review_answers_rejected += 1;
            return reject_completion_gate(
                store,
                attempt,
                &message,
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
            );
        }
        if agent.profile.pipeline.enabled
            && agent.profile.pipeline.completion_gate
            && !plan_mode
            && agent.approval != ApprovalMode::ReadOnly
            && agent.review.is_none()
            && remaining != Some(1)
            && let GateDecision::Block(receipt) = CompletionGatePolicy::evaluate(
                history,
                outcomes,
                todos,
                state.completion_gate_passes,
            )
        {
            store.finish_attempt(
                attempt,
                AttemptOutcome::Failed,
                &format!("Completion gate blocked premature completion: {receipt}"),
            )?;
            state.completion_gate_passes += 1;
            state.completion_gate_notice = Some(Message::text(Role::System, receipt.clone()));
            emit(AgentEvent::MemoryNotice(receipt));
            return Ok(ResponseOutcome::Continue);
        }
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

/// Why a call to a tool not offered this round is not run. Plan mode is not
/// decided here: [`Agent::execute`] refuses a write or execute call, whatever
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

/// How many responses in a row may write a tool call as text before the run
/// stops and says the server is not parsing them.
const MARKUP_RETRIES: usize = 2;

/// Whether `content` holds a tool call written out as text, in either form
/// chat templates use: Qwen's `<function=name>` followed by a
/// `<parameter=...>` or `</function>` (inside `<tool_call>` or bare), or
/// Hermes' `<tool_call>` followed by a JSON object naming the tool. Prose
/// that only mentions the tags has neither structure, and markup inside code
/// (a fenced block or a backtick span) is shown, not called.
fn contains_tool_call_markup(content: &str) -> bool {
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
mod markup_tests {
    use super::contains_tool_call_markup;

    #[test]
    fn a_tool_call_written_as_text_is_recognized_in_either_template_form() {
        let qwen = "I'll read it.\n<tool_call>\n<function=read_file>\n<parameter=path>\nsrc/main.rs\n</parameter>\n</function>\n</tool_call>";
        assert!(contains_tool_call_markup(qwen));
        assert!(contains_tool_call_markup(
            "<function=shell><parameter=command>ls</parameter></function>"
        ));
        let hermes = "<tool_call>\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a\"}}\n</tool_call>";
        assert!(contains_tool_call_markup(hermes));
    }

    #[test]
    fn prose_that_only_names_the_tags_is_an_answer() {
        assert!(!contains_tool_call_markup(
            "Qwen wraps calls in <tool_call> tags, and the server parses them."
        ));
        assert!(!contains_tool_call_markup("Use the <function=...> form."));
        assert!(!contains_tool_call_markup("All done: the tests pass."));
        // Prose about the format, with the tags but not a call's structure.
        assert!(!contains_tool_call_markup(
            "A call starts <function=name> and ends </function>, with <parameter=key> in between."
        ));
        assert!(!contains_tool_call_markup(
            "Hermes puts <tool_call>{a JSON object with \"name\"}</tool_call> around it."
        ));
    }

    #[test]
    fn markup_shown_as_code_is_an_answer() {
        let fenced = "The parser expects:\n```xml\n<tool_call>\n<function=read_file>\n<parameter=path>\na\n</parameter>\n</function>\n</tool_call>\n```\nThat is all.";
        assert!(!contains_tool_call_markup(fenced));
        let tilde = "~~~\n<tool_call>{\"name\": \"read_file\"}</tool_call>\n~~~";
        assert!(!contains_tool_call_markup(tilde));
        assert!(!contains_tool_call_markup(
            "Write `<function=shell><parameter=command>ls</parameter></function>` to call it."
        ));
        assert!(!contains_tool_call_markup(
            "Or ``<tool_call>{\"name\": \"shell\"}</tool_call>`` in Hermes."
        ));
        // Outside the code, a call is still one.
        assert!(contains_tool_call_markup(
            "```\nexample\n```\n<function=shell>\n<parameter=command>ls</parameter>\n</function>"
        ));
    }

    #[test]
    fn namespace_colliding_call_ids_rewrites_collisions_deterministically() {
        use super::namespace_colliding_call_ids;
        use builder_core::domain::protocol::{Function, ToolCall};
        use std::collections::HashSet;

        let used: HashSet<String> = ["call_1", "call_1__r2", "call_2"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let make = |id: &str| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: "{}".into(),
            },
        };
        let mut calls = vec![make("call_1"), make("call_fresh"), make("call_2")];
        let remapped = namespace_colliding_call_ids(&mut calls, &used);
        assert_eq!(remapped, 2);
        assert_eq!(calls[0].id, "call_1__r3");
        assert_eq!(calls[1].id, "call_fresh");
        assert_eq!(calls[2].id, "call_2__r2");
    }

    #[test]
    fn prompt_cache_key_for_session_is_stable_and_bounded() {
        use super::prompt_cache_key_for_session;

        let short = prompt_cache_key_for_session("2bc461f7-0000-4000-8000-000000000000");
        assert_eq!(short, "builder-2bc461f7-0000-4000-8000-000000000000");
        assert!(short.len() <= 64);

        let long_id = "a".repeat(120);
        let bounded = prompt_cache_key_for_session(&long_id);
        assert_eq!(bounded.len(), 64);
        assert!(bounded.starts_with("builder-"));
    }
}
