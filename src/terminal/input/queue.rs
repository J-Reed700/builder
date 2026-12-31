//! Bounded FIFO mid-stream prompt queue and partial type-ahead draft buffer.
//!
//! While a model turn is streaming, non-interrupt keystrokes collect into the
//! active partial `draft`. Pressing `Enter` commits a non-empty draft to the
//! FIFO queue (up to 16 entries / 64 KiB total) so the next turn drains them
//! sequentially without cancelling the running turn. Unsubmitted partial text
//! drains back into `Composer::buffer` once the turn ends or pauses.

use super::commands::{command_suggestions, format_popup_rows};
use crate::terminal::ui::safe;
use crate::terminal::ui::viewport::PopupRow;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::VecDeque;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const MAX_QUEUE_ENTRIES: usize = 16;
pub const MAX_QUEUE_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
pub struct PromptQueue {
    entries: VecDeque<String>,
    draft: String,
    /// Where in `draft` the next character goes, in bytes.
    cursor: usize,
    /// The command chosen in the menu, counted from its first.
    completion: usize,
    /// Draft and cursor put aside while the live-turn `Ctrl+K` command palette is open.
    palette: Option<(String, usize)>,
    queued_bytes: usize,
}

impl PromptQueue {
    fn total_bytes(&self) -> usize {
        self.queued_bytes.saturating_add(self.draft.len())
    }

    /// Feed a terminal input event captured while a turn is running.
    /// Returns `Some(committed)` when `Enter` commits a non-empty prompt into
    /// the queue.
    pub fn feed_event(&mut self, event: &Event) -> Option<String> {
        match event {
            // Terminals send the line breaks of a paste as carriage returns.
            Event::Paste(text) => {
                self.insert_draft_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
                None
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.code == KeyCode::Enter
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
                {
                    return self.commit_draft();
                }
                self.edit(key);
                None
            }
            _ => None,
        }
    }

    /// Whether the live-turn command palette (`Ctrl+K`) is currently open.
    pub fn is_palette_open(&self) -> bool {
        self.palette.is_some()
    }

    /// Open or close the live-turn command palette, preserving the in-progress draft.
    pub fn toggle_palette(&mut self) {
        if self.close_palette() {
            return;
        }
        let saved = (std::mem::take(&mut self.draft), self.cursor);
        self.palette = Some(saved);
        self.draft = "/".to_owned();
        self.cursor = 1;
        self.completion = 0;
    }

    /// Close the live-turn command palette and restore the saved type-ahead draft.
    pub fn close_palette(&mut self) -> bool {
        let Some((draft, cursor)) = self.palette.take() else {
            return false;
        };
        self.draft = draft;
        self.cursor = cursor.min(self.draft.len());
        self.completion = 0;
        true
    }

    /// Close the palette and return what was typed in it, for the composer to
    /// carry on with. `None` when it is not open.
    pub fn take_palette(&mut self) -> Option<String> {
        let typed = self.palette.is_some().then(|| self.draft.clone())?;
        self.close_palette();
        Some(typed)
    }

    fn suggestions(&self) -> Vec<super::commands::Suggestion> {
        if self.palette.is_some() {
            let trimmed = self.draft.trim_start();
            if trimmed.starts_with('/') {
                command_suggestions(&self.draft)
            } else {
                command_suggestions(&format!("/{trimmed}"))
            }
        } else {
            command_suggestions(&self.draft)
        }
    }

    /// [`feed_event`](Self::feed_event) where the draft and its menu are on the
    /// screen: Up and Down choose a command or, with nothing typed, Up takes
    /// back the last queued prompt. Tab and Enter complete as in the composer.
    pub fn feed_shown(&mut self, event: &Event) -> Option<String> {
        if let Event::Key(key) = event
            && key.kind != KeyEventKind::Release
        {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            if ctrl && matches!(key.code, KeyCode::Char('k' | 'K')) {
                self.toggle_palette();
                return None;
            }
            if self.palette.is_some() {
                if key.code == KeyCode::Esc
                    || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C')))
                {
                    self.close_palette();
                    return None;
                }
                let options = self.suggestions();
                let count = options.len();
                match key.code {
                    KeyCode::Up if count > 0 => {
                        self.completion = (self.completion + count - 1) % count;
                        return None;
                    }
                    KeyCode::Down if count > 0 => {
                        self.completion = (self.completion + 1) % count;
                        return None;
                    }
                    KeyCode::Tab if count > 0 => {
                        let chosen = &options[self.completion % count].insert;
                        self.draft.clone_from(chosen);
                        self.cursor = self.draft.len();
                        self.completion = 0;
                        return None;
                    }
                    KeyCode::Enter
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
                    {
                        if count > 0 {
                            let chosen = &options[self.completion % count].insert;
                            if self.draft != *chosen {
                                self.draft.clone_from(chosen);
                                self.cursor = self.draft.len();
                                self.completion = 0;
                                return None;
                            }
                        }
                        let line = format!("/{}", self.draft.trim().trim_start_matches('/'));
                        let name = line.split_whitespace().next().unwrap_or_default();
                        crate::terminal::ui::find_for_help(name)?;
                        self.draft = line;
                        self.cursor = self.draft.len();
                        // With the queue full, the command stays in the palette.
                        let committed = self.commit_draft()?;
                        self.close_palette();
                        return Some(committed);
                    }
                    KeyCode::Char('/') if !ctrl && self.draft.trim() == "/" => {
                        return None;
                    }
                    _ => {}
                }
                self.completion = 0;
                self.edit(key);
                return None;
            }
            let options = self.suggestions();
            let count = options.len();
            match key.code {
                KeyCode::Up if self.draft.is_empty() => {
                    self.take_back_last();
                    return None;
                }
                KeyCode::Up if count > 0 => {
                    self.completion = (self.completion + count - 1) % count;
                    return None;
                }
                KeyCode::Down if count > 0 => {
                    self.completion = (self.completion + 1) % count;
                    return None;
                }
                KeyCode::Tab | KeyCode::Enter if count > 0 && key.modifiers.is_empty() => {
                    let chosen = &options[self.completion % count].insert;
                    if key.code == KeyCode::Tab || self.draft != *chosen {
                        self.draft.clone_from(chosen);
                        self.cursor = self.draft.len();
                        self.completion = 0;
                        return None;
                    }
                }
                _ => {}
            }
        }
        self.completion = 0;
        self.feed_event(event)
    }

    fn edit(&mut self, key: &KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter => self.insert_draft_str("\n"),
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'j' => self.insert_draft_str("\n"),
                'a' => self.cursor = self.line_start(),
                'e' => self.cursor = self.line_end(),
                'k' => {
                    // At the end of a line, the line break is what goes.
                    let end = match self.line_end() {
                        end if end == self.cursor => self.next_boundary(),
                        end => end,
                    };
                    self.draft.drain(self.cursor..end);
                }
                'u' => {
                    self.draft.clear();
                    self.cursor = 0;
                }
                'w' => self.delete_back_to(self.word_left()),
                _ => {}
            },
            KeyCode::Char('b' | 'B') if alt => self.cursor = self.word_left(),
            KeyCode::Char('f' | 'F') if alt => self.cursor = self.word_right(),
            KeyCode::Char(c) if !alt => self.insert_draft_str(c.encode_utf8(&mut [0; 4])),
            KeyCode::Left if alt || ctrl => self.cursor = self.word_left(),
            KeyCode::Right if alt || ctrl => self.cursor = self.word_right(),
            KeyCode::Left => self.cursor = self.previous_boundary(),
            KeyCode::Right => self.cursor = self.next_boundary(),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Backspace if alt => self.delete_back_to(self.word_left()),
            KeyCode::Backspace => self.delete_back_to(self.previous_boundary()),
            KeyCode::Delete => {
                self.draft.drain(self.cursor..self.next_boundary());
            }
            _ => {}
        }
    }

    /// Pull the most recently queued prompt back into the editable draft.
    fn take_back_last(&mut self) {
        if let Some(entry) = self.entries.pop_back() {
            self.queued_bytes = self.queued_bytes.saturating_sub(entry.len());
            self.cursor = entry.len();
            self.draft = entry;
        }
    }

    /// Where the character before the cursor starts, as a person counts
    /// characters: an accent or a joined emoji belongs to what it is on.
    fn previous_boundary(&self) -> usize {
        self.draft[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    fn next_boundary(&self) -> usize {
        self.cursor
            + self.draft[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn line_start(&self) -> usize {
        self.draft[..self.cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    fn line_end(&self) -> usize {
        self.draft[self.cursor..]
            .find('\n')
            .map_or(self.draft.len(), |at| self.cursor + at)
    }

    fn word_left(&self) -> usize {
        let words = self.draft[..self.cursor].trim_end();
        words
            .char_indices()
            .rfind(|(_, c)| c.is_whitespace())
            .map_or(0, |(at, c)| at + c.len_utf8())
    }

    fn word_right(&self) -> usize {
        let rest = &self.draft[self.cursor..];
        let word = rest.trim_start();
        let length = word.find(char::is_whitespace).unwrap_or(word.len());
        self.cursor + rest.len() - word.len() + length
    }

    fn delete_back_to(&mut self, start: usize) {
        self.draft.drain(start..self.cursor);
        self.cursor = start;
    }

    fn insert_draft_str(&mut self, text: &str) {
        let remaining = MAX_QUEUE_BYTES.saturating_sub(self.total_bytes());
        if remaining == 0 {
            return;
        }
        let slice = if text.len() <= remaining {
            text
        } else {
            let mut end = remaining;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            &text[..end]
        };
        self.draft.insert_str(self.cursor, slice);
        self.cursor += slice.len();
    }

    /// Commit the current non-empty partial `draft` to the FIFO queue.
    fn commit_draft(&mut self) -> Option<String> {
        if self.draft.trim().is_empty() {
            self.draft.clear();
            self.cursor = 0;
            return None;
        }
        if self.entries.len() >= MAX_QUEUE_ENTRIES {
            return None;
        }
        let entry = std::mem::take(&mut self.draft);
        self.cursor = 0;
        self.queued_bytes += entry.len();
        self.entries.push_back(entry.clone());
        Some(entry)
    }

    /// Pop the oldest queued prompt in FIFO order.
    pub fn pop_front(&mut self) -> Option<String> {
        let entry = self.entries.pop_front()?;
        self.queued_bytes = self.queued_bytes.saturating_sub(entry.len());
        Some(entry)
    }

    /// Drain the unsubmitted partial `draft` back to the composer buffer.
    pub fn take_draft(&mut self) -> String {
        self.close_palette();
        let draft = std::mem::take(&mut self.draft);
        self.cursor = 0;
        draft.trim_end_matches('\n').to_owned()
    }

    /// Single-line sanitized previews of all queued prompts for display.
    pub fn previews(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| {
                let single = safe(entry).split_whitespace().collect::<Vec<_>>().join(" ");
                super::layout::ellipsize(&single, 64)
            })
            .collect()
    }

    /// What is being typed but not queued yet, on one line, and how many cells
    /// in the cursor is.
    pub fn draft_preview(&self) -> (String, usize) {
        let before = format_single_line(&self.draft[..self.cursor]);
        (format_single_line(&self.draft), before.width())
    }

    /// The commands that match the draft.
    pub fn menu(&self) -> Vec<PopupRow> {
        format_popup_rows(&self.suggestions(), self.completion)
    }

    /// Put the queued prompts back into the draft, ahead of what is still being
    /// typed: the turn they waited for stopped, so they are not sent unseen.
    pub fn recall(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let palette = self.take_palette();
        let mut lines: Vec<String> = self.entries.drain(..).collect();
        self.queued_bytes = 0;
        if !self.draft.is_empty() {
            lines.push(std::mem::take(&mut self.draft));
        }
        self.draft = lines.join("\n");
        self.cursor = self.draft.len();
        if let Some(typed) = palette {
            self.toggle_palette();
            self.cursor = typed.len();
            self.draft = typed;
        }
    }
}

fn format_single_line(text: &str) -> String {
    text.split('\n').map(safe).collect::<Vec<_>>().join(" ⏎ ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn fifo_queue_and_partial_draft_drain_preserve_order_and_caps() {
        let mut queue = PromptQueue::default();

        // Type first steering prompt and press Enter -> queued.
        for c in "check tests".chars() {
            assert_eq!(
                queue.feed_event(&key(KeyCode::Char(c), KeyModifiers::NONE)),
                None
            );
        }
        assert_eq!(
            queue
                .feed_event(&key(KeyCode::Enter, KeyModifiers::NONE))
                .as_deref(),
            Some("check tests")
        );

        // Type second prompt with Shift+Enter newline -> queued.
        for c in "fix lint".chars() {
            queue.feed_event(&key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(
            queue.feed_event(&key(KeyCode::Enter, KeyModifiers::SHIFT)),
            None
        );
        queue.feed_event(&key(KeyCode::Char('!'), KeyModifiers::NONE));
        assert_eq!(
            queue
                .feed_event(&key(KeyCode::Enter, KeyModifiers::NONE))
                .as_deref(),
            Some("fix lint\n!")
        );

        // Type partial unsubmitted draft.
        for c in "partial".chars() {
            queue.feed_event(&key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(queue.previews(), vec!["check tests", "fix lint !"]);
        assert_eq!(queue.take_draft(), "partial");
        assert_eq!(queue.pop_front().as_deref(), Some("check tests"));
        assert_eq!(queue.pop_front().as_deref(), Some("fix lint\n!"));
        assert_eq!(queue.pop_front(), None);
    }

    #[test]
    fn enforces_entry_and_byte_caps() {
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        let mut queue = PromptQueue::default();
        for i in 0..MAX_QUEUE_ENTRIES {
            queue.feed_event(&Event::Paste(format!("msg {i}")));
            assert!(queue.feed_event(&enter).is_some());
        }
        queue.feed_event(&Event::Paste("one too many".into()));
        assert_eq!(queue.feed_event(&enter), None);
        assert_eq!(queue.take_draft(), "one too many", "it stays in the draft");

        let mut queue = PromptQueue::default();
        queue.feed_event(&Event::Paste("a".repeat(MAX_QUEUE_BYTES)));
        assert!(queue.feed_event(&enter).is_some());
        queue.feed_event(&Event::Paste("extra".into()));
        assert_eq!(queue.take_draft(), "");
    }

    #[test]
    fn a_paste_is_one_prompt_and_a_stopped_turn_gives_the_queue_back() {
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        let mut queue = PromptQueue::default();
        assert_eq!(
            queue.feed_event(&Event::Paste("one\r/clear\r\ntwo".into())),
            None
        );
        assert_eq!(
            queue.feed_event(&enter).as_deref(),
            Some("one\n/clear\ntwo")
        );
        queue.feed_event(&Event::Paste("three".into()));
        queue.feed_event(&enter);
        queue.feed_event(&Event::Paste("half".into()));
        queue.recall();
        assert_eq!(queue.pop_front(), None);
        assert_eq!(queue.take_draft(), "one\n/clear\ntwo\nthree\nhalf");
    }

    fn press(queue: &mut PromptQueue, code: KeyCode) -> Option<String> {
        queue.feed_shown(&key(code, KeyModifiers::NONE))
    }

    fn draft(text: &str, cells: usize) -> (String, usize) {
        (text.to_owned(), cells)
    }

    #[test]
    fn a_shown_menu_completes_and_chooses_as_in_the_composer() {
        let mut queue = PromptQueue::default();
        queue.feed_shown(&Event::Paste("/rou".into()));
        assert_eq!(
            press(&mut queue, KeyCode::Enter),
            None,
            "it completes first"
        );
        assert_eq!(queue.draft_preview(), draft("/routing", 8));
        assert_eq!(
            press(&mut queue, KeyCode::Enter).as_deref(),
            Some("/routing")
        );

        queue.feed_shown(&Event::Paste("/mo".into()));
        press(&mut queue, KeyCode::Down);
        let second = queue.menu()[1].clone();
        assert!(second.selected);
        press(&mut queue, KeyCode::Tab);
        assert_eq!(
            second.text.split_whitespace().nth(1),
            Some(queue.draft_preview().0.trim())
        );
        queue.feed_shown(&key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(queue.draft_preview(), draft("", 0));

        for whole in ["/exit", "/quit", "/usr/bin is missing"] {
            queue.feed_shown(&Event::Paste(whole.into()));
            assert_eq!(press(&mut queue, KeyCode::Enter).as_deref(), Some(whole));
        }
    }

    #[test]
    fn up_takes_back_the_last_queued_prompt_only_where_it_shows() {
        let mut queue = PromptQueue::default();
        for text in ["first", "what next"] {
            queue.feed_shown(&Event::Paste(text.into()));
            press(&mut queue, KeyCode::Enter);
        }
        queue.feed_event(&key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(queue.previews(), ["first", "what next"]);

        press(&mut queue, KeyCode::Up);
        press(&mut queue, KeyCode::Up);
        assert_eq!(queue.previews(), ["first"]);
        assert_eq!(queue.draft_preview(), draft("what next", 9));
        for _ in 0..4 {
            press(&mut queue, KeyCode::Left);
        }
        for c in "is ".chars() {
            press(&mut queue, KeyCode::Char(c));
        }
        assert_eq!(queue.draft_preview(), draft("what is next", 8));
        press(&mut queue, KeyCode::Enter);
        assert_eq!(queue.previews(), ["first", "what is next"]);
    }

    #[test]
    fn the_cursor_moves_by_character_word_and_line() {
        let ctrl = |c| key(KeyCode::Char(c), KeyModifiers::CONTROL);
        let mut queue = PromptQueue::default();
        queue.feed_shown(&Event::Paste("one two\ncafe\u{301} 👩‍💻".into()));
        press(&mut queue, KeyCode::Backspace);
        press(&mut queue, KeyCode::Backspace);
        press(&mut queue, KeyCode::Backspace);
        assert_eq!(queue.draft_preview(), draft("one two ⏎ caf", 13));
        press(&mut queue, KeyCode::Home);
        press(&mut queue, KeyCode::Char('x'));
        assert_eq!(queue.draft_preview(), draft("one two ⏎ xcaf", 11));
        press(&mut queue, KeyCode::Home);
        press(&mut queue, KeyCode::Left);
        queue.feed_shown(&ctrl('w'));
        assert_eq!(queue.draft_preview(), draft("one  ⏎ xcaf", 4));
        queue.feed_event(&ctrl('k'));
        assert_eq!(queue.draft_preview(), draft("one xcaf", 4));
        queue.feed_event(&ctrl('k'));
        assert_eq!(queue.draft_preview(), draft("one ", 4));
        queue.feed_shown(&key(KeyCode::Left, KeyModifiers::ALT));
        press(&mut queue, KeyCode::Delete);
        queue.feed_shown(&key(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(queue.draft_preview(), draft("ne ", 2));
    }

    #[test]
    fn ctrl_k_opens_command_palette_and_queues_commands_during_turn() {
        let ctrl = |c| key(KeyCode::Char(c), KeyModifiers::CONTROL);
        let mut queue = PromptQueue::default();
        queue.feed_shown(&Event::Paste("follow up task".into()));
        press(&mut queue, KeyCode::Left);
        press(&mut queue, KeyCode::Left);
        assert_eq!(queue.draft_preview(), draft("follow up task", 12));

        // Ctrl+K opens the command palette even with cursor mid-line and lists commands.
        queue.feed_shown(&ctrl('k'));
        assert!(queue.is_palette_open());
        assert_eq!(queue.draft_preview(), draft("/", 1));
        assert!(!queue.menu().is_empty());

        // Typing filters commands; Esc closes palette and restores saved draft & cursor.
        for c in "stat".chars() {
            press(&mut queue, KeyCode::Char(c));
        }
        assert!(queue.menu()[0].text.contains("/status"));
        press(&mut queue, KeyCode::Esc);
        assert!(!queue.is_palette_open());
        assert_eq!(queue.draft_preview(), draft("follow up task", 12));

        // Opening again, completing, and pressing Enter queues the command and restores draft.
        queue.feed_shown(&ctrl('k'));
        for c in "stat".chars() {
            press(&mut queue, KeyCode::Char(c));
        }
        assert_eq!(press(&mut queue, KeyCode::Enter), None);
        assert_eq!(queue.draft_preview().0.trim(), "/status");
        assert_eq!(
            press(&mut queue, KeyCode::Enter).as_deref(),
            Some("/status")
        );
        assert!(!queue.is_palette_open());
        assert_eq!(queue.previews(), ["/status"]);
        assert_eq!(queue.draft_preview(), draft("follow up task", 12));

        // With the queue full, the command stays in the palette.
        while queue.entries.len() < MAX_QUEUE_ENTRIES {
            queue.entries.push_back("more".into());
        }
        queue.feed_shown(&ctrl('k'));
        queue.feed_shown(&Event::Paste("status".into()));
        assert_eq!(press(&mut queue, KeyCode::Enter), None);
        assert!(queue.is_palette_open());
        assert_eq!(queue.draft_preview().0, "/status");

        // A stopped turn gives the queue back to the draft behind the palette.
        queue.entries.truncate(1);
        queue.recall();
        assert_eq!(queue.take_palette().as_deref(), Some("/status"));
        assert_eq!(queue.take_palette(), None);
        assert_eq!(queue.take_draft(), "/status\nfollow up task");
        queue.feed_shown(&Event::Paste("follow up task".into()));

        // Unknown text in palette is not queued; take_draft closes palette and returns real draft.
        queue.feed_shown(&ctrl('k'));
        queue.feed_shown(&Event::Paste("zzqqxx".into()));
        assert_eq!(press(&mut queue, KeyCode::Enter), None);
        assert_eq!(queue.take_draft(), "follow up task");
        assert!(!queue.is_palette_open());
    }
}
