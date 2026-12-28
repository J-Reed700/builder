//! Streaming model/tool rendering and RAII progress indicators.
mod events;
mod format;
mod progress;
mod stream_out;
#[cfg(test)]
mod tests;
mod tool_row;

pub use format::{compaction_notice, summary_stage};

use self::format::long_duration;
use self::progress::ModelActivity;
use super::{safe, stream, theme};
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
    tool_started_at: Option<std::time::Instant>,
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
            tool_started_at: None,
            tools: 0,
            markdown: super::markdown::Markdown::new(super::markdown::Mode::detect(
                std::io::IsTerminal::is_terminal(&io::stdout()),
                console::colors_enabled(),
            )),
            after_tool: false,
            prompt_tokens: 0,
            model_activity: None,
            running: Vec::new(),
            subagents: std::collections::BTreeMap::new(),
            todos: None,
        }
    }

    /// Print a muted status line without leaving an active progress bar behind.
    pub fn notice(&mut self, line: &str) {
        self.clear_spinner();
        eprintln!("\n  {}", theme::muted(&safe(line)));
    }

    pub fn finish(&mut self) {
        self.finish_stream();
        self.clear_spinner();
        if self.started {
            println!();
        }
        if self.interactive && self.bytes > 0 {
            eprintln!(
                "\n  {}\n",
                theme::muted(&format!(
                    "{}{}",
                    long_duration(self.started_at.elapsed().as_secs_f64()),
                    if self.tools == 0 {
                        String::new()
                    } else {
                        format!(" · {} actions", self.tools)
                    }
                ))
            );
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.clear_spinner();
    }
}
