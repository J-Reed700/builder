//! Build a bounded request without changing original conversation messages.
use super::{Agent, AgentEvent, estimate_history_tokens, estimate_tokens};
use anyhow::{Result, ensure};
use builder_core::{
    protocol::{Message, Role},
    research::Phase,
    store::Store,
};
use builder_provider::Provider;
use serde_json::Value;

/// Last real prompt token observation reported by the server, paired with the
/// durable history estimate at that point so later rounds can anchor on real
/// token counts rather than relying solely on `bytes / 2` estimates.
#[derive(Clone, Copy, Debug)]
pub(super) struct ObservedPrompt {
    pub history_estimate: usize,
    pub prompt_tokens: usize,
}

pub(super) struct RequestContext<'a> {
    pub messages: Vec<Message>,
    pub definitions: &'a [Value],
    pub parallel_notice: Option<&'a Message>,
    /// Rounds left under an explicit cap.
    pub remaining: Option<usize>,
    pub phase: &'a Phase,
    pub guidance: Option<Message>,
    pub continuation: Option<Message>,
    pub todo_packet: Option<Message>,
    pub observed_prompt: Option<ObservedPrompt>,
    pub effective_context_tokens: usize,
    pub plan_mode: bool,
}

impl<P: Provider> Agent<P> {
    pub(super) async fn prepare_request(
        &self,
        store: &mut Store,
        context: RequestContext<'_>,
        output_budget: usize,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(Vec<Message>, usize, usize)> {
        let RequestContext {
            mut messages,
            definitions,
            parallel_notice,
            remaining,
            phase,
            guidance,
            continuation,
            todo_packet,
            mut observed_prompt,
            effective_context_tokens,
            plan_mode,
        } = context;
        let mut memory_packet = if let Some(memory) = &self.memory {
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
        let mut code_packet = match crate::code_index::packet(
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
        let touched_paths = match store.history_messages(&self.session) {
            Ok(history) => crate::instructions::touched_paths_from_messages(&history),
            Err(_) => crate::instructions::touched_paths_from_messages(&messages),
        };
        let mut instruction_packet =
            match crate::instructions::InstructionLoader::for_workspace(self.workspace.root())
                .dynamic_packet(&touched_paths)
            {
                Ok(packet) => packet,
                Err(error) => {
                    emit(AgentEvent::MemoryNotice(format!(
                        "Dynamic workspace rules unavailable; continuing without them: {error}"
                    )));
                    None
                }
            };
        let mut skill_catalog_packet = self
            .extensions
            .as_ref()
            .and_then(|ext| ext.skill_catalog_context())
            .map(|catalog| Message::text(Role::System, catalog));
        let capacity_tokens =
            parallel_notice.map_or(0, |m| estimate_tokens(std::slice::from_ref(m)));
        let mut schemas = capacity_tokens
            + budget_notice
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + plan_notice
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + instruction_packet
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + skill_catalog_packet
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + research_packet
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + memory_packet
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + code_packet
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + continuation
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + todo_packet
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)))
            + serde_json::to_vec(definitions)?.len() / 2
            + guidance
                .as_ref()
                .map_or(0, |m| estimate_tokens(std::slice::from_ref(m)));
        // The history as it will be sent, reasoning included when it is.
        let history = |messages: &[Message]| estimate_history_tokens(messages, &self.profile);
        // Anchor on real server-reported prompt tokens when available, adding only
        // the incremental estimate for newly appended messages since that observation.
        let prompt_total = |messages: &[Message], schemas: usize, obs: Option<ObservedPrompt>| {
            let hist = history(messages);
            match obs {
                Some(o) if hist >= o.history_estimate => {
                    o.prompt_tokens.saturating_add(hist - o.history_estimate)
                }
                _ => hist + schemas,
            }
        };
        let threshold =
            effective_context_tokens * usize::from(self.profile.compact_at_percent) / 100;
        if self.profile.auto_compact
            && prompt_total(&messages, schemas, observed_prompt) + output_budget >= threshold
        {
            // Cheap, zero-LLM deterministic micro-compaction first: collapse
            // superseded file reads and fold aged bulky tool outputs in the
            // outbound projection while keeping the SQLite journal lossless.
            let tool_seqs = store.tool_result_seqs(&self.session).unwrap_or_default();
            let (micro_messages, stats) = super::compaction::micro_compact_messages_with_seqs(
                &messages,
                &tool_seqs,
                super::compaction::MICRO_COMPACT_RECENT_ROUNDS,
                super::compaction::MICRO_COMPACT_BULKY_BYTES,
            );
            if stats.changed() && stats.after_tokens < stats.before_tokens {
                messages = micro_messages;
                observed_prompt = None;
                emit(AgentEvent::MemoryNotice(format!(
                    "Micro-compacted outbound context ({} -> {} est. tokens; {} superseded read(s), {} folded aged output(s); full originals remain in history_read)",
                    stats.before_tokens,
                    stats.after_tokens,
                    stats.superseded_reads,
                    stats.folded_outputs,
                )));
            }
            if prompt_total(&messages, schemas, observed_prompt) + output_budget >= threshold {
                emit(AgentEvent::AutoCompact {
                    messages: history(&messages),
                    overhead: schemas,
                    reserved: output_budget,
                    threshold,
                    context_tokens: effective_context_tokens,
                });
                self.compact(store, emit).await?;
                messages = store.messages(&self.session)?;
                // History changed shape after compaction; wait for a fresh server usage report.
                observed_prompt = None;
            }
        }
        if prompt_total(&messages, schemas, observed_prompt) + output_budget
            > effective_context_tokens
            && let Some(packet) = code_packet.take()
        {
            schemas -= estimate_tokens(std::slice::from_ref(&packet));
            observed_prompt = None;
            emit(AgentEvent::MemoryNotice("Automatic code-index reference omitted for this request to fit the configured context budget; the index and code_search tool remain available".into()));
        }
        if prompt_total(&messages, schemas, observed_prompt) + output_budget
            > effective_context_tokens
            && let Some(packet) = memory_packet.take()
        {
            schemas -= estimate_tokens(std::slice::from_ref(&packet));
            observed_prompt = None;
            emit(AgentEvent::MemoryNotice("Memory reference omitted for this request to fit the context budget; stored notes retained".into()));
        }
        if prompt_total(&messages, schemas, observed_prompt) + output_budget
            > effective_context_tokens
            && let Some(packet) = instruction_packet.take()
        {
            schemas -= estimate_tokens(std::slice::from_ref(&packet));
            observed_prompt = None;
            emit(AgentEvent::MemoryNotice(
                "Dynamic workspace rules omitted for this request to fit the context budget".into(),
            ));
        }
        if prompt_total(&messages, schemas, observed_prompt) + output_budget
            > effective_context_tokens
            && let Some(packet) = skill_catalog_packet.take()
        {
            schemas -= estimate_tokens(std::slice::from_ref(&packet));
            observed_prompt = None;
            emit(AgentEvent::MemoryNotice(
                "Skill catalog omitted for this request to fit the context budget; read_skill remains available".into(),
            ));
        }
        let history_estimate = history(&messages);
        let estimate = prompt_total(&messages, schemas, observed_prompt);
        ensure!(
            estimate + output_budget <= effective_context_tokens,
            "Context budget reached (estimated {estimate} input + {} output / {}). History is intact. Use /compact, reduce the latest prompt, or verify context_tokens against the server's actual capacity.",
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
        let runtime_context: Vec<String> = [
            plan_notice,
            guidance,
            instruction_packet,
            skill_catalog_packet,
            code_packet,
            memory_packet,
            research_packet,
            todo_packet,
            budget_notice,
        ]
        .into_iter()
        .flatten()
        .filter_map(|message| message.content)
        .filter(|text| !text.trim().is_empty())
        .collect();
        if !runtime_context.is_empty() {
            messages.push(Message::text(
                Role::User,
                format!(
                    "{}\n\n{}",
                    super::RUNTIME_CONTEXT_HEADER,
                    runtime_context.join("\n\n")
                ),
            ));
        }
        if let Some(continuation) = continuation {
            messages.push(continuation);
        }
        Ok((messages, estimate, history_estimate))
    }
}
