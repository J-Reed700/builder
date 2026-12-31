//! The conversation. Blocks are rendered once and kept ([`super::cache`]);
//! marks are in the first cells of the column, text starts at its inset, and
//! only what is quoted (a message, code, a diff) lies on a surface.

use super::cache::Block;
use super::grid::{Ink, TEXT_INSET, TEXT_MARGIN, column};
use crate::terminal::input::layout::wrap;
use crate::terminal::tui::markdown_lines::{
    ansi_to_ratatui_line, fit_cells, rcolor, render_markdown_lines, wrap_line,
};
use crate::terminal::tui::state::{
    AssistantBlock, AssistantSegment, DiffCardLine, DiffLineKind, ReadGroupItem, SystemTone,
    ToolCard, TranscriptEntry, TuiState, TurnTelemetry, format_duration,
};
use crate::terminal::ui::{compact_count, diff::changed_spans, safe, theme::Theme};
use builder_core::domain::todo::{List as TodoList, Status as TodoStatus};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color as RColor;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use std::collections::BTreeMap;
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

const MAX_INLINE_DIFF_LINES: usize = 16;
const MAX_SNIPPET_LINES: usize = 5;

/// Where the transcript stands after a frame, for the next one to start from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranscriptView {
    pub total_lines: usize,
    pub height: usize,
    pub width: usize,
    /// Lines between the bottom of the view and the newest line.
    pub scroll_from_bottom: usize,
}

pub fn render_transcript(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    ink: Ink,
) -> TranscriptView {
    if area.width < 10 || area.height == 0 {
        return TranscriptView {
            height: 1,
            ..TranscriptView::default()
        };
    }
    let col = column(area);
    let width = usize::from(col.width);
    let paint = Paint { ink, theme, width };

    let mut cache = state.rendered.borrow_mut();
    cache.prepare(width, theme, ink.styled);
    let blank: Block = Arc::new(vec![Line::default()]);
    let mut blocks: Vec<Block> = Vec::new();
    let mut entry_starts: Vec<usize> = Vec::with_capacity(state.transcript.len());
    let mut total = 0;

    for (index, entry) in state.transcript.iter().enumerate() {
        let first = blocks.len();
        if first > 0 {
            blocks.push(Arc::clone(&blank));
        }
        let content = blocks.len();
        entry_starts.push(total + content - first);
        match entry {
            TranscriptEntry::User { text } => {
                blocks.push(cache.entries.get(index, entry, |out| paint.user(text, out)));
            }
            TranscriptEntry::Assistant(block) => {
                // Rows of one line follow each other; anything taller has
                // space around it.
                let mut after_row = None;
                if let Some(header) = paint.turn_header(block, &state.meta.model) {
                    blocks.push(Arc::new(vec![header]));
                    after_row = Some(true);
                }
                for (position, segment) in block.segments.iter().enumerate() {
                    let row = is_row(segment);
                    if after_row.is_some_and(|after_row| !(after_row && row)) {
                        blocks.push(Arc::clone(&blank));
                    }
                    after_row = Some(row);
                    blocks.push(cache.segments.get((index, position), segment, |out| {
                        paint.segment(segment, out);
                    }));
                }
                if let Some(footer) = block.telemetry.as_ref().and_then(|t| paint.telemetry(t)) {
                    if after_row.is_some() {
                        blocks.push(Arc::clone(&blank));
                    }
                    blocks.push(Arc::new(vec![footer]));
                }
            }
            TranscriptEntry::SystemCard { title, tone, lines } => {
                blocks.push(cache.entries.get(index, entry, |out| {
                    paint.system(title.as_deref(), *tone, lines, out);
                }));
            }
        }
        // A turn that has nothing to show yet takes no space.
        if blocks.len() == content {
            blocks.truncate(first);
        }
        total += blocks[first..].iter().map(|b| b.len()).sum::<usize>();
    }

    let viewport_h = usize::from(area.height).max(1);
    let max_scroll = total.saturating_sub(viewport_h);
    let top_index = if let Some(target_entry) = state.snap_to_entry_top
        && let Some(&entry_start) = entry_starts.get(target_entry)
        && total.saturating_sub(entry_start) > viewport_h
    {
        entry_start.min(max_scroll)
    } else {
        let scroll_from_bottom = state.held_scroll(total, width).min(max_scroll);
        max_scroll.saturating_sub(scroll_from_bottom)
    };
    let scroll_from_bottom = max_scroll.saturating_sub(top_index);

    let visible: Vec<Line<'static>> = blocks
        .iter()
        .flat_map(|block| block.iter())
        .skip(top_index)
        .take(viewport_h)
        .cloned()
        .collect();
    Paragraph::new(visible)
        .style(ink.on(ink.primary, ink.canvas))
        .render(col, buf);

    if total > viewport_h {
        render_scrollbar(area, buf, total, top_index, ink);
    }
    TranscriptView {
        total_lines: total,
        height: viewport_h,
        width,
        scroll_from_bottom,
    }
}

/// Whether a part of a turn is a row of the kind that reads as a list.
fn is_row(segment: &AssistantSegment) -> bool {
    match segment {
        AssistantSegment::ReadGroup(_) | AssistantSegment::Notice { .. } => true,
        AssistantSegment::Tool(card) => card.diff_lines.is_empty() && card.snippet_lines.is_empty(),
        AssistantSegment::Markdown(_) | AssistantSegment::Todos(_) => false,
    }
}

fn render_scrollbar(area: Rect, buf: &mut Buffer, total: usize, top_index: usize, ink: Ink) {
    let height = usize::from(area.height).max(1);
    let thumb = (height * height / total.max(1)).clamp(1, height);
    let max_top = total.saturating_sub(height).max(1);
    let start = top_index * (height - thumb) / max_top;
    for row in start..start + thumb {
        let at = (area.right() - 1, area.y + row as u16);
        if let Some(cell) = buf.cell_mut(at) {
            cell.set_symbol("▐");
            cell.set_style(ink.on(ink.faint, ink.canvas));
        }
    }
}

/// Paints blocks as lines `width` cells wide.
struct Paint {
    ink: Ink,
    theme: Theme,
    width: usize,
}

/// What one tool did, before it is fitted to its row.
struct ToolRow<'a> {
    mark: &'a str,
    mark_fg: RColor,
    label: &'a str,
    detail: &'a str,
    /// Kept whole, at the right edge.
    meta: Vec<(String, RColor)>,
}

impl Paint {
    fn text_width(&self) -> usize {
        self.width.saturating_sub(usize::from(TEXT_MARGIN)).max(8)
    }

    fn span(&self, text: impl Into<String>, fg: RColor) -> Span<'static> {
        Span::styled(text.into(), self.ink.on(fg, self.ink.canvas))
    }

    fn bold(&self, text: impl Into<String>, fg: RColor) -> Span<'static> {
        Span::styled(text.into(), self.ink.bold(fg, self.ink.canvas))
    }

    /// A message looks like the composer it was written in.
    fn user(&self, text: &str, out: &mut Vec<Line<'static>>) {
        let ink = self.ink;
        out.push(ink.edge_line("▄", self.width, ink.card));
        for line in safe(text).lines() {
            for text in wrap(line, self.text_width()) {
                let left = self.width.saturating_sub(2 + text.width());
                out.push(Line::from(vec![
                    Span::styled("▌ ", ink.on(ink.accent, ink.card)),
                    Span::styled(text, ink.on(ink.primary, ink.card)),
                    Span::styled(" ".repeat(left), ink.on(ink.primary, ink.card)),
                ]));
            }
        }
        out.push(ink.edge_line("▀", self.width, ink.card));
    }

    /// The reasoning before an answer, and the model when it is not the one in
    /// the header.
    fn turn_header(&self, block: &AssistantBlock, session_model: &str) -> Option<Line<'static>> {
        let ink = self.ink;
        let model = Some(&block.model).filter(|m| !m.is_empty() && *m != session_model);
        if block.thinking.is_none() && model.is_none() {
            return None;
        }
        let mut spans = vec![self.span("◆ ", ink.accent_secondary)];
        if let Some(model) = model {
            spans.push(self.span(fit_cells(model, 36), ink.secondary));
        }
        if let Some(thinking) = &block.thinking {
            let gap = if model.is_some() { "  " } else { "" };
            let preview = thinking.preview.trim();
            if thinking.active && !preview.is_empty() {
                let used: usize = spans.iter().map(Span::width).sum();
                let room = (self.width - 2).saturating_sub(used + gap.len());
                let style = ink.italic(ink.muted, ink.canvas);
                spans.push(Span::styled(
                    format!("{gap}{}", fit_cells(preview, room)),
                    style,
                ));
            } else {
                let text = if thinking.active {
                    "Thinking".to_owned()
                } else if thinking.duration_secs >= 0.1 {
                    format!("Thought for {}", format_duration(thinking.duration_secs))
                } else {
                    "Thought".to_owned()
                };
                spans.push(self.span(format!("{gap}{text}"), ink.muted));
            }
        }
        Some(Line::from(spans))
    }

    fn segment(&self, segment: &AssistantSegment, out: &mut Vec<Line<'static>>) {
        match segment {
            AssistantSegment::Markdown(text) => {
                out.extend(render_markdown_lines(text, self.width, self.ink));
            }
            AssistantSegment::ReadGroup(entries) => out.push(self.read_group(entries)),
            AssistantSegment::Tool(card) => self.tool(card, out),
            AssistantSegment::Todos(list) => self.todos(list, out),
            AssistantSegment::Notice { icon, tone, text } => {
                let fg = self.tone(*tone);
                let line = ansi_to_ratatui_line(
                    text.trim(),
                    self.ink.on(self.ink.secondary, self.ink.canvas),
                    self.ink.styled,
                );
                let (own, line) = split_mark(line);
                let mark = own.unwrap_or_else(|| icon.clone());
                self.marked(&mark, fg, line, out);
            }
        }
    }

    /// `line` wrapped at the text inset, with `mark` before its first row.
    fn marked(&self, mark: &str, fg: RColor, line: Line<'static>, out: &mut Vec<Line<'static>>) {
        let width = self.width.saturating_sub(usize::from(TEXT_INSET)).max(8);
        for (index, mut line) in wrap_line(line, width).into_iter().enumerate() {
            let mark = if index == 0 { mark } else { "" };
            line.spans.insert(0, self.bold(pad(mark), fg));
            out.push(line);
        }
    }

    fn tool_row(&self, row: &ToolRow<'_>) -> Line<'static> {
        let ink = self.ink;
        let meta_width: usize = row.meta.iter().map(|(text, _)| text.width() + 2).sum();
        let room = self.width.saturating_sub(2 + meta_width);
        let label = fit_cells(row.label, room);
        let detail_room = room.saturating_sub(label.width() + 2);
        let detail = if detail_room >= 4 && !row.detail.is_empty() {
            format!("  {}", fit_cells(row.detail, detail_room))
        } else {
            String::new()
        };
        let gap = room.saturating_sub(label.width() + detail.width());
        let mut spans = vec![
            self.bold(pad(row.mark), row.mark_fg),
            self.span(label, ink.primary),
            self.span(detail, ink.muted),
            self.span(" ".repeat(gap), ink.muted),
        ];
        for (text, fg) in &row.meta {
            spans.push(self.span(format!("  {text}"), *fg));
        }
        Line::from(spans)
    }

    fn read_group(&self, entries: &[ReadGroupItem]) -> Line<'static> {
        let total = entries.len();
        let summary = if entries.iter().all(|e| e.name == "read_file") {
            format!("Read {total} {}", if total == 1 { "file" } else { "files" })
        } else if entries
            .iter()
            .all(|e| matches!(e.name.as_str(), "search" | "code_search"))
        {
            format!(
                "Ran {total} {}",
                if total == 1 { "search" } else { "searches" }
            )
        } else if entries.iter().all(|e| e.name == "list_files") {
            format!(
                "Listed {total} {}",
                if total == 1 { "path" } else { "paths" }
            )
        } else {
            let reads = entries.iter().filter(|e| e.name == "read_file").count();
            let searches = entries
                .iter()
                .filter(|e| matches!(e.name.as_str(), "search" | "code_search"))
                .count();
            let mut parts = Vec::new();
            if reads > 0 {
                parts.push(format!("{reads} read{}", if reads == 1 { "" } else { "s" }));
            }
            if searches > 0 {
                parts.push(format!(
                    "{searches} search{}",
                    if searches == 1 { "" } else { "es" }
                ));
            }
            let other = total.saturating_sub(reads + searches);
            if other > 0 {
                parts.push(format!("{other} inspect"));
            }
            format!("Inspected {total} ({})", parts.join(", "))
        };

        let mut unique: Vec<String> = Vec::new();
        for e in entries {
            let d = safe(e.detail.trim());
            if !d.is_empty() && !unique.contains(&d) {
                unique.push(d);
            }
        }
        let targets = if unique.len() <= 3 {
            unique.join(", ")
        } else {
            format!("{} +{}", unique[..3].join(", "), unique.len() - 3)
        };

        let mut batches: BTreeMap<u64, f64> = BTreeMap::new();
        for e in entries {
            batches
                .entry(e.batch_id)
                .and_modify(|m| *m = m.max(e.elapsed_secs))
                .or_insert(e.elapsed_secs);
        }
        let elapsed: f64 = batches.values().sum();
        let meta = if elapsed >= 0.5 {
            vec![(format_duration(elapsed), self.ink.muted)]
        } else {
            Vec::new()
        };
        self.tool_row(&ToolRow {
            mark: "✓",
            mark_fg: self.ink.success,
            label: &summary,
            detail: &targets,
            meta,
        })
    }

    fn tool(&self, card: &ToolCard, out: &mut Vec<Line<'static>>) {
        let ink = self.ink;
        let (mark, mark_fg) = if card.skipped {
            ("–", ink.muted)
        } else if card.failed {
            ("!", ink.danger)
        } else {
            ("✓", ink.success)
        };
        let mut meta = Vec::new();
        if let (Some(added), Some(removed)) = (card.added, card.removed) {
            if added > 0 || removed == 0 {
                meta.push((format!("+{added}"), ink.success));
            }
            if removed > 0 {
                meta.push((format!("−{removed}"), ink.danger));
            }
        }
        if let Some(note) = &card.inline_note {
            let fg = if card.failed { ink.warning } else { ink.muted };
            meta.push((fit_cells(note, self.width / 3), fg));
        }
        if card.elapsed_secs >= 1.0 {
            meta.push((format_duration(card.elapsed_secs), ink.muted));
        }
        out.push(self.tool_row(&ToolRow {
            mark,
            mark_fg,
            label: &card.label,
            detail: &sanitize_tool_detail(&card.detail),
            meta,
        }));
        self.diff(&card.diff_lines, out);

        let fg = if card.failed && !card.skipped {
            ink.danger
        } else {
            ink.muted
        };
        let quoted =
            |text: String, fg| Line::from(vec![self.span("│ ", ink.faint), self.span(text, fg)]);
        for raw in card.snippet_lines.iter().take(MAX_SNIPPET_LINES) {
            out.push(quoted(fit_cells(raw, self.text_width()), fg));
        }
        let more = card.snippet_lines.len().saturating_sub(MAX_SNIPPET_LINES);
        if more > 0 {
            out.push(quoted(format!("… +{more} more"), ink.muted));
        }
    }

    /// The lines of a change over the whole column, with what differs within a
    /// changed line set off.
    fn diff(&self, lines: &[DiffCardLine], out: &mut Vec<Line<'static>>) {
        let ink = self.ink;
        let palette = self.theme.palette;
        let color = |color| rcolor(color, self.theme);
        let shown = &lines[..lines.len().min(MAX_INLINE_DIFF_LINES)];
        let room = self.width.saturating_sub(2);
        let emphasis = changed_in(shown);
        for (line, changed) in shown.iter().zip(emphasis) {
            let (rail, rail_fg, fg, bg, changed_bg) = match line.kind {
                DiffLineKind::Add => {
                    let fg = color(palette.diff_add_fg);
                    let changed = color(palette.diff_add_emph_bg);
                    ("▌", fg, fg, color(palette.diff_add_bg), changed)
                }
                DiffLineKind::Del => {
                    let fg = color(palette.diff_del_fg);
                    let changed = color(palette.diff_del_emph_bg);
                    ("▌", fg, fg, color(palette.diff_del_bg), changed)
                }
                DiffLineKind::Hunk => {
                    let fg = color(palette.diff_hunk);
                    ("│", ink.faint, fg, ink.well, ink.well)
                }
                DiffLineKind::Context => ("│", ink.faint, ink.muted, ink.well, ink.well),
            };
            let style = ink.on(fg, bg);
            let text = fit_cells(&line.text, room);
            let left = room.saturating_sub(text.width());
            let mut spans = vec![Span::styled(pad(rail), ink.on(rail_fg, bg))];
            // Clipping can cut the changed part short, or off.
            let changed = changed.and_then(|(start, end)| {
                let parts = (text.get(..start)?, text.get(start..end)?, text.get(end..)?);
                (start < end).then_some(parts)
            });
            if let Some((before, changed, after)) = changed {
                spans.push(Span::styled(before.to_owned(), style));
                let changed_style = ink.on(ink.primary, changed_bg);
                spans.push(Span::styled(changed.to_owned(), changed_style));
                spans.push(Span::styled(after.to_owned(), style));
            } else {
                spans.push(Span::styled(text, style));
            }
            spans.push(Span::styled(" ".repeat(left), style));
            out.push(Line::from(spans));
        }
        let more = lines.len() - shown.len();
        if more > 0 {
            let text = format!("… +{more} more");
            let left = room.saturating_sub(text.width());
            out.push(Line::from(vec![
                Span::styled("│ ", ink.on(ink.faint, ink.well)),
                Span::styled(text, ink.on(ink.muted, ink.well)),
                Span::styled(" ".repeat(left), ink.on(ink.muted, ink.well)),
            ]));
        }
    }

    fn todos(&self, list: &TodoList, out: &mut Vec<Line<'static>>) {
        let ink = self.ink;
        let is_done = |status| status == TodoStatus::Completed;
        let done = list.items.iter().filter(|i| is_done(i.status)).count();
        out.push(Line::from(vec![
            self.span(pad(""), ink.muted),
            self.bold("Tasks", ink.primary),
            self.span(format!("  {done} of {}", list.items.len()), ink.muted),
        ]));
        for item in &list.items {
            let (mark, mark_fg, fg) = match item.status {
                TodoStatus::Completed => ("✓", ink.success, ink.muted),
                TodoStatus::InProgress => ("▸", ink.accent, ink.primary),
                TodoStatus::Pending => ("○", ink.muted, ink.secondary),
            };
            let text = Line::from(self.span(safe(&item.content), fg));
            self.marked(mark, mark_fg, text, out);
        }
    }

    /// `2.3s · 4 actions · 79.0k in, 1.7k out · 336 tok/s`
    fn telemetry(&self, turn: &TurnTelemetry) -> Option<Line<'static>> {
        let mut parts = vec![format_duration(turn.elapsed_secs)];
        if turn.actions > 0 {
            let noun = if turn.actions == 1 {
                "action"
            } else {
                "actions"
            };
            parts.push(format!("{} {noun}", turn.actions));
        }
        if turn.input_tokens > 0 || turn.output_tokens > 0 {
            let mut input = format!("{} in", compact_count(turn.input_tokens));
            if turn.cached_tokens > 0 {
                input.push_str(&format!(" ({} cached)", compact_count(turn.cached_tokens)));
            }
            parts.push(format!(
                "{input}, {} out",
                compact_count(turn.output_tokens)
            ));
        }
        if let Some(rate) = turn.tok_per_sec.filter(|&rate| rate >= 1.0) {
            parts.push(format!("{rate:.0} tok/s"));
        }
        let text = fit_cells(&parts.join(" · "), self.text_width());
        Some(Line::from(vec![
            self.span(pad(""), self.ink.muted),
            self.span(text, self.ink.muted),
        ]))
    }

    /// What a command says. Its text is set to the text column whatever indent
    /// it came with, and a mark it starts with goes before the text.
    fn system(
        &self,
        title: Option<&str>,
        tone: SystemTone,
        body: &[String],
        out: &mut Vec<Line<'static>>,
    ) {
        let ink = self.ink;
        let fg = self.tone(tone);
        let base = ink.on(ink.secondary, ink.canvas);
        let mut lines: Vec<Line<'static>> = body
            .iter()
            .map(|raw| ansi_to_ratatui_line(raw, base, ink.styled))
            .collect();
        // A panel brings a heading of its own, over a rule.
        let is_rule = |line: &Line| {
            let text = line_text(line);
            text.trim().len() > 3 && text.trim().chars().all(|c| c == '─')
        };
        let panel = lines.iter().take(3).any(is_rule);
        lines.retain(|line| !is_rule(line));
        let is_empty = |line: &Line| line_text(line).trim().is_empty();
        let start = lines.iter().take_while(|line| is_empty(line)).count();
        lines.drain(..start);

        let indent_of = |line: &Line| {
            let text = line_text(line);
            text.len() - text.trim_start_matches(' ').len()
        };
        let with_text = lines.iter().filter(|line| !is_empty(line));
        let indent = with_text.map(indent_of).min().unwrap_or(0);

        let titled = title.filter(|_| !panel);
        if let Some(title) = titled {
            out.push(Line::from(vec![
                self.bold("◆ ", fg),
                self.bold(fit_cells(title, self.text_width()), ink.primary),
            ]));
        }
        let headed = titled.is_some() || panel;
        for (index, line) in lines.into_iter().enumerate() {
            let line = drop_cells(line, indent);
            if line_text(&line).contains(['│', '┌', '╭', '├', '╰']) {
                self.push_drawn(line, out);
                continue;
            }
            let (own, line) = split_mark(line);
            let mark = match own {
                Some(mark) => mark,
                None if index == 0 && panel => "◆".to_owned(),
                None if index == 0 && !headed => tone_mark(tone).to_owned(),
                None => String::new(),
            };
            self.marked(&mark, fg, line, out);
        }
    }

    /// A line that is part of a drawing is not wrapped.
    fn push_drawn(&self, mut line: Line<'static>, out: &mut Vec<Line<'static>>) {
        line.spans.insert(0, self.span(pad(""), self.ink.muted));
        out.push(line);
    }

    fn tone(&self, tone: SystemTone) -> RColor {
        match tone {
            SystemTone::Info => self.ink.muted,
            SystemTone::Accent => self.ink.accent,
            SystemTone::Success => self.ink.success,
            SystemTone::Warning => self.ink.warning,
            SystemTone::Danger => self.ink.danger,
        }
    }
}

fn tone_mark(tone: SystemTone) -> &'static str {
    match tone {
        SystemTone::Info | SystemTone::Accent => "·",
        SystemTone::Success => "✓",
        SystemTone::Warning | SystemTone::Danger => "!",
    }
}

/// `mark` over the cells before the text.
fn pad(mark: &str) -> String {
    let width = usize::from(TEXT_INSET).saturating_sub(mark.width());
    format!("{mark}{}", " ".repeat(width))
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// `line` without its first `count` characters.
fn drop_cells(mut line: Line<'static>, mut count: usize) -> Line<'static> {
    for span in &mut line.spans {
        let dropped = span.content.chars().take(count);
        let (chars, cut) = dropped.fold((0, 0), |(n, len), c| (n + 1, len + c.len_utf8()));
        count -= chars;
        span.content.to_mut().drain(..cut);
    }
    line.spans.retain(|span| !span.content.is_empty());
    line
}

/// The mark that `line` starts with, if it does, and the rest of it.
fn split_mark(line: Line<'static>) -> (Option<String>, Line<'static>) {
    let text = line_text(&line);
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(mark), Some(' ')) if "✓✗✕!↳◆◈●○◐▸›·•↻↺⚠–✦".contains(mark) =>
        {
            let spaces = text.chars().skip(1).take_while(|c| *c == ' ').count();
            (Some(mark.to_string()), drop_cells(line, 1 + spaces))
        }
        _ => (None, line),
    }
}

/// Collapse noisy literal `\n` / `\r` / repeated whitespace in shell tool previews.
fn sanitize_tool_detail(raw: &str) -> String {
    let cleaned = raw
        .replace("\\n", " · ")
        .replace("\\r", "")
        .replace(['\n', '\r', '\t'], " ");
    let mut out = String::with_capacity(cleaned.len());
    let mut prev_space = false;
    for ch in cleaned.chars() {
        if ch == ' ' {
            if !prev_space {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

/// Which bytes of each diff line changed, its sign included in the count.
fn changed_in(lines: &[DiffCardLine]) -> Vec<Option<(usize, usize)>> {
    let without_sign: Vec<(char, &str)> = lines
        .iter()
        .map(|line| match line.kind {
            DiffLineKind::Del => ('-', line.text.get(1..).unwrap_or("")),
            DiffLineKind::Add => ('+', line.text.get(1..).unwrap_or("")),
            _ => (' ', ""),
        })
        .collect();
    changed_spans(&without_sign)
        .into_iter()
        .map(|span| span.map(|(from, to)| (from + 1, to + 1)))
        .collect()
}
