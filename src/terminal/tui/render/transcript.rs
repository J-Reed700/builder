//! Virtualized scrollable transcript renderer built on a unified architectural
//! column grid (`TRANSCRIPT_MEASURE = 96`) with per-block `RenderCache`.
//!
//! Renders user prompt cards (left electric accent rail on cool-tinted surface),
//! assistant turns (header, collapsible thinking chip, Zed-style studio code
//! panels, grouped reads, IDE-grade unified diff cards with word-level emphasis
//! and visual diffstats, sanitized shell rows, progress-metered todo cards, and
//! telemetry footers), system cards, a sleek scrollbar, and a floating jump pill.

use super::cache::Block;
use super::sidebar::diffstat_squares;
use super::{TRANSCRIPT_MEASURE, smooth_bar_spans};
use crate::terminal::input::layout::wrap;
use crate::terminal::tui::markdown_lines::{
    ansi_to_ratatui_line, fit_cells, rcolor, render_markdown_lines,
};
use crate::terminal::tui::state::{
    AssistantBlock, AssistantSegment, ClickTarget, DiffCardLine, DiffLineKind, HitRegion,
    ReadGroupItem, SystemTone, ToolCard, TranscriptEntry, TuiState, format_duration,
};
use crate::terminal::ui::{compact_count, safe, theme::Theme};
use builder_core::domain::todo::Status as TodoStatus;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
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
    styled: bool,
    hit_regions: &mut Vec<HitRegion>,
) -> TranscriptView {
    if area.width < 10 || area.height == 0 {
        return TranscriptView {
            height: 1,
            ..TranscriptView::default()
        };
    }

    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let scrollbar_col = 1u16;
    let pad_left = 2u16;
    let pad_right = 2u16;
    let content_x = area.x + pad_left;
    let content_w = area
        .width
        .saturating_sub(pad_left + pad_right + scrollbar_col)
        .max(12) as usize;
    let measure = content_w.min(TRANSCRIPT_MEASURE);

    let mut cache = state.rendered.borrow_mut();
    cache.prepare(measure, theme, styled);
    let blank: Block = Arc::new(vec![empty_canvas_line(canvas_bg, styled)]);
    let mut blocks: Vec<Block> = vec![Arc::clone(&blank)];
    let mut entry_starts: Vec<usize> = Vec::with_capacity(state.transcript.len());
    let mut total = 1;

    for (index, entry) in state.transcript.iter().enumerate() {
        entry_starts.push(total);
        let first = blocks.len();
        match entry {
            TranscriptEntry::User { text } => {
                blocks.push(cache.entries.get(index, entry, |out| {
                    render_user_entry(text, measure, theme, styled, out);
                }));
            }
            TranscriptEntry::Assistant(block) => {
                let mut header = Vec::new();
                render_assistant_header(block, measure, theme, styled, &mut header);
                blocks.push(Arc::new(header));
                let body_w = measure.saturating_sub(2).max(16);
                for (position, segment) in block.segments.iter().enumerate() {
                    if position > 0 {
                        blocks.push(Arc::clone(&blank));
                    }
                    blocks.push(cache.segments.get((index, position), segment, |out| {
                        render_segment(segment, body_w, theme, styled, out);
                    }));
                }
                let mut footer = Vec::new();
                render_turn_footer(block, theme, styled, &mut footer);
                blocks.push(Arc::new(footer));
            }
            TranscriptEntry::SystemCard {
                title,
                tone,
                lines: body,
            } => {
                blocks.push(cache.entries.get(index, entry, |out| {
                    render_system_card(title.as_deref(), *tone, body, measure, theme, styled, out);
                }));
            }
        }
        blocks.push(Arc::clone(&blank));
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
        let scroll_from_bottom = state.held_scroll(total, content_w).min(max_scroll);
        max_scroll.saturating_sub(scroll_from_bottom)
    };
    let scroll_from_bottom = max_scroll.saturating_sub(top_index);

    let text_rect = Rect::new(
        content_x,
        area.y,
        area.width.saturating_sub(pad_left + scrollbar_col),
        area.height,
    );
    let visible: Vec<Line<'static>> = blocks
        .iter()
        .flat_map(|block| block.iter())
        .skip(top_index)
        .take(viewport_h)
        .cloned()
        .collect();
    Paragraph::new(visible).render(text_rect, buf);

    // Sleek thin vertical scrollbar on the right edge when scrollable.
    if total > viewport_h {
        render_scrollbar(area, buf, total, viewport_h, top_index, theme, styled);
    }

    // Floating `↓ Jump to latest` pill at bottom-right when user scrolled up.
    if scroll_from_bottom > 0 && area.height >= 3 && area.width >= 26 {
        let pill = format!(" ↓ Jump to latest ({scroll_from_bottom}) ");
        let pw = pill.width() as u16;
        if pw + 3 < area.width {
            let px = area.right().saturating_sub(pw + 2);
            let py = area.bottom().saturating_sub(1);
            let pill_style = if styled {
                RStyle::default()
                    .fg(rcolor(surfaces.canvas_bg, theme))
                    .bg(rcolor(theme.palette.accent, theme))
                    .add_modifier(Modifier::BOLD)
            } else {
                RStyle::default()
            };
            Paragraph::new(Line::from(Span::styled(pill, pill_style)))
                .render(Rect::new(px, py, pw, 1), buf);
            hit_regions.push(HitRegion {
                x: px,
                y: py,
                width: pw,
                height: 1,
                target: ClickTarget::JumpLatest,
            });
        }
    }

    TranscriptView {
        total_lines: total,
        height: viewport_h,
        width: content_w,
        scroll_from_bottom,
    }
}

fn render_user_entry(
    text: &str,
    measure: usize,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let user_bg = rcolor(surfaces.user_bg, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let bar_style = style_fg_bg(accent_fg, user_bg, true, styled);
    let label_style = style_fg_bg(accent_fg, user_bg, true, styled);
    let text_style = style_fg_bg(primary_fg, user_bg, false, styled);
    let fill_style = if styled {
        RStyle::default().bg(user_bg)
    } else {
        RStyle::default()
    };

    let card_w = measure;
    let inner_w = card_w.saturating_sub(4).max(8);

    // Header row inside elevated user prompt card: `▌ You`
    let header_pad = card_w.saturating_sub(5);
    out.push(Line::from(vec![
        Span::styled("▌ ", bar_style),
        Span::styled("You", label_style),
        Span::styled(" ".repeat(header_pad), fill_style),
    ]));

    let clean = safe(text);
    for raw_line in clean.lines() {
        let wrapped = if raw_line.is_empty() {
            vec![String::new()]
        } else {
            wrap(raw_line, inner_w)
        };
        for seg in wrapped {
            let pad = card_w.saturating_sub(2 + seg.width());
            out.push(Line::from(vec![
                Span::styled("▌ ", bar_style),
                Span::styled(seg, text_style),
                Span::styled(" ".repeat(pad), fill_style),
            ]));
        }
    }
}

fn render_assistant_header(
    block: &AssistantBlock,
    measure: usize,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let sec_accent = rcolor(surfaces.accent_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let badge_bg = rcolor(surfaces.badge_bg, theme);

    // Assistant header row: ◆ Buildog  [model]  [▸ Thought 1.2s]  ────────
    let mut hdr_spans: Vec<Span<'static>> = vec![
        Span::styled("◆ ", style_fg_bg(accent_fg, canvas_bg, true, styled)),
        Span::styled("Buildog", style_fg_bg(accent_fg, canvas_bg, true, styled)),
    ];
    if !block.model.is_empty() {
        let m = fit_cells(&block.model, 32);
        hdr_spans.push(Span::styled(
            "  ",
            style_fg_bg(muted_fg, canvas_bg, false, styled),
        ));
        hdr_spans.push(Span::styled(
            format!(" {m} "),
            style_fg_bg(muted_fg, badge_bg, false, styled),
        ));
    }
    if let Some(thinking) = &block.thinking {
        let chip = if thinking.active {
            " ◐ Thinking… ".to_owned()
        } else if thinking.duration_secs >= 0.1 {
            format!(" ▸ Thought {} ", format_duration(thinking.duration_secs))
        } else {
            " ▸ Thought ".to_owned()
        };
        hdr_spans.push(Span::styled(
            " ",
            style_fg_bg(muted_fg, canvas_bg, false, styled),
        ));
        hdr_spans.push(Span::styled(
            chip,
            style_fg_bg(sec_accent, badge_bg, false, styled),
        ));
    }
    let used: usize = hdr_spans.iter().map(|s| s.content.width()).sum();
    if measure > used + 4 {
        hdr_spans.push(Span::styled(
            "  ",
            style_fg_bg(muted_fg, canvas_bg, false, styled),
        ));
        hdr_spans.push(Span::styled(
            "─".repeat(measure - used - 2),
            style_fg_bg(hairline_fg, canvas_bg, false, styled),
        ));
    }
    out.push(Line::from(hdr_spans));

    // Active thinking single-line dimmed preview right beneath header.
    if let Some(thinking) = &block.thinking
        && thinking.active
        && !thinking.preview.is_empty()
    {
        let preview = fit_cells(&thinking.preview, measure.saturating_sub(6));
        let italic_muted = if styled {
            RStyle::default()
                .fg(muted_fg)
                .bg(canvas_bg)
                .add_modifier(Modifier::ITALIC)
        } else {
            RStyle::default()
        };
        out.push(Line::from(vec![
            Span::styled("  │ ", style_fg_bg(sec_accent, canvas_bg, false, styled)),
            Span::styled(preview, italic_muted),
        ]));
    }
}

fn render_segment(
    segment: &AssistantSegment,
    body_w: usize,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    match segment {
        AssistantSegment::Markdown(md) => {
            let md_lines = render_markdown_lines(md, body_w, theme, styled);
            for mut line in md_lines {
                line.spans.insert(
                    0,
                    Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
                );
                out.push(line);
            }
        }
        AssistantSegment::ReadGroup(entries) => {
            render_read_group(entries, body_w, theme, styled, out);
        }
        AssistantSegment::Tool(card) => {
            render_tool_card(card, body_w, theme, styled, out);
        }
        AssistantSegment::Todos(list) => {
            render_todo_card(list, body_w, theme, styled, out);
        }
        AssistantSegment::Notice { icon, tone, text } => {
            render_inline_notice(icon, *tone, text, body_w, theme, styled, out);
        }
    }
}

/// Turn telemetry footer: `2.3s · 4 actions · 79.0k in / 1.7k out · 336 tok/s`
fn render_turn_footer(
    block: &AssistantBlock,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    if let Some(tel) = &block.telemetry {
        let mut parts: Vec<String> = Vec::new();
        parts.push(format_duration(tel.elapsed_secs));
        if tel.thought_secs >= 0.5 {
            parts.push(format!("thought {}", format_duration(tel.thought_secs)));
        }
        if tel.actions > 0 {
            parts.push(format!(
                "{} {}",
                tel.actions,
                if tel.actions == 1 {
                    "action"
                } else {
                    "actions"
                }
            ));
        }
        if tel.input_tokens > 0 || tel.output_tokens > 0 {
            let mut tok = format!(
                "{} in / {} out",
                compact_count(tel.input_tokens),
                compact_count(tel.output_tokens)
            );
            if tel.cached_tokens > 0 {
                tok.push_str(&format!(" ({} cached)", compact_count(tel.cached_tokens)));
            }
            parts.push(tok);
        }
        if let Some(tps) = tel.tok_per_sec
            && tps >= 1.0
        {
            parts.push(format!("{tps:.0} tok/s"));
        }
        if !parts.is_empty() {
            out.push(empty_canvas_line(canvas_bg, styled));
            out.push(Line::from(vec![
                Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
                Span::styled(
                    parts.join(" · "),
                    style_fg_bg(muted_fg, canvas_bg, false, styled),
                ),
            ]));
        }
    }
}

fn render_read_group(
    entries: &[ReadGroupItem],
    card_w: usize,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let card_bg = rcolor(surfaces.card_bg, theme);
    let success_fg = rcolor(theme.palette.success, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let fill = if styled {
        RStyle::default().bg(card_bg)
    } else {
        RStyle::default()
    };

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
    let timing = if elapsed >= 0.5 {
        format_duration(elapsed)
    } else {
        String::new()
    };

    let left_used = 4 + summary.width() + 2;
    let right_used = if timing.is_empty() {
        1
    } else {
        timing.width() + 2
    };
    let target_budget = card_w.saturating_sub(left_used + right_used).max(8);
    let fitted_targets = fit_cells(&targets, target_budget);
    let used = left_used + fitted_targets.width() + right_used;
    let gap = card_w.saturating_sub(used);

    let mut spans = vec![
        Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
        Span::styled("▎ ", style_fg_bg(success_fg, card_bg, false, styled)),
        Span::styled("✓ ", style_fg_bg(success_fg, card_bg, true, styled)),
        Span::styled(summary, style_fg_bg(primary_fg, card_bg, true, styled)),
        Span::styled("  ", fill),
        Span::styled(
            fitted_targets,
            style_fg_bg(muted_fg, card_bg, false, styled),
        ),
        Span::styled(" ".repeat(gap + 1), fill),
    ];
    if !timing.is_empty() {
        spans.push(Span::styled(
            timing,
            style_fg_bg(muted_fg, card_bg, false, styled),
        ));
        spans.push(Span::styled(" ", fill));
    }
    out.push(Line::from(spans));
}

fn render_tool_card(
    card: &ToolCard,
    card_w: usize,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let card_bg = rcolor(surfaces.card_bg, theme);
    let code_bg = rcolor(surfaces.code_bg, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let success_fg = rcolor(theme.palette.success, theme);
    let warning_fg = rcolor(theme.palette.warning, theme);
    let danger_fg = rcolor(theme.palette.danger, theme);
    let add_fg = rcolor(theme.palette.diff_add_fg, theme);
    let add_bg = rcolor(theme.palette.diff_add_bg, theme);
    let add_emph_bg = rcolor(theme.palette.diff_add_emph_bg, theme);
    let del_fg = rcolor(theme.palette.diff_del_fg, theme);
    let del_bg = rcolor(theme.palette.diff_del_bg, theme);
    let del_emph_bg = rcolor(theme.palette.diff_del_emph_bg, theme);
    let hunk_fg = rcolor(theme.palette.diff_hunk, theme);

    let (icon, accent) = if card.skipped {
        ("–", muted_fg)
    } else if card.failed {
        ("!", danger_fg)
    } else {
        ("✓", success_fg)
    };
    let fill_card = if styled {
        RStyle::default().bg(card_bg)
    } else {
        RStyle::default()
    };

    // IDE-grade unified diff card (Zed / Delta / GitHub aesthetic) with
    // elevated header bar, visual diffstat blocks, color-coded left rail,
    // and inline word-level diff emphasis on adjacent `-`/`+` line pairs.
    if !card.diff_lines.is_empty() && card_w >= 36 {
        let delta_added = card.added.unwrap_or(0);
        let delta_removed = card.removed.unwrap_or(0);
        let (add_sq, del_sq) = diffstat_squares(delta_added, delta_removed, 5);

        let mut right_spans: Vec<Span<'static>> = Vec::new();
        let mut right_w = 1usize;
        if delta_added > 0 || delta_removed == 0 {
            let s_txt = format!("+{delta_added}");
            right_w += s_txt.width();
            right_spans.push(Span::styled(
                s_txt,
                style_fg_bg(add_fg, card_bg, true, styled),
            ));
        }
        if delta_removed > 0 {
            if !right_spans.is_empty() {
                right_spans.push(Span::styled(" ", fill_card));
                right_w += 1;
            }
            let s_txt = format!("-{delta_removed}");
            right_w += s_txt.width();
            right_spans.push(Span::styled(
                s_txt,
                style_fg_bg(del_fg, card_bg, true, styled),
            ));
        }
        if add_sq + del_sq > 0 {
            right_spans.push(Span::styled("  ", fill_card));
            right_w += 2 + add_sq + del_sq;
            if add_sq > 0 {
                right_spans.push(Span::styled(
                    "▪".repeat(add_sq),
                    style_fg_bg(add_fg, card_bg, false, styled),
                ));
            }
            if del_sq > 0 {
                right_spans.push(Span::styled(
                    "▪".repeat(del_sq),
                    style_fg_bg(del_fg, card_bg, false, styled),
                ));
            }
        }
        if card.elapsed_secs >= 1.0 {
            let d = format!("  {}", format_duration(card.elapsed_secs));
            right_w += d.width();
            right_spans.push(Span::styled(
                d,
                style_fg_bg(muted_fg, card_bg, false, styled),
            ));
        }
        right_spans.push(Span::styled(" ", fill_card));

        let prefix_w = 2 + icon.width() + 1 + card.label.width() + 2;
        let detail_budget = card_w.saturating_sub(prefix_w + right_w + 2).max(8);
        let detail = fit_cells(&card.detail, detail_budget);
        let gap = card_w.saturating_sub(prefix_w + detail.width() + right_w);

        let mut header = vec![
            Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
            Span::styled("▎ ", style_fg_bg(accent_fg, card_bg, true, styled)),
            Span::styled(
                format!("{icon} "),
                style_fg_bg(accent, card_bg, true, styled),
            ),
            Span::styled(
                format!("{}  ", card.label),
                style_fg_bg(primary_fg, card_bg, true, styled),
            ),
            Span::styled(detail, style_fg_bg(accent_fg, card_bg, false, styled)),
            Span::styled(" ".repeat(gap), fill_card),
        ];
        header.extend(right_spans);
        out.push(Line::from(header));

        let shown = card.diff_lines.len().min(MAX_INLINE_DIFF_LINES);
        let emphasis = compute_pair_emphasis(&card.diff_lines[..shown]);
        let body_budget = card_w.saturating_sub(3);

        for (idx, dline) in card.diff_lines.iter().take(shown).enumerate() {
            let (rail_fg, row_fg, row_bg, emph_bg, bold) = match dline.kind {
                DiffLineKind::Add => (add_fg, add_fg, add_bg, add_emph_bg, false),
                DiffLineKind::Del => (del_fg, del_fg, del_bg, del_emph_bg, false),
                DiffLineKind::Hunk => (hunk_fg, hunk_fg, code_bg, code_bg, true),
                DiffLineKind::Context => (hairline_fg, muted_fg, code_bg, code_bg, false),
            };
            let rail = match dline.kind {
                DiffLineKind::Add | DiffLineKind::Del => "▌",
                _ => "│",
            };
            let text = fit_cells(&dline.text, body_budget);
            let pad = body_budget.saturating_sub(text.width());
            let row_style = style_fg_bg(row_fg, row_bg, bold, styled);
            let emph_style = style_fg_bg(primary_fg, emph_bg, true, styled);

            let mut row = vec![
                Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
                Span::styled(rail, style_fg_bg(rail_fg, row_bg, true, styled)),
                Span::styled(" ", row_style),
            ];
            if styled
                && let Some((start, end)) = emphasis[idx]
                && start < end
                && end <= text.len()
                && text.is_char_boundary(start)
                && text.is_char_boundary(end)
            {
                if start > 0 {
                    row.push(Span::styled(text[..start].to_owned(), row_style));
                }
                row.push(Span::styled(text[start..end].to_owned(), emph_style));
                if end < text.len() {
                    row.push(Span::styled(text[end..].to_owned(), row_style));
                }
            } else {
                row.push(Span::styled(text, row_style));
            }
            row.push(Span::styled(format!("{} ", " ".repeat(pad)), row_style));
            out.push(Line::from(row));
        }

        if card.diff_lines.len() > MAX_INLINE_DIFF_LINES {
            let more = card.diff_lines.len() - MAX_INLINE_DIFF_LINES;
            let msg = format!(
                "… +{more} more diff line{}",
                if more == 1 { "" } else { "s" }
            );
            let pad = card_w.saturating_sub(3 + msg.width());
            out.push(Line::from(vec![
                Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
                Span::styled("│ ", style_fg_bg(hairline_fg, code_bg, false, styled)),
                Span::styled(msg, style_fg_bg(muted_fg, code_bg, false, styled)),
                Span::styled(
                    " ".repeat(pad + 1),
                    style_fg_bg(muted_fg, code_bg, false, styled),
                ),
            ]));
        }

        if styled {
            out.push(Line::from(vec![
                Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
                Span::styled(
                    "─".repeat(card_w),
                    style_fg_bg(hairline_fg, code_bg, false, styled),
                ),
            ]));
        }
        return;
    }

    // Standard elevated tool row (Run command, Write, failed call, etc.).
    let mut meta_spans: Vec<(String, RColor, bool)> = Vec::new();
    if let (Some(a), Some(r)) = (card.added, card.removed) {
        if a > 0 || r == 0 {
            meta_spans.push((format!("+{a}"), add_fg, true));
        }
        if r > 0 {
            meta_spans.push((format!("-{r}"), del_fg, true));
        }
    }
    if let Some(note) = &card.inline_note {
        let color = if card.failed { warning_fg } else { muted_fg };
        meta_spans.push((safe(note), color, card.failed));
    }
    if card.elapsed_secs >= 1.0 {
        meta_spans.push((format_duration(card.elapsed_secs), muted_fg, false));
    }

    let meta_w: usize = meta_spans.iter().map(|(t, _, _)| t.width() + 2).sum();
    let prefix_w = 4 + card.label.width() + 2;
    let detail_budget = card_w.saturating_sub(prefix_w + meta_w + 2).max(10);
    let clean_detail = sanitize_tool_detail(&card.detail);
    let detail = fit_cells(&clean_detail, detail_budget);
    let gap = card_w.saturating_sub(prefix_w + detail.width() + meta_w + 1);

    let mut row = vec![
        Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
        Span::styled("▎ ", style_fg_bg(accent, card_bg, false, styled)),
        Span::styled(
            format!("{icon} "),
            style_fg_bg(accent, card_bg, true, styled),
        ),
        Span::styled(
            format!("{}  ", card.label),
            style_fg_bg(primary_fg, card_bg, true, styled),
        ),
        Span::styled(detail, style_fg_bg(muted_fg, card_bg, false, styled)),
        Span::styled(" ".repeat(gap + 1), fill_card),
    ];
    for (text, color, bold) in meta_spans {
        row.push(Span::styled(
            format!("{text}  "),
            style_fg_bg(color, card_bg, bold, styled),
        ));
    }
    out.push(Line::from(row));

    // Compact snippet lines beneath (`⎿ ...`) for errors or shell output.
    if !card.snippet_lines.is_empty() {
        let snip_w = card_w.saturating_sub(8).max(12);
        let shown = card.snippet_lines.len().min(MAX_SNIPPET_LINES);
        for (idx, raw) in card.snippet_lines.iter().take(shown).enumerate() {
            let text = fit_cells(raw, snip_w);
            let fg = if card.failed && !card.skipped {
                danger_fg
            } else {
                muted_fg
            };
            let lead = if idx == 0 { "  ⎿ " } else { "    " };
            let pad = card_w.saturating_sub(2 + lead.width() + text.width());
            out.push(Line::from(vec![
                Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
                Span::styled("▎ ", style_fg_bg(accent, card_bg, false, styled)),
                Span::styled(lead, style_fg_bg(hairline_fg, card_bg, false, styled)),
                Span::styled(text, style_fg_bg(fg, card_bg, false, styled)),
                Span::styled(" ".repeat(pad), fill_card),
            ]));
        }
        if card.snippet_lines.len() > MAX_SNIPPET_LINES {
            let more = card.snippet_lines.len() - MAX_SNIPPET_LINES;
            let msg = format!("… +{more} more lines");
            let pad = card_w.saturating_sub(6 + msg.width());
            out.push(Line::from(vec![
                Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
                Span::styled("▎ ", style_fg_bg(accent, card_bg, false, styled)),
                Span::styled("    ", fill_card),
                Span::styled(msg, style_fg_bg(muted_fg, card_bg, false, styled)),
                Span::styled(" ".repeat(pad), fill_card),
            ]));
        }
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

/// Find the differing character span inside adjacent `-` / `+` diff line pairs
/// so edited tokens pop with word-level emphasis (like GitHub / Delta / Zed).
fn compute_pair_emphasis(lines: &[DiffCardLine]) -> Vec<Option<(usize, usize)>> {
    let mut out = vec![None; lines.len()];
    let mut i = 0;
    while i + 1 < lines.len() {
        if lines[i].kind == DiffLineKind::Del && lines[i + 1].kind == DiffLineKind::Add {
            let a = lines[i].text.as_str();
            let b = lines[i + 1].text.as_str();
            let a_body = a.get(1..).unwrap_or(a);
            let b_body = b.get(1..).unwrap_or(b);
            let prefix = a_body
                .chars()
                .zip(b_body.chars())
                .take_while(|(ca, cb)| ca == cb)
                .map(|(ca, _)| ca.len_utf8())
                .sum::<usize>();
            let a_rem = &a_body[prefix..];
            let b_rem = &b_body[prefix..];
            let suffix = a_rem
                .chars()
                .rev()
                .zip(b_rem.chars().rev())
                .take_while(|(ca, cb)| ca == cb)
                .map(|(ca, _)| ca.len_utf8())
                .sum::<usize>();
            let a_end = a_body.len().saturating_sub(suffix);
            let b_end = b_body.len().saturating_sub(suffix);
            let sign_off = a.len().saturating_sub(a_body.len());
            if prefix < a_end {
                out[i] = Some((sign_off + prefix, sign_off + a_end));
            }
            let b_sign_off = b.len().saturating_sub(b_body.len());
            if prefix < b_end {
                out[i + 1] = Some((b_sign_off + prefix, b_sign_off + b_end));
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

fn render_todo_card(
    list: &builder_core::domain::todo::List,
    card_w: usize,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let card_bg = rcolor(surfaces.card_bg, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let success_fg = rcolor(theme.palette.success, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let fill = if styled {
        RStyle::default().bg(card_bg)
    } else {
        RStyle::default()
    };

    let done = list
        .items
        .iter()
        .filter(|i| i.status == TodoStatus::Completed)
        .count();
    let total = list.items.len();
    let pct = done.saturating_mul(100) / total.max(1);
    let header = format!("Tasks  {done}/{total}");
    let bar_w = 10usize;
    let pct_str = format!(" {pct}% ");
    let right_w = bar_w + pct_str.width();
    let gap = card_w.saturating_sub(2 + header.width() + right_w);

    let mut hdr = vec![
        Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
        Span::styled("▎ ", style_fg_bg(accent_fg, card_bg, true, styled)),
        Span::styled(header, style_fg_bg(accent_fg, card_bg, true, styled)),
        Span::styled(" ".repeat(gap), fill),
    ];
    hdr.extend(smooth_bar_spans(
        pct,
        bar_w,
        accent_fg,
        card_bg,
        hairline_fg,
        styled,
    ));
    hdr.push(Span::styled(
        pct_str,
        style_fg_bg(muted_fg, card_bg, false, styled),
    ));
    out.push(Line::from(hdr));

    for item in &list.items {
        let (glyph, g_fg, t_fg, bold) = match item.status {
            TodoStatus::Completed => ("✓", success_fg, muted_fg, false),
            TodoStatus::InProgress => ("▸", accent_fg, primary_fg, true),
            TodoStatus::Pending => ("○", muted_fg, muted_fg, false),
        };
        let text = fit_cells(&item.content, card_w.saturating_sub(8));
        let pad = card_w.saturating_sub(6 + text.width());
        out.push(Line::from(vec![
            Span::styled("  ", style_fg_bg(muted_fg, canvas_bg, false, styled)),
            Span::styled("▎ ", style_fg_bg(accent_fg, card_bg, false, styled)),
            Span::styled(
                format!("  {glyph} "),
                style_fg_bg(g_fg, card_bg, true, styled),
            ),
            Span::styled(text, style_fg_bg(t_fg, card_bg, bold, styled)),
            Span::styled(" ".repeat(pad), fill),
        ]));
    }
}

fn render_inline_notice(
    icon: &str,
    tone: SystemTone,
    text: &str,
    width: usize,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let fg = tone_color(tone, theme);
    let wrapped = wrap(&safe(text), width.saturating_sub(6).max(12));
    for (idx, line) in wrapped.into_iter().enumerate() {
        let lead = if idx == 0 {
            format!("  {icon} ")
        } else {
            "    ".to_owned()
        };
        out.push(Line::from(vec![
            Span::styled(lead, style_fg_bg(fg, canvas_bg, idx == 0, styled)),
            Span::styled(line, style_fg_bg(fg, canvas_bg, false, styled)),
        ]));
    }
}

fn render_system_card(
    title: Option<&str>,
    tone: SystemTone,
    body: &[String],
    measure: usize,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let card_bg = rcolor(surfaces.card_bg, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let accent = tone_color(tone, theme);
    let bar_style = style_fg_bg(accent, card_bg, true, styled);
    let base_style = style_fg_bg(primary_fg, card_bg, false, styled);
    let fill = if styled {
        RStyle::default().bg(card_bg)
    } else {
        RStyle::default()
    };

    let card_w = measure;
    if let Some(t) = title {
        let label = fit_cells(t, card_w.saturating_sub(6));
        let pad = card_w.saturating_sub(2 + label.width());
        out.push(Line::from(vec![
            Span::styled("▌ ", bar_style),
            Span::styled(label, style_fg_bg(accent, card_bg, true, styled)),
            Span::styled(" ".repeat(pad), fill),
        ]));
    }

    for raw in body {
        let mut parsed = ansi_to_ratatui_line(raw, base_style, styled);
        let used = parsed.width();
        let pad = card_w.saturating_sub(2 + used);
        parsed.spans.insert(0, Span::styled("▌ ", bar_style));
        if pad > 0 {
            parsed.spans.push(Span::styled(" ".repeat(pad), fill));
        }
        out.push(parsed);
    }
}

fn render_scrollbar(
    area: Rect,
    buf: &mut Buffer,
    total: usize,
    viewport_h: usize,
    top_index: usize,
    theme: Theme,
    styled: bool,
) {
    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let track_fg = rcolor(surfaces.hairline, theme);
    let thumb_fg = rcolor(theme.palette.accent, theme);
    let x = area.right().saturating_sub(1);
    let h = usize::from(area.height).max(1);
    let thumb_h = ((viewport_h * h) / total.max(1)).clamp(1, h);
    let max_top = total.saturating_sub(viewport_h).max(1);
    let thumb_top = (top_index * h.saturating_sub(thumb_h)) / max_top;

    for row in 0..h {
        let y = area.y + row as u16;
        let is_thumb = row >= thumb_top && row < thumb_top + thumb_h;
        let sym = if is_thumb { "┃" } else { "│" };
        let style = if !styled {
            RStyle::default()
        } else if is_thumb {
            RStyle::default().fg(thumb_fg).bg(canvas_bg)
        } else {
            RStyle::default().fg(track_fg).bg(canvas_bg)
        };
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(sym);
            cell.set_style(style);
        }
    }
}

fn tone_color(tone: SystemTone, theme: Theme) -> RColor {
    let surfaces = theme.surfaces();
    match tone {
        SystemTone::Info => rcolor(surfaces.text_secondary, theme),
        SystemTone::Accent => rcolor(theme.palette.accent, theme),
        SystemTone::Success => rcolor(theme.palette.success, theme),
        SystemTone::Warning => rcolor(theme.palette.warning, theme),
        SystemTone::Danger => rcolor(theme.palette.danger, theme),
    }
}

fn style_fg_bg(fg: RColor, bg: RColor, bold: bool, styled: bool) -> RStyle {
    if !styled {
        return RStyle::default();
    }
    let mut s = RStyle::default().fg(fg).bg(bg);
    if bold {
        s = s.add_modifier(Modifier::BOLD);
    }
    s
}

fn empty_canvas_line(canvas_bg: RColor, styled: bool) -> Line<'static> {
    if styled {
        Line::from(Span::styled("", RStyle::default().bg(canvas_bg)))
    } else {
        Line::from("")
    }
}
