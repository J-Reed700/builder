//! Direct Markdown → `ratatui::Line` + `OSC 8` hyperlink layout engine for the
//! workspace column ([`super::render::grid`]), zero-alloc grapheme wrapping,
//! and grapheme-safe text truncation.
//!
//! Parses Markdown directly via `pulldown-cmark` and highlights code blocks via
//! `tree-sitter-highlight` (`highlight::highlight_block_spans`), eliminating
//! double-serialization through ANSI strings while preserving `OSC 8` links,
//! `CROSSED_OUT`, and `underline_color`.

use super::render::grid::{Ink, TEXT_INSET, TEXT_MARGIN};
use crate::terminal::ui::{
    ansi::is_safe_osc8_url,
    fx::to_ratatui_color,
    markdown::highlight::highlight_block_spans,
    safe,
    theme::{Color as ThemeColor, Theme},
};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// One clickable `OSC 8` hyperlink span relative to column 0 of a rendered line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineLink {
    pub start_col: usize,
    pub end_col: usize,
    pub url: String,
}

/// A rendered Ratatui line paired with its column-aligned `OSC 8` hyperlinks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyledLine {
    pub line: Line<'static>,
    pub links: Vec<LineLink>,
}

impl StyledLine {
    pub fn plain(line: Line<'static>) -> Self {
        Self {
            line,
            links: Vec::new(),
        }
    }

    pub fn with_links(line: Line<'static>, links: Vec<LineLink>) -> Self {
        Self { line, links }
    }

    pub fn width(&self) -> usize {
        self.line.width()
    }
}

/// Render Markdown directly into `Vec<Line<'static>>` (compatibility wrapper
/// around [`render_markdown_styled`]).
pub fn render_markdown_lines(markdown_text: &str, width: usize, ink: Ink) -> Vec<Line<'static>> {
    render_markdown_styled(
        markdown_text,
        width,
        ink,
        crate::terminal::ui::theme::current(),
    )
    .into_iter()
    .map(|sl| sl.line)
    .collect()
}

/// Render Markdown directly into `StyledLine`s (`Line<'static>` + `OSC 8`
/// hyperlink spans) over a column `width` cells wide, without any intermediate
/// ANSI serialization pass.
pub fn render_markdown_styled(
    markdown_text: &str,
    width: usize,
    ink: Ink,
    theme: Theme,
) -> Vec<StyledLine> {
    let width = width.max(16);
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(markdown_text, options);

    let mut builder = MdBuilder::new(width, ink, theme);
    for event in parser {
        builder.push(event);
    }
    builder.finish()
}

struct InlinePiece {
    text: String,
    style: RStyle,
    url: Option<String>,
}

#[derive(Clone, Debug)]
enum ListKind {
    Unordered,
    Ordered(u64),
}

struct TableBuilder {
    alignments: Vec<Alignment>,
    header: Vec<Vec<InlinePiece>>,
    rows: Vec<Vec<Vec<InlinePiece>>>,
    current_row: Vec<Vec<InlinePiece>>,
    current_cell: Vec<InlinePiece>,
    in_head: bool,
}

struct MdBuilder {
    width: usize,
    ink: Ink,
    theme: Theme,
    out: Vec<StyledLine>,

    // Block state
    blockquote_depth: usize,
    list_stack: Vec<ListKind>,
    pending_list_marker: Option<String>,
    heading_level: Option<HeadingLevel>,
    in_code_block: Option<(String, String)>,
    table: Option<TableBuilder>,

    // Inline state
    inline_pieces: Vec<InlinePiece>,
    strong_depth: usize,
    emphasis_depth: usize,
    strike_depth: usize,
    link_stack: Vec<(String, String)>,
    has_pending_block: bool,
}

impl MdBuilder {
    fn new(width: usize, ink: Ink, theme: Theme) -> Self {
        Self {
            width,
            ink,
            theme,
            out: Vec::new(),
            blockquote_depth: 0,
            list_stack: Vec::new(),
            pending_list_marker: None,
            heading_level: None,
            in_code_block: None,
            table: None,
            inline_pieces: Vec::new(),
            strong_depth: 0,
            emphasis_depth: 0,
            strike_depth: 0,
            link_stack: Vec::new(),
            has_pending_block: false,
        }
    }

    fn base_style(&self) -> RStyle {
        self.ink.on(self.ink.primary, self.ink.canvas)
    }

    fn current_inline_style(&self) -> RStyle {
        if !self.ink.styled {
            return RStyle::default();
        }
        let mut style = if let Some(level) = self.heading_level {
            let p = self.theme.palette;
            match level {
                HeadingLevel::H1 => self
                    .ink
                    .bold(rcolor(p.heading_h1, self.theme), self.ink.canvas)
                    .add_modifier(Modifier::UNDERLINED),
                HeadingLevel::H2 => self
                    .ink
                    .bold(rcolor(p.heading_h2, self.theme), self.ink.canvas),
                HeadingLevel::H3 => self
                    .ink
                    .bold(rcolor(p.heading_h3, self.theme), self.ink.canvas),
                _ => self
                    .ink
                    .bold(rcolor(p.heading_h3, self.theme), self.ink.canvas)
                    .add_modifier(Modifier::DIM),
            }
        } else {
            self.base_style()
        };
        if !self.link_stack.is_empty() {
            style = style
                .fg(rcolor(self.theme.palette.link, self.theme))
                .add_modifier(Modifier::UNDERLINED);
        }
        if self.strong_depth > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.emphasis_depth > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.strike_depth > 0 {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        style
    }

    fn active_link_url(&self) -> Option<String> {
        self.link_stack
            .last()
            .map(|(url, _)| url)
            .filter(|url| is_safe_osc8_url(url))
            .cloned()
    }

    fn push_blank_if_needed(&mut self) {
        if !self.out.is_empty() && !is_blank_styled(self.out.last().unwrap()) {
            self.out.push(StyledLine::plain(Line::from(Span::styled(
                "",
                self.base_style(),
            ))));
        }
    }

    fn push(&mut self, event: Event<'_>) {
        if let Some((_, ref mut code)) = self.in_code_block {
            match event {
                Event::Text(t) | Event::Code(t) => code.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    let (lang, body) = self.in_code_block.take().unwrap();
                    self.emit_code_block(&lang, &body);
                }
                _ => {}
            }
            return;
        }

        match event {
            Event::Start(Tag::Paragraph) => {
                if self.list_stack.is_empty() {
                    self.push_blank_if_needed();
                }
                self.has_pending_block = true;
            }
            Event::End(TagEnd::Paragraph) => {
                self.flush_inline();
                self.has_pending_block = false;
            }
            Event::Start(Tag::Heading { level, .. }) => {
                self.flush_inline();
                self.push_blank_if_needed();
                self.heading_level = Some(level);
                self.has_pending_block = true;
            }
            Event::End(TagEnd::Heading(_)) => {
                self.flush_inline();
                self.heading_level = None;
                self.has_pending_block = false;
            }
            Event::Start(Tag::BlockQuote(_)) => {
                self.flush_inline();
                if self.blockquote_depth == 0 {
                    self.push_blank_if_needed();
                }
                self.blockquote_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                self.flush_inline();
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                self.flush_inline();
                self.push_blank_if_needed();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .trim()
                        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '{'))
                        .next()
                        .unwrap_or("")
                        .to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.in_code_block = Some((lang, String::new()));
            }
            Event::Start(Tag::List(first)) => {
                self.flush_inline();
                if self.list_stack.is_empty() {
                    self.push_blank_if_needed();
                }
                self.list_stack.push(match first {
                    Some(start) => ListKind::Ordered(start),
                    None => ListKind::Unordered,
                });
            }
            Event::End(TagEnd::List(_)) => {
                self.flush_inline();
                self.list_stack.pop();
            }
            Event::Start(Tag::Item) => {
                self.flush_inline();
                let marker = match self.list_stack.last_mut() {
                    Some(ListKind::Ordered(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => "• ".to_owned(),
                };
                self.pending_list_marker = Some(marker);
                self.has_pending_block = true;
            }
            Event::End(TagEnd::Item) => {
                self.flush_inline();
                self.pending_list_marker = None;
                self.has_pending_block = false;
            }
            Event::TaskListMarker(checked) => {
                let mark = if checked { "✓ " } else { "○ " };
                self.pending_list_marker = Some(mark.to_owned());
            }
            Event::Rule => {
                self.flush_inline();
                self.push_blank_if_needed();
                let rule_len = self
                    .width
                    .saturating_sub(usize::from(TEXT_MARGIN))
                    .clamp(4, 72);
                let spans = vec![
                    inset(self.base_style()),
                    Span::styled(
                        "─".repeat(rule_len),
                        self.ink.on(self.ink.faint, self.ink.canvas),
                    ),
                ];
                self.out.push(StyledLine::plain(Line::from(spans)));
            }
            Event::Start(Tag::Table(alignments)) => {
                self.flush_inline();
                self.push_blank_if_needed();
                self.table = Some(TableBuilder {
                    alignments,
                    header: Vec::new(),
                    rows: Vec::new(),
                    current_row: Vec::new(),
                    current_cell: Vec::new(),
                    in_head: false,
                });
            }
            Event::Start(Tag::TableHead) => {
                if let Some(table) = self.table.as_mut() {
                    table.in_head = true;
                    table.current_row.clear();
                }
            }
            Event::End(TagEnd::TableHead) => {
                if let Some(table) = self.table.as_mut() {
                    table.header = std::mem::take(&mut table.current_row);
                    table.in_head = false;
                }
            }
            Event::Start(Tag::TableRow) => {
                if let Some(table) = self.table.as_mut() {
                    table.current_row.clear();
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(table) = self.table.as_mut() {
                    let row = std::mem::take(&mut table.current_row);
                    if table.in_head {
                        table.header = row;
                    } else {
                        table.rows.push(row);
                    }
                }
            }
            Event::Start(Tag::TableCell) => {
                if let Some(table) = self.table.as_mut() {
                    table.current_cell.clear();
                }
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(table) = self.table.as_mut() {
                    let cell = std::mem::take(&mut table.current_cell);
                    table.current_row.push(cell);
                }
            }
            Event::End(TagEnd::Table) => {
                if let Some(table) = self.table.take() {
                    self.emit_table(table);
                }
            }
            Event::Start(Tag::Strong) => self.strong_depth += 1,
            Event::End(TagEnd::Strong) => self.strong_depth = self.strong_depth.saturating_sub(1),
            Event::Start(Tag::Emphasis) => self.emphasis_depth += 1,
            Event::End(TagEnd::Emphasis) => {
                self.emphasis_depth = self.emphasis_depth.saturating_sub(1);
            }
            Event::Start(Tag::Strikethrough) => self.strike_depth += 1,
            Event::End(TagEnd::Strikethrough) => {
                self.strike_depth = self.strike_depth.saturating_sub(1);
            }
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                let url = safe(&dest_url);
                self.link_stack.push((url, String::new()));
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some((url, plain_label)) = self.link_stack.pop() {
                    let bare = url.strip_prefix("mailto:").unwrap_or(&url);
                    if !url.is_empty() && plain_label != url && plain_label != bare {
                        let style = self.ink.on(self.ink.muted, self.ink.canvas);
                        self.push_inline_piece(format!(" ({url})"), style, None);
                    }
                }
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                let cleaned = safe(&text);
                if let Some((_, label)) = self.link_stack.last_mut() {
                    label.push_str(&cleaned);
                }
                let style = self.current_inline_style();
                let url = self.active_link_url();
                self.push_inline_piece(cleaned, style, url);
            }
            Event::Code(code) => {
                let cleaned = safe(&code);
                if let Some((_, label)) = self.link_stack.last_mut() {
                    label.push_str(&cleaned);
                }
                let url = self.active_link_url();
                if self.ink.styled {
                    let mut style = self
                        .ink
                        .on(rcolor(self.theme.palette.code, self.theme), self.ink.canvas);
                    if self.heading_level.is_some() || self.strong_depth > 0 {
                        style = style.add_modifier(Modifier::BOLD);
                    }
                    self.push_inline_piece(cleaned, style, url);
                } else {
                    let display = if self.heading_level.is_some() {
                        cleaned
                    } else {
                        format!("`{cleaned}`")
                    };
                    self.push_inline_piece(display, RStyle::default(), url);
                }
            }
            Event::SoftBreak => {
                let style = self.current_inline_style();
                let url = self.active_link_url();
                self.push_inline_piece(" ".to_owned(), style, url);
            }
            Event::HardBreak => {
                if self.table.is_some() {
                    let style = self.current_inline_style();
                    self.push_inline_piece(" ".to_owned(), style, None);
                } else {
                    self.flush_inline();
                }
            }
            _ => {}
        }
    }

    fn push_inline_piece(&mut self, text: String, style: RStyle, url: Option<String>) {
        if text.is_empty() {
            return;
        }
        let target = match self.table.as_mut() {
            Some(table) => &mut table.current_cell,
            None => &mut self.inline_pieces,
        };
        if let Some(last) = target.last_mut()
            && last.style == style
            && last.url == url
        {
            last.text.push_str(&text);
        } else {
            target.push(InlinePiece { text, style, url });
        }
    }

    fn flush_inline(&mut self) {
        if self.inline_pieces.is_empty() && self.pending_list_marker.is_none() {
            return;
        }
        let pieces = std::mem::take(&mut self.inline_pieces);
        let marker = self.pending_list_marker.take();
        let base = self.base_style();

        let mut first_prefix: Vec<Span<'static>> = vec![inset(base)];
        let mut cont_prefix: Vec<Span<'static>> = vec![inset(base)];

        if self.blockquote_depth > 0 {
            let bar_style = self.ink.on(self.ink.faint, self.ink.canvas);
            for _ in 0..self.blockquote_depth {
                first_prefix.push(Span::styled("│ ", bar_style));
                cont_prefix.push(Span::styled("│ ", bar_style));
            }
        }
        let list_indent = self.list_stack.len().saturating_sub(1) * 2;
        if list_indent > 0 {
            first_prefix.push(Span::styled(" ".repeat(list_indent), base));
            cont_prefix.push(Span::styled(" ".repeat(list_indent), base));
        }
        if let Some(marker) = marker {
            let mark_width = marker.width();
            let mark_color = match marker.trim() {
                "✓" => self.ink.success,
                "○" => self.ink.muted,
                _ => self.ink.accent,
            };
            first_prefix.push(Span::styled(
                marker,
                self.ink.on(mark_color, self.ink.canvas),
            ));
            cont_prefix.push(Span::styled(" ".repeat(mark_width), base));
        }

        let first_prefix_width: usize = first_prefix.iter().map(Span::width).sum();
        let body_width = self
            .width
            .saturating_sub(first_prefix_width + usize::from(TEXT_INSET))
            .max(8);

        let wrapped = wrap_inline_pieces(&pieces, body_width, base);
        for (idx, body) in wrapped.into_iter().enumerate() {
            let prefix = if idx == 0 {
                first_prefix.clone()
            } else {
                cont_prefix.clone()
            };
            let prefix_w: usize = prefix.iter().map(Span::width).sum();
            let mut spans = prefix;
            spans.extend(body.line.spans);
            let links = body
                .links
                .into_iter()
                .map(|link| LineLink {
                    start_col: link.start_col + prefix_w,
                    end_col: link.end_col + prefix_w,
                    url: link.url,
                })
                .collect();
            self.out
                .push(StyledLine::with_links(Line::from(spans), links));
        }
    }

    fn emit_code_block(&mut self, lang: &str, raw_code: &str) {
        let code = safe(raw_code);
        let code = code.strip_suffix('\n').unwrap_or(&code);
        let base = self.ink.on(self.ink.primary, self.ink.well);
        let highlighted = highlight_block_spans(lang, code, self.theme, self.ink.styled);
        let lang_trimmed = lang.trim();

        self.out.push(StyledLine::plain(self.ink.edge_line(
            "▄",
            self.width,
            self.ink.well,
        )));

        let code_body_max = self.width.saturating_sub(usize::from(TEXT_MARGIN)).max(8);

        for (line_idx, tokens) in highlighted.into_iter().enumerate() {
            let mut spans = Vec::with_capacity(tokens.len() + 3);
            for tok in tokens {
                let mut style = base;
                if self.ink.styled {
                    if let Some(color) = tok.color {
                        style = style.fg(rcolor(color, self.theme));
                    }
                    if tok.italic {
                        style = style.add_modifier(Modifier::ITALIC);
                    }
                }
                spans.push(Span::styled(tok.text, style));
            }
            let wrapped = wrap_code_spans(spans, code_body_max, base);
            for (sub_idx, mut row_spans) in wrapped.into_iter().enumerate() {
                row_spans.insert(0, inset(base));
                let row_width: usize = row_spans.iter().map(Span::width).sum();
                let show_tag = line_idx == 0 && sub_idx == 0 && !lang_trimmed.is_empty();
                let left = self.width.saturating_sub(row_width);
                let tag_width = lang_trimmed.width() + usize::from(TEXT_INSET);
                if show_tag && left > tag_width + 2 {
                    row_spans.push(Span::styled(" ".repeat(left - tag_width), base));
                    row_spans.push(Span::styled(
                        lang_trimmed.to_owned(),
                        self.ink.on(self.ink.muted, self.ink.well),
                    ));
                    row_spans.push(inset(base));
                } else if left > 0 {
                    row_spans.push(Span::styled(" ".repeat(left), base));
                }
                self.out.push(StyledLine::plain(Line::from(row_spans)));
            }
        }
        if code.is_empty() {
            self.out.push(StyledLine::plain(Line::from(Span::styled(
                " ".repeat(self.width),
                base,
            ))));
        }

        self.out.push(StyledLine::plain(self.ink.edge_line(
            "▀",
            self.width,
            self.ink.well,
        )));
    }

    fn emit_table(&mut self, table: TableBuilder) {
        let cols = table.header.len();
        if cols == 0 {
            return;
        }
        let base = self.base_style();
        let border_style = self.ink.on(self.ink.faint, self.ink.canvas);
        let avail = self.width.saturating_sub(usize::from(TEXT_MARGIN)).max(8);
        let separators = 3 * cols.saturating_sub(1);

        let all_rows: Vec<&Vec<Vec<InlinePiece>>> = std::iter::once(&table.header)
            .chain(table.rows.iter())
            .collect();

        let cell_width =
            |pieces: &[InlinePiece]| -> usize { pieces.iter().map(|p| p.text.width()).sum() };
        let cell_longest_word = |pieces: &[InlinePiece]| -> usize {
            let full: String = pieces.iter().map(|p| p.text.as_str()).collect();
            full.split_whitespace()
                .map(UnicodeWidthStr::width)
                .max()
                .unwrap_or(1)
        };

        let mut widths: Vec<usize> = (0..cols)
            .map(|c| {
                all_rows
                    .iter()
                    .filter_map(|r| r.get(c))
                    .map(|cell| cell_width(cell))
                    .max()
                    .unwrap_or(1)
                    .max(1)
            })
            .collect();
        let floors: Vec<usize> = (0..cols)
            .map(|c| {
                all_rows
                    .iter()
                    .filter_map(|r| r.get(c))
                    .map(|cell| cell_longest_word(cell))
                    .max()
                    .unwrap_or(1)
                    .max(1)
            })
            .collect();

        while widths.iter().sum::<usize>() + separators > avail {
            match (0..cols)
                .filter(|&c| widths[c] > floors[c])
                .max_by_key(|&c| widths[c])
            {
                Some(c) => widths[c] -= 1,
                None => break,
            }
        }

        // Narrow fallback: `Header: value` records.
        if widths.iter().sum::<usize>() + separators > avail {
            for (r_idx, row) in table.rows.iter().enumerate() {
                if r_idx > 0 {
                    self.push_blank_if_needed();
                }
                for (c, cell) in row.iter().enumerate() {
                    let mut combined = Vec::new();
                    if let Some(h) = table.header.get(c) {
                        for piece in h {
                            combined.push(InlinePiece {
                                text: piece.text.clone(),
                                style: piece.style.add_modifier(Modifier::BOLD),
                                url: piece.url.clone(),
                            });
                        }
                        combined.push(InlinePiece {
                            text: ": ".to_owned(),
                            style: base,
                            url: None,
                        });
                    }
                    for piece in cell {
                        combined.push(InlinePiece {
                            text: piece.text.clone(),
                            style: piece.style,
                            url: piece.url.clone(),
                        });
                    }
                    for wrapped in wrap_inline_pieces(&combined, avail, base) {
                        let mut spans = vec![inset(base)];
                        spans.extend(wrapped.line.spans);
                        let links = wrapped
                            .links
                            .into_iter()
                            .map(|l| LineLink {
                                start_col: l.start_col + usize::from(TEXT_INSET),
                                end_col: l.end_col + usize::from(TEXT_INSET),
                                url: l.url,
                            })
                            .collect();
                        self.out
                            .push(StyledLine::with_links(Line::from(spans), links));
                    }
                }
            }
            return;
        }

        for (r_idx, row) in all_rows.into_iter().enumerate() {
            let is_header = r_idx == 0;
            let wrapped_cols: Vec<Vec<StyledLine>> = (0..cols)
                .map(|c| {
                    let cell = row.get(c).map(Vec::as_slice).unwrap_or(&[]);
                    let pieces: Vec<InlinePiece> = cell
                        .iter()
                        .map(|p| InlinePiece {
                            text: p.text.clone(),
                            style: if is_header && self.ink.styled {
                                p.style.add_modifier(Modifier::BOLD)
                            } else {
                                p.style
                            },
                            url: p.url.clone(),
                        })
                        .collect();
                    let w = wrap_inline_pieces(&pieces, widths[c], base);
                    if w.is_empty() {
                        vec![StyledLine::plain(Line::default())]
                    } else {
                        w
                    }
                })
                .collect();
            let row_height = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1);
            for line_i in 0..row_height {
                let mut spans = vec![inset(base)];
                let mut links = Vec::new();
                let mut col_cursor = usize::from(TEXT_INSET);
                for c in 0..cols {
                    if c > 0 {
                        spans.push(Span::styled(" │ ", border_style));
                        col_cursor += 3;
                    }
                    let cell_line = wrapped_cols[c]
                        .get(line_i)
                        .cloned()
                        .unwrap_or_else(|| StyledLine::plain(Line::default()));
                    let cell_w = cell_line.width();
                    let gap = widths[c].saturating_sub(cell_w);
                    let align = table.alignments.get(c).copied().unwrap_or(Alignment::None);
                    let (pad_left, pad_right) = match align {
                        Alignment::Right => (gap, 0),
                        Alignment::Center => (gap / 2, gap - gap / 2),
                        _ => (0, if c + 1 == cols { 0 } else { gap }),
                    };
                    if pad_left > 0 {
                        spans.push(Span::styled(" ".repeat(pad_left), base));
                        col_cursor += pad_left;
                    }
                    for link in cell_line.links {
                        links.push(LineLink {
                            start_col: link.start_col + col_cursor,
                            end_col: link.end_col + col_cursor,
                            url: link.url,
                        });
                    }
                    spans.extend(cell_line.line.spans);
                    col_cursor += cell_w;
                    if pad_right > 0 {
                        spans.push(Span::styled(" ".repeat(pad_right), base));
                        col_cursor += pad_right;
                    }
                }
                self.out
                    .push(StyledLine::with_links(Line::from(spans), links));
            }
            if is_header {
                let mut rule = vec![inset(base)];
                for (c, &w) in widths.iter().enumerate() {
                    if c > 0 {
                        rule.push(Span::styled("─┼─", border_style));
                    }
                    rule.push(Span::styled("─".repeat(w), border_style));
                }
                self.out.push(StyledLine::plain(Line::from(rule)));
            }
        }
    }

    fn finish(mut self) -> Vec<StyledLine> {
        if let Some((lang, body)) = self.in_code_block.take() {
            self.emit_code_block(&lang, &body);
        }
        if let Some(table) = self.table.take() {
            self.emit_table(table);
        }
        self.flush_inline();

        let end = self
            .out
            .iter()
            .rposition(|l| !is_blank_styled(l))
            .map_or(0, |at| at + 1);
        self.out.truncate(end);
        let start = self
            .out
            .iter()
            .position(|l| !is_blank_styled(l))
            .unwrap_or(0);
        self.out.drain(..start);
        self.out
    }
}

fn is_blank_styled(line: &StyledLine) -> bool {
    line.line.spans.iter().all(|s| s.content.trim().is_empty())
}

fn inset(style: RStyle) -> Span<'static> {
    Span::styled(" ".repeat(usize::from(TEXT_INSET)), style)
}

/// Zero-alloc slice-based word wrap over [`InlinePiece`]s preserving `OSC 8`
/// hyperlink column ranges across wrapped lines.
fn wrap_inline_pieces(pieces: &[InlinePiece], width: usize, base: RStyle) -> Vec<StyledLine> {
    if pieces.is_empty() {
        return vec![StyledLine::plain(Line::from(Span::styled(
            String::new(),
            base,
        )))];
    }
    let width = width.max(1);
    let cells: Vec<(&str, usize, RStyle, Option<&str>)> = pieces
        .iter()
        .flat_map(|piece| {
            let style = piece.style;
            let url = piece.url.as_deref();
            piece
                .text
                .graphemes(true)
                .map(move |g| (g, g.width(), style, url))
        })
        .collect();
    if cells.is_empty() {
        return vec![StyledLine::plain(Line::from(Span::styled(
            String::new(),
            base,
        )))];
    }

    let is_space = |c: &(&str, usize, RStyle, Option<&str>)| c.0.trim().is_empty();
    let mut out = Vec::new();
    let mut rest = &cells[..];
    while !rest.is_empty() {
        let mut used = 0usize;
        let fits = rest
            .iter()
            .take_while(|(_, w, _, _)| {
                used += *w;
                used <= width
            })
            .count()
            .max(1);
        let mut end = fits;
        if fits < rest.len() && !is_space(&rest[fits]) {
            let space = rest[..fits].iter().rposition(is_space);
            end = space.filter(|&at| at > 0).unwrap_or(fits);
        }
        // Trim trailing whitespace on wrapped lines.
        let mut visible_end = end;
        if end < rest.len() {
            while visible_end > 0 && is_space(&rest[visible_end - 1]) {
                visible_end -= 1;
            }
        }
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut links: Vec<LineLink> = Vec::new();
        let mut col = 0usize;
        for &(g, w, style, url) in &rest[..visible_end] {
            match spans.last_mut() {
                Some(last) if last.style == style => last.content.to_mut().push_str(g),
                _ => spans.push(Span::styled(g.to_owned(), style)),
            }
            if let Some(u) = url {
                if let Some(last_link) = links.last_mut()
                    && last_link.url == u
                    && last_link.end_col == col
                {
                    last_link.end_col = col + w;
                } else {
                    links.push(LineLink {
                        start_col: col,
                        end_col: col + w,
                        url: u.to_owned(),
                    });
                }
            }
            col += w;
        }
        out.push(StyledLine::with_links(Line::from(spans), links));
        rest = &rest[end..];
        let skipped = rest.iter().take_while(|c| is_space(c)).count();
        rest = &rest[skipped..];
    }
    out
}

/// Hard-wrap syntax-highlighted code spans at cell width without losing leading
/// indentation spaces.
fn wrap_code_spans(
    spans: Vec<Span<'static>>,
    width: usize,
    base: RStyle,
) -> Vec<Vec<Span<'static>>> {
    let total_w: usize = spans.iter().map(Span::width).sum();
    if total_w <= width || width == 0 {
        return vec![spans];
    }
    let cells: Vec<(&str, usize, RStyle)> = spans
        .iter()
        .flat_map(|s| {
            let st = s.style;
            s.content.graphemes(true).map(move |g| (g, g.width(), st))
        })
        .collect();
    let mut rows = Vec::new();
    let mut idx = 0;
    while idx < cells.len() {
        let mut used = 0;
        let mut end = idx;
        while end < cells.len() {
            let w = cells[end].1;
            if used + w > width && end > idx {
                break;
            }
            used += w;
            end += 1;
        }
        let mut row: Vec<Span<'static>> = Vec::new();
        for &(g, _, st) in &cells[idx..end] {
            match row.last_mut() {
                Some(last) if last.style == st => last.content.to_mut().push_str(g),
                _ => row.push(Span::styled(g.to_owned(), st)),
            }
        }
        if row.is_empty() {
            row.push(Span::styled(String::new(), base));
        }
        rows.push(row);
        idx = end;
    }
    rows
}

/// Zero-alloc slice-based grapheme word wrapping: breaks `line` at words into
/// lines of at most `width` cells while preserving surface `bg` on continuation
/// indents.
pub fn wrap_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if line.width() <= width || width == 0 {
        return vec![line];
    }
    let lead_style = line
        .spans
        .first()
        .and_then(|s| s.style.bg)
        .map_or(RStyle::default(), |bg| RStyle::default().bg(bg));

    let cells: Vec<(&str, usize, RStyle)> = line
        .spans
        .iter()
        .flat_map(|span| {
            let style = span.style;
            span.content
                .graphemes(true)
                .map(move |g| (g, g.width(), style))
        })
        .collect();
    let is_space = |(text, _, _): &(&str, usize, RStyle)| text.trim().is_empty();
    let indent = cells.iter().take_while(|cell| is_space(cell)).count();
    let indent = if indent * 2 > width { 0 } else { indent };

    let mut out = Vec::new();
    let mut rest = &cells[..];
    while !rest.is_empty() {
        let lead = if out.is_empty() { 0 } else { indent };
        let mut used = lead;
        let fits = rest
            .iter()
            .take_while(|(_, w, _)| {
                used += *w;
                used <= width
            })
            .count()
            .max(1);
        let after_indent = if out.is_empty() { indent } else { 0 };
        let mut end = fits;
        if fits < rest.len() && !is_space(&rest[fits]) {
            let space = rest[..fits].iter().rposition(is_space);
            end = space.filter(|&at| at > after_indent).unwrap_or(fits);
        }
        let mut spans = if lead > 0 {
            vec![Span::styled(" ".repeat(lead), lead_style)]
        } else {
            Vec::new()
        };
        for &(text, _, style) in &rest[..end] {
            match spans.last_mut() {
                Some(last) if last.style == style => last.content.to_mut().push_str(text),
                _ => spans.push(Span::styled(text.to_owned(), style)),
            }
        }
        out.push(Line::from(spans));
        rest = &rest[end..];
        let skipped = rest.iter().take_while(|cell| is_space(cell)).count();
        rest = &rest[skipped..];
    }
    out
}

/// Zero-alloc slice-based word wrap for [`StyledLine`], preserving both surface
/// `bg` on continuation indents and `OSC 8` [`LineLink`] column spans.
pub fn wrap_styled_line(styled: StyledLine, width: usize) -> Vec<StyledLine> {
    if styled.links.is_empty() {
        return wrap_line(styled.line, width)
            .into_iter()
            .map(StyledLine::plain)
            .collect();
    }
    if styled.width() <= width || width == 0 {
        return vec![styled];
    }
    let lead_style = styled
        .line
        .spans
        .first()
        .and_then(|s| s.style.bg)
        .map_or(RStyle::default(), |bg| RStyle::default().bg(bg));

    let mut col_cursor = 0usize;
    let cells: Vec<(&str, usize, RStyle, Option<&str>)> = styled
        .line
        .spans
        .iter()
        .flat_map(|span| {
            let style = span.style;
            span.content
                .graphemes(true)
                .map(move |g| (g, g.width(), style))
        })
        .map(|(g, w, style)| {
            let url = styled
                .links
                .iter()
                .find(|l| col_cursor >= l.start_col && col_cursor < l.end_col)
                .map(|l| l.url.as_str());
            col_cursor += w;
            (g, w, style, url)
        })
        .collect();

    let is_space = |c: &(&str, usize, RStyle, Option<&str>)| c.0.trim().is_empty();
    let indent = cells.iter().take_while(|cell| is_space(cell)).count();
    let indent = if indent * 2 > width { 0 } else { indent };

    let mut out = Vec::new();
    let mut rest = &cells[..];
    while !rest.is_empty() {
        let lead = if out.is_empty() { 0 } else { indent };
        let mut used = lead;
        let fits = rest
            .iter()
            .take_while(|(_, w, _, _)| {
                used += *w;
                used <= width
            })
            .count()
            .max(1);
        let after_indent = if out.is_empty() { indent } else { 0 };
        let mut end = fits;
        if fits < rest.len() && !is_space(&rest[fits]) {
            let space = rest[..fits].iter().rposition(is_space);
            end = space.filter(|&at| at > after_indent).unwrap_or(fits);
        }
        let mut spans = if lead > 0 {
            vec![Span::styled(" ".repeat(lead), lead_style)]
        } else {
            Vec::new()
        };
        let mut links: Vec<LineLink> = Vec::new();
        let mut col = lead;
        for &(text, w, style, url) in &rest[..end] {
            match spans.last_mut() {
                Some(last) if last.style == style => last.content.to_mut().push_str(text),
                _ => spans.push(Span::styled(text.to_owned(), style)),
            }
            if let Some(u) = url {
                if let Some(last_link) = links.last_mut()
                    && last_link.url == u
                    && last_link.end_col == col
                {
                    last_link.end_col = col + w;
                } else {
                    links.push(LineLink {
                        start_col: col,
                        end_col: col + w,
                        url: u.to_owned(),
                    });
                }
            }
            col += w;
        }
        out.push(StyledLine::with_links(Line::from(spans), links));
        rest = &rest[end..];
        let skipped = rest.iter().take_while(|cell| is_space(cell)).count();
        rest = &rest[skipped..];
    }
    out
}

/// Parse a single ANSI SGR + `OSC 8` encoded string into a [`StyledLine`],
/// preserving truecolor, 256-color, standard ANSI, bold/dim/italic/underline/
/// crossed-out (`9`), `underline_color` (`58;2;...`/`58;5;...`), and `OSC 8`
/// clickable hyperlink spans!
pub fn ansi_to_styled_line(input: &str, base: RStyle, styled: bool) -> StyledLine {
    if !styled {
        let plain = safe(&console::strip_ansi_codes(input));
        return StyledLine::plain(Line::from(Span::raw(plain)));
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut links: Vec<LineLink> = Vec::new();
    let mut current_style = base;
    let mut active_url: Option<String> = None;
    let mut link_start_col: usize = 0;
    let mut col: usize = 0;
    let mut buf = String::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    let flush_buf = |buf: &mut String, spans: &mut Vec<Span<'static>>, style: RStyle| {
        if !buf.is_empty() {
            spans.push(Span::styled(std::mem::take(buf), style));
        }
    };

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            if bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() {
                    if bytes[j] == b'm' {
                        flush_buf(&mut buf, &mut spans, current_style);
                        let params = &input[i + 2..j];
                        apply_sgr_params(params, &mut current_style, base);
                    }
                    i = j + 1;
                    continue;
                }
            } else if bytes[i + 1] == b']' {
                let mut j = i + 2;
                let mut payload_end = bytes.len();
                while j < bytes.len() {
                    if bytes[j] == 0x07 {
                        payload_end = j;
                        j += 1;
                        break;
                    }
                    if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                        payload_end = j;
                        j += 2;
                        break;
                    }
                    j += 1;
                }
                let payload = &input[i + 2..payload_end];
                if let Some(rest) = payload.strip_prefix("8;")
                    && let Some((_, uri)) = rest.split_once(';')
                {
                    if let Some(prev_url) = active_url.take()
                        && col > link_start_col
                    {
                        links.push(LineLink {
                            start_col: link_start_col,
                            end_col: col,
                            url: prev_url,
                        });
                    }
                    if !uri.is_empty() && is_safe_osc8_url(uri) {
                        active_url = Some(uri.to_owned());
                        link_start_col = col;
                    }
                }
                i = j;
                continue;
            }
        }
        if let Some(grapheme) = input[i..].graphemes(true).next() {
            let first = grapheme.chars().next();
            if first == Some('\t') {
                buf.push_str("    ");
                col += 4;
            } else if !first.is_some_and(char::is_control) {
                buf.push_str(grapheme);
                col += grapheme.width();
            }
            i += grapheme.len();
        } else {
            break;
        }
    }

    flush_buf(&mut buf, &mut spans, current_style);
    if let Some(prev_url) = active_url.take()
        && col > link_start_col
    {
        links.push(LineLink {
            start_col: link_start_col,
            end_col: col,
            url: prev_url,
        });
    }
    let line = if spans.is_empty() {
        Line::from(Span::styled(String::new(), base))
    } else {
        Line::from(spans)
    };
    StyledLine::with_links(line, links)
}

/// Parse a single ANSI SGR-encoded string into a `ratatui::text::Line<'static>`.
pub fn ansi_to_ratatui_line(input: &str, base: RStyle, styled: bool) -> Line<'static> {
    ansi_to_styled_line(input, base, styled).line
}

fn apply_sgr_params(params: &str, style: &mut RStyle, base: RStyle) {
    if params.is_empty() {
        *style = base;
        return;
    }
    let nums: Vec<u16> = params
        .split(';')
        .map(|p| p.parse::<u16>().unwrap_or(0))
        .collect();
    let mut i = 0;
    while i < nums.len() {
        match nums[i] {
            0 => *style = base,
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            9 => *style = style.add_modifier(Modifier::CROSSED_OUT),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            29 => *style = style.remove_modifier(Modifier::CROSSED_OUT),
            39 => style.fg = base.fg,
            49 => style.bg = base.bg,
            59 => style.underline_color = base.underline_color,
            30..=37 => style.fg = Some(basic_color(nums[i] - 30, false)),
            90..=97 => style.fg = Some(basic_color(nums[i] - 90, true)),
            40..=47 => style.bg = Some(basic_color(nums[i] - 40, false)),
            100..=107 => style.bg = Some(basic_color(nums[i] - 100, true)),
            38 if i + 2 < nums.len() && nums[i + 1] == 5 => {
                style.fg = Some(RColor::Indexed(nums[i + 2] as u8));
                i += 2;
            }
            38 if i + 4 < nums.len() && nums[i + 1] == 2 => {
                style.fg = Some(RColor::Rgb(
                    nums[i + 2] as u8,
                    nums[i + 3] as u8,
                    nums[i + 4] as u8,
                ));
                i += 4;
            }
            48 if i + 2 < nums.len() && nums[i + 1] == 5 => {
                style.bg = Some(RColor::Indexed(nums[i + 2] as u8));
                i += 2;
            }
            48 if i + 4 < nums.len() && nums[i + 1] == 2 => {
                style.bg = Some(RColor::Rgb(
                    nums[i + 2] as u8,
                    nums[i + 3] as u8,
                    nums[i + 4] as u8,
                ));
                i += 4;
            }
            58 if i + 2 < nums.len() && nums[i + 1] == 5 => {
                style.underline_color = Some(RColor::Indexed(nums[i + 2] as u8));
                i += 2;
            }
            58 if i + 4 < nums.len() && nums[i + 1] == 2 => {
                style.underline_color = Some(RColor::Rgb(
                    nums[i + 2] as u8,
                    nums[i + 3] as u8,
                    nums[i + 4] as u8,
                ));
                i += 4;
            }
            _ => {}
        }
        i += 1;
    }
}

fn basic_color(code: u16, bright: bool) -> RColor {
    match (code, bright) {
        (0, false) => RColor::Black,
        (1, false) => RColor::Red,
        (2, false) => RColor::Green,
        (3, false) => RColor::Yellow,
        (4, false) => RColor::Blue,
        (5, false) => RColor::Magenta,
        (6, false) => RColor::Cyan,
        (7, false) => RColor::Gray,
        (0, true) => RColor::DarkGray,
        (1, true) => RColor::LightRed,
        (2, true) => RColor::LightGreen,
        (3, true) => RColor::LightYellow,
        (4, true) => RColor::LightBlue,
        (5, true) => RColor::LightMagenta,
        (6, true) => RColor::LightCyan,
        _ => RColor::White,
    }
}

/// Convert a semantic theme color into a `ratatui::style::Color`.
pub fn rcolor(color: ThemeColor, theme: Theme) -> RColor {
    to_ratatui_color(color, theme.depth)
}

/// Helper to clip a string cleanly to `max_cells` display columns with `…`.
pub fn fit_cells(text: &str, max_cells: usize) -> String {
    if max_cells == 0 {
        return String::new();
    }
    let clean = safe(text);
    if clean.width() <= max_cells {
        return clean;
    }
    crate::terminal::input::layout::ellipsize(&clean, max_cells)
}

/// The end of `text`, marked with `…` when it does not all fit.
pub fn fit_tail(text: &str, max_cells: usize) -> String {
    let tail = tail_within(text, max_cells);
    if tail.len() == text.len() {
        return text.to_owned();
    }
    format!("…{}", tail_within(text, max_cells.saturating_sub(1)))
}

/// The part of `text` around the cell `cursor`, and the cell it is in there.
/// The end shows for as long as the cursor is in it.
pub fn fit_around(text: &str, cursor: usize, max_cells: usize) -> (String, usize) {
    let tail = fit_tail(text, max_cells);
    let hidden = text.width().saturating_sub(tail.width());
    if hidden == 0 || cursor > hidden {
        return (tail, cursor.saturating_sub(hidden));
    }
    let (mut skipped, mut start) = (0, 0);
    for grapheme in text.graphemes(true) {
        if skipped + max_cells / 2 >= cursor {
            break;
        }
        skipped += grapheme.width();
        start += grapheme.len();
    }
    let mark = if start > 0 { "…" } else { "" };
    let shown = fit_cells(&text[start..], max_cells.saturating_sub(mark.width()));
    (format!("{mark}{shown}"), cursor + mark.width() - skipped)
}

/// Walk `grapheme_indices(true).rev()` so combining accents and ZWJ emoji
/// sequences are never split mid-cluster.
fn tail_within(text: &str, max_cells: usize) -> &str {
    let mut cells = 0;
    let start = text
        .grapheme_indices(true)
        .rev()
        .take_while(|(_, grapheme)| {
            cells += grapheme.width();
            cells <= max_cells
        })
        .last()
        .map_or(text.len(), |(at, _)| at);
    &text[start..]
}

/// Keep the trailing project components of a path when it exceeds `max_cells`
/// (e.g. `…/acme` instead of `/private/var/folders/qc/w86…`).
pub fn fit_path_tail(path: &str, max_cells: usize) -> String {
    if max_cells == 0 {
        return String::new();
    }
    let clean = safe(path);
    if clean.width() <= max_cells {
        return clean;
    }
    let tail = tail_within(&clean, max_cells - 1);
    let whole = tail.find('/').map_or(tail, |at| &tail[at..]);
    format!("…{whole}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        let text = |line: &Line| line.spans.iter().map(|s| s.content.as_ref()).collect();
        lines.iter().map(text).collect()
    }

    #[test]
    fn markdown_starts_at_the_text_column_and_code_spans_the_whole_one() {
        let ink = Ink::new(Theme::dark_truecolor(), true);
        let source = "Two things:\n\n- one\n- two\n\n```rust\nfn a() {}\n```\n";
        let lines = text(&render_markdown_lines(source, 40, ink));
        assert_eq!(lines[0], "  Two things:");
        assert!(lines.iter().any(|line| line.starts_with("  • one")));
        let code = lines
            .iter()
            .position(|l| l.starts_with("  fn a() {}"))
            .unwrap();
        assert_eq!(lines[code - 1], "▄".repeat(40));
        assert_eq!(lines[code].width(), 40);
        assert!(lines[code].ends_with("rust  "));
        assert_eq!(lines[code + 1], "▀".repeat(40));
    }

    #[test]
    fn direct_markdown_preserves_osc8_links_and_strikethrough_without_ansi_strip() {
        let theme = Theme::dark_truecolor();
        let ink = Ink::new(theme, true);
        let src = "See [docs](https://example.com/guide) and ~~deprecated~~ text.\n";
        let styled = render_markdown_styled(src, 80, ink, theme);
        assert_eq!(styled.len(), 1);
        assert_eq!(styled[0].links.len(), 1);
        assert_eq!(styled[0].links[0].url, "https://example.com/guide");
        assert!(
            styled[0]
                .line
                .spans
                .iter()
                .any(|s| s.content == "deprecated"
                    && s.style.add_modifier.contains(Modifier::CROSSED_OUT)),
            "strikethrough modifier lost: {:?}",
            styled[0].line.spans
        );
    }

    #[test]
    fn long_lines_wrap_at_words_under_their_own_start_and_keep_surface_bg() {
        let bg = RColor::Rgb(20, 26, 38);
        let base = RStyle::default().fg(RColor::Rgb(230, 230, 240)).bg(bg);
        let line = ansi_to_ratatui_line("  a \x1b[1mbold word\x1b[0m here", base, true);
        let wrapped = wrap_line(line, 10);
        assert_eq!(text(&wrapped), ["  a bold", "  word", "  here"]);
        assert_eq!(wrapped[1].spans[0].style.bg, Some(bg));

        let plain = ansi_to_ratatui_line("abcdefgh", RStyle::default(), true);
        assert_eq!(text(&wrap_line(plain, 3)), ["abc", "def", "gh"]);
    }

    #[test]
    fn a_long_draft_shows_its_end_without_splitting_combining_or_zwj_clusters() {
        assert_eq!(fit_tail("short", 8), "short");
        assert_eq!(fit_tail("a longer draft", 8), "…r draft");
        assert_eq!(fit_tail("日本語の文", 6), "…の文");
        assert_eq!(fit_tail("text", 0), "…");

        // Combining acute accent (e + U+0301) must never be split into a lone combining mark.
        let accented = "abcde\u{301}fg";
        let tail = fit_tail(accented, 4);
        assert_eq!(tail, "…e\u{301}fg");
        assert!(!tail.starts_with("…\u{301}"));

        // ZWJ family emoji must remain intact as one grapheme cluster.
        let zwj = "prefix 👨‍👩‍👧‍👦!";
        let emoji_tail = fit_tail(zwj, 4);
        assert_eq!(emoji_tail, "…👨‍👩‍👧‍👦!");

        assert_eq!(fit_around("short", 2, 8), ("short".into(), 2));
        assert_eq!(fit_around("a longer draft", 14, 8), ("…r draft".into(), 8));
        assert_eq!(fit_around("a longer draft", 0, 8), ("a longe…".into(), 0));
        assert_eq!(fit_around("a longer draft", 6, 8), ("…longer…".into(), 5));
    }

    #[test]
    fn ansi_to_styled_line_preserves_osc8_and_underline_color() {
        let raw = "Click \x1b]8;;https://buildog.dev\x1b\\\x1b[4;58;2;125;207;255mhere\x1b[0m\x1b]8;;\x1b\\ now";
        let sl = ansi_to_styled_line(raw, RStyle::default(), true);
        assert_eq!(sl.links.len(), 1);
        assert_eq!(sl.links[0].url, "https://buildog.dev");
        assert_eq!((sl.links[0].start_col, sl.links[0].end_col), (6, 10));
        assert!(
            sl.line.spans.iter().any(|s| s.content == "here"
                && s.style.underline_color == Some(RColor::Rgb(125, 207, 255)))
        );
    }
}
