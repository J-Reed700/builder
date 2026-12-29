use crate::remote::{Run, Snapshot, SnapshotUsage, locked};
use builder_app::agent::{AgentEvent, SubagentActivity};
use builder_provider::{Activity, Event};

pub(super) fn event_update(run: &Run, event: AgentEvent) {
    let mut state = locked(&run.snapshot);
    if !matches!(
        event,
        AgentEvent::Model(Event::Delta(_) | Event::Reasoning(_) | Event::Usage(_))
            | AgentEvent::CompactionProgress { .. }
            | AgentEvent::Model(Event::PromptProgress { .. } | Event::ToolProgress { .. })
    ) {
        state.transcript_version += 1;
    }
    match event {
        AgentEvent::Model(Event::Usage(usage)) => {
            state.usage = SnapshotUsage {
                prompt_tokens: usage.effective_prompt_tokens(),
                completion_tokens: usage.effective_completion_tokens(),
                cached_tokens: usage.effective_cached_tokens(),
                tok_per_sec: usage
                    .timings
                    .as_ref()
                    .and_then(|timings| timings.predicted_per_second),
            };
        }
        AgentEvent::Model(Event::Delta(text)) => {
            if state.preview.len() + text.len() <= 64 * 1024 {
                state.preview.push_str(&text);
            } else {
                state.preview_limited = true;
            }
        }
        AgentEvent::Model(Event::Reasoning(text)) => {
            if state.thinking.len() + text.len() <= 64 * 1024 {
                state.thinking.push_str(&text);
            }
        }
        AgentEvent::CompactionProgress { fraction, .. } => {
            live_line(
                &mut state,
                "Summarizing older context · ",
                format!("Summarizing older context · {:.0}%", fraction * 100.0),
            );
        }
        AgentEvent::Model(Event::PromptProgress { processed, total }) => {
            live_line(
                &mut state,
                "Reading prompt · ",
                crate::presentation::prompt_progress_line(processed, total),
            );
        }
        AgentEvent::Model(Event::ToolProgress { name, calls, bytes }) => {
            live_line(
                &mut state,
                "Preparing ",
                crate::presentation::tool_progress_line(&name, calls, bytes),
            );
        }
        AgentEvent::Model(
            event @ (Event::Prompt { .. } | Event::Attempt { .. } | Event::Retry { .. }),
        ) => {
            state.preview.clear();
            state.preview_limited = false;
            state.thinking.clear();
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
            }
        }
        event => {
            if matches!(&event, AgentEvent::Compacting { .. }) {
                state.compacting = true;
            } else if matches!(&event, AgentEvent::Compacted { .. }) {
                state.compacting = false;
            }
            let notice = match event {
                AgentEvent::ToolStarted { name, .. } => {
                    state.preview.clear();
                    state.thinking.clear();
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
                AgentEvent::AutoCompact { .. } => "Context is nearing its configured limit".into(),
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
                AgentEvent::Compacting { .. } => {
                    "Summarizing older context; originals remain saved".into()
                }
                AgentEvent::Compacted { .. } => "Context summary saved".into(),
                AgentEvent::OutputRecovery { .. } => {
                    "Retrying an incomplete response with more output room".into()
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
                AgentEvent::SubagentProgress { .. } => return,
                AgentEvent::SubagentNotice(message) => message,
                AgentEvent::TodosUpdated(list) => {
                    state.todos = Some(list);
                    return;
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
                | AgentEvent::PromptSize { .. }
                | AgentEvent::CompactionProgress { .. } => return,
            };
            let notice = if notice.len() > 2048 {
                "Activity details exceed the live display limit; inspect saved history".into()
            } else {
                notice
            };
            if state.notices.len() == 32 {
                state.notices.pop_front();
            }
            state.notices.push_back(notice);
        }
    }
}

/// One live line, replaced in place while it goes on rather than flooding the
/// log, and left alone when it would read the same.
fn live_line(state: &mut Snapshot, prefix: &str, line: String) {
    match state.notices.back() {
        Some(last) if last == &line => return,
        Some(last) if last.starts_with(prefix) => {
            state.notices.pop_back();
        }
        _ => {}
    }
    push_notice(state, line);
}

pub(super) fn push_notice(state: &mut Snapshot, notice: String) {
    if state.notices.len() == 32 {
        state.notices.pop_front();
    }
    state.notices.push_back(notice);
}
