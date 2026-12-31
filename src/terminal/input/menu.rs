//! The frame all full-screen interactive menus share
//! (`/model`, `/routing`, `/settings`, `/memory`, `/tasks`, `/resume`,
//! `/review --panel`, and model tuning).
//!
//! In the full-screen workspace a menu is a dialog over the dimmed screen that
//! is gone as soon as it closes (`Screen::drop`). Opened by a command such as
//! `buildog resume` it is the same dialog under a header of its own.

use super::layout::{clip, ellipsize, wrap};
use crate::terminal::tui::events;
use crate::terminal::tui::markdown_lines::fit_cells;
use crate::terminal::tui::render::{
    grid::{Ink, put, put_right},
    modals::{Title, centered_rect, frame},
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
use ratatui::text::{Line, Span};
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

    #[cfg(test)]
    pub(crate) fn synthetic_for_test() -> Self {
        DEPTH.fetch_add(1, Ordering::SeqCst);
        Self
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

/// Where a dialog may draw: all of the workspace, or what the header of the
/// standalone canvas leaves.
pub(super) fn dialog_area(columns: u16, rows: u16) -> Rect {
    let (columns, rows) = (columns.max(20), rows.max(8));
    if crate::terminal::tui::is_active() || rows < 12 {
        Rect::new(0, 0, columns, rows)
    } else {
        Rect::new(0, 2, columns, rows - 2)
    }
}

/// Paint a dialog either as an overlay above the active full-screen TUI
/// workspace or onto a standalone Ratatui buffer when invoked outside the TUI.
pub(super) fn render_dialog<F>(paint: F) -> io::Result<()>
where
    F: FnOnce(Rect, &mut Buffer, theme::Theme, bool) -> Option<(u16, u16)>,
{
    if crate::terminal::tui::is_active() {
        return crate::terminal::tui::render_overlay(paint);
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
    let cursor = paint(body, &mut buf, active_theme, styled);
    flush_standalone_buffer(&buf, cursor, styled)
}

/// Repaint the menu as a centred dialog, keeping the
/// highlighted row inside the body with a two-row margin.
pub fn draw(view: &View<'_>, scroll: &mut usize) -> io::Result<()> {
    render_dialog(|area, buf, active_theme, styled| {
        paint_menu(view, scroll, area, buf, active_theme, styled);
        None
    })
}

/// What a menu opened by a command lies on: the canvas, and the name on top.
fn paint_standalone_backdrop(
    area: Rect,
    buf: &mut Buffer,
    active_theme: theme::Theme,
    styled: bool,
) {
    let ink = Ink::new(active_theme, styled);
    ink.fill(buf, area, ink.canvas);
    if area.height < 12 {
        return;
    }
    let row = Rect {
        x: area.x + 2,
        width: area.width.saturating_sub(4),
        ..area
    };
    let name = Line::from(vec![
        Span::styled("◆ ", ink.bold(ink.accent, ink.canvas)),
        Span::styled("Buildog", ink.bold(ink.primary, ink.canvas)),
    ]);
    put(buf, row, name);
}

/// Flush a standalone Ratatui `Buffer` to stdout cleanly inside a synchronized update.
fn flush_standalone_buffer(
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

fn paint_menu(
    view: &View<'_>,
    scroll: &mut usize,
    area: Rect,
    buf: &mut Buffer,
    active_theme: theme::Theme,
    styled: bool,
) {
    let ink = Ink::new(active_theme, styled);
    let width = area.width.saturating_sub(4).clamp(36, 96);
    // Text is as far from the right side as from the left.
    let room = usize::from(width).saturating_sub(6).max(16);
    let mut notes = wrap(&safe(view.note), room);
    notes.truncate(2);
    // The title, the hint, the lower edge and the space between the parts.
    let around = 5 + notes.len() + usize::from(!notes.is_empty());
    let most = usize::from(area.height).saturating_sub(around + 2).max(3);
    let (lines, selected) = spaced(view);
    let body = lines.len().clamp(1, most);
    let height = (body + around).min(usize::from(area.height)).max(7) as u16;
    let title = Title {
        mark: "◆",
        tone: ink.accent,
        text: view.title,
        aside: view.subtitle,
    };
    let rect = centered_rect(area, width, height);
    let inner = frame(buf, rect, area, ink, &title);
    if inner.height < 3 || inner.width < 10 {
        return;
    }
    let row_at = |y| Rect {
        y,
        height: 1,
        ..inner
    };

    let body = usize::from(rect.height).saturating_sub(around).max(1);
    *scroll = clamp_scroll(*scroll, selected, lines.len(), body);
    let shown = lines.iter().enumerate().skip(*scroll).take(body);
    for (y, (index, row)) in (inner.y + 1..inner.bottom() - 1).zip(shown) {
        if let Some(row) = row {
            paint_item(row, index == selected, row_at(y), buf, ink);
        }
    }
    if lines.len() > body {
        let thumb = (body * body / lines.len()).clamp(1, body);
        let start = *scroll * (body - thumb) / (lines.len() - body);
        for row in start..start + thumb {
            if let Some(cell) = buf.cell_mut((rect.right() - 1, inner.y + 1 + row as u16)) {
                cell.set_symbol("▐");
                cell.set_style(ink.on(ink.muted, ink.card));
            }
        }
    }

    let last = inner.bottom() - 1;
    let note_fg = if view.alert {
        ink.warning
    } else {
        ink.secondary
    };
    let first_note = (last - 1).saturating_sub(notes.len() as u16);
    for (y, note) in (first_note..).zip(&notes) {
        let mark = if view.alert && y == first_note {
            "! "
        } else {
            "  "
        };
        let line = Line::from(vec![
            Span::styled(mark, ink.bold(note_fg, ink.card)),
            Span::styled(fit_cells(note, room), ink.on(note_fg, ink.card)),
        ]);
        ink.fill(buf, row_at(y), ink.card);
        put(buf, row_at(y), line);
    }

    let mut hint = vec![Span::raw("  ")];
    for (index, part) in fit_hint(&safe(view.hint), room).split(" · ").enumerate() {
        let (key, does) = part.split_once(' ').unwrap_or(("", part));
        let gap = if index > 0 { " · " } else { "" };
        hint.push(Span::styled(gap, ink.on(ink.faint, ink.card)));
        hint.push(Span::styled(
            key.to_owned(),
            ink.on(ink.secondary, ink.card),
        ));
        let space = if key.is_empty() { "" } else { " " };
        hint.push(Span::styled(
            format!("{space}{does}"),
            ink.on(ink.muted, ink.card),
        ));
    }
    put(buf, row_at(last), Line::from(hint));
}

/// The rows of the menu with an empty line above every heading but the first,
/// and which of these lines is selected.
fn spaced<'a>(view: &View<'a>) -> (Vec<Option<&'a Row>>, usize) {
    let mut lines = Vec::new();
    let mut selected = 0;
    for (index, row) in view.rows.iter().enumerate() {
        if index > 0 && matches!(row, Row::Heading(_)) {
            lines.push(None);
        }
        if index == view.selected {
            selected = lines.len();
        }
        lines.push(Some(row));
    }
    (lines, selected)
}

fn paint_item(row: &Row, selected: bool, rect: Rect, buf: &mut Buffer, ink: Ink) {
    let room = usize::from(rect.width).saturating_sub(4);
    let (label, value) = match row {
        Row::Heading(heading) => {
            let text = format!("  {}", fit_cells(heading, room));
            let line = Line::from(Span::styled(text, ink.bold(ink.accent, ink.card)));
            return put(buf, rect, line);
        }
        Row::Item { label, value } => (label, value),
    };
    let bg = if selected { ink.selected_bg } else { ink.card };
    ink.fill(buf, rect, bg);
    let text = safe(value.text());
    let label = ellipsize(&safe(label), room.saturating_sub(text.width() + GAP).max(4));
    let (mark, label_style) = if selected {
        ("› ", ink.bold(ink.selected, bg))
    } else {
        ("  ", ink.on(ink.primary, bg))
    };
    let line = Line::from(vec![
        Span::styled(mark, ink.bold(ink.accent, bg)),
        Span::styled(label, label_style),
    ]);
    put(buf, rect, line);
    if !text.is_empty() {
        let fg = match value {
            _ if selected => ink.selected,
            Value::On => ink.success,
            Value::Number(_) => ink.accent,
            Value::Text(text) if text.contains("[loaded]") => ink.success,
            Value::Text(text) if text.contains("(current)") => ink.accent,
            Value::Off | Value::Text(_) | Value::Action => ink.muted,
        };
        let value = Line::from(Span::styled(format!("{text}  "), ink.on(fg, bg)));
        put_right(buf, rect, value);
    }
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
    fn headings_have_space_above_them_and_the_selection_stays_on_its_row() {
        let rows = [
            heading("One"),
            item("a", Value::On),
            heading("Two"),
            item("b", Value::Off),
        ];
        let view = View {
            title: "",
            subtitle: "",
            note: "",
            alert: false,
            hint: "",
            rows: &rows,
            selected: 3,
        };
        let (lines, selected) = spaced(&view);
        let empty: Vec<bool> = lines.iter().map(Option::is_none).collect();
        assert_eq!(empty, [false, false, true, false, false]);
        assert_eq!(selected, 4);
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
