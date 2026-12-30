//! The `/memory` chooser and the full-screen memory manager.
//!
//! The chooser only reports which action the user picked; enabling a backend,
//! downloading a model and saving configuration stay in the app, so a long
//! setup runs with the menu closed and normal progress output visible. The
//! manager reads and changes notes only through [`Memories`], so it never
//! touches storage and follows the same rules as `builder memory`.
//!
//! [`chooser`] is the menu, [`state`] the manager's state and keys, [`render`]
//! its frames; the raw-terminal and plain event loops are here.
mod chooser;
mod render;
mod state;

pub use chooser::{Choice, Setting, choose, choose_with_counts};

use super::menu::{self, Screen};
use crate::terminal::tui::markdown_lines::{ansi_to_ratatui_line, rcolor};
use crate::terminal::tui::render::{
    fill_rect_bg,
    modals::{centered_rect, paint_modal_shadow},
};
use crate::terminal::ui::{safe, theme};
use builder_app::memory::ops::Memories;
use builder_config::MemorySettings;
use crossterm::{
    event::{self, Event, KeyEventKind},
    terminal,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style as RStyle;
use ratatui::widgets::{Paragraph, Widget};
use render::{render_manager, render_plain_view};
use state::{ManagerState, ToastKind};
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;

/// Run the manager until the user leaves it.
pub fn manage(notes: &mut dyn Memories, settings: &MemorySettings, plain: bool) -> io::Result<()> {
    let mut state = ManagerState::load(notes, settings).map_err(io::Error::other)?;
    if plain {
        return plain_manage(&mut state, notes);
    }
    let _screen = Screen::enter()?;
    loop {
        let (columns, rows) = terminal::size()?;
        state.fit(rows.saturating_sub(4).max(8));
        let paint = |area: Rect, buf: &mut Buffer, active_theme: theme::Theme, styled: bool| {
            let surfaces = active_theme.surfaces();
            let modal_bg = rcolor(surfaces.card_bg, active_theme);
            let primary_fg = rcolor(surfaces.text_primary, active_theme);
            let base = if styled {
                RStyle::default().fg(primary_fg).bg(modal_bg)
            } else {
                RStyle::default()
            };
            let lines = render_manager(&state, area.width, area.height.saturating_sub(2).max(8));
            let content_w = lines
                .iter()
                .map(|l| console::strip_ansi_codes(l).width())
                .max()
                .unwrap_or(40)
                .clamp(40, usize::from(area.width).saturating_sub(4))
                as u16;
            let modal_h = (lines.len() as u16)
                .min(area.height.saturating_sub(2))
                .max(6);
            let rect = centered_rect(area, content_w, modal_h);
            if styled {
                paint_modal_shadow(buf, rect, area, active_theme);
                fill_rect_bg(buf, rect, modal_bg);
            }
            for (idx, raw) in lines.iter().take(usize::from(rect.height)).enumerate() {
                let parsed = ansi_to_ratatui_line(raw, base, styled);
                Paragraph::new(parsed)
                    .render(Rect::new(rect.x, rect.y + idx as u16, rect.width, 1), buf);
            }
            None
        };

        if crate::terminal::tui::is_active() {
            crate::terminal::tui::render_overlay(paint)?;
        } else {
            let area = Rect::new(0, 0, columns.max(20), rows.max(8));
            let mut buf = Buffer::empty(area);
            let active_theme = theme::current();
            let styled = console::colors_enabled();
            menu::paint_standalone_backdrop(area, &mut buf, active_theme, styled);
            let body = if area.height >= 12 {
                Rect::new(0, 2, area.width, area.height.saturating_sub(2))
            } else {
                area
            };
            paint(body, &mut buf, active_theme, styled);
            menu::flush_standalone_buffer(&buf, None, styled)?;
        }

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if state.handle_key(key, notes) {
            return Ok(());
        }
    }
}

fn plain_manage(state: &mut ManagerState, notes: &mut dyn Memories) -> io::Result<()> {
    let prompt = |text: &str| -> io::Result<Option<String>> {
        print!("{text}");
        io::stdout().flush()?;
        menu::read_choice()
    };
    loop {
        print!("{}", render_plain_view(state));
        state.toast = None;
        let Some(line) = prompt(
            "Command (tab=scope, /query, p N=pin, a=add, d N=forget, c=consolidate, q=exit): ",
        )?
        else {
            return Ok(());
        };
        let command = line.trim();
        let number = |rest: &str, state: &mut ManagerState| -> bool {
            match rest.trim().parse::<usize>() {
                Ok(n) if (1..=state.visible().len()).contains(&n) => {
                    state.selected = n - 1;
                    true
                }
                _ => {
                    state.toast = Some((ToastKind::Warning, "Invalid memory number".into()));
                    false
                }
            }
        };
        match command {
            "" | "q" | "quit" => return Ok(()),
            "tab" | "scope" => {
                state.scope_filter = state.scope_filter.next();
                state.selected = 0;
            }
            "c" | "consolidate" => state.consolidate(notes),
            "a" | "add" => {
                let Some(name) = prompt("New @user key: ")? else {
                    return Ok(());
                };
                let Some(text) = prompt("Preference text: ")? else {
                    return Ok(());
                };
                if name.trim().is_empty() || text.trim().is_empty() {
                    state.toast = Some((ToastKind::Info, "Add cancelled".into()));
                } else {
                    state.save_preference(notes, name.trim(), text.trim());
                }
            }
            _ if command.starts_with('/') => {
                state.search_query = command[1..].trim().to_owned();
                state.selected = 0;
            }
            _ => {
                if let Some(rest) = command.strip_prefix("p ") {
                    if number(rest, state) {
                        state.toggle_pin(notes);
                    }
                } else if let Some(rest) = command.strip_prefix("d ") {
                    if number(rest, state)
                        && let Some(entry) = state.selected_entry().cloned()
                    {
                        let answer = prompt(&format!(
                            "Press y to forget '{}': ",
                            safe(&entry.memory.key)
                        ))?;
                        if answer.is_some_and(|a| a.eq_ignore_ascii_case("y")) {
                            state.forget(notes, entry.scope, &entry.memory.key);
                        } else {
                            state.toast = Some((ToastKind::Info, "Forget cancelled".into()));
                        }
                    }
                } else {
                    state.toast = Some((
                        ToastKind::Warning,
                        format!("Unknown command '{}'", safe(command)),
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::state::{InputMode, ScopeFilter};
    use super::*;
    use builder_app::memory::ConsolidationReport;
    use builder_app::memory::ops::{Entry, KEY_LIMIT, MemoryError, Scope, TEXT_LIMIT};
    use builder_core::domain::memory::{Evidence, EvidenceKind, Memory, MemoryKind, digest};
    use console::measure_text_width;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::cell::Cell;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(state: &mut ManagerState, notes: &mut dyn Memories, text: &str) {
        for c in text.chars() {
            state.handle_key(key(KeyCode::Char(c)), notes);
        }
    }

    fn finding(name: &str, text: &str, evidence: Vec<Evidence>, stored: f32) -> Memory {
        Memory {
            key: name.into(),
            revision: 1,
            kind: MemoryKind::Finding,
            text: text.into(),
            evidence,
            origin_session: "a1b2c3d4e5f6".into(),
            origin_seq: 1,
            created_at: "2026-12-09T20:00:00Z".into(),
            pinned: false,
            confidence: Some(stored),
            last_verified_at: None,
        }
    }

    fn evidence(kind: EvidenceKind, path: &str) -> Evidence {
        Evidence {
            session: "a1b2c3d4e5f6".into(),
            seq: 1,
            call_id: "c".into(),
            path: path.into(),
            hash: digest(b"x"),
            kind,
        }
    }

    /// An in-memory [`Memories`]; `decayed` is the confidence it reports.
    struct Mock {
        records: Vec<Entry>,
        fail_list: Cell<bool>,
        fail_list_after_write: bool,
    }

    impl Mock {
        fn fixture() -> Self {
            let entry = |scope, memory: Memory, confidence| Entry {
                scope,
                memory,
                confidence,
            };
            Self {
                records: vec![
                    entry(
                        Scope::Project,
                        finding(
                            "rate_constant",
                            "rates.rs returns 0.5 for the default drop rate",
                            vec![evidence(EvidenceKind::FileRead, "rates.rs")],
                            0.9,
                        ),
                        0.9,
                    ),
                    entry(
                        Scope::Project,
                        finding(
                            "procedure_cargo",
                            "Always pass --workspace when running cargo test",
                            vec![evidence(EvidenceKind::ShellResolution, "@shell")],
                            0.85,
                        ),
                        0.4,
                    ),
                    entry(
                        Scope::User,
                        Memory {
                            key: "indent_style".into(),
                            kind: MemoryKind::Preference,
                            pinned: true,
                            evidence: vec![],
                            origin_session: String::new(),
                            ..finding("indent_style", "Prefer four spaces", vec![], 1.0)
                        },
                        1.0,
                    ),
                ],
                fail_list: Cell::new(false),
                fail_list_after_write: false,
            }
        }

        fn position(&self, scope: Scope, name: &str) -> Result<usize, MemoryError> {
            self.records
                .iter()
                .position(|e| e.scope == scope && e.memory.key == name)
                .ok_or(MemoryError::NotFound {
                    scope,
                    key: name.into(),
                })
        }

        fn wrote(&mut self) {
            if self.fail_list_after_write {
                self.fail_list.set(true);
            }
        }
    }

    impl Memories for Mock {
        fn list(&self, scope: Scope) -> Result<Vec<Entry>, MemoryError> {
            if self.fail_list.get() {
                return Err(MemoryError::Store(anyhow::anyhow!("disk went away")));
            }
            Ok(self
                .records
                .iter()
                .filter(|e| e.scope == scope)
                .cloned()
                .collect())
        }

        fn get(&self, scope: Scope, name: &str, _: Option<i64>) -> Result<Entry, MemoryError> {
            Ok(self.records[self.position(scope, name)?].clone())
        }

        fn remember(&mut self, name: &str, text: &str) -> Result<Memory, MemoryError> {
            if name.len() > KEY_LIMIT || text.len() > TEXT_LIMIT {
                return Err(MemoryError::TooLong {
                    field: "text",
                    limit: TEXT_LIMIT,
                });
            }
            self.wrote();
            let memory = Memory {
                key: name.into(),
                kind: MemoryKind::Preference,
                pinned: true,
                origin_session: String::new(),
                ..finding(name, text, vec![], 1.0)
            };
            self.records.push(Entry {
                scope: Scope::User,
                memory: memory.clone(),
                confidence: 1.0,
            });
            Ok(memory)
        }

        fn set_pinned(
            &mut self,
            scope: Scope,
            name: &str,
            pinned: bool,
        ) -> Result<Memory, MemoryError> {
            let index = self.position(scope, name)?;
            self.records[index].memory.pinned = pinned;
            self.records[index].memory.revision += 1;
            let memory = self.records[index].memory.clone();
            self.wrote();
            Ok(memory)
        }

        fn forget(&mut self, scope: Scope, name: &str) -> Result<Memory, MemoryError> {
            let index = self.position(scope, name)?;
            self.wrote();
            Ok(self.records.remove(index).memory)
        }

        fn consolidate(&mut self) -> Result<ConsolidationReport, MemoryError> {
            let before = self.records.len();
            self.records.retain(|e| e.memory.key != "procedure_cargo");
            self.wrote();
            Ok(ConsolidationReport {
                scanned: before,
                pruned_stale: before - self.records.len(),
                ..Default::default()
            })
        }
    }

    fn loaded(notes: &Mock) -> ManagerState {
        ManagerState::load(notes, &MemorySettings::default()).unwrap()
    }

    /// `count` project notes named `note_00`, `note_01`, ..., none pinned.
    fn crowded(count: usize) -> Mock {
        let mut notes = Mock::fixture();
        notes.records = (0..count)
            .map(|index| Entry {
                scope: Scope::Project,
                memory: finding(&format!("note_{index:02}"), "a fact", vec![], 0.9),
                confidence: 0.9,
            })
            .collect();
        notes
    }

    /// A manager over `notes` on a 24-row screen, which shows 11 list rows.
    fn on_screen(notes: &Mock) -> ManagerState {
        let mut state = loaded(notes);
        state.fit(24);
        assert_eq!(state.window, 11);
        state
    }

    fn press(state: &mut ManagerState, notes: &mut Mock, code: KeyCode, times: usize) {
        for _ in 0..times {
            state.handle_key(key(code), notes);
        }
    }

    fn drawn(state: &ManagerState) -> String {
        drawn_at(state, 24)
    }

    fn drawn_at(state: &ManagerState, rows: u16) -> String {
        console::strip_ansi_codes(&render_manager(state, 100, rows).join("\n")).into_owned()
    }

    #[test]
    fn the_selection_scrolls_with_one_row_of_margin_and_stops_at_the_edges() {
        let mut notes = crowded(30);
        let mut state = on_screen(&notes);
        assert_eq!((state.selected, state.scroll), (0, 0));

        press(&mut state, &mut notes, KeyCode::Up, 3);
        assert_eq!(
            (state.selected, state.scroll),
            (0, 0),
            "no row before the first"
        );

        // Rows 0..=10 show, so row 9 is the last the margin leaves in place.
        press(&mut state, &mut notes, KeyCode::Down, 9);
        assert_eq!((state.selected, state.scroll), (9, 0));
        press(&mut state, &mut notes, KeyCode::Down, 1);
        assert_eq!((state.selected, state.scroll), (10, 1));

        press(&mut state, &mut notes, KeyCode::Down, 100);
        assert_eq!(
            (state.selected, state.scroll),
            (29, 19),
            "no row after the last"
        );
        let frame = drawn(&state);
        assert!(
            frame.contains("note_29") && !frame.contains("note_00"),
            "{frame}"
        );

        press(&mut state, &mut notes, KeyCode::Up, 100);
        assert_eq!((state.selected, state.scroll), (0, 0));
        press(&mut state, &mut notes, KeyCode::End, 1);
        assert_eq!((state.selected, state.scroll), (29, 19));
        press(&mut state, &mut notes, KeyCode::Home, 1);
        assert_eq!((state.selected, state.scroll), (0, 0));
    }

    #[test]
    fn drawing_changes_nothing_and_a_resize_rescrolls_the_list() {
        let mut notes = crowded(30);
        let mut state = on_screen(&notes);
        press(&mut state, &mut notes, KeyCode::End, 1);
        let before = (state.selected, state.scroll);

        for rows in [14, 24, 60] {
            drawn_at(&state, rows);
        }
        assert_eq!((state.selected, state.scroll), before);

        // A taller screen shows more rows, so the list scrolls back to fill it.
        state.fit(40);
        assert_eq!(state.window, 27);
        assert_eq!((state.selected, state.scroll), (29, 3));
        state.fit(14);
        assert_eq!(state.window, 3);
        assert_eq!((state.selected, state.scroll), (29, 27));
    }

    #[test]
    fn filtering_returns_to_the_first_match_with_the_list_unscrolled() {
        let mut notes = crowded(30);
        let mut state = on_screen(&notes);
        press(&mut state, &mut notes, KeyCode::End, 1);
        assert_eq!((state.selected, state.scroll), (29, 19));

        state.handle_key(key(KeyCode::Char('/')), &mut notes);
        type_text(&mut state, &mut notes, "NOTE_2");
        assert_eq!(state.visible().len(), 10, "matching ignores case");
        assert_eq!((state.selected, state.scroll), (0, 0));
        assert_eq!(state.selected_entry().unwrap().memory.key, "note_20");

        press(&mut state, &mut notes, KeyCode::Down, 100);
        assert_eq!(
            (state.selected, state.scroll),
            (9, 0),
            "10 matches fit the window"
        );
        type_text(&mut state, &mut notes, "x");
        assert!(state.visible().is_empty());
        assert_eq!((state.selected, state.scroll), (0, 0));
        assert!(state.selected_entry().is_none());
        let frame = drawn(&state);
        assert!(frame.contains("No memories match"), "{frame}");

        state.handle_key(key(KeyCode::Esc), &mut notes);
        assert_eq!(state.visible().len(), 30);
        assert_eq!((state.selected, state.scroll), (0, 0));
    }

    #[test]
    fn forgetting_keeps_the_selection_on_a_note_and_the_list_filled() {
        let mut notes = crowded(30);
        let mut state = on_screen(&notes);
        press(&mut state, &mut notes, KeyCode::End, 1);

        press(&mut state, &mut notes, KeyCode::Char('d'), 1);
        press(&mut state, &mut notes, KeyCode::Char('y'), 1);
        assert_eq!(state.counts(), (29, 0));
        assert_eq!(state.selected_entry().unwrap().memory.key, "note_28");
        assert_eq!((state.selected, state.scroll), (28, 18));
        assert!(
            drawn(&state).contains("note_28"),
            "the last note is on screen"
        );

        // A note in the middle: the one after it takes its place.
        press(&mut state, &mut notes, KeyCode::Home, 1);
        press(&mut state, &mut notes, KeyCode::Down, 4);
        press(&mut state, &mut notes, KeyCode::Char('d'), 1);
        press(&mut state, &mut notes, KeyCode::Char('y'), 1);
        assert_eq!(state.selected_entry().unwrap().memory.key, "note_05");
        assert_eq!((state.selected, state.scroll), (4, 0));

        // A forgotten note is no longer found by the filter.
        state.handle_key(key(KeyCode::Char('/')), &mut notes);
        type_text(&mut state, &mut notes, "note_04");
        assert!(state.visible().is_empty());
    }

    #[test]
    fn forgetting_every_note_leaves_an_empty_list_at_the_top() {
        let mut notes = Mock::fixture();
        let mut state = on_screen(&notes);
        press(&mut state, &mut notes, KeyCode::End, 1);
        for _ in 0..3 {
            press(&mut state, &mut notes, KeyCode::Char('d'), 1);
            press(&mut state, &mut notes, KeyCode::Char('y'), 1);
        }
        assert_eq!(state.counts(), (0, 0));
        assert!(state.selected_entry().is_none());
        assert_eq!((state.selected, state.scroll), (0, 0));
        let frame = drawn(&state);
        assert!(frame.contains("No memories stored yet"), "{frame}");
    }

    #[test]
    fn navigation_scope_tabs_and_filtering_use_stored_facts() {
        let mut notes = Mock::fixture();
        let mut state = loaded(&notes);
        assert_eq!(state.counts(), (2, 1));
        assert_eq!(
            state.selected_entry().unwrap().memory.key,
            "indent_style",
            "pinned first"
        );

        state.handle_key(key(KeyCode::Char('j')), &mut notes);
        assert_eq!(state.selected, 1);
        state.handle_key(key(KeyCode::Char('k')), &mut notes);
        assert_eq!(state.selected, 0);

        state.handle_key(key(KeyCode::Tab), &mut notes);
        assert_eq!(state.scope_filter, ScopeFilter::Project);
        assert_eq!(state.visible().len(), 2);
        state.handle_key(key(KeyCode::Tab), &mut notes);
        assert_eq!(state.visible().len(), 1);
        state.handle_key(key(KeyCode::Tab), &mut notes);
        assert_eq!(state.visible().len(), 3);

        // The filter matches the evidence kind, which is stored, and not a
        // label guessed from the key.
        state.handle_key(key(KeyCode::Char('/')), &mut notes);
        type_text(&mut state, &mut notes, "command");
        assert_eq!(state.visible().len(), 1);
        assert_eq!(
            state.selected_entry().unwrap().memory.key,
            "procedure_cargo"
        );
        state.handle_key(key(KeyCode::Enter), &mut notes);
        state.handle_key(key(KeyCode::Char('/')), &mut notes);
        state.handle_key(key(KeyCode::Esc), &mut notes);
        state.handle_key(key(KeyCode::Char('/')), &mut notes);
        type_text(&mut state, &mut notes, "proc");
        assert_eq!(state.visible().len(), 1, "the key still matches as text");
        state.handle_key(key(KeyCode::Esc), &mut notes);
        assert!(state.search_query.is_empty());

        assert!(state.handle_key(key(KeyCode::Char('q')), &mut notes));
        assert!(state.handle_key(key(KeyCode::Esc), &mut notes));
    }

    #[test]
    fn pin_add_forget_and_consolidate_go_through_the_operations_layer() {
        let mut notes = Mock::fixture();
        let mut state = loaded(&notes);

        state.handle_key(key(KeyCode::Tab), &mut notes);
        let target = state.selected_entry().unwrap().memory.key.clone();
        state.handle_key(key(KeyCode::Char('p')), &mut notes);
        assert!(state.selected_entry().unwrap().memory.pinned);
        assert_eq!(
            state.selected_entry().unwrap().memory.key,
            target,
            "selection follows the note"
        );
        assert!(matches!(&state.toast, Some((ToastKind::Success, m)) if m.contains("Pinned")));
        state.handle_key(key(KeyCode::Char('p')), &mut notes);
        assert!(!state.selected_entry().unwrap().memory.pinned);

        state.handle_key(key(KeyCode::Char('a')), &mut notes);
        type_text(&mut state, &mut notes, "commit_style");
        state.handle_key(key(KeyCode::Enter), &mut notes);
        type_text(&mut state, &mut notes, "Use conventional commits");
        state.handle_key(key(KeyCode::Enter), &mut notes);
        assert_eq!(state.mode, InputMode::Normal);
        assert_eq!(state.counts().1, 2);
        assert_eq!(
            state.scope_filter,
            ScopeFilter::All,
            "the new @user note is visible"
        );

        // Forget needs a y.
        state.selected = state
            .visible()
            .iter()
            .position(|&i| state.entries[i].memory.key == "rate_constant")
            .unwrap();
        state.handle_key(key(KeyCode::Char('d')), &mut notes);
        assert!(matches!(
            state.mode,
            InputMode::ConfirmForget {
                scope: Scope::Project,
                ..
            }
        ));
        state.handle_key(key(KeyCode::Char('n')), &mut notes);
        assert_eq!(state.counts().0, 2);
        state.handle_key(key(KeyCode::Char('d')), &mut notes);
        state.handle_key(key(KeyCode::Char('y')), &mut notes);
        assert_eq!(state.counts().0, 1);

        state.handle_key(key(KeyCode::Char('c')), &mut notes);
        assert_eq!(state.counts().0, 0);
        assert!(
            matches!(&state.toast, Some((ToastKind::Success, m)) if m.contains("Consolidated"))
        );
    }

    #[test]
    fn input_limits_count_bytes_so_a_wide_character_never_overshoots() {
        let mut notes = Mock::fixture();
        let mut state = loaded(&notes);
        state.handle_key(key(KeyCode::Char('a')), &mut notes);
        // 49 two-byte characters leave 2 bytes; a 3-byte character must not fit.
        type_text(&mut state, &mut notes, &"é".repeat(49));
        type_text(&mut state, &mut notes, "日");
        let InputMode::AddKey(buffer) = &state.mode else {
            panic!("{:?}", state.mode)
        };
        assert_eq!(buffer.len(), 98);
        type_text(&mut state, &mut notes, "ab");
        let InputMode::AddKey(buffer) = &state.mode else {
            panic!()
        };
        assert_eq!(buffer.len(), 100);
        type_text(&mut state, &mut notes, "c");
        let InputMode::AddKey(buffer) = &state.mode else {
            panic!()
        };
        assert_eq!(buffer.len(), 100, "stopped at the limit, not past it");

        state.handle_key(key(KeyCode::Enter), &mut notes);
        type_text(&mut state, &mut notes, &"日".repeat(600));
        let InputMode::AddText { text, .. } = &state.mode else {
            panic!()
        };
        assert_eq!(text.len(), 1599, "533 characters of 3 bytes");
        state.handle_key(key(KeyCode::Enter), &mut notes);
        assert_eq!(state.mode, InputMode::Normal, "the text fits, so it saves");
        assert!(matches!(&state.toast, Some((ToastKind::Success, _))));
    }

    #[test]
    fn a_failed_save_keeps_the_form_and_a_failed_reload_is_reported() {
        let mut notes = Mock::fixture();
        let mut state = loaded(&notes);
        state.handle_key(key(KeyCode::Char('a')), &mut notes);
        type_text(&mut state, &mut notes, "k");
        state.handle_key(key(KeyCode::Enter), &mut notes);
        type_text(&mut state, &mut notes, "   ");
        state.handle_key(key(KeyCode::Enter), &mut notes);
        assert!(matches!(&state.mode, InputMode::AddText { text, .. } if text == "   "));
        assert!(matches!(&state.toast, Some((ToastKind::Warning, _))));
        state.handle_key(key(KeyCode::Esc), &mut notes);

        // The write succeeds and the list then cannot be read.
        notes.fail_list_after_write = true;
        state.handle_key(key(KeyCode::Char('p')), &mut notes);
        let Some((ToastKind::Warning, message)) = &state.toast else {
            panic!("{:?}", state.toast)
        };
        assert!(
            message.contains("could not be reloaded") && message.contains("disk went away"),
            "{message}"
        );
        assert!(message.starts_with("Unpinned"), "{message}");
    }

    #[test]
    fn rows_show_stored_kind_pin_evidence_and_decayed_confidence_never_a_guessed_label() {
        let notes = Mock::fixture();
        let mut state = loaded(&notes);
        let text =
            console::strip_ansi_codes(&render_manager(&state, 100, 30).join("\n")).into_owned();
        for pill in ["PROC", "FACT", "PREF", "CONV", "PITF"] {
            assert!(!text.contains(pill), "{pill} is invented\n{text}");
        }
        assert!(text.contains("finding"), "{text}");
        assert!(text.contains("preference"), "{text}");
        // procedure_cargo stores 0.85 but has decayed to 40%: the shown value.
        let row = text
            .lines()
            .find(|l| l.contains("procedure_cargo"))
            .unwrap();
        assert!(row.contains("40%") && !row.contains("85%"), "{row}");
        assert!(text.contains("★"), "pinned note is marked\n{text}");

        state.selected = 2;
        let detail =
            console::strip_ansi_codes(&render_manager(&state, 100, 30).join("\n")).into_owned();
        assert!(
            detail.contains("finding · command"),
            "evidence kind from storage\n{detail}"
        );
    }

    #[test]
    fn stored_escape_sequences_are_neutralized_and_wide_text_fits_every_line() {
        let mut notes = Mock::fixture();
        notes.records[0].memory.key = "evil\x1b[2Jkey".into();
        notes.records[0].memory.text = "text\x1b]0;owned\x07 日本語のメモ".repeat(30);
        notes.records[1].memory.key = "全角のキー".repeat(8);
        for columns in [40u16, 64, 100] {
            let mut state = loaded(&notes);
            for selected in 0..3 {
                state.selected = selected;
                let lines = render_manager(&state, columns, 24);
                for line in &lines {
                    let bare = console::strip_ansi_codes(line);
                    assert!(!bare.contains('\x1b') && !bare.contains('\x07'), "{line:?}");
                    assert!(!line.contains("[2J"), "{line:?}");
                    assert!(
                        measure_text_width(line) <= columns as usize,
                        "{} cells > {columns}: {bare:?}",
                        measure_text_width(line)
                    );
                }
            }
        }
        let plain = render_plain_view(&loaded(&notes));
        assert!(
            !plain.contains('\x1b') && !plain.contains('\x07'),
            "{plain:?}"
        );
    }

    #[test]
    fn the_footer_follows_the_mode() {
        let mut notes = Mock::fixture();
        let mut state = loaded(&notes);
        let last = |state: &ManagerState| {
            let lines = render_manager(state, 100, 24);
            console::strip_ansi_codes(&lines[lines.len() - 2]).into_owned()
        };
        assert!(last(&state).contains("consolidate"));
        state.handle_key(key(KeyCode::Char('d')), &mut notes);
        assert!(last(&state).contains("Press y to forget"));
        state.handle_key(key(KeyCode::Char('n')), &mut notes);
        state.handle_key(key(KeyCode::Char('/')), &mut notes);
        assert!(last(&state).contains("/ Search"));
    }
}
