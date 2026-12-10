//! The `/memory` chooser and the full-screen memory manager.
//!
//! The chooser only reports which action the user picked; enabling a backend,
//! downloading a model and saving configuration stay in the app, so a long
//! setup runs with the menu closed and normal progress output visible. The
//! manager reads and changes notes only through [`Memories`], so it never
//! touches storage and follows the same rules as `builder memory`.
use super::layout::{clip, ellipsize, wrap};
use super::menu::{self, Screen, Value, View};
use crate::memory::ops::{self, Entry, KEY_LIMIT, Memories, MemoryError, Scope, TEXT_LIMIT};
use crate::ui::{memory as present, safe, theme};
use builder_core::config::{EmbeddingBackend, MemorySettings};
use console::measure_text_width;
use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    queue,
    terminal::{self, Clear, ClearType},
};
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;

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

// ---------------------------------------------------------------------------
// The manager
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScopeFilter {
    All,
    Project,
    User,
}

impl ScopeFilter {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Project,
            Self::Project => Self::User,
            Self::User => Self::All,
        }
    }

    fn admits(self, scope: Scope) -> bool {
        match self {
            Self::All => true,
            Self::Project => scope == Scope::Project,
            Self::User => scope == Scope::User,
        }
    }
}

fn scope_tag(scope: Scope) -> &'static str {
    match scope {
        Scope::Project => "proj",
        Scope::User => "@user",
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum InputMode {
    Normal,
    Search,
    AddKey(String),
    AddText { key: String, text: String },
    ConfirmForget { scope: Scope, key: String },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
}

#[derive(Clone, Debug)]
pub struct ManagerState {
    backend: String,
    entries: Vec<Entry>,
    /// What the filter matches against, lowercased, one per entry in the same
    /// order; rebuilt whenever `entries` is.
    search_texts: Vec<String>,
    scope_filter: ScopeFilter,
    search_query: String,
    mode: InputMode,
    selected: usize,
    scroll: usize,
    /// How many list rows the screen shows, as last set by [`ManagerState::fit`].
    window: usize,
    toast: Option<(ToastKind, String)>,
}

/// The detail lines under the list and the list's own height on a screen of
/// `rows` rows.
fn layout(rows: u16) -> (usize, usize) {
    let height = rows.max(14) as usize;
    let detail_lines = if height >= 24 { 4 } else { 2 };
    (detail_lines, height.saturating_sub(9 + detail_lines).max(3))
}

/// The text the filter matches an entry against: its key, text, tags, scope
/// tag and evidence paths.
fn search_text(entry: &Entry) -> String {
    format!(
        "{} {} {} {} {}",
        entry.memory.key,
        entry.memory.text,
        present::tags(&entry.memory),
        scope_tag(entry.scope),
        entry
            .memory
            .evidence
            .iter()
            .map(|e| e.path.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    )
    .to_lowercase()
}

fn printable(key: &KeyEvent, c: char) -> bool {
    !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && !c.is_control()
}

impl ManagerState {
    pub fn load(notes: &dyn Memories, settings: &MemorySettings) -> Result<Self, MemoryError> {
        let mut state = Self {
            backend: present::backend_label(settings).to_owned(),
            entries: Vec::new(),
            search_texts: Vec::new(),
            scope_filter: ScopeFilter::All,
            search_query: String::new(),
            mode: InputMode::Normal,
            selected: 0,
            scroll: 0,
            window: layout(0).1,
            toast: None,
        };
        state.reload(notes, None)?;
        Ok(state)
    }

    fn reload(
        &mut self,
        notes: &dyn Memories,
        keep: Option<(Scope, &str)>,
    ) -> Result<(), MemoryError> {
        let mut entries = notes.list(Scope::Project)?;
        entries.extend(notes.list(Scope::User)?);
        // Pinned notes first; the store's recency order holds within each group.
        entries.sort_by_key(|entry| !entry.memory.pinned);
        self.search_texts = entries.iter().map(search_text).collect();
        self.entries = entries;
        let visible = self.visible();
        self.selected = keep
            .and_then(|(scope, key)| {
                visible.iter().position(|&index| {
                    self.entries[index].scope == scope && self.entries[index].memory.key == key
                })
            })
            .unwrap_or_else(|| self.selected.min(visible.len().saturating_sub(1)));
        self.settle();
        Ok(())
    }

    /// Tell the state how tall the screen is, so the list scrolls to fit it.
    pub fn fit(&mut self, rows: u16) {
        self.window = layout(rows).1;
        self.settle();
    }

    /// Keep the selection on an entry and in the window, one row from its edge.
    /// Called after everything that can move the selection or change the list.
    fn settle(&mut self) {
        let len = self.visible().len();
        self.selected = self.selected.min(len.saturating_sub(1));
        let margin = 1usize.min(self.window.saturating_sub(1) / 2);
        let lowest = (self.selected + margin + 1).saturating_sub(self.window);
        let highest = self.selected.saturating_sub(margin).max(lowest);
        self.scroll = self
            .scroll
            .clamp(lowest, highest)
            .min(len.saturating_sub(self.window));
    }

    /// Show `done`, or say plainly that the list could not be reloaded after it.
    fn finished(&mut self, notes: &dyn Memories, keep: Option<(Scope, &str)>, done: String) {
        self.toast = Some(match self.reload(notes, keep) {
            Ok(()) => (ToastKind::Success, done),
            Err(error) => (
                ToastKind::Warning,
                format!(
                    "{done}, but the list could not be reloaded and may be out of date: {error}"
                ),
            ),
        });
    }

    fn failed(&mut self, what: &str, error: MemoryError) {
        self.toast = Some((ToastKind::Warning, format!("{what}: {error}")));
    }

    pub fn counts(&self) -> (usize, usize) {
        let project = self
            .entries
            .iter()
            .filter(|e| e.scope == Scope::Project)
            .count();
        (project, self.entries.len() - project)
    }

    /// Indices of the entries the scope tab and filter text admit.
    fn visible(&self) -> Vec<usize> {
        let query = self.search_query.trim().to_lowercase();
        let terms: Vec<&str> = query.split_whitespace().collect();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| self.scope_filter.admits(entry.scope))
            .filter(|(index, _)| {
                let haystack = &self.search_texts[*index];
                terms.iter().all(|term| haystack.contains(term))
            })
            .map(|(index, _)| index)
            .collect()
    }

    pub fn selected_entry(&self) -> Option<&Entry> {
        self.visible()
            .get(self.selected)
            .map(|&index| &self.entries[index])
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.visible().len();
        self.selected = if len == 0 {
            0
        } else {
            self.selected.saturating_add_signed(delta).min(len - 1)
        };
    }

    // --- actions, shared by the keyboard and the plain-text fallback ---

    fn toggle_pin(&mut self, notes: &mut dyn Memories) {
        let Some(entry) = self.selected_entry().cloned() else {
            self.toast = Some((ToastKind::Info, "No memory selected to pin".into()));
            return;
        };
        let key = entry.memory.key.clone();
        match notes.set_pinned(entry.scope, &key, !entry.memory.pinned) {
            Ok(saved) => {
                let done = format!(
                    "{} '{}' (rev #{})",
                    if saved.pinned { "Pinned" } else { "Unpinned" },
                    saved.key,
                    saved.revision
                );
                self.finished(notes, Some((entry.scope, &key)), done);
            }
            Err(error) => self.failed(&format!("Could not change the pin on '{key}'"), error),
        }
    }

    fn forget(&mut self, notes: &mut dyn Memories, scope: Scope, key: &str) {
        match notes.forget(scope, key) {
            Ok(_) => self.finished(
                notes,
                None,
                format!("Forgot '{key}' (audit history retained)"),
            ),
            Err(error) => self.failed(&format!("Could not forget '{key}'"), error),
        }
    }

    fn consolidate(&mut self, notes: &mut dyn Memories) {
        match notes.consolidate() {
            Ok(report) => self.finished(notes, None, present::consolidation_summary(&report)),
            Err(error) => self.failed("Consolidation failed", error),
        }
    }

    /// Save an `@user` preference. Returns whether it was saved.
    fn save_preference(&mut self, notes: &mut dyn Memories, key: &str, text: &str) -> bool {
        match notes.remember(key, text) {
            Ok(saved) => {
                if self.scope_filter == ScopeFilter::Project {
                    self.scope_filter = ScopeFilter::All;
                }
                let done = format!(
                    "Saved @user preference '{}' (rev #{})",
                    saved.key, saved.revision
                );
                self.finished(notes, Some((Scope::User, &saved.key)), done);
                true
            }
            Err(error) => {
                self.failed(&format!("Could not save '{key}'"), error);
                false
            }
        }
    }

    /// Apply one key event. Returns `true` when the manager should exit.
    pub fn handle_key(&mut self, key: KeyEvent, notes: &mut dyn Memories) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'd'))
        {
            return true;
        }
        let mut quit = false;
        match std::mem::replace(&mut self.mode, InputMode::Normal) {
            InputMode::Normal => quit = self.normal_key(key, notes),
            InputMode::Search => self.search_key(key),
            InputMode::AddKey(buffer) => self.add_key_key(key, buffer),
            InputMode::AddText { key: name, text } => self.add_text_key(key, notes, name, text),
            InputMode::ConfirmForget { scope, key: name } => {
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    self.forget(notes, scope, &name);
                } else {
                    self.toast = Some((ToastKind::Info, "Forget cancelled".into()));
                }
            }
        }
        self.settle();
        quit
    }

    fn normal_key(&mut self, key: KeyEvent, notes: &mut dyn Memories) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return true,
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = self.visible().len().saturating_sub(1),
            KeyCode::Tab => {
                self.scope_filter = self.scope_filter.next();
                self.selected = 0;
                self.scroll = 0;
            }
            KeyCode::Char('/') => {
                self.mode = InputMode::Search;
                self.toast = None;
            }
            KeyCode::Char('p') => self.toggle_pin(notes),
            KeyCode::Char('a') => {
                self.mode = InputMode::AddKey(String::new());
                self.toast = None;
            }
            KeyCode::Char('d') => match self.selected_entry() {
                Some(entry) => {
                    self.mode = InputMode::ConfirmForget {
                        scope: entry.scope,
                        key: entry.memory.key.clone(),
                    };
                    self.toast = None;
                }
                None => self.toast = Some((ToastKind::Info, "No memory selected to forget".into())),
            },
            KeyCode::Char('c') => self.consolidate(notes),
            _ => {}
        }
        false
    }

    fn search_key(&mut self, key: KeyEvent) {
        self.mode = InputMode::Search;
        match key.code {
            KeyCode::Esc => {
                self.search_query.clear();
                self.mode = InputMode::Normal;
                self.selected = 0;
                self.scroll = 0;
                self.toast = Some((ToastKind::Info, "Search cleared".into()));
            }
            KeyCode::Enter => {
                self.mode = InputMode::Normal;
                self.selected = self.selected.min(self.visible().len().saturating_sub(1));
                if !self.search_query.trim().is_empty() {
                    let count = self.visible().len();
                    self.toast = Some((
                        ToastKind::Info,
                        format!("Filter '{}' ({count} matches)", self.search_query.trim()),
                    ));
                }
            }
            KeyCode::Backspace => {
                self.search_query.pop();
                self.selected = 0;
            }
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Char(c) if printable(&key, c) && ops::fits(&self.search_query, c, 120) => {
                self.search_query.push(c);
                self.selected = 0;
            }
            _ => {}
        }
    }

    fn add_key_key(&mut self, key: KeyEvent, mut buffer: String) {
        self.mode = InputMode::AddKey(String::new());
        match key.code {
            KeyCode::Esc => {
                self.mode = InputMode::Normal;
                self.toast = Some((ToastKind::Info, "Add cancelled".into()));
                return;
            }
            KeyCode::Enter => {
                let name = buffer.trim().to_owned();
                if name.is_empty() {
                    self.toast =
                        Some((ToastKind::Warning, "Preference key cannot be empty".into()));
                } else {
                    self.toast = None;
                    self.mode = InputMode::AddText {
                        key: name,
                        text: String::new(),
                    };
                    return;
                }
            }
            KeyCode::Backspace => {
                buffer.pop();
            }
            KeyCode::Char(c) if printable(&key, c) => {
                if ops::fits(&buffer, c, KEY_LIMIT) {
                    buffer.push(c);
                } else {
                    self.toast = Some((
                        ToastKind::Info,
                        format!("A key holds at most {KEY_LIMIT} bytes"),
                    ));
                }
            }
            _ => {}
        }
        self.mode = InputMode::AddKey(buffer);
    }

    fn add_text_key(
        &mut self,
        key: KeyEvent,
        notes: &mut dyn Memories,
        name: String,
        mut text: String,
    ) {
        match key.code {
            KeyCode::Esc => {
                self.toast = Some((ToastKind::Info, "Add cancelled".into()));
                return;
            }
            KeyCode::Enter => {
                let trimmed = text.trim().to_owned();
                if trimmed.is_empty() {
                    self.toast =
                        Some((ToastKind::Warning, "Preference text cannot be empty".into()));
                } else if self.save_preference(notes, &name, &trimmed) {
                    return;
                }
            }
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char(c) if printable(&key, c) => {
                if ops::fits(&text, c, TEXT_LIMIT) {
                    text.push(c);
                } else {
                    self.toast = Some((
                        ToastKind::Info,
                        format!("A preference holds at most {TEXT_LIMIT} bytes"),
                    ));
                }
            }
            _ => {}
        }
        // A failed save keeps the form, so the text is not lost.
        self.mode = InputMode::AddText { key: name, text };
    }
}

// --- rendering ---

/// The full-screen frame as terminal lines, each at most `columns` cells wide.
/// It only reads `state`; [`ManagerState::fit`] and the keys keep the selection
/// and scroll where the frame needs them.
pub fn render_manager(state: &ManagerState, columns: u16, rows: u16) -> Vec<String> {
    let width = (columns.clamp(40, 124) as usize).saturating_sub(4).max(36);
    let inner = width.saturating_sub(4).max(32);
    let (detail_lines, list_height) = layout(rows);
    let visible = state.visible();

    let mut lines = vec![top_bar(state, width)];
    lines.push(framed(&tab_row(state, &visible, inner), inner));
    lines.push(rule('├', '┤', width));
    lines.extend(list_rows(state, &visible, inner, list_height));
    lines.extend(detail_rows(state, width, inner, detail_lines));
    lines.push(rule('├', '┤', width));
    lines.push(framed(&footer(state, inner), inner));
    lines.push(rule('╰', '╯', width));
    lines
}

fn rule(left: char, right: char, width: usize) -> String {
    theme::border(&format!(
        "{left}{}{right}",
        "─".repeat(width.saturating_sub(2))
    ))
}

fn titled_rule(left: char, right: char, title: &str, meta: &str, width: usize) -> String {
    let meta = ellipsize(meta, width.saturating_sub(title.width() + 9));
    let fill = width
        .saturating_sub(title.width() + meta.width() + 8)
        .max(1);
    format!(
        "{}{}{}{}{}",
        theme::border(&format!("{left}─ ")),
        theme::accent(title),
        theme::border(&format!(" {} ", "─".repeat(fill))),
        theme::muted(&meta),
        theme::border(&format!(" ─{right}")),
    )
}

fn framed(content: &str, inner: usize) -> String {
    let pad = inner.saturating_sub(measure_text_width(content));
    format!(
        "{}{content}{}{}",
        theme::border("│ "),
        " ".repeat(pad),
        theme::border(" │"),
    )
}

fn top_bar(state: &ManagerState, width: usize) -> String {
    let (project, user) = state.counts();
    titled_rule(
        '╭',
        '╮',
        "Memory Manager",
        &format!("{} · {project} project · {user} @user", state.backend),
        width,
    )
}

fn tab_row(state: &ManagerState, visible: &[usize], inner: usize) -> String {
    let tab = |label: &str, filter: ScopeFilter| {
        let raw = format!("[{label}]");
        if state.scope_filter == filter {
            theme::selected(&raw)
        } else {
            theme::muted(&raw)
        }
    };
    let tabs = format!(
        "{}{}{}{}{}",
        tab("All", ScopeFilter::All),
        theme::border(" · "),
        tab("Project", ScopeFilter::Project),
        theme::border(" · "),
        tab("@user", ScopeFilter::User),
    );
    let position = if state.mode == InputMode::Search {
        format!("/ {}▏", safe(&state.search_query))
    } else if !state.search_query.trim().is_empty() {
        format!(
            "filter: {} ({}/{})",
            safe(state.search_query.trim()),
            if visible.is_empty() {
                0
            } else {
                state.selected + 1
            },
            visible.len()
        )
    } else if visible.is_empty() {
        "0 items".into()
    } else {
        format!("{}/{}", state.selected + 1, visible.len())
    };
    let room = inner.saturating_sub(measure_text_width(&tabs) + 2);
    let position = ellipsize(&position, room);
    let gap = inner.saturating_sub(measure_text_width(&tabs) + position.width());
    format!("{tabs}{}{}", " ".repeat(gap), theme::muted(&position))
}

fn list_rows(state: &ManagerState, visible: &[usize], inner: usize, height: usize) -> Vec<String> {
    let mut rows = Vec::with_capacity(height);
    if visible.is_empty() {
        let message = if state.search_query.trim().is_empty() {
            "No memories stored yet · press a to add an @user preference".to_owned()
        } else {
            format!(
                "No memories match '{}' in this scope (press / then Esc to clear)",
                safe(state.search_query.trim())
            )
        };
        rows.push(framed(&theme::muted(&ellipsize(&message, inner)), inner));
    }
    for (position, &index) in visible.iter().enumerate().skip(state.scroll).take(height) {
        rows.push(framed(
            &memory_row(&state.entries[index], position == state.selected, inner),
            inner,
        ));
    }
    while rows.len() < height {
        rows.push(framed("", inner));
    }
    rows
}

/// Cells before and after a row's key and preview.
const ROW_PREFIX: usize = 2 + 1 + 1 + 10 + 1 + 5 + 2;
const ROW_SUFFIX: usize = 2 + 4;

fn memory_row(entry: &Entry, selected: bool, width: usize) -> String {
    let memory = &entry.memory;
    let budget = width.saturating_sub(ROW_PREFIX + ROW_SUFFIX).max(6);
    let preview = safe(&memory.text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let key = ellipsize(&safe(&memory.key), (budget / 2).clamp(6, 26).min(budget));
    let room = budget.saturating_sub(key.width());
    let preview = if room >= 5 {
        format!(" · {}", ellipsize(&preview, room - 3))
    } else {
        String::new()
    };
    let pad = " ".repeat(budget.saturating_sub(key.width() + preview.width()));
    let pin = if memory.pinned { "★" } else { " " };
    let kind = format!("{:<10}", ops::kind_name(memory.kind));
    let scope = format!("{:<5}", scope_tag(entry.scope));
    let percent = format!("{:>4}", format!("{}%", entry.percent()));
    if selected {
        let line = format!("› {pin} {kind} {scope}  {key}{preview}{pad}  {percent}");
        let line = clip(&line, width);
        let fill = " ".repeat(width.saturating_sub(line.width()));
        return theme::selected(&format!("{line}{fill}"));
    }
    format!(
        "  {} {} {}  {}{}{pad}  {}",
        if memory.pinned {
            theme::accent(pin)
        } else {
            pin.into()
        },
        theme::muted(&kind),
        if entry.scope == Scope::User {
            theme::accent(&scope)
        } else {
            theme::muted(&scope)
        },
        theme::title(&key),
        theme::muted(&preview),
        theme::muted(&percent),
    )
}

fn detail_rows(state: &ManagerState, width: usize, inner: usize, text_lines: usize) -> Vec<String> {
    let Some(entry) = state.selected_entry() else {
        let mut rows = vec![titled_rule('├', '┤', "Details", "", width)];
        rows.extend((0..text_lines + 2).map(|_| framed("", inner)));
        return rows;
    };
    let memory = &entry.memory;
    let mut rows = vec![titled_rule(
        '├',
        '┤',
        "Details",
        &format!("rev #{} · {}%", memory.revision, entry.percent()),
        width,
    )];
    let wrapped = wrap(&safe(&memory.text), inner);
    for index in 0..text_lines {
        let line = match wrapped.get(index) {
            Some(line) if index + 1 == text_lines && wrapped.len() > text_lines => {
                ellipsize(&format!("{line}…"), inner)
            }
            Some(line) => line.clone(),
            None => String::new(),
        };
        rows.push(framed(&line, inner));
    }
    let evidence = if memory.evidence.is_empty() {
        "no evidence".to_owned()
    } else {
        let paths: Vec<String> = memory
            .evidence
            .iter()
            .take(3)
            .map(|e| safe(&e.path))
            .collect();
        let more = memory.evidence.len().saturating_sub(3);
        format!(
            "{} sources ({}{})",
            memory.evidence.len(),
            paths.join(", "),
            if more > 0 {
                format!(" +{more}")
            } else {
                String::new()
            }
        )
    };
    let first = ellipsize(
        &format!(
            "key: {}  ·  {}  ·  scope: {}  ·  {evidence}",
            safe(&memory.key),
            present::tags(memory),
            entry.scope.label()
        ),
        inner,
    );
    let origin = if memory.origin_session.is_empty() {
        "manual".to_owned()
    } else {
        safe(&memory.origin_session).chars().take(8).collect()
    };
    let created = if memory.created_at.is_empty() {
        "-".to_owned()
    } else {
        safe(&memory.created_at)
    };
    let second = ellipsize(&format!("origin: {origin}  ·  created: {created}"), inner);
    rows.push(framed(&theme::muted(&first), inner));
    rows.push(framed(&theme::muted(&second), inner));
    rows
}

fn footer(state: &ManagerState, inner: usize) -> String {
    match &state.mode {
        InputMode::Search => theme::title(&ellipsize(
            &format!(
                "/ Search: {}▏   (enter keep · esc clear)",
                safe(&state.search_query)
            ),
            inner,
        )),
        InputMode::AddKey(buffer) => theme::accent(&ellipsize(
            &format!(
                "+ New @user key: {}▏   (enter next · esc cancel)",
                safe(buffer)
            ),
            inner,
        )),
        InputMode::AddText { key, text } => theme::accent(&ellipsize(
            &format!(
                "+ '{}' text: {}▏   (enter save · esc cancel)",
                safe(key),
                safe(text)
            ),
            inner,
        )),
        InputMode::ConfirmForget { scope, key } => theme::warning(&ellipsize(
            &format!(
                "Press y to forget '{}' from {} (any other key cancels)",
                safe(key),
                scope.label()
            ),
            inner,
        )),
        InputMode::Normal => match &state.toast {
            Some((kind, message)) => {
                let message = ellipsize(&safe(message), inner);
                match kind {
                    ToastKind::Success => theme::success(&message),
                    ToastKind::Warning => theme::warning(&message),
                    ToastKind::Info => theme::muted(&message),
                }
            }
            None => paint_hint(&fit_hint(
                "↑↓/jk move · tab scope · / filter · p pin · a add · d forget · c consolidate · esc/q exit",
                inner,
            )),
        },
    }
}

fn fit_hint(hint: &str, width: usize) -> String {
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

fn paint_hint(hint: &str) -> String {
    hint.split(" · ")
        .map(|part| match part.split_once(' ') {
            Some((key, description)) => {
                format!("{} {}", theme::title(key), theme::muted(description))
            }
            None => theme::muted(part),
        })
        .collect::<Vec<_>>()
        .join(&theme::border(" · "))
}

/// A line-oriented view for `--plain` terminals.
pub fn render_plain_view(state: &ManagerState) -> String {
    let (project, user) = state.counts();
    let scope = match state.scope_filter {
        ScopeFilter::All => "All",
        ScopeFilter::Project => "Project",
        ScopeFilter::User => "@user",
    };
    let mut out = format!(
        "\nMemory Manager · {} · {project} project · {user} @user · scope: [{scope}]\n",
        state.backend
    );
    if !state.search_query.trim().is_empty() {
        out.push_str(&format!("Filter: {}\n", safe(state.search_query.trim())));
    }
    let visible = state.visible();
    if visible.is_empty() {
        out.push_str("  (no matching memories)\n");
    }
    for (position, &index) in visible.iter().enumerate() {
        let entry = &state.entries[index];
        let preview = ellipsize(
            &safe(&entry.memory.text)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            56,
        );
        out.push_str(&format!(
            "  {:>2}. {} {:<5} {:>3}%  {} — {preview}\n",
            position + 1,
            safe(&present::tags(&entry.memory)),
            scope_tag(entry.scope),
            entry.percent(),
            safe(&entry.memory.key),
        ));
    }
    if let Some((_, message)) = &state.toast {
        out.push_str(&format!("  > {}\n", safe(message)));
    }
    out
}

/// Run the manager until the user leaves it.
pub fn manage(notes: &mut dyn Memories, settings: &MemorySettings, plain: bool) -> io::Result<()> {
    let mut state = ManagerState::load(notes, settings).map_err(io::Error::other)?;
    if plain {
        return plain_manage(&mut state, notes);
    }
    let _screen = Screen::enter()?;
    loop {
        let (columns, rows) = terminal::size()?;
        state.fit(rows);
        let lines = render_manager(&state, columns, rows);
        let mut out = io::stdout().lock();
        queue!(
            out,
            terminal::BeginSynchronizedUpdate,
            cursor::MoveTo(0, 0),
            Clear(ClearType::All)
        )?;
        for (row, line) in lines.iter().take(rows.max(1) as usize).enumerate() {
            queue!(out, cursor::MoveTo(0, row as u16))?;
            write!(out, "  {line}")?;
        }
        queue!(out, terminal::EndSynchronizedUpdate)?;
        out.flush()?;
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
    use super::*;
    use crate::memory::ConsolidationReport;
    use builder_core::memory::{Evidence, EvidenceKind, Memory, MemoryKind, digest};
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
