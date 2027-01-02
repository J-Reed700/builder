//! Inline completion popup state and rendering for `/` commands, `@` files,
//! and `Ctrl+R` reverse history search.

use super::{
    Composer, clipboard,
    commands::{
        MAX_VISIBLE_ROWS, Suggestion, command_suggestions, format_popup_rows, record_command_pick,
    },
    file_picker::FileMatch,
    reverse_search::{draft_text, single_line_preview},
};
use crate::terminal::ui::{safe, viewport::PopupRow};
use unicode_segmentation::UnicodeSegmentation;

pub(super) enum ActivePopup {
    None,
    Commands(Vec<Suggestion>),
    Files {
        start: usize,
        matches: Vec<FileMatch>,
    },
    ReverseSearch(Vec<usize>),
}

impl Composer {
    pub(super) fn active_popup(&mut self) -> ActivePopup {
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

    pub(super) fn popup_rows(&mut self) -> Vec<PopupRow> {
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
                        let prefix_graphemes = prefix.graphemes(true).count();
                        let match_indices = m
                            .match_indices
                            .iter()
                            .map(|&idx| idx + prefix_graphemes)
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
                            label_matches: Vec::new(),
                            desc_matches: Vec::new(),
                        }
                    })
                    .collect();
                format_popup_rows(&items, selected)
            }
        }
    }

    #[cfg(test)]
    pub(super) fn menu(&mut self) -> Vec<String> {
        self.popup_rows()
            .into_iter()
            .map(|row| match row.anchor_hint {
                Some(anchor) => format!("{}  {anchor}", row.text),
                None => row.text,
            })
            .collect()
    }

    pub(super) fn hint(&mut self) -> String {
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

    pub(super) fn complete(&mut self) -> bool {
        match self.active_popup() {
            ActivePopup::Commands(options) => {
                let command = options[self.completion % options.len()].insert.clone();
                record_command_pick(&command);
                self.buffer.clear();
                self.insert(&command);
                self.completion = 0;
                true
            }
            ActivePopup::Files { start, matches } => {
                let chosen = &matches[self.completion % matches.len()];
                let path = chosen.path.clone();
                let token = chosen.display_token();
                self.file_index.record_pick(&path);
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

    pub(super) fn has_completion_popup(&mut self) -> bool {
        matches!(
            self.active_popup(),
            ActivePopup::Commands(_) | ActivePopup::Files { .. }
        )
    }

    pub(super) fn step_completion(&mut self, forward: bool) {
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

    /// Activate the `visible_index`-th row currently rendered in the active
    /// popup / Command Palette. Returns `Some(true)` if the row should submit
    /// immediately (clicking an already-completed command), `Some(false)` if it
    /// completed into the draft, or `None` if no popup row matched.
    pub(super) fn click_popup_row(&mut self, visible_index: usize) -> Option<bool> {
        match self.active_popup() {
            ActivePopup::Commands(options) if !options.is_empty() => {
                let selected = self.completion % options.len();
                let start = popup_window_start(options.len(), selected);
                let idx = start + visible_index;
                if idx >= options.len() {
                    return None;
                }
                let already_exact = self.buffer.content() == options[idx].insert;
                self.completion = idx;
                if already_exact {
                    Some(true)
                } else {
                    self.complete();
                    Some(false)
                }
            }
            ActivePopup::Files { matches, .. } if !matches.is_empty() => {
                let selected = self.completion % matches.len();
                let start = popup_window_start(matches.len(), selected);
                let idx = start + visible_index;
                if idx >= matches.len() {
                    return None;
                }
                self.completion = idx;
                self.complete();
                Some(false)
            }
            ActivePopup::ReverseSearch(matches) if !matches.is_empty() => {
                let selected = self
                    .search
                    .as_ref()
                    .map(|s| s.match_offset % matches.len())
                    .unwrap_or(0);
                let start = popup_window_start(matches.len(), selected);
                let idx = start + visible_index;
                if idx >= matches.len() {
                    return None;
                }
                if let Some(search) = &mut self.search {
                    search.match_offset = idx;
                }
                self.preview_reverse_search();
                Some(false)
            }
            _ => None,
        }
    }
}

fn popup_window_start(total: usize, selected: usize) -> usize {
    let visible = MAX_VISIBLE_ROWS.min(total);
    let half = visible / 2;
    selected
        .saturating_sub(half)
        .min(total.saturating_sub(visible))
}
