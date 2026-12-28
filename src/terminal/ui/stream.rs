//! Stateful escape filtering and a coalescing buffer. This is independent
//! of the terminal, so output integrity can be tested at arbitrary chunk splits.
use super::ansi::{Ansi, Sgr, Step, pieces};
#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Start,
    Csi,
    Osc,
    OscEnd,
}

#[derive(Default)]
pub struct Sanitizer {
    state: Escape,
}
impl Sanitizer {
    pub fn push(&mut self, input: &str, output: &mut String) {
        for c in input.chars() {
            match self.state {
                Escape::Text => match c {
                    '\x1b' => self.state = Escape::Start,
                    '\u{009b}' => self.state = Escape::Csi,
                    '\u{009d}' => self.state = Escape::Osc,
                    '\n' | '\t' => output.push(c),
                    // Bidirectional overrides and isolates reorder what follows
                    // them (a URL printed as `(url)` could read backwards).
                    '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
                    c if !c.is_control() => output.push(c),
                    _ => {}
                },
                Escape::Start => {
                    self.state = match c {
                        '[' => Escape::Csi,
                        ']' | 'P' | '^' | '_' => Escape::Osc,
                        _ => Escape::Text,
                    }
                }
                Escape::Csi => {
                    if ('@'..='~').contains(&c) {
                        self.state = Escape::Text;
                    }
                }
                Escape::Osc => match c {
                    '\x07' | '\u{009c}' => self.state = Escape::Text,
                    '\x1b' => self.state = Escape::OscEnd,
                    _ => {}
                },
                Escape::OscEnd => self.state = if c == '\\' { Escape::Text } else { Escape::Osc },
            }
        }
    }
}

/// Text waiting to be shown. It is not filtered here: what shows it filters
/// the text once, so an escape cut between two pushes is still read whole.
#[derive(Default)]
pub struct StreamBuffer {
    pending: String,
}
impl StreamBuffer {
    pub fn push(&mut self, text: &str) {
        self.pending.push_str(text);
    }
    pub fn len(&self) -> usize {
        self.pending.len()
    }
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
    pub fn take(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }
    pub fn reset(&mut self) {
        self.pending.clear();
    }
}

/// Display width in terminal cells, ignoring styling escapes.
pub fn cells(text: &str) -> usize {
    let mut ansi = Ansi::default();
    pieces(text).map(|g| cells_of(&mut ansi, g)).sum()
}

/// The cells one grapheme takes, none for a part of an escape.
fn cells_of(ansi: &mut Ansi, grapheme: &str) -> usize {
    match ansi.feed(grapheme) {
        Step::Cells(n) => n,
        Step::Escape | Step::Sgr(_) | Step::Osc(_) => 0,
    }
}

/// Incremental word-aware wrapping for the human transcript. A partial word is
/// held until its next separator, so arbitrary provider chunk boundaries cannot
/// split it across display lines. Headless output remains byte-for-byte content.
pub struct Reflow {
    word: String,
    /// The width of `word`, kept as it grows: a long token is not measured again
    /// for every character.
    word_cells: usize,
    word_ansi: Ansi,
    /// Printed instead of the indent at the next line start, for list markers.
    first_indent: Option<String>,
    /// The styling in force at the end of the text emitted so far. A line ends
    /// by closing it and the next begins, after its indent, by opening it
    /// again, so no line leans on another's escapes and none lends its styles
    /// to an indent or a gutter.
    style: Sgr,
    separator: String,
    column: usize,
    line_start: bool,
    word_started: Option<std::time::Instant>,
}

impl Default for Reflow {
    fn default() -> Self {
        Self {
            word: String::new(),
            word_cells: 0,
            word_ansi: Ansi::default(),
            first_indent: None,
            style: Sgr::default(),
            separator: String::new(),
            column: 0,
            line_start: true,
            word_started: None,
        }
    }
}

impl Reflow {
    pub fn push(&mut self, input: &str, width: usize, indent: &str) -> String {
        let width = width.max(1);
        let mut out = String::new();
        for grapheme in pieces(input) {
            if matches!(grapheme, "\n" | "\r\n" | "\r") {
                self.emit_word(&mut out, width, indent);
                self.separator.clear();
                if self.line_start
                    && let Some(first) = self.first_indent.take()
                {
                    out.push_str(first.trim_end());
                }
                self.end_line(&mut out);
            } else if grapheme.chars().all(char::is_whitespace) {
                self.emit_word(&mut out, width, indent);
                if grapheme == "\t" {
                    self.separator.push_str("    ");
                } else {
                    self.separator.push_str(grapheme);
                }
            } else {
                if self.word.is_empty() {
                    self.word_started = Some(std::time::Instant::now());
                }
                self.word.push_str(grapheme);
                self.word_cells += cells_of(&mut self.word_ansi, grapheme);
                // Bound an endpoint-controlled token even if it never emits a
                // separator (a URL, minified source, or malformed response).
                if self.word_cells >= width {
                    self.emit_word(&mut out, width, indent);
                }
            }
        }
        out
    }

    pub fn finish(&mut self, width: usize, indent: &str) -> String {
        let mut out = String::new();
        self.emit_word(&mut out, width.max(1), indent);
        self.separator.clear();
        out
    }

    /// Release a partial word after a short quiet period so a stalled stream
    /// remains visible. Subsequent fragments continue on the same display line
    /// and still pass through the normal cell-width wrapping logic.
    pub fn flush_partial(&mut self, width: usize, indent: &str) -> String {
        if self
            .word_started
            .is_some_and(|started| started.elapsed() >= std::time::Duration::from_millis(100))
        {
            let mut out = String::new();
            self.emit_word(&mut out, width.max(1), indent);
            out
        } else {
            String::new()
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Print `indent` in place of the normal indent on the next line only.
    pub fn set_first_indent(&mut self, indent: String) {
        self.first_indent = Some(indent);
    }

    fn emit_word(&mut self, out: &mut String, width: usize, indent: &str) {
        if self.word.is_empty() {
            return;
        }
        self.word_started = None;
        if !self.line_start && self.column + cells(&self.separator) + self.word_cells > width {
            self.end_line(out);
            self.separator.clear();
        }
        let separator = std::mem::take(&mut self.separator);
        let word = std::mem::take(&mut self.word);
        self.word_cells = 0;
        self.word_ansi = Ansi::default();
        self.emit_text(out, &separator, width, indent);
        self.emit_text(out, &word, width, indent);
    }

    fn emit_text(&mut self, out: &mut String, text: &str, width: usize, indent: &str) {
        let mut escape = Ansi::default();
        for grapheme in pieces(text) {
            let step = escape.feed(grapheme);
            let cells = match step {
                Step::Cells(n) => n,
                Step::Escape | Step::Sgr(_) | Step::Osc(_) => 0,
            };
            if self.column + cells > width && self.column > 0 {
                self.end_line(out);
            }
            if self.line_start {
                out.push_str(
                    &self
                        .first_indent
                        .take()
                        .unwrap_or_else(|| indent.to_owned()),
                );
                self.style.write_reopen(out);
                self.line_start = false;
            }
            out.push_str(grapheme);
            self.column += cells;
            match step {
                Step::Sgr(params) => self.style.apply(params),
                Step::Osc(payload) => self.style.apply_osc(payload),
                Step::Cells(_) | Step::Escape => {}
            }
        }
    }

    /// End the line: close what it left open, which the next line opens again.
    fn end_line(&mut self, out: &mut String) {
        if !self.line_start && !self.style.is_plain() {
            self.style.write_close(out);
        }
        out.push('\n');
        self.column = 0;
        self.line_start = true;
    }
}

#[cfg(test)]
mod reflow_tests {
    use super::Reflow;

    #[test]
    fn streamed_prose_wraps_words_independent_of_chunk_boundaries() {
        let mut whole = Reflow::default();
        let mut expected = whole.push("A complete sentence wraps cleanly", 16, "    ");
        expected.push_str(&whole.finish(16, "    "));

        let mut split = Reflow::default();
        let mut actual = split.push("A comp", 16, "    ");
        actual.push_str(&split.push("lete sentence wr", 16, "    "));
        actual.push_str(&split.push("aps cleanly", 16, "    "));
        actual.push_str(&split.finish(16, "    "));

        assert_eq!(actual, expected);
        assert_eq!(actual, "    A complete\n    sentence wraps\n    cleanly");
    }

    #[test]
    fn streamed_prose_preserves_explicit_lines_and_bounds_long_tokens() {
        let mut reflow = Reflow::default();
        let mut text = reflow.push("one\n\n  two abcdefghi", 6, "  ");
        text.push_str(&reflow.finish(6, "  "));
        assert_eq!(text, "  one\n\n    two\n  abcdef\n  ghi");
    }

    #[test]
    fn stale_partial_word_becomes_visible_and_continues_normally() {
        let mut reflow = Reflow::default();
        assert_eq!(reflow.push("unfinished visible", 40, ""), "unfinished");
        std::thread::sleep(std::time::Duration::from_millis(110));
        assert_eq!(reflow.flush_partial(40, ""), " visible");
        assert_eq!(reflow.push(" only", 40, ""), "");
        assert_eq!(reflow.finish(40, ""), " only");
    }
}
