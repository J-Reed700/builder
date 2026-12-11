//! How far a summary has got, for the progress bar.

use crate::agent::{AgentEvent, SummaryStage};
use builder_provider::Event;

/// The size a handoff is expected to reach, in bytes. Models keep well below
/// the ceiling they are given, so measuring against that ceiling leaves the bar
/// finishing at a fraction of its width. Handoffs compress a fragment by roughly
/// thirty times; once a fragment of this run has been summarized, its measured
/// size replaces the estimate for the fragments that follow.
pub(super) fn expected_handoff(
    fragment_bytes: usize,
    ceiling: usize,
    measured: Option<usize>,
) -> usize {
    measured
        .unwrap_or(fragment_bytes / 32)
        .clamp(512, ceiling.max(512))
}

/// Where one fragment sits in the whole summarization, by transcript bytes.
pub(super) struct SummaryProgress {
    pub(super) done: usize,
    pub(super) share: usize,
    pub(super) total: usize,
    pub(super) fragment: usize,
}

impl SummaryProgress {
    /// Reading a reported prompt counts for most of a fragment on local
    /// servers; writing is measured against the expected handoff size and
    /// never claims the fragment finished before the result is validated.
    pub(super) fn event(&self, stage: SummaryStage, prefill_reported: bool) -> AgentEvent {
        let reading = if prefill_reported { 0.6 } else { 0.0 };
        let within = match stage {
            SummaryStage::Waiting => 0.0,
            SummaryStage::Reading { processed, total } => {
                reading * processed as f64 / total.max(1) as f64
            }
            SummaryStage::Writing {
                summary_bytes,
                reasoning_bytes,
                expected,
            } => {
                // Hidden reasoning precedes the handoff, so it advances the
                // estimate, but far more slowly than handoff text does.
                let written = summary_bytes as f64 + reasoning_bytes as f64 / 4.0;
                reading + (1.0 - reading) * (written / expected.max(1) as f64).min(1.0)
            }
        };
        let total = self.total.max(1) as f64;
        AgentEvent::CompactionProgress {
            fraction: ((self.done as f64 + self.share as f64 * within.min(0.97)) / total).min(0.99),
            fragment: self.fragment,
            stage,
        }
    }
}

/// The stage a summary is in after `event`. Bytes accumulate across the
/// events of one attempt; a provider retry replays the request from the start
/// and discards what the failed attempt streamed, so a new attempt resets the
/// stage, or the bar would count the same handoff twice.
pub(super) fn next_stage(stage: SummaryStage, event: &Event, expected: usize) -> SummaryStage {
    match event {
        Event::Attempt { .. } => SummaryStage::Waiting,
        Event::PromptProgress { processed, total } => SummaryStage::Reading {
            processed: *processed,
            total: *total,
        },
        Event::Delta(text) | Event::Reasoning(text) => {
            let (mut summary_bytes, mut reasoning_bytes) = match stage {
                SummaryStage::Writing {
                    summary_bytes,
                    reasoning_bytes,
                    ..
                } => (summary_bytes, reasoning_bytes),
                _ => (0, 0),
            };
            if matches!(event, Event::Delta(_)) {
                summary_bytes += text.len();
            } else {
                reasoning_bytes += text.len();
            }
            SummaryStage::Writing {
                summary_bytes,
                reasoning_bytes,
                expected,
            }
        }
        _ => stage,
    }
}
