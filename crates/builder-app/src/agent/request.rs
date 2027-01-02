//! Build a bounded request without changing original conversation messages.
use super::calibration::{Calibration, RequestSize};
use super::compaction::CheckpointRoom;
use super::{
    Agent, AgentEvent, estimate_history_text_tokens, estimate_image_tokens, estimate_tokens,
};
use crate::agent::{allowance::OutputAllowance, instructions::ReportedWarnings};
use anyhow::{Result, ensure};
use builder_config::{Profile, ReasoningHistory};
use builder_core::{
    domain::code_index::CodeIndexRepository,
    domain::execution::{ExecutionRepository, ToolOutcome},
    domain::image::ImageRepository,
    domain::memory::MemoryRepository,
    domain::protocol::{Message, Role},
    domain::research::{Phase, ResearchRepository},
    domain::session::{JournalRepository, SessionStateRepository},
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

/// Reasoning, in bytes, a model may lose before it is told to write a note.
/// Told every round, it fills its answers with recaps.
const REASONING_PER_NOTE_BYTES: usize = 8_000;
/// Text, in bytes, that makes a message a note and not a line of narration.
const NOTE_BYTES: usize = 200;
/// With less room than this for the conversation, in tokens, a session spends
/// its time compacting; the user is told.
const SMALL_CONVERSATION: usize = 8192;

/// The reasoning, in bytes, a model lost since its last note.
fn reasoning_since_note(messages: &[Message]) -> usize {
    messages
        .iter()
        .rev()
        .filter(|m| m.role == Role::Assistant)
        .take_while(|m| {
            m.content
                .as_deref()
                .is_none_or(|text| text.trim().len() < NOTE_BYTES)
        })
        .filter_map(|m| m.reasoning.as_deref())
        .map(|reasoning| reasoning.trim().len())
        .sum()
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

    /// Extract the caller-supplied packets so the block can be rebuilt cleanly
    /// after compaction without losing them.
    fn take_caller_packets(&mut self) -> CallerPackets {
        CallerPackets {
            guidance: self.guidance.take(),
            completion_gate_notice: self.completion_gate_notice.take(),
            todo_packet: self.todo_packet.take(),
        }
    }
}

struct CallerPackets {
    guidance: Option<Message>,
    completion_gate_notice: Option<Message>,
    todo_packet: Option<Message>,
}

/// Packets gathered to assemble the trailing [`RuntimeBlock`] for one round.
struct RuntimeBlockInputs<'a> {
    messages: &'a [Message],
    journal: &'a [Message],
    outcomes: &'a HashMap<String, ToolOutcome>,
    remaining: Option<usize>,
    phase: &'a Phase,
    caller: CallerPackets,
    plan_mode: bool,
    reported_warnings: &'a mut ReportedWarnings,
}

struct RetrievalPackets {
    memory_packet: Option<Message>,
    code_packet: Option<Message>,
    research_packet: Option<Message>,
}

struct PolicyNotices {
    plan_notice: Option<Message>,
    reasoning_notice: Option<Message>,
    budget_notice: Option<Message>,
}

struct WorkspacePackets {
    instruction_packet: Option<Message>,
    skill_catalog_packet: Option<Message>,
    attachment_packet: Option<Message>,
    review_packet: Option<Message>,
}

/// Consistent raw and calibrated request sizing for one round.
struct RequestMeter<'a> {
    profile: &'a Profile,
    fixed_overhead: usize,
    calibration: Calibration,
}

impl<'a> RequestMeter<'a> {
    fn new(
        profile: &'a Profile,
        definitions: &[Value],
        parallel_notice: Option<&Message>,
        continuation: Option<&Message>,
        calibration: Calibration,
    ) -> Result<Self> {
        let fixed_overhead = builder_core::text::json_byte_len(definitions)? / 2
            + parallel_notice.map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + continuation.map_or(0, |m| estimate_tokens(std::slice::from_ref(m)));
        Ok(Self {
            profile,
            fixed_overhead,
            calibration,
        })
    }

    fn raw(&self, messages: &[Message], block_tokens: usize) -> RequestSize {
        RequestSize {
            conversation: estimate_history_text_tokens(messages, self.profile),
            overhead: self.fixed_overhead + block_tokens,
            images: estimate_image_tokens(messages, self.profile.api),
        }
    }

    fn counted(&self, messages: &[Message], block_tokens: usize) -> RequestSize {
        self.calibration.count(self.raw(messages, block_tokens))
    }
}

struct CompactionInputs<'a> {
    unmasked_messages: Option<&'a [Message]>,
    outcomes: &'a HashMap<String, ToolOutcome>,
    meter: &'a RequestMeter<'a>,
    effective_context_tokens: usize,
    reserved: usize,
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
            caller,
            plan_mode,
            reported_warnings,
        } = inputs;
        let retrieval = self.runtime_retrieval_packets(store, phase, emit).await?;
        let notices = self.runtime_policy_notices(messages, remaining, plan_mode);
        let workspace =
            self.runtime_workspace_packets(store, journal, outcomes, reported_warnings, emit)?;
        Ok(RuntimeBlock {
            plan_notice: notices.plan_notice,
            reasoning_notice: notices.reasoning_notice,
            guidance: caller.guidance,
            completion_gate_notice: caller.completion_gate_notice,
            review_packet: workspace.review_packet,
            attachment_packet: workspace.attachment_packet,
            instruction_packet: workspace.instruction_packet,
            skill_catalog_packet: workspace.skill_catalog_packet,
            code_packet: retrieval.code_packet,
            memory_packet: retrieval.memory_packet,
            research_packet: retrieval.research_packet,
            todo_packet: caller.todo_packet,
            budget_notice: notices.budget_notice,
        })
    }

    async fn runtime_retrieval_packets(
        &self,
        store: &(impl JournalRepository + MemoryRepository + ResearchRepository + CodeIndexRepository),
        phase: &Phase,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<RetrievalPackets> {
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
        Ok(RetrievalPackets {
            memory_packet,
            code_packet,
            research_packet,
        })
    }

    fn runtime_policy_notices(
        &self,
        messages: &[Message],
        remaining: Option<usize>,
        plan_mode: bool,
    ) -> PolicyNotices {
        let budget_notice = remaining.filter(|left| *left <= 5).map(|remaining| {
            Message::text(
                Role::System,
                format!(
                    "Run budget: {remaining} model rounds remain, including this one. Prioritize the next necessary action and verification. Do not claim completion without evidence or reduce the requested scope to meet this budget. Unfinished work remains saved for continuation."
                ),
            )
        });
        let read_only = self.profile.tools && self.approval == super::ApprovalMode::ReadOnly;
        let mode_notices = [
            plan_mode.then_some(super::PLAN_MODE_NOTICE),
            read_only.then_some(super::READ_ONLY_NOTICE),
        ];
        let mode_notices = mode_notices.into_iter().flatten().collect::<Vec<_>>();
        let plan_notice = (!mode_notices.is_empty())
            .then(|| Message::text(Role::System, mode_notices.join("\n\n")));
        // Provider state carries the reasoning back on the APIs that have it.
        // Check the latest assistant message in the active window (not the
        // archived journal) so switching to a non-reasoning model or compacting
        // clears the notice as soon as that message leaves the active window.
        let reasoning_notice = (self.profile.tools
            && self.profile.reasoning_history == ReasoningHistory::Strip
            && messages
                .iter()
                .rev()
                .find(|m| m.role == Role::Assistant)
                .is_some_and(|m| {
                    m.provider_state.is_none()
                        && m.reasoning.as_deref().is_some_and(|r| !r.trim().is_empty())
                })
            && reasoning_since_note(messages) >= REASONING_PER_NOTE_BYTES)
            .then(|| Message::text(Role::System, super::REASONING_DROPPED_NOTICE));
        PolicyNotices {
            plan_notice,
            reasoning_notice,
            budget_notice,
        }
    }

    fn runtime_workspace_packets(
        &self,
        store: &impl JournalRepository,
        journal: &[Message],
        outcomes: &HashMap<String, ToolOutcome>,
        reported_warnings: &mut ReportedWarnings,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<WorkspacePackets> {
        let touched_paths = crate::agent::instructions::touched_paths_from_messages(journal);
        let dynamic =
            crate::agent::instructions::InstructionLoader::for_workspace(self.workspace.root())
                .dynamic_packet(&touched_paths, reported_warnings);
        for warning in dynamic.warnings {
            emit(AgentEvent::MemoryNotice(warning));
        }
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
        Ok(WorkspacePackets {
            instruction_packet: dynamic.message,
            skill_catalog_packet,
            attachment_packet,
            review_packet,
        })
    }

    /// Phase 1: load images and replay any pinned discrete observation masks
    /// before measuring prompt size so previously masked prefixes stay
    /// byte-identical across turns (preserving KV prefix caches).
    fn load_and_mask_history(
        &self,
        store: &mut (impl ImageRepository + SessionStateRepository),
        messages: &mut [Message],
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<Vec<Message>>> {
        // Pictures are chosen before anything is measured, so the budget and
        // the calibration only ever see the ones that are sent.
        self.load_images(store, messages, emit)?;
        // Keep an unmasked copy when `auto_compact` is enabled so any new
        // watermark batch plans covering/superseded reads against full unmasked
        // line ranges even after earlier batches already masked older results.
        let unmasked = self.profile.auto_compact.then(|| messages.to_vec());
        if self.profile.auto_compact {
            let _ = self.load_mask_watermark(store);
            let pruned = {
                let mut watermark = self
                    .mask_watermark
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let before_len = watermark.len();
                watermark.apply(messages);
                watermark.len() != before_len
            };
            if pruned {
                let _ = self.save_mask_watermark(store);
            }
        }
        Ok(unmasked)
    }

    /// Phase 2: apply discrete watermark observation masking and, if still at
    /// or above the compaction threshold, run a durable context checkpoint.
    /// Returns `true` when `checkpoint_context` succeeded and reloaded
    /// `messages`, signaling that the trailing [`RuntimeBlock`] must be rebuilt.
    async fn compact_if_needed(
        &self,
        store: &mut (
                 impl JournalRepository
                 + ExecutionRepository
                 + UsageRepository
                 + ImageRepository
                 + SessionStateRepository
             ),
        messages: &mut Vec<Message>,
        block_tokens: usize,
        inputs: CompactionInputs<'_>,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<bool> {
        let CompactionInputs {
            unmasked_messages,
            outcomes,
            meter,
            effective_context_tokens,
            reserved,
        } = inputs;
        let threshold =
            effective_context_tokens * usize::from(self.profile.compact_at_percent) / 100;
        let current_size = meter.counted(messages, block_tokens);
        // Below the threshold no checkpoint is due, so one that failed earlier
        // is tried again as soon as the request next crosses it, whatever
        // brought it down: a manual /compact, /undo, a larger model.
        if current_size.total() + reserved < threshold {
            self.checkpoint_failed.store(false, Ordering::Relaxed);
            self.trim_reported.store(false, Ordering::Relaxed);
            return Ok(false);
        }
        if !self.profile.auto_compact {
            return Ok(false);
        }

        // Discrete watermark observation masking: commit ONE batch targeting
        // comfortable headroom below `threshold` (preserving half of usable
        // conversation headroom when overhead + reserved is large) and pin
        // those exact masked replacements in `mask_watermark` so subsequent
        // rounds keep a byte-identical KV prefix until the threshold is
        // crossed again.
        let fixed_tokens = current_size
            .overhead
            .saturating_add(current_size.images)
            .saturating_add(reserved);
        let target = super::micro_compact::watermark_target_tokens(
            effective_context_tokens,
            self.profile.compact_at_percent,
            fixed_tokens,
        );
        let calibrated_excess = (current_size.total() + reserved).saturating_sub(target);
        let raw_to_shed = meter
            .calibration
            .raw_reduction_for(
                meter.raw(messages, block_tokens).conversation,
                calibrated_excess,
            )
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
                .expect("unmasked_messages is always captured when auto_compact is enabled");
            watermark.plan_and_pin_batch(raw_messages, messages, &tool_seqs, outcomes, raw_to_shed)
        };
        if stats.changed() {
            let _ = self.save_mask_watermark(store);
        }
        let trimmed = stats.changed() && stats.after_tokens < stats.before_tokens;
        let raw_after = meter.raw(messages, block_tokens);
        let size = meter.calibration.count(raw_after);
        let accounting = self.accounting_for(
            &meter.calibration,
            raw_after,
            reserved,
            effective_context_tokens,
        );
        if trimmed {
            emit(AgentEvent::ContextUpdated(accounting));
            if !self.trim_reported.swap(true, Ordering::Relaxed) {
                emit(AgentEvent::ContextTrimmed {
                    before: current_size.conversation,
                    after: size.conversation,
                    superseded_reads: stats.superseded_reads,
                    folded_outputs: stats.folded_outputs,
                });
            }
        }

        // Past the threshold the request may still fit the window. Then a
        // failed checkpoint is not fatal: the run goes on with this
        // context, and after one failure the next try waits until the
        // request no longer fits, rather than summarizing again every round.
        let fits = size.total() + reserved <= effective_context_tokens;
        let deferred = fits && self.checkpoint_failed.load(Ordering::Relaxed);
        if size.total() + reserved < threshold || deferred {
            return Ok(false);
        }

        emit(AgentEvent::ContextUpdated(accounting));
        // A window this small works by compacting again and again: say so
        // once, since the cure is a setting of the server or the profile.
        let left = effective_context_tokens.saturating_sub(size.overhead + reserved);
        let key = (self.profile.endpoint_key(), self.profile.model.clone());
        if left < SMALL_CONVERSATION && self.notes_shown.first_time(&key, "small window") {
            emit(AgentEvent::MemoryNotice(format!(
                "This model's {effective_context_tokens}-token window leaves only about {left} tokens for the conversation once the tools and the answer have their room, so it is compacted often and long results are cut. A window of 32768 tokens or more works better (the server's context size, and `context_tokens` in the profile)."
            )));
        }
        emit(AgentEvent::AutoCompact {
            conversation: size.conversation,
            images: size.images,
            overhead: size.overhead,
            reserved,
            threshold,
            context_tokens: effective_context_tokens,
        });
        match self
            .checkpoint_context(
                store,
                emit,
                CheckpointRoom {
                    context_tokens: effective_context_tokens,
                    reserved_output: reserved,
                    calibration: &meter.calibration,
                    overhead: size.overhead,
                    must_free: !fits,
                    asked: false,
                },
            )
            .await
        {
            Ok(true) => {
                self.checkpoint_failed.store(false, Ordering::Relaxed);
                self.clear_mask_watermark();
                *messages = store.messages(&self.session)?;
                self.load_images(store, messages, emit)?;
                Ok(true)
            }
            Ok(false) => {
                // Nothing was compacted (e.g. PreCompact hook blocked or all
                // messages belong to the active turn). Keep the masked
                // `messages` and `mask_watermark` intact instead of reloading
                // unmasked history; if the request still fits, defer retrying
                // until it grows past the window or drops below threshold.
                if fits {
                    self.checkpoint_failed.store(true, Ordering::Relaxed);
                }
                Ok(false)
            }
            Err(error) if fits => {
                self.checkpoint_failed.store(true, Ordering::Relaxed);
                emit(AgentEvent::MemoryNotice(format!(
                    "Context checkpoint failed ({error:#}); continuing with the current context and retrying once it no longer fits"
                )));
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Phase 3: drop optional packets in priority order until the request fits
    /// within the effective context budget or no optional packets remain.
    fn fit_optional_packets(
        messages: &[Message],
        block: &mut RuntimeBlock,
        block_tokens: &mut usize,
        meter: &RequestMeter<'_>,
        budget_limit: usize,
        emit: &mut dyn FnMut(AgentEvent),
    ) {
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
            if meter.counted(messages, *block_tokens).total() > budget_limit
                && slot(block).take().is_some()
            {
                *block_tokens = block.estimate_tokens();
                emit(AgentEvent::MemoryNotice(notice.into()));
            }
        }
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
                 + SessionStateRepository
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

        let unmasked_messages = self.load_and_mask_history(store, &mut messages, emit)?;

        let mut said = Vec::new();
        let mut block = self
            .assemble_runtime_block(
                store,
                RuntimeBlockInputs {
                    messages: &messages,
                    journal,
                    outcomes,
                    remaining,
                    phase,
                    caller: CallerPackets {
                        guidance,
                        completion_gate_notice,
                        todo_packet,
                    },
                    plan_mode,
                    reported_warnings,
                },
                &mut |event| {
                    if let AgentEvent::MemoryNotice(notice) = &event {
                        said.push(notice.clone());
                    }
                    emit(event);
                },
            )
            .await?;
        let mut block_tokens = block.estimate_tokens();

        let meter = RequestMeter::new(
            &self.profile,
            definitions,
            parallel_notice,
            continuation.as_ref(),
            self.load_calibration(store),
        )?;

        let checkpointed = self
            .compact_if_needed(
                store,
                &mut messages,
                block_tokens,
                CompactionInputs {
                    unmasked_messages: unmasked_messages.as_deref(),
                    outcomes,
                    meter: &meter,
                    effective_context_tokens,
                    reserved,
                },
                emit,
            )
            .await?;
        if checkpointed {
            // Rebuild the trailing runtime block against the post-compaction
            // active window and store state so stale pre-compaction notices
            // (e.g. `reasoning_notice`) and stale packet sizes do not persist.
            let caller = block.take_caller_packets();
            block = self
                .assemble_runtime_block(
                    store,
                    RuntimeBlockInputs {
                        messages: &messages,
                        journal,
                        outcomes,
                        remaining,
                        phase,
                        caller,
                        plan_mode,
                        reported_warnings,
                    },
                    // A lookup that fails again for this same request was
                    // reported the first time.
                    &mut |event| {
                        if !matches!(&event, AgentEvent::MemoryNotice(notice) if said.contains(notice))
                        {
                            emit(event);
                        }
                    },
                )
                .await?;
            block_tokens = block.estimate_tokens();
        }

        Self::fit_optional_packets(
            &messages,
            &mut block,
            &mut block_tokens,
            &meter,
            effective_context_tokens.saturating_sub(reserved),
            emit,
        );

        // Raw, so the server's usage report for this request can anchor it,
        // and measured on what is sent.
        let estimate = meter.raw(&messages, block_tokens);
        let sending = meter.calibration.count(estimate).total();
        // `reserved` can be the larger room a cut-off response asked for. It is
        // what compaction aims at, not what the request needs: when nothing is
        // left to compact, the retry goes out with the room there is.
        ensure!(
            sending + output_budget <= effective_context_tokens,
            "Context budget reached (estimated {sending} input + {} output / {}). History is intact. Use /compact, reduce the latest prompt, or verify context_tokens against the server's actual capacity.",
            output_budget,
            effective_context_tokens
        );
        let accounting = self.accounting_for(
            &meter.calibration,
            estimate,
            reserved
                .min(effective_context_tokens - sending)
                .max(output_budget),
            effective_context_tokens,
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
        emit(AgentEvent::ContextUpdated(accounting));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{ApprovalMode, REASONING_DROPPED_NOTICE};
    use builder_config::Profile;
    use builder_core::domain::session::SessionRepository;
    use builder_provider::{Event, Provider};
    use builder_store::Store;
    use builder_tools::Workspace;

    struct CompactionProvider;

    impl Provider for CompactionProvider {
        async fn complete(
            &self,
            _messages: &[Message],
            _tools: &[Value],
            _emit: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            Ok(Message::text(
                Role::Assistant,
                "Goal: keep working. Established: inspected earlier messages. Next action: answer user.",
            ))
        }
    }

    #[tokio::test]
    async fn checkpoint_refreshes_runtime_block_and_clears_stale_reasoning_notice() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let session = store
            .create("s", "local", workspace.root(), "You are Buildog.")
            .unwrap();

        // Populate enough older turns (including an assistant message with
        // stripped reasoning larger than the verbatim tail budget) so
        // compaction archives that assistant message out of the active window
        // while leaving room for the handoff summary.
        let reasoned = |text: String, bytes: usize| {
            let mut message = Message::text(Role::Assistant, text);
            message.reasoning = Some("r".repeat(bytes));
            message
        };
        for idx in 0..8 {
            store
                .append(
                    &session,
                    &Message::text(Role::User, format!("Step {idx}: {}", "u".repeat(800))),
                )
                .unwrap();
            let done = format!("Done {idx}: {}", "a".repeat(800));
            store.append(&session, &reasoned(done, 40)).unwrap();
        }
        let last = reasoned("Checking.".into(), REASONING_PER_NOTE_BYTES);
        store.append(&session, &last).unwrap();
        let next = format!("What is next? {}", "x".repeat(5_000));
        store
            .append(&session, &Message::text(Role::User, next))
            .unwrap();

        let mut profile = Profile {
            tools: true,
            reasoning_history: ReasoningHistory::Strip,
            auto_compact: true,
            compact_at_percent: 35,
            context_tokens: Some(16_000),
            max_output_tokens: 512,
            ..Profile::default()
        };
        profile.pipeline.enabled = false;

        let agent = Agent::new(
            CompactionProvider,
            profile,
            workspace,
            session.clone(),
            ApprovalMode::Ask,
            None,
        );

        let messages = store.messages(&session).unwrap();
        let notice = |messages: &[Message]| {
            agent
                .runtime_policy_notices(messages, None, false)
                .reasoning_notice
        };
        assert!(notice(&messages).is_some());
        // A note answers it, until as much reasoning is lost again.
        let mut noted = messages.clone();
        noted.push(reasoned("n".repeat(NOTE_BYTES), 40));
        noted.push(reasoned("Checking.".into(), REASONING_PER_NOTE_BYTES / 2));
        assert!(notice(&noted).is_none());
        noted.push(reasoned("Checking.".into(), REASONING_PER_NOTE_BYTES / 2));
        assert!(notice(&noted).is_some());

        let history = store.history_messages(&session).unwrap();
        let outcomes = HashMap::new();
        let mut reported = ReportedWarnings::default();
        let mut events = Vec::new();

        let prepared = agent
            .prepare_request(
                &mut store,
                RequestContext {
                    messages,
                    history: &history,
                    outcomes: &outcomes,
                    definitions: &[],
                    parallel_notice: None,
                    remaining: None,
                    phase: &Phase::Locate,
                    guidance: None,
                    completion_gate_notice: None,
                    continuation: None,
                    todo_packet: None,
                    effective_context_tokens: 16_000,
                    plan_mode: false,
                    reported_warnings: &mut reported,
                },
                &OutputAllowance::new(512),
                &mut |event| events.push(event),
            )
            .await
            .unwrap();

        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::AutoCompact { .. })),
            "expected automatic compaction checkpoint to run"
        );
        // The compacted active window has no stripped-reasoning assistant
        // message, so the rebuilt RuntimeBlock must not carry the stale notice.
        assert!(
            !prepared.messages.iter().any(|message| {
                message
                    .content
                    .as_deref()
                    .is_some_and(|text| text.contains(REASONING_DROPPED_NOTICE))
            }),
            "stale pre-compaction reasoning notice persisted in prepared request"
        );
    }

    #[tokio::test]
    async fn checkpoint_ok_false_preserves_mask_watermark_and_defers_retry() {
        use builder_core::domain::{
            execution::{ExecutionRepository, ToolOutcome},
            protocol::{Function, ToolCall},
            session::SessionStateRepository,
        };

        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let session = store
            .create("ok-false", "local", workspace.root(), "You are Buildog.")
            .unwrap();

        // Omit any `is_from_user` message so `checkpoint_context` deterministically
        // returns `Ok(false)`, while 6 tool rounds with an aged bulky shell log
        // (`c1`) trigger `mask_watermark` pinning and leave the request above
        // `compact_at_percent` (45%) while still fitting the 20k window.
        let mut outcomes = HashMap::new();
        for idx in 1..=6 {
            let id = format!("c{idx}");
            let mut call = Message::text(Role::Assistant, "");
            call.tool_calls.push(ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: Function {
                    name: "shell".into(),
                    arguments: r#"{"command":"echo log"}"#.into(),
                },
            });
            store.append(&session, &call).unwrap();
            store.claim_tool(&session, &id).unwrap();
            let body = if idx == 1 {
                format!(
                    "head\n{}MIDDLE_OF_AGED_LOG{}\ntail",
                    "x".repeat(3_000),
                    "y".repeat(3_000)
                )
            } else {
                format!("RECENT_BODY_{idx}_{}", "y".repeat(4_200))
            };
            store
                .complete_tool_with_outcome(&session, &id, &body, ToolOutcome::Succeeded)
                .unwrap();
            outcomes.insert(id, ToolOutcome::Succeeded);
        }

        let mut profile = Profile {
            tools: true,
            auto_compact: true,
            compact_at_percent: 45,
            context_tokens: Some(20_000),
            max_output_tokens: 512,
            ..Profile::default()
        };
        profile.pipeline.enabled = false;

        let agent = Agent::new(
            CompactionProvider,
            profile.clone(),
            workspace.clone(),
            session.clone(),
            ApprovalMode::Ask,
            None,
        );

        let messages = store.messages(&session).unwrap();
        let history = store.history_messages(&session).unwrap();
        let mut reported = ReportedWarnings::default();
        let mut events = Vec::new();
        let prepared = agent
            .prepare_request(
                &mut store,
                RequestContext {
                    messages,
                    history: &history,
                    outcomes: &outcomes,
                    definitions: &[],
                    parallel_notice: None,
                    remaining: None,
                    phase: &Phase::Locate,
                    guidance: None,
                    completion_gate_notice: None,
                    continuation: None,
                    todo_packet: None,
                    effective_context_tokens: 20_000,
                    plan_mode: false,
                    reported_warnings: &mut reported,
                },
                &OutputAllowance::new(512),
                &mut |e| events.push(e),
            )
            .await
            .unwrap();

        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::AutoCompact { .. })),
            "expected AutoCompact to attempt checkpoint_context"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AgentEvent::Compacted { .. })),
            "checkpoint_context should return Ok(false) on a single user turn"
        );
        // Ok(false) must NOT clear mask_watermark or re-inflate the folded message,
        // and must set `checkpoint_failed = true` so subsequent rounds don't loop.
        assert!(
            !agent.mask_watermark.lock().unwrap().is_empty(),
            "mask_watermark must be preserved on Ok(false)"
        );
        assert!(
            !store.mask_watermark(&session).unwrap().is_empty(),
            "persisted mask_watermark must remain stored on Ok(false)"
        );
        assert!(
            agent.checkpoint_failed.load(Ordering::Relaxed),
            "checkpoint_failed must be set on Ok(false) when request still fits"
        );
        let prepared_json = serde_json::to_string(&prepared.messages).unwrap();
        assert!(
            !prepared_json.contains("MIDDLE_OF_AGED_LOG"),
            "Ok(false) must keep masked messages intact instead of reloading unmasked store messages"
        );

        // A brand-new Agent (remote turn / resume / manual compact) on the same
        // session loads and replays the exact persisted mask watermark!
        let fresh_agent = Agent::new(
            CompactionProvider,
            profile,
            workspace,
            session.clone(),
            ApprovalMode::Ask,
            None,
        );
        assert!(fresh_agent.mask_watermark.lock().unwrap().is_empty());
        let messages2 = store.messages(&session).unwrap();
        let mut reported2 = ReportedWarnings::default();
        let prepared2 = fresh_agent
            .prepare_request(
                &mut store,
                RequestContext {
                    messages: messages2,
                    history: &history,
                    outcomes: &outcomes,
                    definitions: &[],
                    parallel_notice: None,
                    remaining: None,
                    phase: &Phase::Locate,
                    guidance: None,
                    completion_gate_notice: None,
                    continuation: None,
                    todo_packet: None,
                    effective_context_tokens: 20_000,
                    plan_mode: false,
                    reported_warnings: &mut reported2,
                },
                &OutputAllowance::new(512),
                &mut |_| {},
            )
            .await
            .unwrap();
        let prepared2_json = serde_json::to_string(&prepared2.messages).unwrap();
        assert!(
            !prepared2_json.contains("MIDDLE_OF_AGED_LOG"),
            "fresh Agent must replay persisted mask_watermark from SQLite"
        );
        assert_eq!(
            fresh_agent.mask_watermark.lock().unwrap().to_map(),
            agent.mask_watermark.lock().unwrap().to_map()
        );
    }
}
