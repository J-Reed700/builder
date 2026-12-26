//! Recovery and batch-loop orchestration for unresolved saved tool calls.

use super::{Approval, ToolRunPolicy, WorkflowHandoffSignal, dedup::BatchReadDeduper};
use crate::agent::{
    Agent, AgentEvent, Repositories,
    guard::{invalid_tool_call_id, structurally_valid_tool_call},
};
use anyhow::{Result, bail};
use builder_core::domain::{
    execution::{ExecutionRepository, ToolOutcome, ToolRunState},
    protocol::{Message, Role, ToolCall},
    session::JournalRepository,
};
use builder_provider::Provider;
use builder_tools::Action;
use std::collections::HashSet;

impl<P: Provider> Agent<P> {
    pub(in crate::agent) async fn recover_tools(
        &self,
        store: &mut impl Repositories,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
        policy: ToolRunPolicy<'_>,
    ) -> Result<Option<WorkflowHandoffSignal>> {
        let messages = self.load_messages_after_closing_interrupted(store)?;
        let Some(assistant_index) = messages
            .iter()
            .rposition(|message| message.role == Role::Assistant)
        else {
            return Ok(None);
        };
        let assistant = &messages[assistant_index];
        self.validate_saved_assistant_batch(store, assistant)?;

        let completed: HashSet<&str> = messages[assistant_index + 1..]
            .iter()
            .filter_map(|message| message.tool_call_id.as_deref())
            .collect();
        let unresolved: Vec<&ToolCall> = assistant
            .tool_calls
            .iter()
            .filter(|call| !completed.contains(call.id.as_str()))
            .collect();

        if self.restore_finished_unresolved_tools(store, &unresolved)? {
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

        Box::pin(self.execute_unresolved_batches(
            store,
            &messages,
            &unresolved,
            emit,
            approve,
            policy,
        ))
        .await
    }

    /// Close any interrupted side-effect-free tool calls on the newest
    /// assistant message and return the current message list. Only reloads from
    /// SQLite if at least one interrupted call was actually closed.
    pub(super) fn load_messages_after_closing_interrupted(
        &self,
        store: &mut (impl JournalRepository + ExecutionRepository),
    ) -> Result<Vec<Message>> {
        let messages = store.messages(&self.session)?;
        let mut closed_any = false;
        if let Some(assistant) = messages
            .iter()
            .rfind(|message| message.role == Role::Assistant)
        {
            // An interrupted side-effect-free call (an inspection or a subagent)
            // changed nothing, so it closes as a retryable failure, never as an
            // uncertain outcome that would pause the session.
            for call in &assistant.tool_calls {
                closed_any |=
                    store.close_interrupted_side_effect_free_tool(&self.session, &call.id)?;
            }
        }
        if closed_any {
            store.messages(&self.session)
        } else {
            Ok(messages)
        }
    }

    /// Verify durable claim state and structural integrity of the newest saved
    /// assistant message before executing any unclaimed tool calls.
    fn validate_saved_assistant_batch(
        &self,
        store: &mut impl Repositories,
        assistant: &Message,
    ) -> Result<()> {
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
        Ok(())
    }

    /// Inspect durable run state for unresolved calls, failing on any `Started`
    /// call and restoring any `Finished` calls whose projection message was
    /// missing. Returns `true` when finished results were restored.
    fn restore_finished_unresolved_tools(
        &self,
        store: &mut impl Repositories,
        unresolved: &[&ToolCall],
    ) -> Result<bool> {
        let mut finished = Vec::new();
        // A durable started claim means execution may already have happened.
        // Resolve that uncertainty before applying liveness policy so a new
        // guard can never disguise or replay an interrupted side effect.
        for call in unresolved {
            match store.tool_run_state(&self.session, &call.id)? {
                ToolRunState::Unclaimed => {}
                ToolRunState::Started => {
                    return self.fail_started_tool_uncertain(store, &call.id);
                }
                ToolRunState::Finished => finished.push(*call),
            }
        }
        if finished.is_empty() {
            return Ok(false);
        }
        let mut restored_uncertain = false;
        for call in finished {
            restored_uncertain |= store.restore_finished_tool_message(&self.session, &call.id)?;
        }
        if restored_uncertain {
            bail!(
                "A finished tool result was restored with an uncertain outcome. Its status is saved and no further tool or model request was dispatched. Inspect possible side effects and send a new instruction before continuing."
            );
        }
        Ok(true)
    }

    async fn execute_unresolved_batches(
        &self,
        store: &mut impl Repositories,
        messages: &[Message],
        unresolved: &[&ToolCall],
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
        policy: ToolRunPolicy<'_>,
    ) -> Result<Option<WorkflowHandoffSignal>> {
        let folded = self
            .mask_watermark
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .folded_ids();
        let mut read_deduper = BatchReadDeduper::new(messages, folded, self.offers_history_read());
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
                let mut results = Box::pin(self.execute_side_effect_free(
                    store,
                    &admitted,
                    emit,
                    policy.subagents,
                ))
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
                        Box::pin(self.execute(store, entry, emit, approve, policy)).await;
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
    pub(super) fn fail_started_tool_uncertain<T>(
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
}
