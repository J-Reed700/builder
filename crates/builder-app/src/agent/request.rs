//! Build a bounded request without changing original conversation messages.
use super::calibration::RequestSize;
use super::{
    Agent, AgentEvent, estimate_history_text_tokens, estimate_image_tokens, estimate_tokens,
};
use crate::agent::{allowance::OutputAllowance, instructions::ReportedWarnings};
use anyhow::{Result, ensure};
use builder_config::ReasoningHistory;
use builder_core::{
    domain::code_index::CodeIndexRepository,
    domain::execution::{ExecutionRepository, ToolOutcome},
    domain::image::ImageRepository,
    domain::memory::MemoryRepository,
    domain::protocol::{Message, Role},
    domain::research::{Phase, ResearchRepository},
    domain::session::JournalRepository,
    domain::usage::UsageRepository,
};
use builder_provider::Provider;
use serde_json::Value;
use std::{collections::HashMap, sync::atomic::Ordering};

pub(super) struct RequestContext<'a> {
    pub messages: Vec<Message>,
    /// The session's whole journal, archived messages included, loaded once
    /// for the round.
    pub history: &'a [Message],
    /// The stored outcome of every call in the journal.
    pub outcomes: &'a HashMap<String, ToolOutcome>,
    pub definitions: &'a [Value],
    pub parallel_notice: Option<&'a Message>,
    /// Rounds left under an explicit cap.
    pub remaining: Option<usize>,
    pub phase: &'a Phase,
    pub guidance: Option<Message>,
    pub completion_gate_notice: Option<Message>,
    pub continuation: Option<Message>,
    pub todo_packet: Option<Message>,
    pub effective_context_tokens: usize,
    pub plan_mode: bool,
    /// Instruction warnings this run has already emitted.
    pub reported_warnings: &'a mut ReportedWarnings,
}

/// A request ready to send.
pub(super) struct PreparedRequest {
    pub messages: Vec<Message>,
    /// Its raw size, which the server's usage report can anchor.
    pub size: RequestSize,
    /// The output limit to send with it.
    pub max_output_tokens: usize,
}

/// Picks one optional packet out of a [`RuntimeBlock`].
type Slot = fn(&mut RuntimeBlock) -> &mut Option<Message>;

/// The request-only packets that trail the durable history. They travel as
/// ONE labelled user message, so their size is measured on that message:
/// every decision about the request and the estimate recorded for it use the
/// same count.
struct RuntimeBlock {
    plan_notice: Option<Message>,
    /// Set when the model's own reasoning is not sent back to it.
    reasoning_notice: Option<Message>,
    guidance: Option<Message>,
    completion_gate_notice: Option<Message>,
    /// The `/review` under way: its checklist ids and the calls it may cite.
    /// Never omitted: the report cannot be written without it.
    review_packet: Option<Message>,
    /// Files the user attached to this turn; see `SessionRepository::turn_context`.
    attachment_packet: Option<Message>,
    instruction_packet: Option<Message>,
    skill_catalog_packet: Option<Message>,
    code_packet: Option<Message>,
    memory_packet: Option<Message>,
    research_packet: Option<Message>,
    todo_packet: Option<Message>,
    budget_notice: Option<Message>,
}

impl RuntimeBlock {
    /// Policy comes first, then the packets, then the budget.
    /// Returns `None` when every slot is empty so no spurious trailing
    /// `Role::User` message is emitted (preserving clean `CurrentTurn`
    /// reasoning boundaries and strict-alternation chat templates).
    fn message(&self) -> Option<Message> {
        let text: Vec<&str> = [
            &self.plan_notice,
            &self.reasoning_notice,
            &self.guidance,
            &self.completion_gate_notice,
            &self.review_packet,
            &self.attachment_packet,
            &self.instruction_packet,
            &self.skill_catalog_packet,
            &self.code_packet,
            &self.memory_packet,
            &self.research_packet,
            &self.todo_packet,
            &self.budget_notice,
        ]
        .into_iter()
        .filter_map(|message| message.as_ref()?.content.as_deref())
        .filter(|text| !text.trim().is_empty())
        .collect();
        (!text.is_empty()).then(|| {
            Message::text(
                Role::User,
                format!("{}\n\n{}", super::RUNTIME_CONTEXT_HEADER, text.join("\n\n")),
            )
        })
    }

    fn estimate_tokens(&self) -> usize {
        self.message()
            .map_or(0, |m| estimate_tokens(std::slice::from_ref(&m)))
    }
}

/// Packets gathered to assemble the trailing [`RuntimeBlock`] for one round.
struct RuntimeBlockInputs<'a> {
    messages: &'a [Message],
    journal: &'a [Message],
    outcomes: &'a HashMap<String, ToolOutcome>,
    remaining: Option<usize>,
    phase: &'a Phase,
    guidance: Option<Message>,
    completion_gate_notice: Option<Message>,
    todo_packet: Option<Message>,
    plan_mode: bool,
    reported_warnings: &'a mut ReportedWarnings,
}

impl<P: Provider> Agent<P> {
    /// Whether the model is offered `research` `history_read`, the one way to
    /// page back an original that a compacted prompt no longer carries.
    pub(super) fn offers_history_read(&self) -> bool {
        self.profile.tools && self.profile.pipeline.operation_enabled("history_read")
    }

    async fn assemble_runtime_block(
        &self,
        store: &(impl JournalRepository + MemoryRepository + ResearchRepository + CodeIndexRepository),
        inputs: RuntimeBlockInputs<'_>,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<RuntimeBlock> {
        let RuntimeBlockInputs {
            messages,
            journal,
            outcomes,
            remaining,
            phase,
            guidance,
            completion_gate_notice,
            todo_packet,
            plan_mode,
            reported_warnings,
        } = inputs;
        let memory_packet = if let Some(memory) = &self.memory {
            match memory
                .packet_with_todos(
                    store,
                    &self.session,
                    &self.workspace,
                    self.profile.tools && self.profile.pipeline.todos,
                )
                .await
            {
                Ok(packet) => Some(packet),
                Err(error) => {
                    emit(AgentEvent::MemoryNotice(format!(
                        "Memory unavailable; continuing without retrieval: {error}"
                    )));
                    None
                }
            }
        } else {
            None
        };
        let code_packet = match crate::code_index::packet(
            store,
            &self.session,
            &self.workspace,
            &self.profile.pipeline,
        ) {
            Ok(packet) => packet,
            Err(error) => {
                emit(AgentEvent::MemoryNotice(format!(
                    "Automatic code context unavailable; continuing with normal tools: {error}"
                )));
                None
            }
        };
        let research_packet = if self.profile.tools && self.profile.pipeline.enabled {
            Some(crate::research::packet_with_settings_for_phase(
                store,
                &self.session,
                &self.workspace,
                self.memory.is_some(),
                &self.profile.pipeline,
                phase,
            )?)
        } else {
            None
        };
        let budget_notice = remaining.filter(|left| *left <= 5).map(|remaining| Message::text(Role::System, format!(
                "Run budget: {remaining} model rounds remain, including this one. Prioritize the next necessary action and verification. Do not claim completion without evidence or reduce the requested scope to meet this budget. Unfinished work remains saved for continuation."
            )));
        let plan_notice =
            plan_mode.then(|| Message::text(Role::System, super::PLAN_MODE_NOTICE.to_owned()));
        // Provider state carries the reasoning back on the APIs that have it.
        // Check the latest assistant message in the active window (not the
        // archived journal) so switching to a non-reasoning model clears the
        // notice as soon as that model replies.
        let reasoning_notice = (self.profile.tools
            && self.profile.reasoning_history == ReasoningHistory::Strip
            && messages
                .iter()
                .rev()
                .find(|m| m.role == Role::Assistant)
                .is_some_and(|m| {
                    m.provider_state.is_none()
                        && m.reasoning.as_deref().is_some_and(|r| !r.trim().is_empty())
                }))
        .then(|| Message::text(Role::System, super::REASONING_DROPPED_NOTICE));
        let touched_paths = crate::agent::instructions::touched_paths_from_messages(journal);
        let dynamic =
            crate::agent::instructions::InstructionLoader::for_workspace(self.workspace.root())
                .dynamic_packet(&touched_paths, reported_warnings);
        for warning in dynamic.warnings {
            emit(AgentEvent::MemoryNotice(warning));
        }
        let instruction_packet = dynamic.message;
        let skill_catalog_packet = self
            .extensions
            .as_ref()
            .and_then(|ext| ext.skill_catalog_context())
            .map(|catalog| Message::text(Role::System, catalog));
        // Never dropped to fit the budget: the user asked the model to read
        // these, so a request that cannot hold them fails instead.
        let attachment_packet = store
            .turn_context(&self.session)?
            .map(|text| Message::text(Role::System, text));
        let review_packet = self
            .review
            .as_ref()
            .map(|brief| crate::review::report::packet(brief, journal, outcomes));
        Ok(RuntimeBlock {
            plan_notice,
            reasoning_notice,
            guidance,
            completion_gate_notice,
            review_packet,
            attachment_packet,
            instruction_packet,
            skill_catalog_packet,
            code_packet,
            memory_packet,
            research_packet,
            todo_packet,
            budget_notice,
        })
    }

    pub(super) async fn prepare_request(
        &self,
        store: &mut (
                 impl JournalRepository
                 + ExecutionRepository
                 + UsageRepository
                 + ImageRepository
                 + MemoryRepository
                 + ResearchRepository
                 + CodeIndexRepository
             ),
        context: RequestContext<'_>,
        allowance: &OutputAllowance,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<PreparedRequest> {
        let RequestContext {
            mut messages,
            history: journal,
            outcomes,
            definitions,
            parallel_notice,
            remaining,
            phase,
            guidance,
            completion_gate_notice,
            continuation,
            todo_packet,
            effective_context_tokens,
            plan_mode,
            reported_warnings,
        } = context;
        // The request must leave this much room for the output, and that is
        // what decides when to compact. The rest of the allowance is used
        // where the window has the room, not set aside on every request.
        let output_budget = self.reserved_output(effective_context_tokens);
        let reserved = allowance.reserve(output_budget);
        // Pictures are chosen before anything is measured, so the budget and
        // the calibration only ever see the ones that are sent.
        self.load_images(store, &mut messages, emit)?;
        // Keep an unmasked copy when `auto_compact` is enabled so any new
        // watermark batch plans covering/superseded reads against full unmasked
        // line ranges even after earlier batches already masked older results.
        let unmasked_messages = self.profile.auto_compact.then(|| messages.clone());
        // Replay any already-pinned discrete observation masks BEFORE measuring
        // prompt size so previously masked prefixes remain 100% byte-identical
        // across turns (preserving KV prefix caches).
        if self.profile.auto_compact {
            let mut watermark = self
                .mask_watermark
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            watermark.apply(&mut messages);
        }
        let mut block = self
            .assemble_runtime_block(
                store,
                RuntimeBlockInputs {
                    messages: &messages,
                    journal,
                    outcomes,
                    remaining,
                    phase,
                    guidance,
                    completion_gate_notice,
                    todo_packet,
                    plan_mode,
                    reported_warnings,
                },
                emit,
            )
            .await?;
        // Overhead beyond the conversation: the definitions, the capacity
        // notice, the continuation and the runtime block as currently built.
        let fixed_overhead = builder_core::text::json_byte_len(definitions)? / 2
            + parallel_notice.map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + continuation
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)));
        let mut block_tokens = block.estimate_tokens();
        // The history as it will be sent, reasoning included when it is.
        let history = |messages: &[Message]| estimate_history_text_tokens(messages, &self.profile);
        // The server's last count for this session and model, if any.
        let calibration = self.load_calibration(store);
        let raw = |messages: &[Message], block_tokens: usize| RequestSize {
            conversation: history(messages),
            overhead: fixed_overhead + block_tokens,
            images: estimate_image_tokens(messages, self.profile.api),
        };
        // The calibrated size of the whole request for the given history and
        // runtime block.
        let counted = |messages: &[Message], block_tokens: usize| {
            calibration.count(raw(messages, block_tokens))
        };
        let threshold =
            effective_context_tokens * usize::from(self.profile.compact_at_percent) / 100;
        let current_size = counted(&messages, block_tokens);
        // Below the threshold no checkpoint is due, so one that failed earlier
        // is tried again as soon as the request next crosses it, whatever
        // brought it down: a manual /compact, /undo, a larger model.
        if current_size.total() + reserved < threshold {
            self.checkpoint_failed.store(false, Ordering::Relaxed);
            self.trim_reported.store(false, Ordering::Relaxed);
        }
        if self.profile.auto_compact && current_size.total() + reserved >= threshold {
            // Discrete watermark observation masking: commit ONE batch targeting
            // ~45–50% of the window and pin those exact masked replacements in
            // `mask_watermark` so subsequent rounds keep a byte-identical KV
            // prefix until context crosses `compact_at_percent` again.
            let target = super::micro_compact::watermark_target_tokens(
                effective_context_tokens,
                self.profile.compact_at_percent,
            );
            let calibrated_excess = (current_size.total() + reserved).saturating_sub(target);
            let raw_to_shed = calibration
                .raw_reduction_for(raw(&messages, block_tokens).conversation, calibrated_excess)
                .max(1);
            let tool_seqs = if self.offers_history_read() {
                store.tool_result_seqs(&self.session)?
            } else {
                HashMap::new()
            };
            let stats = {
                let mut watermark = self
                    .mask_watermark
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let raw_messages = unmasked_messages
                    .as_deref()
                    .expect("unmasked_messages is always captured when auto_compact is enabled");
                watermark.plan_and_pin_batch(
                    raw_messages,
                    &mut messages,
                    &tool_seqs,
                    outcomes,
                    raw_to_shed,
                )
            };
            let trimmed = stats.changed() && stats.after_tokens < stats.before_tokens;
            let size = counted(&messages, block_tokens);
            if trimmed && !self.trim_reported.swap(true, Ordering::Relaxed) {
                emit(AgentEvent::ContextTrimmed {
                    before: current_size.conversation,
                    after: size.conversation,
                    superseded_reads: stats.superseded_reads,
                    folded_outputs: stats.folded_outputs,
                });
            }
            // Past the threshold the request may still fit the window. Then a
            // failed checkpoint is not fatal: the run goes on with this
            // context, and after one failure the next try waits until the
            // request no longer fits, rather than summarizing again every round.
            let fits = size.total() + reserved <= effective_context_tokens;
            let deferred = fits && self.checkpoint_failed.load(Ordering::Relaxed);
            if size.total() + reserved >= threshold && !deferred {
                emit(AgentEvent::AutoCompact {
                    conversation: size.conversation,
                    overhead: size.overhead,
                    reserved,
                    threshold,
                    context_tokens: effective_context_tokens,
                });
                match self
                    .checkpoint_context(store, emit, effective_context_tokens, reserved)
                    .await
                {
                    Ok(_) => {
                        self.checkpoint_failed.store(false, Ordering::Relaxed);
                        self.mask_watermark
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clear();
                        messages = store.messages(&self.session)?;
                        self.load_images(store, &mut messages, emit)?;
                    }
                    Err(error) if fits => {
                        self.checkpoint_failed.store(true, Ordering::Relaxed);
                        emit(AgentEvent::MemoryNotice(format!(
                            "Context checkpoint failed ({error:#}); continuing with the current context and retrying once it no longer fits"
                        )));
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        // Optional packets are omitted in this order until the request fits or
        // none is left.
        let omissions: [(Slot, &str); 4] = [
            (
                |block| &mut block.code_packet,
                "Automatic code-index reference omitted for this request to fit the configured context budget; the index and code_search tool remain available",
            ),
            (
                |block| &mut block.memory_packet,
                "Memory reference omitted for this request to fit the context budget; stored notes retained",
            ),
            (
                |block| &mut block.instruction_packet,
                "Dynamic workspace rules omitted for this request to fit the context budget",
            ),
            (
                |block| &mut block.skill_catalog_packet,
                "Skill catalog omitted for this request to fit the context budget; read_skill remains available",
            ),
        ];
        for (slot, notice) in omissions {
            if counted(&messages, block_tokens).total() + reserved > effective_context_tokens
                && slot(&mut block).take().is_some()
            {
                block_tokens = block.estimate_tokens();
                emit(AgentEvent::MemoryNotice(notice.into()));
            }
        }
        // Raw, so the server's usage report for this request can anchor it,
        // and measured on what is sent.
        let estimate = raw(&messages, block_tokens);
        let sending = calibration.count(estimate).total();
        ensure!(
            sending + output_budget <= effective_context_tokens,
            "Context budget reached (estimated {sending} input + {} output / {}). History is intact. Use /compact, reduce the latest prompt, or verify context_tokens against the server's actual capacity.",
            output_budget,
            effective_context_tokens
        );
        // The capacity notice depends only on the server and the settings,
        // so it is identical every round and joins the stable system block.
        if let Some(notice) = parallel_notice {
            messages.insert(0, notice.clone());
        }
        // Everything else that is request-only trails the durable history.
        // Each of these is regenerated per round (recall for the latest
        // message, research status, todos, budget), so placing them first
        // changed the prompt prefix on every request and defeated the
        // server's prompt cache: on llama.cpp that was a full re-process of
        // the transcript each round. The saved history is append-only, so
        // it stays cached; policy comes first within the trailing block and
        // the labelled continuation last, reinforcing the next action
        // without touching durable history.
        // Chat templates (Qwen's included) accept a system message only at the
        // start, so the trailing block travels as ONE labelled user message —
        // the convention the runtime continuation already uses.
        messages.extend(block.message());
        messages.extend(continuation);
        emit(AgentEvent::PromptSize { tokens: sending });
        Ok(PreparedRequest {
            messages,
            size: estimate,
            max_output_tokens: allowance.limit(
                effective_context_tokens.saturating_sub(sending),
                output_budget,
            ),
        })
    }
}
