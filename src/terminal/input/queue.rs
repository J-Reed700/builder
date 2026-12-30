//! Bounded FIFO mid-stream prompt queue and partial type-ahead draft buffer.
//!
//! While a model turn is streaming, non-interrupt keystrokes collect into the
//! active partial `draft`. Pressing `Enter` commits a non-empty draft to the
//! FIFO queue (up to 16 entries / 64 KiB total) so the next turn drains them
//! sequentially without cancelling the running turn. Unsubmitted partial text
//! drains back into `Composer::buffer` once the turn ends or pauses.

use crate::terminal::ui::safe;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use std::collections::VecDeque;
use unicode_width::UnicodeWidthStr;

pub const MAX_QUEUE_ENTRIES: usize = 16;
pub const MAX_QUEUE_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
pub struct PromptQueue {
    entries: VecDeque<String>,
    draft: String,
    cursor: usize,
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
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Char('j' | 'J') if ctrl => {
                        self.insert_draft_str("\n");
                        None
                    }
                    KeyCode::Enter
                        if key
                            .modifiers
                            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
                    {
                        self.insert_draft_str("\n");
                        None
                    }
                    KeyCode::Enter => self.commit_draft(),
                    KeyCode::Up if self.draft.is_empty() => {
                        self.pop_back_to_draft();
                        None
                    }
                    KeyCode::Tab => {
                        if !self.draft.contains('\n')
                            && let Some(top) =
                                super::commands::command_suggestions(&self.draft).first()
                        {
                            self.draft = top.insert.clone();
                            self.cursor = self.draft.len();
                        }
                        None
                    }
                    KeyCode::Char('u' | 'U') if ctrl => {
                        self.draft.clear();
                        self.cursor = 0;
                        None
                    }
                    KeyCode::Char('k' | 'K') if ctrl => {
                        self.draft.truncate(self.cursor);
                        None
                    }
                    KeyCode::Char('a' | 'A') if ctrl => {
                        self.cursor = 0;
                        None
                    }
                    KeyCode::Char('e' | 'E') if ctrl => {
                        self.cursor = self.draft.len();
                        None
                    }
                    KeyCode::Char('w' | 'W') if ctrl => {
                        self.delete_word_back();
                        None
                    }
                    KeyCode::Home => {
                        self.cursor = 0;
                        None
                    }
                    KeyCode::End => {
                        self.cursor = self.draft.len();
                        None
                    }
                    KeyCode::Left if alt || ctrl => {
                        self.cursor = self.prev_word_boundary();
                        None
                    }
                    KeyCode::Right if alt || ctrl => {
                        self.cursor = self.next_word_boundary();
                        None
                    }
                    KeyCode::Char('b' | 'B') if alt => {
                        self.cursor = self.prev_word_boundary();
                        None
                    }
                    KeyCode::Char('f' | 'F') if alt => {
                        self.cursor = self.next_word_boundary();
                        None
                    }
                    KeyCode::Left => {
                        self.cursor = self.prev_char_boundary();
                        None
                    }
                    KeyCode::Right => {
                        self.cursor = self.next_char_boundary();
                        None
                    }
                    KeyCode::Backspace if alt => {
                        self.delete_word_back();
                        None
                    }
                    KeyCode::Backspace => {
                        if self.cursor > 0 {
                            let prev = self.prev_char_boundary();
                            self.draft.drain(prev..self.cursor);
                            self.cursor = prev;
                        }
                        None
                    }
                    KeyCode::Delete => {
                        if self.cursor < self.draft.len() {
                            let next = self.next_char_boundary();
                            self.draft.drain(self.cursor..next);
                        }
                        None
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        let mut buf = [0u8; 4];
                        self.insert_draft_str(c.encode_utf8(&mut buf));
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Pull the most recently queued prompt back into the editable draft.
    fn pop_back_to_draft(&mut self) {
        if let Some(entry) = self.entries.pop_back() {
            self.queued_bytes = self.queued_bytes.saturating_sub(entry.len());
            self.cursor = entry.len();
            self.draft = entry;
        }
    }

    fn prev_char_boundary(&self) -> usize {
        self.draft[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx)
    }

    fn next_char_boundary(&self) -> usize {
        self.draft[self.cursor..]
            .chars()
            .next()
            .map_or(self.draft.len(), |c| self.cursor + c.len_utf8())
    }

    fn prev_word_boundary(&self) -> usize {
        let mut idx = self.cursor;
        while idx > 0 {
            let Some((prev, c)) = self.draft[..idx].char_indices().next_back() else {
                break;
            };
            if !c.is_whitespace() {
                break;
            }
            idx = prev;
        }
        while idx > 0 {
            let Some((prev, c)) = self.draft[..idx].char_indices().next_back() else {
                break;
            };
            if c.is_whitespace() {
                break;
            }
            idx = prev;
        }
        idx
    }

    fn next_word_boundary(&self) -> usize {
        let mut idx = self.cursor;
        while idx < self.draft.len() {
            let Some(c) = self.draft[idx..].chars().next() else {
                break;
            };
            if !c.is_whitespace() {
                break;
            }
            idx += c.len_utf8();
        }
        while idx < self.draft.len() {
            let Some(c) = self.draft[idx..].chars().next() else {
                break;
            };
            if c.is_whitespace() {
                break;
            }
            idx += c.len_utf8();
        }
        idx
    }

    fn delete_word_back(&mut self) {
        let start = self.prev_word_boundary();
        if start < self.cursor {
            self.draft.drain(start..self.cursor);
            self.cursor = start;
        }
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
        let pos = self.cursor.min(self.draft.len());
        self.draft.insert_str(pos, slice);
        self.cursor = pos + slice.len();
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

    /// What is being typed but not queued yet, on one line.
    pub fn draft_preview(&self) -> String {
        format_single_line(&self.draft)
    }

    /// Single-line preview of the type-ahead draft together with the cursor
    /// display column (in terminal cells).
    pub fn draft_preview_with_cursor(&self) -> (String, usize) {
        let preview = format_single_line(&self.draft);
        let cursor = self.cursor.min(self.draft.len());
        let before = format_single_line(&self.draft[..cursor]);
        (preview, before.width())
    }

    /// Put the queued prompts back into the draft, ahead of what is still being
    /// typed: the turn they waited for stopped, so they are not sent unseen.
    pub fn recall(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let mut lines: Vec<String> = self.entries.drain(..).collect();
        self.queued_bytes = 0;
        if !self.draft.is_empty() {
            lines.push(std::mem::take(&mut self.draft));
        }
        self.draft = lines.join("\n");
        self.cursor = self.draft.len();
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

    #[test]
    fn type_ahead_tab_completes_slash_commands_and_ctrl_u_clears() {
        let mut queue = PromptQueue::default();
        for c in "/rou".chars() {
            queue.feed_event(&key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        queue.feed_event(&key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(queue.draft_preview(), "/routing");
        queue.feed_event(&key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(queue.draft_preview(), "");
    }

    #[test]
    fn up_arrow_pulls_back_queued_prompt_for_cursor_editing() {
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        let up = key(KeyCode::Up, KeyModifiers::NONE);
        let left = key(KeyCode::Left, KeyModifiers::NONE);
        let mut queue = PromptQueue::default();

        queue.feed_event(&Event::Paste("first".into()));
        queue.feed_event(&enter);
        queue.feed_event(&Event::Paste("what next".into()));
        queue.feed_event(&enter);
        assert_eq!(queue.previews(), vec!["first", "what next"]);

        // Up on empty draft recalls the most recently queued message.
        queue.feed_event(&up);
        assert_eq!(queue.previews(), vec!["first"]);
        assert_eq!(queue.draft_preview_with_cursor(), ("what next".into(), 9));

        // Up on non-empty draft does not clobber what is being edited.
        queue.feed_event(&up);
        assert_eq!(queue.previews(), vec!["first"]);

        // Move left 4 chars (before "next") and insert "is ".
        for _ in 0..4 {
            queue.feed_event(&left);
        }
        assert_eq!(queue.draft_preview_with_cursor(), ("what next".into(), 5));
        for c in "is ".chars() {
            queue.feed_event(&key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(
            queue.draft_preview_with_cursor(),
            ("what is next".into(), 8)
        );

        // Re-queue preserves FIFO order ahead of it.
        assert_eq!(queue.feed_event(&enter).as_deref(), Some("what is next"));
        assert_eq!(queue.pop_front().as_deref(), Some("first"));
        assert_eq!(queue.pop_front().as_deref(), Some("what is next"));
        assert_eq!(queue.pop_front(), None);
    }
}
