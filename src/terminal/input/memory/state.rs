//! The memory manager's state: the loaded notes, the filter, the selection and
//! scroll, and what each key does to them. It reads and changes notes only
//! through [`Memories`].
use crate::terminal::ui::memory as present;
use builder_app::memory::ops::{self, Entry, KEY_LIMIT, Memories, MemoryError, Scope, TEXT_LIMIT};
use builder_config::MemorySettings;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ScopeFilter {
    All,
    Project,
    User,
}

impl ScopeFilter {
    pub(super) fn next(self) -> Self {
        match self {
            Self::All => Self::Project,
            Self::Project => Self::User,
            Self::User => Self::All,
        }
    }

    pub(super) fn admits(self, scope: Scope) -> bool {
        match self {
            Self::All => true,
            Self::Project => scope == Scope::Project,
            Self::User => scope == Scope::User,
        }
    }
}

pub(super) fn scope_tag(scope: Scope) -> &'static str {
    match scope {
        Scope::Project => "proj",
        Scope::User => "@user",
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum InputMode {
    Normal,
    Search,
    AddKey(String),
    AddText { key: String, text: String },
    ConfirmForget { scope: Scope, key: String },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ToastKind {
    Info,
    Success,
    Warning,
}

#[derive(Clone, Debug)]
pub(super) struct ManagerState {
    pub(super) backend: String,
    pub(super) entries: Vec<Entry>,
    /// What the filter matches against, lowercased, one per entry in the same
    /// order; rebuilt whenever `entries` is.
    pub(super) search_texts: Vec<String>,
    pub(super) scope_filter: ScopeFilter,
    pub(super) search_query: String,
    pub(super) mode: InputMode,
    pub(super) selected: usize,
    pub(super) scroll: usize,
    /// How many list rows the screen shows, as last set by [`ManagerState::fit`].
    pub(super) window: usize,
    pub(super) toast: Option<(ToastKind, String)>,
}

/// The detail lines under the list and the list's own height on a screen of
/// `rows` rows.
pub(super) fn layout(rows: u16) -> (usize, usize) {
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
    pub(super) fn load(
        notes: &dyn Memories,
        settings: &MemorySettings,
    ) -> Result<Self, MemoryError> {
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

    /// Whether letters are text here, not commands.
    pub(super) fn takes_text(&self) -> bool {
        matches!(
            self.mode,
            InputMode::Search | InputMode::AddKey(_) | InputMode::AddText { .. }
        )
    }

    /// Tell the state how tall the screen is, so the list scrolls to fit it.
    pub(super) fn fit(&mut self, rows: u16) {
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

    pub(super) fn counts(&self) -> (usize, usize) {
        let project = self
            .entries
            .iter()
            .filter(|e| e.scope == Scope::Project)
            .count();
        (project, self.entries.len() - project)
    }

    /// Indices of the entries the scope tab and filter text admit.
    pub(super) fn visible(&self) -> Vec<usize> {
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

    pub(super) fn selected_entry(&self) -> Option<&Entry> {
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

    pub(super) fn toggle_pin(&mut self, notes: &mut dyn Memories) {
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

    pub(super) fn forget(&mut self, notes: &mut dyn Memories, scope: Scope, key: &str) {
        match notes.forget(scope, key) {
            Ok(_) => self.finished(
                notes,
                None,
                format!("Forgot '{key}' (audit history retained)"),
            ),
            Err(error) => self.failed(&format!("Could not forget '{key}'"), error),
        }
    }

    pub(super) fn consolidate(&mut self, notes: &mut dyn Memories) {
        match notes.consolidate() {
            Ok(report) => self.finished(notes, None, present::consolidation_summary(&report)),
            Err(error) => self.failed("Consolidation failed", error),
        }
    }

    /// Save an `@user` preference. Returns whether it was saved.
    pub(super) fn save_preference(
        &mut self,
        notes: &mut dyn Memories,
        key: &str,
        text: &str,
    ) -> bool {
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
    pub(super) fn handle_key(&mut self, key: KeyEvent, notes: &mut dyn Memories) -> bool {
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
