//! Floating centered modal overlays layered over a dimmed backdrop scrim:
//! - Command Palette (`Ctrl+K`)
//! - Permission Approval Dialog (with syntax-highlighted diff & interactive multi-hunk bar)
//! - Structured `ask_user` Clarification Dialog

use super::{dim_backdrop, fill_rect_bg};
use crate::terminal::tui::markdown_lines::{ansi_to_ratatui_line, fit_cells, fit_tail, rcolor};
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
            dim_backdrop(buf, area, theme);
        }
        return match modal {
            ModalState::Approval(app) => render_approval_modal(app, area, buf, theme, styled),
            ModalState::AskUser(ask) => render_ask_user_modal(ask, area, buf, theme, styled),
        };
    }

    if state.composer.palette_open {
        if styled {
            dim_backdrop(buf, area, theme);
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
    let modal_bg = rcolor(surfaces.card_bg, theme);
    let input_bg = rcolor(surfaces.code_bg, theme);
    let border_fg = rcolor(surfaces.border_focus, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let sec_accent = rcolor(surfaces.accent_secondary, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let secondary_fg = rcolor(surfaces.text_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let badge_bg = rcolor(surfaces.badge_bg, theme);
    let selected_fg = rcolor(theme.palette.selected_fg, theme);
    let selected_bg = rcolor(theme.palette.selected_bg, theme);

    let f = &state.composer;
    let visible_rows = f.popup_rows.len().clamp(1, 10);
    let modal_w = area.width.saturating_sub(6).clamp(40, 84);
    let modal_h = (visible_rows as u16 + 7)
        .min(area.height.saturating_sub(2))
        .max(8);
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

    // Command rows with right-aligned semantic category tags.
    let list_h = usize::from(inner.height.saturating_sub(4));
    let iw = usize::from(inner.width);
    if f.popup_rows.is_empty() && list_h > 0 {
        Paragraph::new(Line::from(Span::styled(
            "   No matching commands",
            s(muted_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, inner.y + 2, inner.width, 1), buf);
    }
    for (idx, row) in f.popup_rows.iter().take(list_h).enumerate() {
        let ry = inner.y + 2 + idx as u16;
        let rrect = Rect::new(inner.x, ry, inner.width, 1);
        let rbg = if row.selected { selected_bg } else { modal_bg };
        if styled {
            fill_rect_bg(buf, rrect, rbg);
        }
        let cat = command_category(&row.text);
        let cat_w = if cat.is_empty() { 0 } else { cat.width() + 3 };
        let text = fit_cells(&row.text, iw.saturating_sub(4 + cat_w));
        let st = if row.selected {
            s(selected_fg, selected_bg, true)
        } else {
            s(secondary_fg, modal_bg, false)
        };
        let mut spans = vec![
            Span::styled(
                if row.selected { " ▌ " } else { "   " },
                s(accent_fg, rbg, true),
            ),
            Span::styled(text.clone(), st),
        ];
        if !cat.is_empty() {
            let used = 3 + text.width();
            let gap = iw.saturating_sub(used + cat_w);
            let tag_bg = if row.selected { selected_bg } else { badge_bg };
            let tag_fg = if row.selected { accent_fg } else { sec_accent };
            spans.push(Span::styled(" ".repeat(gap), s(muted_fg, rbg, false)));
            spans.push(Span::styled(format!(" {cat} "), s(tag_fg, tag_bg, false)));
            spans.push(Span::styled(" ", s(muted_fg, rbg, false)));
        }
        Paragraph::new(Line::from(spans)).render(rrect, buf);
    }

    // Bottom hairline + footer hint row.
    let foot_sep_y = inner.bottom().saturating_sub(2);
    if foot_sep_y > inner.y + 2 {
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(iw),
            s(hairline_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, foot_sep_y, inner.width, 1), buf);
    }
    let foot_y = inner.bottom().saturating_sub(1);
    let hint = fit_cells(&f.hint, iw.saturating_sub(2));
    Paragraph::new(Line::from(Span::styled(
        format!(" {hint}"),
        s(muted_fg, modal_bg, false),
    )))
    .render(Rect::new(inner.x, foot_y, inner.width, 1), buf);

    let cx = (inner.x + 3 + f.cursor_col as u16).min(inner.right().saturating_sub(1));
    Some((cx, inner.y))
}

fn command_category(row_text: &str) -> &'static str {
    let cmd = row_text
        .trim_start_matches([' ', '›', '▸'])
        .split_whitespace()
        .next()
        .unwrap_or("");
    match cmd {
        "/model" | "/profile" | "/connect" | "/effort" | "/routing" | "/escalate" => "Model",
        "/plan" | "/review" | "/approval" | "/settings" => "Workflow",
        "/theme" | "/help" | "/status" | "/cost" => "View",
        "/compact" | "/clear" | "/rewind" | "/undo" | "/fork" | "/resume" | "/rename" | "/exit"
        | "/quit" => "Session",
        "/tasks" | "/memory" | "/mcp" | "/hooks" | "/skills" => "Tools",
        _ => "",
    }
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

    let screen = (area.width, area.height);
    let iw = ApprovalModalState::inner_width(area.width);
    let subtitle = app.subtitle_rows(iw);
    let total = app.body_lines.len();
    let visible = app.visible_rows(screen);
    let scroll = app.scroll.min(app.max_scroll(screen));
    let modal_h = 4
        + subtitle.len()
        + visible
        + usize::from(visible < total)
        + app.choices.len()
        + usize::from(app.hunk_status.is_some())
        + usize::from(app.error_note.is_some());
    let modal_h = modal_h.min(usize::from(area.height)) as u16;
    let rect = centered_rect(area, iw as u16 + 2, modal_h);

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

    let input_y = inner.bottom().saturating_sub(1);
    let mut y = inner.y;
    // One row above the answer; on a screen too short for all of them, the
    // last ones are left out.
    let mut put = |line: Line<'_>, bg: RColor| {
        if y < input_y {
            let row = Rect::new(inner.x, y, inner.width, 1);
            if styled {
                fill_rect_bg(buf, row, bg);
            }
            Paragraph::new(line).render(row, buf);
            y += 1;
        }
    };
    let plain = |text: String, style: RStyle| Line::from(Span::styled(format!(" {text}"), style));

    for row in subtitle {
        put(plain(row, s(primary_fg, modal_bg, true)), modal_bg);
    }
    let body_base = s(secondary_fg, code_bg, false);
    for raw in app.body_lines.iter().skip(scroll).take(visible) {
        let mut parsed = ansi_to_ratatui_line(raw, body_base, styled);
        parsed.spans.insert(0, Span::styled(" ", body_base));
        put(parsed, code_bg);
    }
    if visible < total {
        let (text, fg) = more_rows(scroll, visible, total, warning_fg, muted_fg);
        put(plain(text, s(fg, code_bg, true)), code_bg);
    }
    if let Some(hunk) = &app.hunk_status {
        let text = fit_cells(hunk, iw.saturating_sub(2));
        put(plain(text, s(accent_fg, input_bg, true)), input_bg);
    }
    put(
        Line::from(Span::styled(
            "─".repeat(iw),
            s(hairline_fg, modal_bg, false),
        )),
        modal_bg,
    );
    for choices in &app.choices {
        let base = s(secondary_fg, modal_bg, false);
        let mut parsed = ansi_to_ratatui_line(choices, base, styled);
        parsed.spans.insert(0, Span::styled(" ", base));
        put(parsed, modal_bg);
    }
    if let Some(err) = &app.error_note {
        let text = fit_cells(err, iw.saturating_sub(2));
        put(plain(text, s(danger_fg, modal_bg, false)), modal_bg);
    }

    // Input prompt row (`Type a letter, then Enter [n]: <typed>`).
    let input_rect = Rect::new(inner.x, input_y, inner.width, 1);
    if styled {
        fill_rect_bg(buf, input_rect, input_bg);
    }
    let prompt_label = format!(" {} ", app.prompt);
    let typed_clean = safe(&app.typed);
    let typed_fit = fit_tail(&typed_clean, iw.saturating_sub(prompt_label.width() + 2));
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

    let iw = AskUserModalState::inner_width(area.width);
    let rows = ask.rows(iw);
    let (start, visible) = ask.window(&rows, area.height);
    let modal_h =
        4 + visible + usize::from(visible < rows.len()) + usize::from(ask.error_note.is_some());
    let modal_h = modal_h.min(usize::from(area.height)) as u16;
    let rect = centered_rect(area, iw as u16 + 2, modal_h);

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

    let input_y = inner.bottom().saturating_sub(1);
    let mut y = inner.y;
    let mut put = |line: Line<'_>, bg: RColor| {
        if y < input_y {
            let row = Rect::new(inner.x, y, inner.width, 1);
            if styled {
                fill_rect_bg(buf, row, bg);
            }
            Paragraph::new(line).render(row, buf);
            y += 1;
        }
    };

    for row in rows.iter().skip(start).take(visible) {
        let Some(option) = row.option else {
            let style = s(primary_fg, modal_bg, true);
            put(
                Line::from(Span::styled(format!(" {}", row.text), style)),
                modal_bg,
            );
            continue;
        };
        let own = option == ask.options.len();
        let selected = option == ask.selected_idx && ask.typed.is_empty() && !own;
        let bg = if selected { input_bg } else { modal_bg };
        let key = match (row.first, own) {
            (false, _) => "      ".to_owned(),
            (true, true) => " ○ o. ".to_owned(),
            (true, false) => {
                let marker = if selected { "◉" } else { "○" };
                format!(" {marker} {}. ", option + 1)
            }
        };
        let fg = match (selected, own) {
            (true, _) => primary_fg,
            (_, true) => muted_fg,
            _ => secondary_fg,
        };
        put(
            Line::from(vec![
                Span::styled(key, s(accent_fg, bg, true)),
                Span::styled(row.text.clone(), s(fg, bg, selected)),
            ]),
            bg,
        );
    }
    if visible < rows.len() {
        let (text, fg) = more_rows(start, visible, rows.len(), accent_fg, muted_fg);
        put(
            Line::from(Span::styled(format!(" {text}"), s(fg, modal_bg, true))),
            modal_bg,
        );
    }
    if let Some(err) = &ask.error_note {
        let text = format!(" {}", fit_cells(err, iw.saturating_sub(2)));
        put(
            Line::from(Span::styled(text, s(danger_fg, modal_bg, false))),
            modal_bg,
        );
    }
    put(
        Line::from(Span::styled(
            "─".repeat(iw),
            s(hairline_fg, modal_bg, false),
        )),
        modal_bg,
    );

    let input_rect = Rect::new(inner.x, input_y, inner.width, 1);
    if styled {
        fill_rect_bg(buf, input_rect, input_bg);
    }
    let prompt_text = ask.custom_prompt.as_deref().unwrap_or(&ask.hint);
    let prompt_label = format!(" {} ", fit_cells(prompt_text, iw / 2));
    let typed_fit = fit_tail(
        &safe(&ask.typed),
        iw.saturating_sub(prompt_label.width() + 2),
    );
    Paragraph::new(Line::from(vec![
        Span::styled(prompt_label.clone(), s(accent_fg, input_bg, true)),
        Span::styled(typed_fit.clone(), s(primary_fg, input_bg, false)),
    ]))
    .render(input_rect, buf);

    let cx = (inner.x + (prompt_label.width() + typed_fit.width()) as u16)
        .min(inner.right().saturating_sub(1));
    Some((cx, input_y))
}

/// What to say below a part of a longer list, and in which colour: that there
/// is more to read, or only what has been read.
fn more_rows(
    start: usize,
    visible: usize,
    total: usize,
    unread: RColor,
    read: RColor,
) -> (String, RColor) {
    let below = total - start - visible;
    match below {
        0 => (format!("↑ {start} more above · PgUp"), read),
        _ => (format!("↓ {below} more below · PgDn"), unread),
    }
}

pub(crate) fn paint_modal_shadow(buf: &mut Buffer, modal: Rect, bounds: Rect, theme: Theme) {
    let shadow_bg = match (theme.polarity, theme.depth) {
        (
            crate::terminal::ui::theme::Polarity::Dark,
            crate::terminal::ui::theme::ColorDepth::TrueColor,
        ) => RColor::Rgb(3, 5, 8),
        (
            crate::terminal::ui::theme::Polarity::Dark,
            crate::terminal::ui::theme::ColorDepth::Color256,
        ) => RColor::Indexed(232),
        (
            crate::terminal::ui::theme::Polarity::Light,
            crate::terminal::ui::theme::ColorDepth::TrueColor,
        ) => RColor::Rgb(186, 198, 214),
        (
            crate::terminal::ui::theme::Polarity::Light,
            crate::terminal::ui::theme::ColorDepth::Color256,
        ) => RColor::Indexed(250),
    };
    let right_x = modal.right();
    if right_x < bounds.right() {
        let shadow_w = 2u16.min(bounds.right().saturating_sub(right_x));
        let shadow_r = Rect::new(
            right_x,
            modal.y.saturating_add(1),
            shadow_w,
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

pub(crate) fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}
