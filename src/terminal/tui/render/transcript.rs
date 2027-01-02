//! The conversation transcript backed by a bounded LRU `RenderCache` and an
//! `O(log N)` Fenwick `HeightIndex` viewport lookup.
//!
//! Features:
//! - Direct Markdown → `StyledLine` (preserving `OSC 8` links & styles without
//!   ANSI round-tripping)
//! - Clickable `OSC 8` `file://` hyperlinks on tool rows & diffs
//! - Token/word-level multi-span intraline diff highlights (`imara-diff`)
//! - Side-by-side split diff mode on wide terminals (`>= 120` cols, toggleable)
//! - In-place expand/collapse for truncated inline diffs (`+N more`)
//! - Consensus Diff Heatmap gutter/badges when multi-model `/review --panel`
//!   findings exist
//! - Interactive scrollbar scrubbing hit region

use super::cache::{Block, HeightIndex};
use super::grid::{Ink, TEXT_INSET, TEXT_MARGIN, column, put_styled};
use crate::terminal::input::layout::wrap;
use crate::terminal::tui::markdown_lines::{
    LineLink, StyledLine, ansi_to_styled_line, fit_cells, rcolor, render_markdown_styled,
    wrap_styled_line,
};
use crate::terminal::tui::screen::HyperlinkLayer;
use crate::terminal::tui::state::{
    AssistantBlock, AssistantSegment, ClickTarget, DiffCardLine, DiffLineKind, HitRegion,
    ReadGroupItem, ReviewHeatMarker, SystemTone, ToolCard, TranscriptEntry, TuiState,
    TurnTelemetry, format_duration,
};
use crate::terminal::ui::{
    ansi, compact_count,
    diff::{changed_word_spans, pair_diff_lines_for_split},
    format::{read_group_wall_elapsed, summarize_read_group, summarize_targets},
    safe,
    theme::Theme,
};
use builder_core::domain::todo::{List as TodoList, Status as TodoStatus};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color as RColor;
use ratatui::text::{Line, Span};
use std::path::Path;
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

const MAX_INLINE_DIFF_LINES: usize = 16;
const MAX_SNIPPET_LINES: usize = 5;
/// Minimum transcript column width for side-by-side split diffs (reached at >= 120 cols).
const SPLIT_DIFF_MIN_WIDTH: usize = 96;

/// Where the transcript stands after a frame, for the next one to start from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranscriptView {
    pub total_lines: usize,
    pub height: usize,
    pub width: usize,
    /// Lines between the bottom of the view and the newest line.
    pub scroll_from_bottom: usize,
}

/// Interactive row metadata tracked per rendered block so visible lines can
/// register clickable hit regions without bloating `StyledLine`.
struct BlockClick {
    /// Line offset within the block.
    line_offset: usize,
    target: ClickTarget,
}

struct PlacedBlock {
    block: Block,
    clicks: Vec<BlockClick>,
}

pub fn render_transcript(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    links: &mut HyperlinkLayer,
    theme: Theme,
    ink: Ink,
    hit_regions: &mut Vec<HitRegion>,
) -> TranscriptView {
    if area.width < 10 || area.height == 0 {
        return TranscriptView {
            height: 1,
            ..TranscriptView::default()
        };
    }
    let col = column(area);
    let width = usize::from(col.width);
    let use_split_diff = state.split_diff && width >= SPLIT_DIFF_MIN_WIDTH;
    let ws =
        (!state.meta.workspace.as_os_str().is_empty()).then_some(state.meta.workspace.as_path());
    let paint = Paint {
        ink,
        theme,
        width,
        workspace: ws,
        split_diff: use_split_diff,
    };

    let mut cache = state.rendered.borrow_mut();
    cache.prepare(width, theme, ink.styled, use_split_diff, state.heatmap_rev);
    let blank: Block = Arc::new(vec![StyledLine::plain(Line::default())]);
    let mut blocks: Vec<PlacedBlock> = Vec::new();
    let mut heights: Vec<usize> = Vec::new();
    let mut entry_starts: Vec<usize> = Vec::with_capacity(state.transcript.len());
    let mut running_total = 0usize;

    let push_block = |blocks: &mut Vec<PlacedBlock>,
                      heights: &mut Vec<usize>,
                      running_total: &mut usize,
                      block: Block,
                      clicks: Vec<BlockClick>| {
        let len = block.len();
        heights.push(len);
        *running_total += len;
        blocks.push(PlacedBlock { block, clicks });
    };

    for item in &state.transcript {
        let first = blocks.len();
        if first > 0 {
            push_block(
                &mut blocks,
                &mut heights,
                &mut running_total,
                Arc::clone(&blank),
                Vec::new(),
            );
        }
        let content = blocks.len();
        entry_starts.push(running_total);
        match &item.entry {
            TranscriptEntry::User { text } => {
                let block = cache
                    .entries
                    .get(item.id, item.revision, |out| paint.user(text, out));
                push_block(
                    &mut blocks,
                    &mut heights,
                    &mut running_total,
                    block,
                    Vec::new(),
                );
            }
            TranscriptEntry::Assistant(block) => {
                // Rows of one line follow each other; anything taller has space around it.
                let mut after_row = None;
                if let Some(header) = paint.turn_header(block, &state.meta.model) {
                    push_block(
                        &mut blocks,
                        &mut heights,
                        &mut running_total,
                        Arc::new(vec![StyledLine::plain(header)]),
                        Vec::new(),
                    );
                    after_row = Some(true);
                }
                for seg_item in &block.segments {
                    let row = is_row(&seg_item.segment);
                    if after_row.is_some_and(|after_row| !(after_row && row)) {
                        push_block(
                            &mut blocks,
                            &mut heights,
                            &mut running_total,
                            Arc::clone(&blank),
                            Vec::new(),
                        );
                    }
                    after_row = Some(row);
                    let expanded = state.expanded_diffs.contains(&(item.id, seg_item.id));
                    let heatmap = match &seg_item.segment {
                        AssistantSegment::Tool(card) if !card.diff_lines.is_empty() => {
                            state.heatmap_for_path(&card.detail)
                        }
                        _ => None,
                    };
                    let seg_block =
                        cache
                            .segments
                            .get((item.id, seg_item.id), seg_item.revision, |out| {
                                paint.segment(&seg_item.segment, expanded, heatmap, out);
                            });
                    let mut clicks = Vec::new();
                    if let AssistantSegment::Tool(card) = &seg_item.segment
                        && !card.diff_lines.is_empty()
                    {
                        // Header row lets the user toggle split/unified diff layout on wide screens.
                        if width >= SPLIT_DIFF_MIN_WIDTH {
                            clicks.push(BlockClick {
                                line_offset: 0,
                                target: ClickTarget::ToggleSplitDiff,
                            });
                        }
                        // Truncated or expanded diff footer row toggles expansion in place.
                        if card.diff_lines.len() > MAX_INLINE_DIFF_LINES && !seg_block.is_empty() {
                            clicks.push(BlockClick {
                                line_offset: seg_block.len() - 1,
                                target: ClickTarget::ToggleDiff(item.id, seg_item.id),
                            });
                        }
                    }
                    push_block(
                        &mut blocks,
                        &mut heights,
                        &mut running_total,
                        seg_block,
                        clicks,
                    );
                }
                if let Some(footer) = block.telemetry.as_ref().and_then(|t| paint.telemetry(t)) {
                    if after_row.is_some() {
                        push_block(
                            &mut blocks,
                            &mut heights,
                            &mut running_total,
                            Arc::clone(&blank),
                            Vec::new(),
                        );
                    }
                    push_block(
                        &mut blocks,
                        &mut heights,
                        &mut running_total,
                        Arc::new(vec![StyledLine::plain(footer)]),
                        Vec::new(),
                    );
                }
            }
            TranscriptEntry::SystemCard { title, tone, lines } => {
                let block = cache.entries.get(item.id, item.revision, |out| {
                    paint.system(title.as_deref(), *tone, lines, out);
                });
                push_block(
                    &mut blocks,
                    &mut heights,
                    &mut running_total,
                    block,
                    Vec::new(),
                );
            }
        }
        // A turn that has nothing to show yet takes no space.
        if blocks.len() == content {
            while blocks.len() > first {
                blocks.pop();
                if let Some(h) = heights.pop() {
                    running_total = running_total.saturating_sub(h);
                }
            }
        }
    }

    // Build O(log N) Fenwick tree height index over blocks.
    let height_index = HeightIndex::from_heights(heights);
    let total = height_index.total();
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

    // O(log N) Fenwick binary lifting directly to the first visible (block, offset).
    if let Some((mut blk_idx, mut line_off)) = height_index.find_line(top_index) {
        let mut rendered_rows = 0usize;
        while rendered_rows < viewport_h && blk_idx < blocks.len() {
            let placed = &blocks[blk_idx];
            while line_off < placed.block.len() && rendered_rows < viewport_h {
                let y = col.y + rendered_rows as u16;
                let row_rect = Rect::new(col.x, y, col.width, 1);
                put_styled(buf, links, row_rect, &placed.block[line_off]);
                for click in &placed.clicks {
                    if click.line_offset == line_off {
                        hit_regions.push(HitRegion {
                            x: row_rect.x,
                            y: row_rect.y,
                            width: row_rect.width,
                            height: 1,
                            target: click.target,
                        });
                    }
                }
                line_off += 1;
                rendered_rows += 1;
            }
            blk_idx += 1;
            line_off = 0;
        }
    }

    if total > viewport_h {
        render_scrollbar(area, buf, total, top_index, ink, hit_regions);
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

fn render_scrollbar(
    area: Rect,
    buf: &mut Buffer,
    total: usize,
    top_index: usize,
    ink: Ink,
    hit_regions: &mut Vec<HitRegion>,
) {
    let height = usize::from(area.height).max(1);
    let thumb = (height * height / total.max(1)).clamp(1, height);
    let max_top = total.saturating_sub(height).max(1);
    let start = top_index * (height - thumb) / max_top;
    let x = area.right() - 1;
    for row in 0..height {
        let at = (x, area.y + row as u16);
        if let Some(cell) = buf.cell_mut(at) {
            if row >= start && row < start + thumb {
                cell.set_symbol("▐");
                cell.set_style(ink.on(ink.muted, ink.canvas));
            } else {
                cell.set_symbol("│");
                cell.set_style(ink.on(ink.faint, ink.canvas));
            }
        }
    }
    // 2-column scrub hit area along the right edge for easy mouse dragging.
    hit_regions.push(HitRegion {
        x: x.saturating_sub(1),
        y: area.y,
        width: 2,
        height: area.height,
        target: ClickTarget::Scrollbar,
    });
}

/// Paints blocks as [`StyledLine`]s `width` cells wide.
struct Paint<'a> {
    ink: Ink,
    theme: Theme,
    width: usize,
    workspace: Option<&'a Path>,
    split_diff: bool,
}

/// What one tool did, before it is fitted to its row.
struct ToolRow<'a> {
    mark: &'a str,
    mark_fg: RColor,
    label: &'a str,
    detail: &'a str,
    detail_url: Option<String>,
    /// Kept whole, at the right edge.
    meta: Vec<(String, RColor)>,
}

impl Paint<'_> {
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
    fn user(&self, text: &str, out: &mut Vec<StyledLine>) {
        let ink = self.ink;
        out.push(StyledLine::plain(ink.edge_line("▄", self.width, ink.card)));
        for line in safe(text).lines() {
            for text in wrap(line, self.text_width()) {
                let left = self.width.saturating_sub(2 + text.width());
                out.push(StyledLine::plain(Line::from(vec![
                    Span::styled("▌ ", ink.on(ink.accent, ink.card)),
                    Span::styled(text, ink.on(ink.primary, ink.card)),
                    Span::styled(" ".repeat(left), ink.on(ink.primary, ink.card)),
                ])));
            }
        }
        out.push(StyledLine::plain(ink.edge_line("▀", self.width, ink.card)));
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

    fn segment(
        &self,
        segment: &AssistantSegment,
        expanded_diff: bool,
        heatmap: Option<&[ReviewHeatMarker]>,
        out: &mut Vec<StyledLine>,
    ) {
        match segment {
            AssistantSegment::Markdown(text) => {
                out.extend(render_markdown_styled(
                    text, self.width, self.ink, self.theme,
                ));
            }
            AssistantSegment::ReadGroup(entries) => out.push(self.read_group(entries)),
            AssistantSegment::Tool(card) => self.tool(card, expanded_diff, heatmap, out),
            AssistantSegment::Todos(list) => self.todos(list, out),
            AssistantSegment::Notice { icon, tone, text } => {
                let fg = self.tone(*tone);
                let styled = ansi_to_styled_line(
                    text.trim(),
                    self.ink.on(self.ink.secondary, self.ink.canvas),
                    self.ink.styled,
                );
                let (own, styled) = split_mark_styled(styled);
                let mark = own.unwrap_or_else(|| icon.clone());
                self.marked(&mark, fg, styled, out);
            }
        }
    }

    /// `styled` wrapped at the text inset, with `mark` before its first row.
    fn marked(&self, mark: &str, fg: RColor, styled: StyledLine, out: &mut Vec<StyledLine>) {
        let width = self.width.saturating_sub(usize::from(TEXT_INSET)).max(8);
        let inset_w = usize::from(TEXT_INSET);
        for (index, mut row) in wrap_styled_line(styled, width).into_iter().enumerate() {
            let mark = if index == 0 { mark } else { "" };
            row.line.spans.insert(0, self.bold(pad(mark), fg));
            for link in &mut row.links {
                link.start_col += inset_w;
                link.end_col += inset_w;
            }
            out.push(row);
        }
    }

    fn tool_row(&self, row: &ToolRow<'_>) -> StyledLine {
        let ink = self.ink;
        let meta_width: usize = row.meta.iter().map(|(text, _)| text.width() + 2).sum();
        let room = self.width.saturating_sub(2 + meta_width);
        let label = fit_cells(row.label, room);
        let detail_room = room.saturating_sub(label.width() + 2);
        let detail_text = if detail_room >= 4 && !row.detail.is_empty() {
            fit_cells(row.detail, detail_room)
        } else {
            String::new()
        };
        let detail_display = if detail_text.is_empty() {
            String::new()
        } else {
            format!("  {detail_text}")
        };
        let gap = room.saturating_sub(label.width() + detail_display.width());
        let mut links = Vec::new();
        if let Some(url) = &row.detail_url
            && !detail_text.is_empty()
        {
            let start_col = usize::from(TEXT_INSET) + label.width() + 2;
            links.push(LineLink {
                start_col,
                end_col: start_col + detail_text.width(),
                url: url.clone(),
            });
        }
        let mut spans = vec![
            self.bold(pad(row.mark), row.mark_fg),
            self.span(label, ink.primary),
            self.span(detail_display, ink.muted),
            self.span(" ".repeat(gap), ink.muted),
        ];
        for (text, fg) in &row.meta {
            spans.push(self.span(format!("  {text}"), *fg));
        }
        StyledLine::with_links(Line::from(spans), links)
    }

    fn read_group(&self, entries: &[ReadGroupItem]) -> StyledLine {
        let summary = summarize_read_group(entries.iter().map(|e| e.name.as_str()));
        let targets = summarize_targets(entries.iter().map(|e| e.detail.as_str()), 3);
        let elapsed = read_group_wall_elapsed(entries.iter().map(|e| (e.batch_id, e.elapsed_secs)));
        let meta = if elapsed >= 0.5 {
            vec![(format_duration(elapsed), self.ink.muted)]
        } else {
            Vec::new()
        };
        let detail_url = (entries.len() == 1 && entries[0].name == "read_file")
            .then(|| ansi::file_url(self.workspace, &entries[0].detail, None))
            .flatten();
        self.tool_row(&ToolRow {
            mark: "✓",
            mark_fg: self.ink.success,
            label: &summary,
            detail: &targets,
            detail_url,
            meta,
        })
    }

    fn tool(
        &self,
        card: &ToolCard,
        expanded_diff: bool,
        heatmap: Option<&[ReviewHeatMarker]>,
        out: &mut Vec<StyledLine>,
    ) {
        let ink = self.ink;
        let (mark, mark_fg) = if card.skipped {
            ("–", ink.muted)
        } else if card.failed {
            ("!", ink.danger)
        } else {
            ("✓", ink.success)
        };
        let mut meta = Vec::new();
        if let Some(markers) = heatmap
            && let Some(badge) = heatmap_badge(markers, ink)
        {
            meta.push(badge);
        }
        if let (Some(added), Some(removed)) = (card.added, card.removed) {
            if added > 0 || removed == 0 {
                meta.push((format!("+{added}"), ink.success));
            }
            if removed > 0 {
                meta.push((format!("−{removed}"), ink.danger));
            }
        }
        if !card.diff_lines.is_empty() && self.width >= SPLIT_DIFF_MIN_WIDTH {
            let mode_tag = if self.split_diff { "split" } else { "unified" };
            meta.push((format!("[{mode_tag}]"), ink.muted));
        }
        if let Some(note) = &card.inline_note {
            let fg = if card.failed { ink.warning } else { ink.muted };
            meta.push((fit_cells(note, self.width / 3), fg));
        }
        if card.elapsed_secs >= 1.0 {
            meta.push((format_duration(card.elapsed_secs), ink.muted));
        }
        let clean_detail = sanitize_tool_detail(&card.detail);
        let detail_url = is_file_tool(&card.name)
            .then(|| {
                let raw_path = clean_detail
                    .split_once(" · ")
                    .map_or(clean_detail.as_str(), |(p, _)| p);
                ansi::file_url(self.workspace, raw_path, None)
            })
            .flatten();
        out.push(self.tool_row(&ToolRow {
            mark,
            mark_fg,
            label: &card.label,
            detail: &clean_detail,
            detail_url,
            meta,
        }));
        if !card.diff_lines.is_empty() {
            if self.split_diff && self.width >= SPLIT_DIFF_MIN_WIDTH {
                self.diff_split(&card.diff_lines, expanded_diff, heatmap, out);
            } else {
                self.diff_unified(&card.diff_lines, expanded_diff, heatmap, out);
            }
        }

        let fg = if card.failed && !card.skipped {
            ink.danger
        } else {
            ink.muted
        };
        let quoted = |text: String, fg| {
            StyledLine::plain(Line::from(vec![
                self.span("│ ", ink.faint),
                self.span(text, fg),
            ]))
        };
        for raw in card.snippet_lines.iter().take(MAX_SNIPPET_LINES) {
            out.push(quoted(fit_cells(raw, self.text_width()), fg));
        }
        let more = card.snippet_lines.len().saturating_sub(MAX_SNIPPET_LINES);
        if more > 0 {
            out.push(quoted(format!("… +{more} more"), ink.muted));
        }
    }

    /// Unified inline diff with token/word-level multi-span intraline emphasis,
    /// consensus heatmap gutter, and clickable in-place expand/collapse.
    fn diff_unified(
        &self,
        lines: &[DiffCardLine],
        expanded: bool,
        heatmap: Option<&[ReviewHeatMarker]>,
        out: &mut Vec<StyledLine>,
    ) {
        let ink = self.ink;
        let palette = self.theme.palette;
        let color = |color| rcolor(color, self.theme);
        let limit = if expanded {
            lines.len()
        } else {
            lines.len().min(MAX_INLINE_DIFF_LINES)
        };
        let shown = &lines[..limit];
        let room = self.width.saturating_sub(2);
        let emphasis = changed_word_in(shown);
        let heat_color = heatmap.and_then(|m| heatmap_gutter_color(m, ink));

        for (line, changed) in shown.iter().zip(emphasis) {
            let (rail, mut rail_fg, fg, bg, changed_bg) = match line.kind {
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
            if let Some(hc) = heat_color
                && matches!(line.kind, DiffLineKind::Add | DiffLineKind::Del)
            {
                rail_fg = hc;
            }
            let style = ink.on(fg, bg);
            let changed_style = ink.on(ink.primary, changed_bg);
            let text = fit_cells(&line.text, room);
            let left = room.saturating_sub(text.width());
            let mut spans = vec![Span::styled(pad(rail), ink.on(rail_fg, bg))];
            push_multi_emph_spans(&text, &changed, style, changed_style, &mut spans);
            if left > 0 {
                spans.push(Span::styled(" ".repeat(left), style));
            }
            out.push(StyledLine::plain(Line::from(spans)));
        }
        self.push_diff_expand_footer(lines.len(), shown.len(), expanded, out);
    }

    /// Side-by-side split diff mode on wide terminals (`>= 120` cols) with
    /// token/word-level multi-span intraline highlights on both panes.
    fn diff_split(
        &self,
        lines: &[DiffCardLine],
        expanded: bool,
        heatmap: Option<&[ReviewHeatMarker]>,
        out: &mut Vec<StyledLine>,
    ) {
        let ink = self.ink;
        let palette = self.theme.palette;
        let color = |color| rcolor(color, self.theme);
        let split_rows = pair_diff_lines_for_split(lines);
        let limit = if expanded {
            split_rows.len()
        } else {
            split_rows.len().min(MAX_INLINE_DIFF_LINES)
        };
        let shown = &split_rows[..limit];
        // Layout: `[left_pane] │ [right_pane]`
        let total_w = self.width;
        let divider_w = 3usize; // " │ "
        let left_w = (total_w.saturating_sub(divider_w)) / 2;
        let right_w = total_w.saturating_sub(divider_w + left_w);
        let heat_color = heatmap.and_then(|m| heatmap_gutter_color(m, ink));

        for row in shown {
            if let Some(hunk) = &row.hunk_header {
                let text = fit_cells(hunk, total_w.saturating_sub(2));
                let pad_r = total_w.saturating_sub(2 + text.width());
                out.push(StyledLine::plain(Line::from(vec![
                    Span::styled("│ ", ink.on(ink.faint, ink.well)),
                    Span::styled(text, ink.on(color(palette.diff_hunk), ink.well)),
                    Span::styled(" ".repeat(pad_r), ink.on(ink.muted, ink.well)),
                ])));
                continue;
            }
            let mut spans = Vec::with_capacity(12);
            self.push_split_side(row.left.as_ref(), left_w, heat_color, &mut spans);
            spans.push(Span::styled(" │ ", ink.on(ink.faint, ink.well)));
            self.push_split_side(row.right.as_ref(), right_w, heat_color, &mut spans);
            out.push(StyledLine::plain(Line::from(spans)));
        }
        let truncated_total = if lines.len() > MAX_INLINE_DIFF_LINES {
            lines.len()
        } else {
            shown.len()
        };
        let shown_equiv = if expanded {
            truncated_total
        } else {
            shown.len().min(MAX_INLINE_DIFF_LINES)
        };
        self.push_diff_expand_footer(truncated_total, shown_equiv, expanded, out);
    }

    fn push_split_side(
        &self,
        side: Option<&crate::terminal::ui::diff::SplitSide>,
        pane_w: usize,
        heat_color: Option<RColor>,
        spans: &mut Vec<Span<'static>>,
    ) {
        let ink = self.ink;
        let palette = self.theme.palette;
        let color = |color| rcolor(color, self.theme);
        let Some(side) = side else {
            spans.push(Span::styled(
                " ".repeat(pane_w),
                ink.on(ink.muted, ink.well),
            ));
            return;
        };
        let (rail, mut rail_fg, fg, bg, emph_bg) = match side.kind {
            DiffLineKind::Add => {
                let fg = color(palette.diff_add_fg);
                (
                    "▌",
                    fg,
                    fg,
                    color(palette.diff_add_bg),
                    color(palette.diff_add_emph_bg),
                )
            }
            DiffLineKind::Del => {
                let fg = color(palette.diff_del_fg);
                (
                    "▌",
                    fg,
                    fg,
                    color(palette.diff_del_bg),
                    color(palette.diff_del_emph_bg),
                )
            }
            DiffLineKind::Hunk => ("│", ink.faint, color(palette.diff_hunk), ink.well, ink.well),
            DiffLineKind::Context => ("│", ink.faint, ink.muted, ink.well, ink.well),
        };
        if let Some(hc) = heat_color
            && matches!(side.kind, DiffLineKind::Add | DiffLineKind::Del)
        {
            rail_fg = hc;
        }
        let style = ink.on(fg, bg);
        let emph_style = ink.on(ink.primary, emph_bg);
        let body_w = pane_w.saturating_sub(2);
        let text = fit_cells(&side.text, body_w);
        let pad_r = body_w.saturating_sub(text.width());
        spans.push(Span::styled(pad(rail), ink.on(rail_fg, bg)));
        push_multi_emph_spans(&text, &side.emphasis, style, emph_style, spans);
        if pad_r > 0 {
            spans.push(Span::styled(" ".repeat(pad_r), style));
        }
    }

    fn push_diff_expand_footer(
        &self,
        total_lines: usize,
        shown_lines: usize,
        expanded: bool,
        out: &mut Vec<StyledLine>,
    ) {
        let ink = self.ink;
        let room = self.width.saturating_sub(2);
        if !expanded && total_lines > shown_lines {
            let more = total_lines - shown_lines;
            let text = fit_cells(&format!("▸ … +{more} more (click to expand)"), room);
            let left = room.saturating_sub(text.width());
            out.push(StyledLine::plain(Line::from(vec![
                Span::styled("│ ", ink.on(ink.accent, ink.well)),
                Span::styled(text, ink.on(ink.muted, ink.well)),
                Span::styled(" ".repeat(left), ink.on(ink.muted, ink.well)),
            ])));
        } else if expanded && total_lines > MAX_INLINE_DIFF_LINES {
            let text = fit_cells("▾ collapse diff", room);
            let left = room.saturating_sub(text.width());
            out.push(StyledLine::plain(Line::from(vec![
                Span::styled("│ ", ink.on(ink.accent, ink.well)),
                Span::styled(text, ink.on(ink.muted, ink.well)),
                Span::styled(" ".repeat(left), ink.on(ink.muted, ink.well)),
            ])));
        }
    }

    fn todos(&self, list: &TodoList, out: &mut Vec<StyledLine>) {
        let ink = self.ink;
        let is_done = |status| status == TodoStatus::Completed;
        let done = list.items.iter().filter(|i| is_done(i.status)).count();
        out.push(StyledLine::plain(Line::from(vec![
            self.span(pad(""), ink.muted),
            self.bold("Tasks", ink.primary),
            self.span(format!("  {done} of {}", list.items.len()), ink.muted),
        ])));
        for item in &list.items {
            let (mark, mark_fg, fg) = match item.status {
                TodoStatus::Completed => ("✓", ink.success, ink.muted),
                TodoStatus::InProgress => ("▸", ink.accent, ink.primary),
                TodoStatus::Pending => ("○", ink.muted, ink.secondary),
            };
            let text = StyledLine::plain(Line::from(self.span(safe(&item.content), fg)));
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
        out: &mut Vec<StyledLine>,
    ) {
        let ink = self.ink;
        let fg = self.tone(tone);
        let base = ink.on(ink.secondary, ink.canvas);
        let mut lines: Vec<StyledLine> = body
            .iter()
            .map(|raw| ansi_to_styled_line(raw, base, ink.styled))
            .collect();
        // A panel brings a heading of its own, over a rule.
        let is_rule = |line: &StyledLine| {
            let text = line_text(&line.line);
            text.trim().len() > 3 && text.trim().chars().all(|c| c == '─')
        };
        let panel = lines.iter().take(3).any(is_rule);
        lines.retain(|line| !is_rule(line));
        let is_empty = |line: &StyledLine| line_text(&line.line).trim().is_empty();
        let start = lines.iter().take_while(|line| is_empty(line)).count();
        lines.drain(..start);

        let indent_of = |line: &StyledLine| {
            let text = line_text(&line.line);
            text.len() - text.trim_start_matches(' ').len()
        };
        let with_text = lines.iter().filter(|line| !is_empty(line));
        let indent = with_text.map(indent_of).min().unwrap_or(0);

        let titled = title.filter(|_| !panel);
        if let Some(title) = titled {
            out.push(StyledLine::plain(Line::from(vec![
                self.bold("◆ ", fg),
                self.bold(fit_cells(title, self.text_width()), ink.primary),
            ])));
        }
        let headed = titled.is_some() || panel;
        for (index, line) in lines.into_iter().enumerate() {
            let line = drop_cells_styled(line, indent);
            if line_text(&line.line).contains(['│', '┌', '╭', '├', '╰']) {
                self.push_drawn(line, out);
                continue;
            }
            let (own, line) = split_mark_styled(line);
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
    fn push_drawn(&self, mut line: StyledLine, out: &mut Vec<StyledLine>) {
        let inset_w = usize::from(TEXT_INSET);
        line.line
            .spans
            .insert(0, self.span(pad(""), self.ink.muted));
        for link in &mut line.links {
            link.start_col += inset_w;
            link.end_col += inset_w;
        }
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

fn is_file_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "edit_file" | "write_file" | "multi_edit" | "apply_patch"
    )
}

fn heatmap_badge(markers: &[ReviewHeatMarker], ink: Ink) -> Option<(String, RColor)> {
    let hottest = markers.iter().max_by_key(|m| m.reviewers_flagged)?;
    let total = hottest.reviewers_total.max(1);
    let flagged = hottest.reviewers_flagged;
    let (glyph, color) = if flagged >= 2 {
        ("██", ink.danger)
    } else if flagged == 1 {
        ("▓▓", ink.warning)
    } else {
        ("░░", ink.success)
    };
    Some((format!("{glyph} {flagged}/{total} review"), color))
}

fn heatmap_gutter_color(markers: &[ReviewHeatMarker], ink: Ink) -> Option<RColor> {
    let hottest = markers.iter().max_by_key(|m| m.reviewers_flagged)?;
    if hottest.reviewers_flagged >= 2 {
        Some(ink.danger)
    } else if hottest.reviewers_flagged == 1 {
        Some(ink.warning)
    } else {
        None
    }
}

fn push_multi_emph_spans(
    text: &str,
    emphs: &[(usize, usize)],
    base_style: ratatui::style::Style,
    emph_style: ratatui::style::Style,
    spans: &mut Vec<Span<'static>>,
) {
    if emphs.is_empty() {
        spans.push(Span::styled(text.to_owned(), base_style));
        return;
    }
    let mut cursor = 0usize;
    for &(start, end) in emphs {
        let s = start.max(cursor);
        let e = end.min(text.len());
        if s >= e || !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            continue;
        }
        if s > cursor {
            spans.push(Span::styled(text[cursor..s].to_owned(), base_style));
        }
        spans.push(Span::styled(text[s..e].to_owned(), emph_style));
        cursor = e;
    }
    if cursor < text.len() {
        spans.push(Span::styled(text[cursor..].to_owned(), base_style));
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

/// `styled` without its first `count` characters, shifting `OSC 8` links cleanly.
fn drop_cells_styled(mut styled: StyledLine, count: usize) -> StyledLine {
    if count == 0 {
        return styled;
    }
    let mut left = count;
    let mut dropped_width = 0usize;
    for span in &mut styled.line.spans {
        let dropped = span.content.chars().take(left);
        let (chars, cut) = dropped.fold((0, 0), |(n, len), c| (n + 1, len + c.len_utf8()));
        dropped_width += span.content[..cut].width();
        left -= chars;
        span.content.to_mut().drain(..cut);
    }
    styled.line.spans.retain(|span| !span.content.is_empty());
    styled.links.retain_mut(|link| {
        if link.end_col <= dropped_width {
            return false;
        }
        link.start_col = link.start_col.saturating_sub(dropped_width);
        link.end_col = link.end_col.saturating_sub(dropped_width);
        link.end_col > link.start_col
    });
    styled
}

/// The mark that `styled` starts with, if it does, and the rest of it.
fn split_mark_styled(styled: StyledLine) -> (Option<String>, StyledLine) {
    let text = line_text(&styled.line);
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(mark), Some(' ')) if "✓✗✕!↳◆◈●○◐▸›·•↻↺⚠–✦".contains(mark) =>
        {
            let spaces = text.chars().skip(1).take_while(|c| *c == ' ').count();
            (
                Some(mark.to_string()),
                drop_cells_styled(styled, 1 + spaces),
            )
        }
        _ => (None, styled),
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

/// Token/word-level multi-span changed byte ranges for each diff line (with sign included).
fn changed_word_in(lines: &[DiffCardLine]) -> Vec<Vec<(usize, usize)>> {
    let without_sign: Vec<(char, &str)> = lines
        .iter()
        .map(|line| match line.kind {
            DiffLineKind::Del => ('-', line.text.get(1..).unwrap_or("")),
            DiffLineKind::Add => ('+', line.text.get(1..).unwrap_or("")),
            _ => (' ', ""),
        })
        .collect();
    changed_word_spans(&without_sign)
        .into_iter()
        .map(|spans| {
            spans
                .into_iter()
                .map(|(from, to)| (from + 1, to + 1))
                .collect()
        })
        .collect()
}
