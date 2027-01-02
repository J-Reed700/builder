//! Agent and model event dispatch for [`Renderer`].
use super::{
    Renderer, SubagentStatus,
    format::{
        Retries, compacted_line, output_limit_line, over_target_line, short_duration, short_reason,
        summary_stage, token_count,
    },
    progress::SUMMARIZING,
    tool_row::ReadEntry,
};
use crate::presentation::{context_trimmed_line, retry_line};
use crate::terminal::ui::{
    compact_count,
    format::{is_read_only_tool, tool_label},
    paragraph, print_todo_changes, safe, theme,
};
use builder_app::agent::{AgentEvent, SummaryStage};
use builder_core::domain::protocol::Usage;
use builder_provider::{Activity, Event};

/// Maximum tail length kept for the live thinking preview buffer.
const THINKING_PREVIEW_CAP: usize = 180;
/// The smallest share of the context a trim must free to be worth a line.
const MIN_TRIM_PERCENT: usize = 5;

impl Renderer {
    pub fn event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Model(event) => self.model_event(event),
            // Auxiliary calls (compaction fragments, user memory) are already
            // recorded in the session ledger and must never pollute turn
            // telemetry or the main context meter.
            AgentEvent::AuxiliaryUsage { .. } | AgentEvent::ContextUpdated(_) => {}
            // A main request is starting, so any compaction before it is over,
            // including one that failed or was cancelled without `Compacted`.
            AgentEvent::PromptSize { tokens } => {
                self.compacting = false;
                self.prompt_tokens = tokens;
            }
            AgentEvent::AutoCompact {
                conversation,
                images,
                overhead,
                reserved,
                threshold,
                context_tokens,
            } => self.handle_auto_compact(
                conversation,
                images,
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
                self.collapse_thinking();
                self.flush_read_group();
                self.finish_stream();
                self.clear_spinner();
                eprintln!(
                    "\n{}",
                    paragraph("  ", "  ", &over_target_line(size, limit), theme::warning)
                );
            }
            AgentEvent::MemoryNotice(note) => {
                self.collapse_thinking();
                self.flush_read_group();
                self.finish_stream();
                self.clear_spinner();
                eprintln!("\n{}", paragraph("  ", "  ", &note, str::to_owned));
            }
            AgentEvent::ModelLoading { model } => {
                self.suspend();
                let message = format!("Loading {}", safe(&model));
                if self.animated {
                    self.start_spinner(message, false);
                } else {
                    eprintln!("  {message}…");
                }
            }
            AgentEvent::ExplorationRecovery { calls } => {
                self.collapse_thinking();
                self.flush_read_group();
                self.finish_stream();
                self.clear_spinner();
                eprintln!(
                    "\n  {}",
                    theme::muted(&format!("Recovering after {calls} failed calls"))
                );
            }
            AgentEvent::OutputRecovery { budget, compacting } => {
                self.handle_output_recovery(budget, compacting)
            }
            AgentEvent::RepetitionNotice { name, count, limit } => {
                self.collapse_thinking();
                self.flush_read_group();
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
                model,
                actions,
                round,
                reporting,
                context_used,
                context_window,
                total_tokens,
                elapsed_ms,
                activity,
                ..
            } => self.handle_subagent_progress(
                call_id,
                SubagentStatus {
                    description,
                    model,
                    actions,
                    round,
                    reporting,
                    context_used,
                    context_window,
                    total_tokens,
                    elapsed_ms,
                    activity,
                },
            ),
            AgentEvent::SubagentNotice(message) => {
                self.collapse_thinking();
                self.flush_read_group();
                self.finish_stream();
                self.clear_spinner();
                eprintln!("\n{}", paragraph("  ◐ ", "    ", &message, theme::accent));
            }
            AgentEvent::TodosUpdated(list) => self.handle_todos_updated(list),
            AgentEvent::PhaseRouted {
                profile,
                model,
                same_endpoint,
                reason,
                ..
            } => {
                self.collapse_thinking();
                self.flush_read_group();
                self.finish_stream();
                self.clear_spinner();
                // The same server needs no name; another one does.
                let place = if same_endpoint {
                    String::new()
                } else {
                    format!(" on {profile}")
                };
                eprintln!(
                    "\n{}",
                    paragraph(
                        "  ⇄ ",
                        "    ",
                        &format!("{model}{place} · {}", reason.label()),
                        theme::accent
                    )
                );
            }
            AgentEvent::WorkflowStageChanged {
                stage,
                cycle,
                max_cycles,
                detail,
            } => {
                self.collapse_thinking();
                self.flush_read_group();
                self.finish_stream();
                self.clear_spinner();
                eprintln!(
                    "\n{}",
                    paragraph(
                        "  ▸ ",
                        "    ",
                        &format!("{stage} {cycle} of {max_cycles} · {detail}"),
                        theme::accent
                    )
                );
            }
        }
    }

    pub(super) fn collapse_thinking(&mut self) {
        let Some(started) = self.thinking_started_at.take() else {
            return;
        };
        self.thinking_preview.clear();
        if !self.interactive || self.compacting || self.summary_bar {
            return;
        }
        self.thought_secs += started.elapsed().as_secs_f64();
    }

    /// Print rows that belong to the transcript while a status line may be
    /// live. Printing over the status line leaves parts of it in the
    /// scrollback, so it steps aside and redraws below them.
    pub(super) fn print_rows(&mut self, lines: &[String]) {
        self.clear_monitor_dock();
        let print = || {
            for line in lines {
                eprintln!("{line}");
            }
        };
        match &self.spinner {
            Some(spinner) => spinner.suspend(print),
            None => print(),
        }
        self.after_tool = true;
    }

    /// Say once, when the server answers, what a run of retries was about.
    fn settle_retries(&mut self) {
        let Some(retries) = self.retries.take() else {
            return;
        };
        if self.interactive {
            let line = self.fit(&retries.settled(), 6);
            self.print_rows(&[format!("    {}", theme::muted(&format!("↻ {line}")))]);
        }
    }

    pub(super) fn flush_read_group(&mut self) {
        if self.read_group.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.read_group);
        let rows = match entries.as_slice() {
            [entry] => self.tool_result_rows(
                &entry.name,
                &entry.detail,
                entry.note.as_deref(),
                false,
                entry.elapsed,
            ),
            entries => vec![self.read_group_row(entries)],
        };
        self.print_rows(&rows);
    }

    fn handle_auto_compact(
        &mut self,
        conversation: usize,
        images: usize,
        overhead: usize,
        reserved: usize,
        threshold: usize,
        context_tokens: usize,
    ) {
        self.collapse_thinking();
        self.flush_read_group();
        self.finish_stream();
        self.clear_spinner();
        let total = conversation
            .saturating_add(images)
            .saturating_add(overhead)
            .saturating_add(reserved);
        let percent = total.saturating_mul(100) / context_tokens.max(1);
        let img_part = if images > 0 {
            format!(" + {} images", token_count(images))
        } else {
            String::new()
        };
        eprintln!(
            "\n  {}",
            theme::muted(&format!(
                "Context {percent}% full · compacting ({} chat{img_part} + {} tools + {} reserve)",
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
        // A long session trims a little before almost every request.
        if before.saturating_sub(after) * 100 < before * MIN_TRIM_PERCENT {
            return;
        }
        self.collapse_thinking();
        self.flush_read_group();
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
        self.collapse_thinking();
        self.flush_read_group();
        self.finish_stream();
        self.clear_spinner();
        self.compacting = true;
        eprintln!(
            "\n  {}",
            theme::muted(&format!("Summarizing {}", token_count(before)))
        );
        let _ = context_tokens;
    }

    fn handle_compacted(&mut self, before: usize, after: usize, context_tokens: usize) {
        self.settle_retries();
        self.clear_spinner();
        self.compacting = false;
        eprintln!("\n  {}", theme::success(&compacted_line(before, after)));
        let _ = context_tokens;
    }

    fn handle_compaction_progress(&mut self, fraction: f64, fragment: usize, stage: SummaryStage) {
        if !self.animated {
            return;
        }
        if !self.summary_bar {
            self.clear_spinner();
            self.start_summary_bar();
        }
        let pct = (fraction.clamp(0.0, 1.0) * 100.0).round() as u8;
        self.osc_progress.set_normal(pct);
        if let Some(bar) = &self.spinner {
            bar.set_position((fraction.clamp(0.0, 1.0) * 1000.0) as u64);
            bar.set_message(summary_stage(fragment, stage));
        }
    }

    fn handle_output_recovery(&mut self, budget: usize, compacting: bool) {
        self.collapse_thinking();
        self.flush_read_group();
        self.finish_stream();
        self.clear_spinner();
        let operation = if compacting { "Summary" } else { "Response" };
        eprintln!(
            "\n  {}",
            theme::warning(&output_limit_line(operation, budget))
        );
    }

    fn handle_tool_started(&mut self, name: String, detail: String) {
        self.collapse_thinking();
        self.settle_retries();
        self.finish_stream();
        self.clear_spinner();
        if self.sync_session_monitor && is_monitored_tool(&name) {
            super::subagent_dock::record_tool_started(&name, &detail);
        }
        if self.interactive {
            if self.started {
                println!();
                self.started = false;
                self.markdown.reset();
            }
            if !is_read_only_tool(&name) {
                self.flush_read_group();
            }
            if self.running.is_empty() {
                self.tool_started_at = Some(std::time::Instant::now());
                self.tool_batch_id = self.tool_batch_id.wrapping_add(1);
                self.batch_elapsed = None;
            }
            // A question is about to wait on this terminal; a spinner would
            // draw over it.
            let asks = name == "ask_user";
            self.running.push((name, detail));
            if !asks {
                self.start_running_spinner();
            }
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
        let parallel = !self.running.is_empty();
        let wall_ms = (elapsed * 1000.0).round() as u64;
        if self.sync_session_timeline {
            crate::terminal::ui::timeline::record_session_entry(
                self.tool_batch_id,
                crate::terminal::ui::timeline::TimelineEntry {
                    name: name.clone(),
                    detail: detail.clone(),
                    note: note.clone(),
                    failed,
                    elapsed_ms: wall_ms,
                },
                wall_ms,
                parallel,
            );
        }
        let monitored = is_monitored_tool(&name);
        if self.sync_session_monitor && monitored {
            super::subagent_dock::record_tool_finished(
                &name,
                &detail,
                note.as_deref(),
                failed,
                wall_ms,
            );
        }
        if failed {
            self.osc_progress.set_error(None);
        }
        if self.running.is_empty() {
            self.tool_started_at = None;
            self.subagents.clear();
        }
        // A recorded todo list is shown as its board instead.
        // In interactive dock mode, subagent and research runs live in the
        // dedicated monitor tray below chat rather than static scrollback rows.
        if monitored && self.sync_session_monitor {
            if failed {
                let rows = self.tool_result_rows(&name, &detail, note.as_deref(), true, elapsed);
                self.print_rows(&rows);
            }
        } else if failed || name != builder_core::domain::todo::TOOL {
            if !failed && is_read_only_tool(&name) {
                self.read_group.push(ReadEntry {
                    name,
                    detail,
                    note,
                    elapsed,
                    batch_id: self.tool_batch_id,
                });
            } else {
                self.flush_read_group();
                // Calls that ran together end together: one row says how long.
                let shown = self.batch_elapsed.replace(elapsed);
                let elapsed = match shown {
                    Some(shown) if elapsed - shown < 1.0 => 0.0,
                    _ => elapsed,
                };
                let rows = self.tool_result_rows(&name, &detail, note.as_deref(), failed, elapsed);
                let is_shell = matches!(name.as_str(), "shell" | "shell_bg" | "shell_logs");
                if is_shell && self.osc_133 {
                    let exit_code = if failed {
                        note.as_deref()
                            .and_then(|n| n.lines().next())
                            .and_then(|l| l.strip_prefix("exit "))
                            .and_then(|c| c.trim().parse::<i32>().ok())
                            .or(Some(1))
                    } else {
                        Some(0)
                    };
                    super::emit_osc_133_stderr(super::OSC_133_COMMAND_EXECUTED, true);
                    self.print_rows(&rows);
                    let done = super::format_osc_133_finished(exit_code);
                    super::emit_osc_133_stderr(&done, true);
                } else {
                    self.print_rows(&rows);
                }
            }
        }
        // The rest of a parallel group, often slow subagents, keeps
        // a live status line.
        if !self.running.is_empty() {
            self.start_running_spinner();
        } else if self.sync_session_monitor && monitored {
            self.draw_monitor_dock();
        }
    }

    fn handle_subagent_progress(&mut self, call_id: String, status: SubagentStatus) {
        let live = status.activity.is_live();
        if self.sync_session_monitor {
            let activity = crate::presentation::subagent_activity(&status.activity);
            let slot_wait = match status.activity {
                builder_app::agent::SubagentActivity::WaitingForSlot {
                    in_use,
                    limit,
                    queue_position,
                } => Some((in_use, limit, queue_position)),
                _ => None,
            };
            super::subagent_dock::record_subagent_progress(
                super::subagent_dock::SubagentProgressInput {
                    call_id: &call_id,
                    description: &status.description,
                    model: &status.model,
                    activity: &activity,
                    actions: status.actions,
                    round: status.round,
                    reporting: status.reporting,
                    context_used: status.context_used,
                    context_window: status.context_window,
                    total_tokens: status.total_tokens,
                    elapsed_ms: status.elapsed_ms,
                    waiting_approval: false,
                    slot_wait,
                },
            );
            self.draw_monitor_dock();
        }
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
            self.collapse_thinking();
            self.flush_read_group();
            self.finish_stream();
            self.clear_spinner();
            print_todo_changes(self.todos.as_ref(), &list);
            self.todos = Some(list);
        }
    }

    pub(super) fn model_event(&mut self, event: Event) {
        match event {
            // Raw prompt bytes are superseded by the agent's calibrated `PromptSize`.
            Event::Prompt { .. } => {}
            Event::Usage(usage) => self.handle_usage(usage),
            Event::PromptProgress { processed, total } => {
                self.handle_prompt_progress(processed, total);
            }
            Event::Activity(activity) => self.handle_model_activity(activity),
            Event::Attempt { number, maximum } => self.handle_model_attempt(number, maximum),
            Event::Delta(text) => self.handle_model_delta(&text),
            Event::Reasoning(chunk) => self.handle_reasoning(&chunk),
            Event::ToolProgress { name, calls, bytes } => {
                self.handle_tool_progress(&name, calls, bytes);
            }
            Event::Retry { delay_ms, reason } => self.handle_model_retry(delay_ms, &reason),
        }
    }

    fn handle_usage(&mut self, usage: Usage) {
        let eff = usage.effective();
        if let Some(prompt) = eff.prompt_tokens {
            self.turn_input_tokens = self.turn_input_tokens.saturating_add(prompt);
        }
        if let Some(completion) = eff.completion_tokens {
            self.turn_output_tokens = self.turn_output_tokens.saturating_add(completion);
        }
        if let Some(cached) = eff.cached_tokens {
            self.turn_cached_tokens = self.turn_cached_tokens.saturating_add(cached);
        }
        if let Some(tps) = eff.predicted_per_second {
            self.last_tok_per_sec = Some(tps);
        } else if let (Some(completion), Some(started)) =
            (eff.completion_tokens, self.stream_started_at)
        {
            let secs = started.elapsed().as_secs_f64();
            if completion > 0 && secs >= 0.05 {
                self.last_tok_per_sec = Some(completion as f64 / secs);
            }
        }
    }

    fn handle_reasoning(&mut self, chunk: &str) {
        self.record_model_activity();
        if !self.interactive || self.compacting || self.summary_bar {
            return;
        }
        self.settle_retries();
        if self.thinking_started_at.is_none() {
            self.thinking_started_at = Some(std::time::Instant::now());
        }
        append_thinking_preview(&mut self.thinking_preview, chunk);
        if let Some(spinner) = &self.spinner {
            let plain_msg = if self.thinking_preview.is_empty() {
                "Thinking".to_owned()
            } else {
                format!("Thinking · {}", self.thinking_preview)
            };
            let fitted = self.spinner_fit(&plain_msg);
            if let Some(preview) = fitted.strip_prefix("Thinking · ") {
                spinner.set_message(format!("Thinking · {}", theme::italic_dim(preview)));
            } else {
                spinner.set_message(fitted);
            }
        }
    }

    fn handle_prompt_progress(&mut self, processed: u64, total: u64) {
        self.record_model_activity();
        if self.interactive && !self.compacting && total > 0 {
            let pct = ((processed.saturating_mul(100)) / total).min(100) as u8;
            self.osc_progress.set_normal(pct);
        }
        if !self.compacting
            && let Some(spinner) = &self.spinner
        {
            spinner.set_message(self.fit(
                &format!(
                    "Reading {} of {} prompt tokens",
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
        if matches!(activity, Activity::PreparingTools) {
            self.collapse_thinking();
        }
        let size = self.prompt_size();
        if let Some(spinner) = &self.spinner {
            let message = if self.compacting {
                SUMMARIZING.to_owned()
            } else {
                match activity {
                    Activity::Connected => format!("Waiting on {size}"),
                    Activity::Thinking => "Thinking".to_owned(),
                    Activity::PreparingTools => "Preparing actions".to_owned(),
                }
            };
            spinner.set_message(self.spinner_fit(&message));
        }
    }

    fn handle_model_attempt(&mut self, number: u32, maximum: u32) {
        self.collapse_thinking();
        self.finish_stream();
        self.started = false;
        self.stream_started_at = Some(std::time::Instant::now());
        self.markdown.reset();
        self.pending.reset();
        // The summarization bar stays in place across fragment requests.
        if self.interactive && self.summary_bar {
            return;
        }
        if self.interactive {
            self.clear_spinner();
            if !self.heading_printed {
                self.flush_read_group();
                // The heading begins with a blank line of its own.
                self.after_tool = false;
                let rule_len = (console::Term::stderr().size().1 as usize)
                    .saturating_sub(16)
                    .clamp(12, 64);
                eprintln!(
                    "\n  {} {}",
                    theme::accent("◆ Buildog"),
                    theme::border(&"─".repeat(rule_len))
                );
                self.heading_printed = true;
            }
            // Summary fragment requests have no `PromptSize` event, so
            // the main request's size would be stale here.
            let message = if self.compacting {
                SUMMARIZING.to_owned()
            } else if number > 1 {
                format!("Sending {} · try {number} of {maximum}", self.prompt_size())
            } else {
                format!("Sending {}", self.prompt_size())
            };
            self.start_spinner(message, true);
        }
    }

    fn handle_model_delta(&mut self, text: &str) {
        // Headless stdout receives only the final committed response.
        if self.interactive {
            self.collapse_thinking();
            self.flush_read_group();
            self.settle_retries();
            self.clear_spinner();
            if self.stream_started_at.is_none() {
                self.stream_started_at = Some(std::time::Instant::now());
            }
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
        self.collapse_thinking();
        self.settle_retries();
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
            "Preparing {action}{batch} · {} chars",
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
        self.collapse_thinking();
        self.flush_read_group();
        self.finish_stream();
        self.clear_spinner();
        if !self.interactive {
            eprintln!("  {}", retry_line(reason, delay_ms));
            return;
        }
        self.osc_progress.set_error(None);
        if std::mem::take(&mut self.started) {
            // Part of this reply is on screen and the next try writes it anew.
            println!();
            self.markdown.reset();
            self.print_rows(&[format!(
                "    {}",
                theme::warning("↻ Reply cut off · starting it again")
            )]);
        }
        let retries = self.retries.get_or_insert_with(Retries::new);
        retries.count += 1;
        retries.reason = short_reason(&safe(reason));
        let message = format!(
            "Retrying in {} · {}",
            short_duration(delay_ms as f64 / 1000.0),
            retries.reason
        );
        self.start_spinner(message, false);
    }
}

/// Append a sanitized single-line reasoning fragment while keeping the preview
/// buffer bounded to its trailing [`THINKING_PREVIEW_CAP`] bytes on a char boundary.
pub(super) fn append_thinking_preview(buf: &mut String, chunk: &str) {
    let clean = safe(chunk);
    let mut prev_space = buf.ends_with(' ') || buf.is_empty();
    for ch in clean.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                buf.push(' ');
                prev_space = true;
            }
        } else {
            buf.push(ch);
            prev_space = false;
        }
    }
    if buf.len() > THINKING_PREVIEW_CAP {
        let mut cut = buf.len() - THINKING_PREVIEW_CAP;
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
        let trimmed = buf.trim_start().to_owned();
        *buf = trimmed;
    }
}

fn is_monitored_tool(name: &str) -> bool {
    name == builder_tools::SUBAGENT_TOOL || name == super::subagent_dock::RESEARCH_TOOL
}
