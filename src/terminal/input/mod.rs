//! Inline terminal composer: Kitty keyboard protocol, bracketed paste,
//! responsive framed viewport, persistent history, reverse history search,
//! `$EDITOR` drafting, inline `@file` fuzzy autocomplete, upgraded `/` command
//! palette, and live image chips.
//! No alternate screen: normal terminal scrollback and text selection remain.
pub mod buffer;
pub mod clipboard;
pub mod commands;
pub mod file_picker;
pub mod fuzzy;
pub mod history;
pub mod layout;
pub mod memory;
pub mod menu;
pub mod model;
pub mod model_settings;
pub mod pipeline;
pub mod queue;
pub mod review_panel;
pub mod routing;
mod screen;
pub mod sessions;
pub mod subagents;
pub mod tasks;

use crate::terminal::tui::events;
use crate::terminal::ui::{
    image_render::{ImageCapabilities, ImagePreview},
    safe, theme, timeline,
    viewport::PopupRow,
};
use buffer::{Buffer, Draft};
use commands::{MAX_VISIBLE_ROWS, Suggestion, command_suggestions, format_popup_rows};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use file_picker::{FileIndex, FileMatch};
use fuzzy::fuzzy_score;
use history::HistoryStore;
use layout::Layout;
use queue::PromptQueue;
use screen::{FrameInput, Screen};
use std::{
    collections::VecDeque,
    fs::OpenOptions,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use subagents::{AgentPanel, AgentRow, PanelAction, SlotSummaryRow};

/// Process-scoped workspace and data directory handed in by interactive mode so
/// [`Composer::default`] automatically loads persistent history and indexes the
/// active workspace without changing callers outside `terminal/interactive/mod.rs`.
#[derive(Clone, Debug)]
pub struct SessionContext {
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
}

static SESSION_CONTEXT: OnceLock<Mutex<Option<SessionContext>>> = OnceLock::new();

fn session_context_slot() -> &'static Mutex<Option<SessionContext>> {
    SESSION_CONTEXT.get_or_init(|| Mutex::new(None))
}

/// RAII guard restoring the previous [`SessionContext`] when dropped.
pub struct SessionContextGuard {
    previous: Option<SessionContext>,
}

impl Drop for SessionContextGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = session_context_slot().lock() {
            *slot = self.previous.take();
        }
    }
}

/// Bind the workspace root and Buildog data directory for interactive composers
/// constructed within the returned guard's lifetime.
pub fn enter_session_context(workspace: PathBuf, data_dir: PathBuf) -> SessionContextGuard {
    let previous = session_context_slot().lock().ok().and_then(|mut slot| {
        slot.replace(SessionContext {
            workspace,
            data_dir,
        })
    });
    SessionContextGuard { previous }
}

fn current_session_context() -> Option<SessionContext> {
    session_context_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
}

/// What was typed while a model response was running: queued steering prompts
/// (on Enter) plus any partial unsubmitted draft.
static PROMPT_QUEUE: OnceLock<Mutex<PromptQueue>> = OnceLock::new();

fn prompt_queue() -> &'static Mutex<PromptQueue> {
    PROMPT_QUEUE.get_or_init(|| Mutex::new(PromptQueue::default()))
}

/// Keep what `event` types while a turn is running. Pressing `Enter` on a
/// non-empty draft commits it to the bounded FIFO [`PromptQueue`] and returns
/// `Some(committed)` for immediate UI feedback; unsubmitted text stays in the
/// partial draft for the next prompt.
pub fn type_ahead(event: &Event) -> Option<String> {
    let mut queue = prompt_queue().lock().unwrap_or_else(|e| e.into_inner());
    if crate::terminal::tui::is_active() {
        queue.feed_shown(event)
    } else {
        queue.feed_event(event)
    }
}

/// Pop the oldest queued mid-stream prompt in FIFO order.
pub fn pop_queued_prompt() -> Option<String> {
    let mut queue = prompt_queue().lock().unwrap_or_else(|e| e.into_inner());
    queue.pop_front()
}

/// Single-line previews of queued steering prompts for viewport display.
pub fn peek_queued_prompts() -> Vec<String> {
    let queue = prompt_queue().lock().unwrap_or_else(|e| e.into_inner());
    queue.previews()
}

/// What has been typed during the turn and not queued yet, the cell its cursor
/// is in, the commands that match it, and whether the command palette is open.
pub fn typed_ahead() -> (String, usize, Vec<PopupRow>, bool) {
    let queue = prompt_queue().lock().unwrap_or_else(|e| e.into_inner());
    let (preview, cursor) = queue.draft_preview();
    (preview, cursor, queue.menu(), queue.is_palette_open())
}

/// Open or close the live-turn command palette (`Ctrl+K` / clicking `^K commands`).
pub fn toggle_turn_palette() {
    let mut queue = prompt_queue().lock().unwrap_or_else(|e| e.into_inner());
    queue.toggle_palette();
}

/// Close the live-turn command palette if open, restoring any saved type-ahead draft.
pub fn close_turn_palette() -> bool {
    let mut queue = prompt_queue().lock().unwrap_or_else(|e| e.into_inner());
    queue.close_palette()
}

/// Put the queued prompts back into the draft the next composer opens with.
pub fn recall_queued_prompts() {
    let mut queue = prompt_queue().lock().unwrap_or_else(|e| e.into_inner());
    queue.recall();
}

fn take_turn_palette() -> Option<String> {
    let mut queue = prompt_queue().lock().unwrap_or_else(|e| e.into_inner());
    queue.take_palette()
}

fn take_typed_ahead() -> String {
    let mut queue = prompt_queue().lock().unwrap_or_else(|e| e.into_inner());
    queue.take_draft()
}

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
    fn slot_summary(&mut self) -> Vec<SlotSummaryRow> {
        Vec::new()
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
    ExternalEditor,
    Submit,
    Exit,
    Interrupt,
    InspectSubagent(String),
    StopSubagent(String),
    BackgroundForeground,
}

#[derive(Clone)]
struct ReverseSearch {
    query: String,
    match_offset: usize,
    saved_draft: Draft,
}

enum ActivePopup {
    None,
    Commands(Vec<Suggestion>),
    Files {
        start: usize,
        matches: Vec<FileMatch>,
    },
    ReverseSearch(Vec<usize>),
}

pub struct Composer {
    buffer: Buffer,
    history: VecDeque<Draft>,
    history_index: Option<usize>,
    saved_draft: Draft,
    note: String,
    completion: usize,
    menu_dismissed: bool,
    /// The draft put aside while Ctrl+K has a command chosen.
    palette: Option<Draft>,
    history_bytes: usize,
    panel: AgentPanel,
    slot_summary: Vec<SlotSummaryRow>,
    search: Option<ReverseSearch>,
    file_index: FileIndex,
    history_store: Option<HistoryStore>,
    pending_clipboard_images: Vec<PathBuf>,
    image_previews: Vec<ImagePreview>,
    /// The last line sent, and how the composer showed it.
    submitted: Option<(String, String)>,
}

impl Drop for Composer {
    fn drop(&mut self) {
        for path in self.pending_clipboard_images.drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Default for Composer {
    fn default() -> Self {
        if let Some(ctx) = current_session_context() {
            Self::with_context(Some(ctx.workspace), Some(ctx.data_dir))
        } else {
            Self::with_context(None, None)
        }
    }
}

impl Composer {
    /// Construct a composer wired to an optional workspace root (for `@file`
    /// completion and relative image path detection) and Buildog data dir (for
    /// persistent prompt history).
    pub fn with_context(workspace: Option<PathBuf>, data_dir: Option<PathBuf>) -> Self {
        let file_index = workspace.map(FileIndex::new).unwrap_or_default();
        let history_store = data_dir.map(|dir| HistoryStore::in_dir(&dir));
        let mut composer = Self {
            buffer: Buffer::default(),
            history: VecDeque::new(),
            history_index: None,
            saved_draft: Draft::default(),
            note: String::new(),
            completion: 0,
            menu_dismissed: false,
            palette: None,
            history_bytes: 0,
            panel: AgentPanel::default(),
            slot_summary: Vec::new(),
            search: None,
            file_index,
            history_store,
            pending_clipboard_images: Vec::new(),
            image_previews: Vec::new(),
            submitted: None,
        };
        composer.load_persisted_history();
        composer
    }

    fn load_persisted_history(&mut self) {
        let Some(store) = &self.history_store else {
            return;
        };
        for text in store.load() {
            self.recall_text(&text);
        }
    }

    fn recall_text(&mut self, text: &str) {
        let mut buf = Buffer::default();
        if buf.insert(text, text.len() > 16 * 1024).is_ok() {
            self.push_memory_history(buf.draft);
        }
    }

    /// Keep in the history a prompt that was sent from the queue.
    pub fn remember_text(&mut self, text: &str) {
        self.recall_text(text);
        if let Some(store) = &self.history_store {
            let _ = store.append(text);
        }
    }

    fn push_memory_history(&mut self, draft: Draft) {
        if let Some(last) = self.history.back()
            && last.atoms == draft.atoms
        {
            return;
        }
        self.history_bytes += draft.bytes;
        self.history.push_back(draft);
        while self.history.len() > history::MAX_ENTRIES || self.history_bytes > 16 * 1024 * 1024 {
            if let Some(old) = self.history.pop_front() {
                self.history_bytes = self.history_bytes.saturating_sub(old.bytes);
            }
        }
    }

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
        print!("buildog › ");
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
        self.take_over_typed_ahead();
        let mut current_status = status.to_owned();
        let mut last_agent_version: Option<u64> = None;
        let mut last_tick = Instant::now();
        if let Some((ver, rows)) = poll.agent_rows() {
            last_agent_version = Some(ver);
            self.panel.update(rows);
        }
        self.slot_summary = poll.slot_summary();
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
            if !events::poll(Duration::from_millis(80))? {
                continue;
            }
            let Some(first) = events::read()? else {
                continue;
            };
            let outcome = self.drain_input_burst(first, screen.content_width, poll)?;
            match outcome {
                Outcome::Clipboard => {
                    self.read_clipboard_into_draft(&mut screen, &current_status, poll)?;
                }
                Outcome::ExternalEditor => {
                    screen = self.open_external_editor(screen, &current_status, poll)?;
                }
                Outcome::BackgroundForeground => {
                    let moved = poll.background_foreground();
                    if moved > 0 {
                        self.note = format!("Moved {moved} agent(s) to the background");
                    } else if crate::terminal::tui::is_active() {
                        crate::terminal::tui::toggle_sidebar();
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

    /// Carry on with what was typed during the turn. A palette still open stays
    /// open, so that the rest of a command does not land in the draft.
    fn take_over_typed_ahead(&mut self) {
        let palette = take_turn_palette();
        if palette.is_some() {
            self.close_palette();
        }
        if let Err(problem) = self.buffer.insert(&take_typed_ahead(), false) {
            self.note = problem.into();
        }
        if let Some(typed) = palette {
            self.toggle_palette();
            self.buffer.clear();
            self.insert(&typed);
        }
    }

    fn reset_interactive_state(&mut self) {
        self.note.clear();
        self.history_index = None;
        self.menu_dismissed = false;
        self.completion = 0;
        self.panel.focused = false;
        self.search = None;
    }

    fn interactive_hint(&mut self, pending_reports: bool) -> String {
        if self.panel.focused {
            "↑↓ select · enter open · x stop · esc back".to_owned()
        } else if pending_reports && !self.buffer.is_empty() {
            format!("{} · agent report ready", self.hint())
        } else if self.panel.is_visible() {
            format!("{} · ↓ agents", self.hint())
        } else {
            self.hint()
        }
    }

    fn draw_frame(
        &mut self,
        screen: &mut Screen,
        status: &str,
        pending_reports: bool,
    ) -> io::Result<()> {
        if self.buffer.images() == 0 {
            self.image_previews.clear();
        }
        use crate::terminal::ui::subagent_dock;
        let width = crate::terminal::tui::column_width();
        let styled = console::colors_enabled();
        subagent_dock::sync_slot_summary(&self.slot_summary);
        subagent_dock::sync_panel_rows(&self.panel.rows);
        let chosen = self.panel.rows.get(self.panel.selected);
        let selected_id = chosen
            .filter(|_| self.panel.focused)
            .map(|row| row.id.as_str());
        let subagent_dock_lines = subagent_dock::render_session_dock_lines_in_workspace(
            width,
            theme::current(),
            styled,
            selected_id,
        );
        let panel_lines = timeline::session_timeline_lines(width, theme::current(), styled);
        let hint = self.interactive_hint(pending_reports);
        let popup_rows = self.popup_rows();
        let queued = peek_queued_prompts();
        screen.draw(&FrameInput {
            buffer: &self.buffer,
            status,
            hint: &hint,
            popup_rows: &popup_rows,
            subagent_dock_lines: &subagent_dock_lines,
            panel_lines: &panel_lines,
            panel_focused: self.panel.focused,
            queued_prompts: &queued,
            image_previews: &self.image_previews,
            palette_open: self.palette.is_some(),
            tools_label: &timeline::session_timeline_label(),
            agents_label: &subagent_dock::session_label(),
        })
    }

    fn cache_image_preview(&mut self, path: &Path) {
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        if !meta.is_file() || meta.len() > builder_core::domain::image::MAX_IMAGE_BYTES {
            return;
        }
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let name = path.file_name().map_or_else(
            || "image.png".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        let caps = ImageCapabilities::detect(io::stdout().is_terminal(), is_plain_terminal(false));
        if let Ok(preview) = ImagePreview::from_bytes(&name, &bytes, caps) {
            if self.image_previews.len() >= 4 {
                self.image_previews.remove(0);
            }
            self.image_previews.push(preview);
        }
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
                    subagents::AgentRowStatus::Running
                        | subagents::AgentRowStatus::WaitingForSlot
                        | subagents::AgentRowStatus::WaitingApproval
                )
            }) && last_tick.elapsed() >= Duration::from_secs(1);
            if *last_agent_version != Some(ver) || active_tick {
                *last_agent_version = Some(ver);
                *last_tick = Instant::now();
                self.panel.update(rows);
                self.slot_summary = poll.slot_summary();
                crate::terminal::ui::subagent_dock::sync_slot_summary(&self.slot_summary);
                crate::terminal::ui::subagent_dock::sync_panel_rows(&self.panel.rows);
                dirty = true;
            }
        }
        let fresh_slots = poll.slot_summary();
        if fresh_slots != self.slot_summary {
            self.slot_summary = fresh_slots;
            crate::terminal::ui::subagent_dock::sync_slot_summary(&self.slot_summary);
            dirty = true;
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
            && events::poll(Duration::ZERO)?
        {
            if let Some(event) = events::read()? {
                outcome = self.handle_with(event, width, poll);
            }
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
            Ok(text) if text.is_empty() => match clipboard::read_image_clipboard() {
                Ok(Some(img)) => {
                    self.completion = 0;
                    self.menu_dismissed = false;
                    let temp_path = img.path;
                    self.note =
                        match self
                            .buffer
                            .insert_image(img.raw_token, img.width, img.height, true)
                        {
                            Ok(label) => {
                                self.cache_image_preview(&temp_path);
                                self.pending_clipboard_images.push(temp_path);
                                format!("{label} pasted · enter to send · ^Z undo")
                            }
                            Err(error) => {
                                let _ = std::fs::remove_file(temp_path);
                                error.into()
                            }
                        };
                }
                Ok(None) => {
                    self.note = "Clipboard is empty or contains no text".into();
                }
                Err(error) => self.note = error.to_string(),
            },
            Ok(text) => {
                self.handle_with(Event::Paste(text), screen.content_width, poll);
            }
            Err(error) => self.note = error.to_string(),
        }
        self.draw_frame(screen, status, poll.has_pending_completion())
    }

    fn open_external_editor(
        &mut self,
        mut screen: Screen,
        status: &str,
        poll: &mut dyn ComposerPoll,
    ) -> io::Result<Screen> {
        let original = self.buffer.content();
        let edited = {
            let _ext = crate::terminal::tui::suspend_for_external();
            run_external_editor(&original)
        };
        match edited {
            Ok(Some(updated)) => {
                if let Err(err) = self.buffer.replace_all(&updated, updated.len() > 16 * 1024) {
                    self.note = err.into();
                } else {
                    self.history_index = None;
                    self.note = "Draft updated from external editor · ^Z undo".into();
                }
            }
            Ok(None) => {
                self.note = "Draft unchanged".into();
            }
            Err(err) => {
                self.note = format!("External editor failed: {err}");
            }
        }
        self.draw_frame(&mut screen, status, poll.has_pending_completion())?;
        Ok(screen)
    }

    fn finalize_submission(&mut self, mut screen: Screen) -> io::Result<String> {
        let text = self.buffer.content();
        self.cleanup_unsubmitted_clipboard_images(&text);
        let attached_files = self.buffer.attached_files();
        let workspace = self.workspace_dir();
        let expanded = file_picker::expand_attached_files(&workspace, &attached_files);
        screen.clear()?;
        let preview_width = screen.content_width;
        let shown = self.print_submitted_preview(&text, &expanded, preview_width);
        self.remember();
        self.buffer.restore(self.palette.take().unwrap_or_default());
        let text = format!("{text}{}", expanded.appendix);
        self.submitted = Some((text.clone(), shown));
        Ok(text)
    }

    /// How the composer showed `text` if it was the last line sent: a paste or
    /// an attachment as its label, not its contents.
    pub fn shown(&self, text: &str) -> Option<&str> {
        self.submitted
            .as_ref()
            .filter(|(sent, _)| sent == text)
            .map(|(_, shown)| shown.as_str())
    }

    /// Delete any clipboard temp PNGs that were removed from the draft before
    /// submission; submitted ones are handed off to `interactive::images::load`,
    /// which reads and deletes them.
    fn cleanup_unsubmitted_clipboard_images(&mut self, submitted_text: &str) {
        for path in self.pending_clipboard_images.drain(..) {
            let needle = path.to_string_lossy();
            if !submitted_text.contains(needle.as_ref()) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Echo the line sent, and return it as shown: the full-screen view puts
    /// it in the message's card once the message is saved.
    fn print_submitted_preview(
        &self,
        text: &str,
        expanded: &file_picker::ExpandedFiles,
        preview_width: usize,
    ) -> String {
        let mut meta = Vec::new();
        if self.buffer.pastes() > 0 {
            meta.push(format!(
                "{} · {} paste {}",
                buffer::size(text.len()),
                self.buffer.pastes(),
                if self.buffer.pastes() == 1 {
                    "block"
                } else {
                    "blocks"
                }
            ));
        }
        if !expanded.attached.is_empty() {
            meta.push(format!(
                "{} {} attached",
                expanded.attached.len(),
                if expanded.attached.len() == 1 {
                    "file"
                } else {
                    "files"
                }
            ));
        }
        if self.buffer.images() > 0 {
            meta.push(format!(
                "{} {}",
                self.buffer.images(),
                if self.buffer.images() == 1 {
                    "image"
                } else {
                    "images"
                }
            ));
        }
        let label = meta.join(" · ");
        let visible = self
            .buffer
            .draft
            .atoms
            .iter()
            .map(|atom| atom.display())
            .collect::<String>();
        if crate::terminal::tui::is_active() {
            // User message cards are pushed by the authoritative submission
            // path after image validation, lifecycle hooks, and journal commit
            // so rejected prompts never leave orphan cards in the transcript.
            for warning in &expanded.warnings {
                crate::terminal::tui::out::warning(safe(warning));
            }
            return if label.is_empty() {
                visible
            } else {
                format!("{visible}\n[{label}]")
            };
        }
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
        for warning in &expanded.warnings {
            eprintln!("    {}", theme::warning(&safe(warning)));
        }
        visible
    }

    fn workspace_dir(&self) -> PathBuf {
        self.file_index
            .root()
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn remember(&mut self) {
        let draft = self.buffer.draft.clone();
        let text = self.buffer.content();
        self.push_memory_history(draft);
        if let Some(store) = &self.history_store {
            let _ = store.append(&text);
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

    fn reverse_search_matches(&self, query: &str) -> Vec<usize> {
        let q = query.trim();
        let q_lower = q.to_lowercase();
        let mut substring = Vec::new();
        let mut fuzzy_only = Vec::new();
        for (idx, draft) in self.history.iter().enumerate().rev() {
            let text = draft_text(draft);
            if q.is_empty() || text.to_lowercase().contains(&q_lower) {
                substring.push(idx);
            } else if let Some(score) = fuzzy_score(q, &text) {
                fuzzy_only.push((score, idx));
            }
        }
        fuzzy_only.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        substring.extend(fuzzy_only.into_iter().map(|(_, idx)| idx));
        substring
    }

    fn active_popup(&mut self) -> ActivePopup {
        if let Some(search) = &self.search {
            return ActivePopup::ReverseSearch(self.reverse_search_matches(&search.query));
        }
        if self.menu_dismissed {
            return ActivePopup::None;
        }
        if let Some((start, query)) = self.buffer.active_file_query() {
            let matches = self.file_index.search_matches(&query, 50);
            if !matches.is_empty() {
                return ActivePopup::Files { start, matches };
            }
        }
        if self.palette.is_some()
            || (self.buffer.pastes() == 0 && self.buffer.files() == 0 && self.buffer.images() == 0)
        {
            let content = self.buffer.content();
            let query = if self.palette.is_some() {
                format!("/{}", content.trim_start().trim_start_matches('/'))
            } else {
                content
            };
            let items = command_suggestions(&query);
            if !items.is_empty() {
                return ActivePopup::Commands(items);
            }
        }
        ActivePopup::None
    }

    fn popup_rows(&mut self) -> Vec<PopupRow> {
        match self.active_popup() {
            ActivePopup::None => Vec::new(),
            ActivePopup::Commands(options) => format_popup_rows(&options, self.completion),
            ActivePopup::Files { matches, .. } => {
                let visible = MAX_VISIBLE_ROWS.min(matches.len());
                let selected = self.completion % matches.len();
                let half = visible / 2;
                let start = selected
                    .saturating_sub(half)
                    .min(matches.len().saturating_sub(visible));
                matches[start..start + visible]
                    .iter()
                    .enumerate()
                    .map(|(offset, m)| {
                        let is_selected = start + offset == selected;
                        let prefix = if is_selected { "› @" } else { "  @" };
                        let text = format!("{prefix}{}", m.path);
                        let match_indices = m
                            .match_indices
                            .iter()
                            .map(|&idx| idx + prefix.chars().count())
                            .collect();
                        PopupRow {
                            text,
                            selected: is_selected,
                            anchor_hint: m.line_anchor.as_ref().map(|a| format!("#{a}")),
                            match_indices,
                        }
                    })
                    .collect()
            }
            ActivePopup::ReverseSearch(matches) => {
                let Some(search) = &self.search else {
                    return Vec::new();
                };
                if matches.is_empty() {
                    return vec![PopupRow {
                        text: format!("  (no history matches for {:?})", safe(&search.query)),
                        selected: false,
                        anchor_hint: None,
                        match_indices: Vec::new(),
                    }];
                }
                let selected = search.match_offset % matches.len();
                let items: Vec<Suggestion> = matches
                    .iter()
                    .map(|&idx| {
                        let single = single_line_preview(&draft_text(&self.history[idx]));
                        Suggestion {
                            insert: String::new(),
                            label: single,
                            description: "",
                        }
                    })
                    .collect();
                format_popup_rows(&items, selected)
            }
        }
    }

    #[cfg(test)]
    fn menu(&mut self) -> Vec<String> {
        self.popup_rows()
            .into_iter()
            .map(|row| match row.anchor_hint {
                Some(anchor) => format!("{}  {anchor}", row.text),
                None => row.text,
            })
            .collect()
    }

    fn hint(&mut self) -> String {
        if let Some(search) = &self.search {
            let matches = self.reverse_search_matches(&search.query);
            let status = if matches.is_empty() {
                "0 matches".to_owned()
            } else {
                format!(
                    "{}/{}",
                    (search.match_offset % matches.len()) + 1,
                    matches.len()
                )
            };
            return format!(
                "search \"{}\" ({status}) · ^R older · enter accept · esc cancel",
                safe(&search.query)
            );
        }
        if !self.note.is_empty() {
            return self.note.clone();
        }
        match self.active_popup() {
            ActivePopup::Commands(suggestions) => {
                let selected = self.completion % suggestions.len();
                let command = &suggestions[selected].insert;
                let action = if self.buffer.content() == *command {
                    "run"
                } else {
                    "choose"
                };
                format!(
                    "{}/{} · enter {action} · tab complete · esc close",
                    selected + 1,
                    suggestions.len()
                )
            }
            ActivePopup::Files { matches, .. } => {
                let selected = self.completion % matches.len();
                format!(
                    "@{} · {}/{} · enter attach · esc close",
                    matches[selected].display_token(),
                    selected + 1,
                    matches.len()
                )
            }
            ActivePopup::ReverseSearch(_) => String::new(),
            ActivePopup::None => {
                if let Some(index) = self.history_index {
                    return format!(
                        "history {}/{} · ↓ newer · enter send",
                        index + 1,
                        self.history.len()
                    );
                }
                if self.buffer.is_empty() {
                    "/ commands · @ files · ↑ history".into()
                } else {
                    "enter send · shift+enter newline · ^G editor".into()
                }
            }
        }
    }

    fn complete(&mut self) -> bool {
        match self.active_popup() {
            ActivePopup::Commands(options) => {
                let command = options[self.completion % options.len()].insert.clone();
                self.buffer.clear();
                self.insert(&command);
                self.completion = 0;
                true
            }
            ActivePopup::Files { start, matches } => {
                let chosen = &matches[self.completion % matches.len()];
                let path = chosen.path.clone();
                let token = chosen.display_token();
                self.completion = 0;
                self.menu_dismissed = false;
                let cwd = self.workspace_dir();
                if chosen.line_anchor.is_none()
                    && let Some(img) = clipboard::validate_workspace_image(&cwd, &path)
                {
                    match self.buffer.insert_image_replacing(
                        start,
                        img.raw_token,
                        img.width,
                        img.height,
                        true,
                    ) {
                        Ok(label) => {
                            self.cache_image_preview(&img.path);
                            self.note = format!("{label} attached · enter to send · ^Z undo");
                        }
                        Err(error) => self.note = error.into(),
                    }
                } else if let Err(error) = self.buffer.insert_file_replacing(start, token) {
                    self.note = error.into();
                }
                true
            }
            ActivePopup::ReverseSearch(_) | ActivePopup::None => false,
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
            Event::Mouse(mouse) if crate::terminal::tui::is_active() => {
                use crate::terminal::tui::state::ClickTarget;
                if let Some(target) = crate::terminal::tui::handle_mouse(mouse) {
                    match target {
                        ClickTarget::TogglePalette => self.toggle_palette(),
                        ClickTarget::ToggleTools => self.toggle_tools(),
                        ClickTarget::ToggleAgents => self.toggle_agents(),
                        _ => {}
                    }
                }
                Outcome::Continue
            }
            Event::Resize(_, _) if crate::terminal::tui::is_active() => {
                crate::terminal::tui::invalidate();
                Outcome::Continue
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                self.handle_key_event(key, width, poll)
            }
            _ => Outcome::Continue,
        }
    }

    fn handle_paste(&mut self, text: &str) {
        if let Some(search) = &mut self.search {
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            search.query.push_str(&clean);
            search.match_offset = 0;
            self.preview_reverse_search();
            return;
        }
        self.completion = 0;
        self.menu_dismissed = false;
        let cwd = self.workspace_dir();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if let Some(images) = clipboard::detect_pasted_images(text, &cwd, home.as_deref()) {
            let mut labels = Vec::with_capacity(images.len());
            for image in images {
                match self
                    .buffer
                    .insert_image(image.raw_token, image.width, image.height, true)
                {
                    Ok(label) => {
                        self.cache_image_preview(&image.path);
                        labels.push(label);
                    }
                    Err(error) => {
                        self.note = error.into();
                        return;
                    }
                }
            }
            self.note = format!("{} pasted · enter to send · ^Z undo", labels.join(" "));
            return;
        }
        self.note = match self.buffer.insert(text, true) {
            Ok(()) => format!(
                "{} pasted · full text retained · enter to send · ^Z undo",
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
        if self.search.is_some() {
            return self.handle_reverse_search_key(key, ctrl);
        }
        match key.code {
            KeyCode::Enter => return self.handle_enter(key.modifiers, alt),
            KeyCode::Char(c) if ctrl => return self.handle_ctrl_key(c, poll),
            KeyCode::Char('b' | 'B') if alt => self.buffer.word_left(),
            KeyCode::Char('f' | 'F') if alt => self.buffer.word_right(),
            KeyCode::Char('d' | 'D') if alt => self.buffer.delete_word_forward(),
            KeyCode::Char(c) if !alt => self.insert(&c.to_string()),
            KeyCode::Left if alt || ctrl => self.buffer.word_left(),
            KeyCode::Right if alt || ctrl => self.buffer.word_right(),
            KeyCode::Left => self.buffer.left(),
            KeyCode::Right => self.buffer.right(),
            KeyCode::Home => self.buffer.home(),
            KeyCode::End => self.buffer.end(),
            KeyCode::Backspace if alt => {
                self.completion = 0;
                self.menu_dismissed = false;
                self.buffer.delete_word();
            }
            KeyCode::Backspace => {
                self.completion = 0;
                self.menu_dismissed = false;
                self.buffer.backspace();
            }
            KeyCode::Delete => {
                self.completion = 0;
                self.buffer.delete();
            }
            KeyCode::Up | KeyCode::Down if self.has_completion_popup() => {
                self.step_completion(key.code == KeyCode::Down);
            }
            KeyCode::Down if alt && self.panel.is_visible() => {
                self.panel.focus_first_subagent();
            }
            KeyCode::Up | KeyCode::Down => {
                self.handle_vertical_navigation(key.code == KeyCode::Down, width);
            }
            KeyCode::PageUp if crate::terminal::tui::is_active() => {
                crate::terminal::tui::scroll_up(10);
            }
            KeyCode::PageDown if crate::terminal::tui::is_active() => {
                crate::terminal::tui::scroll_down(10);
            }
            KeyCode::Tab => {
                self.complete();
            }
            KeyCode::BackTab => self.step_completion(true),
            KeyCode::Esc => {
                self.close_palette();
                self.menu_dismissed = true;
                self.note = "^U clear · ^Z undo · ^R search · ^G editor".into();
            }
            _ => {}
        }
        Outcome::Continue
    }

    fn handle_reverse_search_key(&mut self, key: KeyEvent, ctrl: bool) -> Outcome {
        match key.code {
            KeyCode::Esc => self.cancel_reverse_search(),
            KeyCode::Char('c' | 'g') if ctrl => self.cancel_reverse_search(),
            KeyCode::Char('r') if ctrl => self.step_reverse_search(true),
            KeyCode::Char('s') if ctrl => self.step_reverse_search(false),
            KeyCode::Up => self.step_reverse_search(true),
            KeyCode::Down => self.step_reverse_search(false),
            KeyCode::Enter | KeyCode::Tab => self.accept_reverse_search(),
            KeyCode::Backspace => {
                if let Some(search) = &mut self.search {
                    search.query.pop();
                    search.match_offset = 0;
                }
                self.preview_reverse_search();
            }
            KeyCode::Char('u') if ctrl => {
                if let Some(search) = &mut self.search {
                    search.query.clear();
                    search.match_offset = 0;
                }
                self.preview_reverse_search();
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                if let Some(search) = &mut self.search {
                    search.query.push(c);
                    search.match_offset = 0;
                }
                self.preview_reverse_search();
            }
            _ => {}
        }
        Outcome::Continue
    }

    fn start_reverse_search(&mut self) {
        if self.history.is_empty() {
            self.note = "No prompt history yet".into();
            return;
        }
        let saved = self.buffer.draft.clone();
        self.search = Some(ReverseSearch {
            query: String::new(),
            match_offset: 0,
            saved_draft: saved,
        });
        self.preview_reverse_search();
    }

    fn step_reverse_search(&mut self, older: bool) {
        let Some(query) = self.search.as_ref().map(|s| s.query.clone()) else {
            return;
        };
        let count = self.reverse_search_matches(&query).len();
        if count == 0 {
            return;
        }
        if let Some(search) = &mut self.search {
            search.match_offset = if older {
                (search.match_offset + 1) % count
            } else {
                (search.match_offset + count - 1) % count
            };
        }
        self.preview_reverse_search();
    }

    fn preview_reverse_search(&mut self) {
        let Some((query, offset, saved)) = self
            .search
            .as_ref()
            .map(|s| (s.query.clone(), s.match_offset, s.saved_draft.clone()))
        else {
            return;
        };
        let matches = self.reverse_search_matches(&query);
        if let Some(&idx) = matches.get(offset % matches.len().max(1)) {
            self.buffer.restore(self.history[idx].clone());
        } else {
            self.buffer.restore(saved);
        }
    }

    fn accept_reverse_search(&mut self) {
        self.preview_reverse_search();
        self.search = None;
        self.history_index = None;
    }

    fn cancel_reverse_search(&mut self) {
        if let Some(search) = self.search.take() {
            self.buffer.restore(search.saved_draft);
        }
    }

    fn handle_panel_key(&mut self, key: KeyEvent, ctrl: bool) -> Outcome {
        if ctrl && matches!(key.code, KeyCode::Char('k' | 'K')) {
            self.panel.focused = false;
            self.toggle_palette();
            return Outcome::Continue;
        }
        if ctrl && matches!(key.code, KeyCode::Char('b' | 'B')) {
            return Outcome::BackgroundForeground;
        }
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
        match self.active_popup() {
            ActivePopup::Files { .. } => {
                self.complete();
                Outcome::Continue
            }
            ActivePopup::Commands(options) => {
                if self.buffer.content() != options[self.completion % options.len()].insert {
                    self.complete();
                    Outcome::Continue
                } else {
                    Outcome::Submit
                }
            }
            ActivePopup::None if self.palette.is_some() => {
                // The palette runs commands: anything else is not a message.
                let content = self.buffer.content();
                let line = format!("/{}", content.trim().trim_start_matches('/'));
                let name = line.split_whitespace().next().unwrap_or_default();
                if crate::terminal::ui::find_for_help(name).is_none() {
                    return Outcome::Continue;
                }
                if line != content {
                    self.buffer.clear();
                    self.insert(&line);
                }
                Outcome::Submit
            }
            ActivePopup::ReverseSearch(_) | ActivePopup::None => Outcome::Submit,
        }
    }

    fn handle_ctrl_key(&mut self, key: char, poll: &mut dyn ComposerPoll) -> Outcome {
        match key.to_ascii_lowercase() {
            'b' => return Outcome::BackgroundForeground,
            'g' => return Outcome::ExternalEditor,
            'j' => self.insert("\n"),
            'k' => self.toggle_palette(),
            'o' => self.toggle_tools(),
            't' => self.toggle_agents(),
            'r' => self.start_reverse_search(),
            'v' => return Outcome::Clipboard,
            'c' => {
                if poll.cancel_background() {
                    self.note = "Cancelling compaction…".into();
                    return Outcome::Continue;
                }
                if self.close_palette() {
                    return Outcome::Continue;
                }
                if self.buffer.is_empty() {
                    return Outcome::Interrupt;
                }
                self.buffer.clear();
                self.note = "Draft cleared · ^Z restores it · ^C again exits".into();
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

    /// Open or close the floating Command Palette (shared by `Ctrl+K` and clicking `^K Palette`).
    fn toggle_palette(&mut self) {
        if self.close_palette() {
            crate::terminal::tui::invalidate();
            return;
        }
        self.palette = Some(self.buffer.draft.clone());
        self.buffer.restore(Draft::default());
        self.insert("/");
    }

    /// Expand or collapse the tool timeline (shared by `Ctrl+O` and clicking `^O Tools`).
    fn toggle_tools(&mut self) {
        crate::terminal::tui::invalidate_composer();
        timeline::toggle_session_collapsed();
        if !timeline::has_session_entries() {
            self.note = "No tool calls in the last turn yet".into();
        }
    }

    /// Expand or collapse the subagents tray below chat (shared by `Ctrl+T` and clicking `^T Agents`).
    fn toggle_agents(&mut self) {
        crate::terminal::tui::invalidate_composer();
        crate::terminal::ui::subagent_dock::toggle_session_collapsed();
        if !crate::terminal::ui::subagent_dock::has_session_entries() {
            self.note = "No agents yet · /tasks lists earlier ones".into();
        }
    }

    /// Leave the command list Ctrl+K opened, with the draft back as it was.
    /// False when it is not open.
    fn close_palette(&mut self) -> bool {
        let Some(draft) = self.palette.take() else {
            return false;
        };
        self.buffer.restore(draft);
        true
    }

    fn has_completion_popup(&mut self) -> bool {
        matches!(
            self.active_popup(),
            ActivePopup::Commands(_) | ActivePopup::Files { .. }
        )
    }

    fn step_completion(&mut self, forward: bool) {
        let count = match self.active_popup() {
            ActivePopup::Commands(items) => items.len(),
            ActivePopup::Files { matches, .. } => matches.len(),
            ActivePopup::ReverseSearch(_) | ActivePopup::None => 0,
        };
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
        // Command Palette already seeds `/`; typing `/` again should not turn it into `//`.
        if self.palette.is_some() && text == "/" && self.buffer.content().trim() == "/" {
            return;
        }
        if let Err(error) = self.buffer.insert(text, false) {
            self.note = error.into();
        }
    }
}

fn draft_text(draft: &Draft) -> String {
    let mut out = String::with_capacity(draft.bytes);
    for atom in &draft.atoms {
        out.push_str(atom.content());
    }
    out
}

fn single_line_preview(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    layout::ellipsize(&safe(&collapsed), 72)
}

struct TempDraftFile {
    path: PathBuf,
}

impl Drop for TempDraftFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn resolve_editor_command() -> Vec<String> {
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "notepad".to_owned()
            } else {
                "vi".to_owned()
            }
        });
    shell_words::split(&raw).unwrap_or_else(|_| vec![raw])
}

fn run_external_editor(initial: &str) -> io::Result<Option<String>> {
    let parts = resolve_editor_command();
    let Some((program, args)) = parts.split_first() else {
        return Err(io::Error::other("No external editor configured"));
    };
    let path = std::env::temp_dir().join(format!("builder-draft-{}.md", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        let mut file = options.open(&path)?;
        file.write_all(initial.as_bytes())?;
        file.flush()?;
    }
    let _guard = TempDraftFile { path: path.clone() };

    let status = Command::new(program).args(args).arg(&path).status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "editor exited with status {status}"
        )));
    }
    let mut edited = String::new();
    std::fs::File::open(&path)?
        .take(buffer::MAX_INPUT_BYTES as u64 + 1)
        .read_to_string(&mut edited)?;
    if edited.len() > buffer::MAX_INPUT_BYTES {
        return Err(io::Error::other("Edited draft exceeds the 4 MiB limit"));
    }
    // Strip a single trailing newline editors append when the original lacked one.
    if !initial.ends_with('\n') && edited.ends_with('\n') {
        edited.pop();
        if edited.ends_with('\r') {
            edited.pop();
        }
    }
    if edited == initial {
        Ok(None)
    } else {
        Ok(Some(edited))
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
        assert_eq!(editor.menu().len(), MAX_VISIBLE_ROWS);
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
    fn command_menu_wraps_fuzzy_matches_and_completes_subcommands() {
        let mut editor = Composer::default();
        editor.insert("/");
        editor.handle(key(KeyCode::Up, KeyModifiers::NONE), 80);
        assert!(editor.menu().iter().any(|line| line.starts_with("› /exit")));
        editor.handle(key(KeyCode::Esc, KeyModifiers::NONE), 80);
        assert!(editor.menu().is_empty());
        assert_eq!(editor.buffer.content(), "/");
        editor.insert("STA");
        assert!(editor.menu()[0].starts_with("› /status"));

        // Subcommand completion for /plan
        editor.buffer.clear();
        editor.insert("/plan ex");
        assert!(
            editor
                .menu()
                .iter()
                .any(|line| line.contains("/plan execute"))
        );
        editor.handle(key(KeyCode::Tab, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content(), "/plan execute");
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
    fn a_large_paste_is_shown_as_its_label_and_only_for_the_line_sent() {
        let mut editor = Composer::default();
        let pasted = "a pasted line\n".repeat(2_000);
        editor.handle(Event::Paste(pasted.clone()), 80);
        assert_eq!(editor.buffer.pastes(), 1);
        let files = file_picker::expand_attached_files(std::path::Path::new("."), &[]);
        let shown = editor.print_submitted_preview(&pasted, &files, 80);
        assert!(shown.len() < 1_000, "{} bytes shown", shown.len());
        editor.submitted = Some((pasted.clone(), shown.clone()));
        assert_eq!(editor.shown(&pasted), Some(shown.as_str()));
        assert_eq!(editor.shown("another line"), None);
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
    fn persistent_history_and_reverse_search_work_across_instances() {
        let data = tempfile::tempdir().unwrap();
        {
            let mut first = Composer::with_context(None, Some(data.path().to_path_buf()));
            first.insert("refactor parser module");
            first.remember();
            first.buffer.restore(Draft::default());
            first.insert("fix terminal composer wrap");
            first.remember();
        }
        let mut second = Composer::with_context(None, Some(data.path().to_path_buf()));
        second.insert("current draft");
        second.handle(key(KeyCode::Char('r'), KeyModifiers::CONTROL), 80);
        for c in "parser".chars() {
            second.handle(key(KeyCode::Char(c), KeyModifiers::NONE), 80);
        }
        assert_eq!(second.buffer.content(), "refactor parser module");
        second.handle(key(KeyCode::Enter, KeyModifiers::NONE), 80);
        assert!(second.search.is_none());
        assert_eq!(second.buffer.content(), "refactor parser module");

        // Esc cancels reverse search and restores unsent draft.
        second.set_draft("keep draft").unwrap();
        second.handle(key(KeyCode::Char('r'), KeyModifiers::CONTROL), 80);
        second.handle(key(KeyCode::Char('w'), KeyModifiers::NONE), 80);
        second.handle(key(KeyCode::Esc, KeyModifiers::NONE), 80);
        assert_eq!(second.buffer.content(), "keep draft");
    }

    #[test]
    fn readline_bindings_and_shift_enter_and_external_editor_work() {
        let mut editor = Composer::default();
        editor.insert("alpha beta gamma");
        editor.handle(key(KeyCode::Left, KeyModifiers::ALT), 80);
        editor.handle(key(KeyCode::Char('d'), KeyModifiers::ALT), 80);
        assert_eq!(editor.buffer.content(), "alpha beta ");

        editor.handle(key(KeyCode::Backspace, KeyModifiers::ALT), 80);
        assert_eq!(editor.buffer.content(), "alpha ");

        editor.handle(key(KeyCode::Enter, KeyModifiers::SHIFT), 80);
        editor.insert("line two");
        assert_eq!(editor.buffer.content(), "alpha \nline two");

        editor.handle(key(KeyCode::Char('b'), KeyModifiers::ALT), 80);
        editor.handle(key(KeyCode::Char('f'), KeyModifiers::ALT), 80);
        assert_eq!(editor.buffer.draft.cursor, editor.buffer.draft.atoms.len());

        assert!(matches!(
            editor.handle(key(KeyCode::Char('g'), KeyModifiers::CONTROL), 80),
            Outcome::ExternalEditor
        ));
    }

    #[test]
    fn inline_at_file_picker_inserts_file_chip_and_expands_content() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::write(ws.path().join("src/widget.rs"), "pub fn draw() {}\n").unwrap();

        let mut editor = Composer::with_context(Some(ws.path().to_path_buf()), None);
        editor.insert("inspect @wid");
        assert!(
            editor
                .menu()
                .iter()
                .any(|line| line.contains("@src/widget.rs"))
        );
        assert!(matches!(
            editor.handle(key(KeyCode::Enter, KeyModifiers::NONE), 80),
            Outcome::Continue
        ));
        assert_eq!(editor.buffer.content(), "inspect @src/widget.rs ");
        assert_eq!(editor.buffer.files(), 1);

        let expanded =
            file_picker::expand_attached_files(ws.path(), &editor.buffer.attached_files());
        assert_eq!(expanded.attached, vec!["src/widget.rs"]);
        assert!(expanded.appendix.contains("pub fn draw() {}"));
    }

    #[test]
    fn inline_at_file_picker_converts_image_files_into_live_image_chips() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("assets")).unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(320u32.to_be_bytes());
        png.extend(240u32.to_be_bytes());
        png.extend([8, 6, 0, 0, 0]);
        std::fs::write(ws.path().join("assets/my logo.png"), &png).unwrap();

        let mut editor = Composer::with_context(Some(ws.path().to_path_buf()), None);
        editor.insert("check @logo");
        assert!(
            editor
                .menu()
                .iter()
                .any(|line| line.contains("@assets/my logo.png"))
        );
        editor.handle(key(KeyCode::Tab, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.images(), 1);
        assert_eq!(editor.buffer.files(), 0);
        // Emits plain quoted path (no leading `@`) so `interactive::images::extract` attaches it.
        assert_eq!(editor.buffer.content(), "check \"assets/my logo.png\" ");
        let display: String = editor
            .buffer
            .draft
            .atoms
            .iter()
            .map(|a| a.display())
            .collect();
        assert!(display.contains("[image 1 · 320×240]"), "{display}");
    }

    #[test]
    fn unsubmitted_clipboard_temp_images_are_cleaned_up_on_submit_and_drop() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("builder-clipboard-kept.png");
        let discarded = dir.path().join("builder-clipboard-discarded.png");
        let on_drop = dir.path().join("builder-clipboard-drop.png");
        std::fs::write(&kept, b"png").unwrap();
        std::fs::write(&discarded, b"png").unwrap();
        std::fs::write(&on_drop, b"png").unwrap();

        {
            let mut editor = Composer::default();
            editor.pending_clipboard_images.push(kept.clone());
            editor.pending_clipboard_images.push(discarded.clone());
            editor.cleanup_unsubmitted_clipboard_images(&format!("look at {}", kept.display()));
            assert!(kept.exists(), "submitted temp file stays for images::load");
            assert!(!discarded.exists(), "discarded temp file was removed");

            editor.pending_clipboard_images.push(on_drop.clone());
        }
        assert!(
            !on_drop.exists(),
            "temp file left in dropped composer was removed"
        );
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

    #[test]
    fn ctrl_k_lists_commands_and_gives_the_draft_back() {
        let ctrl_k = || key(KeyCode::Char('k'), KeyModifiers::CONTROL);
        let mut editor = Composer::default();
        editor.insert("fix the parser");
        editor.handle(ctrl_k(), 80);
        let all = editor.popup_rows().len();
        editor.insert("stat");
        let rows = editor.popup_rows();
        assert!(rows.len() < all, "typing narrows the list");
        assert!(rows[0].text.contains("/status"), "{rows:?}");
        editor.handle(key(KeyCode::Enter, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content().trim(), "/status");
        editor.handle(key(KeyCode::Esc, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content(), "fix the parser");

        editor.handle(ctrl_k(), 80);
        editor.handle(ctrl_k(), 80);
        assert_eq!(editor.buffer.content(), "fix the parser");
        editor.handle(ctrl_k(), 80);
        editor.handle(key(KeyCode::Char('c'), KeyModifiers::CONTROL), 80);
        assert_eq!(editor.buffer.content(), "fix the parser");

        // Typing `/` after opening the palette must not double it to `//`.
        editor.handle(ctrl_k(), 80);
        editor.insert("/");
        editor.insert("rou");
        assert_eq!(editor.buffer.content(), "/rou");
        let rows = editor.popup_rows();
        assert!(rows[0].text.contains("/routing"), "{rows:?}");
        // Backspacing the leading `/` and typing plain text still filters commands.
        editor.buffer.clear();
        editor.insert("rou");
        let rows = editor.popup_rows();
        assert!(rows[0].text.contains("/routing"), "{rows:?}");
        editor.handle(key(KeyCode::Enter, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content().trim(), "/routing");
        // What names no command is not sent, with or without the `/`.
        editor.buffer.clear();
        editor.insert("zzqqxx");
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            editor.handle(enter.clone(), 80),
            Outcome::Continue
        ));
        editor.buffer.clear();
        editor.insert("fork the parser work");
        assert!(matches!(editor.handle(enter, 80), Outcome::Submit));
        assert_eq!(editor.buffer.content(), "/fork the parser work");
        editor.handle(key(KeyCode::Esc, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content(), "fix the parser");

        editor.buffer.clear();
        let mut release = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        editor.handle(Event::Key(release), 80);
        assert!(editor.buffer.is_empty());

        // Ctrl+K opens the palette even when cursor is mid-line and restores the draft on Esc.
        editor.insert("alpha beta gamma");
        editor.handle(key(KeyCode::Left, KeyModifiers::ALT), 80);
        editor.handle(ctrl_k(), 80);
        assert!(editor.palette.is_some());
        assert!(!editor.popup_rows().is_empty());
        editor.handle(key(KeyCode::Esc, KeyModifiers::NONE), 80);
        assert!(editor.palette.is_none());
        assert_eq!(editor.buffer.content(), "alpha beta gamma");

        // Ctrl+K also opens the palette when the subagent panel is focused.
        editor.panel.focused = true;
        editor.handle(ctrl_k(), 80);
        assert!(!editor.panel.focused);
        assert!(editor.palette.is_some());
    }

    #[test]
    fn at_picker_preserves_line_anchor_and_match_highlights() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::write(ws.path().join("src/auth.rs"), "line1\nline2\nline3\n").unwrap();
        let mut editor = Composer::with_context(Some(ws.path().to_path_buf()), None);
        editor.insert("check @auth#1-2");
        let rows = editor.popup_rows();
        assert!(!rows.is_empty());
        assert_eq!(rows[0].anchor_hint.as_deref(), Some("#1-2"));
        assert!(!rows[0].match_indices.is_empty());

        editor.handle(key(KeyCode::Tab, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content(), "check @src/auth.rs#1-2 ");
        let expanded =
            file_picker::expand_attached_files(ws.path(), &editor.buffer.attached_files());
        assert!(expanded.appendix.contains("line1\nline2"));
        assert!(!expanded.appendix.contains("line3"));
    }

    #[test]
    fn queued_prompts_go_back_to_the_draft_and_images_get_a_preview() {
        let _ = type_ahead(&Event::Paste("queued turn".into()));
        assert_eq!(
            type_ahead(&key(KeyCode::Enter, KeyModifiers::NONE)).as_deref(),
            Some("queued turn")
        );
        assert_eq!(peek_queued_prompts(), vec!["queued turn"]);
        recall_queued_prompts();
        assert_eq!(pop_queued_prompt(), None);
        assert_eq!(take_typed_ahead(), "queued turn");

        // A palette open when the turn ends stays open in the composer.
        let _ = type_ahead(&Event::Paste("follow up task".into()));
        toggle_turn_palette();
        let _ = type_ahead(&Event::Paste("sta".into()));
        let mut editor = Composer::default();
        editor.take_over_typed_ahead();
        assert!(editor.palette.is_some());
        editor.insert("tus");
        assert_eq!(editor.buffer.content(), "/status");
        editor.handle(key(KeyCode::Esc, KeyModifiers::NONE), 80);
        assert_eq!(editor.buffer.content(), "follow up task");

        let ws = tempfile::tempdir().unwrap();
        let png: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
            0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, b'I',
            b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0, 5, 0, 1, 0xff,
            0x89, 0x99, 0x3d, 0x1d, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ];
        let img_path = ws.path().join("shot.png");
        std::fs::write(&img_path, png).unwrap();
        let mut editor = Composer::with_context(Some(ws.path().to_path_buf()), None);
        editor.insert("see @shot");
        editor.handle(key(KeyCode::Tab, KeyModifiers::NONE), 80);
        assert_eq!(editor.image_previews.len(), 1);
        assert_eq!(editor.image_previews[0].name, "shot.png");
    }
}
