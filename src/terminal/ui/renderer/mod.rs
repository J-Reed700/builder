//! Streaming model/tool rendering and RAII progress indicators.
mod events;
mod format;
mod progress;
mod stream_out;
#[cfg(test)]
mod tests;
mod tool_row;

pub use format::{compaction_notice, summary_stage};

use self::format::Retries;
use self::progress::ModelActivity;
use self::tool_row::ReadEntry;
use super::format::{long_duration, short_duration};
use super::osc_progress::{
    OSC_133_COMMAND_EXECUTED, OscProgressGuard, emit_osc_133_stderr, format_osc_133_finished,
    supports_osc_9_4, supports_osc_133,
};
use super::subagent_dock;
use super::{compact_count, stream, theme};
use crate::terminal::FrontendMode;
use builder_app::agent::SubagentActivity;
use std::io::{self, IsTerminal, Write};

pub struct Renderer {
    interactive: bool,
    /// Whether live terminal animations (indicatif spinners, OSC 9;4 escapes,
    /// and ANSI cursor-up monitor docks) are enabled. Disabled in `--plain`
    /// (`FrontendMode::PlainInteractive`) and `FrontendMode::Headless`.
    animated: bool,
    started: bool,
    spinner: Option<indicatif::ProgressBar>,
    osc_progress: OscProgressGuard,
    osc_133: bool,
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
    hyperlinks: bool,
    sync_session_timeline: bool,
    /// Routes subagent/research runs into the dedicated monitor tray instead of
    /// printing inline `✓ Subagent` / `✓ Research` lines in chat scrollback.
    sync_session_monitor: bool,
    monitor_drawn_lines: usize,
    /// The cursor stands within a line of the answer.
    line_open: bool,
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
    pub(super) model: String,
    pub(super) actions: usize,
    pub(super) round: usize,
    pub(super) reporting: bool,
    pub(super) context_used: usize,
    pub(super) context_window: Option<usize>,
    pub(super) total_tokens: u64,
    pub(super) elapsed_ms: u64,
    pub(super) activity: SubagentActivity,
}

impl Renderer {
    pub fn new(interactive: bool) -> Self {
        Self::with_flags(interactive, interactive)
    }

    /// Construct a renderer tailored to `mode`: `PlainInteractive` streams
    /// prose and tool rows without animated spinners, OSC 9;4 progress
    /// escapes, or ANSI cursor-up subagent monitor docks.
    pub fn for_mode(mode: FrontendMode) -> Self {
        match mode {
            FrontendMode::FullscreenTui | FrontendMode::Headless => Self::with_flags(false, false),
            FrontendMode::PlainInteractive => Self::with_flags(true, false),
        }
    }

    fn with_flags(interactive: bool, animated: bool) -> Self {
        let hyperlinks = animated && theme::supports_hyperlinks();
        Self {
            interactive,
            animated,
            started: false,
            spinner: None,
            osc_progress: OscProgressGuard::new(animated && supports_osc_9_4()),
            osc_133: animated && supports_osc_133(),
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
            .with_hyperlinks(hyperlinks),
            hyperlinks,
            sync_session_timeline: animated && io::stdout().is_terminal(),
            sync_session_monitor: !cfg!(test) && animated && io::stdout().is_terminal(),
            monitor_drawn_lines: 0,
            line_open: false,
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
        renderer.sync_session_timeline = false;
        renderer.sync_session_monitor = false;
        renderer
    }

    /// A headed turn tailored to `mode` (used by `/review --panel` reviewers).
    pub fn headed_for_mode(mode: FrontendMode) -> Self {
        let mut renderer = Self::for_mode(mode);
        renderer.heading_printed = true;
        renderer.headed = true;
        renderer.sync_session_timeline = false;
        renderer.sync_session_monitor = false;
        renderer
    }

    #[cfg(test)]
    pub(super) fn with_session_monitor_sync(mut self, enabled: bool) -> Self {
        self.sync_session_monitor = enabled;
        self
    }

    /// Merge live or finished snapshots from `SubagentManager` (covering both
    /// foreground and background subagents) and redraw the live monitor dock.
    pub fn sync_manager_snapshots(
        &mut self,
        rows: &[crate::terminal::input::subagents::AgentRow],
        slots: &[crate::terminal::input::subagents::SlotSummaryRow],
    ) {
        if !self.animated || !self.sync_session_monitor {
            return;
        }
        subagent_dock::sync_slot_summary(slots);
        subagent_dock::sync_panel_rows(rows);
        if !self.running.is_empty() || !rows.is_empty() {
            self.draw_monitor_dock();
        }
    }

    /// Print a muted status line without leaving an active progress bar behind.
    pub fn notice(&mut self, line: &str) {
        self.collapse_thinking();
        self.flush_read_group();
        self.clear_monitor_dock();
        self.clear_spinner();
        eprintln!("\n{}", super::paragraph("  ", "  ", line, theme::muted));
    }

    /// Clear any live pinned monitor dock lines below the current cursor row.
    pub(super) fn clear_monitor_dock(&mut self) {
        if self.monitor_drawn_lines == 0 {
            return;
        }
        let mut err = io::stderr().lock();
        let _ = write!(err, "\r\n\x1b[J\x1b[1A\r");
        let _ = err.flush();
        self.monitor_drawn_lines = 0;
    }

    /// Redraw the dedicated live monitor tray below the current spinner/chat row.
    /// Drawing leaves the cursor at the start of that row, so it waits while
    /// a line of the answer is still being written there.
    pub(super) fn draw_monitor_dock(&mut self) {
        if !self.animated || !self.sync_session_monitor || (self.started && self.line_open) {
            return;
        }
        let width = (console::Term::stderr().size().1 as usize).clamp(20, 100);
        let lines = subagent_dock::render_session_dock_lines(
            width,
            theme::current(),
            console::colors_enabled(),
        );
        if lines.is_empty() {
            self.clear_monitor_dock();
            return;
        }
        let count = lines.len();
        let mut err = io::stderr().lock();
        for line in &lines {
            let _ = write!(err, "\r\n\x1b[2K{line}");
        }
        let _ = write!(err, "\x1b[J\x1b[{count}A\r");
        let _ = err.flush();
        self.monitor_drawn_lines = count;
    }

    /// Mark native terminal progress as paused (e.g. awaiting user approval).
    pub fn pause_progress(&mut self) {
        self.osc_progress.set_paused(None);
    }

    /// Leave the terminal to a prompt: nothing redraws until [`Self::resume`]
    /// or the next event.
    pub fn suspend(&mut self) {
        self.collapse_thinking();
        self.flush_read_group();
        self.finish_stream();
        self.clear_monitor_dock();
        self.clear_spinner();
        self.osc_progress.suspend();
    }

    /// Show again what was running before [`Self::suspend`].
    pub fn resume(&mut self) {
        if self.animated && !self.running.is_empty() {
            self.start_running_spinner();
            self.osc_progress.set_indeterminate();
            self.draw_monitor_dock();
        }
    }

    pub fn finish(&mut self) {
        self.suspend();
        self.osc_progress.finish();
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
        self.clear_monitor_dock();
        self.clear_spinner();
    }
}
