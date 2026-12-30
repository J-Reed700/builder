//! Terminal events for the full-screen workspace, without the pieces of mouse
//! reports that a terminal sends when its input queue overflows. Cut short,
//! `ESC [ < 65 ; 194 ; 12 M` reads as an Esc key or as typed text.

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use std::collections::VecDeque;
use std::io;
use std::sync::Mutex;
use std::time::Duration;

/// Events read ahead while looking for the rest of a mouse report.
static WAITING: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

fn waiting() -> std::sync::MutexGuard<'static, VecDeque<Event>> {
    WAITING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether [`read`] would return within `wait`, or skip a broken report.
pub fn poll(wait: Duration) -> io::Result<bool> {
    if !waiting().is_empty() {
        return Ok(true);
    }
    event::poll(wait)
}

/// The next event, or `None` for the remains of a mouse report.
pub fn read() -> io::Result<Option<Event>> {
    let first = take()?;
    let mut ahead = Vec::new();
    let broken = is_broken_report(&first, || {
        // Only what has already arrived: nobody types this fast.
        let next = poll(Duration::ZERO).ok()?.then(|| take().ok())??;
        ahead.push(next.clone());
        Some(next)
    });
    if broken {
        // The event that ended the search belongs to whatever comes next,
        // unless it is the report's own last letter.
        if let Some(last) = ahead.pop()
            && !matches!(typed(&last), Some('0'..='9' | ';' | '<' | 'M' | 'm'))
        {
            waiting().push_front(last);
        }
        return Ok(None);
    }
    unread(ahead.into_iter());
    Ok(Some(first))
}

/// The next event, however long it takes.
pub fn wait() -> io::Result<Event> {
    loop {
        if let Some(event) = read()? {
            return Ok(event);
        }
    }
}

/// Put back events that were read but not used, for whoever reads next.
pub fn unread(events: impl DoubleEndedIterator<Item = Event>) {
    let mut waiting = waiting();
    for event in events.rev() {
        waiting.push_front(event);
    }
}

/// How many lines the wheel has moved, if `first` is the wheel turning, with
/// all the wheel movement that is already waiting behind it: a trackpad sends
/// far more events than a dialog can paint.
pub fn wheel(first: &Event) -> io::Result<Option<isize>> {
    if !matches!(first, Event::Mouse(_)) {
        return Ok(None);
    }
    let Some(mut lines) = scrolls(first) else {
        return Ok(None);
    };
    while poll(Duration::ZERO)? {
        match read()? {
            Some(event @ Event::Mouse(_)) => lines += scrolls(&event).unwrap_or(0),
            Some(other) => {
                unread(std::iter::once(other));
                break;
            }
            None => {}
        }
    }
    Ok(Some(lines))
}

/// Throw away what was typed before a dialog came up, so it cannot answer it.
pub fn discard_waiting() {
    while poll(Duration::ZERO).unwrap_or(false) {
        if read().is_err() {
            break;
        }
    }
}

/// How many lines `event` moves a dialog, down being positive.
pub fn scrolls(event: &Event) -> Option<isize> {
    match event {
        Event::Mouse(mouse) => match mouse.kind {
            MouseEventKind::ScrollUp => Some(-3),
            MouseEventKind::ScrollDown => Some(3),
            _ => None,
        },
        Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
            KeyCode::PageUp => Some(-10),
            KeyCode::PageDown => Some(10),
            _ => None,
        },
        _ => None,
    }
}

fn take() -> io::Result<Event> {
    if let Some(event) = waiting().pop_front() {
        return Ok(event);
    }
    event::read()
}

/// Whether `first` starts `[<` and a number, with or without its Esc.
/// Reads on until the report ends or something else begins.
fn is_broken_report(first: &Event, mut next: impl FnMut() -> Option<Event>) -> bool {
    let mut next = || next().as_ref().and_then(typed);
    let opened = match typed(first) {
        Some('\x1b') => next() == Some('['),
        Some('[') => true,
        _ => false,
    };
    if !opened || next() != Some('<') || !next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    while next().is_some_and(|c| c.is_ascii_digit() || c == ';') {}
    true
}

fn typed(event: &Event) -> Option<char> {
    match event {
        Event::Key(key)
            if key.kind != KeyEventKind::Release
                && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
        {
            match key.code {
                KeyCode::Esc => Some('\x1b'),
                KeyCode::Char(c) => Some(c),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn keys(text: &str) -> VecDeque<Event> {
        text.chars()
            .map(|c| match c {
                '\x1b' => KeyCode::Esc,
                c => KeyCode::Char(c),
            })
            .map(|code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
            .collect()
    }

    /// Whether `text` starts with a broken report, and what follows it.
    fn check(text: &str) -> (bool, usize) {
        let mut events = keys(text);
        let first = events.pop_front().unwrap();
        let broken = is_broken_report(&first, || events.pop_front());
        (broken, events.len())
    }

    #[test]
    fn pieces_of_mouse_reports_are_told_from_typing() {
        assert_eq!(check("[<65;194;12M"), (true, 0));
        assert_eq!(check("\x1b[<64;143;23m"), (true, 0));
        assert_eq!(check("[<64;186;31dasd"), (true, 3));
        assert_eq!(check("[<64;1"), (true, 0));
        for typed in ["\x1b", "[", "[x]", "[<T>", "\x1b[", "a[<65"] {
            assert!(!check(typed).0, "{typed:?}");
        }
    }
}
