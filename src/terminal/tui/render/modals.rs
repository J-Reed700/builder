//! Floating centered modal overlays layered over a dimmed backdrop scrim:
//! - Command Palette (`Ctrl+K`)
//! - Permission Approval Dialog (with syntax-highlighted diff & interactive multi-hunk bar)
//! - Structured `ask_user` Clarification Dialog

use super::{dim_backdrop, fill_rect_bg};
use crate::terminal::input::layout::wrap;
use crate::terminal::tui::markdown_lines::{ansi_to_ratatui_line, fit_cells, rcolor};
use crate::terminal::tui::state::{ApprovalModalState, AskUserModalState, ModalState, TuiState};
use crate::terminal::ui::{safe, theme::Theme};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

/// Render whichever floating modal is active (`CommandPalette`, `Approval`, or
/// `AskUser`) over the dimmed canvas. Returns cursor position if the modal owns input.
pub fn render_active_modal(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    styled: bool,
) -> Option<(u16, u16)> {
    if let Some(modal) = &state.modal {
        if styled {
            dim_backdrop(buf, area);
        }
        return match modal {
            ModalState::Approval(app) => render_approval_modal(app, area, buf, theme, styled),
            ModalState::AskUser(ask) => render_ask_user_modal(ask, area, buf, theme, styled),
        };
    }

    if state.composer.palette_open {
        if styled {
            dim_backdrop(buf, area);
        }
        return render_command_palette(state, area, buf, theme, styled);
    }

    None
}

fn render_command_palette(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    styled: bool,
) -> Option<(u16, u16)> {
    let surfaces = theme.surfaces();
    let modal_bg = rcolor(surfaces.elevated_bg, theme);
    let input_bg = rcolor(surfaces.card_bg, theme);
    let border_fg = rcolor(surfaces.border_focus, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let secondary_fg = rcolor(surfaces.text_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let selected_fg = rcolor(theme.palette.selected_fg, theme);
    let selected_bg = rcolor(theme.palette.selected_bg, theme);

    let f = &state.composer;
    let visible_rows = f.popup_rows.len().clamp(1, 10);
    let modal_w = area.width.saturating_sub(6).clamp(36, 82);
    let modal_h = (visible_rows as u16 + 6)
        .min(area.height.saturating_sub(2))
        .max(7);
    let rect = centered_rect(area, modal_w, modal_h);

    if styled {
        paint_modal_shadow(buf, rect, area, theme);
        fill_rect_bg(buf, rect, modal_bg);
    }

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

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(s(border_fg, modal_bg, false))
        .title_top(Line::from(vec![
            Span::styled(" ◆ ", s(accent_fg, modal_bg, true)),
            Span::styled("Command Palette ", s(primary_fg, modal_bg, true)),
        ]))
        .title_top(
            Line::from(Span::styled(" ESC close ", s(muted_fg, modal_bg, false))).right_aligned(),
        );
    let inner = block.inner(rect);
    block.render(rect, buf);

    if inner.height < 3 {
        return None;
    }

    // Search input row at top of palette.
    let input_rect = Rect::new(inner.x, inner.y, inner.width, 1);
    if styled {
        fill_rect_bg(buf, input_rect, input_bg);
    }
    let query_text: String = f
        .editor_lines
        .first()
        .map(|segs| segs.iter().map(|s| s.text.as_str()).collect())
        .unwrap_or_default();
    let prompt_line = if query_text.is_empty() {
        Line::from(vec![
            Span::styled(" › ", s(accent_fg, input_bg, true)),
            Span::styled("Type a command to filter…", s(muted_fg, input_bg, false)),
        ])
    } else {
        Line::from(vec![
            Span::styled(" › ", s(accent_fg, input_bg, true)),
            Span::styled(
                fit_cells(&query_text, usize::from(inner.width).saturating_sub(4)),
                s(primary_fg, input_bg, false),
            ),
        ])
    };
    Paragraph::new(prompt_line).render(input_rect, buf);

    // Hairline separator.
    let sep_y = inner.y + 1;
    Paragraph::new(Line::from(Span::styled(
        "─".repeat(usize::from(inner.width)),
        s(hairline_fg, modal_bg, false),
    )))
    .render(Rect::new(inner.x, sep_y, inner.width, 1), buf);

    // Command rows.
    let list_h = usize::from(inner.height.saturating_sub(3));
    for (idx, row) in f.popup_rows.iter().take(list_h).enumerate() {
        let ry = inner.y + 2 + idx as u16;
        let rrect = Rect::new(inner.x, ry, inner.width, 1);
        let rbg = if row.selected { selected_bg } else { modal_bg };
        if styled {
            fill_rect_bg(buf, rrect, rbg);
        }
        let text = fit_cells(&row.text, usize::from(inner.width).saturating_sub(4));
        let st = if row.selected {
            s(selected_fg, selected_bg, true)
        } else {
            s(secondary_fg, modal_bg, false)
        };
        Paragraph::new(Line::from(vec![
            Span::styled(
                if row.selected { " ▌ " } else { "   " },
                s(accent_fg, rbg, true),
            ),
            Span::styled(text, st),
        ]))
        .render(rrect, buf);
    }

    // Footer hint row.
    let foot_y = inner.bottom().saturating_sub(1);
    let hint = fit_cells(&f.hint, usize::from(inner.width).saturating_sub(2));
    Paragraph::new(Line::from(Span::styled(
        format!(" {hint}"),
        s(muted_fg, modal_bg, false),
    )))
    .render(Rect::new(inner.x, foot_y, inner.width, 1), buf);

    let cx = (inner.x + 3 + f.cursor_col as u16).min(inner.right().saturating_sub(1));
    Some((cx, inner.y))
}

fn render_approval_modal(
    app: &ApprovalModalState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    styled: bool,
) -> Option<(u16, u16)> {
    let surfaces = theme.surfaces();
    let modal_bg = rcolor(surfaces.card_bg, theme);
    let code_bg = rcolor(surfaces.code_bg, theme);
    let input_bg = rcolor(surfaces.elevated_bg, theme);
    let warning_fg = rcolor(theme.palette.warning, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let secondary_fg = rcolor(surfaces.text_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let danger_fg = rcolor(theme.palette.danger, theme);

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

    let modal_w = area.width.saturating_sub(4).clamp(42, 108);
    let extra_rows = 5
        + usize::from(app.subtitle.is_some())
        + usize::from(app.hunk_status.is_some())
        + usize::from(app.error_note.is_some());
    let max_body = usize::from(area.height)
        .saturating_sub(extra_rows + 2)
        .max(3);
    let body_count = app.body_lines.len().min(max_body);
    let modal_h = (body_count + extra_rows)
        .min(usize::from(area.height).saturating_sub(1))
        .max(7) as u16;
    let rect = centered_rect(area, modal_w, modal_h);

    if styled {
        paint_modal_shadow(buf, rect, area, theme);
        fill_rect_bg(buf, rect, modal_bg);
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(s(warning_fg, modal_bg, false))
        .title_top(Line::from(vec![
            Span::styled(" ◇ ", s(warning_fg, modal_bg, true)),
            Span::styled(format!("{} ", app.title), s(warning_fg, modal_bg, true)),
        ]))
        .title_top(
            Line::from(Span::styled(
                " ESC deny · ^C pause ",
                s(muted_fg, modal_bg, false),
            ))
            .right_aligned(),
        );
    let inner = block.inner(rect);
    block.render(rect, buf);

    let mut y = inner.y;
    let iw = usize::from(inner.width);

    if let Some(sub) = &app.subtitle
        && y < inner.bottom()
    {
        Paragraph::new(Line::from(Span::styled(
            format!(" {}", fit_cells(sub, iw.saturating_sub(2))),
            s(primary_fg, modal_bg, true),
        )))
        .render(Rect::new(inner.x, y, inner.width, 1), buf);
        y += 1;
    }

    // Action preview / syntax-highlighted diff body.
    let body_base = s(secondary_fg, code_bg, false);
    for raw in app.body_lines.iter().take(body_count) {
        if y + 3 >= inner.bottom() {
            break;
        }
        let rrect = Rect::new(inner.x, y, inner.width, 1);
        if styled {
            fill_rect_bg(buf, rrect, code_bg);
        }
        let mut parsed = ansi_to_ratatui_line(raw, body_base, styled);
        parsed.spans.insert(0, Span::styled(" ", body_base));
        Paragraph::new(parsed).render(rrect, buf);
        y += 1;
    }

    // Interactive hunk selector bar when multiple hunks exist.
    if let Some(hunk) = &app.hunk_status
        && y + 2 < inner.bottom()
    {
        let hrect = Rect::new(inner.x, y, inner.width, 1);
        if styled {
            fill_rect_bg(buf, hrect, input_bg);
        }
        Paragraph::new(Line::from(Span::styled(
            format!(" {}", fit_cells(hunk, iw.saturating_sub(2))),
            s(accent_fg, input_bg, true),
        )))
        .render(hrect, buf);
        y += 1;
    }

    // Hairline divider before choices & input.
    if y + 2 < inner.bottom() {
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(iw),
            s(hairline_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, y, inner.width, 1), buf);
        y += 1;
    }

    // Choices hint line (`[y] Allow · [a] Always · [n] Deny · [r] Deny and say why`).
    if y + 1 < inner.bottom() {
        let base = s(secondary_fg, modal_bg, false);
        let mut parsed = ansi_to_ratatui_line(&app.choices_hint, base, styled);
        parsed.spans.insert(0, Span::styled(" ", base));
        Paragraph::new(parsed).render(Rect::new(inner.x, y, inner.width, 1), buf);
        y += 1;
    }

    // Error feedback if user typed an invalid choice.
    if let Some(err) = &app.error_note
        && y + 1 < inner.bottom()
    {
        Paragraph::new(Line::from(Span::styled(
            format!(" {}", fit_cells(err, iw.saturating_sub(2))),
            s(danger_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, y, inner.width, 1), buf);
    }

    // Input prompt row (`Type a letter, then Enter [n]: <typed>`).
    let input_y = inner.bottom().saturating_sub(1);
    let input_rect = Rect::new(inner.x, input_y, inner.width, 1);
    if styled {
        fill_rect_bg(buf, input_rect, input_bg);
    }
    let prompt_label = format!(" {} ", app.prompt);
    let typed_clean = safe(&app.typed);
    let typed_fit = fit_cells(&typed_clean, iw.saturating_sub(prompt_label.width() + 2));
    Paragraph::new(Line::from(vec![
        Span::styled(prompt_label.clone(), s(accent_fg, input_bg, true)),
        Span::styled(typed_fit.clone(), s(primary_fg, input_bg, false)),
    ]))
    .render(input_rect, buf);

    let cx = (inner.x + (prompt_label.width() + typed_fit.width()) as u16)
        .min(inner.right().saturating_sub(1));
    Some((cx, input_y))
}

fn render_ask_user_modal(
    ask: &AskUserModalState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    styled: bool,
) -> Option<(u16, u16)> {
    let surfaces = theme.surfaces();
    let modal_bg = rcolor(surfaces.card_bg, theme);
    let input_bg = rcolor(surfaces.elevated_bg, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let secondary_fg = rcolor(surfaces.text_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let danger_fg = rcolor(theme.palette.danger, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);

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

    let modal_w = area.width.saturating_sub(6).clamp(40, 86);
    let q_lines = wrap(&safe(&ask.question), usize::from(modal_w).saturating_sub(6));
    let opt_count = ask.options.len() + usize::from(ask.allow_other);
    let modal_h = (q_lines.len() + opt_count + 6 + usize::from(ask.error_note.is_some()))
        .min(usize::from(area.height).saturating_sub(2))
        .max(9) as u16;
    let rect = centered_rect(area, modal_w, modal_h);

    if styled {
        paint_modal_shadow(buf, rect, area, theme);
        fill_rect_bg(buf, rect, modal_bg);
    }

    let title_text = match &ask.progress {
        Some(p) => format!("Clarification {p} "),
        None => "Clarification requested ".to_owned(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(s(accent_fg, modal_bg, false))
        .title_top(Line::from(vec![
            Span::styled(" ? ", s(accent_fg, modal_bg, true)),
            Span::styled(title_text, s(primary_fg, modal_bg, true)),
        ]))
        .title_top(
            Line::from(Span::styled(
                " ESC cancel · ^C pause ",
                s(muted_fg, modal_bg, false),
            ))
            .right_aligned(),
        );
    let inner = block.inner(rect);
    block.render(rect, buf);

    let mut y = inner.y;
    let iw = usize::from(inner.width);

    for ql in q_lines {
        if y + 3 >= inner.bottom() {
            break;
        }
        Paragraph::new(Line::from(Span::styled(
            format!(" {ql}"),
            s(primary_fg, modal_bg, true),
        )))
        .render(Rect::new(inner.x, y, inner.width, 1), buf);
        y += 1;
    }
    y += 1;

    for (idx, opt) in ask.options.iter().enumerate() {
        if y + 3 >= inner.bottom() {
            break;
        }
        let selected = idx == ask.selected_idx && ask.typed.is_empty();
        let rbg = if selected { input_bg } else { modal_bg };
        let rrect = Rect::new(inner.x, y, inner.width, 1);
        if styled {
            fill_rect_bg(buf, rrect, rbg);
        }
        let marker = if selected { " ◉ " } else { " ○ " };
        let text = fit_cells(opt, iw.saturating_sub(8));
        Paragraph::new(Line::from(vec![
            Span::styled(marker, s(accent_fg, rbg, true)),
            Span::styled(format!("{}. ", idx + 1), s(accent_fg, rbg, true)),
            Span::styled(
                text,
                s(
                    if selected { primary_fg } else { secondary_fg },
                    rbg,
                    selected,
                ),
            ),
        ]))
        .render(rrect, buf);
        y += 1;
    }
    if ask.allow_other && y + 3 < inner.bottom() {
        Paragraph::new(Line::from(vec![
            Span::styled(" ○ ", s(muted_fg, modal_bg, false)),
            Span::styled("o. ", s(accent_fg, modal_bg, true)),
            Span::styled("Other (enter custom answer)", s(muted_fg, modal_bg, false)),
        ]))
        .render(Rect::new(inner.x, y, inner.width, 1), buf);
        y += 1;
    }

    if let Some(err) = &ask.error_note
        && y + 2 < inner.bottom()
    {
        Paragraph::new(Line::from(Span::styled(
            format!(" {}", fit_cells(err, iw.saturating_sub(2))),
            s(danger_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, y, inner.width, 1), buf);
    }

    let sep_y = inner.bottom().saturating_sub(2);
    if sep_y > y {
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(iw),
            s(hairline_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, sep_y, inner.width, 1), buf);
    }

    let input_y = inner.bottom().saturating_sub(1);
    let input_rect = Rect::new(inner.x, input_y, inner.width, 1);
    if styled {
        fill_rect_bg(buf, input_rect, input_bg);
    }
    let prompt_text = ask.custom_prompt.as_deref().unwrap_or(&ask.hint);
    let prompt_label = format!(" {} ", fit_cells(prompt_text, iw / 2));
    let typed_fit = fit_cells(&ask.typed, iw.saturating_sub(prompt_label.width() + 2));
    Paragraph::new(Line::from(vec![
        Span::styled(prompt_label.clone(), s(accent_fg, input_bg, true)),
        Span::styled(typed_fit.clone(), s(primary_fg, input_bg, false)),
    ]))
    .render(input_rect, buf);

    let cx = (inner.x + (prompt_label.width() + typed_fit.width()) as u16)
        .min(inner.right().saturating_sub(1));
    Some((cx, input_y))
}

fn paint_modal_shadow(buf: &mut Buffer, modal: Rect, bounds: Rect, theme: Theme) {
    let shadow_bg = match (theme.polarity, theme.depth) {
        (
            crate::terminal::ui::theme::Polarity::Dark,
            crate::terminal::ui::theme::ColorDepth::TrueColor,
        ) => RColor::Rgb(5, 7, 11),
        (
            crate::terminal::ui::theme::Polarity::Dark,
            crate::terminal::ui::theme::ColorDepth::Color256,
        ) => RColor::Indexed(232),
        (
            crate::terminal::ui::theme::Polarity::Light,
            crate::terminal::ui::theme::ColorDepth::TrueColor,
        ) => RColor::Rgb(203, 213, 225),
        (
            crate::terminal::ui::theme::Polarity::Light,
            crate::terminal::ui::theme::ColorDepth::Color256,
        ) => RColor::Indexed(250),
    };
    let right_x = modal.right();
    if right_x < bounds.right() {
        let shadow_r = Rect::new(
            right_x,
            modal.y.saturating_add(1),
            1,
            modal
                .height
                .min(bounds.bottom().saturating_sub(modal.y.saturating_add(1))),
        );
        fill_rect_bg(buf, shadow_r, shadow_bg);
    }
    let bot_y = modal.bottom();
    if bot_y < bounds.bottom() {
        let shadow_b = Rect::new(
            modal.x.saturating_add(2),
            bot_y,
            modal
                .width
                .min(bounds.right().saturating_sub(modal.x.saturating_add(2))),
            1,
        );
        fill_rect_bg(buf, shadow_b, shadow_bg);
    }
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}
