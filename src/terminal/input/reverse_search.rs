//! Incremental `Ctrl+R` reverse history search for [`Composer`].

use super::{Composer, Outcome, buffer::Draft, fuzzy::fuzzy_score, layout};
use crate::terminal::ui::safe;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone)]
pub(super) struct ReverseSearch {
    pub(super) query: String,
    pub(super) match_offset: usize,
    pub(super) saved_draft: Draft,
}

impl Composer {
    pub(super) fn reverse_search_matches(&self, query: &str) -> Vec<usize> {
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

    pub(super) fn handle_reverse_search_key(&mut self, key: KeyEvent, ctrl: bool) -> Outcome {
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

    pub(super) fn start_reverse_search(&mut self) {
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

    pub(super) fn preview_reverse_search(&mut self) {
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
}

pub(super) fn draft_text(draft: &Draft) -> String {
    let mut out = String::with_capacity(draft.bytes);
    for atom in &draft.atoms {
        out.push_str(atom.content());
    }
    out
}

pub(super) fn single_line_preview(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    layout::ellipsize(&safe(&collapsed), 72)
}
