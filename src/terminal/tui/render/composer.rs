//! Pinned bottom studio composer dock: live working activity strip, subagent
//! panel, collapsible tool timeline, queued steering prompts, elevated `/` &
//! `@file` autocomplete popover, left-accented multiline editor, and quiet
//! Linear/OpenCode-style status & keymap bar.

use super::{SIDEBAR_MIN_COLS, fill_rect_bg, tint_surface};
use crate::terminal::tui::markdown_lines::{ansi_to_ratatui_line, fit_cells, fit_tail, rcolor};
use crate::terminal::tui::state::{ClickTarget, HitRegion, TuiState, format_duration};
use crate::terminal::ui::{
    safe,
    theme::Theme,
    viewport::{PopupRow, SegmentKind},
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Compute exact height required by the bottom dock so the transcript viewport
/// above it gets every remaining row cleanly.
pub fn measure_height(state: &TuiState, _width: u16, max_height: u16) -> u16 {
    let max_dock = usize::from(max_height.saturating_sub(3)).max(4);
    let f = &state.composer;

    let working_rows = usize::from(state.working.is_some());
    let dock_rows = f.subagent_dock_lines.len().min(8);
    let queued_rows = f.queued_prompts.len().min(3);
    // When Command Palette is open, it renders as a floating centered modal in `modals.rs`.
    let popup_rows = if f.palette_open {
        0
    } else {
        f.popup_rows.len().min(9)
    };
    let panel_rows = f.panel_lines.len().min(9);

    let editor_lines = f.editor_lines.len().clamp(1, 6);
    let base = editor_lines + 4;
    let total = working_rows + dock_rows + queued_rows + popup_rows + base + panel_rows;
    total.min(max_dock).max(4) as u16
}

/// Render the pinned bottom dock, returning `(cursor_pos, working_strip_rect)`.
pub fn render_dock(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    styled: bool,
    hit_regions: &mut Vec<HitRegion>,
) -> (Option<(u16, u16)>, Option<Rect>) {
    if area.width < 10 || area.height < 3 {
        return (None, None);
    }

    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let sidebar_bg = rcolor(surfaces.sidebar_bg, theme);
    let card_bg = rcolor(surfaces.card_bg, theme);
    let elevated_bg = rcolor(surfaces.elevated_bg, theme);
    let badge_bg = rcolor(surfaces.badge_bg, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let sec_accent = rcolor(surfaces.accent_secondary, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let secondary_fg = rcolor(surfaces.text_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let success_fg = rcolor(theme.palette.success, theme);
    let warning_fg = rcolor(theme.palette.warning, theme);
    let selected_fg = rcolor(theme.palette.selected_fg, theme);
    let selected_bg = rcolor(theme.palette.selected_bg, theme);
    let paste_fg = rcolor(theme.palette.paste_fg, theme);
    let paste_bg = rcolor(theme.palette.paste_bg, theme);

    let s = |fg: RColor, bg: RColor, bold: bool| -> RStyle {
        if !styled {
            return RStyle::default();
        }
        let mut st = RStyle::default().fg(fg).bg(bg);
        if bold {
            st = st.add_modifier(Modifier::BOLD);
        }
        st
    };

    let f = &state.composer;
    let total_h = usize::from(area.height);
    let working_rows = usize::from(state.working.is_some());
    let queued_rows = f.queued_prompts.len().min(3);
    let popup_rows = if f.palette_open {
        0
    } else {
        f.popup_rows
            .len()
            .min(9)
            .min(total_h.saturating_sub(5 + working_rows + queued_rows))
    };
    let dock_rows = f
        .subagent_dock_lines
        .len()
        .min(8)
        .min(total_h.saturating_sub(5 + working_rows + queued_rows + popup_rows));
    let panel_rows = f
        .panel_lines
        .len()
        .min(9)
        .min(total_h.saturating_sub(5 + working_rows + queued_rows + popup_rows + dock_rows));
    let editor_budget = total_h
        .saturating_sub(4 + working_rows + queued_rows + popup_rows + dock_rows + panel_rows)
        .clamp(1, 6);
    let visible_editor = f.editor_lines.len().max(1).min(editor_budget);
    let editor_offset = f.cursor_line.saturating_sub(visible_editor - 1);

    let mut y = area.y;
    let w = usize::from(area.width);
    let mut working_rect = None;

    // 1. Live Working Activity Strip (animated spinner + shimmer + compaction bar).
    if let Some(work) = &state.working
        && y < area.bottom()
    {
        let rect = Rect::new(area.x, y, area.width, 1);
        working_rect = Some(rect);
        if styled {
            fill_rect_bg(buf, rect, badge_bg);
        }
        let spin = SPINNER_FRAMES[(state.tick as usize) % SPINNER_FRAMES.len()];
        let elapsed = format_duration(work.started_at.elapsed().as_secs_f64());
        let right_hint = " Esc · ^C pause ";
        let mut left_spans = vec![
            Span::styled(format!("  {spin} "), s(accent_fg, badge_bg, true)),
            Span::styled(work.label.clone(), s(primary_fg, badge_bg, true)),
        ];
        if let Some(frac) = work.progress_fraction {
            let cells = 18usize;
            let filled = ((frac.clamp(0.0, 1.0) * cells as f32).round() as usize).min(cells);
            let pct = (frac.clamp(0.0, 1.0) * 100.0).round() as u8;
            left_spans.push(Span::styled("  ", s(muted_fg, badge_bg, false)));
            left_spans.push(Span::styled(
                "━".repeat(filled),
                s(accent_fg, badge_bg, true),
            ));
            left_spans.push(Span::styled(
                "─".repeat(cells - filled),
                s(hairline_fg, badge_bg, false),
            ));
            left_spans.push(Span::styled(
                format!(" {pct:>3}%"),
                s(accent_fg, badge_bg, false),
            ));
        }
        left_spans.push(Span::styled(
            format!("  {elapsed}"),
            s(muted_fg, badge_bg, false),
        ));
        if let Some(act) = work.activity_label() {
            left_spans.push(Span::styled(
                format!(" · {act}"),
                s(muted_fg, badge_bg, false),
            ));
        }
        if let Some(detail) = &work.detail {
            let used: usize = left_spans.iter().map(|sp| sp.content.width()).sum();
            let room = w.saturating_sub(used + right_hint.width() + 4);
            if room >= 12 {
                left_spans.push(Span::styled(
                    format!(" · {}", fit_cells(detail, room)),
                    s(muted_fg, badge_bg, false),
                ));
            }
        }
        Paragraph::new(Line::from(left_spans)).render(rect, buf);
        if w > right_hint.width() + 20 {
            let rx = area.right() - right_hint.width() as u16;
            Paragraph::new(Line::from(Span::styled(
                right_hint,
                s(muted_fg, badge_bg, false),
            )))
            .render(Rect::new(rx, y, right_hint.width() as u16, 1), buf);
        }
        y += 1;
    }

    // 2. Collapsible Tool Timeline / Panel Card (`^O`) cleanly docked on `sidebar_bg`.
    if panel_rows > 0 && y < area.bottom() {
        let panel_start_y = y;
        for raw in f.panel_lines.iter().take(panel_rows) {
            if y >= area.bottom() {
                break;
            }
            let rect = Rect::new(area.x, y, area.width, 1);
            if styled {
                fill_rect_bg(buf, rect, sidebar_bg);
            }
            let base = s(secondary_fg, sidebar_bg, false);
            let mut parsed = ansi_to_ratatui_line(raw, base, styled);
            parsed.spans.insert(0, Span::styled("  ", base));
            Paragraph::new(parsed).render(rect, buf);
            y += 1;
        }
        hit_regions.push(HitRegion {
            x: area.x,
            y: panel_start_y,
            width: area.width,
            height: 1,
            target: ClickTarget::ToggleTools,
        });
    }

    // 3. Queued steering prompts strip (`↳ Queued: ...`).
    let shown_queued = f.queued_prompts.len().min(queued_rows);
    for (idx, queued) in f.queued_prompts.iter().take(shown_queued).enumerate() {
        if y >= area.bottom() {
            break;
        }
        let rect = Rect::new(area.x, y, area.width, 1);
        if styled {
            fill_rect_bg(buf, rect, badge_bg);
        }
        let is_last = idx + 1 == f.queued_prompts.len();
        let right_tag = if is_last && !state.composer_active && state.live_turn_input.is_empty() {
            "↑ edit · next turn"
        } else {
            "next turn"
        };
        let preview = fit_cells(queued, w.saturating_sub(16 + right_tag.width()));
        let gap = w.saturating_sub(13 + preview.width() + right_tag.width() + 2);
        Paragraph::new(Line::from(vec![
            Span::styled("  ↳ Queued: ", s(accent_fg, badge_bg, true)),
            Span::styled(preview, s(primary_fg, badge_bg, false)),
            Span::styled(" ".repeat(gap), s(muted_fg, badge_bg, false)),
            Span::styled(format!("{right_tag}  "), s(muted_fg, badge_bg, false)),
        ]))
        .render(rect, buf);
        y += 1;
    }

    // 5. Elevated `/` slash menu or `@file` fuzzy picker popover right above the composer.
    let popup_colors = PopupColors {
        bg: elevated_bg,
        selected_fg,
        selected_bg,
        accent_fg,
        text_fg: secondary_fg,
        styled,
    };
    for row in f.popup_rows.iter().take(popup_rows) {
        if y >= area.bottom() {
            break;
        }
        render_popup_row(row, Rect::new(area.x, y, area.width, 1), buf, popup_colors);
        y += 1;
    }

    // 6. Top architectural hairline separating transcript from the elevated composer.
    let (accent_bar_color, accent_theme_color) = composer_accent(state, theme);
    if y < area.bottom() {
        let sep_rect = Rect::new(area.x, y, area.width, 1);
        let title_str = if state.meta.plan_mode {
            " ◈ PLAN MODE "
        } else if state.meta.paused {
            " ⏸ PAUSED "
        } else if state.working.is_some() {
            " ↳ TYPE AHEAD TO QUEUE "
        } else {
            ""
        };
        let detail = if f.detail_label.is_empty() {
            String::new()
        } else {
            format!(" {} ", safe(&f.detail_label))
        };
        let rule_fill = w.saturating_sub(2 + title_str.width() + detail.width());
        let mut sep_spans = vec![Span::styled("──", s(hairline_fg, canvas_bg, false))];
        if !title_str.is_empty() {
            let pill_bg = tint_surface(accent_theme_color, surfaces.canvas_bg, theme);
            sep_spans.push(Span::styled(title_str, s(accent_bar_color, pill_bg, true)));
        }
        sep_spans.push(Span::styled(
            "─".repeat(rule_fill),
            s(hairline_fg, canvas_bg, false),
        ));
        if !detail.is_empty() {
            sep_spans.push(Span::styled(detail, s(muted_fg, canvas_bg, false)));
        }
        Paragraph::new(Line::from(sep_spans)).render(sep_rect, buf);
        y += 1;
    }

    // 7. Pinned Elevated Multiline Composer Body (`card_bg` + electric left accent rail `▌`).
    let editor_top_y = y;
    // Show a window around the cursor when editing a long type-ahead draft.
    let turn_avail = w.saturating_sub(8);
    let turn_draft = (!state.composer_active && !state.live_turn_input.is_empty()).then(|| {
        let total_w = state.live_turn_input.width();
        if total_w <= turn_avail {
            (
                state.live_turn_input.clone(),
                state.live_turn_cursor.min(total_w),
            )
        } else {
            let tail = fit_tail(&state.live_turn_input, turn_avail);
            let hidden = total_w.saturating_sub(tail.width());
            let cursor_in_tail = state
                .live_turn_cursor
                .saturating_sub(hidden)
                .min(tail.width());
            (tail, cursor_in_tail)
        }
    });
    for row_idx in 0..visible_editor {
        if y >= area.bottom() {
            break;
        }
        let rect = Rect::new(area.x, y, area.width, 1);
        if styled {
            fill_rect_bg(buf, rect, card_bg);
        }
        let line_idx = editor_offset + row_idx;
        let prompt = if line_idx == f.cursor_line {
            "› "
        } else {
            "  "
        };
        let mut spans = vec![
            Span::styled(" ▌ ", s(accent_bar_color, card_bg, true)),
            Span::styled(prompt, s(accent_bar_color, card_bg, true)),
        ];

        if let Some((draft, _)) = &turn_draft {
            spans.push(Span::styled(draft.clone(), s(primary_fg, card_bg, false)));
        } else if !state.composer_active && state.working.is_some() {
            let placeholder = if f.queued_prompts.is_empty() {
                "Type to queue next prompt · Esc or ^C to pause…"
            } else {
                "Type to queue next prompt · ↑ edit queued · Esc or ^C to pause…"
            };
            spans.push(Span::styled(placeholder, s(muted_fg, card_bg, false)));
        } else if !state.composer_active {
            if row_idx == 0 {
                spans.push(Span::styled("Working…", s(muted_fg, card_bg, false)));
            }
        } else if f.is_empty && row_idx == 0 {
            spans.push(Span::styled("Ask Buildog…", s(muted_fg, card_bg, false)));
        } else if let Some(segments) = f.editor_lines.get(line_idx) {
            for seg in segments {
                let st = match seg.kind {
                    SegmentKind::Text => s(primary_fg, card_bg, false),
                    SegmentKind::Paste => s(paste_fg, paste_bg, false),
                    SegmentKind::File => s(accent_fg, badge_bg, true),
                    SegmentKind::Image => s(success_fg, badge_bg, true),
                };
                spans.push(Span::styled(safe(&seg.text), st));
            }
        }
        Paragraph::new(Line::from(spans)).render(rect, buf);
        y += 1;
    }

    // 8. Quiet Context Hint Row inside the composer surface (`card_bg`).
    if y + 1 + dock_rows as u16 <= area.bottom() {
        let hint_rect = Rect::new(area.x, y, area.width, 1);
        if styled {
            fill_rect_bg(buf, hint_rect, card_bg);
        }
        let hint_text = fit_cells(&f.hint, w.saturating_sub(6));
        Paragraph::new(Line::from(vec![
            Span::styled(" ▌   ", s(hairline_fg, card_bg, false)),
            Span::styled(hint_text, s(muted_fg, card_bg, false)),
        ]))
        .render(hint_rect, buf);
        y += 1;
    }

    // 9. Subagent Module View cleanly positioned BELOW the chat composer
    //    (minimized to a 1-row clickable bar by default; `^T` or click expands).
    if dock_rows > 0 && y < area.bottom().saturating_sub(1) {
        let dock_start_y = y;
        for raw in f.subagent_dock_lines.iter().take(dock_rows) {
            if y >= area.bottom().saturating_sub(1) {
                break;
            }
            let rect = Rect::new(area.x, y, area.width, 1);
            if styled {
                fill_rect_bg(buf, rect, sidebar_bg);
            }
            let base = s(secondary_fg, sidebar_bg, false);
            let parsed = ansi_to_ratatui_line(raw, base, styled);
            Paragraph::new(parsed).render(rect, buf);
            y += 1;
        }
        if y > dock_start_y {
            hit_regions.push(HitRegion {
                x: area.x,
                y: dock_start_y,
                width: area.width,
                height: 1,
                target: ClickTarget::ToggleAgents,
            });
        }
    }

    // 10. Quiet Studio Status & Keymap Strip (`sidebar_bg` — refined typographic hints).
    if y < area.bottom() {
        let bar_y = area.bottom().saturating_sub(1);
        let bar_rect = Rect::new(area.x, bar_y, area.width, 1);
        if styled {
            fill_rect_bg(buf, bar_rect, sidebar_bg);
        }

        let left_text = build_status_left(state);
        let left_clean = fit_cells(&left_text, w.saturating_sub(4));
        let dot_fg = if state.meta.paused {
            warning_fg
        } else if state.meta.plan_mode {
            sec_accent
        } else {
            success_fg
        };
        let rest = left_clean
            .strip_prefix("● ")
            .unwrap_or(&left_clean)
            .to_owned();
        let left_line = Line::from(vec![
            Span::styled("  ● ", s(dot_fg, sidebar_bg, true)),
            Span::styled(rest, s(secondary_fg, sidebar_bg, false)),
        ]);

        let mut right_spans: Vec<Span<'static>> = Vec::new();
        let shortcuts: &[(&str, &str, Option<ClickTarget>)] = if area.width >= SIDEBAR_MIN_COLS {
            &[
                ("^T", "Agents", Some(ClickTarget::ToggleAgents)),
                ("^O", "Tools", Some(ClickTarget::ToggleTools)),
                ("^K", "Palette", Some(ClickTarget::TogglePalette)),
                ("^B", "Sidebar", Some(ClickTarget::ToggleSidebar)),
                ("Shift+⏎", "Newline", None),
            ]
        } else {
            &[
                ("^T", "Agents", Some(ClickTarget::ToggleAgents)),
                ("^K", "Palette", Some(ClickTarget::TogglePalette)),
                ("Shift+⏎", "Newline", None),
            ]
        };

        let mut shortcut_positions: Vec<(usize, usize, ClickTarget)> = Vec::new();
        let mut cursor_x = 0usize;
        for (idx, (key, label, target)) in shortcuts.iter().enumerate() {
            if idx > 0 {
                right_spans.push(Span::styled("   ", s(hairline_fg, sidebar_bg, false)));
                cursor_x += 3;
            }
            let start = cursor_x;
            if styled {
                right_spans.push(Span::styled(
                    (*key).to_owned(),
                    s(secondary_fg, sidebar_bg, true),
                ));
                right_spans.push(Span::styled(
                    format!(" {label}"),
                    s(muted_fg, sidebar_bg, false),
                ));
                cursor_x += key.width() + 1 + label.width();
            } else {
                let plain = format!("{key} {label}");
                cursor_x += plain.width();
                right_spans.push(Span::raw(plain));
            }
            if let Some(t) = target {
                shortcut_positions.push((start, cursor_x - start, *t));
            }
        }
        right_spans.push(Span::styled("  ", s(muted_fg, sidebar_bg, false)));

        let right_line = Line::from(right_spans);
        let left_w = left_line.width() as u16;
        let right_w = right_line.width() as u16;

        Paragraph::new(left_line).render(bar_rect, buf);
        if left_w + right_w + 2 <= area.width {
            let rx = area.x + area.width - right_w;
            Paragraph::new(right_line).render(Rect::new(rx, bar_y, right_w, 1), buf);
            for (rel_x, rw, target) in shortcut_positions {
                hit_regions.push(HitRegion {
                    x: rx + rel_x as u16,
                    y: bar_y,
                    width: rw as u16,
                    height: 1,
                    target,
                });
            }
        }
    }

    let cursor_pos = if state.composer_active && !f.panel_focused && !f.palette_open {
        let cy = editor_top_y + f.cursor_line.saturating_sub(editor_offset) as u16;
        let cx = area.x + 5 + f.cursor_col as u16;
        Some((
            cx.min(area.right().saturating_sub(1)),
            cy.min(area.bottom().saturating_sub(1)),
        ))
    } else if let Some((_, col)) = &turn_draft {
        let cx = area.x + 5 + *col as u16;
        Some((
            cx.min(area.right().saturating_sub(1)),
            editor_top_y.min(area.bottom().saturating_sub(1)),
        ))
    } else {
        None
    };

    (cursor_pos, working_rect)
}

/// Ultra-compact fallback composer for tiny terminals (`width < 24 || height < 7`).
pub fn render_compact(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    styled: bool,
) -> Option<(u16, u16)> {
    let f = &state.composer;
    let surfaces = theme.surfaces();
    let accent = rcolor(theme.palette.accent, theme);
    let muted = rcolor(surfaces.text_muted, theme);
    let primary = rcolor(surfaces.text_primary, theme);
    let bg = rcolor(surfaces.canvas_bg, theme);

    let mut spans = vec![Span::styled(
        "› ",
        if styled {
            RStyle::default()
                .fg(accent)
                .bg(bg)
                .add_modifier(Modifier::BOLD)
        } else {
            RStyle::default()
        },
    )];
    if f.is_empty {
        spans.push(Span::styled(
            fit_cells("Ask Buildog…", usize::from(area.width).saturating_sub(2)),
            if styled {
                RStyle::default().fg(muted).bg(bg)
            } else {
                RStyle::default()
            },
        ));
    } else if let Some(segs) = f.editor_lines.get(f.cursor_line) {
        for seg in segs {
            spans.push(Span::styled(
                safe(&seg.text),
                if styled {
                    RStyle::default().fg(primary).bg(bg)
                } else {
                    RStyle::default()
                },
            ));
        }
    }
    Paragraph::new(Line::from(spans)).render(Rect::new(area.x, area.y, area.width, 1), buf);
    if area.height >= 2 {
        Paragraph::new(Line::from(Span::styled(
            fit_cells(&f.hint, usize::from(area.width)),
            if styled {
                RStyle::default().fg(muted).bg(bg)
            } else {
                RStyle::default()
            },
        )))
        .render(Rect::new(area.x, area.y + 1, area.width, 1), buf);
    }
    let cx = (area.x + 2 + f.cursor_col as u16).min(area.right().saturating_sub(1));
    Some((cx, area.y))
}

#[derive(Clone, Copy)]
struct PopupColors {
    bg: RColor,
    selected_fg: RColor,
    selected_bg: RColor,
    accent_fg: RColor,
    text_fg: RColor,
    styled: bool,
}

fn render_popup_row(row: &PopupRow, rect: Rect, buf: &mut Buffer, colors: PopupColors) {
    let PopupColors {
        bg,
        selected_fg,
        selected_bg,
        accent_fg,
        text_fg,
        styled,
    } = colors;
    let row_bg = if row.selected { selected_bg } else { bg };
    if styled {
        fill_rect_bg(buf, rect, row_bg);
    }
    let w = usize::from(rect.width);
    let anchor = row.anchor_hint.as_deref().map(safe).unwrap_or_default();
    let anchor_w = if anchor.is_empty() {
        0
    } else {
        anchor.width() + 3
    };
    let avail = w.saturating_sub(4 + anchor_w).max(8);
    let clean = fit_cells(&row.text, avail);

    let base_style = if !styled {
        RStyle::default()
    } else if row.selected {
        RStyle::default()
            .fg(selected_fg)
            .bg(selected_bg)
            .add_modifier(Modifier::BOLD)
    } else {
        RStyle::default().fg(text_fg).bg(bg)
    };
    let match_style = if !styled {
        RStyle::default()
    } else {
        RStyle::default()
            .fg(accent_fg)
            .bg(row_bg)
            .add_modifier(Modifier::BOLD)
    };

    let mut spans: Vec<Span<'static>> = vec![Span::styled(
        if row.selected { " ▌ " } else { "   " },
        if styled {
            RStyle::default()
                .fg(accent_fg)
                .bg(row_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            RStyle::default()
        },
    )];

    if row.match_indices.is_empty() {
        spans.push(Span::styled(clean.clone(), base_style));
    } else {
        for (ci, g) in clean.graphemes(true).enumerate() {
            let st = if row.match_indices.contains(&ci) {
                match_style
            } else {
                base_style
            };
            spans.push(Span::styled(g.to_owned(), st));
        }
    }

    if !anchor.is_empty() {
        let used = 3 + clean.width();
        let gap = w.saturating_sub(used + anchor.width() + 2);
        spans.push(Span::styled(" ".repeat(gap), base_style));
        spans.push(Span::styled(
            format!("{anchor}  "),
            if styled {
                RStyle::default()
                    .fg(accent_fg)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                RStyle::default()
            },
        ));
    }

    Paragraph::new(Line::from(spans)).render(rect, buf);
}

fn composer_accent(state: &TuiState, theme: Theme) -> (RColor, crate::terminal::ui::theme::Color) {
    let surfaces = theme.surfaces();
    let c = if state.meta.plan_mode {
        surfaces.accent_secondary
    } else if state.meta.paused {
        theme.palette.warning
    } else if state.working.is_some() {
        theme.palette.success
    } else {
        theme.palette.accent
    };
    (rcolor(c, theme), c)
}

fn build_status_left(state: &TuiState) -> String {
    let f = &state.composer;
    // Always derive live context percentage from `state.meta` when a limit is
    // known so micro-compaction and compaction update the bar immediately.
    let live_pct = state
        .meta
        .context_limit
        .filter(|&l| l > 0)
        .map(|l| state.meta.context_used.saturating_mul(100) / l);

    if !f.status_label.is_empty() {
        let pct = live_pct
            .or_else(|| f.context_percent.map(usize::from))
            .map(|p| format!(" · {p}% ctx"))
            .unwrap_or_default();
        format!("● {}{pct}", f.status_label)
    } else if !f.status.is_empty() {
        let mut status = f.status.clone();
        if let Some(pct) = live_pct
            && let Some(pos) = status.rfind(" · ")
            && status[pos + " · ".len()..].ends_with("% context")
        {
            status.truncate(pos);
            status.push_str(&format!(" · {pct}% context"));
        }
        format!("● {status}")
    } else if !state.meta.profile.is_empty() {
        let pct = live_pct.map(|p| format!(" · {p}% ctx")).unwrap_or_default();
        format!(
            "● {} · {}{pct}",
            state.meta.profile, state.meta.approval_label
        )
    } else {
        "● ready".to_owned()
    }
}
