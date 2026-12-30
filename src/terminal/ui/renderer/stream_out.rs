//! Incremental markdown buffering and stdout streaming for [`Renderer`].
use super::Renderer;
use std::io::{self, Write};

impl Renderer {
    fn text_width() -> usize {
        (console::Term::stdout().size().1 as usize).clamp(16, 100)
    }

    pub fn flush(&mut self) {
        let width = Self::text_width();
        let mut text = if self.pending.is_empty() {
            String::new()
        } else {
            let pending = self.pending.take();
            self.markdown.push(&pending, width)
        };
        text.push_str(&self.markdown.flush_partial(width));
        self.write_stream(&text);
    }

    pub(super) fn finish_stream(&mut self) {
        self.flush();
        let text = self.markdown.finish(Self::text_width());
        self.write_stream(&text);
    }

    pub(super) fn write_stream(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.clear_monitor_dock();
        // The gap belongs with the tool row it follows, which is on stderr: a
        // piped answer on stdout does not get a leading blank line.
        if std::mem::take(&mut self.after_tool) {
            eprintln!();
        }
        let mut out = io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
        self.started = true;
        self.line_open = !text.ends_with('\n');
    }
}
