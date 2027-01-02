//! Macro-phase routing transitions, automated workflow handoffs, and
//! plain-text completion handling.

use super::{Access, Counters, Next, loop_turn::Turn, setup::RunSetup};
use crate::agent::{
    AgentEvent, Repositories,
    allowance::OutputAllowance,
    execution::WorkflowHandoffSignal,
    routing::{MacroPhase, RouteProposal, TransitionReason},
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
    ///
    /// The new stage and its prompt are saved before the model switch, which
    /// can fail, be cancelled, or be put off: the router then proposes the
    /// switch to that stage's phase again at the next round, and its model
    /// finds the prompt. Saved after the switch, a turn that ended in between
    /// would go on with the earlier stage and never hand off.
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
                self.store.append(
                    &self.access.agent().session,
                    &Message::text(Role::User, handoff_prompt),
                )?;
                self.state.counters = Counters::default();
                self.state.round = None;
                if let Access::Routed { router, .. } = &self.access {
                    let proposal = router.propose_workflow_phase(phase, reason)?;
                    Box::pin(self.route(proposal)).await?;
                }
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
                self.return_to_implementer().await;
                return Ok(Next::Done);
            }
            Err(reason) => (self.emit)(AgentEvent::MemoryNotice(reason)),
        }
        Ok(Next::Round)
    }

    /// After an automated workflow that ended on the reviewer, move the
    /// session back to the implementer: the workflow brought the reviewer in,
    /// not the user, whose next request is ordinary work. The workflow is
    /// over either way, so a switch that fails is only reported.
    async fn return_to_implementer(&mut self) {
        let proposal = match &self.access {
            Access::Routed { router, .. } if router.phase() == MacroPhase::Review => router
                .propose_workflow_phase(MacroPhase::Implement, TransitionReason::WorkflowEnded),
            _ => return,
        };
        let moved = match proposal {
            Ok(proposal) => Box::pin(self.route(proposal)).await.map(drop),
            Err(error) => Err(error),
        };
        if let Err(error) = moved {
            (self.emit)(AgentEvent::MemoryNotice(format!(
                "Could not move back to the implementer's model: {error:#}. The session stays on the reviewer; change it with /model or /profile."
            )));
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{
        Agent, Approval, ApprovalMode,
        instructions::ReportedWarnings,
        routing::{MacroPhaseRouter, RoundSignal, TransitionReason},
        run::{BudgetEnd, LoopConfig, LoopState, Mode},
        workflow::WorkflowStage,
    };
    use builder_config::{Profile, RoleTarget};
    use builder_core::domain::{
        research,
        routing::RoutingRepository,
        session::{JournalRepository, SessionRepository},
    };
    use builder_provider::{Event as ModelEvent, Provider};
    use builder_store::Store;
    use builder_tools::{PhaseHandoffOutcome, Workspace};
    use serde_json::Value;
    use std::collections::BTreeMap;

    /// What becomes of a switch to another model.
    #[derive(Clone, Copy)]
    enum Switch {
        Works,
        Fails,
        Hangs,
    }

    struct DummyProvider(Switch);

    impl Provider for DummyProvider {
        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(ModelEvent),
        ) -> Result<Message> {
            Ok(Message::text(Role::Assistant, "ok"))
        }

        async fn switch_model(&self, _model: &str) -> Result<bool> {
            match self.0 {
                Switch::Works => Ok(true),
                Switch::Fails => anyhow::bail!("simulated gate switch failure"),
                Switch::Hangs => std::future::pending().await,
            }
        }
    }

    fn routed_setup(
        switch: Switch,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Store,
        Agent<DummyProvider>,
        MacroPhaseRouter,
        String,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("wf", "local", dir.path(), "system").unwrap();
        let mut impl_profile = Profile {
            model: "impl-model".into(),
            ..Profile::default()
        };
        impl_profile.routing.reviewer = Some(RoleTarget {
            profile: None,
            model: Some("review-model".into()),
        });
        let mut profiles = BTreeMap::new();
        profiles.insert("local".into(), impl_profile.clone());

        let mut router = MacroPhaseRouter::new("local".into(), impl_profile.clone(), profiles);
        router.start_workflow(AutomatedPlanWorkflow::new(2, true));
        store.save_routing(&session, &router.record()).unwrap();

        let agent = Agent::new(
            DummyProvider(switch),
            impl_profile,
            Workspace::unenforced(dir.path()).unwrap(),
            session.clone(),
            ApprovalMode::Trust,
            None,
        );
        (dir, home, store, agent, router, session)
    }

    /// Hand off from the implementer to the reviewer, waiting only briefly for
    /// a switch that never ends.
    async fn hand_off_to_review(
        store: &mut Store,
        agent: &mut Agent<DummyProvider>,
        router: &mut MacroPhaseRouter,
    ) -> Option<Result<Next>> {
        let setup = RunSetup {
            runtime: builder_config::SessionRuntimeConfig::from_profile(&agent.profile),
            definitions: Vec::new(),
            parallel_notice: None,
        };
        let mut turn = Turn {
            access: Access::Routed { agent, router },
            store,
            emit: &mut |_| {},
            approve: &mut |_: &Approval<'_>| true,
            allowance: &mut OutputAllowance::new(1024),
            config: LoopConfig {
                budget_end: BudgetEnd::Pause,
                mode: Mode::default(),
                subagents: None,
            },
            allow_subagents: false,
            include_phase_handoff: true,
            setup,
            state: LoopState::default(),
            reported_warnings: ReportedWarnings::default(),
        };
        let handoff = turn.hand_off(Some(WorkflowHandoffSignal {
            outcome: PhaseHandoffOutcome::ReadyForReview,
            summary: "all tests pass".into(),
        }));
        tokio::time::timeout(std::time::Duration::from_millis(200), handoff)
            .await
            .ok()
    }

    /// Where the workflow stands in `router`, and the switch it proposes for
    /// the next round.
    fn next_round(router: &MacroPhaseRouter) -> (WorkflowStage, Option<TransitionReason>) {
        let proposal = router
            .propose_round(RoundSignal {
                tool_phase: research::Phase::Diagnose,
                has_todo_list: true,
                ..Default::default()
            })
            .unwrap();
        (
            router.workflow().unwrap().stage(),
            proposal.transition().map(|transition| transition.reason),
        )
    }

    #[tokio::test]
    async fn a_handoff_whose_switch_fails_or_is_cancelled_is_taken_up_by_the_next_round() {
        for switch in [Switch::Fails, Switch::Hangs] {
            let (_dir, _home, mut store, mut agent, mut router, session) = routed_setup(switch);
            match hand_off_to_review(&mut store, &mut agent, &mut router).await {
                Some(Err(error)) => {
                    assert!(format!("{error:#}").contains("simulated gate switch failure"));
                }
                Some(Ok(_)) => panic!("the switch cannot succeed"),
                None => assert!(matches!(switch, Switch::Hangs)),
            }

            // As much for the run that goes on in this process as for one that
            // reads the chat's routing back.
            let mut restored = routed_setup(Switch::Works).4;
            restored.restore(&store.routing(&session).unwrap().unwrap());
            for router in [&router, &restored] {
                assert_eq!(
                    next_round(router),
                    (
                        WorkflowStage::Reviewing { cycle: 1 },
                        Some(TransitionReason::AutoReviewStarted)
                    )
                );
            }
            let messages = store.messages(&session).unwrap();
            let last = messages.last().unwrap();
            assert_eq!(last.role, Role::User);
            assert!(
                last.content.as_deref().unwrap().contains("all tests pass"),
                "{last:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_handoff_that_switches_has_nothing_left_to_propose() {
        let (_dir, _home, mut store, mut agent, mut router, session) = routed_setup(Switch::Works);
        let next = hand_off_to_review(&mut store, &mut agent, &mut router).await;
        assert!(matches!(next, Some(Ok(Next::Round))));
        assert_eq!(agent.profile.model, "review-model");
        assert_eq!(
            next_round(&router),
            (WorkflowStage::Reviewing { cycle: 1 }, None)
        );
        assert_eq!(store.routing(&session).unwrap(), Some(router.record()));
    }
}
