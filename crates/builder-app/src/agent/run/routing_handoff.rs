//! Macro-phase routing transitions, automated workflow handoffs, and
//! plain-text completion handling.

use super::{Access, Counters, Next, loop_turn::Turn, setup::RunSetup};
use crate::agent::{
    AgentEvent, Repositories,
    allowance::OutputAllowance,
    execution::WorkflowHandoffSignal,
    routing::RouteProposal,
    workflow::{AutomatedPlanWorkflow, WorkflowDecision, WorkflowStage},
};
use anyhow::Result;
use builder_core::domain::protocol::{Message, Role};
use builder_provider::{Event, Provider};

/// Outcome of attempting to apply a router proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RouteOutcome {
    /// Profile/model switched and the proposal was committed.
    Switched,
    /// No profile/model switch was needed; the proposal was committed.
    Unchanged,
    /// Switch was deferred while active subagents run on a single-model gate.
    Deferred,
}

impl<P: Provider, S: Repositories> Turn<'_, '_, P, S> {
    /// Apply the router's proposal for this round. Returns whether the profile
    /// changed (`true` only on [`RouteOutcome::Switched`]).
    pub(super) async fn route(&mut self, proposal: RouteProposal) -> Result<bool> {
        Ok(self.route_detailed(proposal).await? == RouteOutcome::Switched)
    }

    /// Apply the router's proposal for this round, distinguishing an applied
    /// switch, a same-profile commit, and a gate-deferred switch.
    pub(super) async fn route_detailed(&mut self, proposal: RouteProposal) -> Result<RouteOutcome> {
        let Access::Routed { agent, router } = &mut self.access else {
            return Ok(RouteOutcome::Unchanged);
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
                return Ok(RouteOutcome::Deferred);
            }
        }
        router.commit(proposal)?;
        self.store.save_routing(&agent.session, &router.record())?;
        let Some(transition) = transition else {
            return Ok(RouteOutcome::Unchanged);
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
        Ok(RouteOutcome::Switched)
    }

    /// Apply the handoff a workflow stage ended with: on to the workflow's
    /// next stage, or the turn's end with the workflow's final message.
    ///
    /// Evaluates the workflow transition on a cloned state machine first so
    /// neither `wf.stage`, the persisted routing record, nor the session
    /// journal is mutated if routing is deferred (or fails).
    pub(super) async fn hand_off(
        &mut self,
        handoff: Option<WorkflowHandoffSignal>,
    ) -> Result<Next> {
        let preview = match (handoff, &self.access) {
            (Some(signal), Access::Routed { router, .. }) => router.workflow().map(|wf| {
                let mut next_wf = wf.clone();
                let decision = next_wf.apply_handoff(signal.outcome, signal.summary);
                let stage = next_wf.stage();
                let max_cycles = next_wf.max_review_cycles();
                (decision, next_wf, stage, max_cycles)
            }),
            _ => None,
        };
        let Some((decision, next_wf, stage, max_cycles)) = preview else {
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
                let route_outcome = if let Access::Routed { router, .. } = &self.access {
                    let proposal = router.propose_workflow_phase(phase, reason)?;
                    Box::pin(self.route_detailed(proposal)).await?
                } else {
                    RouteOutcome::Unchanged
                };
                self.finalize_handoff_transition(
                    route_outcome,
                    next_wf,
                    next_stage,
                    max_cycles,
                    handoff_prompt,
                    banner,
                )?;
            }
            Ok(WorkflowDecision::Finish {
                banner,
                final_message,
                ..
            }) => {
                self.commit_workflow(next_wf);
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

    fn commit_workflow(&mut self, next_wf: AutomatedPlanWorkflow) {
        if let Access::Routed { router, .. } = &mut self.access
            && let Some(wf) = router.workflow_mut()
        {
            *wf = next_wf;
        }
    }

    pub(super) fn finalize_handoff_transition(
        &mut self,
        route_outcome: RouteOutcome,
        next_wf: AutomatedPlanWorkflow,
        next_stage: WorkflowStage,
        max_cycles: u8,
        handoff_prompt: String,
        banner: String,
    ) -> Result<()> {
        if route_outcome == RouteOutcome::Deferred {
            (self.emit)(AgentEvent::MemoryNotice(format!(
                "Deferred workflow handoff to {} while active subagents finish on this endpoint.",
                next_stage.label()
            )));
            return Ok(());
        }
        self.commit_workflow(next_wf);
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
        Ok(())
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
        routing::MacroPhaseRouter,
        run::{BudgetEnd, LoopConfig, LoopState, Mode},
    };
    use builder_config::{Profile, RoleTarget};
    use builder_core::domain::{
        routing::RoutingRepository,
        session::{JournalRepository, SessionRepository},
    };
    use builder_provider::{Event as ModelEvent, Provider};
    use builder_store::Store;
    use builder_tools::{PhaseHandoffOutcome, Workspace};
    use serde_json::Value;
    use std::collections::BTreeMap;

    struct DummyProvider {
        fail_switch: bool,
    }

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
            if self.fail_switch {
                anyhow::bail!("simulated gate switch failure");
            }
            Ok(true)
        }
    }

    fn routed_setup(
        fail_switch: bool,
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
            DummyProvider { fail_switch },
            impl_profile,
            Workspace::unenforced(dir.path()).unwrap(),
            session.clone(),
            ApprovalMode::Trust,
            None,
        );
        (dir, home, store, agent, router, session)
    }

    #[test]
    fn deferred_route_during_hand_off_leaves_stage_routing_and_journal_untouched() {
        let (_dir, _home, mut store, mut agent, mut router, session) = routed_setup(false);
        let initial_stage = router.workflow().unwrap().stage();
        let initial_record = store.routing(&session).unwrap();
        let initial_msgs = store.messages(&session).unwrap().len();

        let mut next_wf = router.workflow().unwrap().clone();
        let decision = next_wf
            .apply_handoff(PhaseHandoffOutcome::ReadyForReview, "all tests pass".into())
            .unwrap();
        let WorkflowDecision::Transition {
            next_stage,
            handoff_prompt,
            banner,
            ..
        } = decision
        else {
            panic!("expected transition");
        };

        let mut events = Vec::new();
        let mut emit = |ev: AgentEvent| events.push(ev);
        let mut approve = |_: &Approval<'_>| true;
        let mut allowance = OutputAllowance::new(1024);
        let setup = RunSetup {
            runtime: builder_config::SessionRuntimeConfig::from_profile(&agent.profile),
            definitions: Vec::new(),
            parallel_notice: None,
        };
        let mut turn = Turn {
            access: Access::Routed {
                agent: &mut agent,
                router: &mut router,
            },
            store: &mut store,
            emit: &mut emit,
            approve: &mut approve,
            allowance: &mut allowance,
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

        turn.finalize_handoff_transition(
            RouteOutcome::Deferred,
            next_wf,
            next_stage,
            2,
            handoff_prompt,
            banner,
        )
        .unwrap();

        assert_eq!(router.workflow().unwrap().stage(), initial_stage);
        assert_eq!(store.routing(&session).unwrap(), initial_record);
        assert_eq!(store.messages(&session).unwrap().len(), initial_msgs);
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                AgentEvent::MemoryNotice(msg) if msg.contains("Deferred workflow handoff")
            )),
            "expected deferred notice, got: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, AgentEvent::WorkflowStageChanged { .. })),
            "must not emit WorkflowStageChanged on deferred route"
        );
    }

    #[tokio::test]
    async fn failed_route_during_hand_off_leaves_stage_routing_and_journal_untouched() {
        let (_dir, _home, mut store, mut agent, mut router, session) = routed_setup(true);
        let initial_stage = router.workflow().unwrap().stage();
        let initial_record = store.routing(&session).unwrap();
        let initial_msgs = store.messages(&session).unwrap().len();

        let mut events = Vec::new();
        let mut emit = |ev: AgentEvent| events.push(ev);
        let mut approve = |_: &Approval<'_>| true;
        let mut allowance = OutputAllowance::new(1024);
        let setup = RunSetup {
            runtime: builder_config::SessionRuntimeConfig::from_profile(&agent.profile),
            definitions: Vec::new(),
            parallel_notice: None,
        };
        let mut turn = Turn {
            access: Access::Routed {
                agent: &mut agent,
                router: &mut router,
            },
            store: &mut store,
            emit: &mut emit,
            approve: &mut approve,
            allowance: &mut allowance,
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

        let Err(err) = turn
            .hand_off(Some(WorkflowHandoffSignal {
                outcome: PhaseHandoffOutcome::ReadyForReview,
                summary: "ready".into(),
            }))
            .await
        else {
            panic!("expected hand_off to propagate switch failure");
        };
        assert!(format!("{err:#}").contains("simulated gate switch failure"));
        assert_eq!(router.workflow().unwrap().stage(), initial_stage);
        assert_eq!(store.routing(&session).unwrap(), initial_record);
        assert_eq!(store.messages(&session).unwrap().len(), initial_msgs);
    }
}
