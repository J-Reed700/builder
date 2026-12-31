//! Progress folding for subagent runtime events.

use super::spec::PROGRESS_INTERVAL;
use crate::agent::{AgentEvent, SubagentActivity};
use builder_provider::{Activity, Event};
use std::{mem::Discriminant, time::Instant};

/// Folds a child's runtime events into what the parent shows: its current
/// activity, rounds and finished actions. A local model can spend minutes
/// reading a prompt or summarizing context between two tool calls, so those
/// phases are reported too. Requests made while the child compacts its own
/// context count as compaction, not as rounds.
pub(crate) struct Progress {
    pub(crate) actions: usize,
    pub(crate) rounds: usize,
    pub(crate) context_used: usize,
    pub(crate) total_tokens: u64,
    seen_context_updated: bool,
    compacting: Option<f64>,
    last: Option<(Discriminant<SubagentActivity>, Instant)>,
}

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

impl Progress {
    pub(crate) fn new() -> Self {
        Self {
            actions: 0,
            rounds: 0,
            context_used: 0,
            total_tokens: 0,
            seen_context_updated: false,
            compacting: None,
            last: None,
        }
    }

    pub(crate) fn observe(&mut self, event: AgentEvent, now: Instant) -> Option<SubagentActivity> {
        let activity = match event {
            AgentEvent::ContextUpdated(accounting) => {
                self.seen_context_updated = true;
                self.context_used = accounting.budget_used();
                return None;
            }
            AgentEvent::PromptSize { tokens } => {
                if !self.seen_context_updated {
                    self.context_used = tokens;
                }
                return None;
            }
            AgentEvent::ToolFinished { name, detail, .. } => {
                self.actions += 1;
                SubagentActivity::Tool { name, detail }
            }
            AgentEvent::AutoCompact { .. } | AgentEvent::Compacting { .. } => {
                SubagentActivity::Compacting {
                    fraction: *self.compacting.get_or_insert(0.0),
                }
            }
            AgentEvent::CompactionProgress { fraction, .. } => {
                self.compacting = Some(fraction);
                SubagentActivity::Compacting { fraction }
            }
            AgentEvent::Compacted { .. } => {
                self.compacting = None;
                return None;
            }
            AgentEvent::Model(event) => match (self.compacting, event) {
                (Some(fraction), _) => SubagentActivity::Compacting { fraction },
                (None, Event::Attempt { number, .. }) => {
                    if number == 1 {
                        self.rounds += 1;
                    }
                    SubagentActivity::Waiting
                }
                (
                    None,
                    Event::Prompt { .. }
                    | Event::Activity(Activity::Connected)
                    | Event::Retry { .. },
                ) => SubagentActivity::Waiting,
                (None, Event::PromptProgress { processed, total }) => {
                    SubagentActivity::Reading { processed, total }
                }
                (None, Event::Activity(Activity::Thinking) | Event::Reasoning(_)) => {
                    SubagentActivity::Thinking
                }
                (None, Event::Activity(Activity::PreparingTools) | Event::ToolProgress { .. }) => {
                    SubagentActivity::Preparing
                }
                (None, Event::Delta(_)) => SubagentActivity::Writing,
                (None, Event::Usage(usage)) => {
                    let eff = usage.effective();
                    self.total_tokens = self
                        .total_tokens
                        .saturating_add(eff.prompt_tokens.unwrap_or(0))
                        .saturating_add(eff.completion_tokens.unwrap_or(0));
                    return None;
                }
            },
            _ => return None,
        };
        let kind = std::mem::discriminant(&activity);
        let due = self
            .last
            .is_none_or(|(last, at)| last != kind || now.duration_since(at) >= PROGRESS_INTERVAL);
        if !due && !matches!(activity, SubagentActivity::Tool { .. }) {
            return None;
        }
        self.last = Some((kind, now));
        Some(activity)
    }
}
