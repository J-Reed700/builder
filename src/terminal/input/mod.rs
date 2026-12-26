//! Inline terminal composer: bracketed paste, bounded viewport, and event bursts.
//! No alternate screen: normal terminal scrollback and text selection remain.
pub mod buffer;
mod clipboard;
pub mod layout;
pub mod memory;
pub mod menu;
pub mod model;
pub mod model_settings;
pub mod pipeline;
pub mod review_panel;
pub mod routing;
mod screen;
pub mod sessions;
pub mod subagents;
pub mod tasks;

use crate::terminal::ui::{safe, theme};
use buffer::{Buffer, Draft};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use layout::Layout;
use screen::Screen;
use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};
use subagents::{AgentPanel, AgentRow, PanelAction};

/// Whether interactive terminal widgets should fall back to plain line I/O:
/// explicitly requested via `--plain`, running under `TERM=dumb`, or when
/// stdin or stdout is not attached to a terminal.
pub fn is_plain_terminal(plain_requested: bool) -> bool {
    is_plain_terminal_with(
        plain_requested,
        std::env::var("TERM").ok().as_deref(),
        io::stdin().is_terminal(),
        io::stdout().is_terminal(),
    )
}

fn is_plain_terminal_with(
    plain_requested: bool,
    term: Option<&str>,
    stdin_tty: bool,
    stdout_tty: bool,
) -> bool {
    plain_requested || term == Some("dumb") || !stdin_tty || !stdout_tty
}

/// What to tell the user about `text`, a line no command matched, when it was
/// meant as a command; `None` when it is a prompt. Its first word, a `/` and
/// letters, makes it an attempt when the word stands alone, names a command
/// (which, having matched nothing, was given arguments it does not take), or
/// is a typo away from one. A source comment, a path, prose about `/tmp` or a
/// multi-line paste is a prompt.
pub fn unknown_command(text: &str) -> Option<String> {
    use crate::presentation::command_table::{ALIASES, COMMANDS};
    if text.contains('\n') {
        return None;
    }
    // Split as the dispatch arms match, on a space.
    let (word, rest) = text.split_once(' ').unwrap_or((text, ""));
    let name = word.strip_prefix('/')?;
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    // Commands are lowercase; only an exact-case known command reached here
    // with arguments it does not take. Wrong-case input (e.g. `/PLAN`) falls
    // through to `nearest` below for a "Did you mean /plan?" hint.
    if !name.chars().any(|c| c.is_ascii_uppercase())
        && let Some(command) = crate::terminal::ui::find_for_help(word)
    {
        let usage = if command.usage == command.name {
            format!("{word} takes no arguments")
        } else {
            format!("Usage: {}", command.usage)
        };
        return Some(format!("{usage} · {word} help shows its options."));
    }
    let alone = rest.trim().is_empty();
    // A word followed by more text needs a closer match, since it may be prose.
    let names = COMMANDS
        .iter()
        .map(|command| command.name)
        .chain(ALIASES.iter().map(|(alias, _)| *alias));
    match builder_tools::nearest(word, names, if alone { 2 } else { 1 }) {
        Some(near) => Some(format!("Unknown command {word}. Did you mean {near}?")),
        None if alone => Some(format!("Unknown command {word}. Type /help.")),
        None => None,
    }
}

pub enum Input {
    Submit(String),
    Exit,
    Interrupt,
    InspectSubagent(String),
    StopSubagent(String),
    SubagentCompleted,
    SubagentApproval,
}

/// Live background callbacks polled by [`Composer::read_interactive`] while
/// the user is at the prompt.
pub trait ComposerPoll {
    /// Finished lines of background work, each given once. The composer prints
    /// them above the draft: anything else writing to the terminal while it is
    /// up would land on the text being typed.
    fn notices(&mut self) -> Vec<String> {
        Vec::new()
    }
    fn status_update(&mut self) -> Option<String> {
        None
    }
    fn agent_rows(&mut self) -> Option<(u64, Vec<AgentRow>)> {
        None
    }
    fn has_pending_approval(&mut self) -> bool {
        false
    }
    fn has_pending_completion(&mut self) -> bool {
        false
    }
    fn background_foreground(&mut self) -> usize {
        0
    }
    /// Cancel running background work on Ctrl+C without clearing the user's
    /// draft. Returns `true` when active work was cancelled.
    fn cancel_background(&mut self) -> bool {
        false
    }
}

#[cfg(test)]
struct NoopPoll;
#[cfg(test)]
impl ComposerPoll for NoopPoll {}

struct StatusOnlyPoll<F>(F);
impl<F: FnMut() -> Option<String>> ComposerPoll for StatusOnlyPoll<F> {
    fn status_update(&mut self) -> Option<String> {
        (self.0)()
    }
}

enum Outcome {
    Continue,
    Clipboard,
    Submit,
    Exit,
    Interrupt,
    InspectSubagent(String),
    StopSubagent(String),
    BackgroundForeground,
}

#[derive(Default)]
pub struct Composer {
    buffer: Buffer,
    history: VecDeque<Draft>,
    history_index: Option<usize>,
    saved_draft: Draft,
    note: String,
    completion: usize,
    menu_dismissed: bool,
    history_bytes: usize,
    panel: AgentPanel,
}

impl Composer {
    /// Restore a saved prompt without submitting it. Keep ordinary prompts
    /// editable, and fold very large transcripts using the normal paste path.
    pub fn set_draft(&mut self, text: &str) -> io::Result<()> {
        let mut buffer = Buffer::default();
        buffer
            .insert(text, text.len() > 16 * 1024)
            .map_err(io::Error::other)?;
        self.buffer = buffer;
        self.history_index = None;
        Ok(())
    }
    pub fn read_plain(&mut self) -> io::Result<Input> {
        if !self.buffer.is_empty() {
            println!(
                "Restored draft (Enter resends it; type a replacement to edit):\n{}",
                safe(&self.buffer.content())
            );
        }
        print!("builder › ");
        io::stdout().flush()?;
        let mut text = String::new();
        if io::stdin().read_line(&mut text)? == 0 {
            return Ok(Input::Exit);
        }
        if text.ends_with('\n') {
            text.pop();
            if text.ends_with('\r') {
                text.pop();
            }
        }
        if text.is_empty() && !self.buffer.is_empty() {
            text = self.buffer.content();
        }
        self.buffer.restore(Draft::default());
        Ok(Input::Submit(text))
    }
    pub fn read(&mut self, status: &str) -> io::Result<Input> {
        self.read_with_status(status, || None)
    }
    /// Read a draft while allowing the caller to update the status line from
    /// background work. This is used by long-running context compaction so a
    /// user can keep composing the next message instead of waiting at a
    /// blocked prompt.
    pub fn read_with_status<F>(&mut self, status: &str, status_update: F) -> io::Result<Input>
    where
        F: FnMut() -> Option<String>,
    {
        self.read_interactive(status, &mut StatusOnlyPoll(status_update))
    }

    /// Read a draft while rendering the live subagent panel below the prompt,
    /// waking immediately on subagent permission prompts or background
    /// completion reports.
    pub fn read_interactive(
        &mut self,
        status: &str,
        poll: &mut dyn ComposerPoll,
    ) -> io::Result<Input> {
        let mut screen = Screen::enter()?;
        self.reset_interactive_state();
        let mut current_status = status.to_owned();
        let mut last_agent_version: Option<u64> = None;
        let mut last_tick = Instant::now();
        if let Some((ver, rows)) = poll.agent_rows() {
            last_agent_version = Some(ver);
            self.panel.update(rows);
        }
        self.draw_frame(&mut screen, &current_status, poll.has_pending_completion())?;
        loop {
            if let Some(wake) = self.pending_background_input(poll) {
                screen.clear()?;
                return Ok(wake);
            }
            if self.sync_background_state(
                &mut screen,
                poll,
                &mut current_status,
                &mut last_agent_version,
                &mut last_tick,
            )? {
                self.draw_frame(&mut screen, &current_status, poll.has_pending_completion())?;
            }
            // Poll briefly so a background operation can refresh the status
            // line or subagent panel even when the user has not pressed a key.
            if !event::poll(Duration::from_millis(80))? {
                continue;
            }
            let outcome = self.drain_input_burst(event::read()?, screen.content_width, poll)?;
            match outcome {
                Outcome::Clipboard => {
                    self.read_clipboard_into_draft(&mut screen, &current_status, poll)?;
                }
                Outcome::BackgroundForeground => {
                    let moved = poll.background_foreground();
                    if moved > 0 {
                        self.note = format!("Moved {moved} subagent(s) to background");
                    }
                    self.draw_frame(&mut screen, &current_status, poll.has_pending_completion())?;
                }
                Outcome::InspectSubagent(session_id) => {
                    screen.clear()?;
                    return Ok(Input::InspectSubagent(session_id));
                }
                Outcome::StopSubagent(call_id) => {
                    screen.clear()?;
                    return Ok(Input::StopSubagent(call_id));
                }
                Outcome::Submit => {
                    if self.buffer.content().trim().is_empty() {
                        continue;
                    }
                    return Ok(Input::Submit(self.finalize_submission(screen)?));
                }
                Outcome::Exit => {
                    screen.clear()?;
                    return Ok(Input::Exit);
                }
                Outcome::Interrupt => {
                    screen.clear()?;
                    return Ok(Input::Interrupt);
                }
                Outcome::Continue => {
                    self.draw_frame(&mut screen, &current_status, poll.has_pending_completion())?;
                }
            }
        }
    }

    fn reset_interactive_state(&mut self) {
        self.note.clear();
        self.history_index = None;
        self.menu_dismissed = false;
        self.completion = 0;
        self.panel.focused = false;
    }

    fn interactive_hint(&self, pending_reports: bool) -> String {
        if self.panel.focused {
            "↑/↓ select agent · enter open transcript · x stop · esc back to prompt".to_owned()
        } else if pending_reports && !self.buffer.is_empty() {
            format!("{} · subagent report ready", self.hint())
        } else if self.panel.is_visible() {
            format!("{} · ↓ agents · /tasks", self.hint())
        } else {
            self.hint()
        }
    }

    fn draw_frame(
        &self,
        screen: &mut Screen,
        status: &str,
        pending_reports: bool,
    ) -> io::Result<()> {
        let panel_width = screen.width.saturating_sub(4) as usize;
        let panel_lines = self.panel.render_lines(panel_width, 6);
        let hint = self.interactive_hint(pending_reports);
        screen.draw(
            &self.buffer,
            status,
            &hint,
            &self.menu(),
            &panel_lines,
            self.panel.focused,
        )
    }

    fn pending_background_input(&self, poll: &mut dyn ComposerPoll) -> Option<Input> {
        if poll.has_pending_approval() {
            return Some(Input::SubagentApproval);
        }
        if poll.has_pending_completion() && self.buffer.is_empty() && !self.panel.focused {
            return Some(Input::SubagentCompleted);
        }
        None
    }

    fn sync_background_state(
        &mut self,
        screen: &mut Screen,
        poll: &mut dyn ComposerPoll,
        current_status: &mut String,
        last_agent_version: &mut Option<u64>,
        last_tick: &mut Instant,
    ) -> io::Result<bool> {
        let notices = poll.notices();
        let mut dirty = !notices.is_empty();
        if dirty {
            screen.print_above(&notices)?;
        }
        if let Some(updated) = poll.status_update()
            && updated != *current_status
        {
            *current_status = updated;
            dirty = true;
        }
        if let Some((ver, rows)) = poll.agent_rows() {
            let active_tick = rows.iter().any(|r| {
                matches!(
                    r.status,
                    subagents::AgentRowStatus::Running | subagents::AgentRowStatus::WaitingApproval
                )
            }) && last_tick.elapsed() >= Duration::from_secs(1);
            if *last_agent_version != Some(ver) || active_tick {
                *last_agent_version = Some(ver);
                *last_tick = Instant::now();
                self.panel.update(rows);
                dirty = true;
            }
        }
        Ok(dirty)
    }

    fn drain_input_burst(
        &mut self,
        first: Event,
        width: usize,
        poll: &mut dyn ComposerPoll,
    ) -> io::Result<Outcome> {
        let start = Instant::now();
        let mut outcome = self.handle_with(first, width, poll);
        // Drain an input burst within one frame, avoiding a full repaint per
        // keystroke. A bracketed paste is one insertion and one repaint.
        while matches!(outcome, Outcome::Continue)
            && start.elapsed() < Duration::from_millis(8)
            && event::poll(Duration::ZERO)?
        {
            outcome = self.handle_with(event::read()?, width, poll);
        }
        Ok(outcome)
    }

    fn read_clipboard_into_draft(
        &mut self,
        screen: &mut Screen,
        status: &str,
        poll: &mut dyn ComposerPoll,
    ) -> io::Result<()> {
        self.note = "Reading clipboard directly…".into();
        self.draw_frame(screen, status, poll.has_pending_completion())?;
        match clipboard::read(buffer::MAX_INPUT_BYTES - self.buffer.draft.bytes) {
            Ok(text) if text.is_empty() => {
                self.note = "Clipboard is empty or contains no text".into();
            }
            Ok(text) => {
                self.handle_with(Event::Paste(text), screen.content_width, poll);
            }
            Err(error) => self.note = error.to_string(),
        }
        self.draw_frame(screen, status, poll.has_pending_completion())
    }

    fn finalize_submission(&mut self, mut screen: Screen) -> io::Result<String> {
        let text = self.buffer.content();
        screen.clear()?;
        let preview_width = screen.content_width;
        drop(screen);
        self.print_submitted_preview(&text, preview_width);
        self.remember();
        self.buffer.restore(Draft::default());
        Ok(text)
    }

    fn print_submitted_preview(&self, text: &str, preview_width: usize) {
        let label = if self.buffer.pastes() > 0 {
            format!(
                "{} · {} paste blocks",
                buffer::size(text.len()),
                self.buffer.pastes()
            )
        } else {
            String::new()
        };
        let visible = self
            .buffer
            .draft
            .atoms
            .iter()
            .map(|atom| atom.display())
            .collect::<String>();
        let preview = layout::wrap(&visible, preview_width);
        println!(
            "\n  {} {}",
            theme::accent("›"),
            theme::title(&if label.is_empty() {
                "You".into()
            } else {
                format!("You · {label}")
            })
        );
        for line in preview.iter().take(6) {
            println!("    {}", safe(line));
        }
        if preview.len() > 6 {
            println!(
                "    {}",
                theme::muted(&format!(
                    "… {} more lines · full prompt saved",
                    preview.len() - 6
                ))
            );
        }
    }

    fn remember(&mut self) {
        let draft = self.buffer.draft.clone();
        self.history_bytes += draft.bytes;
        self.history.push_back(draft);
        while self.history.len() > 100 || self.history_bytes > 16 * 1024 * 1024 {
            if let Some(old) = self.history.pop_front() {
                self.history_bytes -= old.bytes;
            }
        }
    }
    fn history(&mut self, previous: bool) {
        if previous {
            let index = match self.history_index {
                None => {
                    self.saved_draft = self.buffer.draft.clone();
                    self.history.len().checked_sub(1)
                }
                Some(index) => index.checked_sub(1),
            };
            if let Some(index) = index {
                self.buffer.restore(self.history[index].clone());
                self.history_index = Some(index);
            }
        } else if let Some(index) = self.history_index {
            if index + 1 == self.history.len() {
                self.buffer.restore(self.saved_draft.clone());
                self.history_index = None;
            } else {
                self.buffer.restore(self.history[index + 1].clone());
                self.history_index = Some(index + 1);
            }
        }
    }
    fn suggestions(&self) -> Vec<(String, &'static str)> {
        if self.menu_dismissed || self.buffer.draft.bytes > 32 || self.buffer.pastes() > 0 {
            return vec![];
        }
        let input = self.buffer.content();
        if !input.starts_with('/') {
            return vec![];
        }
        crate::presentation::command_table::COMMANDS
            .iter()
            .map(|command| (command.completion(), command.summary))
            .filter(|(completion, _)| completion.starts_with(input.as_str()))
            .collect()
    }
    fn menu(&self) -> Vec<String> {
        let options = self.suggestions();
        if options.is_empty() {
            return vec![];
        }
        let selected = self.completion % options.len();
        let start = selected
            .saturating_sub(1)
            .min(options.len().saturating_sub(3));
        options
            .iter()
            .enumerate()
            .skip(start)
            .take(3)
            .map(|(index, (command, description))| {
                format!(
                    "{} {command:<10} {description}",
                    if index == selected { "›" } else { " " }
                )
            })
            .collect()
    }
    fn hint(&self) -> String {
        if !self.note.is_empty() {
            return self.note.clone();
        }
        let suggestions = self.suggestions();
        if !suggestions.is_empty() {
            let selected = self.completion % suggestions.len();
            let command = &suggestions[selected].0;
            let action = if self.buffer.content() == *command {
                "run"
            } else {
                "choose"
            };
            return format!(
                "{command}  ·  ↑↓ {}/{}  ·  enter {action}  ·  tab complete  ·  esc close",
                selected + 1,
                suggestions.len()
            );
        }
        if let Some(index) = self.history_index {
            return format!(
                "History {}/{}  ·  ↓ newer / restore draft  ·  enter send",
                index + 1,
                self.history.len()
            );
        }
        if self.buffer.is_empty() {
            "/ commands  ·  ↑ history".into()
        } else {
            "enter send  ·  alt+enter newline".into()
        }
    }
    fn complete(&mut self) {
        let options = self.suggestions();
        if !options.is_empty() {
            let command = options[self.completion % options.len()].0.clone();
            self.buffer.clear();
            self.insert(&command);
            self.completion = 0;
        }
    }
    #[cfg(test)]
    fn handle(&mut self, event: Event, width: usize) -> Outcome {
        self.handle_with(event, width, &mut NoopPoll)
    }
    fn handle_with(&mut self, event: Event, width: usize, poll: &mut dyn ComposerPoll) -> Outcome {
        match event {
            Event::Paste(text) => {
                self.handle_paste(&text);
                Outcome::Continue
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                self.handle_key_event(key, width, poll)
            }
            _ => Outcome::Continue,
        }
    }

    fn handle_paste(&mut self, text: &str) {
        self.completion = 0;
        self.menu_dismissed = false;
        self.note = match self.buffer.insert(text, true) {
            Ok(()) => format!(
                "{} pasted · full text retained · enter to send · ctrl+z undo",
                buffer::size(text.len())
            ),
            Err(error) => error.into(),
        };
    }

    fn handle_key_event(
        &mut self,
        key: KeyEvent,
        width: usize,
        poll: &mut dyn ComposerPoll,
    ) -> Outcome {
        self.note.clear();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.panel.focused {
            return self.handle_panel_key(key, ctrl);
        }
        match key.code {
            KeyCode::Enter => return self.handle_enter(key.modifiers, alt),
            KeyCode::Char(c) if ctrl => return self.handle_ctrl_key(c, poll),
            KeyCode::Char(c) if !alt => self.insert(&c.to_string()),
            KeyCode::Left => self.buffer.left(),
            KeyCode::Right => self.buffer.right(),
            KeyCode::Home => self.buffer.home(),
            KeyCode::End => self.buffer.end(),
            KeyCode::Backspace => self.buffer.backspace(),
            KeyCode::Delete => self.buffer.delete(),
            KeyCode::Up | KeyCode::Down if !self.suggestions().is_empty() => {
                self.step_completion(key.code == KeyCode::Down);
            }
            KeyCode::Down if alt && self.panel.is_visible() => {
                self.panel.focus_first_subagent();
            }
            KeyCode::Up | KeyCode::Down => {
                self.handle_vertical_navigation(key.code == KeyCode::Down, width);
            }
            KeyCode::Tab => self.complete(),
            KeyCode::BackTab => self.step_completion(true),
            KeyCode::Esc => {
                self.menu_dismissed = true;
                self.note = "ctrl+u clear · ctrl+z undo · ctrl+p / ctrl+n history".into();
            }
            _ => {}
        }
        Outcome::Continue
    }

    fn handle_panel_key(&mut self, key: KeyEvent, ctrl: bool) -> Outcome {
        if ctrl && key.code == KeyCode::Char('c') {
            self.panel.focused = false;
            return Outcome::Continue;
        }
        match self.panel.handle_key(key.code, key.modifiers) {
            PanelAction::None | PanelAction::ReturnToPrompt => Outcome::Continue,
            PanelAction::Inspect(session_id) => Outcome::InspectSubagent(session_id),
            PanelAction::Stop(call_id) => Outcome::StopSubagent(call_id),
        }
    }

    fn handle_enter(&mut self, modifiers: KeyModifiers, alt: bool) -> Outcome {
        if alt || modifiers.contains(KeyModifiers::SHIFT) {
            self.insert("\n");
            return Outcome::Continue;
        }
        let options = self.suggestions();
        if !options.is_empty()
            && self.buffer.content() != options[self.completion % options.len()].0
        {
            self.complete();
            Outcome::Continue
        } else {
            Outcome::Submit
        }
    }

    fn handle_ctrl_key(&mut self, key: char, poll: &mut dyn ComposerPoll) -> Outcome {
        match key {
            'b' => return Outcome::BackgroundForeground,
            'j' => self.insert("\n"),
            'v' => return Outcome::Clipboard,
            'c' => {
                if poll.cancel_background() {
                    self.note = "Cancelling compaction…".into();
                    return Outcome::Continue;
                }
                if self.buffer.is_empty() {
                    return Outcome::Interrupt;
                }
                self.buffer.clear();
                self.note = "Draft cleared · ctrl+z restores it · ctrl+c again exits".into();
            }
            'd' if self.buffer.is_empty() => return Outcome::Exit,
            'a' => self.buffer.home(),
            'e' => self.buffer.end(),
            'u' => self.buffer.clear(),
            'w' => self.buffer.delete_word(),
            'z' => self.buffer.undo(),
            'y' => self.buffer.redo(),
            'p' => self.history(true),
            'n' => self.history(false),
            _ => {}
        }
        Outcome::Continue
    }

    fn step_completion(&mut self, forward: bool) {
        let count = self.suggestions().len();
        if count == 0 {
            return;
        }
        self.completion = if forward {
            (self.completion + 1) % count
        } else {
            (self.completion + count - 1) % count
        };
    }

    fn handle_vertical_navigation(&mut self, down: bool, width: usize) {
        let layout = Layout::new(&self.buffer, width);
        let at_bottom = layout.cursor.0 + 1 == layout.lines.len();
        let at_top = layout.cursor.0 == 0;
        if down && at_bottom && self.history_index.is_none() && self.panel.is_visible() {
            self.panel.focus_first_subagent();
        } else if (!down && at_top) || (down && at_bottom) {
            if self.buffer.is_empty() || self.history_index.is_some() {
                self.history(!down);
            }
        } else {
            self.buffer.draft.cursor = layout.vertical(self.buffer.draft.cursor, down);
        }
    }

    fn insert(&mut self, text: &str) {
        self.completion = 0;
        self.menu_dismissed = false;
        if let Err(error) = self.buffer.insert(text, false) {
            self.note = error.into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn plain_terminal_detection_checks_flag_term_and_ttys() {
        assert!(!is_plain_terminal_with(
            false,
            Some("xterm-256color"),
            true,
            true
        ));
        assert!(!is_plain_terminal_with(false, None, true, true));
        assert!(is_plain_terminal_with(
            true,
            Some("xterm-256color"),
            true,
            true
        ));
        assert!(is_plain_terminal_with(false, Some("dumb"), true, true));
        assert!(is_plain_terminal_with(
            false,
            Some("xterm-256color"),
            false,
            true
        ));
        assert!(is_plain_terminal_with(
            false,
            Some("xterm-256color"),
            true,
            false
        ));
    }

    #[test]
    fn command_menu_browses_completes_then_submits() {
        let mut editor = Composer::default();
        editor.insert("/");
        assert_eq!(editor.menu().len(), 3);
        editor.handle(key(KeyCode::Down, KeyModifiers::NONE), 80);
        assert!(
            editor
                .menu()
                .iter()
                .any(|line| line.starts_with("› /status"))
        );
        assert!(matches!(
            editor.handle(key(KeyCode::Enter, KeyModifiers::NONE), 80),
            Outcome::Continue
        ));
        assert_eq!(editor.buffer.content(), "/status");
        assert!(matches!(
            editor.handle(key(KeyCode::Enter, KeyModifiers::NONE), 80),
            Outcome::Submit
        ));
    }

    #[test]
    fn command_menu_wraps_and_escape_preserves_draft() {
        let mut editor = Composer::default();
        editor.insert("/");
        editor.handle(key(KeyCode::Up, KeyModifiers::NONE), 80);
        assert!(editor.menu().iter().any(|line| line.starts_with("› /exit")));
        editor.handle(key(KeyCode::Esc, KeyModifiers::NONE), 80);
        assert!(editor.menu().is_empty());
        assert_eq!(editor.buffer.content(), "/");
        editor.insert("sta");
        assert!(editor.menu()[0].starts_with("› /status"));
    }

    #[test]
    fn arrow_navigation_preserves_draft_at_boundaries() {
        let mut editor = Composer::default();
        editor.insert("previous");
        editor.remember();
        editor.set_draft("draft").unwrap();
        editor.handle(key(KeyCode::Up, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content(), "draft");
        editor.handle(key(KeyCode::Char('p'), KeyModifiers::CONTROL), 80);
        assert_eq!(editor.buffer.content(), "previous");
        editor.handle(key(KeyCode::Down, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content(), "draft");
    }

    #[test]
    fn restored_prompt_is_editable_and_never_auto_submits() {
        let mut editor = Composer::default();
        editor.set_draft("write code").unwrap();
        editor.handle(key(KeyCode::Backspace, KeyModifiers::NONE), 80);
        editor.handle(Event::Paste(" instead".into()), 80);
        assert_eq!(editor.buffer.content(), "write cod instead");
        assert!(
            editor
                .set_draft(&"x".repeat(buffer::MAX_INPUT_BYTES + 1))
                .is_err()
        );
        assert_eq!(editor.buffer.content(), "write cod instead");
        let large = "line\r\n".repeat(10000);
        editor.set_draft(&large).unwrap();
        assert_eq!(editor.buffer.pastes(), 1);
        assert_eq!(editor.buffer.content(), large);
    }

    #[test]
    fn direct_paste_requests_clipboard_without_submitting_or_changing_draft() {
        let mut editor = Composer::default();
        editor.buffer.insert("explain: ", false).unwrap();
        assert!(matches!(
            editor.handle(key(KeyCode::Char('v'), KeyModifiers::CONTROL), 80),
            Outcome::Clipboard
        ));
        assert_eq!(editor.buffer.content(), "explain: ");
        editor.handle(Event::Paste("/exit\r\n/retry\n".into()), 80);
        assert_eq!(editor.buffer.content(), "explain: /exit\r\n/retry\n");
        editor.buffer.undo();
        assert_eq!(editor.buffer.content(), "explain: ");
    }

    #[test]
    fn bracketed_paste_never_submits_even_if_it_contains_commands() {
        let mut editor = Composer::default();
        assert!(matches!(
            editor.handle(Event::Paste("/exit\n/retry\n".into()), 80),
            Outcome::Continue
        ));
        assert_eq!(editor.buffer.content(), "/exit\n/retry\n");
    }

    #[test]
    fn history_navigation_restores_an_unsent_draft() {
        let mut editor = Composer::default();
        editor.buffer.insert("previous task", false).unwrap();
        editor.remember();
        editor.buffer.restore(Draft::default());
        editor.buffer.insert("unsent draft", false).unwrap();
        editor.history(true);
        assert_eq!(editor.buffer.content(), "previous task");
        editor.history(false);
        assert_eq!(editor.buffer.content(), "unsent draft");
    }

    #[test]
    fn tab_completes_commands_and_ctrl_j_inserts_newline() {
        let mut editor = Composer::default();
        editor.buffer.insert("/sta", false).unwrap();
        editor.handle(key(KeyCode::Tab, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content(), "/status");
        assert!(matches!(
            editor.handle(key(KeyCode::Char('j'), KeyModifiers::CONTROL), 80),
            Outcome::Continue
        ));
        assert_eq!(editor.buffer.content(), "/status\n");
    }

    #[test]
    fn control_c_clears_draft_with_undo_before_exiting() {
        let mut editor = Composer::default();
        editor.buffer.insert("keep me", false).unwrap();
        assert!(matches!(
            editor.handle(key(KeyCode::Char('c'), KeyModifiers::CONTROL), 80),
            Outcome::Continue
        ));
        assert!(editor.buffer.is_empty());
        editor.buffer.undo();
        assert_eq!(editor.buffer.content(), "keep me");
    }

    #[test]
    fn control_c_cancels_background_work_without_clearing_draft() {
        struct RunningPoll(bool);
        impl ComposerPoll for RunningPoll {
            fn cancel_background(&mut self) -> bool {
                std::mem::replace(&mut self.0, false)
            }
        }
        let mut editor = Composer::default();
        editor
            .buffer
            .insert("draft while compacting", false)
            .unwrap();
        let mut poll = RunningPoll(true);
        assert!(matches!(
            editor.handle_with(
                key(KeyCode::Char('c'), KeyModifiers::CONTROL),
                80,
                &mut poll
            ),
            Outcome::Continue
        ));
        assert!(!poll.0, "background work was cancelled");
        assert_eq!(editor.buffer.content(), "draft while compacting");
        // Once background work is gone, Ctrl+C falls back to clearing the draft.
        assert!(matches!(
            editor.handle_with(
                key(KeyCode::Char('c'), KeyModifiers::CONTROL),
                80,
                &mut poll
            ),
            Outcome::Continue
        ));
        assert!(editor.buffer.is_empty());
    }
}
