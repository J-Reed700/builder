//! Agent and model event dispatch for [`Renderer`].
use super::{
    Renderer, SubagentStatus,
    format::{compacted_line, output_limit_line, over_target_line, summary_stage, token_count},
    progress::SUMMARIZING,
    tool_row::tool_label,
};
use crate::presentation::context_trimmed_line;
use crate::terminal::ui::{compact_count, print_todo_changes, safe, theme};
use builder_app::agent::{AgentEvent, SummaryStage, switch_kind};
use builder_provider::{Activity, Event};
use console::style;

impl Renderer {
    pub fn event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Model(event) => self.model_event(event),
            // A main request is starting, so any compaction before it is over,
            // including one that failed or was cancelled without `Compacted`.
            AgentEvent::PromptSize { tokens } => {
                self.compacting = false;
                self.prompt_tokens = tokens;
            }
            AgentEvent::AutoCompact {
                conversation,
                overhead,
                reserved,
                threshold,
                context_tokens,
            } => self.handle_auto_compact(
                conversation,
                overhead,
                reserved,
                threshold,
                context_tokens,
            ),
            AgentEvent::ContextTrimmed {
                before,
                after,
                superseded_reads,
                folded_outputs,
            } => self.handle_context_trimmed(before, after, superseded_reads, folded_outputs),
            AgentEvent::Compacting {
                before,
                context_tokens,
            } => self.handle_compacting(before, context_tokens),
            AgentEvent::Compacted {
                before,
                after,
                context_tokens,
            } => self.handle_compacted(before, after, context_tokens),
            AgentEvent::CompactionProgress {
                fraction,
                fragment,
                stage,
            } => self.handle_compaction_progress(fraction, fragment, stage),
            AgentEvent::SummaryRecovery { size, limit } => {
                self.finish_stream();
                self.clear_spinner();
                eprintln!("\n  {}", theme::warning(&over_target_line(size, limit)));
            }
            AgentEvent::MemoryNotice(note) => {
                self.finish_stream();
                self.clear_spinner();
                eprintln!("\n  {}", safe(&note));
            }
            AgentEvent::ExplorationRecovery { calls } => {
                self.finish_stream();
                self.clear_spinner();
                eprintln!(
                    "\n  {}",
                    theme::muted(&format!("Recovering after {calls} failed calls"))
                );
            }
            AgentEvent::OutputRecovery { budget } => self.handle_output_recovery(budget),
            AgentEvent::RepetitionNotice { name, count, limit } => {
                self.finish_stream();
                self.clear_spinner();
                eprintln!(
                    "\n  {}",
                    theme::warning(&format!(
                        "↺ repeated {} {count}x · nudging model (limit {limit})",
                        tool_label(&name).to_lowercase()
                    ))
                );
            }
            AgentEvent::ToolStarted { name, detail } => self.handle_tool_started(name, detail),
            AgentEvent::ToolFinished {
                name,
                detail,
                note,
                failed,
            } => self.handle_tool_finished(name, detail, note, failed),
            AgentEvent::SubagentProgress {
                call_id,
                description,
                actions,
                round,
                reporting,
                context_used,
                context_window,
                activity,
                ..
            } => self.handle_subagent_progress(
                call_id,
                SubagentStatus {
                    description,
                    actions,
                    round,
                    reporting,
                    context_used,
                    context_window,
                    activity,
                },
            ),
            AgentEvent::SubagentNotice(message) => {
                self.finish_stream();
                self.clear_spinner();
                eprintln!("\n  {}", theme::accent(&format!("◐ {}", safe(&message))));
            }
            AgentEvent::TodosUpdated(list) => self.handle_todos_updated(list),
            AgentEvent::PhaseRouted {
                phase,
                profile,
                model,
                same_endpoint,
                reason,
            } => {
                self.finish_stream();
                self.clear_spinner();
                let swap_note = switch_kind(same_endpoint);
                let (phase, reason) = (phase.label(), reason.label());
                eprintln!(
                    "\n  {}",
                    theme::accent(&format!(
                        "⇄ routing [{phase}] → {} · {} ({swap_note}; {reason})",
                        safe(&profile),
                        safe(&model)
                    ))
                );
            }
            AgentEvent::WorkflowStageChanged {
                stage,
                cycle,
                max_cycles,
                detail,
            } => {
                self.finish_stream();
                self.clear_spinner();
                eprintln!(
                    "\n  {}",
                    theme::accent(&format!(
                        "▸ workflow [{stage} {cycle}/{max_cycles}] · {}",
                        safe(&detail)
                    ))
                );
            }
        }
    }

    fn handle_auto_compact(
        &mut self,
        conversation: usize,
        overhead: usize,
        reserved: usize,
        threshold: usize,
        context_tokens: usize,
    ) {
        self.finish_stream();
        self.clear_spinner();
        let total = conversation + overhead + reserved;
        let percent = total * 100 / context_tokens.max(1);
        eprintln!(
            "\n  {}",
            theme::muted(&format!(
                "Context {percent}% full · compacting ({} chat + {} tools + {} reserve)",
                token_count(conversation),
                token_count(overhead),
                token_count(reserved)
            ))
        );
        debug_assert!(total >= threshold);
    }

    fn handle_context_trimmed(
        &mut self,
        before: usize,
        after: usize,
        superseded_reads: usize,
        folded_outputs: usize,
    ) {
        self.finish_stream();
        self.clear_spinner();
        eprintln!(
            "\n  {}",
            theme::muted(&context_trimmed_line(
                before,
                after,
                superseded_reads,
                folded_outputs
            ))
        );
    }

    fn handle_compacting(&mut self, before: usize, context_tokens: usize) {
        self.finish_stream();
        self.clear_spinner();
        self.compacting = true;
        eprintln!(
            "\n  {}",
            theme::muted(&format!(
                "Summarizing {} · ctrl+c cancel",
                token_count(before)
            ))
        );
        let _ = context_tokens;
    }

    fn handle_compacted(&mut self, before: usize, after: usize, context_tokens: usize) {
        self.clear_spinner();
        self.compacting = false;
        eprintln!("\n  {}", theme::success(&compacted_line(before, after)));
        let _ = context_tokens;
    }

    fn handle_compaction_progress(&mut self, fraction: f64, fragment: usize, stage: SummaryStage) {
        if !self.interactive {
            return;
        }
        if !self.summary_bar {
            self.clear_spinner();
            self.start_summary_bar();
        }
        if let Some(bar) = &self.spinner {
            bar.set_position((fraction.clamp(0.0, 1.0) * 1000.0) as u64);
            bar.set_message(summary_stage(fragment, stage));
        }
    }

    fn handle_output_recovery(&mut self, budget: usize) {
        self.finish_stream();
        self.clear_spinner();
        let operation = if self.compacting {
            "Summary"
        } else {
            "Response"
        };
        eprintln!(
            "\n  {}",
            theme::warning(&output_limit_line(operation, budget))
        );
    }

    fn handle_tool_started(&mut self, name: String, detail: String) {
        self.finish_stream();
        self.clear_spinner();
        if self.interactive {
            if self.started {
                println!();
                self.started = false;
                self.markdown.reset();
            }
            if self.running.is_empty() {
                self.tool_started_at = Some(std::time::Instant::now());
            }
            self.running.push((name, detail));
            self.start_running_spinner();
        }
    }

    fn handle_tool_finished(
        &mut self,
        name: String,
        detail: String,
        note: Option<String>,
        failed: bool,
    ) {
        if !self.interactive {
            return;
        }
        self.clear_spinner();
        self.tools += 1;
        if let Some(index) = self.running.iter().position(|(n, _)| *n == name) {
            self.running.remove(index);
        }
        // Every row of a parallel group reports the group's time.
        let elapsed = self
            .tool_started_at
            .map_or(0.0, |time| time.elapsed().as_secs_f64());
        if self.running.is_empty() {
            self.tool_started_at = None;
            self.subagents.clear();
        }
        // A recorded todo list is shown as its board instead.
        if failed || name != builder_core::domain::todo::TOOL {
            self.print_tool_result(&name, &detail, note.as_deref(), failed, elapsed);
            self.after_tool = true;
        }
        // The rest of a parallel group, often slow subagents, keeps
        // a live status line.
        if !self.running.is_empty() {
            self.start_running_spinner();
        }
    }

    fn handle_subagent_progress(&mut self, call_id: String, status: SubagentStatus) {
        let live = status.activity.is_live();
        self.subagents.insert(call_id, status);
        if live {
            self.record_model_activity();
        }
        let message = self.running_message();
        if let Some(spinner) = &self.spinner {
            spinner.set_message(self.spinner_fit(&message));
        }
    }

    fn handle_todos_updated(&mut self, list: builder_core::domain::todo::List) {
        if self.interactive {
            self.finish_stream();
            self.clear_spinner();
            print_todo_changes(self.todos.as_ref(), &list);
            self.todos = Some(list);
        }
    }

    pub(super) fn model_event(&mut self, event: Event) {
        match event {
            // Raw sizes: the agent's `PromptSize` event carries the
            // calibrated one.
            Event::Prompt { .. } | Event::Usage(_) => {}
            Event::PromptProgress { processed, total } => {
                self.handle_prompt_progress(processed, total);
            }
            Event::Activity(activity) => self.handle_model_activity(activity),
            Event::Attempt { number, maximum } => self.handle_model_attempt(number, maximum),
            Event::Delta(text) => self.handle_model_delta(&text),
            // Reasoning stays out of the terminal; the spinner already says the
            // model is thinking, and the transcript keeps it for remote viewers.
            Event::Reasoning(_) => self.record_model_activity(),
            Event::ToolProgress { name, calls, bytes } => {
                self.handle_tool_progress(&name, calls, bytes);
            }
            Event::Retry { delay_ms, reason } => self.handle_model_retry(delay_ms, &reason),
        }
    }

    fn handle_prompt_progress(&mut self, processed: u64, total: u64) {
        self.record_model_activity();
        if !self.compacting
            && let Some(spinner) = &self.spinner
        {
            spinner.set_message(self.fit(
                &format!(
                    "Reading {} of {} prompt tokens · ctrl+c cancel",
                    compact_count(processed),
                    compact_count(total)
                ),
                14,
            ));
        }
    }

    fn handle_model_activity(&mut self, activity: Activity) {
        if !matches!(activity, Activity::Connected) {
            self.record_model_activity();
        }
        if self.summary_bar {
            return;
        }
        let size = self.prompt_size();
        if let Some(spinner) = &self.spinner {
            let message = if self.compacting {
                SUMMARIZING.to_owned()
            } else {
                match activity {
                    Activity::Connected => format!("Waiting on {size} · ctrl+c cancel"),
                    Activity::Thinking => "Thinking · ctrl+c cancel".to_owned(),
                    Activity::PreparingTools => "Preparing actions · ctrl+c cancel".to_owned(),
                }
            };
            spinner.set_message(self.spinner_fit(&message));
        }
    }

    fn handle_model_attempt(&mut self, number: u32, maximum: u32) {
        self.finish_stream();
        self.started = false;
        self.markdown.reset();
        self.pending.reset();
        // The summarization bar stays in place across fragment requests.
        if self.interactive && self.summary_bar {
            return;
        }
        if self.interactive {
            self.clear_spinner();
            if !self.heading_printed || number > 1 {
                // The heading begins with a blank line of its own.
                self.after_tool = false;
                eprintln!(
                    "\n  {}",
                    theme::accent(&if number == 1 {
                        "Builder".to_owned()
                    } else {
                        format!("Builder · attempt {number}/{maximum}")
                    })
                );
                self.heading_printed = true;
            }
            // Summary fragment requests have no `PromptSize` event, so
            // the main request's size would be stale here.
            let message = if self.compacting {
                SUMMARIZING.to_owned()
            } else {
                format!("Sending {} · ctrl+c cancel", self.prompt_size())
            };
            self.start_spinner(message, true);
        }
    }

    fn handle_model_delta(&mut self, text: &str) {
        // Headless stdout receives only the final committed response.
        if self.interactive {
            self.clear_spinner();
            self.bytes += text.len();
            self.pending.push(text);
            if self.pending.len() >= 8192 {
                self.flush();
            }
        }
    }

    fn handle_tool_progress(&mut self, name: &str, calls: usize, bytes: usize) {
        if !self.interactive || self.compacting || self.summary_bar {
            return;
        }
        let action = if name.is_empty() {
            "an action".to_owned()
        } else {
            tool_label(name)
        };
        let batch = if calls > 1 {
            format!(" (action {calls})")
        } else {
            String::new()
        };
        let message = format!(
            "Preparing {action}{batch} · {} chars written · ctrl+c cancel",
            compact_count(bytes as u64)
        );
        if self.spinner.is_none() {
            // Streamed prose cleared the spinner. A large edit can take
            // minutes to generate, so show that the response continues.
            self.finish_stream();
            if self.started {
                println!();
                self.started = false;
                self.markdown.reset();
            }
            self.start_spinner(message, true);
        } else if let Some(spinner) = &self.spinner {
            spinner.set_message(self.spinner_fit(&message));
        }
        self.record_model_activity();
    }

    fn handle_model_retry(&mut self, delay_ms: u64, reason: &str) {
        self.finish_stream();
        self.clear_spinner();
        eprintln!("\n  {} {}", style("↻ retrying").yellow(), safe(reason));
        eprintln!(
            "  {}",
            style(format!(
                "Retry in {:.1}s · partial output discarded · conversation preserved",
                delay_ms as f64 / 1000.0
            ))
            .dim()
        );
    }
}
