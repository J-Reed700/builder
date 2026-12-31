//! Pure formatting helpers for counts, durations, and compaction notices.
use crate::terminal::ui::compact_count;
use builder_app::agent::{AgentEvent, SummaryStage};
use builder_provider::Event;

pub(super) fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

/// What a summary is doing now, beside its percentage.
pub fn summary_stage(fragment: usize, stage: SummaryStage) -> String {
    use crate::terminal::input::buffer::size;
    let part = if fragment > 1 {
        format!("part {fragment} · ")
    } else {
        String::new()
    };
    let detail = match stage {
        SummaryStage::Waiting => "waiting for the model".to_owned(),
        SummaryStage::Reading { processed, total } => format!(
            "reading {} of {} prompt tokens",
            compact_count(processed),
            compact_count(total)
        ),
        // Reasoning before any handoff text is not yet writing.
        SummaryStage::Writing {
            summary_bytes: 0,
            reasoning_bytes,
            ..
        } => format!("thinking · {} reasoning", size(reasoning_bytes)),
        SummaryStage::Writing {
            summary_bytes,
            expected,
            ..
        } => format!(
            "writing the summary · {} of ~{}",
            size(summary_bytes),
            size(expected)
        ),
    };
    format!("{part}{detail}")
}

/// The line an event of a background compaction leaves in the transcript, for
/// whoever owns the terminal to print; `None` for live progress.
pub fn compaction_notice(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::Compacted { before, after, .. } => Some(compacted_line(*before, *after)),
        AgentEvent::SummaryRecovery { size, limit } => Some(over_target_line(*size, *limit)),
        AgentEvent::OutputRecovery { budget, compacting } => Some(output_limit_line(
            if *compacting { "Summary" } else { "Response" },
            *budget,
        )),
        AgentEvent::MemoryNotice(note) => Some(note.clone()),
        AgentEvent::Model(Event::Retry { delay_ms, reason }) => {
            Some(crate::presentation::retry_line(reason, *delay_ms))
        }
        _ => None,
    }
}

pub(super) fn compacted_line(before: usize, after: usize) -> String {
    format!(
        "Compacted · {} → {}",
        token_count(before),
        token_count(after)
    )
}

pub(super) fn over_target_line(size: usize, limit: usize) -> String {
    format!(
        "Summary over target ({} > {}) · tightening",
        token_count(size),
        token_count(limit)
    )
}

pub(super) fn output_limit_line(operation: &str, budget: usize) -> String {
    format!(
        "{operation} hit output limit · retrying with {}",
        token_count(budget)
    )
}

pub(super) fn token_count(tokens: usize) -> String {
    format!("{} tokens", compact_count(tokens as u64))
}

/// The retries of one model request, which the transcript shows as one row.
pub(super) struct Retries {
    pub(super) count: usize,
    pub(super) reason: String,
    since: std::time::Instant,
}

impl Retries {
    pub(super) fn new() -> Self {
        Self {
            count: 0,
            reason: String::new(),
            since: std::time::Instant::now(),
        }
    }

    pub(super) fn settled(&self) -> String {
        format!(
            "Answered after {} {} in {} · {}",
            self.count,
            if self.count == 1 { "retry" } else { "retries" },
            long_duration(self.since.elapsed().as_secs_f64()),
            self.reason
        )
    }
}

/// A retry reason with the server's own words first: "Endpoint returned HTTP
/// 429 Too Many Requests: busy" becomes "busy (HTTP 429)".
pub(super) fn short_reason(reason: &str) -> String {
    let reason = reason.trim();
    reason
        .strip_prefix("Endpoint returned HTTP ")
        .and_then(|rest| rest.split_once(": "))
        .filter(|(_, said)| !said.trim().is_empty())
        .and_then(|(status, said)| {
            let code = status.split(' ').next()?;
            Some(format!("{} (HTTP {code})", said.trim()))
        })
        .unwrap_or_else(|| reason.to_owned())
}

pub(super) fn short_duration(seconds: f64) -> String {
    if seconds < 10.0 {
        format!("{seconds:.1}s")
    } else if seconds < 60.0 {
        format!("{seconds:.0}s")
    } else {
        long_duration(seconds)
    }
}

pub(super) fn long_duration(seconds: f64) -> String {
    if seconds < 1.0 {
        return "<1s".into();
    }
    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }
    let seconds = seconds.round() as u64;
    match seconds {
        0..=3599 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}
