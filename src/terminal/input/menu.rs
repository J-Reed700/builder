//! Shared chrome for full-screen menus: the alternate-screen guard, sectioned
//! rows with an aligned value column, a footer that explains the highlighted
//! row, and the bounded line reader used by the plain-terminal fallbacks.
use super::layout::{clip, ellipsize, wrap};
use crate::terminal::ui::{measure, safe, theme};
use crossterm::{
    cursor, execute, queue,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{
    io::{self, BufRead, Write},
    sync::atomic::{AtomicUsize, Ordering},
};
use unicode_width::UnicodeWidthStr;

/// Raw mode and the alternate screen are restored on every exit path, including
/// an error unwinding out of the menu loop.
///
/// A menu opened from inside another (the model picker from `/routing`) shares
/// the outer one's screen: only the outermost guard enters and leaves it, so
/// going back to the outer menu does not flash the terminal behind it.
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
        if DEPTH.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        let _ = execute!(
            io::stdout(),
            terminal::EndSynchronizedUpdate,
            cursor::Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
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
    fn paint(&self, text: &str) -> String {
        match self {
            Self::On => theme::success(text),
            Self::Off => theme::muted(text),
            Self::Number(_) => text.to_owned(),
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

/// Repaint the whole menu, keeping the highlighted row inside the body with a
/// two-row margin. `scroll` is owned by the caller so resizing cannot jump.
pub fn draw(view: &View<'_>, scroll: &mut usize) -> io::Result<()> {
    let (columns, rows) = terminal::size()?;
    let width = measure(usize::from(columns)).saturating_sub(2).max(16);
    let height = rows.max(6) as usize;
    let note = wrap(&safe(view.note), width);
    let note = &note[..note.len().min(2)];
    // Short menus hug the top rather than stretching the footer to the bottom.
    let body = height
        .saturating_sub(5 + note.len())
        .max(1)
        .min(view.rows.len().max(1));

    *scroll = clamp_scroll(*scroll, view.selected, view.rows.len(), body);

    let mut lines = Vec::with_capacity(height);
    lines.push(String::new());
    let title = ellipsize(&safe(view.title), width);
    let subtitle = safe(view.subtitle);
    let gap = width.saturating_sub(title.width() + subtitle.width());
    lines.push(if gap > 0 && !subtitle.is_empty() {
        format!(
            "{}{}{}",
            theme::title(&title),
            " ".repeat(gap),
            theme::muted(&subtitle)
        )
    } else {
        theme::title(&title)
    });
    lines.push(theme::border(&"─".repeat(width)));
    let column = value_column(view.rows, width);
    // Groups stand apart where the whole menu still fits.
    let is_group = |row: &Row| matches!(row, Row::Heading(_));
    let gaps = view.rows.iter().skip(1).filter(|row| is_group(row)).count();
    let roomy = view.rows.len() + gaps + 5 + note.len() <= height;
    for (index, row) in view.rows.iter().enumerate().skip(*scroll).take(body) {
        if roomy && index > 0 && is_group(row) {
            lines.push(String::new());
        }
        lines.push(paint_row(row, index == view.selected, width, column));
    }
    lines.push(theme::border(&"─".repeat(width)));
    for line in note {
        lines.push(if view.alert {
            theme::warning(line)
        } else {
            theme::muted(line)
        });
    }
    lines.push(paint_hint(&fit_hint(&safe(view.hint), width)));

    let mut out = io::stdout().lock();
    queue!(
        out,
        terminal::BeginSynchronizedUpdate,
        cursor::MoveTo(0, 0),
        Clear(ClearType::All)
    )?;
    for (row, line) in lines.iter().take(height).enumerate() {
        queue!(out, cursor::MoveTo(0, row as u16))?;
        write!(out, "  {line}")?;
    }
    queue!(out, terminal::EndSynchronizedUpdate)?;
    out.flush()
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
const GAP: usize = 4;

/// Where the values start: beside the longest label, unless that leaves the
/// longest value no room.
fn value_column(rows: &[Row], width: usize) -> usize {
    let widest = |cells: fn(&str, &Value) -> usize| {
        rows.iter()
            .filter_map(|row| match row {
                Row::Heading(_) => None,
                Row::Item { label, value } => Some(cells(label, value)),
            })
            .max()
            .unwrap_or(0)
    };
    let labels = widest(|label, value| match value {
        Value::Action => 0,
        _ => safe(label).width(),
    });
    let values = widest(|_, value| safe(value.text()).width());
    (2 + labels + GAP).min(width.saturating_sub(values).max(width / 2))
}

/// One row, its value at `column`.
fn paint_row(row: &Row, selected: bool, width: usize, column: usize) -> String {
    let (label, value) = match row {
        Row::Heading(title) => {
            return theme::muted(&ellipsize(&safe(title), width));
        }
        Row::Item { label, value } => (safe(label), value),
    };
    let text = ellipsize(&safe(value.text()), width.saturating_sub(column));
    let room = if text.is_empty() {
        width.saturating_sub(2)
    } else {
        column.saturating_sub(3)
    };
    let label = ellipsize(&label, room);
    let gap = if text.is_empty() {
        String::new()
    } else {
        " ".repeat(column.saturating_sub(2 + label.width()))
    };
    if selected {
        format!(
            "{}{gap}{}",
            theme::selected(&format!("› {label}")),
            theme::bold(&text)
        )
    } else {
        format!("  {label}{gap}{}", value.paint(&text))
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

    fn plain(row: &Row, selected: bool, width: usize, column: usize) -> String {
        console::strip_ansi_codes(&paint_row(row, selected, width, column)).into_owned()
    }

    #[test]
    fn values_stand_in_one_column_beside_the_longest_label() {
        let rows = [
            heading("Research"),
            item("Research pipeline", Value::On),
            item("Agent rounds per run", Value::Number("100".into())),
            item("Save and close, which has no value", Value::Action),
        ];
        let column = value_column(&rows, 60);
        let lines: Vec<String> = rows
            .iter()
            .enumerate()
            .map(|(at, row)| plain(row, at == 1, 60, column))
            .collect();
        assert_eq!(
            lines,
            [
                "Research",
                "› Research pipeline       On",
                "  Agent rounds per run    100",
                "  Save and close, which has no value",
            ]
        );
    }

    #[test]
    fn narrow_rows_keep_the_value_visible_by_clipping_the_label() {
        let row = item("Semantic candidate pool", Value::Number("120".into()));
        let column = value_column(std::slice::from_ref(&row), 16);
        let line = plain(&row, false, 16, column);
        assert!(line.ends_with("120"), "{line:?}");
        assert!(line.contains('…'), "{line:?}");
        assert!(line.width() <= 16, "{line:?}");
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
