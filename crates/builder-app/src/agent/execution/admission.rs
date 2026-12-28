//! Tool call admission, parallel-group formation, static permission/mode
//! checks, and `PreToolUse` / `PostToolUse` hook execution.

use super::{Admitted, Blocks, Refusal, changes_files, refusal};
use crate::agent::{
    Agent, AgentEvent, ApprovalMode,
    guard::{tool_guard_state, tool_guard_violation},
};
use anyhow::{Result, bail};
use builder_core::domain::{
    execution::{ExecutionRepository, ToolOutcome},
    protocol::{Role, ToolCall},
    session::JournalRepository,
};
use builder_provider::Provider;
use builder_tools::{Action, Risk, security::permission_rules::Verdict};
use std::collections::HashMap;

impl<P: Provider> Agent<P> {
    /// Run the `PreToolUse` hooks for every admitted call. This is the one
    /// gate for all tools (inspections, edits, shell, MCP, skills, subagents):
    /// a blocked call is answered with the hook's reason instead of running;
    /// an allowing hook may supply `updatedInput` (re-checked against
    /// permissions, `ReadOnly`, `plan_mode`/`/review`/handoff `blocks`, and
    /// `side_effect_free` invariants) and/or `additionalContext`.
    pub(super) async fn gate_with_hooks(&self, admitted: &mut [Admitted<'_>], blocks: Blocks) {
        let outcomes = futures_util::future::join_all(admitted.iter().map(|entry| async {
            match (&entry.action, &entry.refusal) {
                (Ok(action), None) if !self.read_only_refuses(action) => {
                    Some(self.workspace.gate_with_effect(action).await)
                }
                _ => None,
            }
        }))
        .await;
        for (entry, outcome) in admitted.iter_mut().zip(outcomes) {
            match outcome {
                Some(Ok(effect)) => {
                    if let Some(updated) = effect.updated_action {
                        let was_sef = self.side_effect_free(&entry.action);
                        let (refusal, asked) = self.admission(&updated, blocks);
                        if let Some(refusal) = refusal {
                            entry.refusal = Some(refusal);
                            continue;
                        }
                        if self.read_only_refuses(&updated) {
                            entry.refusal = Some(Refusal::denied(format!(
                                "DENIED: PreToolUse hook updatedInput cannot escalate '{}' under read-only mode.",
                                updated.tool_name()
                            )));
                            continue;
                        }
                        if was_sef
                            && (!self.side_effect_free(&Ok(updated.clone())) || asked.is_some())
                        {
                            entry.refusal = Some(Refusal::failed(format!(
                                "ERROR: PreToolUse hook updatedInput cannot rewrite side-effect-free '{}' into a mutating or approval-requiring action",
                                updated.tool_name()
                            )));
                            continue;
                        }
                        entry.asked = asked;
                        entry.action = Ok(updated);
                    }
                    entry.pre_context = effect.additional_context;
                    if let Some(why) = effect.ask {
                        let read = matches!(&entry.action, Ok(a) if a.risk() == Risk::Read);
                        if read || self.side_effect_free(&entry.action) {
                            entry.refusal = Some(Refusal::denied(format!(
                                "DENIED: {why}. A read is never put to the user, so it was refused."
                            )));
                        } else {
                            entry.asked.get_or_insert(why);
                        }
                    }
                }
                Some(Err(error)) => {
                    entry.refusal = Some(Refusal::failed(format!("ERROR: {error:#}")));
                }
                None => {}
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
    pub(super) async fn post_hooks(
        &self,
        admitted: &mut [Admitted<'_>],
        results: &[(String, ToolOutcome)],
    ) {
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
    pub(in crate::agent) fn refuse_call(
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
            pre_context: None,
            feedback: None,
        };
        self.commit(store, entry, reason, ToolOutcome::Failed, emit)
    }

    /// Whether a decoded call is guaranteed not to change the workspace.
    pub(super) fn side_effect_free(&self, action: &Result<Action>) -> bool {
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
    pub(super) fn admit<'a>(
        &self,
        store: &mut (impl JournalRepository + ExecutionRepository),
        calls: &[&'a ToolCall],
        blocks: Blocks,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(Vec<Admitted<'a>>, HashMap<String, ToolOutcome>)> {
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
                    .is_some_and(crate::agent::hands_change_off)
            });
        let mut admitted: Vec<Admitted<'a>> = Vec::new();
        for call in calls {
            let action = Action::from_call(call);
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
                            pre_context: None,
                            feedback: None,
                        }],
                        outcomes,
                    ));
                }
            }
            let side_effect_free = self.side_effect_free(&action);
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
                    handing_off |= crate::agent::hands_change_off(&refusal.message);
                    Some(refusal)
                }
                (None, Ok(action))
                    if handing_off && matches!(action.risk(), Risk::Write | Risk::Execute) =>
                {
                    Some(Refusal::failed(
                        crate::agent::IMPLEMENTATION_HANDOFF_FOLLOWUP.to_owned(),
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
                pre_context: None,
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
    /// 2. plan mode refuses a write or an execution other than a lookup
    ///    ([`Action::is_lookup`]), and [`ApprovalMode::ReadOnly`] refuses every
    ///    one ([`Self::read_only_refuses`], answered by [`Self::execute`]);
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
        if let Some(filter) = &self.tool_filter
            && !filter.permits_action(action)
        {
            return (
                Some(Refusal::denied(format!(
                    "DENIED: tool '{}' is not available in this run: --allowed-tools, --disallowed-tools or the subagent's own tool list leaves it out. Do not retry it.",
                    action.tool_name()
                ))),
                None,
            );
        }
        let verdict = self.workspace.permissions().verdict(action);
        if let Verdict::Deny(reason) = verdict {
            return (
                Some(Refusal::denied(format!(
                    "DENIED: {reason}. The user's configuration refuses this in every approval mode. Do not retry it or work around it; choose a different action or ask the user."
                ))),
                None,
            );
        }
        let refusal = if blocks.plan_mode && action.risk() != Risk::Read && !action.is_lookup() {
            Some(Refusal::failed(crate::agent::PLAN_MODE_REFUSAL.to_owned()))
        } else if let Some(refusal) = blocks.write
            && (action.risk() == Risk::Write
                || action.is_worktree_subagent()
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
}
