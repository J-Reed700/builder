use super::{
    Agent, AgentEvent, ApprovalMode, AutomatedPlanWorkflow, Repositories, SubagentManager,
    guard::{
        ToolGuardViolation, blocked_outcome_name, invalid_tool_call_id,
        structurally_valid_tool_call, tool_guard_state, tool_guard_violation,
    },
    subagent::WorktreeSubagentRequest,
    subagent_manager::SpawnSubagentRequest,
    subagent_slots, usage,
};
use anyhow::{Result, bail};
use builder_core::{
    domain::execution::{ExecutionRepository, ToolOutcome, ToolRunState},
    domain::protocol::{Message, Role, ToolCall},
    domain::session::{FileCheckpointRepository, JournalRepository, TurnFileCheckpointInput},
    domain::subagent::{SubagentIsolation, SubagentMode},
};
use builder_provider::Provider;
use builder_tools::{
    Action, FileMutationRecord, PhaseHandoffOutcome, Risk, Workspace,
    security::permission_rules::{UserApproval, Verdict},
};
use std::sync::Arc;

/// Validated `phase_handoff` call captured during tool execution so `run_loop`
/// can advance the automated workflow cleanly after committing tool results.
#[derive(Debug, Clone)]
pub(super) struct WorkflowHandoffSignal {
    pub outcome: PhaseHandoffOutcome,
    pub summary: String,
}

/// Parameters for dispatching a worktree-isolated subagent action.
struct WorktreeDispatch<'a> {
    description: &'a str,
    prompt: &'a str,
    isolation: Option<&'a str>,
    apply_patch: bool,
    model: Option<&'a str>,
    background: Option<bool>,
}

/// Parameters for spawning a subagent via [`SubagentManager`].
struct ManagedSubagentCall<'a> {
    call: &'a ToolCall,
    description: &'a str,
    prompt: &'a str,
    isolation: SubagentIsolation,
    apply_patch: bool,
    model: Option<&'a str>,
    background: Option<bool>,
    capacity: Option<usize>,
}

/// Per-round execution policy passed to [`Agent::recover_tools`].
#[derive(Clone, Copy, Default)]
pub(super) struct ToolRunPolicy<'a> {
    pub plan_mode: bool,
    /// A file change now would start implementation on another model
    /// ([`super::MacroPhaseRouter::implementation_moves`]): it is handed to
    /// that model instead of run, and told so with this refusal
    /// ([`super::IMPLEMENTATION_HANDOFF_REFUSAL`]).
    pub implementation_handoff: Option<&'static str>,
    pub subagents: Option<&'a Arc<SubagentManager>>,
    pub workflow: Option<&'a AutomatedPlanWorkflow>,
}

/// What a write is told while a `/review` runs.
const CODE_REVIEW_WRITE_REFUSAL: &str = "BLOCKED (code review): a /review reads and judges the change and never edits files. Report what should change as a finding in review_report.";

/// Whether `action` changes the workspace's files: an edit or write, a
/// research candidate applied, or a subagent's patch applied here. What
/// starts implementation, as opposed to a memory or research record.
fn changes_files(action: &Action) -> bool {
    action.is_file_mutation()
        || matches!(
            action,
            Action::Research {
                request: builder_core::domain::research::Request::CandidateApply { .. }
            } | Action::Subagent {
                apply_patch: true,
                ..
            }
        )
}

/// What this round refuses before any hook runs, besides the user's
/// `[permissions]` denies ([`Agent::admission`]).
#[derive(Clone, Copy, Default)]
struct Blocks {
    /// `/plan`: every write and execution.
    plan_mode: bool,
    /// The refusal a write meets, if writes are blocked: during a `/review`
    /// or an automated workflow's review.
    write: Option<&'static str>,
    /// The refusal of a file change that goes to the implementer instead
    /// ([`ToolRunPolicy::implementation_handoff`]).
    handoff: Option<&'static str>,
}

impl ToolRunPolicy<'_> {
    /// What this round refuses; `code_review` is whether a `/review` runs.
    fn blocks(&self, code_review: bool) -> Blocks {
        let write = if code_review {
            Some(CODE_REVIEW_WRITE_REFUSAL)
        } else if self
            .workflow
            .is_some_and(AutomatedPlanWorkflow::blocks_writes)
        {
            Some(super::REVIEW_MODE_WRITE_REFUSAL)
        } else {
            None
        };
        Blocks {
            plan_mode: self.plan_mode,
            write,
            handoff: self.implementation_handoff,
        }
    }
}

impl<P: Provider> Agent<P> {
    pub(super) async fn recover_tools(
        &self,
        store: &mut impl Repositories,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
        policy: ToolRunPolicy<'_>,
    ) -> Result<Option<WorkflowHandoffSignal>> {
        // An interrupted side-effect-free call (an inspection or a subagent)
        // changed nothing, so it closes as a retryable failure, never as an
        // uncertain outcome that would pause the session.
        if let Some(assistant) = store
            .messages(&self.session)?
            .into_iter()
            .rfind(|message| message.role == Role::Assistant)
        {
            for call in &assistant.tool_calls {
                store.close_interrupted_side_effect_free_tool(&self.session, &call.id)?;
            }
        }
        let messages = store.messages(&self.session)?;
        let Some(assistant_index) = messages
            .iter()
            .rposition(|message| message.role == Role::Assistant)
        else {
            return Ok(None);
        };
        let assistant = &messages[assistant_index];
        // A durable started claim outranks every saved-message validation error:
        // execution may already have happened, so record and surface uncertainty
        // before malformed or ambiguous legacy data can disguise it.
        for call in &assistant.tool_calls {
            if store.tool_run_state(&self.session, &call.id)? == ToolRunState::Started {
                return self.fail_started_tool_uncertain(store, &call.id);
            }
        }
        if let Some(id) = invalid_tool_call_id(&assistant.tool_calls) {
            bail!(
                "Saved assistant response contains an empty or duplicate tool call ID {id:?}. No unclaimed call was executed. Session remains pending; send a new instruction or /cancel to discard the ambiguous batch."
            );
        }
        if assistant
            .tool_calls
            .iter()
            .any(|call| !structurally_valid_tool_call(call))
        {
            bail!(
                "Saved assistant response contains a malformed tool call. No unclaimed call was executed. Session remains pending; send a new instruction or /cancel to discard the ambiguous batch."
            );
        }
        let reused_ids = store.reused_call_ids(&self.session)?;
        if let Some(call) = assistant
            .tool_calls
            .iter()
            .find(|call| reused_ids.contains(&call.id))
        {
            bail!(
                "Saved assistant response reuses earlier tool call ID {:?}. No result was borrowed and no unclaimed call was executed. Session remains pending; send a new instruction or /cancel to discard the ambiguous batch.",
                call.id
            );
        }
        let completed: std::collections::HashSet<_> = messages[assistant_index + 1..]
            .iter()
            .filter_map(|message| message.tool_call_id.as_deref())
            .collect();
        let unresolved = assistant
            .tool_calls
            .iter()
            .filter(|call| !completed.contains(call.id.as_str()))
            .collect::<Vec<_>>();

        let mut finished = Vec::new();
        // A durable started claim means execution may already have happened.
        // Resolve that uncertainty before applying liveness policy so a new
        // guard can never disguise or replay an interrupted side effect.
        for call in &unresolved {
            match store.tool_run_state(&self.session, &call.id)? {
                ToolRunState::Unclaimed => {}
                ToolRunState::Started => {
                    return self.fail_started_tool_uncertain(store, &call.id);
                }
                ToolRunState::Finished => finished.push(*call),
            }
        }
        if !finished.is_empty() {
            let mut restored_uncertain = false;
            for call in finished {
                restored_uncertain |=
                    store.restore_finished_tool_message(&self.session, &call.id)?;
            }
            if restored_uncertain {
                bail!(
                    "A finished tool result was restored with an uncertain outcome. Its status is saved and no further tool or model request was dispatched. Inspect possible side effects and send a new instruction before continuing."
                );
            }
            // The current projection now contains the durable results. Do not
            // process the stale unresolved list from before the repair.
            return Ok(None);
        }

        if !unresolved.is_empty()
            && assistant.tool_calls.len() > self.profile.pipeline.tool_calls_per_response
        {
            bail!(
                "Saved assistant response contains {} tool calls; the configured limit is {}. The unresolved batch was rejected before execution. Session remains pending; send a new instruction or /cancel to discard the saved calls.",
                assistant.tool_calls.len(),
                self.profile.pipeline.tool_calls_per_response
            );
        }
        let folded = self
            .mask_watermark
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .folded_ids();
        let mut read_deduper = BatchReadDeduper::new(&messages, folded, self.offers_history_read());
        let mut handoff_signal: Option<WorkflowHandoffSignal> = None;
        let mut next = 0;
        while next < unresolved.len() {
            let (mut admitted, outcomes) = self.admit(
                store,
                &unresolved[next..],
                // A `/review` judges the change and never edits it, here or
                // in the checkout it reads, whatever the approval mode.
                policy.blocks(self.review.is_some()),
                emit,
            )?;
            next += admitted.len();
            self.gate_with_hooks(&mut admitted).await;
            let mut results = if admitted
                .first()
                .is_some_and(|entry| self.side_effect_free(&entry.action))
            {
                let mut results = self
                    .execute_side_effect_free(store, &admitted, emit, policy.subagents)
                    .await;
                read_deduper.apply_to_batch(
                    store,
                    &self.session,
                    &outcomes,
                    &admitted,
                    &mut results,
                );
                results
            } else {
                let mut results = Vec::with_capacity(admitted.len());
                for entry in &admitted {
                    let (text, outcome, signal) =
                        self.execute(store, entry, emit, approve, policy).await;
                    if signal.is_some() {
                        handoff_signal = signal;
                    }
                    results.push((text, outcome));
                }
                results
            };
            self.post_hooks(&mut admitted, &results).await;
            for (entry, (result, outcome)) in admitted.into_iter().zip(results.drain(..)) {
                let changed = outcome == ToolOutcome::Changed;
                if changed
                    && let Ok(action) = &entry.action
                    && action.is_file_mutation()
                    && let Some(path) = action.target_path()
                {
                    read_deduper.record_mutation(path);
                } else if changed || matches!(entry.action, Ok(Action::Shell { .. })) {
                    read_deduper.clear_queries();
                }
                self.commit(store, entry, result, outcome, emit)?;
            }
            // Approval callbacks and bounded file tools can complete synchronously.
            // Let the owning adapter observe cancellation before another tool or
            // model request, after these results are safely committed.
            tokio::task::yield_now().await;
        }
        Ok(handoff_signal)
    }

    /// Record an interrupted `Started` tool call as `Uncertain` and halt recovery
    /// so no subsequent action can replay or mask a possible side effect.
    fn fail_started_tool_uncertain<T>(
        &self,
        store: &mut impl ExecutionRepository,
        call_id: &str,
    ) -> Result<T> {
        let result = store.tool_result(&self.session, call_id)?.unwrap_or_else(|| {
            "ERROR: Execution uncertain after interruption. This tool will NOT be rerun automatically. Ask the user to inspect any side effects before issuing further mutations.".into()
        });
        store.complete_tool_with_outcome(
            &self.session,
            call_id,
            &result,
            ToolOutcome::Uncertain,
        )?;
        bail!(
            "An interrupted tool has an uncertain outcome. Its status is saved. Inspect the workspace before /retry."
        )
    }

    /// Run the `PreToolUse` hooks for every admitted call. This is the one
    /// gate for all tools (inspections, edits, shell, MCP, skills, subagents):
    /// a blocked call is answered with the hook's reason instead of running.
    async fn gate_with_hooks(&self, admitted: &mut [Admitted<'_>]) {
        let verdicts = futures_util::future::join_all(admitted.iter().map(|entry| async {
            match (&entry.action, &entry.refusal) {
                (Ok(action), None) if !self.read_only_refuses(action) => self
                    .workspace
                    .gate(action)
                    .await
                    .err()
                    .map(|error| Refusal::failed(format!("ERROR: {error:#}"))),
                _ => None,
            }
        }))
        .await;
        for (entry, verdict) in admitted.iter_mut().zip(verdicts) {
            if verdict.is_some() {
                entry.refusal = verdict;
            }
        }
    }

    /// Whether [`ApprovalMode::ReadOnly`] refuses `action`: anything but a
    /// read, whatever the user would answer. [`Self::execute`] answers it with a
    /// denial, so no hook is run for it.
    fn read_only_refuses(&self, action: &Action) -> bool {
        self.approval == ApprovalMode::ReadOnly && action.risk() != Risk::Read
    }

    /// Run the `PostToolUse` hooks for every admitted call that ran, the other
    /// half of [`Self::gate_with_hooks`] and the one place they run for every
    /// tool. A call answered without running (refused, blocked by a hook, or
    /// declined by the user) is not shown to one. A group holds several calls
    /// only when they are all side-effect-free, so no call waits on another's
    /// hook. Each hook's feedback, on failure as on success, is kept to be
    /// appended to the call's result.
    async fn post_hooks(&self, admitted: &mut [Admitted<'_>], results: &[(String, ToolOutcome)]) {
        let feedback = futures_util::future::join_all(admitted.iter().zip(results).map(
            |(entry, (result, outcome))| async move {
                let (Ok(action), None) = (&entry.action, &entry.refusal) else {
                    return None;
                };
                let succeeded = match outcome {
                    ToolOutcome::Succeeded | ToolOutcome::Changed => true,
                    ToolOutcome::Failed | ToolOutcome::Uncertain => false,
                    ToolOutcome::Denied | ToolOutcome::Unknown => return None,
                };
                let output = result.strip_prefix("ERROR: ").unwrap_or(result);
                self.workspace
                    .post_tool_use(action, succeeded, output)
                    .await
            },
        ))
        .await;
        for (entry, feedback) in admitted.iter_mut().zip(feedback) {
            entry.feedback = feedback;
        }
    }

    /// Answer a call without running it: the reason becomes its result, so
    /// the model can adapt instead of the run ending.
    pub(super) fn refuse_call(
        &self,
        store: &mut dyn ExecutionRepository,
        call: &ToolCall,
        reason: String,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<()> {
        if !store.claim_side_effect_free_tool(&self.session, &call.id)? {
            return Ok(());
        }
        let detail = builder_tools::call_summary(&call.function.name, &call.function.arguments);
        emit(AgentEvent::ToolStarted {
            name: call.function.name.clone(),
            detail: detail.clone(),
        });
        let entry = Admitted {
            call,
            action: Action::from_call(call),
            detail,
            refusal: None,
            asked: None,
            feedback: None,
        };
        self.commit(store, entry, reason, ToolOutcome::Failed, emit)
    }

    /// Whether a decoded call is guaranteed not to change the workspace.
    fn side_effect_free(&self, action: &Result<Action>) -> bool {
        match action {
            Ok(action) if action.is_parallel_safe_read() => true,
            Ok(Action::Subagent {
                isolation,
                apply_patch,
                ..
            }) => {
                self.profile.pipeline.subagents
                    && isolation.as_deref() != Some("worktree")
                    && !*apply_patch
            }
            _ => false,
        }
    }

    /// Whether a side-effect-free call may run beside others. A subagent that
    /// switches the host model changes what every concurrent request talks to,
    /// so it runs alone.
    fn parallel_safe(&self, action: &Result<Action>) -> bool {
        self.side_effect_free(action)
            && !matches!(
                action,
                Ok(Action::Subagent { model, .. })
                    if self.child_model_switch(model.as_deref()).is_some()
            )
    }

    /// Claim the next call, or a run of consecutive side-effect-free calls
    /// that execute together. Admission reads durable state; the first call
    /// keeps the original stop-and-explain semantics, and a later call that
    /// fails a check simply waits to be the first call of the next group.
    ///
    /// Plan mode is decided here and nowhere else: a write or execute call is
    /// admitted already refused, so no `PreToolUse` hook runs for a call that
    /// was never going to run and the model is told what plan mode told it,
    /// whichever way the call arrived (a new response or a resumed batch).
    fn admit<'a>(
        &self,
        store: &mut (impl JournalRepository + ExecutionRepository),
        calls: &[&'a ToolCall],
        blocks: Blocks,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(
        Vec<Admitted<'a>>,
        std::collections::HashMap<String, ToolOutcome>,
    )> {
        let history = store.history_messages(&self.session)?;
        let outcomes = store.tool_outcomes(&self.session)?;
        let guards = tool_guard_state(&history, &outcomes);
        // Whether an earlier call of this batch, admitted in an earlier group,
        // was handed to the implementer: its result is among the batch's
        // results so far, which follow the response that asked for them.
        let mut handing_off = history
            .iter()
            .rev()
            .take_while(|message| message.role == Role::Tool)
            .any(|message| {
                message
                    .content
                    .as_deref()
                    .is_some_and(super::hands_change_off)
            });
        let mut admitted: Vec<Admitted<'a>> = Vec::new();
        for call in calls {
            let action = Action::from_call(call);
            let side_effect_free = self.side_effect_free(&action);
            if let Some(first) = admitted.first() {
                let group_open = self.parallel_safe(&first.action)
                    && self.parallel_safe(&action)
                    && admitted.len() < self.profile.pipeline.parallel_tools;
                if !group_open {
                    break;
                }
            }
            // Enforce tool_guard_violation on EVERY call in the batch, not just
            // the first: a later violating call stops the parallel group so it
            // becomes the first call of the next group and is refused cleanly.
            if let Some(violation) = tool_guard_violation(
                [*call],
                &guards,
                self.profile.pipeline.identical_shell_calls,
            ) {
                if !admitted.is_empty() {
                    break;
                }
                if store.claim_side_effect_free_tool(&self.session, &call.id)? {
                    let detail =
                        builder_tools::call_summary(&call.function.name, &call.function.arguments);
                    emit(AgentEvent::ToolStarted {
                        name: call.function.name.clone(),
                        detail: detail.clone(),
                    });
                    return Ok((
                        vec![Admitted {
                            call,
                            action,
                            detail,
                            refusal: Some(Refusal::failed(refusal(&violation))),
                            asked: None,
                            feedback: None,
                        }],
                        outcomes,
                    ));
                }
            }
            let claimed = if side_effect_free {
                store.claim_side_effect_free_tool(&self.session, &call.id)?
            } else {
                store.claim_tool(&self.session, &call.id)?
            };
            if !claimed {
                if !admitted.is_empty() {
                    break;
                }
                let result = store.tool_result(&self.session, &call.id)?.unwrap_or_else(|| "ERROR: Execution uncertain after interruption. This tool will NOT be rerun automatically. Ask the user to inspect any side effects before issuing further mutations.".into());
                store.complete_tool_with_outcome(
                    &self.session,
                    &call.id,
                    &result,
                    ToolOutcome::Uncertain,
                )?;
                // Stop before the model can issue a replacement mutation.
                bail!(
                    "An interrupted tool has an uncertain outcome. Its status is saved. Inspect the workspace before /retry."
                );
            }
            let detail = builder_tools::call_summary(&call.function.name, &call.function.arguments);
            emit(AgentEvent::ToolStarted {
                name: call.function.name.clone(),
                detail: detail.clone(),
            });
            let (refusal, asked) = match &action {
                Ok(action) => self.admission(action, blocks),
                Err(_) => (None, None),
            };
            // A write or a command after a change handed to the implementer
            // may count on that change: it is the implementer's too.
            let refusal = match (refusal, &action) {
                (Some(refusal), _) => {
                    handing_off |= super::hands_change_off(&refusal.message);
                    Some(refusal)
                }
                (None, Ok(action))
                    if handing_off && matches!(action.risk(), Risk::Write | Risk::Execute) =>
                {
                    Some(Refusal::failed(
                        super::IMPLEMENTATION_HANDOFF_FOLLOWUP.to_owned(),
                    ))
                }
                (None, _) => None,
            };
            admitted.push(Admitted {
                call,
                action,
                detail,
                refusal,
                asked,
                feedback: None,
            });
        }
        Ok((admitted, outcomes))
    }

    /// The refusals decided before any hook runs, so a call that was never going
    /// to run is not shown to one. They are the static steps of the decision
    /// every tool call goes through, in this order:
    ///
    /// 1. a `[permissions]` deny refuses it, in every approval mode, for every
    ///    caller, and nothing after this can undo that;
    /// 2. plan mode refuses a write or an execution, and so does
    ///    [`ApprovalMode::ReadOnly`] ([`Self::read_only_refuses`], answered by
    ///    [`Self::execute`]);
    /// 3. the `PreToolUse` hooks ([`Self::gate_with_hooks`]) may refuse it. A hook
    ///    only restricts: its `Allow` means it has no objection, not that the
    ///    call is approved, so it cannot lift a deny;
    /// 4. a `[permissions]` ask puts the call to the user even under
    ///    [`ApprovalMode::Trust`], and refuses it where nobody can be asked;
    /// 5. session grants and `[permissions]` allow entries approve it;
    /// 6. the approval mode decides what is left;
    /// 7. a call that ran has its `PostToolUse` hooks run ([`Self::post_hooks`]).
    ///
    /// Steps 1 and 2 are decided here, at admission, for the reason above, apart
    /// from read-only, which the hooks skip. Steps 4 to 6 are in
    /// [`Self::execute`] and the callback it is given.
    ///
    /// The rules are judged once, here. Returns why the call is refused, if it
    /// is, and why a `[permissions]` ask applies to it, if one does (step 4), which
    /// [`Self::execute`] and the approve callback are told and do not re-derive.
    /// The workspace judges a shell command again where it runs, which is the
    /// check no caller can skip; this one lets the call be refused or asked
    /// about before that.
    fn admission(&self, action: &Action, blocks: Blocks) -> (Option<Refusal>, Option<String>) {
        let verdict = self.workspace.permissions().verdict(action);
        if let Verdict::Deny(reason) = verdict {
            return (
                Some(Refusal::denied(format!(
                    "DENIED: {reason}. The user's configuration refuses this in every approval mode. Do not retry it or work around it; choose a different action or ask the user."
                ))),
                None,
            );
        }
        let refusal = if blocks.plan_mode && matches!(action.risk(), Risk::Write | Risk::Execute) {
            Some(Refusal::failed(super::PLAN_MODE_REFUSAL.to_owned()))
        } else if let Some(refusal) = blocks.write
            && (action.risk() == Risk::Write
                || matches!(
                    action,
                    Action::Subagent {
                        apply_patch: true,
                        ..
                    }
                ))
        {
            Some(Refusal::failed(refusal.to_owned()))
        } else if let Some(refusal) = blocks.handoff
            && self.approval != ApprovalMode::ReadOnly
            && changes_files(action)
        {
            // Read-only refuses the change wherever it runs, so it is refused
            // as that below, without a move to the implementer for nothing.
            Some(Refusal::failed(refusal.to_owned()))
        } else {
            None
        };
        let asked = match verdict {
            Verdict::Ask(reason) => Some(reason),
            _ => None,
        };
        (refusal, asked)
    }

    /// Run an action that was allowed, giving the workspace the user's yes when
    /// an ask was put to them, so the check where it runs agrees.
    /// The file mutations the action made go into `mutations`, whether or not
    /// it succeeded.
    async fn run_allowed(
        &self,
        action: &Action,
        approval: Option<UserApproval>,
        mutations: &mut Vec<FileMutationRecord>,
    ) -> Result<String> {
        let recorded = self.workspace.execute_recorded(action, approval).await;
        mutations.extend(recorded.mutations);
        recorded.result
    }

    fn read_skill(&self, name: &str, file: Option<&str>) -> Result<String> {
        match &self.extensions {
            Some(extensions) => extensions.read_skill(name, file),
            None => Err(anyhow::anyhow!("No skills are configured")),
        }
    }

    /// Run claimed side-effect-free calls together. Inspections use blocking
    /// threads; subagents share the model through a bounded number of slots.
    /// Spawn a subagent through `SubagentManager` (either immediately in the
    /// background, or in the foreground with Ctrl+B detach support). Returns
    /// `Ok(None)` when the provider does not support background cloning (e.g.
    /// unit-test doubles), allowing the caller to fall back to in-turn execution.
    async fn dispatch_managed_subagent(
        &self,
        store: &impl Repositories,
        manager: &Arc<SubagentManager>,
        req: ManagedSubagentCall<'_>,
    ) -> Result<Option<(String, ToolOutcome)>> {
        let ManagedSubagentCall {
            call,
            description,
            prompt,
            isolation,
            apply_patch,
            model,
            background,
            capacity,
        } = req;
        let mode = if background.unwrap_or_else(|| manager.background_by_default()) {
            SubagentMode::Background
        } else {
            SubagentMode::Foreground
        };
        let requested_model = match model.map(str::trim) {
            Some(m) if !m.is_empty() => m.to_owned(),
            _ => self.profile.model.clone(),
        };
        let endpoint_key = self.profile.endpoint_key();
        let gate = self.provider.gate_status().await;
        let gate_active = gate.is_some() || manager.is_endpoint_gate_managed(&endpoint_key);
        let gate_loaded = gate.as_ref().and_then(|g| g.active_model.as_deref());
        // Foreground subagents that explicitly request a different model on a
        // llama-gate endpoint with no other active subagents fall back to the
        // in-turn `with_child_model` path, which swaps and swaps back cleanly.
        if mode == SubagentMode::Foreground
            && gate_active
            && requested_model != self.profile.model
            && manager.active_on_endpoint(&endpoint_key) == 0
        {
            return Ok(None);
        }
        let resolved = manager.resolve_subagent_model(
            &endpoint_key,
            &requested_model,
            gate.is_some(),
            gate_loaded,
        );
        let child_profile = if resolved.model != self.profile.model {
            self.profile.effective_for_model(&resolved.model)
        } else {
            self.profile.clone()
        };
        let Some(provider) = self.provider.background_provider(&child_profile)? else {
            return Ok(None);
        };
        let child_store = store.reopen()?;
        let (session_id, fg_rx, mut detach_rx) = manager.spawn_subagent(
            child_store,
            SpawnSubagentRequest {
                parent_session: self.session.clone(),
                call_id: call.id.clone(),
                description: description.to_owned(),
                prompt: prompt.to_owned(),
                isolation,
                apply_patch,
                mode,
                profile: self.profile.clone(),
                requested_model: Some(resolved.model.clone()),
                workspace: self.workspace.clone(),
                provider,
                parallel_capacity: capacity,
                gate_active,
            },
        )?;
        let short_id = crate::short_id(&session_id);
        let pin_note = resolved
            .pinned_from
            .as_deref()
            .map(|orig| {
                format!(
                    " (running on loaded model {} instead of {orig} to avoid reloading llama-gate)",
                    resolved.model
                )
            })
            .unwrap_or_default();
        if mode == SubagentMode::Background {
            return Ok(Some((
                format!(
                    "Subagent started in background · {} · session {short_id}{pin_note}. Its report will be delivered automatically when it finishes. You can continue working.",
                    description.trim()
                ),
                ToolOutcome::Succeeded,
            )));
        }
        let Some(fg_rx) = fg_rx else {
            return Ok(Some((
                format!(
                    "Subagent started in background · {} · session {short_id}{pin_note}.",
                    description.trim()
                ),
                ToolOutcome::Succeeded,
            )));
        };
        let detached = async {
            if *detach_rx.borrow() {
                return;
            }
            while detach_rx.changed().await.is_ok() {
                if *detach_rx.borrow() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            res = fg_rx => match res {
                Ok(done) => Ok(Some((done.output, done.outcome))),
                Err(_) if *detach_rx.borrow() => Ok(Some((
                    format!(
                        "Subagent moved to background · {} · session {short_id}. Its report will be delivered automatically when it finishes.",
                        description.trim()
                    ),
                    ToolOutcome::Succeeded,
                ))),
                Err(_) => Ok(Some((
                    format!(
                        "ERROR: Subagent worker terminated unexpectedly without a report · {} · session {short_id}.",
                        description.trim()
                    ),
                    ToolOutcome::Failed,
                ))),
            },
            _ = detached => Ok(Some((
                format!(
                    "Subagent moved to background · {} · session {short_id}. Its report will be delivered automatically when it finishes.",
                    description.trim()
                ),
                ToolOutcome::Succeeded,
            ))),
        }
    }

    async fn execute_side_effect_free(
        &self,
        store: &impl Repositories,
        admitted: &[Admitted<'_>],
        emit: &mut dyn FnMut(AgentEvent),
        subagents: Option<&Arc<SubagentManager>>,
    ) -> Vec<(String, ToolOutcome)> {
        let emit = std::cell::RefCell::new(emit);
        let capacity = if admitted
            .iter()
            .any(|entry| matches!(&entry.action, Ok(Action::Subagent { .. })))
        {
            self.provider.parallel_capacity().await
        } else {
            None
        };
        let slots = tokio::sync::Semaphore::new(subagent_slots(&self.profile, capacity));
        let runs = admitted.iter().map(|entry| async {
            if let Some(refusal) = &entry.refusal {
                return (refusal.message.clone(), refusal.outcome);
            }
            if let Ok(Action::Subagent {
                description,
                prompt,
                model,
                background,
                ..
            }) = &entry.action
                && let Some(manager) = subagents
            {
                match self
                    .dispatch_managed_subagent(
                        store,
                        manager,
                        ManagedSubagentCall {
                            call: entry.call,
                            description,
                            prompt,
                            isolation: SubagentIsolation::ReadOnly,
                            apply_patch: false,
                            model: model.as_deref(),
                            background: *background,
                            capacity,
                        },
                    )
                    .await
                {
                    Ok(Some(res)) => return res,
                    Ok(None) => {}
                    Err(error) => return (format!("ERROR: {error:#}"), ToolOutcome::Failed),
                }
            }
            let result = match &entry.action {
                Ok(Action::Subagent {
                    description,
                    prompt,
                    model,
                    ..
                }) => match slots.acquire().await {
                    Ok(_slot) => {
                        self.delegate(
                            store,
                            entry.call,
                            description,
                            prompt,
                            model.as_deref(),
                            &emit,
                        )
                        .await
                    }
                    Err(error) => Err(error.into()),
                },
                Ok(Action::ReadSkill { name, file }) => self.read_skill(name, file.as_deref()),
                Ok(Action::ShellLogs { id, tail_lines }) => {
                    self.workspace.bg_shells().logs(id, *tail_lines)
                }
                Ok(Action::CodeSearch { query, limit }) => match store.reopen() {
                    Ok(mut reopened) => {
                        crate::code_index::search(
                            &mut reopened,
                            &self.session,
                            &self.workspace,
                            self.memory.as_ref().map(|memory| memory.embeddings()),
                            &self.profile.pipeline,
                            query,
                            *limit,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                },
                Ok(action @ (Action::MemorySearch { .. } | Action::MemoryGet { .. })) => {
                    match (&self.memory, store.reopen()) {
                        (Some(memory), Ok(mut reopened)) => {
                            memory
                                .execute_with_settings(
                                    &mut reopened,
                                    &self.session,
                                    &self.workspace,
                                    action,
                                    Some(&self.profile.pipeline),
                                )
                                .await
                        }
                        (None, _) => Err(anyhow::anyhow!("Memory is disabled")),
                        (_, Err(error)) => Err(error),
                    }
                }
                Ok(Action::Research { request }) => {
                    if self.memory.is_none()
                        && matches!(
                            request,
                            builder_core::domain::research::Request::Recall { .. }
                        )
                    {
                        Err(anyhow::anyhow!(
                            "Memory is disabled; procedural learning/recall is unavailable"
                        ))
                    } else {
                        crate::research::execute_with_settings(
                            &self.provider,
                            store,
                            &self.session,
                            &self.workspace,
                            request,
                            self.effective_context().await,
                            &self.profile.pipeline,
                        )
                        .await
                    }
                }
                Ok(action) => {
                    let workspace = self.workspace.clone();
                    let cloned = action.clone();
                    tokio::task::spawn_blocking(move || workspace.inspect(&cloned))
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|result| result)
                }
                Err(error) => Err(anyhow::anyhow!("Invalid tool request: {error}")),
            };
            match result {
                Ok(text) => (text, ToolOutcome::Succeeded),
                Err(error) => (format!("ERROR: {error:#}"), ToolOutcome::Failed),
            }
        });
        futures_util::future::join_all(runs).await
    }

    /// Execute one claimed call that may change the workspace or needs the
    /// session store, after the approval policy allows it.
    async fn execute(
        &self,
        store: &mut impl Repositories,
        entry: &Admitted<'_>,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
        policy: ToolRunPolicy<'_>,
    ) -> (String, ToolOutcome, Option<WorkflowHandoffSignal>) {
        if let Some(refusal) = &entry.refusal {
            return (refusal.message.clone(), refusal.outcome, None);
        }
        let action = match &entry.action {
            Ok(action) => action,
            Err(error) => {
                return (
                    format!("ERROR: Invalid tool request: {error}"),
                    ToolOutcome::Failed,
                    None,
                );
            }
        };
        let approval = Approval {
            action,
            ask_reason: entry.asked.as_deref(),
        };
        let allowed = match (action.risk(), self.approval) {
            (Risk::Read, _) => true,
            (_, ApprovalMode::ReadOnly) => false,
            (_, ApprovalMode::Ask) => approve(&approval),
            // Only a configured ask is put to `approve` under trust, so a
            // caller with nobody to ask answers no.
            (_, ApprovalMode::Trust) => entry.asked.is_none() || approve(&approval),
        };
        if !allowed {
            let why = entry
                .asked
                .as_deref()
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            return (
                format!("DENIED: The user did not authorize this tool{why}. Do not repeat it."),
                ToolOutcome::Denied,
                None,
            );
        }
        // A configured ask that was answered yes is what the workspace checks
        // for where the call runs. A read is never put to the user.
        let user_approval = entry
            .asked
            .as_ref()
            .filter(|_| action.risk() != Risk::Read)
            .and_then(|_| UserApproval::from_answer(allowed));
        let mutation_path = action.target_path().filter(|_| action.is_file_mutation());
        let before = mutation_path.and_then(|path| self.workspace.source_hash(path).ok());
        let mut mutations = Vec::new();
        if mutation_path.is_some()
            && let Ok(referenced) = store.backups_to_keep(&self.session)
        {
            self.workspace.set_protected_backups(referenced);
        }
        let mut worktree_outcome = ToolOutcome::Succeeded;
        let mut handoff_signal: Option<WorkflowHandoffSignal> = None;
        let execution = match action {
            Action::Research { request } => self.execute_research(store, request).await,
            Action::CodeSearch { query, limit } => {
                crate::code_index::search(
                    store,
                    &self.session,
                    &self.workspace,
                    self.memory.as_ref().map(|memory| memory.embeddings()),
                    &self.profile.pipeline,
                    query,
                    *limit,
                )
                .await
            }
            Action::ReviewReport {
                summary,
                items,
                findings,
            } => {
                self.execute_review_report(
                    store,
                    crate::review::report::Report {
                        summary,
                        items,
                        findings,
                    },
                )
                .await
            }
            Action::TodoWrite { .. } if !self.profile.pipeline.todos => Err(anyhow::anyhow!(
                "The todo list is disabled by pipeline configuration"
            )),
            Action::Subagent {
                description,
                prompt,
                isolation,
                apply_patch,
                model,
                background,
            } => {
                match self
                    .execute_worktree_subagent(
                        store,
                        entry.call,
                        policy.subagents,
                        WorktreeDispatch {
                            description,
                            prompt,
                            isolation: isolation.as_deref(),
                            apply_patch: *apply_patch,
                            model: model.as_deref(),
                            background: *background,
                        },
                        emit,
                    )
                    .await
                {
                    Ok((report, outcome)) => {
                        worktree_outcome = outcome;
                        Ok(report)
                    }
                    Err(error) => Err(error),
                }
            }
            action if crate::memory::is_memory(action) => match &self.memory {
                Some(memory) => {
                    memory
                        .execute_with_settings(
                            store,
                            &self.session,
                            &self.workspace,
                            action,
                            Some(&self.profile.pipeline),
                        )
                        .await
                }
                None => Err(anyhow::anyhow!("Memory is disabled")),
            },
            Action::Shell {
                command,
                timeout_secs,
            } => {
                let shell = Action::Shell {
                    command: command.clone(),
                    timeout_secs: self.profile.pipeline.command_timeout(*timeout_secs),
                };
                self.run_allowed(&shell, user_approval, &mut mutations)
                    .await
            }
            Action::ReadSkill { name, file } => self.read_skill(name, file.as_deref()),
            Action::PhaseHandoff { outcome, summary } => match policy.workflow {
                Some(workflow) => match workflow.validate_handoff(*outcome, summary) {
                    Ok(()) => {
                        handoff_signal = Some(WorkflowHandoffSignal {
                            outcome: *outcome,
                            summary: summary.clone(),
                        });
                        Ok(format!(
                            "Recorded phase_handoff ({}). Processing stage transition…",
                            outcome.as_str()
                        ))
                    }
                    Err(reason) => Err(anyhow::anyhow!("{reason}")),
                },
                None => Err(anyhow::anyhow!(
                    "phase_handoff is only available during an automated /plan execute --auto run."
                )),
            },
            Action::McpTool { name, arguments } => match &self.extensions {
                Some(extensions) => extensions.dispatch_mcp_tool(name, arguments.clone()).await,
                None => Err(anyhow::anyhow!("No MCP servers are configured")),
            },
            action => {
                self.run_allowed(action, user_approval, &mut mutations)
                    .await
            }
        };
        // Record undo checkpoints before reporting, on success and failure
        // alike: a tool that errors after writing still changed the file.
        let mut warnings = Vec::new();
        if mutation_path.is_some() {
            warnings.extend(self.record_checkpoints(store, mutations.iter().map(FileEdit::from)));
        }
        match execution {
            Ok(result) => {
                let mut outcome = worktree_outcome;
                if matches!(
                    action,
                    Action::Research {
                        request: builder_core::domain::research::Request::CandidateApply { .. }
                    }
                ) {
                    // Candidate application validates nonempty, changing patches.
                    outcome = ToolOutcome::Changed;
                }
                if let Some(path) = mutation_path {
                    let after = self.workspace.source_hash(path).ok();
                    if after.is_some() && after != before {
                        outcome = ToolOutcome::Changed;
                    }
                }
                (with_warnings(result, &warnings), outcome, handoff_signal)
            }
            Err(error) => {
                let outcome = match error.downcast_ref::<builder_tools::ShellFailure>() {
                    Some(failure)
                        if failure.kind != builder_tools::ShellFailureKind::NonZeroExit =>
                    {
                        ToolOutcome::Uncertain
                    }
                    _ => ToolOutcome::Failed,
                };
                (
                    with_warnings(format!("ERROR: {error:#}"), &warnings),
                    outcome,
                    None,
                )
            }
        }
    }

    /// Record usage tallied during a metered helper operation, preserving any
    /// primary error from the operation itself.
    fn finish_metered<T>(
        &self,
        store: &mut impl builder_core::domain::usage::UsageRepository,
        metered: usage::Metered<'_, P>,
        result: Result<T>,
    ) -> Result<T> {
        match usage::record_usage(store, &self.session, &self.profile, metered.into_tally()) {
            Ok(()) => result,
            Err(error) => result.and(Err(error)),
        }
    }

    async fn execute_research(
        &self,
        store: &mut impl Repositories,
        request: &builder_core::domain::research::Request,
    ) -> Result<String> {
        if self.memory.is_none()
            && matches!(
                request,
                builder_core::domain::research::Request::Learn { .. }
                    | builder_core::domain::research::Request::Recall { .. }
            )
        {
            bail!("Memory is disabled; procedural learning/recall is unavailable");
        }
        let metered = usage::Metered::new(&self.provider);
        let result = crate::research::execute_with_settings(
            &metered,
            store,
            &self.session,
            &self.workspace,
            request,
            self.effective_context().await,
            &self.profile.pipeline,
        )
        .await;
        // Recorded even when the analysis was then rejected.
        self.finish_metered(store, metered, result)
    }

    async fn execute_review_report(
        &self,
        store: &mut impl Repositories,
        report: crate::review::report::Report<'_>,
    ) -> Result<String> {
        let Some(brief) = &self.review else {
            bail!("review_report is only available while /review runs");
        };
        let metered = usage::Metered::new(&self.provider);
        let result = async {
            let history = store.history_messages(&self.session)?;
            let outcomes = store.tool_outcomes(&self.session)?;
            let accepted = crate::review::report::submit_detailed(
                &metered,
                crate::review::report::Room {
                    context_tokens: self.effective_context().await,
                    settings: &self.profile.pipeline,
                },
                brief,
                &history,
                &outcomes,
                report,
            )
            .await?;
            let rendered = accepted.rendered.clone();
            *self
                .review_report
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(accepted);
            Ok(rendered)
        }
        .await;
        self.finish_metered(store, metered, result)
    }

    async fn execute_worktree_subagent(
        &self,
        store: &mut impl Repositories,
        call: &ToolCall,
        subagents: Option<&Arc<SubagentManager>>,
        req: WorktreeDispatch<'_>,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(String, ToolOutcome)> {
        if !self.profile.pipeline.subagents {
            bail!("Subagents are disabled by pipeline configuration");
        }
        if req.isolation != Some("worktree") {
            bail!("apply_patch is only supported when isolation is \"worktree\"");
        }
        if req.apply_patch
            && let Ok(referenced) = store.backups_to_keep(&self.session)
        {
            self.workspace.set_protected_backups(referenced);
        }
        if let Some(manager) = subagents {
            let capacity = self.provider.parallel_capacity().await;
            if let Some(managed) = self
                .dispatch_managed_subagent(
                    store,
                    manager,
                    ManagedSubagentCall {
                        call,
                        description: req.description,
                        prompt: req.prompt,
                        isolation: SubagentIsolation::Worktree,
                        apply_patch: req.apply_patch,
                        model: req.model,
                        background: req.background,
                        capacity,
                    },
                )
                .await?
            {
                return Ok(managed);
            }
        }
        let emit_cell = std::cell::RefCell::new(emit);
        let outcome = self
            .delegate_worktree(
                store,
                call,
                WorktreeSubagentRequest {
                    description: req.description,
                    prompt: req.prompt,
                    apply_patch: req.apply_patch,
                    model: req.model,
                },
                &emit_cell,
            )
            .await?;
        Ok((outcome.report, outcome.outcome))
    }

    /// Record `edits` as undo checkpoints of the latest user turn and protect
    /// their backups from pruning. Returns a warning naming every edit that
    /// `/undo` will not cover, so a failure to record is never silent.
    fn record_checkpoints<'a>(
        &self,
        store: &mut (impl JournalRepository + FileCheckpointRepository),
        edits: impl Iterator<Item = FileEdit<'a>>,
    ) -> Option<String> {
        let edits: Vec<_> = edits.collect();
        if edits.is_empty() {
            return None;
        }
        let turn_id = match store.latest_user_seq(&self.session) {
            Ok(turn_id) if turn_id > 0 => turn_id,
            // Tools only run in answer to a user message, so this is not
            // expected; if it ever happens the edits are uncovered, not hidden.
            Ok(_) => return Some(uncovered_all(&edits, "the session has no user turn")),
            Err(error) => return Some(uncovered_all(&edits, &format!("{error:#}"))),
        };
        let mut failures = Vec::new();
        for edit in &edits {
            if let Err(error) = store.record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &self.session,
                turn_id,
                path: edit.path,
                existed: edit.existed,
                backup_path: edit.backup_path,
                before_sha256: edit.before_sha256,
                after_sha256: edit.after_sha256,
            }) {
                failures.push((edit.path, format!("{error:#}")));
            }
        }
        if let Ok(referenced) = store.backups_to_keep(&self.session) {
            self.workspace.set_protected_backups(referenced.clone());
            let _ = self.workspace.prune_backups(&referenced);
        }
        (!failures.is_empty()).then(|| {
            failures
                .iter()
                .map(|(path, reason)| uncovered(path, reason))
                .collect::<Vec<_>>()
                .join("\n")
        })
    }

    /// Durably record one result, in call order, then report it.
    fn commit(
        &self,
        store: &mut dyn ExecutionRepository,
        entry: Admitted<'_>,
        result: String,
        outcome: ToolOutcome,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<()> {
        let Admitted {
            call,
            action,
            detail,
            feedback,
            ..
        } = entry;
        let is_research = matches!(&action, Ok(Action::Research { .. }));
        // A research record is JSON that is read back, so its hook feedback
        // goes inside it; any other result carries the feedback after it.
        let result = match (
            is_research
                .then(|| serde_json::from_str::<serde_json::Value>(&result).ok())
                .flatten(),
            feedback,
        ) {
            (Some(mut value), feedback) if value["builder_research"] == 1 => {
                value["record_id"] = serde_json::json!(format!("{}:{}", self.session, call.id));
                if let Some(feedback) = feedback {
                    value["hook_feedback"] = serde_json::json!(feedback);
                }
                serde_json::to_string(&value)?
            }
            (_, Some(feedback)) => Workspace::with_post_feedback(result, &feedback),
            (_, None) => result,
        };
        store.complete_tool_with_outcome(&self.session, &call.id, &result, outcome)?;
        emit(AgentEvent::ToolFinished {
            name: call.function.name.clone(),
            detail,
            note: builder_tools::result_note(&call.function.name, &result),
            failed: matches!(
                outcome,
                ToolOutcome::Failed | ToolOutcome::Denied | ToolOutcome::Uncertain
            ) || (is_research
                && serde_json::from_str::<serde_json::Value>(&result).is_ok_and(|value| {
                    value["passed"] == false || value["verdict"] == "needs_work"
                })),
        });
        if outcome == ToolOutcome::Succeeded
            && let Ok(Action::TodoWrite { todos }) = action
        {
            emit(AgentEvent::TodosUpdated(todos));
        }
        Ok(())
    }
}

/// One file edit to record as an undo checkpoint.
struct FileEdit<'a> {
    path: &'a str,
    existed: bool,
    backup_path: Option<&'a str>,
    before_sha256: Option<&'a str>,
    after_sha256: Option<&'a str>,
}

impl<'a> From<&'a builder_tools::FileMutationRecord> for FileEdit<'a> {
    fn from(record: &'a builder_tools::FileMutationRecord) -> Self {
        Self {
            path: &record.relative_path,
            existed: record.existed,
            backup_path: record.backup_path.as_deref(),
            before_sha256: record.before_sha256.as_deref(),
            after_sha256: Some(&record.after_sha256),
        }
    }
}

fn uncovered(path: &str, reason: &str) -> String {
    format!(
        "WARNING: /undo will not restore {path}: its checkpoint could not be recorded ({reason})."
    )
}

fn uncovered_all(edits: &[FileEdit<'_>], reason: &str) -> String {
    edits
        .iter()
        .map(|edit| uncovered(edit.path, reason))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A tool result followed by any warnings about its side effects.
fn with_warnings(result: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        result
    } else {
        format!("{result}\n\n{}", warnings.join("\n"))
    }
}

/// A tool call put to the approve callback.
///
/// It dereferences to the [`Action`]. `ask_reason` carries the decision the
/// agent already made when it admitted the call: a `[permissions]` ask applies
/// (the reason names the rule, or what could not be seen through), so the user
/// is asked whatever grants or the approval mode say. The callback reads it
/// instead of judging the rules again, and shows the reason.
pub struct Approval<'a> {
    pub action: &'a Action,
    pub ask_reason: Option<&'a str>,
}

impl std::ops::Deref for Approval<'_> {
    type Target = Action;

    fn deref(&self) -> &Action {
        self.action
    }
}

/// Why a claimed call was refused before execution and what durable outcome it
/// commits (`ToolOutcome::Denied` for `[permissions]` deny rules vs
/// `ToolOutcome::Failed` for guard/hook/mode refusals).
struct Refusal {
    message: String,
    outcome: ToolOutcome,
}

impl Refusal {
    fn failed(message: String) -> Self {
        Self {
            message,
            outcome: ToolOutcome::Failed,
        }
    }

    fn denied(message: String) -> Self {
        Self {
            message,
            outcome: ToolOutcome::Denied,
        }
    }
}

/// A claimed call awaiting execution.
struct Admitted<'a> {
    call: &'a ToolCall,
    action: Result<Action>,
    detail: String,
    /// Why the guards answer this call instead of running it.
    refusal: Option<Refusal>,
    /// Why a `[permissions]` ask applies: the user answers before it runs.
    asked: Option<String>,
    /// What the `PostToolUse` hooks said about the result, for the model.
    feedback: Option<String>,
}

/// The result recorded for a call the guards will not run. The run goes on:
/// the model reads this and chooses something else.
fn refusal(violation: &ToolGuardViolation<'_>) -> String {
    match violation {
        ToolGuardViolation::Blocked {
            call,
            outcome: ToolOutcome::Denied,
        } => format!(
            "NOT RUN: the user denied this exact {} request earlier, and it stays denied until their next message. Choose a different action or ask the user.",
            call.function.name
        ),
        ToolGuardViolation::Blocked { call, outcome } => format!(
            "NOT RUN: an identical {} request already ran and its outcome is {} (it timed out or was interrupted after starting). Check what it changed before relying on it. The identical request stays blocked until the user's next message; a different or corrected request runs normally.",
            call.function.name,
            blocked_outcome_name(*outcome)
        ),
        ToolGuardViolation::Repeated { call, prior_count } => format!(
            "NOT RUN: this identical {} request already ran {prior_count} times since the latest user message or file change, so its result would not change. Use the recorded result, change something first, or answer the user.",
            call.function.name
        ),
    }
}

/// Lazy, zero-extra-history-load deduplicator scoped to a single `recover_tools`
/// pass. Reuses the `messages` already loaded at entry and the `outcomes`
/// already loaded by `admit`, indexing the active turn at most once and
/// querying `tool_result_seqs` only if a duplicate is actually hit.
struct BatchReadDeduper<'a> {
    messages: &'a [Message],
    /// Results the model saw shortened in the request it is answering.
    folded: std::collections::HashSet<String>,
    index: Option<super::read_dedup::TurnReadIndex>,
    pending_mutations: Vec<String>,
    pending_clear_queries: bool,
    tool_seqs: Option<std::collections::HashMap<String, i64>>,
    offers_history_read: bool,
}

impl<'a> BatchReadDeduper<'a> {
    fn new(
        messages: &'a [Message],
        folded: std::collections::HashSet<String>,
        offers_history_read: bool,
    ) -> Self {
        Self {
            messages,
            folded,
            index: None,
            pending_mutations: Vec::new(),
            pending_clear_queries: false,
            tool_seqs: None,
            offers_history_read,
        }
    }

    fn record_mutation(&mut self, path: &str) {
        if let Some(index) = self.index.as_mut() {
            index.record_mutation(path);
        } else {
            self.pending_mutations.push(path.to_owned());
            self.pending_clear_queries = true;
        }
    }

    fn clear_queries(&mut self) {
        if let Some(index) = self.index.as_mut() {
            index.clear_queries();
        } else {
            self.pending_clear_queries = true;
        }
    }

    fn apply_to_batch(
        &mut self,
        store: &impl Repositories,
        session: &str,
        outcomes: &std::collections::HashMap<String, ToolOutcome>,
        admitted: &[Admitted<'_>],
        results: &mut [(String, ToolOutcome)],
    ) {
        let has_dedupable = admitted
            .iter()
            .zip(results.iter())
            .any(|(entry, (_, outcome))| {
                entry.refusal.is_none()
                    && *outcome == ToolOutcome::Succeeded
                    && (matches!(&entry.action, Ok(Action::ReadFile { .. }))
                        || super::read_dedup::is_dedupable_query_tool(&entry.call.function.name))
            });
        if !has_dedupable {
            return;
        }
        let index = self.index.get_or_insert_with(|| {
            let mut idx = super::read_dedup::TurnReadIndex::from_messages(
                self.messages,
                outcomes,
                &self.folded,
            );
            for path in self.pending_mutations.drain(..) {
                idx.record_mutation(&path);
            }
            if self.pending_clear_queries {
                idx.clear_queries();
                self.pending_clear_queries = false;
            }
            idx
        });

        for (entry, (result, outcome)) in admitted.iter().zip(results.iter_mut()) {
            if entry.refusal.is_some() || *outcome != ToolOutcome::Succeeded {
                continue;
            }
            if let Ok(Action::ReadFile { path, .. }) = &entry.action {
                if result.len() >= super::read_dedup::READ_DEDUP_MIN_BYTES
                    && let Some(hit) = index.find_duplicate(path, result)
                {
                    let earlier_seq = if self.offers_history_read {
                        let seqs = self.tool_seqs.get_or_insert_with(|| {
                            store.tool_result_seqs(session).unwrap_or_default()
                        });
                        seqs.get(&hit.earlier_call_id).copied()
                    } else {
                        None
                    };
                    let pointer = hit.format_pointer(earlier_seq);
                    if pointer.len() < result.len() {
                        *result = pointer;
                        continue;
                    }
                }
                index.record_read(&entry.call.id, path, result);
                continue;
            }
            if super::read_dedup::is_dedupable_query_tool(&entry.call.function.name) {
                if result.len() >= super::read_dedup::QUERY_DEDUP_MIN_BYTES
                    && let Some(hit) = index.find_duplicate_query(
                        &entry.call.function.name,
                        &entry.call.function.arguments,
                        result,
                    )
                {
                    let earlier_seq = if self.offers_history_read {
                        let seqs = self.tool_seqs.get_or_insert_with(|| {
                            store.tool_result_seqs(session).unwrap_or_default()
                        });
                        seqs.get(&hit.earlier_call_id).copied()
                    } else {
                        None
                    };
                    let pointer = hit.format_pointer(earlier_seq);
                    if pointer.len() < result.len() {
                        *result = pointer;
                        continue;
                    }
                }
                index.record_query(
                    &entry.call.id,
                    &entry.call.function.name,
                    &entry.call.function.arguments,
                    result,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{ApprovalMode, SYSTEM};
    use builder_config::Profile;
    use builder_core::domain::{
        protocol::{Function, Message},
        session::SessionRepository,
    };
    use builder_provider::Event;
    use builder_store::Store;
    use serde_json::{Value, json};

    struct NoModel;

    impl Provider for NoModel {
        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            unreachable!("admission never generates")
        }
    }

    fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: arguments.to_string(),
            },
        }
    }

    #[test]
    fn a_skill_read_runs_in_a_parallel_group_and_closes_as_retryable_when_interrupted() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("skill", "t", home.path(), SYSTEM).unwrap();
        let agent = Agent::new(
            NoModel,
            Profile::default(),
            builder_tools::Workspace::unenforced(home.path()).unwrap(),
            session.clone(),
            ApprovalMode::Trust,
            None,
        );
        let calls = [
            call("a", "read_file", json!({"path": "x"})),
            call("b", "read_skill", json!({"name": "deploy"})),
            call("c", "search", json!({"query": "q"})),
        ];
        let refs: Vec<&ToolCall> = calls.iter().collect();
        let (admitted, _) = agent
            .admit(&mut store, &refs, Blocks::default(), &mut |_| {})
            .unwrap();
        assert_eq!(admitted.len(), 3, "one group, not three rounds");
        // Interrupted before it finished, it changed nothing, so it closes as a
        // retryable failure and never as an uncertain outcome.
        assert!(
            store
                .close_interrupted_side_effect_free_tool(&session, "b")
                .unwrap()
        );
    }
}
