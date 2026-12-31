//! Macro-phase routing transitions, automated workflow handoffs, and
//! plain-text completion handling.

use super::{Access, Counters, Next, loop_turn::Turn, setup::RunSetup};
use crate::agent::{
    AgentEvent, Repositories,
    allowance::OutputAllowance,
    execution::WorkflowHandoffSignal,
    routing::RouteProposal,
    workflow::{AutomatedPlanWorkflow, WorkflowDecision},
};
use anyhow::Result;
use builder_core::domain::protocol::{Message, Role};
use builder_provider::{Event, Provider};

impl<P: Provider, S: Repositories> Turn<'_, '_, P, S> {
    /// Apply the router's proposal for this round. When it carries a transition,
    /// switch the agent through [`crate::agent::Agent::apply_transition_gated`]
    /// and commit the proposal the moment that succeeded, before anything slow
    /// that could be cancelled between the two. Then announce the switch,
    /// rebuild what the run derived from the old profile, and start the new
    /// profile's output allowance. Returns whether the profile changed.
    pub(super) async fn route(&mut self, proposal: RouteProposal) -> Result<bool> {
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
                (self.emit)(AgentEvent::ModelLoading {
                    model: transition.to_model.clone(),
                });
            }
            let applied = Box::pin(agent.apply_transition_gated(
                transition,
                self.config.subagents.as_deref(),
                self.emit,
            ))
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
        let window = agent.effective_context().await;
        let effort = agent.profile.reasoning_effort.map(|e| e.to_string());
        (self.emit)(AgentEvent::PhaseRouted {
            phase: transition.to_phase,
            profile: transition.to_profile,
            model: transition.to_model,
            same_endpoint: transition.same_endpoint,
            reason: transition.reason,
            context_tokens: window,
            effort,
        });
        if let Ok(messages) = self.store.messages(&agent.session) {
            let accounting = agent.context_accounting(&*self.store, &messages, window);
            (self.emit)(AgentEvent::ContextUpdated(accounting));
        }
        if let Some(fit) = agent.context_fit().await {
            (self.emit)(AgentEvent::MemoryNotice(fit.notice()));
        }
        self.setup = Box::pin(RunSetup::build(
            agent,
            self.allow_subagents,
            self.include_phase_handoff,
            self.config.subagents.is_some(),
        ))
        .await;
        *self.allowance = OutputAllowance::new(agent.profile.max_output_tokens);
        crate::agent::request_notes::announce(
            &agent.notes_shown,
            &agent.profile,
            window,
            self.emit,
        );
        Ok(true)
    }

    /// Apply the handoff a workflow stage ended with: on to the workflow's
    /// next stage, or the turn's end with the workflow's final message.
    pub(super) async fn hand_off(
        &mut self,
        handoff: Option<WorkflowHandoffSignal>,
    ) -> Result<Next> {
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
                    Box::pin(self.route(proposal)).await?;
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

    /// The model answered and the turn is over, unless the workflow sends a
    /// plain-text answer back with a nudge.
    pub(super) fn answered(&mut self) -> Result<Next> {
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
}
