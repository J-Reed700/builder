//! Streaming, line-oriented markdown for the assistant's answer.
//!
//! Text is sanitized first; styling escapes are added only afterwards, so the
//! model can never inject its own. Output depends only on the document, never
//! on how it was split into chunks: block kinds are decided from the line
//! prefix, inline text is cut at canonical balanced word boundaries, and
//! tables, fences and rules are rendered from whole lines.
use super::stream::{Reflow, Sanitizer, cells};
use super::theme;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::time::{Duration, Instant};

const BASE: &str = "    ";
const SEGMENT_CAP: usize = 2000;
/// The most source lines a span may be held back across.
const HOLD_LINES: usize = 4;
/// Delimiter runs longer than this are literal text, and the stack of open
/// spans stops growing here: both keep the scan linear.
const RUN_CAP: usize = 64;
const STACK_CAP: usize = 32;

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
    heading: bool,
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
            heading: false,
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

enum Kind {
    Wait,
    Blank,
    Rule,
    FenceOpen(char, usize, usize),
    FenceClose,
    Code,
    Table,
    Inline(Open),
}

pub struct Markdown {
    mode: Mode,
    sanitizer: Sanitizer,
    reflow: Reflow,
    line: String,
    open: Option<Open>,
    hold: Option<Hold>,
    fence: Option<(char, usize, usize)>,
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

    pub fn reset(&mut self) {
        *self = Self::new(self.mode);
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
            || self.hold.is_some();
        if !self.line.trim().is_empty() || self.open.is_some() {
            self.end_line(width, &mut out);
        }
        if let Some(held) = self.hold.take() {
            self.release(held, width, &mut out);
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
    /// `text` in the foreground colour `color`.
    fn coloured(&self, color: u8, text: &str) -> String {
        self.paint(&theme::fg(color), "39", text)
    }
    fn bar(&self) -> String {
        self.coloured(theme::BORDER, "│ ")
    }
    fn heading(&self, text: &str) -> String {
        self.paint(&format!("1;{}", theme::fg(theme::TITLE)), "0", text)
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
                    out.push_str(&format!("{BASE}{}\n", self.coloured(theme::BORDER, &rule)));
                }
                Some(Kind::FenceOpen(ch, len, ws)) => self.fence = Some((ch, len, ws)),
                Some(Kind::FenceClose) => self.fence = None,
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
        let indent = format!("{BASE}{}  ", sp(self.fence.map_or(0, |f| f.2)));
        let text = self.line.clone();
        let strip = self.fence.map_or(0, |f| f.2);
        // Only spaces are part of a fence's indent; other whitespace is content.
        let kept = text.bytes().take_while(|b| *b == b' ').count();
        let text = text[kept.min(strip)..].to_owned();
        let body = text.trim_start();
        let lead = &text[..text.len() - body.len()];
        let styled = format!("{lead}{}\n", self.coloured(theme::CODE, body));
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
                    && !open.heading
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
        let heading = self.open.as_ref().is_some_and(|o| o.heading);
        let text = if heading {
            self.heading(&self.inline(body, true))
        } else {
            self.inline(body, false)
        };
        let (cw, cont) = self.content(width);
        out.push_str(&self.reflow.push(&format!("{lead}{text}"), cw, &cont));
    }

    fn decide(&mut self, complete: bool, width: usize, out: &mut String) -> Kind {
        // Taken, not cloned: a long line is judged on every chunk.
        let line = std::mem::take(&mut self.line);
        let kind = self.decide_line(&line, complete, width, out);
        self.line = line;
        kind
    }

    fn decide_line(&mut self, line: &str, complete: bool, width: usize, out: &mut String) -> Kind {
        if let Some((ch, len, _)) = self.fence {
            if !complete {
                return Kind::Wait;
            }
            let t = line.trim();
            let close = t.chars().all(|c| c == ch) && t.chars().count() >= len;
            return if close { Kind::FenceClose } else { Kind::Code };
        }
        let t = line.trim_start();
        let ws = line.len() - t.len();
        if t.is_empty() {
            if !complete {
                return Kind::Wait;
            }
            self.end_table(width, out);
            return Kind::Blank;
        }
        if !self.table.is_empty() {
            if t.starts_with('|') {
                return if complete { Kind::Table } else { Kind::Wait };
            }
            self.end_table(width, out);
        }
        // Block quotes: any number of `>` markers, each with one optional space.
        let (mut quotes, mut off) = (0, 0);
        if ws <= 3 {
            off = ws;
            while line[off..].starts_with('>') {
                quotes += 1;
                off += 1;
                if line[off..].starts_with(' ') {
                    off += 1;
                }
            }
            if quotes == 0 {
                off = 0;
            }
        }
        let inner = &line[off..];
        let it = inner.trim_start();
        let iws = inner.len() - it.len();
        if it.is_empty() {
            return if complete { Kind::Blank } else { Kind::Wait };
        }
        let at = off + iws;
        let prefix = format!("{BASE}{}", self.bar().repeat(quotes));
        let first = it.chars().next().unwrap();
        let wait = |kind| if complete { kind } else { Kind::Wait };
        let para = |start: usize| {
            let indent = format!("{prefix}{}", sp(iws.min(12)));
            Kind::Inline(Open {
                plain: true,
                quotes,
                ..Open::new(indent.clone(), indent, start)
            })
        };
        let item = |this: &Self, marker: &str, start: usize| {
            let lead = format!("{prefix}{}", sp(iws.min(12)));
            Kind::Inline(Open {
                quotes,
                ..Open::new(
                    format!("{lead}{} ", this.coloured(theme::ACCENT, marker)),
                    format!("{lead}{}", sp(cells(marker) + 1)),
                    start,
                )
            })
        };
        if quotes == 0 && (it.starts_with("```") || it.starts_with("~~~")) {
            let len = it.chars().take_while(|c| *c == first).count();
            return wait(Kind::FenceOpen(first, len, ws.min(12)));
        }
        if first == '#' {
            let n = it.chars().take_while(|c| *c == '#').count();
            let after = &it[n..];
            if n <= 6 && (after.is_empty() || after.starts_with(' ')) {
                if after.is_empty() && !complete {
                    return Kind::Wait;
                }
                let start = at + n + after.len() - after.trim_start().len();
                let indent = prefix.clone();
                return Kind::Inline(Open {
                    heading: true,
                    quotes,
                    ..Open::new(indent.clone(), indent, start.min(line.len()))
                });
            }
        }
        if matches!(first, '-' | '*' | '+') && it[1..].starts_with(' ') {
            return item(self, &first.to_string(), at + 2);
        }
        let tt = it.trim_end();
        if matches!(first, '-' | '*' | '_') && tt.chars().all(|c| c == first) {
            if complete && tt.len() >= 3 {
                return Kind::Rule;
            }
            if !complete {
                return Kind::Wait;
            }
        }
        if !complete && it.len() == 1 && first == '+' {
            return Kind::Wait;
        }
        if !complete && matches!(first, '`' | '~') && tt.chars().all(|c| c == first) {
            return Kind::Wait;
        }
        let digits = it.bytes().take_while(u8::is_ascii_digit).count();
        if (1..=9).contains(&digits) {
            let after = &it[digits..];
            if after.is_empty() || after.len() == 1 && matches!(after, "." | ")") {
                if !complete {
                    return Kind::Wait;
                }
            } else if matches!(after.as_bytes()[0], b'.' | b')') && after[1..].starts_with(' ') {
                return item(self, &it[..=digits], at + digits + 2);
            }
        }
        if first == '|' && quotes == 0 {
            return wait(Kind::Table);
        }
        para(at)
    }

    // ---- inline --------------------------------------------------------

    fn inline(&self, text: &str, flat: bool) -> String {
        let styled = self.mode == Mode::Styled && !flat;
        let source = neutralize(text);
        let on = |code: &str| {
            if styled {
                format!("\x1b[{code}m")
            } else {
                String::new()
            }
        };
        let mut out = String::new();
        let mut links: Vec<(String, String)> = Vec::new();
        let mut clean = Sanitizer::default();
        for event in Parser::new_ext(&source, Options::ENABLE_STRIKETHROUGH) {
            match event {
                Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => {
                    if let Some((_, plain)) = links.last_mut() {
                        plain.push_str(&super::safe(&t));
                    }
                    // Entities can decode to escapes, so filter after parsing.
                    clean.push(&t, &mut out);
                }
                Event::Code(c) => {
                    if let Some((_, plain)) = links.last_mut() {
                        plain.push_str(&super::safe(&c));
                    }
                    let mark = |out: &mut String, s: &str| out.push_str(s);
                    if styled {
                        mark(&mut out, &format!("\x1b[{}m", theme::fg(theme::CODE)));
                    } else if !flat {
                        mark(&mut out, "`");
                    }
                    clean.push(&c, &mut out);
                    if styled {
                        mark(&mut out, "\x1b[39m");
                    } else if !flat {
                        mark(&mut out, "`");
                    }
                }
                Event::SoftBreak | Event::HardBreak => out.push(' '),
                Event::Start(Tag::Emphasis) => out.push_str(&on("3")),
                Event::End(TagEnd::Emphasis) => out.push_str(&on("23")),
                Event::Start(Tag::Strong) => out.push_str(&on("1")),
                Event::End(TagEnd::Strong) => out.push_str(&on("22")),
                Event::Start(Tag::Strikethrough) => out.push_str(&on("9")),
                Event::End(TagEnd::Strikethrough) => out.push_str(&on("29")),
                Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                    links.push((super::safe(&dest_url), String::new()));
                    out.push_str(&on(&theme::fg(theme::LINK)));
                }
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    out.push_str(&on("39"));
                    if let Some((url, plain)) = links.pop() {
                        let bare = url.strip_prefix("mailto:").unwrap_or(&url);
                        if !url.is_empty() && plain != url && plain != bare {
                            let url = if styled {
                                format!("\x1b[2m{url}\x1b[22m")
                            } else {
                                url
                            };
                            out.push_str(&format!(" ({url})"));
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    // ---- tables --------------------------------------------------------

    fn end_table(&mut self, width: usize, out: &mut String) {
        let rows = std::mem::take(&mut self.table);
        if rows.is_empty() {
            return;
        }
        match self.render_table(&rows, width) {
            Some(lines) => lines.iter().for_each(|l| out.push_str(&format!("{l}\n"))),
            None => {
                for row in &rows {
                    let text = self.inline(row, false);
                    out.push_str(&self.reflow.push(
                        &format!("{text}\n"),
                        width.saturating_sub(4).max(8),
                        BASE,
                    ));
                }
            }
        }
    }

    fn render_table(&self, rows: &[String], width: usize) -> Option<Vec<String>> {
        let header = split_row(&rows[0]);
        let delimiter = split_row(rows.get(1)?);
        let n = header.len();
        let valid = |c: &String| {
            let c = c.trim_matches(':');
            !c.is_empty() && c.chars().all(|ch| ch == '-')
        };
        if n == 0 || delimiter.len() != n || !delimiter.iter().all(valid) {
            return None;
        }
        let align: Vec<u8> = delimiter
            .iter()
            .map(|c| match (c.starts_with(':'), c.ends_with(':')) {
                (true, true) => b'c',
                (false, true) => b'r',
                _ => b'l',
            })
            .collect();
        let mut table: Vec<Vec<String>> = vec![header];
        for row in &rows[2..] {
            let mut cols = split_row(row);
            cols.resize(n, String::new());
            table.push(cols);
        }
        let styled: Vec<Vec<String>> = table
            .iter()
            .map(|row| row.iter().map(|c| self.inline(c, false)).collect())
            .collect();
        let widest =
            |f: fn(&str) -> usize, c: usize| styled.iter().map(|r| f(&r[c])).max().unwrap_or(0);
        let longest_word = |s: &str| s.split(' ').map(cells).max().unwrap_or(0);
        let mut w: Vec<usize> = (0..n).map(|c| widest(cells, c).max(1)).collect();
        let floors: Vec<usize> = (0..n).map(|c| widest(longest_word, c).max(1)).collect();
        let avail = width.saturating_sub(4);
        let separators = 3 * (n - 1);
        // Shrink the widest column first, never below its longest word.
        while w.iter().sum::<usize>() + separators > avail {
            match (0..n).filter(|&c| w[c] > floors[c]).max_by_key(|&c| w[c]) {
                Some(c) => w[c] -= 1,
                None => break,
            }
        }
        if w.iter().sum::<usize>() + separators > avail {
            return Some(self.record_lines(&table, width));
        }
        let border = self.coloured(theme::BORDER, " │ ");
        let mut lines = Vec::new();
        for (r, row) in styled.iter().enumerate() {
            let wrapped: Vec<Vec<String>> = (0..n)
                .map(|c| {
                    let mut reflow = Reflow::default();
                    let mut text = reflow.push(&row[c], w[c], "");
                    text.push_str(&reflow.finish(w[c], ""));
                    // Each line stands alone: its styles end before the padding
                    // and the border, and begin again on the next line.
                    text.split('\n').map(str::to_owned).collect()
                })
                .collect();
            let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
            for i in 0..height {
                let mut parts = Vec::new();
                for c in 0..n {
                    let mut cell = wrapped[c].get(i).cloned().unwrap_or_default();
                    if r == 0 {
                        cell = self.paint("1", "22", &cell);
                    }
                    let gap = w[c].saturating_sub(cells(&cell));
                    parts.push(match align[c] {
                        b'r' => format!("{}{cell}", sp(gap)),
                        b'c' => format!("{}{cell}{}", sp(gap / 2), sp(gap - gap / 2)),
                        _ if c + 1 == n => cell,
                        _ => format!("{cell}{}", sp(gap)),
                    });
                }
                lines.push(
                    format!("{BASE}{}", parts.join(&border))
                        .trim_end()
                        .to_owned(),
                );
            }
            if r == 0 {
                // Each piece is painted on its own, so none inherits another's end.
                let rule: Vec<String> = w
                    .iter()
                    .map(|&n| self.coloured(theme::BORDER, &"─".repeat(n)))
                    .collect();
                let joint = self.coloured(theme::BORDER, "─┼─");
                lines.push(format!("{BASE}{}", rule.join(&joint)));
            }
        }
        Some(lines)
    }

    /// One "header: value" line per cell, for tables that cannot fit.
    fn record_lines(&self, table: &[Vec<String>], width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        for (r, row) in table[1..].iter().enumerate() {
            if r > 0 {
                lines.push(String::new());
            }
            for (c, value) in row.iter().enumerate() {
                let name = self.paint("1", "22", &self.inline(&table[0][c], true));
                let text = format!("{name}: {}\n", self.inline(value, false));
                let mut reflow = Reflow::default();
                reflow.set_first_indent(BASE.to_owned());
                let mut wrapped = reflow.push(&text, width.saturating_sub(6).max(8), "      ");
                wrapped.push_str(&reflow.finish(width, "      "));
                lines.extend(wrapped.trim_end().split('\n').map(str::to_owned));
            }
        }
        lines
    }
}

fn split_row(row: &str) -> Vec<String> {
    let row = row.trim();
    let row = row.strip_prefix('|').unwrap_or(row);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = row.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => cell.push_str("\\|"),
            '|' => cells.push(std::mem::take(&mut cell).trim().to_owned()),
            c => cell.push(c),
        }
    }
    if !cell.trim().is_empty() {
        cells.push(cell.trim().to_owned());
    }
    cells
}

/// Keep a line start from being read as block syntax when parsed on its own.
fn neutralize(text: &str) -> String {
    let first = text.chars().next();
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let spaced = |c: char| first == Some(c) && text.chars().nth(1).is_none_or(char::is_whitespace);
    let rule = text.chars().all(|c| "*_-=".contains(c)) && !text.is_empty();
    if matches!(first, Some('#' | '>' | '-' | '+' | '=' | '|'))
        || spaced('*')
        || spaced('_')
        || rule
    {
        format!("\\{text}")
    } else if (1..=9).contains(&digits) && matches!(text.as_bytes().get(digits), Some(b'.' | b')'))
    {
        format!("{}\\{}", &text[..digits], &text[digits..])
    } else if (first == Some('[') && text.contains("]:"))
        || text.starts_with("```")
        || text.starts_with("~~~")
        || text.starts_with("    ")
    {
        format!("\\{text}")
    } else {
        text.to_owned()
    }
}

/// An incremental scan of one line for the end of the next word-boundary
/// segment whose emphasis, code and link spans are all closed. It keeps its
/// state between chunks, so each byte of a line is looked at once.
#[derive(Clone)]
struct Scan {
    /// Where the segment being scanned starts, and how far the scan has read.
    from: usize,
    pos: usize,
    code: usize,
    /// How many `[` of a link text are open, and how many `(` of a link
    /// destination.
    brackets: usize,
    parens: usize,
    word: bool,
    prev: char,
    /// Open emphasis, strike-through and so on: the delimiter and how many of it.
    stack: Vec<(char, usize)>,
    /// Inside a delimiter run too long to mean anything.
    literal: Option<char>,
}

impl Scan {
    fn at(from: usize) -> Self {
        Self {
            from,
            pos: from,
            code: 0,
            brackets: 0,
            parens: 0,
            word: false,
            prev: ' ',
            stack: Vec::new(),
            literal: None,
        }
    }

    /// No span is open.
    fn balanced(&self) -> bool {
        self.code == 0 && self.brackets == 0 && self.parens == 0 && self.stack.is_empty()
    }

    /// A closing delimiter run of `n` closes the nearest open one of its kind;
    /// what was opened inside it and never closed is dropped. What is left of
    /// the run may open a span.
    fn delimiter(&mut self, c: char, run: usize, next: char) {
        let (opens, closes) = (!next.is_whitespace(), !self.prev.is_whitespace());
        if c == '_' && self.prev.is_alphanumeric() && next.is_alphanumeric() {
            return;
        }
        let mut left = run;
        if closes {
            while left > 0 {
                let Some(k) = self.stack.iter().rposition(|(d, _)| *d == c) else {
                    break;
                };
                let n = left.min(self.stack[k].1);
                self.stack[k].1 -= n;
                left -= n;
                self.stack
                    .truncate(if self.stack[k].1 == 0 { k } else { k + 1 });
            }
        }
        if opens && left > 0 && self.stack.len() < STACK_CAP {
            self.stack.push((c, left));
        }
    }

    /// The end of the next closed segment of `text`, or `None` while the line
    /// may still extend it. Unless `last`, a delimiter run or a `]` at the very
    /// end waits for the next chunk, which may continue it.
    fn next_cut(&mut self, text: &str, last: bool) -> Option<usize> {
        loop {
            let at = self.pos;
            let rest = &text[at..];
            let c = rest.chars().next()?;
            if at - self.from >= SEGMENT_CAP {
                return Some(at);
            }
            if let Some(lit) = self.literal {
                if c == lit {
                    self.pos += 1;
                    continue;
                }
                self.literal = None;
            }
            let mark = matches!(c, '`' | '*' | '_' | '~');
            let run = if mark {
                rest.bytes()
                    .take(RUN_CAP + 1)
                    .take_while(|b| *b == c as u8)
                    .count()
            } else {
                1
            };
            if mark && run == rest.len() && !last {
                return None;
            }
            if run > RUN_CAP {
                self.literal = Some(c);
                self.pos += run;
                (self.prev, self.word) = (c, true);
                continue;
            }
            if self.code > 0 {
                if c == '`' && run == self.code {
                    self.code = 0;
                }
                self.pos += if c == '`' { run } else { c.len_utf8() };
                self.prev = c;
                continue;
            }
            let after = &rest[c.len_utf8().max(run)..];
            match c {
                '\\' => {
                    if after.is_empty() && !last {
                        return None;
                    }
                    self.pos += 1 + after.chars().next().map_or(0, char::len_utf8);
                }
                '`' => {
                    self.code = run;
                    self.pos += run;
                }
                '*' | '_' | '~' => {
                    let next = after.chars().next().unwrap_or(' ');
                    self.delimiter(c, run, next);
                    self.pos += run;
                }
                // A destination is read as it is: only its parentheses count.
                '(' if self.parens > 0 => {
                    self.parens += 1;
                    self.pos += 1;
                }
                ')' if self.parens > 0 => {
                    self.parens -= 1;
                    self.pos += 1;
                }
                _ if self.parens > 0 => self.pos += c.len_utf8(),
                '[' => {
                    self.brackets += 1;
                    self.pos += 1;
                }
                ']' if self.brackets > 0 => {
                    if after.is_empty() && !last {
                        return None;
                    }
                    self.brackets -= 1;
                    self.pos += 1;
                    if after.starts_with('(') {
                        self.parens = 1;
                        self.pos += 1;
                    }
                }
                c if c.is_whitespace() => {
                    if self.word && self.balanced() {
                        return Some(at);
                    }
                    self.pos += c.len_utf8();
                }
                c => self.pos += c.len_utf8(),
            }
            if !c.is_whitespace() {
                self.word = true;
            }
            self.prev = c;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ansi::Sgr;
    use super::*;

    const FIXTURE: &str = "## Short answer\n\nSpringBoard isn't dying because of your app — every crash today is the **XCTest automation harness inside SpringBoard** (`XCTAutomationSupport`) dereferencing a null pointer while it sets up an accessibility session for the UI test runner.\n\n| Time | Exception |\n|---|---|\n| 10:37:34, 14:03:56, 14:04:47 ×2, 21:05:11, 21:05:54, **21:21:49** | `EXC_BAD_ACCESS (SIGSEGV)` / `KERN_INVALID_ADDRESS at 0x0000000000000020` |\n| 09:12:01 | `EXC_BAD_ACCESS` |\n\n- **It's the Simulator, not an iPhone**: `parentProc: launchd_sim`, `responsibleProc: SimulatorTrampoline`, and the device is a CoreSimulator device, so nothing here touches real hardware.\n- **Identical faulting stack in all 7** (thread 10, `com.apple.root.user-initiated-qos`):\n  ```\n  XCTAutomationSupport  __66-[XCTAutomationSession initWithAccessibilityFramework:dataSource:]_block_invoke+192\n  libdispatch           _dispatch_call_block_and_release\n  ```\n1. **Cut the parallelism** — run 2 shards instead of 4, which keeps `snake_case_words` and 2 * 3 * 4 intact. Four simultaneous `XCUIApplication`/automation-session attachments race inside the harness.\n2. See [the radar](https://example.com/radar/12345) for details.\n";

    fn render(doc: &str, mode: Mode, width: usize, chunk: usize) -> String {
        let mut md = Markdown::new(mode);
        let mut out = String::new();
        let chars: Vec<char> = doc.chars().collect();
        for piece in chars.chunks(chunk.max(1)) {
            out.push_str(&md.push(&piece.iter().collect::<String>(), width));
        }
        out.push_str(&md.finish(width));
        out
    }
    fn plain(doc: &str, width: usize) -> String {
        render(doc, Mode::Plain, width, usize::MAX)
    }

    fn strip(text: &str) -> String {
        console::strip_ansi_codes(text).into_owned()
    }

    #[test]
    fn headings_lose_their_hashes_and_paragraphs_wrap() {
        let text = plain(
            "# Title\n\n### Sub *head*\n\none two three four five six seven\n",
            24,
        );
        assert_eq!(
            text,
            "    Title\n\n    Sub head\n\n    one two three four\n    five six seven\n"
        );
        let styled = render("## Hi\n", Mode::Styled, 40, usize::MAX);
        assert_eq!(styled, "    \x1b[1;38;5;153mHi\x1b[0m\n");
    }

    #[test]
    fn lists_keep_markers_and_hang_wrapped_lines() {
        let text = plain(
            "- alpha beta gamma delta\n  - nested item that wraps around\n10. ten ten ten ten ten\n",
            22,
        );
        assert_eq!(
            text,
            "    - alpha beta gamma\n      delta\n      - nested item\n        that wraps\n        around\n    10. ten ten ten\n        ten ten\n"
        );
    }

    #[test]
    fn quotes_get_a_bar_and_rules_a_line() {
        assert_eq!(
            plain("> quoted *text*\n> > deeper\n", 40),
            "    │ quoted text\n    │ │ deeper\n"
        );
        assert_eq!(plain("---\n", 20), format!("    {}\n", "─".repeat(16)));
        assert_eq!(plain("a - b\n- - -\n", 40), "    a - b\n    - - -\n");
    }

    #[test]
    fn fenced_code_is_verbatim_and_soft_wraps_with_its_indent() {
        let doc = "```rust\nlet  **x** = `a`;   // a long trailing comment here\n  indented\n```\nafter\n";
        let text = plain(doc, 30);
        assert_eq!(
            text,
            "      let  **x** = `a`;   // a\n      long trailing comment\n      here\n        indented\n    after\n"
        );
        assert!(!text.contains("```"));
    }

    #[test]
    fn an_indented_fence_strips_spaces_and_never_cuts_a_character() {
        for wide in ['\u{3000}', '\u{a0}', '\u{e9}'] {
            let doc = format!("  ```\n{wide}x\n  {wide}y\n    z\n  ```\n");
            let text = plain(&doc, 40);
            assert_eq!(
                text,
                format!("        {wide}x\n        {wide}y\n          z\n"),
                "{wide:?}"
            );
        }
    }

    #[test]
    fn inline_elements_and_emphasis_edge_cases() {
        let text = render(
            "**b** *i* `c *x*` snake_case_words 2 * 3 * 4 \\*lit\\* [t](http://u) <http://a.b> ~~s~~\n",
            Mode::Styled,
            200,
            usize::MAX,
        );
        assert!(text.contains("\x1b[1mb\x1b[22m"));
        assert!(text.contains("\x1b[3mi\x1b[23m"));
        assert!(text.contains("\x1b[38;5;180mc *x*\x1b[39m"));
        let flat = strip(&text);
        assert!(
            flat.contains("snake_case_words 2 * 3 * 4 *lit* t (http://u) http://a.b s"),
            "{flat}"
        );
    }

    #[test]
    fn tables_align_wrap_cells_and_fall_back_to_records() {
        let doc =
            "| Name | Note |\n|:--|--:|\n| a | one two three four five six |\n| bb | x |\nafter\n";
        assert_eq!(
            plain(doc, 26),
            "    Name │            Note\n    ─────┼────────────────\n    a    │   one two three\n         │   four five six\n    bb   │               x\n    after\n"
        );
        let narrow = plain(
            "| Name | Note |\n|--|--|\n| al | one two three four |\n",
            15,
        );
        assert_eq!(
            narrow,
            "    Name: al\n    Note: one\n      two three\n      four"
        );
        assert_eq!(plain("| not a table |\n", 40), "    | not a table |");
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
    fn links_with_nested_brackets_and_parentheses_stay_whole() {
        for (doc, expected) in [
            (
                "see [a [b] c](http://u) end\n",
                "    see a [b] c (http://u) end\n",
            ),
            (
                "[x [y [z] w] v](http://u) end\n",
                "    x [y [z] w] v (http://u) end\n",
            ),
            (
                "[t](http://x/a(b) \"ti tle\") end\n",
                "    t (http://x/a(b)) end\n",
            ),
            (
                "[a [b](http://i) c](http://o) end\n",
                "    [a b (http://i) c](http://o) end\n",
            ),
            ("array[0] and x[1] done\n", "    array[0] and x[1] done\n"),
        ] {
            for chunk in [usize::MAX, 1, 3] {
                assert_eq!(
                    render(doc, Mode::Plain, 80, chunk),
                    expected,
                    "{doc:?} {chunk}"
                );
            }
        }
        // Wrapped, the link text is still one styled run.
        let out = render("[a [b] c d e](http://u)\n", Mode::Styled, 80, 1);
        assert!(out.contains("\x1b[38;5;75ma [b] c d e\x1b[39m"), "{out:?}");
    }

    #[test]
    fn bidirectional_overrides_are_dropped_from_text_and_link_urls() {
        let out = render(
            "a \u{202e}b [x](http://e.com/\u{202e}gpj.exe) \u{2066}c\n",
            Mode::Styled,
            80,
            3,
        );
        assert!(!out.contains(['\u{202e}', '\u{2066}']), "{out:?}");
        assert!(strip(&out).contains("http://e.com/gpj.exe"));
    }

    #[test]
    fn output_is_identical_for_any_chunk_boundaries() {
        let extra = "# Head\n> quote **bold\n> more** x\n---\n  - nested `co de` [l\nink](http://x) tail\n\n```\ncode  line\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n- **unclosed bold\n";
        let spans = "Some **bold that\nruns over *two\nlines* and\nmore** done\n- item with `code\n  span` and ~~gone\n  text~~ end\n\n**never\nclosed\n\n*a\nb\nc\nd\ne\nf* last\n> *quoted\n> span* ok\n**held\n# heading\nafter\n";
        for doc in [FIXTURE, extra, spans] {
            for mode in [Mode::Plain, Mode::Styled, Mode::Raw] {
                let whole = render(doc, mode, 60, usize::MAX);
                let mut seed = 7u64;
                for _ in 0..40 {
                    let mut md = Markdown::new(mode);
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
            let rows: Vec<&str> = flat.lines().filter(|l| l.contains(" │ ")).collect();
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
            assert!(
                code.iter()
                    .all(|l| l.starts_with("        ") && !l.starts_with("         ")),
                "{code:?}"
            );
            assert!(flat.lines().any(
                |l| l.trim() == "initWithAccessibilityFramework:dataSource:]_block_invoke+192"
            ));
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

    fn timed(doc: &str, chunk: usize) -> (std::time::Duration, String) {
        let start = Instant::now();
        let out = render(doc, Mode::Styled, 80, chunk);
        (start.elapsed(), out)
    }

    #[test]
    fn a_long_unbroken_token_renders_in_linear_time() {
        for token in ["a".repeat(1 << 20), "aB3+/".repeat(1 << 18)] {
            for chunk in [usize::MAX, 32] {
                let (took, out) = timed(&token, chunk);
                assert!(took < Duration::from_secs(2), "{chunk}: {took:?}");
                let kept: String = strip(&out).chars().filter(|c| !c.is_whitespace()).collect();
                assert_eq!(kept, token, "{chunk}");
            }
        }
        // Delimiters and brackets in a flood do not slow the scan either.
        for token in [
            "*a".repeat(1 << 17),
            "[(".repeat(1 << 17),
            "`*".repeat(1 << 17),
        ] {
            let (took, _) = timed(&token, 32);
            assert!(took < Duration::from_secs(2), "{took:?}");
        }
    }

    #[test]
    fn nested_emphasis_is_styled_not_printed() {
        for (doc, styled) in [
            ("**a *b* c**", "\x1b[1ma \x1b[3mb\x1b[23m c\x1b[22m"),
            ("*a **b** c*", "\x1b[3ma \x1b[1mb\x1b[22m c\x1b[23m"),
            ("***both***", "\x1b[3m\x1b[1mboth\x1b[22m\x1b[23m"),
            ("~~a **b** c~~", "\x1b[9ma \x1b[1mb\x1b[22m c\x1b[29m"),
            ("__a _b_ c__", "\x1b[1ma \x1b[3mb\x1b[23m c\x1b[22m"),
        ] {
            let out = render(&format!("{doc}\n"), Mode::Styled, 80, usize::MAX);
            assert!(out.contains(styled), "{doc}: {out:?}");
            assert!(!strip(&out).contains(['*', '_', '~']), "{doc}: {out:?}");
            assert_eq!(out, render(&format!("{doc}\n"), Mode::Styled, 80, 1));
        }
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
    fn styles_close_before_cell_padding_and_borders() {
        let doc = "| head | note |\n|--|--|\n| ~~aaa bbb ccc ddd~~ | **one two three four five** x |\n| [link text here](http://u) | `code here and there` |\n";
        for width in [24, 30, 40] {
            let out = render(doc, Mode::Styled, width, usize::MAX);
            let border = "\x1b[38;5;240m \u{2502} \x1b[39m";
            let mut wrapped = false;
            for line in out.lines() {
                if !line.contains('\u{2502}') {
                    continue;
                }
                for piece in line.split(border) {
                    assert!(Sgr::of(piece).is_plain(), "{width}: {piece:?} in {line:?}");
                }
                wrapped |= line.contains("\x1b[0m");
            }
            assert!(wrapped, "{width}: nothing wrapped\n{out:?}");
            assert!(strip(&out).lines().all(|l| cells(l) <= width), "{width}");
        }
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

    #[test]
    fn the_table_rule_keeps_its_colour_after_every_joint() {
        let out = render(
            "| a | b |\n|--|--|\n| 1 | 2 |\n",
            Mode::Styled,
            40,
            usize::MAX,
        );
        let rule = out.lines().nth(1).unwrap();
        assert_eq!(
            rule,
            "    \x1b[38;5;240m\u{2500}\x1b[39m\x1b[38;5;240m\u{2500}\u{253c}\u{2500}\x1b[39m\x1b[38;5;240m\u{2500}\x1b[39m"
        );
    }
}
