//! The `builder resume` chooser: which saved chat to reopen, in a menu with
//! `/` fuzzy filtering or, for `--plain` terminals, a numbered prompt.
use super::{
    fuzzy::fuzzy_score,
    menu::{self, Row, Screen, Value, View},
};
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
    let _screen = Screen::enter()?;
    let mut query = String::new();
    let mut filter_mode = false;
    let mut filtered = filter_sessions(sessions, "");
    let mut selected = 0usize;
    let mut scroll = 0usize;

    loop {
        let rows = build_rows(sessions, &filtered, &query);
        let subtitle = if !query.trim().is_empty() {
            format!(
                "/{} · {}/{} saved chats",
                safe(query.trim()),
                filtered.len(),
                sessions.len()
            )
        } else {
            format!(
                "{} saved chat{}",
                sessions.len(),
                if sessions.len() == 1 { "" } else { "s" }
            )
        };
        let note = match filtered.get(selected) {
            Some(&idx) if filter_mode => {
                format!("Filter: /{}  ·  {}", safe(&query), detail(&sessions[idx]))
            }
            Some(&idx) => detail(&sessions[idx]),
            None => format!(
                "Filter: /{}  ·  No matching chats (Esc clears filter)",
                safe(&query)
            ),
        };
        let hint = if filter_mode {
            "type to filter · ↑↓ choose · enter resume · esc clear filter"
        } else {
            "↑↓ choose · / filter · pgup/pgdn page · enter resume · esc cancel"
        };
        menu::draw(
            &View {
                title: "Resume a chat",
                subtitle: &subtitle,
                note: &note,
                alert: false,
                hint,
                rows: &rows,
                selected: selected.min(rows.len().saturating_sub(1)),
            },
            &mut scroll,
        )?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if filter_mode {
            match filter_action(key) {
                FilterAction::Char(c) => {
                    query.push(c);
                    filtered = filter_sessions(sessions, &query);
                    selected = 0;
                    scroll = 0;
                }
                FilterAction::Backspace => {
                    query.pop();
                    filtered = filter_sessions(sessions, &query);
                    selected = 0;
                    scroll = 0;
                }
                FilterAction::ClearQuery => {
                    query.clear();
                    filtered = filter_sessions(sessions, &query);
                    selected = 0;
                    scroll = 0;
                }
                FilterAction::ExitFilter => {
                    filter_mode = false;
                    query.clear();
                    filtered = filter_sessions(sessions, "");
                    selected = 0;
                    scroll = 0;
                }
                FilterAction::Move(delta) if !filtered.is_empty() => {
                    selected = step(selected, delta, filtered.len());
                }
                FilterAction::Accept => {
                    if let Some(&idx) = filtered.get(selected) {
                        return Ok(Some(idx));
                    }
                }
                FilterAction::Cancel => return Ok(None),
                FilterAction::Move(_) | FilterAction::None => {}
            }
            continue;
        }
        match action(key) {
            Action::StartFilter => {
                filter_mode = true;
            }
            Action::Move(delta) if !filtered.is_empty() => {
                selected = step(selected, delta, filtered.len());
            }
            Action::Accept => {
                if let Some(&idx) = filtered.get(selected) {
                    return Ok(Some(idx));
                }
            }
            Action::Cancel => return Ok(None),
            Action::Move(_) | Action::None => {}
        }
    }
}

fn build_rows(sessions: &[Session], filtered: &[usize], query: &str) -> Vec<Row> {
    if filtered.is_empty() {
        return vec![menu::item(
            format!("No saved chats match \"{}\"", safe(query.trim())),
            Value::Text("esc to clear".into()),
        )];
    }
    filtered
        .iter()
        .map(|&idx| {
            let session = &sessions[idx];
            menu::item(title(session), Value::Text(updated(session)))
        })
        .collect()
}

/// Fuzzy-filter `sessions` against `query`, matching title, short ID, profile,
/// and workspace path. Preserves recency order when `query` is blank.
fn filter_sessions(sessions: &[Session], query: &str) -> Vec<usize> {
    let q = query.trim();
    if q.is_empty() {
        return (0..sessions.len()).collect();
    }
    let mut ranked: Vec<(i32, usize)> = sessions
        .iter()
        .enumerate()
        .filter_map(|(idx, session)| {
            let title_text = title(session);
            let ws = session.workspace.display().to_string();
            let combined = format!(
                "{title_text} {} {} {ws}",
                session.id.chars().take(8).collect::<String>(),
                session.profile
            );
            let mut best = fuzzy_score(q, &title_text).map(|s| s + 25);
            for field in [
                session.id.as_str(),
                session.profile.as_str(),
                ws.as_str(),
                combined.as_str(),
            ] {
                if let Some(score) = fuzzy_score(q, field) {
                    best = Some(best.map_or(score, |prev| prev.max(score)));
                }
            }
            best.map(|score| (score, idx))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, idx)| idx).collect()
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
    StartFilter,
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
        KeyCode::Char('/') => Action::StartFilter,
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

#[derive(Debug, PartialEq, Eq)]
enum FilterAction {
    Char(char),
    Backspace,
    ClearQuery,
    ExitFilter,
    Move(isize),
    Accept,
    Cancel,
    None,
}

fn filter_action(key: KeyEvent) -> FilterAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if ctrl {
        return match key.code {
            KeyCode::Char('c' | 'd') => FilterAction::Cancel,
            KeyCode::Char('u') => FilterAction::ClearQuery,
            KeyCode::Char('p') => FilterAction::Move(-1),
            KeyCode::Char('n') => FilterAction::Move(1),
            _ => FilterAction::None,
        };
    }
    match key.code {
        KeyCode::Esc => FilterAction::ExitFilter,
        KeyCode::Enter => FilterAction::Accept,
        KeyCode::Up => FilterAction::Move(-1),
        KeyCode::Down | KeyCode::Tab => FilterAction::Move(1),
        KeyCode::PageUp => FilterAction::Move(-(PAGE as isize)),
        KeyCode::PageDown => FilterAction::Move(PAGE as isize),
        KeyCode::Backspace => FilterAction::Backspace,
        KeyCode::Char(c) if !alt => FilterAction::Char(c),
        _ => FilterAction::None,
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
            "    … {} older; run buildog sessions, then buildog resume ID",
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
        assert_eq!(action(key(KeyCode::Char('/'))), Action::StartFilter);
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
    fn fuzzy_filtering_matches_title_id_profile_and_workspace() {
        let sessions = vec![
            Session {
                id: "aaaa1111-0000".into(),
                title: "Refactor terminal composer".into(),
                profile: "local".into(),
                workspace: "/work/builder".into(),
                updated_at: "2026-12-11 05:31:05".into(),
            },
            Session {
                id: "bbbb2222-0000".into(),
                title: "Debug auth middleware".into(),
                profile: "cloud".into(),
                workspace: "/work/api".into(),
                updated_at: "2026-12-11 04:00:00".into(),
            },
        ];
        assert_eq!(filter_sessions(&sessions, ""), vec![0, 1]);
        assert_eq!(filter_sessions(&sessions, "tcomp"), vec![0]);
        assert_eq!(filter_sessions(&sessions, "bbbb"), vec![1]);
        assert_eq!(filter_sessions(&sessions, "cloud").first(), Some(&1));
        assert!(filter_sessions(&sessions, "nonexistent").is_empty());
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
