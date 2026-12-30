//! Shared Ratatui Studio chrome for all full-screen interactive menus
//! (`/model`, `/routing`, `/settings`, `/memory`, `/tasks`, `/resume`,
//! `/review --panel`, and model tuning).
//!
//! When the full-screen workspace is active, menus float as centered rounded
//! Studio dialogs over a true RGB translucent backdrop scrim and vanish
//! immediately on close (`Screen::drop`), never leaving a frozen menu behind.
//! When opened standalone (e.g. `buildog resume` or `buildog --pick-model`),
//! the exact same Ratatui Studio dialog renders over the themed canvas + top bar.

use super::layout::{clip, ellipsize, wrap};
use crate::terminal::tui::events;
use crate::terminal::tui::markdown_lines::{fit_cells, rcolor};
use crate::terminal::tui::render::{
    fill_rect_bg,
    modals::{centered_rect, paint_modal_shadow},
    tint_surface,
};
use crate::terminal::ui::{fx::buffer_to_ansi_lines, safe, theme};
use crossterm::{
    cursor,
    event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use std::{
    io::{self, BufRead, Write},
    sync::atomic::{AtomicUsize, Ordering},
};
use unicode_width::UnicodeWidthStr;

/// Raw mode and the alternate screen are restored on every exit path, including
/// an error unwinding out of the menu loop.
///
/// A menu opened from inside the active TUI or another menu shares the outer
/// screen: only the outermost guard enters and leaves alternate screen, and
/// dropping back to the TUI immediately repaints the live workspace.
pub struct Screen;

/// Live [`Screen`] guards.
static DEPTH: AtomicUsize = AtomicUsize::new(0);

impl Screen {
    pub fn enter() -> io::Result<Self> {
        if DEPTH.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(Self);
        }
        if let Err(error) = terminal::enable_raw_mode() {
            DEPTH.fetch_sub(1, Ordering::SeqCst);
            return Err(error);
        }
        // Construct the guard before fallible setup, so errors restore raw mode.
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen, cursor::Hide)?;
        Ok(guard)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let prev = DEPTH.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            let _ = execute!(
                io::stdout(),
                terminal::EndSynchronizedUpdate,
                cursor::Show,
                LeaveAlternateScreen
            );
            let _ = terminal::disable_raw_mode();
        } else if prev == 2 && crate::terminal::tui::is_active() {
            // Returning from a floating overlay menu to the live TUI workspace:
            // immediately repaint so the dialog disappears on frame 0.
            crate::terminal::tui::restore_after_overlay();
        }
    }
}

pub enum Row {
    Heading(String),
    Item { label: String, value: Value },
}

/// How a row's value is painted. Menus stay legible without color, so the text
/// itself distinguishes states rather than color alone.
pub enum Value {
    On,
    Off,
    Number(String),
    Text(String),
    Action,
}

impl Value {
    fn text(&self) -> &str {
        match self {
            Self::On => "On",
            Self::Off => "Off",
            Self::Number(value) | Self::Text(value) => value,
            Self::Action => "",
        }
    }
    #[cfg(test)]
    fn paint(&self, text: &str) -> String {
        match self {
            Self::On => theme::success(text),
            Self::Off => theme::muted(text),
            Self::Number(_) => theme::title(text),
            Self::Text(_) => theme::muted(text),
            Self::Action => text.to_owned(),
        }
    }
}

pub fn heading(title: impl Into<String>) -> Row {
    Row::Heading(title.into())
}

pub fn item(label: impl Into<String>, value: Value) -> Row {
    Row::Item {
        label: label.into(),
        value,
    }
}

pub struct View<'a> {
    pub title: &'a str,
    pub subtitle: &'a str,
    /// Explains the highlighted row, or reports why the last action failed.
    pub note: &'a str,
    pub alert: bool,
    pub hint: &'a str,
    pub rows: &'a [Row],
    /// Index into `rows`; always an `Item`.
    pub selected: usize,
}

/// The next key for a menu, or `None` when it only has to be drawn again. The
/// wheel moves the highlight as the arrow keys do. A paste is typed where the
/// menu is taking text, and dropped where its letters would be commands.
pub fn read_key(taking_text: bool) -> io::Result<Option<KeyEvent>> {
    loop {
        let event = events::wait()?;
        if let Some(lines) = events::wheel(&event)? {
            let code = match lines {
                0 => continue,
                1.. => KeyCode::Down,
                _ => KeyCode::Up,
            };
            return Ok(Some(KeyEvent::new(code, KeyModifiers::NONE)));
        }
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => return Ok(Some(key)),
            Event::Paste(text) if taking_text => {
                let line = text.trim().lines().next().unwrap_or("").to_owned();
                let typed: Vec<Event> = line
                    .chars()
                    .filter(|c| !c.is_control())
                    .map(|c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
                    .collect();
                events::unread(typed.into_iter());
            }
            Event::Resize(..) => return Ok(None),
            _ => {}
        }
    }
}

/// Where a dialog may draw: all of the workspace, or what the top bar of the
/// standalone canvas leaves.
pub(super) fn dialog_area(columns: u16, rows: u16) -> Rect {
    let (columns, rows) = (columns.max(20), rows.max(8));
    if crate::terminal::tui::is_active() || rows < 12 {
        Rect::new(0, 0, columns, rows)
    } else {
        Rect::new(0, 2, columns, rows - 2)
    }
}

/// Repaint the menu as a centered Ratatui Studio dialog, keeping the
/// highlighted row inside the body with a two-row margin.
pub fn draw(view: &View<'_>, scroll: &mut usize) -> io::Result<()> {
    if crate::terminal::tui::is_active() {
        return crate::terminal::tui::render_overlay(|area, buf, active_theme, styled| {
            paint_studio_menu(view, scroll, area, buf, active_theme, styled);
            None
        });
    }

    let (columns, rows) = terminal::size()?;
    let w = columns.max(20);
    let h = rows.max(8);
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    let active_theme = theme::current();
    let styled = console::colors_enabled();

    paint_standalone_backdrop(area, &mut buf, active_theme, styled);
    let body = dialog_area(columns, rows);
    paint_studio_menu(view, scroll, body, &mut buf, active_theme, styled);
    flush_standalone_buffer(&buf, None, styled)
}

/// Paint the standalone full-screen themed canvas + `◆ BUILDOG` top bar for
/// menus launched before an interactive chat starts (`buildog resume`, `--pick-model`).
pub(super) fn paint_standalone_backdrop(
    area: Rect,
    buf: &mut Buffer,
    active_theme: theme::Theme,
    styled: bool,
) {
    let surfaces = active_theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, active_theme);
    let bar_bg = rcolor(surfaces.sidebar_bg, active_theme);
    let hairline_fg = rcolor(surfaces.hairline, active_theme);
    let accent_fg = rcolor(active_theme.palette.accent, active_theme);
    let focus_fg = rcolor(surfaces.border_focus, active_theme);
    let sec_accent = rcolor(surfaces.accent_secondary, active_theme);
    let primary_fg = rcolor(surfaces.text_primary, active_theme);

    if styled {
        fill_rect_bg(buf, area, canvas_bg);
    }
    if area.height < 12 {
        return;
    }
    let top_row = Rect::new(area.x, area.y, area.width, 1);
    if styled {
        fill_rect_bg(buf, top_row, bar_bg);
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
    let mut spans = vec![
        Span::styled(" ◆ ", s(accent_fg, bar_bg, true)),
        Span::styled("BUILDOG", s(primary_fg, bar_bg, true)),
    ];
    if area.width >= 30 {
        spans.push(Span::styled(" ", s(hairline_fg, bar_bg, false)));
        spans.push(Span::styled("╱", s(accent_fg, bar_bg, true)));
        spans.push(Span::styled("╱", s(focus_fg, bar_bg, true)));
        spans.push(Span::styled("╱", s(sec_accent, bar_bg, true)));
    }
    Paragraph::new(Line::from(spans)).render(top_row, buf);
    let sep = Rect::new(area.x, area.y + 1, area.width, 1);
    Paragraph::new(Line::from(Span::styled(
        "─".repeat(usize::from(area.width)),
        s(hairline_fg, canvas_bg, false),
    )))
    .render(sep, buf);
}

/// Flush a standalone Ratatui `Buffer` to stdout cleanly inside a synchronized update.
pub(super) fn flush_standalone_buffer(
    buf: &Buffer,
    cursor_pos: Option<(u16, u16)>,
    styled: bool,
) -> io::Result<()> {
    let area = *buf.area();
    let lines = buffer_to_ansi_lines(buf, styled);
    let mut out = io::stdout().lock();
    queue!(
        out,
        terminal::BeginSynchronizedUpdate,
        cursor::Hide,
        cursor::MoveTo(0, 0),
        Clear(ClearType::All)
    )?;
    for (y, line) in lines.iter().enumerate() {
        queue!(out, cursor::MoveTo(0, y as u16))?;
        write!(out, "{line}")?;
    }
    if let Some((cx, cy)) = cursor_pos {
        queue!(
            out,
            cursor::MoveTo(
                cx.min(area.width.saturating_sub(1)),
                cy.min(area.height.saturating_sub(1))
            ),
            cursor::Show
        )?;
    }
    queue!(out, terminal::EndSynchronizedUpdate)?;
    out.flush()
}

fn paint_studio_menu(
    view: &View<'_>,
    scroll: &mut usize,
    area: Rect,
    buf: &mut Buffer,
    active_theme: theme::Theme,
    styled: bool,
) {
    let surfaces = active_theme.surfaces();
    let modal_bg = rcolor(surfaces.card_bg, active_theme);
    let note_bg = if view.alert {
        tint_surface(active_theme.palette.warning, surfaces.card_bg, active_theme)
    } else {
        rcolor(surfaces.code_bg, active_theme)
    };
    let border_fg = rcolor(surfaces.border_focus, active_theme);
    let hairline_fg = rcolor(surfaces.hairline, active_theme);
    let accent_fg = rcolor(active_theme.palette.accent, active_theme);
    let primary_fg = rcolor(surfaces.text_primary, active_theme);
    let secondary_fg = rcolor(surfaces.text_secondary, active_theme);
    let muted_fg = rcolor(surfaces.text_muted, active_theme);
    let success_fg = rcolor(active_theme.palette.success, active_theme);
    let warning_fg = rcolor(active_theme.palette.warning, active_theme);
    let selected_fg = rcolor(active_theme.palette.selected_fg, active_theme);
    let selected_bg = rcolor(active_theme.palette.selected_bg, active_theme);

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

    let modal_w = area.width.saturating_sub(4).clamp(36, 104);
    let inner_w = usize::from(modal_w).saturating_sub(4).max(16);
    let note_wrapped = wrap(&safe(view.note), inner_w);
    let note_lines = &note_wrapped[..note_wrapped.len().min(2)];
    let chrome_rows = 5 + note_lines.len(); // 2 borders + 1 divider + note + 1 footer + 1 top pad
    let max_body = usize::from(area.height)
        .saturating_sub(chrome_rows + 2)
        .max(3);
    let body_h = view.rows.len().clamp(1, max_body);
    let modal_h = (body_h + chrome_rows)
        .min(usize::from(area.height).saturating_sub(1))
        .max(7) as u16;
    let rect = centered_rect(area, modal_w, modal_h);

    if styled {
        paint_modal_shadow(buf, rect, area, active_theme);
        fill_rect_bg(buf, rect, modal_bg);
    }

    let title = fit_cells(view.title, usize::from(modal_w) / 2);
    let subtitle = fit_cells(view.subtitle, usize::from(modal_w) / 2);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(s(border_fg, modal_bg, false))
        .title_top(Line::from(vec![
            Span::styled(" ◆ ", s(accent_fg, modal_bg, true)),
            Span::styled(format!("{title} "), s(primary_fg, modal_bg, true)),
        ]));
    if !subtitle.is_empty() {
        block = block.title_top(
            Line::from(Span::styled(
                format!(" {subtitle} "),
                s(muted_fg, modal_bg, false),
            ))
            .right_aligned(),
        );
    }
    let inner = block.inner(rect);
    block.render(rect, buf);

    if inner.height < 3 || inner.width < 10 {
        return;
    }

    let actual_body = usize::from(inner.height)
        .saturating_sub(2 + note_lines.len())
        .max(1);
    *scroll = clamp_scroll(*scroll, view.selected, view.rows.len(), actual_body);

    let has_scroll = view.rows.len() > actual_body;
    let row_w = usize::from(inner.width).saturating_sub(usize::from(has_scroll) + 2);
    let mut y = inner.y;

    for (index, row) in view.rows.iter().enumerate().skip(*scroll).take(actual_body) {
        if y >= inner.bottom() {
            break;
        }
        let rrect = Rect::new(
            inner.x,
            y,
            inner.width.saturating_sub(u16::from(has_scroll)),
            1,
        );
        let selected = index == view.selected;
        match row {
            Row::Heading(heading_text) => {
                let title_fit = fit_cells(heading_text, row_w);
                let rule_len = row_w.saturating_sub(title_fit.width() + 2);
                let line = Line::from(vec![
                    Span::styled("  ", s(muted_fg, modal_bg, false)),
                    Span::styled(title_fit, s(accent_fg, modal_bg, true)),
                    Span::styled(
                        format!(" {}", "─".repeat(rule_len)),
                        s(hairline_fg, modal_bg, false),
                    ),
                ]);
                Paragraph::new(line).render(rrect, buf);
            }
            Row::Item { label, value } => {
                let rbg = if selected { selected_bg } else { modal_bg };
                if styled {
                    fill_rect_bg(buf, rrect, rbg);
                }
                let val_str = safe(value.text());
                let label_clean = safe(label);
                let label_budget = row_w.saturating_sub(val_str.width() + GAP + 3).max(4);
                let label_fit = ellipsize(&label_clean, label_budget);
                let gap = row_w.saturating_sub(2 + label_fit.width() + val_str.width());

                let mut spans = vec![
                    Span::styled(
                        if selected { " ▌ " } else { "   " },
                        s(accent_fg, rbg, true),
                    ),
                    Span::styled(
                        label_fit,
                        if selected {
                            s(selected_fg, selected_bg, true)
                        } else {
                            s(primary_fg, modal_bg, false)
                        },
                    ),
                    Span::styled(" ".repeat(gap), s(muted_fg, rbg, false)),
                ];
                if !val_str.is_empty() {
                    let (v_fg, v_bold) = if selected {
                        (selected_fg, true)
                    } else {
                        match value {
                            Value::On => (success_fg, true),
                            Value::Off => (muted_fg, false),
                            Value::Number(_) => (accent_fg, true),
                            Value::Text(t) if t.contains("[loaded]") => (success_fg, false),
                            Value::Text(t) if t.contains("(current)") => (accent_fg, false),
                            Value::Text(_) => (muted_fg, false),
                            Value::Action => (secondary_fg, false),
                        }
                    };
                    spans.push(Span::styled(val_str, s(v_fg, rbg, v_bold)));
                }
                Paragraph::new(Line::from(spans)).render(rrect, buf);
            }
        }
        y += 1;
    }

    // Sleek vertical scrollbar on right edge of body when scrollable.
    if has_scroll && actual_body > 0 {
        let sx = inner.right().saturating_sub(1);
        let thumb_h = ((actual_body * actual_body) / view.rows.len().max(1)).clamp(1, actual_body);
        let max_s = view.rows.len().saturating_sub(actual_body).max(1);
        let thumb_top = (*scroll * actual_body.saturating_sub(thumb_h)) / max_s;
        for row in 0..actual_body {
            let sy = inner.y + row as u16;
            let is_thumb = row >= thumb_top && row < thumb_top + thumb_h;
            if let Some(cell) = buf.cell_mut((sx, sy)) {
                cell.set_symbol(if is_thumb { "┃" } else { "│" });
                cell.set_style(if !styled {
                    RStyle::default()
                } else if is_thumb {
                    RStyle::default().fg(accent_fg).bg(modal_bg)
                } else {
                    RStyle::default().fg(hairline_fg).bg(modal_bg)
                });
            }
        }
    }

    // Bottom hairline divider.
    let footer_rows = 1 + note_lines.len() as u16;
    let sep_y = inner.bottom().saturating_sub(footer_rows + 1);
    if sep_y >= y && sep_y < inner.bottom() {
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(usize::from(inner.width)),
            s(hairline_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, sep_y, inner.width, 1), buf);
    }

    // Contextual note / alert row(s).
    let note_start_y = inner.bottom().saturating_sub(footer_rows);
    for (idx, line) in note_lines.iter().enumerate() {
        let ny = note_start_y + idx as u16;
        if ny >= inner.bottom().saturating_sub(1) {
            break;
        }
        let nrect = Rect::new(inner.x, ny, inner.width, 1);
        if styled {
            fill_rect_bg(buf, nrect, note_bg);
        }
        let fg = if view.alert { warning_fg } else { secondary_fg };
        Paragraph::new(Line::from(Span::styled(
            format!(
                "  {}",
                fit_cells(line, usize::from(inner.width).saturating_sub(3))
            ),
            s(fg, note_bg, view.alert),
        )))
        .render(nrect, buf);
    }

    // Quiet typographic keybind footer.
    let foot_y = inner.bottom().saturating_sub(1);
    let fitted_hint = fit_hint(&safe(view.hint), usize::from(inner.width).saturating_sub(3));
    let mut hint_spans = vec![Span::styled("  ", s(muted_fg, modal_bg, false))];
    for (idx, part) in fitted_hint.split(" · ").enumerate() {
        if idx > 0 {
            hint_spans.push(Span::styled("  ·  ", s(hairline_fg, modal_bg, false)));
        }
        if let Some((key, desc)) = part.split_once(' ') {
            hint_spans.push(Span::styled(
                key.to_owned(),
                s(secondary_fg, modal_bg, true),
            ));
            hint_spans.push(Span::styled(
                format!(" {desc}"),
                s(muted_fg, modal_bg, false),
            ));
        } else {
            hint_spans.push(Span::styled(part.to_owned(), s(muted_fg, modal_bg, false)));
        }
    }
    Paragraph::new(Line::from(hint_spans)).render(Rect::new(inner.x, foot_y, inner.width, 1), buf);
}

/// Rows the highlight keeps above and below itself while scrolling.
const MARGIN: usize = 2;

/// Keep `selected` inside the body with `MARGIN` rows of context on each side,
/// without scrolling past either end of the list.
fn clamp_scroll(scroll: usize, selected: usize, len: usize, body: usize) -> usize {
    let lowest = (selected + MARGIN + 1).saturating_sub(body);
    let highest = selected.saturating_sub(MARGIN).max(lowest);
    scroll.clamp(lowest, highest).min(len.saturating_sub(body))
}

/// Columns between the label and value columns.
const GAP: usize = 2;

#[cfg(test)]
fn paint_row(row: &Row, selected: bool, width: usize) -> String {
    let (label, value) = match row {
        Row::Heading(title) => {
            return theme::title(&ellipsize(&safe(title), width));
        }
        Row::Item { label, value } => (safe(label), value),
    };
    let text = safe(value.text());
    let label = ellipsize(&label, width.saturating_sub(text.width() + GAP + 2).max(1));
    let pad = width
        .saturating_sub(2 + label.width() + text.width())
        .max(GAP);
    if selected {
        theme::selected(&format!("› {label}{}{text}", " ".repeat(pad)))
    } else {
        format!(
            "  {label}{}{}",
            " ".repeat(pad),
            if text.is_empty() {
                String::new()
            } else {
                value.paint(&text)
            }
        )
    }
}

/// Drop middle hints rather than the tail when the terminal is narrow: the key
/// that leaves the menu is the one a reader most needs to still see.
pub(super) fn fit_hint(hint: &str, width: usize) -> String {
    if hint.width() <= width {
        return hint.to_owned();
    }
    let parts: Vec<&str> = hint.split(" · ").collect();
    let Some((last, rest)) = parts.split_last() else {
        return clip(hint, width);
    };
    let mut kept = Vec::new();
    let mut cells = last.width();
    for part in rest {
        let next = cells + part.width() + 3;
        if next > width {
            break;
        }
        kept.push(*part);
        cells = next;
    }
    kept.push(last);
    clip(&kept.join(" · "), width)
}

pub(super) fn paint_hint(hint: &str) -> String {
    paint_hint_with(hint, " · ")
}

pub(super) fn paint_hint_with(hint: &str, separator: &str) -> String {
    hint.split(separator)
        .map(|part| match part.split_once(' ') {
            Some((key, description)) => {
                format!("{} {}", theme::title(key), theme::muted(description))
            }
            None => theme::muted(part),
        })
        .collect::<Vec<_>>()
        .join(&theme::border(separator))
}

/// Read one bounded line for the plain-terminal menus. An oversized line is
/// drained completely, so a rejected value can never reach the chat composer.
pub fn read_choice() -> io::Result<Option<String>> {
    read_choice_from(&mut io::stdin().lock())
}

pub(super) fn read_choice_from(input: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    let mut overflow = false;
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            break;
        }
        let end = buffer
            .iter()
            .position(|b| *b == b'\n')
            .map(|i| i + 1)
            .unwrap_or(buffer.len());
        let keep = end.min(128usize.saturating_sub(line.len()));
        line.extend_from_slice(&buffer[..keep]);
        overflow |= keep < end;
        let done = buffer[end - 1] == b'\n';
        input.consume(end);
        if done {
            break;
        }
    }
    if overflow {
        return Err(io::Error::other("Menu input exceeds 128 bytes"));
    }
    if line.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8(line)
            .map_err(io::Error::other)?
            .trim()
            .to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(row: &Row, selected: bool, width: usize) -> String {
        console::strip_ansi_codes(&paint_row(row, selected, width))
            .trim_end()
            .to_owned()
    }

    #[test]
    fn values_align_to_the_right_edge_and_selection_marks_the_row() {
        let row = item("Research pipeline", Value::On);
        assert_eq!(plain(&row, false, 30), "  Research pipeline         On");
        assert_eq!(plain(&row, true, 30), "› Research pipeline         On");
        assert_eq!(
            plain(
                &item("Agent rounds per run", Value::Number("100".into())),
                false,
                30
            ),
            "  Agent rounds per run     100"
        );
        assert_eq!(plain(&heading("Research"), false, 30), "Research");
    }

    #[test]
    fn narrow_rows_keep_the_value_visible_by_clipping_the_label() {
        let row = item("Semantic candidate pool", Value::Number("120".into()));
        let line = plain(&row, false, 16);
        assert!(line.ends_with("120"), "{line:?}");
        assert!(line.contains('…'), "{line:?}");
        assert!(console::strip_ansi_codes(&paint_row(&row, false, 16)).width() <= 16);
    }

    #[test]
    fn scroll_keeps_a_margin_around_the_selection_and_stops_at_the_ends() {
        let (len, body) = (20, 8);
        let mut scroll = clamp_scroll(0, 0, len, body);
        assert_eq!(scroll, 0);
        scroll = clamp_scroll(scroll, 5, len, body);
        assert_eq!(scroll, 0, "an in-view selection does not scroll");
        scroll = clamp_scroll(scroll, 6, len, body);
        assert_eq!(scroll, 1, "the bottom margin pushes the window down");
        scroll = clamp_scroll(scroll, 19, len, body);
        assert_eq!(scroll, 12, "the last row cannot scroll past the end");
        scroll = clamp_scroll(scroll, 13, len, body);
        assert_eq!(scroll, 11, "the top margin pulls the window back up");
        scroll = clamp_scroll(scroll, 0, len, body);
        assert_eq!(scroll, 0);
        assert_eq!(clamp_scroll(3, 4, 6, 8), 0, "a short list never scrolls");
    }

    #[test]
    fn a_narrow_hint_drops_middle_keys_but_keeps_the_way_out() {
        let hint = "↑↓ move · space toggle · / filter · esc cancel";
        assert_eq!(fit_hint(hint, 60), hint);
        assert_eq!(fit_hint(hint, 40), "↑↓ move · space toggle · esc cancel");
        assert_eq!(fit_hint(hint, 30), "↑↓ move · esc cancel");
        assert_eq!(fit_hint(hint, 10), "esc cancel");
        assert!(fit_hint(hint, 4).width() <= 4);
    }

    #[test]
    fn oversized_plain_choice_is_drained_before_returning_to_chat() {
        let data = format!("{}\nnext prompt\n", "9".repeat(200));
        let mut input = io::Cursor::new(data);
        assert!(read_choice_from(&mut input).is_err());
        assert_eq!(
            read_choice_from(&mut input).unwrap().as_deref(),
            Some("next prompt")
        );
    }
}
