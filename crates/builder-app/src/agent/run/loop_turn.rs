//! Core turn loop: tool-batch recovery, request preparation, model streaming,
//! prompt-size calibration, and bounded retries on failure.

use super::{
    Access, BudgetEnd, LoopConfig, LoopState, Next,
    planning::{RoundFacts, RoundPlan, combine_guidance},
    response::{Response, ResponseOutcome, handle_model_response},
    setup::RunSetup,
};
use crate::agent::{
    AgentEvent, Approval, CONTEXT_HEADROOM, Repositories,
    allowance::OutputAllowance,
    calibration::{Calibration, RequestSize},
    execution::{ToolRunPolicy, WorkflowHandoffSignal},
    guard::{MAX_REPEATED_ROUNDS, repeated_rounds},
    instructions::ReportedWarnings,
    pending,
    request::{PreparedRequest, RequestContext},
    usage,
    workflow::AutomatedPlanWorkflow,
};
use anyhow::{Result, bail};
use builder_core::domain::{
    execution::{AttemptOutcome, ToolOutcome},
    protocol::{Message, Role},
};
use builder_provider::{Event, OutputLimit, Provider, TransientFailure};
use std::collections::HashMap;

/// Inputs gathered for one round before building its outbound [`PreparedRequest`].
struct RoundRequestInputs<'a> {
    messages: Vec<Message>,
    history: &'a [Message],
    outcomes: &'a HashMap<String, ToolOutcome>,
    facts: &'a RoundFacts<'a>,
    round_plan: RoundPlan,
    remaining: Option<usize>,
    effective_context_tokens: usize,
}

/// One run of the loop: the agent, its journal and the caller's callbacks,
/// and what its rounds carry from one to the next.
pub(super) struct Turn<'t, 'a, P, S> {
    pub(super) access: Access<'a, P>,
    pub(super) store: &'t mut S,
    pub(super) emit: &'t mut dyn FnMut(AgentEvent),
    pub(super) approve: &'t mut dyn FnMut(&Approval<'_>) -> bool,
    pub(super) allowance: &'t mut OutputAllowance,
    pub(super) config: LoopConfig,
    pub(super) allow_subagents: bool,
    pub(super) include_phase_handoff: bool,
    pub(super) setup: RunSetup,
    pub(super) state: LoopState,
    pub(super) reported_warnings: ReportedWarnings,
}

impl<P: Provider, S: Repositories> Turn<'_, '_, P, S> {
    pub(super) async fn run(mut self) -> Result<()> {
        let mut journal_start = None;
        for round in 0.. {
            if self
                .access
                .agent()
                .max_rounds
                .is_some_and(|cap| round >= cap)
            {
                break;
            }
            let handoff = Box::pin(self.recover_tools()).await?;
            if Box::pin(self.hand_off(handoff)).await? == Next::Done {
                return Ok(());
            }
            if let Some(report) = self.panel_report() {
                let session = self.access.agent().session.clone();
                self.store
                    .append(&session, &Message::text(Role::Assistant, report))?;
                self.run_stop_hook().await;
                self.access.finish_turn(self.store)?;
                return Ok(());
            }
            let mut messages = self.store.messages(&self.access.agent().session)?;
            if !pending(&messages) {
                self.access.finish_turn(self.store)?;
                return Ok(());
            }
            if self.deliver_reports().await? {
                messages = self.store.messages(&self.access.agent().session)?;
            }
            let history = self.store.history_messages(&self.access.agent().session)?;
            let outcomes = self.store.tool_outcomes(&self.access.agent().session)?;
            // Counted from where this run began, so that /retry gets going again.
            let start = *journal_start.get_or_insert(history.len());
            let recent = &history[start.min(history.len())..];
            if repeated_rounds(recent, &outcomes) >= MAX_REPEATED_ROUNDS {
                bail!(
                    "Stopped: the last {MAX_REPEATED_ROUNDS} model rounds only repeated earlier calls and got the same results. The work is saved; /retry continues it, and a message can point the model elsewhere."
                );
            }
            let (facts, mut round_plan) = Box::pin(self.plan_round(&history, &outcomes)).await?;

            let effective_context_tokens = self.access.agent().effective_context().await;
            self.allowance.fit_to(effective_context_tokens);
            if self.report_budget_exhausted(&messages, effective_context_tokens) {
                return Ok(());
            }

            let remaining = self.access.agent().max_rounds.map(|cap| cap - round);
            self.ask_for_report(&mut round_plan, &history, &outcomes);
            let prepared = Box::pin(self.prepare_round_request(RoundRequestInputs {
                messages,
                history: &history,
                outcomes: &outcomes,
                facts: &facts,
                round_plan,
                remaining,
                effective_context_tokens,
            }))
            .await?;
            let raw = prepared.size;
            let sent_output = prepared.max_output_tokens;
            let attempt = self.store.begin_attempt(&self.access.agent().session)?;
            let (result, reported) = Box::pin(self.complete(&prepared.messages, sent_output)).await;
            let reserved = self.allowance.reserve(
                self.access
                    .agent()
                    .reserved_output(effective_context_tokens),
            );
            let recorded = self.calibrate(raw, reported, reserved, effective_context_tokens);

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
                            plan_mode: self.config.mode.plan,
                            budget_end: self.config.budget_end,
                            remaining,
                        },
                        &mut self.state,
                        self.emit,
                    )? {
                        ResponseOutcome::Continue => continue,
                        ResponseOutcome::Done => {
                            if self.answered()? == Next::Done {
                                self.run_stop_hook().await;
                                return Ok(());
                            }
                        }
                        ResponseOutcome::Committed => {}
                    }
                }
                Err(error) => {
                    Box::pin(self.retry(
                        error,
                        attempt,
                        raw,
                        recorded,
                        effective_context_tokens,
                        sent_output,
                    ))
                    .await?;
                }
            }
        }
        if self.config.budget_end == BudgetEnd::Report {
            Box::pin(self.recover_tools()).await?;
            return Ok(());
        }
        bail!(
            "Stopped at the requested limit of {} model rounds. Work remains pending and saved; /retry continues it.",
            self.access.agent().max_rounds.unwrap_or_default()
        )
    }

    /// Give the model the reports of the background subagents that finished
    /// since its last request; those of an idle chat start a turn of their
    /// own. Whether there were any.
    async fn deliver_reports(&mut self) -> Result<bool> {
        let agent = self.access.agent();
        let Some(subagents) = self
            .config
            .subagents
            .as_ref()
            .filter(|manager| manager.has_pending_completions(Some(&agent.session)))
        else {
            return Ok(false);
        };
        // A quarter of the window, at two bytes a token.
        let room = agent.effective_context().await / 2;
        let from = subagents.deliver_to_turn(self.store, &agent.session, room)?;
        if from.is_empty() {
            return Ok(false);
        }
        (self.emit)(AgentEvent::SubagentNotice(format!(
            "Subagent report{} received: {}",
            if from.len() == 1 { "" } else { "s" },
            from.join(", ")
        )));
        Ok(true)
    }

    /// The accepted report of a panel's reviewer, which ends its run. The panel
    /// shows the report itself, so asking the model to repeat it would only
    /// keep the user waiting. A review in the chat still answers the user.
    fn panel_report(&self) -> Option<String> {
        let agent = self.access.agent();
        if self.allow_subagents || agent.review.is_none() {
            return None;
        }
        agent
            .review_report
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|report| report.rendered.clone())
    }

    async fn run_stop_hook(&self) {
        let agent = self.access.agent();
        let _ = agent
            .workspace
            .run_lifecycle_hook(
                builder_tools::HookEvent::Stop,
                None,
                serde_json::json!({
                    "session_id": agent.session,
                    "model": agent.profile.model,
                }),
            )
            .await;
    }

    /// Stop delegating/exploring and hand off to the final report once the
    /// next tool round's calibrated request (`history + tool definitions +
    /// actual reserved output`) reaches `compact_threshold()`, matching
    /// `prepare_request` / `ContextAccounting`. It sets aside no more for a
    /// larger retry: up to half the window would be lost to one that may never
    /// come.
    fn report_budget_exhausted(
        &self,
        messages: &[Message],
        effective_context_tokens: usize,
    ) -> bool {
        if self.config.budget_end != BudgetEnd::Report {
            return false;
        }
        let agent = self.access.agent();
        let reserved = self
            .allowance
            .reserve(agent.reserved_output(effective_context_tokens));
        let definitions_overhead = builder_core::text::json_byte_len(&self.setup.definitions)
            .map(|bytes| bytes / 2)
            .unwrap_or(0);
        let calibration = agent.load_calibration(&*self.store);
        let mut visible_storage;
        let visible: &[Message] = if agent.profile.auto_compact {
            let wm = agent
                .mask_watermark
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if wm.is_empty() {
                messages
            } else {
                visible_storage = messages.to_vec();
                wm.apply_readonly(&mut visible_storage);
                drop(wm);
                &visible_storage
            }
        } else {
            messages
        };
        let raw = RequestSize {
            conversation: crate::agent::estimate_history_text_tokens(visible, &agent.profile),
            overhead: definitions_overhead,
            images: crate::agent::estimate_image_tokens(visible, agent.profile.api),
        };
        let accounting =
            agent.accounting_for(&calibration, raw, reserved, effective_context_tokens);
        accounting.budget_used() >= accounting.compact_threshold()
    }

    async fn prepare_round_request(
        &mut self,
        inputs: RoundRequestInputs<'_>,
    ) -> Result<PreparedRequest> {
        let RoundRequestInputs {
            messages,
            history,
            outcomes,
            facts,
            mut round_plan,
            remaining,
            effective_context_tokens,
        } = inputs;
        let workflow_guidance = self
            .access
            .workflow()
            .filter(|wf| !wf.is_finished())
            .map(AutomatedPlanWorkflow::runtime_guidance);
        let guidance = combine_guidance(workflow_guidance, round_plan.guidance.take());
        Box::pin(self.access.agent().prepare_request(
            self.store,
            RequestContext {
                messages,
                history,
                outcomes,
                definitions: &self.setup.definitions,
                parallel_notice: self.setup.parallel_notice.as_ref(),
                remaining,
                phase: &facts.phase,
                guidance,
                continuation: round_plan.continuation.take(),
                todo_packet: round_plan.todo_packet.take(),
                completion_gate_notice: self.state.completion_gate_notice.take(),
                effective_context_tokens,
                plan_mode: self.config.mode.plan,
                reported_warnings: &mut self.reported_warnings,
            },
            self.allowance,
            self.emit,
        ))
        .await
    }

    /// Settle the tool calls the journal left open; a workflow stage that one
    /// of them ended comes back as its handoff.
    async fn recover_tools(&mut self) -> Result<Option<WorkflowHandoffSignal>> {
        Box::pin(self.access.agent().recover_tools(
            self.store,
            self.emit,
            self.approve,
            ToolRunPolicy {
                plan_mode: self.config.mode.plan,
                implementation_handoff: self.access.implementation_handoff(),
                subagents: self.config.subagents.as_ref(),
                workflow: self.access.workflow(),
            },
        ))
        .await
    }

    /// Send the round's request and stream its response, with the prompt
    /// size the server reported. What the response used is recorded even
    /// when it is then rejected or cut off.
    async fn complete(
        &mut self,
        request: &[Message],
        max_output_tokens: usize,
    ) -> (Result<Message>, Option<usize>) {
        let mut reported = None;
        let mut initial_prompt_bytes: Option<usize> = None;
        let mut current_prompt_bytes: Option<usize> = None;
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
                max_output_tokens,
                &mut |event| {
                    tally.observe(&event);
                    if let Event::Prompt { bytes } = event {
                        initial_prompt_bytes.get_or_insert(bytes);
                        current_prompt_bytes = Some(bytes);
                    }
                    // Calibrate only from attempts whose prompt matches the
                    // `raw` request measured before the call: a retry that
                    // appended an ephemeral note (e.g. after a reasoning-only
                    // reply) sends more bytes and would skew density upward.
                    // A later report without prompt tokens, such as an
                    // output-only delta, must not erase an earlier count.
                    if current_prompt_bytes == initial_prompt_bytes
                        && let Event::Usage(usage) = &event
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
    fn calibrate(
        &mut self,
        raw: RequestSize,
        reported: Option<usize>,
        reserved: usize,
        effective_context_tokens: usize,
    ) -> Option<Calibration> {
        let reported = reported?;
        match self.access.agent().record_usage(self.store, raw, reported) {
            Ok(calibration) => {
                let accounting = self.access.agent().accounting_for(
                    &calibration,
                    raw,
                    reserved,
                    effective_context_tokens,
                );
                (self.emit)(AgentEvent::ContextUpdated(accounting));
                Some(calibration)
            }
            Err(error) => {
                (self.emit)(AgentEvent::MemoryNotice(format!(
                    "Prompt-size calibration not saved: {error:#}"
                )));
                None
            }
        }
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
        sent_output: usize,
    ) -> Result<()> {
        self.store
            .finish_attempt(attempt, AttemptOutcome::Failed, &error.to_string())?;
        // The server refused the pictures: remember it, say so once, and go
        // round again, which sends their markers instead. A request with no
        // pictures left cannot be refused for them.
        if error.is::<builder_provider::ImagesRejected>() && self.access.agent().refuse_images() {
            (self.emit)(crate::agent::images::refusal_notice(
                &self.access.agent().profile.model,
            ));
            return Ok(());
        }
        if error.is::<OutputLimit>()
            && self.retry_output_limit(raw, recorded, effective_context_tokens, sent_output)
        {
            return Ok(());
        }
        if error.is::<TransientFailure>() {
            return self.retry_transient_fallback(error).await;
        }
        Err(error)
    }

    /// Retries a response cut off at its output limit with more room, for as
    /// long as the window has more to give. Partial text and tool calls from
    /// the failed attempt stay discarded.
    fn retry_output_limit(
        &mut self,
        raw: RequestSize,
        recorded: Option<Calibration>,
        effective_context_tokens: usize,
        sent_output: usize,
    ) -> bool {
        let calibration =
            recorded.unwrap_or_else(|| self.access.agent().load_calibration(&*self.store));
        let used = calibration
            .count(raw)
            .total()
            .saturating_add(CONTEXT_HEADROOM);
        let room = effective_context_tokens.saturating_sub(used);
        // Cut off by the allowance: more is what the window still has free.
        // Cut off by a full window: the next round compacts to give the retry
        // the room.
        let full = sent_output < self.allowance.tokens();
        let mut larger = None;
        if !full {
            larger = self.allowance.grow(room);
        }
        if larger.is_none() && self.access.agent().profile.auto_compact {
            larger = self
                .allowance
                .make_room(sent_output, effective_context_tokens / 2);
        }
        if larger.is_none() && full {
            larger = self.allowance.grow(room);
        }
        if let Some(budget) = larger {
            (self.emit)(AgentEvent::OutputRecovery {
                budget,
                compacting: false,
            });
            return true;
        }
        false
    }

    /// The endpoint kept failing after its own retries: another target the
    /// user configured may answer.
    async fn retry_transient_fallback(&mut self, error: anyhow::Error) -> Result<()> {
        let Access::Routed { router, .. } = &self.access else {
            return Err(error);
        };
        match router.propose_fallback(&error) {
            Ok(Some(proposal)) => match Box::pin(self.route(proposal)).await {
                Ok(_) => Ok(()),
                Err(switch) => Err(error.context(format!("The fallback failed too: {switch:#}"))),
            },
            Ok(None) => Err(error),
            // The failure that ended the run stays the error; the reason
            // no fallback was used goes with it.
            Err(why) => Err(error.context(format!("No fallback was used: {why:#}"))),
        }
    }
}
