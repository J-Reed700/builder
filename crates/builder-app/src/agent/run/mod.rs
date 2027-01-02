//! Model-round orchestration. Persist only complete, validated responses.

mod loop_turn;
mod planning;
mod response;
mod routing_handoff;
mod setup;

#[cfg(test)]
mod tests;

use crate::agent::{
    Agent, AgentEvent, Approval, Repositories, RunOptions, SubagentManager,
    allowance::OutputAllowance, instructions::ReportedWarnings, pending, routing::MacroPhaseRouter,
    workflow::AutomatedPlanWorkflow,
};
use anyhow::Result;
use builder_core::domain::{protocol::Message, routing::RoutingRepository};
use builder_provider::Provider;
use loop_turn::Turn;
use setup::RunSetup;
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
    /// implementer instead ([`MacroPhaseRouter::implementation_moves`]).
    fn implementation_handoff(&self) -> Option<&'static str> {
        match self {
            Self::Fixed(_) => None,
            Self::Routed { router, .. } => router
                .implementation_moves()
                .then_some(super::IMPLEMENTATION_HANDOFF_REFUSAL),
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
    /// call as text.
    markup_rejections: usize,
    /// Final answers a `/review` sent back for having no accepted report.
    review_answers_rejected: usize,
    /// Number of times `CompletionGatePolicy` has redirected a premature
    /// final answer during this user turn (hard-capped at `MAX_GATE_PASSES`).
    completion_gate_passes: usize,
    /// Pending factual receipt from `CompletionGatePolicy` to inject on the
    /// next round.
    completion_gate_notice: Option<Message>,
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

/// Whether the loop goes on to another round or the turn is over.
#[derive(PartialEq, Eq)]
enum Next {
    Round,
    Done,
}

impl<P: Provider> Agent<P> {
    pub async fn run(
        &self,
        store: &mut impl Repositories,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
    ) -> Result<()> {
        let mut allowance = OutputAllowance::new(self.profile.max_output_tokens);
        Box::pin(self.run_until(store, emit, approve, BudgetEnd::Pause, &mut allowance)).await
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
        Box::pin(run_loop(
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
        ))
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
        Box::pin(run_loop(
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
        ))
        .await
    }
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
    let allow_subagents = !store.is_subagent(&access.agent().session)?;
    let include_phase_handoff = access.workflow().is_some();
    let setup = Box::pin(RunSetup::build(
        access.agent(),
        allow_subagents,
        include_phase_handoff,
        config.subagents.is_some(),
    ))
    .await;
    let window = access.agent().effective_context().await;
    super::request_notes::announce(
        &access.agent().notes_shown,
        &access.agent().profile,
        window,
        emit,
    );
    if allow_subagents && let Some(extensions) = &access.agent().extensions {
        for (key, problem) in extensions.mcp().problems().await {
            let key = ("mcp".to_owned(), key);
            if access.agent().notes_shown.first_time(&key, "problem") {
                emit(AgentEvent::MemoryNotice(problem));
            }
        }
    }
    Box::pin(
        Turn {
            access,
            store,
            emit,
            approve,
            allowance,
            config,
            allow_subagents,
            include_phase_handoff,
            setup,
            state: LoopState::default(),
            reported_warnings: ReportedWarnings::default(),
        }
        .run(),
    )
    .await
}
