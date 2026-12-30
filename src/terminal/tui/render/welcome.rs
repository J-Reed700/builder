//! Flagship centered Welcome Hero canvas shown when a session has no messages yet.
//! Inspired by OpenCode & Charm Crush: crisp typographic identity, diagonal
//! gradient flourish, elevated workspace summary card, and tactile keycap hints.

use super::fill_rect_bg;
use crate::terminal::tui::markdown_lines::{fit_cells, fit_path_tail, rcolor};
use crate::terminal::tui::state::TuiState;
use crate::terminal::ui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

pub fn render_welcome(state: &TuiState, area: Rect, buf: &mut Buffer, theme: Theme, styled: bool) {
    if area.width < 26 || area.height < 6 {
        return;
    }

    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let card_bg = rcolor(surfaces.card_bg, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let focus_fg = rcolor(surfaces.border_focus, theme);
    let sec_accent = rcolor(surfaces.accent_secondary, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let secondary_fg = rcolor(surfaces.text_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let success_fg = rcolor(theme.palette.success, theme);
    let warning_fg = rcolor(theme.palette.warning, theme);
    let keycap_bg = rcolor(surfaces.keycap_bg, theme);
    let keycap_fg = rcolor(surfaces.keycap_fg, theme);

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

    let card_w = area.width.saturating_sub(6).clamp(32, 74);
    let card_x = area.x + (area.width.saturating_sub(card_w)) / 2;

    // Total vertical height: 3 hero header rows + 7 card rows + 2 shortcut rows = 12 rows.
    let compact = area.height < 15;
    let block_h: u16 = if compact { 8 } else { 13 };
    let start_y = area.y + area.height.saturating_sub(block_h) / 2;

    let mut y = start_y;

    // 1. Typographic Hero Header + 3-tone diagonal flourish.
    if !compact && y + 2 < area.bottom() {
        let flourish_len = usize::from(card_w).saturating_sub(24).clamp(6, 28);
        let third = (flourish_len / 3).max(1);
        let mut hero_spans = vec![
            Span::styled("◆  ", s(accent_fg, canvas_bg, true)),
            Span::styled("B U I L D E R", s(primary_fg, canvas_bg, true)),
            Span::styled(
                format!("  v{}  ", env!("CARGO_PKG_VERSION")),
                s(muted_fg, canvas_bg, false),
            ),
            Span::styled("╱".repeat(third), s(accent_fg, canvas_bg, true)),
            Span::styled("╱".repeat(third), s(focus_fg, canvas_bg, true)),
            Span::styled(
                "╱".repeat(flourish_len.saturating_sub(third * 2)),
                s(sec_accent, canvas_bg, true),
            ),
        ];
        if area.width >= 60 {
            hero_spans.push(Span::styled(" ", s(muted_fg, canvas_bg, false)));
        }
        Paragraph::new(Line::from(hero_spans)).render(Rect::new(card_x, y, card_w, 1), buf);
        y += 1;

        let tagline = Line::from(vec![
            Span::styled("   ", s(muted_fg, canvas_bg, false)),
            Span::styled(
                "Autonomous local & cloud engineering workspace",
                s(muted_fg, canvas_bg, false),
            ),
        ]);
        Paragraph::new(tagline).render(Rect::new(card_x, y, card_w, 1), buf);
        y += 2;
    }

    // 2. Elevated Workspace Summary Card.
    let card_h: u16 = if compact { 6 } else { 7 };
    if y + card_h <= area.bottom() {
        let card_rect = Rect::new(card_x, y, card_w, card_h);
        if styled {
            fill_rect_bg(buf, card_rect, card_bg);
        }
        let border_style = if styled {
            RStyle::default().fg(hairline_fg).bg(card_bg)
        } else {
            RStyle::default()
        };
        let title_left = Line::from(vec![
            Span::styled(" ◆ ", s(accent_fg, card_bg, true)),
            Span::styled("Workspace ", s(primary_fg, card_bg, true)),
        ]);
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title_top(title_left);
        if let Some(branch) = state.meta.branch.as_deref() {
            let br = fit_cells(branch, usize::from(card_w) / 3);
            block = block.title_top(
                Line::from(Span::styled(
                    format!(" ⎇ {br} "),
                    s(accent_fg, card_bg, true),
                ))
                .right_aligned(),
            );
        }
        let inner = block.inner(card_rect);
        block.render(card_rect, buf);

        let val_w = usize::from(inner.width).saturating_sub(14).max(8);
        let ws = fit_path_tail(&state.meta.workspace_short, val_w);
        let model_info = if state.meta.profile.is_empty() {
            fit_cells(&state.meta.model, val_w)
        } else {
            fit_cells(
                &format!("{}  ·  {}", state.meta.model, state.meta.profile),
                val_w,
            )
        };
        let mode_color = if state.meta.plan_mode {
            sec_accent
        } else {
            match state.meta.approval {
                Some(builder_app::agent::ApprovalMode::Trust) => success_fg,
                Some(builder_app::agent::ApprovalMode::Ask) => warning_fg,
                _ => secondary_fg,
            }
        };
        let mode_text = if state.meta.plan_mode {
            format!("PLAN ON · {}", state.meta.approval_label)
        } else {
            state.meta.approval_label.clone()
        };
        let sid = crate::terminal::ui::short_id(&state.meta.session_id);
        let ctx_summary = match state.meta.context_limit {
            Some(limit) if limit > 0 => {
                let pct = state.meta.context_used.saturating_mul(100) / limit.max(1);
                format!(
                    "#{sid}  ·  {pct}% of {} ctx  ·  {} theme",
                    crate::terminal::ui::compact_count(limit as u64),
                    theme.preset.label()
                )
            }
            _ => format!("#{sid}  ·  {} theme", theme.preset.label()),
        };

        let mut rows = vec![
            kv_row("Project", &ws, primary_fg, true, muted_fg, card_bg, styled),
            kv_row(
                "Model",
                &model_info,
                accent_fg,
                false,
                muted_fg,
                card_bg,
                styled,
            ),
            kv_row(
                "Mode",
                &fit_cells(&format!("● {mode_text}"), val_w),
                mode_color,
                false,
                muted_fg,
                card_bg,
                styled,
            ),
            kv_row(
                "Session",
                &fit_cells(&ctx_summary, val_w),
                secondary_fg,
                false,
                muted_fg,
                card_bg,
                styled,
            ),
        ];
        if !compact && inner.height >= 5 {
            rows.push(Line::from(Span::styled(
                " Type a task below, drop @files, or press ^K for commands.",
                s(muted_fg, card_bg, false),
            )));
        }
        Paragraph::new(rows).render(inner, buf);
        y += card_h + 1;
    }

    // 3. Tactile Keycap Quick-Action Strip below the card.
    if y < area.bottom() {
        let caps: &[(&str, &str)] = &[
            ("/", "commands"),
            ("@", "files"),
            ("^K", "palette"),
            ("^B", "sidebar"),
            ("/theme", "themes"),
        ];
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;
        let max_w = usize::from(card_w);
        for (idx, (key, desc)) in caps.iter().enumerate() {
            let chunk_w = key.width() + 2 + 1 + desc.width() + if idx > 0 { 2 } else { 0 };
            if used + chunk_w > max_w {
                break;
            }
            if idx > 0 {
                spans.push(Span::styled("  ", s(muted_fg, canvas_bg, false)));
            }
            spans.push(Span::styled(
                format!(" {key} "),
                s(keycap_fg, keycap_bg, true),
            ));
            spans.push(Span::styled(
                format!(" {desc}"),
                s(muted_fg, canvas_bg, false),
            ));
            used += chunk_w;
        }
        Paragraph::new(Line::from(spans)).render(Rect::new(card_x, y, card_w, 1), buf);
    }
}

fn kv_row(
    label: &str,
    value: &str,
    value_fg: RColor,
    value_bold: bool,
    muted_fg: RColor,
    bg: RColor,
    styled: bool,
) -> Line<'static> {
    let label_style = if styled {
        RStyle::default().fg(muted_fg).bg(bg)
    } else {
        RStyle::default()
    };
    let mut val_style = if styled {
        RStyle::default().fg(value_fg).bg(bg)
    } else {
        RStyle::default()
    };
    if styled && value_bold {
        val_style = val_style.add_modifier(Modifier::BOLD);
    }
    Line::from(vec![
        Span::styled(format!(" {:<10} ", label), label_style),
        Span::styled(value.to_owned(), val_style),
    ])
}
