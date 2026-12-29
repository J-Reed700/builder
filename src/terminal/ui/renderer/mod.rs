//! Streaming model/tool rendering and RAII progress indicators.
mod events;
mod format;
mod progress;
mod stream_out;
#[cfg(test)]
mod tests;
mod tool_row;

pub use format::{compaction_notice, summary_stage};

use self::format::{Retries, long_duration, short_duration};
use self::progress::ModelActivity;
use self::tool_row::ReadEntry;
use super::{compact_count, stream, theme};
use builder_app::agent::SubagentActivity;
use std::io;

pub struct Renderer {
    interactive: bool,
    started: bool,
    spinner: Option<indicatif::ProgressBar>,
    pending: stream::StreamBuffer,
    started_at: std::time::Instant,
    bytes: usize,
    compacting: bool,
    /// The spinner slot currently holds the summarization progress bar.
    summary_bar: bool,
    heading_printed: bool,
    headed: bool,
    tool_started_at: Option<std::time::Instant>,
    tool_batch_id: u64,
    /// The time last shown on a row of the current parallel group.
    batch_elapsed: Option<f64>,
    /// Retries of the request in flight, reported once it is answered.
    retries: Option<Retries>,
    tools: usize,
    markdown: super::markdown::Markdown,
    /// A tool row was the last thing printed, so the answer needs a gap.
    after_tool: bool,
    /// The calibrated size of the latest request, from `AgentEvent::PromptSize`.
    prompt_tokens: usize,
    model_activity: Option<ModelActivity>,
    /// Tools started and not yet finished; more than one means a parallel group.
    running: Vec<(String, String)>,
    /// Latest progress per running subagent, keyed by call ID.
    subagents: std::collections::BTreeMap<String, SubagentStatus>,
    /// The todo list as last shown, so an update prints only what moved.
    todos: Option<builder_core::domain::todo::List>,
    /// Active thinking phase start time & bounded single-line live preview.
    thinking_started_at: Option<std::time::Instant>,
    thinking_preview: String,
    /// Time spent thinking this turn, for the footer.
    thought_secs: f64,
    /// Live turn token & speed telemetry from `Event::Usage`.
    turn_input_tokens: u64,
    turn_output_tokens: u64,
    turn_cached_tokens: u64,
    last_tok_per_sec: Option<f64>,
    stream_started_at: Option<std::time::Instant>,
    /// Consecutive non-failed read-only calls held so 2+ collapse into one
    /// grouped summary row instead of flooding the transcript.
    read_group: Vec<ReadEntry>,
}

pub(super) struct SubagentStatus {
    pub(super) description: String,
    pub(super) actions: usize,
    pub(super) round: usize,
    pub(super) reporting: bool,
    pub(super) context_used: usize,
    pub(super) context_window: Option<usize>,
    pub(super) activity: SubagentActivity,
}

impl Renderer {
    pub fn new(interactive: bool) -> Self {
        Self {
            interactive,
            started: false,
            spinner: None,
            pending: stream::StreamBuffer::default(),
            started_at: std::time::Instant::now(),
            bytes: 0,
            compacting: false,
            summary_bar: false,
            heading_printed: false,
            headed: false,
            tool_started_at: None,
            tool_batch_id: 0,
            batch_elapsed: None,
            retries: None,
            tools: 0,
            markdown: super::markdown::Markdown::new(super::markdown::Mode::detect(
                std::io::IsTerminal::is_terminal(&io::stdout()),
                console::colors_enabled(),
            ))
            .with_hyperlinks(theme::supports_hyperlinks()),
            after_tool: false,
            prompt_tokens: 0,
            model_activity: None,
            running: Vec::new(),
            subagents: std::collections::BTreeMap::new(),
            todos: None,
            thinking_started_at: None,
            thinking_preview: String::new(),
            thought_secs: 0.0,
            turn_input_tokens: 0,
            turn_output_tokens: 0,
            turn_cached_tokens: 0,
            last_tok_per_sec: None,
            stream_started_at: None,
            read_group: Vec::new(),
        }
    }

    /// A turn whose heading the caller has already printed.
    pub fn headed(interactive: bool) -> Self {
        let mut renderer = Self::new(interactive);
        renderer.heading_printed = true;
        renderer.headed = true;
        renderer
    }

    /// Print a muted status line without leaving an active progress bar behind.
    pub fn notice(&mut self, line: &str) {
        self.collapse_thinking();
        self.flush_read_group();
        self.clear_spinner();
        eprintln!("\n{}", super::paragraph("  ", "  ", line, theme::muted));
    }

    /// Leave the terminal to a prompt: nothing redraws until [`Self::resume`]
    /// or the next event.
    pub fn suspend(&mut self) {
        self.collapse_thinking();
        self.flush_read_group();
        self.finish_stream();
        self.clear_spinner();
    }

    /// Show again what was running before [`Self::suspend`].
    pub fn resume(&mut self) {
        if self.interactive && !self.running.is_empty() {
            self.start_running_spinner();
        }
    }

    pub fn finish(&mut self) {
        self.suspend();
        if self.started {
            println!();
        }
        // Under a caller's heading, the caller also says how it ended.
        if self.interactive
            && !self.headed
            && (self.bytes > 0 || self.tools > 0 || self.turn_output_tokens > 0)
        {
            let footer = format_turn_footer(
                self.started_at.elapsed().as_secs_f64(),
                self.tools,
                self.thought_secs,
                self.turn_input_tokens,
                self.turn_output_tokens,
                self.turn_cached_tokens,
                self.last_tok_per_sec,
            );
            eprintln!("\n  {}\n", theme::muted(&footer));
        }
    }
}

pub(super) fn format_turn_footer(
    elapsed_secs: f64,
    tools: usize,
    thought_secs: f64,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    tok_per_sec: Option<f64>,
) -> String {
    let mut parts = vec![long_duration(elapsed_secs)];
    if tools > 0 {
        parts.push(format!(
            "{tools} action{}",
            if tools == 1 { "" } else { "s" }
        ));
    }
    if thought_secs >= 1.0 {
        parts.push(format!("thought {}", short_duration(thought_secs)));
    }
    if input_tokens > 0 || output_tokens > 0 {
        let mut tok = format!(
            "{} in / {} out",
            compact_count(input_tokens),
            compact_count(output_tokens)
        );
        if cached_tokens > 0 && input_tokens > 0 {
            let pct = (cached_tokens.saturating_mul(100) / input_tokens).min(100);
            tok.push_str(&format!(" ({pct}% cached)"));
        }
        parts.push(tok);
    }
    if let Some(tps) = tok_per_sec
        && tps.is_finite()
        && tps >= 0.1
    {
        parts.push(format!("{tps:.1} tok/s"));
    }
    parts.join(" · ")
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.clear_spinner();
    }
}
