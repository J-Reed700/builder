//! Streaming, line-oriented markdown for the assistant's answer.
//!
//! Text is sanitized first; styling escapes are added only afterwards, so the
//! model can never inject its own. Output depends only on the document, never
//! on how it was split into chunks: block kinds are decided from the line
//! prefix, inline text is cut at canonical balanced word boundaries, and
//! tables, fences and rules are rendered from whole lines.
mod block;
pub mod highlight;
mod inline;
mod scan;
mod table;

use super::stream::{Reflow, Sanitizer, cells};
use super::theme::{self, Color, Theme};
use block::Kind;
use highlight::{HighlightState, highlight_line};
use scan::{SEGMENT_CAP, Scan};
use std::time::{Duration, Instant};

const BASE: &str = "    ";
/// The most source lines a span may be held back across.
const HOLD_LINES: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Not a terminal: the markdown is only wrapped, never interpreted.
    Raw,
    /// A terminal without colour: structure, no escape codes.
    Plain,
    Styled,
}

impl Mode {
    pub fn detect(is_terminal: bool, colors: bool) -> Self {
        match (is_terminal, colors) {
            (false, _) => Self::Raw,
            (true, false) => Self::Plain,
            (true, true) => Self::Styled,
        }
    }
}

struct Open {
    first: String,
    cont: String,
    start: usize,
    done: usize,
    /// Heading level (`1..=6`), or `0` for non-headings.
    heading: u8,
    /// A plain paragraph line, which may continue the paragraph before it.
    plain: bool,
    /// How many `>` markers the line sits under.
    quotes: usize,
    /// Source lines this text spans: more than one after a held-back span.
    lines: usize,
    scan: Scan,
}

impl Open {
    fn new(first: String, cont: String, start: usize) -> Self {
        Self {
            first,
            cont,
            start,
            done: start,
            heading: 0,
            plain: false,
            quotes: 0,
            lines: 1,
            scan: Scan::at(start),
        }
    }
}

/// The tail of a paragraph line that ends inside an open span, kept until the
/// span closes, the paragraph ends, or the hold-back cap is reached.
struct Hold {
    open: Open,
    text: String,
}

struct Fence {
    ch: char,
    len: usize,
    ws: usize,
    lang: String,
    highlight: HighlightState,
}

pub struct Markdown {
    mode: Mode,
    theme: Theme,
    hyperlinks: bool,
    sanitizer: Sanitizer,
    reflow: Reflow,
    line: String,
    open: Option<Open>,
    hold: Option<Hold>,
    fence: Option<Fence>,
    table: Vec<String>,
    touched: Instant,
}

fn sp(n: usize) -> String {
    " ".repeat(n)
}

impl Markdown {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            theme: theme::current(),
            hyperlinks: false,
            sanitizer: Sanitizer::default(),
            reflow: Reflow::default(),
            line: String::new(),
            open: None,
            hold: None,
            fence: None,
            table: Vec::new(),
            touched: Instant::now(),
        }
    }

    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    pub fn with_hyperlinks(mut self, enabled: bool) -> Self {
        self.hyperlinks = enabled;
        self
    }

    pub fn reset(&mut self) {
        let mode = self.mode;
        let theme = self.theme;
        let hyperlinks = self.hyperlinks;
        *self = Self::new(mode)
            .with_theme(theme)
            .with_hyperlinks(hyperlinks);
    }

    pub fn push(&mut self, input: &str, width: usize) -> String {
        // The one place the model's text is filtered, whatever the mode.
        let mut text = String::new();
        self.sanitizer.push(input, &mut text);
        if self.mode == Mode::Raw {
            return self
                .reflow
                .push(&text, width.saturating_sub(4).max(1), BASE);
        }
        let mut out = String::new();
        for piece in text.split_inclusive('\n') {
            if let Some(line) = piece.strip_suffix('\n') {
                self.line.push_str(line);
                self.end_line(width, &mut out);
            } else {
                self.line.push_str(piece);
                self.advance(width, &mut out);
            }
        }
        self.touched = Instant::now();
        out
    }

    /// Release a stalled word, and a stalled plain tail of the open line.
    pub fn flush_partial(&mut self, width: usize) -> String {
        if self.mode == Mode::Raw {
            return self
                .reflow
                .flush_partial(width.saturating_sub(4).max(1), BASE);
        }
        let mut out = String::new();
        if self.touched.elapsed() >= Duration::from_millis(100)
            && let Some(open) = &self.open
            && let tail = self.line[open.done..].to_owned()
            && !tail.is_empty()
            && !tail.chars().any(|c| "*_~`[]()<>&\\!".contains(c))
        {
            let open = self.open.as_mut().unwrap();
            open.done = self.line.len();
            open.scan = Scan::at(self.line.len());
            self.feed(&tail, width, &mut out);
        }
        let (cw, cont) = self.content(width);
        out.push_str(&self.reflow.flush_partial(cw, &cont));
        out
    }

    pub fn finish(&mut self, width: usize) -> String {
        if self.mode == Mode::Raw {
            return self.reflow.finish(width.saturating_sub(4).max(1), BASE);
        }
        let mut out = String::new();
        let pending = !self.line.trim().is_empty()
            || !self.table.is_empty()
            || self.open.is_some()
            || self.hold.is_some()
            || self.fence.is_some();
        if !self.line.trim().is_empty() || self.open.is_some() {
            self.end_line(width, &mut out);
        }
        if let Some(held) = self.hold.take() {
            self.release(held, width, &mut out);
        }
        if let Some(fence) = self.fence.take() {
            self.emit_fence_close(fence.ws, width, &mut out);
        }
        self.end_table(width, &mut out);
        let (cw, cont) = self.content(width);
        out.push_str(&self.reflow.finish(cw, &cont));
        if pending && out.ends_with('\n') {
            out.pop();
        }
        self.reset();
        out
    }

    fn content(&self, width: usize) -> (usize, String) {
        let cont = self
            .open
            .as_ref()
            .map_or(BASE.to_owned(), |o| o.cont.clone());
        (width.saturating_sub(cells(&cont)).max(8), cont)
    }

    // ---- styling -------------------------------------------------------

    fn paint(&self, codes: &str, off: &str, text: &str) -> String {
        if self.mode == Mode::Styled && !text.is_empty() {
            format!("\x1b[{codes}m{text}\x1b[{off}m")
        } else {
            text.to_owned()
        }
    }

    /// `text` in the semantic foreground colour `color`.
    fn coloured(&self, color: Color, text: &str) -> String {
        self.paint(&self.theme.fg_code(color), "39", text)
    }

    fn bar(&self) -> String {
        self.coloured(self.theme.palette.border, "│ ")
    }

    fn heading(&self, level: u8, text: &str) -> String {
        let p = self.theme.palette;
        let codes = match level {
            1 => format!("1;4;{}", self.theme.fg_code(p.heading_h1)),
            2 => format!("1;{}", self.theme.fg_code(p.heading_h2)),
            3 => format!("1;{}", self.theme.fg_code(p.heading_h3)),
            _ => format!("1;2;{}", self.theme.fg_code(p.heading_h3)),
        };
        self.paint(&codes, "0", text)
    }

    // ---- lines ---------------------------------------------------------

    fn advance(&mut self, width: usize, out: &mut String) {
        // Whether this line continues a held-back span is known at its end.
        if self.hold.is_some() {
            return;
        }
        if self.open.is_none() {
            match self.decide(false, width, out) {
                Kind::Inline(open) => self.begin(open),
                _ => return,
            }
        }
        self.drain(width, out, false, false);
    }

    fn begin(&mut self, open: Open) {
        self.reflow.set_first_indent(open.first.clone());
        self.open = Some(open);
    }

    fn end_line(&mut self, width: usize, out: &mut String) {
        if self.open.is_none() {
            let kind = self.decide(true, width, out);
            let kind = match self.hold.take() {
                None => Some(kind),
                // A plain line under the same quotes goes on with the span.
                Some(held) => match kind {
                    Kind::Inline(next) if next.plain && next.quotes == held.open.quotes => {
                        self.resume(held, &next);
                        None
                    }
                    other => {
                        self.release(held, width, out);
                        Some(other)
                    }
                },
            };
            match kind {
                Some(Kind::Inline(open)) => self.begin(open),
                Some(Kind::Blank) => out.push('\n'),
                Some(Kind::Rule) => {
                    let rule = "─".repeat(width.saturating_sub(4).min(72));
                    out.push_str(&format!(
                        "{BASE}{}\n",
                        self.coloured(self.theme.palette.border, &rule)
                    ));
                }
                Some(Kind::FenceOpen { ch, len, ws, lang }) => {
                    self.emit_fence_open(ws, &lang, width, out);
                    self.fence = Some(Fence {
                        ch,
                        len,
                        ws,
                        lang,
                        highlight: HighlightState::default(),
                    });
                }
                Some(Kind::FenceClose) => {
                    if let Some(fence) = self.fence.take() {
                        self.emit_fence_close(fence.ws, width, out);
                    }
                }
                Some(Kind::Code) => self.code_line(width, out),
                Some(Kind::Table) => self.table.push(self.line.trim().to_owned()),
                Some(Kind::Wait) | None => {}
            }
        }
        if self.open.is_some() {
            if self.drain(width, out, true, true) {
                // The line ends inside a span: wait for what closes it.
                let open = self.open.take().unwrap();
                let text = self.line[open.done.max(open.start)..].to_owned();
                self.hold = Some(Hold { open, text });
            } else {
                self.close_paragraph(width, out);
            }
        }
        self.line.clear();
    }

    fn emit_fence_open(&self, ws: usize, lang: &str, width: usize, out: &mut String) {
        let lead = format!("{BASE}{}", sp(ws));
        let budget = width.saturating_sub(cells(&lead)).clamp(6, 76);
        let border = self.theme.palette.border;
        if lang.is_empty() {
            let rule = format!("╭{}", "─".repeat(budget.saturating_sub(1)));
            out.push_str(&format!("{lead}{}\n", self.coloured(border, &rule)));
        } else {
            let max_lang = budget.saturating_sub(6).max(1);
            let clipped = crate::terminal::input::layout::clip(lang, max_lang);
            let label_cells = cells(&clipped);
            let used = 3 + label_cells + 1; // "╭─ " + lang + " "
            let tail_len = budget.saturating_sub(used).max(2);
            let left = self.coloured(border, "╭─ ");
            let label = self.coloured(self.theme.palette.accent, &clipped);
            let right = self.coloured(border, &format!(" {}", "─".repeat(tail_len)));
            out.push_str(&format!("{lead}{left}{label}{right}\n"));
        }
    }

    fn emit_fence_close(&self, ws: usize, width: usize, out: &mut String) {
        let lead = format!("{BASE}{}", sp(ws));
        let budget = width.saturating_sub(cells(&lead)).clamp(6, 76);
        let rule = format!("╰{}", "─".repeat(budget.saturating_sub(1)));
        out.push_str(&format!(
            "{lead}{}\n",
            self.coloured(self.theme.palette.border, &rule)
        ));
    }

    /// End the open text: its newline, and nothing is open any more.
    fn close_paragraph(&mut self, width: usize, out: &mut String) {
        let (cw, cont) = self.content(width);
        out.push_str(&self.reflow.push("\n", cw, &cont));
        self.open = None;
    }

    /// The held text and the plain line now in `self.line`, as one line.
    fn resume(&mut self, held: Hold, next: &Open) {
        let mut text = held.text;
        text.push(' ');
        text.push_str(&self.line[next.start..]);
        self.line = text;
        self.open = Some(Open {
            start: 0,
            done: 0,
            lines: held.open.lines + 1,
            scan: Scan::at(0),
            ..held.open
        });
    }

    /// The held text ends here, closed or not: it is shown as it reads.
    fn release(&mut self, held: Hold, width: usize, out: &mut String) {
        let current = std::mem::replace(&mut self.line, held.text);
        self.open = Some(Open {
            start: 0,
            done: 0,
            scan: Scan::at(0),
            ..held.open
        });
        self.drain(width, out, true, false);
        self.close_paragraph(width, out);
        self.line = current;
    }

    fn code_line(&mut self, width: usize, out: &mut String) {
        let ws = self.fence.as_ref().map_or(0, |f| f.ws);
        let indent = format!("{BASE}{}{}", sp(ws), self.bar());
        let text = self.line.clone();
        // Only spaces are part of a fence's indent; other whitespace is content.
        let kept = text.bytes().take_while(|b| *b == b' ').count();
        let text = text[kept.min(ws)..].to_owned();
        if text.is_empty() {
            out.push_str(&format!(
                "{BASE}{}{}\n",
                sp(ws),
                self.coloured(self.theme.palette.border, "│")
            ));
            return;
        }
        let styled_mode = self.mode == Mode::Styled;
        let highlighted = if let Some(fence) = &mut self.fence {
            highlight_line(
                &fence.lang,
                &text,
                &mut fence.highlight,
                self.theme,
                styled_mode,
            )
        } else {
            text
        };
        let styled = format!("{highlighted}\n");
        let cw = width.saturating_sub(cells(&indent)).max(8);
        out.push_str(&self.reflow.push(&styled, cw, &indent));
    }

    /// Feed the canonical balanced segments of the open line to the wrapper.
    /// At the end of a line (`last`) the rest is fed too, unless `may_hold` and
    /// it ends inside an open span that may still close on the next line: then
    /// it is left unfed and this returns true.
    fn drain(&mut self, width: usize, out: &mut String, last: bool, may_hold: bool) -> bool {
        loop {
            let Some(open) = &mut self.open else {
                return false;
            };
            let cut = open.scan.next_cut(&self.line, last);
            let done = open.done.max(open.start);
            let Some(cut) = cut else {
                if !last {
                    return false;
                }
                let tail = self.line[done..].trim();
                if may_hold
                    && open.heading == 0
                    && !open.scan.balanced()
                    && !tail.is_empty()
                    && open.lines < HOLD_LINES
                    && self.line.len() < SEGMENT_CAP
                {
                    return true;
                }
                if done < self.line.len() {
                    let seg = self.line[done..].to_owned();
                    open.done = self.line.len();
                    self.feed(&seg, width, out);
                }
                return false;
            };
            let seg = self.line[done..cut].to_owned();
            open.done = cut;
            open.scan = Scan::at(cut);
            self.feed(&seg, width, out);
        }
    }

    fn feed(&mut self, seg: &str, width: usize, out: &mut String) {
        let body = seg.trim();
        let lead = &seg[..seg.len() - seg.trim_start().len()];
        let heading = self.open.as_ref().map_or(0, |o| o.heading);
        let text = if heading > 0 {
            self.heading(heading, &self.inline(body, true))
        } else {
            self.inline(body, false)
        };
        let (cw, cont) = self.content(width);
        out.push_str(&self.reflow.push(&format!("{lead}{text}"), cw, &cont));
    }

    fn decide(&mut self, complete: bool, width: usize, out: &mut String) -> Kind {
        let decision = self.decide_line(&self.line, complete);
        if decision.ends_table {
            self.end_table(width, out);
        }
        decision.kind
    }
}

#[cfg(test)]
mod tests {
    use super::super::ansi::Sgr;
    use super::*;

    const FIXTURE: &str = "## Short answer\n\nSpringBoard isn't dying because of your app — every crash today is the **XCTest automation harness inside SpringBoard** (`XCTAutomationSupport`) dereferencing a null pointer while it sets up an accessibility session for the UI test runner.\n\n| Time | Exception |\n|---|---|\n| 10:37:34, 14:03:56, 14:04:47 ×2, 21:05:11, 21:05:54, **21:21:49** | `EXC_BAD_ACCESS (SIGSEGV)` / `KERN_INVALID_ADDRESS at 0x0000000000000020` |\n| 09:12:01 | `EXC_BAD_ACCESS` |\n\n- **It's the Simulator, not an iPhone**: `parentProc: launchd_sim`, `responsibleProc: SimulatorTrampoline`, and the device is a CoreSimulator device, so nothing here touches real hardware.\n- **Identical faulting stack in all 7** (thread 10, `com.apple.root.user-initiated-qos`):\n  ```\n  XCTAutomationSupport  __66-[XCTAutomationSession initWithAccessibilityFramework:dataSource:]_block_invoke+192\n  libdispatch           _dispatch_call_block_and_release\n  ```\n1. **Cut the parallelism** — run 2 shards instead of 4, which keeps `snake_case_words` and 2 * 3 * 4 intact. Four simultaneous `XCUIApplication`/automation-session attachments race inside the harness.\n2. See [the radar](https://example.com/radar/12345) for details.\n";

    pub(super) fn render_with_theme(
        doc: &str,
        mode: Mode,
        theme: Theme,
        hyperlinks: bool,
        width: usize,
        chunk: usize,
    ) -> String {
        let mut md = Markdown::new(mode)
            .with_theme(theme)
            .with_hyperlinks(hyperlinks);
        let mut out = String::new();
        let chars: Vec<char> = doc.chars().collect();
        for piece in chars.chunks(chunk.max(1)) {
            out.push_str(&md.push(&piece.iter().collect::<String>(), width));
        }
        out.push_str(&md.finish(width));
        out
    }

    pub(super) fn render(doc: &str, mode: Mode, width: usize, chunk: usize) -> String {
        render_with_theme(doc, mode, Theme::dark_256(), false, width, chunk)
    }

    pub(super) fn plain(doc: &str, width: usize) -> String {
        render(doc, Mode::Plain, width, usize::MAX)
    }

    pub(super) fn strip(text: &str) -> String {
        console::strip_ansi_codes(text).into_owned()
    }

    #[test]
    fn model_text_cannot_inject_escapes() {
        let text = render(
            "\x1b[31mred\x1b[0m **b** &#27;[31m x\u{9b}31m\n",
            Mode::Styled,
            80,
            3,
        );
        let flat = strip(&text);
        assert!(!flat.contains('\x1b') && !flat.contains("31m"), "{flat:?}");
    }

    #[test]
    fn every_mode_filters_the_text_once_and_the_buffer_does_not() {
        let hostile = "a\x1b[31mred\x1b[0m \x1b]0;title\x07b \u{202e}c \u{9b}31m\n";
        for mode in [Mode::Raw, Mode::Plain, Mode::Styled] {
            for chunk in [usize::MAX, 1] {
                let out = render(hostile, mode, 80, chunk);
                assert_eq!(strip(&out).trim_end(), "    ared b c", "{mode:?} {out:?}");
                assert!(
                    !out.contains(['\u{202e}', '\u{9b}', '\x07']),
                    "{mode:?} {out:?}"
                );
            }
        }
        // The renderer feeds the buffer's text to `Markdown`, which filters it:
        // the buffer only collects, so a sequence cut between two pushes is
        // read whole by the one filter that follows it.
        let mut buffer = super::super::stream::StreamBuffer::default();
        let mut md = Markdown::new(Mode::Styled);
        buffer.push("a\x1b[3");
        let first = md.push(&buffer.take(), 80);
        buffer.push("1mred\x1b[0m\n");
        let second = md.push(&buffer.take(), 80);
        assert_eq!(strip(&format!("{first}{second}")).trim_end(), "    ared");
    }

    #[test]
    fn output_is_identical_for_any_chunk_boundaries() {
        let extra = "# Head\n> quote **bold\n> more** x\n---\n  - nested `co de` [l\nink](http://x) tail\n\n```rust\nlet x = 1; // code line\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n- **unclosed bold\n";
        let spans = "Some **bold that\nruns over *two\nlines* and\nmore** done\n- item with `code\n  span` and ~~gone\n  text~~ end\n\n**never\nclosed\n\n*a\nb\nc\nd\ne\nf* last\n> *quoted\n> span* ok\n**held\n# heading\nafter\n";
        for doc in [FIXTURE, extra, spans] {
            for mode in [Mode::Plain, Mode::Styled, Mode::Raw] {
                let whole = render(doc, mode, 60, usize::MAX);
                let mut seed = 7u64;
                for _ in 0..40 {
                    let mut md = Markdown::new(mode).with_theme(Theme::dark_256());
                    let (mut out, mut rest) = (String::new(), doc);
                    while !rest.is_empty() {
                        seed = seed
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        let mut n = ((seed >> 33) % 9 + 1) as usize;
                        while !rest.is_char_boundary(n.min(rest.len())) {
                            n += 1;
                        }
                        let (head, tail) = rest.split_at(n.min(rest.len()));
                        out.push_str(&md.push(head, 60));
                        rest = tail;
                    }
                    out.push_str(&md.finish(60));
                    assert_eq!(out, whole, "{mode:?}");
                }
            }
        }
    }

    #[test]
    fn fixture_answer_fits_and_is_structured_at_width_100() {
        for mode in [Mode::Plain, Mode::Styled] {
            let text = render(FIXTURE, mode, 100, 17);
            let flat = strip(&text);
            assert!(flat.lines().all(|l| cells(l) <= 100), "{flat}");
            assert!(!flat.contains("##") && !flat.contains("**"), "{flat}");
            let rows: Vec<&str> = flat
                .lines()
                .filter(|l| l.contains(" │ ") && !l.trim_start().starts_with('│'))
                .collect();
            assert!(rows.len() >= 4);
            let bars: Vec<usize> = rows
                .iter()
                .map(|r| cells(&r[..r.find(" │ ").unwrap()]))
                .collect();
            assert!(bars.iter().all(|b| *b == bars[0]), "{flat}");
            let code: Vec<&str> = flat
                .lines()
                .skip_while(|l| !l.contains("XCTAutomationSupport  "))
                .take(3)
                .collect();
            assert!(code.iter().all(|l| l.starts_with("      │ ")), "{code:?}");
            assert!(flat.lines().any(|l| l.trim_start_matches([' ', '│'])
                == "initWithAccessibilityFramework:dataSource:]_block_invoke+192"));
        }
    }

    #[test]
    fn piped_output_stays_unchanged_markdown() {
        assert_eq!(Mode::detect(false, true), Mode::Raw);
        assert_eq!(Mode::detect(true, false), Mode::Plain);
        let doc =
            "## Head\n\n**bold** and `code`\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```\nx\n```\n";
        let out = render(doc, Mode::Raw, 100, 5);
        let expected: String = doc
            .lines()
            .map(|l| {
                if l.is_empty() {
                    "\n".into()
                } else {
                    format!("    {l}\n")
                }
            })
            .collect();
        assert_eq!(out.trim_end(), expected.trim_end());
        assert!(!out.contains('\x1b'));
    }

    #[test]
    fn emphasis_spans_soft_line_breaks_within_a_paragraph() {
        let out = render("say **bold\nmore** now\n", Mode::Styled, 80, usize::MAX);
        assert!(out.contains("\x1b[1mbold more\x1b[22m"), "{out:?}");
        assert_eq!(strip(&out).trim_end(), "    say bold more now");
        // Code, links and list continuations too.
        assert_eq!(
            plain(
                "a `co\nde` and [li\nnk](http://x)\n- *it\n  alic* end\n",
                80
            ),
            "    a `co de` and li nk (http://x)\n    - it alic end\n"
        );
        // A span that never closes is shown as written once the paragraph ends.
        assert_eq!(plain("**a\n\nb**\n", 80), "    **a\n\n    b**\n");
        assert_eq!(plain("**a\n# H\n", 80), "    **a\n    H\n");
        // ...and past the hold-back cap, after four lines.
        assert_eq!(
            plain("**a\nb\nc\nd\ne\nf**\n", 80),
            "    **a b c d\n    e\n    f**\n"
        );
    }

    #[test]
    fn a_wrapped_quote_keeps_a_link_or_code_colour_past_its_gutter() {
        let bar = "\x1b[38;5;240m\u{2502} \x1b[39m";
        for (doc, colour) in [
            (
                "> [one two three four five six](http://u)\n",
                "\x1b[38;5;75m",
            ),
            ("> `one two three four five six`\n", "\x1b[38;5;180m"),
        ] {
            let out = render(doc, Mode::Styled, 20, usize::MAX);
            // The destination is printed after the link text, in no colour.
            let lines: Vec<&str> = out.lines().filter(|l| !l.contains("http")).collect();
            assert!(lines.len() > 1, "{out:?}");
            for line in out.lines() {
                assert!(Sgr::of(line).is_plain(), "{line:?}");
            }
            for line in lines {
                // The gutter comes first, then the colour is put back.
                let after_bar = line.split_once(bar).expect("a gutter").1;
                assert!(after_bar.starts_with(colour), "{line:?}");
            }
            assert_eq!(out, render(doc, Mode::Styled, 20, 1));
        }
    }

    #[test]
    fn bold_and_italic_do_not_reach_a_quotes_gutter_and_strike_not_an_indent() {
        let bar = "\x1b[38;5;240m\u{2502} \x1b[39m";
        let quote = render(
            "> **one two three four five six** and *seven eight nine ten eleven*\n",
            Mode::Styled,
            24,
            usize::MAX,
        );
        assert!(quote.lines().count() > 2, "{quote:?}");
        for line in quote.lines() {
            let (before, after) = line.split_once(bar).expect("a gutter");
            assert!(Sgr::of(before).is_plain() && !after.is_empty(), "{line:?}");
            assert!(Sgr::of(line).is_plain(), "{line:?}");
        }
        let list = render(
            "- ~~one two three four five six seven eight~~\n",
            Mode::Styled,
            20,
            usize::MAX,
        );
        assert!(list.lines().count() > 2, "{list:?}");
        for line in list.lines() {
            let indent = line.len() - line.trim_start_matches(' ').len();
            assert!(Sgr::of(&line[..indent]).is_plain(), "{line:?}");
            assert!(Sgr::of(line).is_plain(), "{line:?}");
        }
        assert!(
            list.lines()
                .nth(1)
                .unwrap()
                .trim_start()
                .starts_with("\x1b[9m")
        );
    }
}
