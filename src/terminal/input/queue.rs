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

pub const MAX_QUEUE_ENTRIES: usize = 16;
pub const MAX_QUEUE_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
pub struct PromptQueue {
    entries: VecDeque<String>,
    draft: String,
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
                self.push_draft_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
                None
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => {
                    self.push_draft_str("\n");
                    None
                }
                KeyCode::Enter
                    if key
                        .modifiers
                        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
                {
                    self.push_draft_str("\n");
                    None
                }
                KeyCode::Enter => self.commit_draft(),
                KeyCode::Backspace => {
                    self.draft.pop();
                    None
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    let mut buf = [0u8; 4];
                    self.push_draft_str(c.encode_utf8(&mut buf));
                    None
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn push_draft_str(&mut self, text: &str) {
        let remaining = MAX_QUEUE_BYTES.saturating_sub(self.total_bytes());
        if remaining == 0 {
            return;
        }
        if text.len() <= remaining {
            self.draft.push_str(text);
            return;
        }
        let mut end = remaining;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        self.draft.push_str(&text[..end]);
    }

    /// Commit the current non-empty partial `draft` to the FIFO queue.
    fn commit_draft(&mut self) -> Option<String> {
        if self.draft.trim().is_empty() {
            self.draft.clear();
            return None;
        }
        if self.entries.len() >= MAX_QUEUE_ENTRIES {
            return None;
        }
        let entry = std::mem::take(&mut self.draft);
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
        self.draft
            .split('\n')
            .map(safe)
            .collect::<Vec<_>>()
            .join(" ⏎ ")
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
}
