use crate::remote::{CompactRunState, Run, Shared, Snapshot, SnapshotUsage, locked};
use builder_app::agent::{AgentEvent, SubagentActivity};
use builder_provider::{Activity, Event};

/// Incremental text change emitted as an `event: delta` SSE frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DeltaChange {
    pub(super) field: &'static str,
    pub(super) append: Option<String>,
    pub(super) reset: bool,
    pub(super) limited: bool,
}

/// Typed delta emission produced by applying one [`AgentEvent`] to a [`Run`].
#[derive(Default)]
pub(super) struct EventEmission {
    pub(super) deltas: Vec<DeltaChange>,
    pub(super) run_state: Option<CompactRunState>,
    pub(super) transcript_dirty: Option<u64>,
    pub(super) notices: Option<Vec<String>>,
}

impl EventEmission {
    pub(super) fn publish(self, shared: &Shared, session: Option<&str>, run_id: Option<&str>) {
        for delta in self.deltas {
            shared.publish_delta(
                session,
                run_id,
                delta.field,
                delta.append.as_deref(),
                delta.reset,
                delta.limited,
            );
        }
        if let Some(state) = self.run_state {
            shared.publish_run_state(state);
        }
        if let Some(version) = self.transcript_dirty {
            shared.publish_transcript_dirty(session, version);
        }
        if let Some(notices) = self.notices {
            shared.publish_notice(session, notices);
        }
    }
}

/// Only events that correspond to newly persisted durable messages or checkpoints
/// advance `transcript_version`, preventing ephemeral progress/activity events
/// from triggering browser history refetch storms.
fn changes_durable_transcript(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::ToolStarted { .. }
            | AgentEvent::ToolFinished { .. }
            | AgentEvent::Compacted { .. }
    )
}

pub(super) fn event_update(run: &Run, event: AgentEvent) -> EventEmission {
    let mut state = locked(&run.snapshot);
    let mut emission = EventEmission::default();

    if changes_durable_transcript(&event) {
        state.transcript_version += 1;
        emission.transcript_dirty = Some(state.transcript_version);
    }

    match event {
        AgentEvent::AuxiliaryUsage { .. } => {}
        AgentEvent::ContextUpdated(accounting) => {
            state.context = Some(accounting);
            emission.run_state = Some(state.compact_state());
        }
        AgentEvent::Model(Event::Usage(usage)) => {
            let eff = usage.effective();
            state.usage = SnapshotUsage {
                prompt_tokens: eff.prompt_tokens,
                completion_tokens: eff.completion_tokens,
                cached_tokens: eff.cached_tokens,
                tok_per_sec: eff.predicted_per_second,
            };
            emission.run_state = Some(state.compact_state());
        }
        AgentEvent::Model(Event::Delta(text)) => {
            if state.preview.len() + text.len() <= 64 * 1024 {
                state.preview.push_str(&text);
                if !text.is_empty() {
                    emission.deltas.push(DeltaChange {
                        field: "preview",
                        append: Some(text),
                        reset: false,
                        limited: false,
                    });
                }
            } else if !state.preview_limited {
                state.preview_limited = true;
                emission.deltas.push(DeltaChange {
                    field: "preview",
                    append: None,
                    reset: false,
                    limited: true,
                });
                emission.run_state = Some(state.compact_state());
            }
        }
        AgentEvent::Model(Event::Reasoning(text)) => {
            if state.thinking.len() + text.len() <= 64 * 1024 {
                state.thinking.push_str(&text);
                if !text.is_empty() {
                    emission.deltas.push(DeltaChange {
                        field: "thinking",
                        append: Some(text),
                        reset: false,
                        limited: false,
                    });
                }
            }
        }
        AgentEvent::CompactionProgress { fraction, .. } => {
            if live_line(
                &mut state,
                "Summarizing older context · ",
                format!("Summarizing older context · {:.0}%", fraction * 100.0),
            ) {
                emission.notices = Some(state.notices.iter().cloned().collect());
            }
        }
        AgentEvent::Model(Event::PromptProgress { processed, total }) => {
            if live_line(
                &mut state,
                "Reading prompt · ",
                crate::presentation::prompt_progress_line(processed, total),
            ) {
                emission.notices = Some(state.notices.iter().cloned().collect());
            }
        }
        AgentEvent::Model(Event::ToolProgress { name, calls, bytes }) => {
            if live_line(
                &mut state,
                "Preparing ",
                crate::presentation::tool_progress_line(&name, calls, bytes),
            ) {
                emission.notices = Some(state.notices.iter().cloned().collect());
            }
        }
        AgentEvent::Model(
            event @ (Event::Prompt { .. } | Event::Attempt { .. } | Event::Retry { .. }),
        ) => {
            let had_preview = !state.preview.is_empty() || state.preview_limited;
            let had_thinking = !state.thinking.is_empty();
            state.preview.clear();
            state.preview_limited = false;
            state.thinking.clear();
            if had_preview {
                emission.deltas.push(DeltaChange {
                    field: "preview",
                    append: None,
                    reset: true,
                    limited: false,
                });
            }
            if had_thinking {
                emission.deltas.push(DeltaChange {
                    field: "thinking",
                    append: None,
                    reset: true,
                    limited: false,
                });
            }
            // The terminal says so too: a retry, and a later attempt, are
            // things the person waiting should see.
            let line = match event {
                Event::Retry { delay_ms, reason } => Some(crate::presentation::retry_line(
                    &reason.chars().take(300).collect::<String>(),
                    delay_ms,
                )),
                Event::Attempt { number, maximum } if number > 1 => {
                    Some(crate::presentation::attempt_line(number, maximum))
                }
                _ => None,
            };
            if let Some(line) = line {
                push_notice(&mut state, line);
                emission.notices = Some(state.notices.iter().cloned().collect());
            }
        }
        event => {
            let mut state_changed = false;
            if matches!(&event, AgentEvent::Compacting { .. }) {
                state.compacting = true;
                state_changed = true;
            } else if matches!(&event, AgentEvent::Compacted { .. }) {
                state.compacting = false;
                state_changed = true;
            }
            let notice = match event {
                AgentEvent::ToolStarted { name, .. } => {
                    if !state.preview.is_empty() || state.preview_limited {
                        state.preview.clear();
                        state.preview_limited = false;
                        emission.deltas.push(DeltaChange {
                            field: "preview",
                            append: None,
                            reset: true,
                            limited: false,
                        });
                    }
                    if !state.thinking.is_empty() {
                        state.thinking.clear();
                        emission.deltas.push(DeltaChange {
                            field: "thinking",
                            append: None,
                            reset: true,
                            limited: false,
                        });
                    }
                    format!("Running {name}")
                }
                AgentEvent::ToolFinished { name, failed, .. } => format!(
                    "{name}: {}",
                    if failed {
                        "failed or denied"
                    } else {
                        "finished"
                    }
                ),
                AgentEvent::MemoryNotice(text) => text,
                AgentEvent::ModelLoading { model } => format!("Loading {model}…"),
                AgentEvent::Model(Event::Activity(activity)) => match activity {
                    Activity::Connected => "Model connected".into(),
                    Activity::Thinking => "Model is thinking".into(),
                    Activity::PreparingTools => "Model is preparing tools".into(),
                },
                AgentEvent::AutoCompact {
                    conversation,
                    images,
                    overhead,
                    reserved,
                    threshold,
                    context_tokens,
                } => {
                    let threshold_pct = threshold
                        .saturating_mul(100)
                        .saturating_add(context_tokens / 2)
                        .checked_div(context_tokens)
                        .unwrap_or(0);
                    let accounting = builder_core::domain::context::ContextAccounting {
                        conversation,
                        images,
                        overhead,
                        reserved_output: reserved,
                        window: context_tokens,
                        compact_at_percent: u8::try_from(threshold_pct.min(100)).unwrap_or(100),
                        calibrated: state.context.is_some_and(|c| c.calibrated),
                    };
                    state.context = Some(accounting);
                    state_changed = true;
                    let total = accounting.budget_used();
                    let percent = accounting.budget_percent();
                    format!(
                        "Context at {percent}% ({} / {}, auto-compact at {threshold_pct}%) · compacting older turns…",
                        compact_tokens(total),
                        compact_tokens(context_tokens),
                    )
                }
                AgentEvent::ContextTrimmed {
                    before,
                    after,
                    superseded_reads,
                    folded_outputs,
                } => crate::presentation::context_trimmed_line(
                    before,
                    after,
                    superseded_reads,
                    folded_outputs,
                ),
                AgentEvent::Compacting { before, .. } => format!(
                    "Summarizing older context ({} tokens); originals remain saved",
                    compact_tokens(before),
                ),
                AgentEvent::Compacted { before, after, .. } => format!(
                    "Compacted · {} → {} tokens",
                    compact_tokens(before),
                    compact_tokens(after),
                ),
                AgentEvent::OutputRecovery { budget, compacting } => {
                    if compacting {
                        format!(
                            "Summary hit output limit; retrying with {} tokens",
                            compact_tokens(budget)
                        )
                    } else {
                        format!(
                            "Retrying an incomplete response with {} output tokens",
                            compact_tokens(budget)
                        )
                    }
                }
                AgentEvent::SummaryRecovery { .. } => "Shortening the context summary".into(),
                AgentEvent::ExplorationRecovery { .. } => {
                    "Recovering from repeated tool failures".into()
                }
                AgentEvent::RepetitionNotice { name, .. } => {
                    format!("Repeated {name} call; checking progress")
                }
                AgentEvent::PhaseRouted {
                    phase,
                    profile,
                    model,
                    same_endpoint,
                    ..
                } => {
                    let kind = builder_app::agent::switch_kind(same_endpoint);
                    format!("Routing [{phase}] → {profile} · {model} ({kind})")
                }
                AgentEvent::WorkflowStageChanged {
                    stage,
                    cycle,
                    max_cycles,
                    detail,
                } => format!("Workflow [{stage} {cycle}/{max_cycles}] · {detail}"),
                // Finished calls only: streamed phases would push every other
                // notice out of the bounded list.
                AgentEvent::SubagentProgress {
                    description,
                    actions,
                    activity: activity @ SubagentActivity::Tool { .. },
                    ..
                } => format!(
                    "Subagent {description} · {actions} actions · {}",
                    crate::presentation::subagent_activity(&activity)
                ),
                AgentEvent::SubagentProgress { .. } => return emission,
                AgentEvent::SubagentNotice(message) => message,
                AgentEvent::TodosUpdated(list) => {
                    state.todos = Some(list);
                    emission.run_state = Some(state.compact_state());
                    return emission;
                }
                // Every model event but activity was taken above; each is
                // named so that a new one has to be placed here or there.
                AgentEvent::Model(
                    Event::Prompt { .. }
                    | Event::Attempt { .. }
                    | Event::Delta(_)
                    | Event::Reasoning(_)
                    | Event::Retry { .. }
                    | Event::PromptProgress { .. }
                    | Event::ToolProgress { .. }
                    | Event::Usage(_),
                )
                | AgentEvent::AuxiliaryUsage { .. }
                | AgentEvent::ContextUpdated(_)
                | AgentEvent::PromptSize { .. }
                | AgentEvent::CompactionProgress { .. } => return emission,
            };
            let notice = if notice.len() > 2048 {
                "Activity details exceed the live display limit; inspect saved history".into()
            } else {
                notice
            };
            push_notice(&mut state, notice);
            emission.notices = Some(state.notices.iter().cloned().collect());
            if state_changed {
                emission.run_state = Some(state.compact_state());
            }
        }
    }

    emission
}

/// One live line, replaced in place while it goes on rather than flooding the
/// log, and left alone when it would read the same. Returns `true` when modified.
fn live_line(state: &mut Snapshot, prefix: &str, line: String) -> bool {
    match state.notices.back() {
        Some(last) if last == &line => return false,
        Some(last) if last.starts_with(prefix) => {
            state.notices.pop_back();
        }
        _ => {}
    }
    push_notice(state, line);
    true
}

pub(super) fn push_notice(state: &mut Snapshot, notice: String) {
    if state.notices.len() == 32 {
        state.notices.pop_front();
    }
    state.notices.push_back(notice);
}

fn compact_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}
