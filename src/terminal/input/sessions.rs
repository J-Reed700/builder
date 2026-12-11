//! The `builder resume` chooser: which saved chat to reopen, in a menu or,
//! for `--plain` terminals, a numbered prompt.
use super::menu::{self, Screen, Value, View};
use crate::terminal::ui::safe;
use builder_core::domain::session::Session;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::io::{self, Write};

/// How many chats the numbered prompt lists. Older ones resume by ID.
const PLAIN_LIMIT: usize = 20;
/// Rows a page key moves.
const PAGE: usize = 10;

/// Returns the index in `sessions` (newest first) of the chat to reopen, or
/// `None` when the user cancelled.
pub fn choose(sessions: &[Session], plain: bool) -> io::Result<Option<usize>> {
    if sessions.is_empty() {
        return Ok(None);
    }
    if plain {
        return plain_menu(sessions);
    }
    let rows: Vec<_> = sessions
        .iter()
        .map(|session| menu::item(title(session), Value::Text(updated(session))))
        .collect();
    let subtitle = format!(
        "{} saved chat{}",
        sessions.len(),
        if sessions.len() == 1 { "" } else { "s" }
    );
    let _screen = Screen::enter()?;
    let mut selected = 0;
    let mut scroll = 0;
    loop {
        menu::draw(
            &View {
                title: "Resume a chat",
                subtitle: &subtitle,
                note: &detail(&sessions[selected]),
                alert: false,
                hint: "↑↓ choose · pgup/pgdn page · enter resume · esc cancel",
                rows: &rows,
                selected,
            },
            &mut scroll,
        )?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match action(key) {
            Action::Move(delta) => selected = step(selected, delta, sessions.len()),
            Action::Accept => return Ok(Some(selected)),
            Action::Cancel => return Ok(None),
            Action::None => {}
        }
    }
}

fn title(session: &Session) -> String {
    match session.title.trim() {
        "" => "(untitled)".to_owned(),
        title => title.to_owned(),
    }
}

/// `YYYY-MM-DD HH:MM` of the last change.
fn updated(session: &Session) -> String {
    session.updated_at.chars().take(16).collect()
}

/// The footer for the highlighted chat: what `builder resume ID` would take,
/// and where it runs.
fn detail(session: &Session) -> String {
    let id: String = session.id.chars().take(8).collect();
    format!(
        "{id} · {} · {}",
        session.profile,
        session.workspace.display()
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Move(isize),
    Accept,
    Cancel,
    None,
}

fn action(key: KeyEvent) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd'))
    {
        return Action::Cancel;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => Action::Cancel,
        KeyCode::Up | KeyCode::Char('k') => Action::Move(-1),
        KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => Action::Move(1),
        KeyCode::PageUp => Action::Move(-(PAGE as isize)),
        KeyCode::PageDown => Action::Move(PAGE as isize),
        KeyCode::Home => Action::Move(isize::MIN),
        KeyCode::End => Action::Move(isize::MAX),
        KeyCode::Enter => Action::Accept,
        _ => Action::None,
    }
}

/// Single steps wrap around; page, Home and End stop at either end.
fn step(selected: usize, delta: isize, len: usize) -> usize {
    match delta {
        -1 => (selected + len - 1) % len,
        1 => (selected + 1) % len,
        _ => selected.saturating_add_signed(delta).min(len - 1),
    }
}

fn plain_menu(sessions: &[Session]) -> io::Result<Option<usize>> {
    let shown = sessions.len().min(PLAIN_LIMIT);
    println!("\nResume a chat");
    for (index, session) in sessions[..shown].iter().enumerate() {
        println!(
            "{:>2}. {}  {}\n    {}",
            index + 1,
            updated(session),
            safe(&title(session)),
            safe(&detail(session))
        );
    }
    if sessions.len() > shown {
        println!(
            "    … {} older; run builder sessions, then builder resume ID",
            sessions.len() - shown
        );
    }
    print!("Choose 1–{shown} (Enter cancels): ");
    io::stdout().flush()?;
    parse_choice(menu::read_choice()?.as_deref(), shown)
}

fn parse_choice(answer: Option<&str>, shown: usize) -> io::Result<Option<usize>> {
    match answer.map(str::trim) {
        None | Some("") => Ok(None),
        Some(answer) => match answer.parse::<usize>() {
            Ok(number) if (1..=shown).contains(&number) => Ok(Some(number - 1)),
            _ => Err(io::Error::other(format!(
                "Choose 1–{shown}; nothing resumed (got {})",
                safe(answer)
            ))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn keys_move_wrap_and_page_within_the_list() {
        assert_eq!(action(key(KeyCode::Down)), Action::Move(1));
        assert_eq!(action(key(KeyCode::Enter)), Action::Accept);
        assert_eq!(action(key(KeyCode::Esc)), Action::Cancel);
        assert_eq!(
            action(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Cancel
        );
        assert_eq!(step(0, -1, 5), 4);
        assert_eq!(step(4, 1, 5), 0);
        assert_eq!(step(2, PAGE as isize, 5), 4);
        assert_eq!(step(2, -(PAGE as isize), 5), 0);
        assert_eq!(step(3, isize::MIN, 5), 0);
        assert_eq!(step(1, isize::MAX, 5), 4);
    }

    #[test]
    fn the_numbered_prompt_takes_a_listed_number_or_nothing() {
        assert_eq!(parse_choice(Some(" 2 "), 3).unwrap(), Some(1));
        assert_eq!(parse_choice(Some(""), 3).unwrap(), None);
        assert_eq!(parse_choice(None, 3).unwrap(), None);
        assert!(parse_choice(Some("4"), 3).is_err());
        assert!(parse_choice(Some("x"), 3).is_err());
    }

    #[test]
    fn rows_show_a_title_even_when_the_chat_has_none() {
        let session = Session {
            id: "5e20a117-0000".into(),
            title: "  ".into(),
            profile: "local".into(),
            workspace: "/work".into(),
            updated_at: "2026-12-11 05:31:05".into(),
        };
        assert_eq!(title(&session), "(untitled)");
        assert_eq!(updated(&session), "2026-12-11 05:31");
        assert_eq!(detail(&session), "5e20a117 · local · /work");
    }
}
