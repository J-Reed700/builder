//! The `/memory` chooser: which action the user picked, in a menu or, for
//! `--plain` terminals, a numbered prompt.
use super::super::menu::{self, Screen, Value, View};
use crate::terminal::ui::{memory as present, safe};
use builder_config::{EmbeddingBackend, MemorySettings};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::io::{self, Write};

/// A change to the memory settings.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Setting {
    Local,
    Lexical,
    Disabled,
}

/// What the chooser reports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    Setting(Setting),
    Browse,
    Consolidate,
}

const CHOICES: &[(Choice, &str, &str)] = &[
    (
        Choice::Setting(Setting::Local),
        "Local embeddings",
        "Semantic and keyword recall on this machine. One-time ~91 MB model download, then fully offline.",
    ),
    (
        Choice::Setting(Setting::Lexical),
        "Keyword-only memory",
        "Keyword recall with no embedding model. Nothing is downloaded and no vectors are stored.",
    ),
    (
        Choice::Setting(Setting::Disabled),
        "Memory off",
        "Stop recalling and recording findings. Stored records are retained and return if you re-enable memory.",
    ),
    (
        Choice::Browse,
        "Browse & manage memories",
        "Open the memory manager to inspect, filter, pin, add or forget notes.",
    ),
    (
        Choice::Consolidate,
        "Consolidate project notes",
        "Merge near-duplicate project notes and prune stale ones. Pinned notes are kept.",
    ),
];

/// The setting a configuration is already using, so the menu can mark it.
fn active(settings: &MemorySettings) -> Option<Setting> {
    if !settings.enabled {
        return Some(Setting::Disabled);
    }
    match settings.embedding_backend {
        EmbeddingBackend::Local => Some(Setting::Local),
        EmbeddingBackend::Lexical => Some(Setting::Lexical),
        EmbeddingBackend::Remote => None,
    }
}

fn summary(settings: &MemorySettings, counts: Option<(usize, usize)>) -> String {
    let base = format!("now: {}", present::backend_label(settings));
    match counts {
        Some((project, user)) => format!("{base} · {project} project · {user} @user"),
        None => base,
    }
}

/// Returns the chosen action, or `None` when the user cancelled.
pub fn choose(settings: &MemorySettings, plain: bool) -> io::Result<Option<Choice>> {
    choose_with_counts(settings, None, plain)
}

/// Like [`choose`], showing live `(project, @user)` note counts.
pub fn choose_with_counts(
    settings: &MemorySettings,
    counts: Option<(usize, usize)>,
    plain: bool,
) -> io::Result<Option<Choice>> {
    if plain {
        return plain_menu(settings, counts);
    }
    let current = active(settings).map(Choice::Setting);
    let rows: Vec<_> = CHOICES
        .iter()
        .map(|(choice, label, _)| {
            let value = if Some(*choice) == current {
                Value::Text("current".into())
            } else if *choice == Choice::Browse {
                counts.map_or(Value::Action, |(project, user)| {
                    Value::Number(format!("{} total", project + user))
                })
            } else {
                Value::Action
            };
            menu::item(*label, value)
        })
        .collect();
    let _screen = Screen::enter()?;
    let mut selected = current
        .and_then(|choice| {
            CHOICES
                .iter()
                .position(|(candidate, ..)| *candidate == choice)
        })
        .unwrap_or(0);
    let mut scroll = 0;
    let subtitle = summary(settings, counts);
    loop {
        menu::draw(
            &View {
                title: "Memory",
                subtitle: &subtitle,
                note: CHOICES[selected].2,
                alert: false,
                hint: "↑↓ choose · 1–5 jump · enter apply · esc cancel",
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
        match action(key, CHOICES.len()) {
            Action::Move(delta) => {
                selected = (selected + CHOICES.len()).saturating_add_signed(delta) % CHOICES.len()
            }
            Action::Jump(index) => selected = index,
            Action::Accept => return Ok(Some(CHOICES[selected].0)),
            Action::Cancel => return Ok(None),
            Action::None => {}
        }
    }
}

enum Action {
    Move(isize),
    Jump(usize),
    Accept,
    Cancel,
    None,
}

fn action(key: KeyEvent, len: usize) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd'))
    {
        return Action::Cancel;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => Action::Cancel,
        KeyCode::Up | KeyCode::Char('k') => Action::Move(-1),
        KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => Action::Move(1),
        KeyCode::Enter | KeyCode::Char(' ') => Action::Accept,
        // A digit jumps to that option; Enter still confirms it.
        KeyCode::Char(c) if c.is_ascii_digit() => match c.to_digit(10).unwrap_or(0) as usize {
            choice if (1..=len).contains(&choice) => Action::Jump(choice - 1),
            _ => Action::None,
        },
        _ => Action::None,
    }
}

fn plain_menu(
    settings: &MemorySettings,
    counts: Option<(usize, usize)>,
) -> io::Result<Option<Choice>> {
    println!("\nMemory settings · {}", summary(settings, counts));
    for (index, (choice, label, detail)) in CHOICES.iter().enumerate() {
        println!(
            "{}. {label}{}\n   {detail}",
            index + 1,
            if active(settings).map(Choice::Setting) == Some(*choice) {
                " (current)"
            } else {
                ""
            }
        );
    }
    print!("Choose 1–5 (Enter cancels): ");
    io::stdout().flush()?;
    match menu::read_choice()?.as_deref() {
        None | Some("") => Ok(None),
        Some(answer) => match answer.parse::<usize>() {
            Ok(number) if (1..=CHOICES.len()).contains(&number) => Ok(Some(CHOICES[number - 1].0)),
            _ => Err(io::Error::other(format!(
                "Choose 1–5; memory settings unchanged (got {})",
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
    fn the_chooser_reports_the_configured_setting_for_every_backend() {
        let mut settings = MemorySettings {
            enabled: true,
            ..MemorySettings::default()
        };
        settings.embedding_backend = EmbeddingBackend::Local;
        assert_eq!(active(&settings), Some(Setting::Local));
        assert_eq!(
            summary(&settings, Some((12, 4))),
            "now: local embeddings · 12 project · 4 @user"
        );
        settings.embedding_backend = EmbeddingBackend::Lexical;
        assert_eq!(active(&settings), Some(Setting::Lexical));
        settings.embedding_backend = EmbeddingBackend::Remote;
        assert_eq!(active(&settings), None);
        assert_eq!(summary(&settings, None), "now: remote embeddings");
        settings.enabled = false;
        assert_eq!(active(&settings), Some(Setting::Disabled));
    }

    #[test]
    fn digits_jump_to_an_option_and_arrows_wrap() {
        assert!(matches!(
            action(key(KeyCode::Char('2')), 5),
            Action::Jump(1)
        ));
        assert!(matches!(
            action(key(KeyCode::Char('5')), 5),
            Action::Jump(4)
        ));
        assert!(matches!(action(key(KeyCode::Char('9')), 5), Action::None));
        assert!(matches!(action(key(KeyCode::Up), 5), Action::Move(-1)));
        assert!(matches!(action(key(KeyCode::Esc), 5), Action::Cancel));
        assert!(matches!(action(key(KeyCode::Enter), 5), Action::Accept));
        assert!(matches!(
            action(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 5),
            Action::Cancel
        ));
        assert_eq!(CHOICES[3].0, Choice::Browse);
        assert_eq!(CHOICES[4].0, Choice::Consolidate);
    }
}
