//! The composer stores large pastes, inline `@file` references, and validated
//! image attachments as structured atoms. Editing and repainting the
//! surrounding prompt never scans or copies paste payloads, and styling reads
//! atom variants directly rather than pattern-matching raw text.
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;

pub const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_UNDO: usize = 100;
const MAX_UNDO_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomKind {
    Text,
    Paste,
    File,
    Image,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Atom {
    Text(String),
    Paste {
        text: Arc<str>,
        label: String,
    },
    File {
        /// Workspace-relative POSIX path.
        path: String,
        /// Inline prompt reference emitted in submitted text (e.g. `@src/lib.rs`).
        token: String,
        /// Visual chip label rendered in the composer.
        label: String,
    },
    Image {
        /// Path token emitted into submitted text so the image pipeline attaches it.
        raw_token: String,
        /// Visual chip label, e.g. `[image 1 · 800×600]`.
        label: String,
        width: Option<u32>,
        height: Option<u32>,
    },
}

impl Atom {
    pub fn kind(&self) -> AtomKind {
        match self {
            Self::Text(_) => AtomKind::Text,
            Self::Paste { .. } => AtomKind::Paste,
            Self::File { .. } => AtomKind::File,
            Self::Image { .. } => AtomKind::Image,
        }
    }

    pub fn display(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Paste { label, .. } | Self::File { label, .. } | Self::Image { label, .. } => {
                label
            }
        }
    }

    pub fn content(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Paste { text, .. } => text,
            Self::File { token, .. } => token,
            Self::Image { raw_token, .. } => raw_token,
        }
    }

    fn is_whitespace(&self) -> bool {
        match self {
            Self::Text(text) => text.chars().all(char::is_whitespace),
            Self::Paste { .. } | Self::File { .. } | Self::Image { .. } => false,
        }
    }

    fn is_newline(&self) -> bool {
        matches!(self, Self::Text(t) if matches!(t.as_str(), "\n" | "\r\n" | "\r"))
    }
}

#[derive(Clone, Default)]
pub struct Draft {
    pub atoms: Vec<Atom>,
    pub cursor: usize,
    pub bytes: usize,
}

#[derive(Default)]
pub struct Buffer {
    pub draft: Draft,
    undo: Vec<Change>,
    redo: Vec<Change>,
    next_paste: usize,
    next_image: usize,
    undo_bytes: usize,
}

#[derive(Clone)]
struct Change {
    at: usize,
    removed: Vec<Atom>,
    inserted: Vec<Atom>,
    before: usize,
    after: usize,
}

impl Buffer {
    pub fn is_empty(&self) -> bool {
        self.draft.atoms.is_empty()
    }

    pub fn content(&self) -> String {
        let mut text = String::with_capacity(self.draft.bytes);
        for atom in &self.draft.atoms {
            text.push_str(atom.content());
        }
        text
    }

    pub fn restore(&mut self, draft: Draft) {
        self.draft = draft;
        self.undo.clear();
        self.redo.clear();
        self.undo_bytes = 0;
    }

    /// Replace the entire draft with `text` as a single undoable edit.
    pub fn replace_all(&mut self, text: &str, paste: bool) -> Result<(), &'static str> {
        if text.len() > MAX_INPUT_BYTES {
            return Err("Draft limit is 4 MiB. Nothing was replaced; attach a file instead.");
        }
        let atoms = self.atoms_for_text(text, paste);
        let len = self.draft.atoms.len();
        self.change(0, len, atoms);
        Ok(())
    }

    pub fn insert(&mut self, text: &str, paste: bool) -> Result<(), &'static str> {
        if self.draft.bytes.saturating_add(text.len()) > MAX_INPUT_BYTES {
            return Err("Draft limit is 4 MiB. Nothing was inserted; attach a file instead.");
        }
        if text.is_empty() {
            return Ok(());
        }
        if !paste
            && self.draft.cursor > 0
            && text.graphemes(true).count() == 1
            && let Atom::Text(previous) = &self.draft.atoms[self.draft.cursor - 1]
        {
            let joined = format!("{previous}{text}");
            if joined.graphemes(true).count() == 1 {
                self.change(self.draft.cursor - 1, 1, vec![Atom::Text(joined)]);
                return Ok(());
            }
        }
        let atoms = self.atoms_for_text(text, paste);
        let at = self.draft.cursor;
        self.change(at, 0, atoms);
        Ok(())
    }

    /// Insert a validated image chip `[image N · W×H]` at the cursor.
    pub fn insert_image(
        &mut self,
        raw_token: String,
        width: Option<u32>,
        height: Option<u32>,
        trailing_space: bool,
    ) -> Result<String, &'static str> {
        let at = self.draft.cursor;
        self.insert_image_replacing(at, raw_token, width, height, trailing_space)
    }

    /// Replace atoms `start..self.draft.cursor` (or insert at `start == cursor`)
    /// with a validated `[image N · W×H]` chip plus an optional trailing space.
    pub fn insert_image_replacing(
        &mut self,
        start: usize,
        raw_token: String,
        width: Option<u32>,
        height: Option<u32>,
        trailing_space: bool,
    ) -> Result<String, &'static str> {
        let remove_count = self.draft.cursor.saturating_sub(start);
        let removed_bytes: usize = self.draft.atoms[start..start + remove_count]
            .iter()
            .map(|a| a.content().len())
            .sum();
        let needs_space = trailing_space && !self.next_atom_is_whitespace();
        let next_bytes = self
            .draft
            .bytes
            .saturating_sub(removed_bytes)
            .saturating_add(raw_token.len() + usize::from(needs_space));
        if next_bytes > MAX_INPUT_BYTES {
            return Err("Draft limit is 4 MiB. Image was not inserted.");
        }
        self.next_image += 1;
        let label = match (width, height) {
            (Some(w), Some(h)) => format!("[image {} · {w}×{h}]", self.next_image),
            _ => format!("[image {}]", self.next_image),
        };
        let mut inserted = vec![Atom::Image {
            raw_token,
            label: label.clone(),
            width,
            height,
        }];
        if needs_space {
            inserted.push(Atom::Text(" ".into()));
        }
        self.change(start, remove_count, inserted);
        Ok(label)
    }

    /// Replace atoms `start..self.draft.cursor` (typically an `@query` token)
    /// with a structured `Atom::File` chip plus a trailing space when helpful.
    pub fn insert_file_replacing(
        &mut self,
        start: usize,
        path: String,
    ) -> Result<(), &'static str> {
        let token = format!("@{path}");
        let label = format!("[@{path}]");
        let remove_count = self.draft.cursor.saturating_sub(start);
        let removed_bytes: usize = self.draft.atoms[start..start + remove_count]
            .iter()
            .map(|a| a.content().len())
            .sum();
        let needs_space = !self.next_atom_is_whitespace();
        let next_bytes = self
            .draft
            .bytes
            .saturating_sub(removed_bytes)
            .saturating_add(token.len() + usize::from(needs_space));
        if next_bytes > MAX_INPUT_BYTES {
            return Err("Draft limit is 4 MiB. File reference was not inserted.");
        }
        let mut inserted = vec![Atom::File { path, token, label }];
        if needs_space {
            inserted.push(Atom::Text(" ".into()));
        }
        self.change(start, remove_count, inserted);
        Ok(())
    }

    /// If the cursor is currently inside an `@query` token (at start of buffer
    /// or preceded by whitespace / opening delimiter), return the atom index
    /// of `@` and the query string after `@`.
    pub fn active_file_query(&self) -> Option<(usize, String)> {
        let cursor = self.draft.cursor;
        if cursor == 0 {
            return None;
        }
        let mut start = cursor;
        while start > 0 {
            let atom = &self.draft.atoms[start - 1];
            match atom {
                Atom::Text(s) if !s.chars().any(char::is_whitespace) => start -= 1,
                _ => break,
            }
        }
        if start == cursor {
            return None;
        }
        // Only trigger when the token starts with `@` (or follows opening punctuation like `(`).
        let mut token = String::new();
        for atom in &self.draft.atoms[start..cursor] {
            token.push_str(atom.display());
        }
        let (at_offset, query) = if let Some(rest) = token.strip_prefix('@') {
            (start, rest.to_owned())
        } else {
            // Allow `(@foo` or `"@foo` by checking a single leading delimiter.
            let mut chars = token.chars();
            let first = chars.next()?;
            if matches!(first, '(' | '[' | '"' | '\'') && chars.next() == Some('@') {
                (start + 1, chars.as_str().to_owned())
            } else {
                return None;
            }
        };
        // Avoid triggering on email-like strings or paths with spaces.
        if at_offset > 0
            && let Atom::Text(prev) = &self.draft.atoms[at_offset - 1]
            && !prev.chars().all(char::is_whitespace)
            && !matches!(prev.as_str(), "(" | "[" | "\"" | "'")
        {
            return None;
        }
        Some((at_offset, query))
    }

    pub fn backspace(&mut self) {
        if self.draft.cursor > 0 {
            self.change(self.draft.cursor - 1, 1, vec![]);
        }
    }

    pub fn delete(&mut self) {
        if self.draft.cursor < self.draft.atoms.len() {
            self.change(self.draft.cursor, 1, vec![]);
        }
    }

    pub fn clear(&mut self) {
        self.change(0, self.draft.atoms.len(), vec![]);
    }

    pub fn left(&mut self) {
        self.draft.cursor = self.draft.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.draft.cursor = (self.draft.cursor + 1).min(self.draft.atoms.len());
    }

    pub fn word_left(&mut self) {
        let mut pos = self.draft.cursor;
        while pos > 0 && self.draft.atoms[pos - 1].is_whitespace() {
            pos -= 1;
        }
        while pos > 0 && !self.draft.atoms[pos - 1].is_whitespace() {
            pos -= 1;
        }
        self.draft.cursor = pos;
    }

    pub fn word_right(&mut self) {
        let len = self.draft.atoms.len();
        let mut pos = self.draft.cursor;
        while pos < len && self.draft.atoms[pos].is_whitespace() {
            pos += 1;
        }
        while pos < len && !self.draft.atoms[pos].is_whitespace() {
            pos += 1;
        }
        self.draft.cursor = pos;
    }

    pub fn home(&mut self) {
        self.draft.cursor = self.draft.atoms[..self.draft.cursor]
            .iter()
            .rposition(Atom::is_newline)
            .map_or(0, |i| i + 1);
    }

    pub fn end(&mut self) {
        self.draft.cursor = self.draft.atoms[self.draft.cursor..]
            .iter()
            .position(Atom::is_newline)
            .map_or(self.draft.atoms.len(), |i| i + self.draft.cursor);
    }

    /// Kill from cursor to the end of the current line (Ctrl+K). If the cursor
    /// is already at a newline, deletes that newline.
    pub fn kill_to_eol(&mut self) {
        let start = self.draft.cursor;
        if start >= self.draft.atoms.len() {
            return;
        }
        if self.draft.atoms[start].is_newline() {
            self.change(start, 1, vec![]);
            return;
        }
        let end = self.draft.atoms[start..]
            .iter()
            .position(Atom::is_newline)
            .map_or(self.draft.atoms.len(), |i| start + i);
        if end > start {
            self.change(start, end - start, vec![]);
        }
    }

    pub fn delete_word(&mut self) {
        let end = self.draft.cursor;
        if end == 0 {
            return;
        }
        if self.draft.atoms[end - 1].is_newline() {
            self.change(end - 1, 1, vec![]);
            return;
        }
        let mut start = end;
        while start > 0
            && !self.draft.atoms[start - 1].is_newline()
            && self.draft.atoms[start - 1].is_whitespace()
        {
            start -= 1;
        }
        while start > 0 && !self.draft.atoms[start - 1].is_whitespace() {
            start -= 1;
        }
        if end > start {
            self.change(start, end - start, vec![]);
        }
    }

    pub fn delete_word_forward(&mut self) {
        let start = self.draft.cursor;
        let len = self.draft.atoms.len();
        if start >= len {
            return;
        }
        let mut end = start;
        while end < len && self.draft.atoms[end].is_whitespace() {
            end += 1;
        }
        while end < len && !self.draft.atoms[end].is_whitespace() {
            end += 1;
        }
        if end > start {
            self.change(start, end - start, vec![]);
        }
    }

    pub fn undo(&mut self) {
        if let Some(change) = self.undo.pop() {
            self.undo_bytes -= change.bytes();
            self.replace(change.at, change.inserted.len(), &change.removed);
            self.draft.cursor = change.before;
            self.redo.push(change);
        }
    }

    pub fn redo(&mut self) {
        if let Some(change) = self.redo.pop() {
            self.undo_bytes += change.bytes();
            self.replace(change.at, change.removed.len(), &change.inserted);
            self.draft.cursor = change.after;
            self.undo.push(change);
        }
    }

    pub fn pastes(&self) -> usize {
        self.draft
            .atoms
            .iter()
            .filter(|a| matches!(a, Atom::Paste { .. }))
            .count()
    }

    pub fn files(&self) -> usize {
        self.draft
            .atoms
            .iter()
            .filter(|a| matches!(a, Atom::File { .. }))
            .count()
    }

    pub fn images(&self) -> usize {
        self.draft
            .atoms
            .iter()
            .filter(|a| matches!(a, Atom::Image { .. }))
            .count()
    }

    pub fn attached_files(&self) -> Vec<String> {
        self.draft
            .atoms
            .iter()
            .filter_map(|a| match a {
                Atom::File { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect()
    }

    fn next_atom_is_whitespace(&self) -> bool {
        self.draft
            .atoms
            .get(self.draft.cursor)
            .is_some_and(Atom::is_whitespace)
    }

    fn atoms_for_text(&mut self, text: &str, paste: bool) -> Vec<Atom> {
        if paste && (text.len() >= 256 || text.bytes().filter(|b| *b == b'\n').count() >= 2) {
            self.next_paste += 1;
            let lines = text.bytes().filter(|b| *b == b'\n').count() + 1;
            vec![Atom::Paste {
                text: Arc::from(text),
                label: format!(
                    "[paste {} · {lines} lines · {}]",
                    self.next_paste,
                    size(text.len())
                ),
            }]
        } else {
            text.graphemes(true)
                .map(|s| Atom::Text(s.to_owned()))
                .collect()
        }
    }

    fn change(&mut self, at: usize, count: usize, inserted: Vec<Atom>) {
        let removed = self.draft.atoms[at..at + count].to_vec();
        let change = Change {
            at,
            removed,
            after: at + inserted.len(),
            inserted,
            before: self.draft.cursor,
        };
        self.replace(at, count, &change.inserted);
        self.draft.cursor = change.after;
        self.undo_bytes += change.bytes();
        self.undo.push(change);
        while self.undo.len() > MAX_UNDO || self.undo_bytes > MAX_UNDO_BYTES {
            self.undo_bytes -= self.undo.remove(0).bytes();
        }
        self.redo.clear();
    }

    fn replace(&mut self, at: usize, count: usize, inserted: &[Atom]) {
        self.draft.bytes -= self.draft.atoms[at..at + count]
            .iter()
            .map(|a| a.content().len())
            .sum::<usize>();
        self.draft.bytes += inserted.iter().map(|a| a.content().len()).sum::<usize>();
        self.draft
            .atoms
            .splice(at..at + count, inserted.iter().cloned());
    }
}

impl Change {
    fn bytes(&self) -> usize {
        self.removed
            .iter()
            .chain(&self.inserted)
            .map(|a| a.content().len())
            .sum()
    }
}

pub fn size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_navigation_and_kill_to_eol_work_with_undo() {
        let mut buf = Buffer::default();
        buf.insert("hello world\nsecond line", false).unwrap();
        buf.word_left();
        assert_eq!(buf.draft.cursor, 19); // start of "line"
        buf.word_left();
        assert_eq!(buf.draft.cursor, 12); // start of "second"
        buf.word_right();
        assert_eq!(buf.draft.cursor, 18); // end of "second"
        buf.kill_to_eol();
        assert_eq!(buf.content(), "hello world\nsecond");
        buf.undo();
        assert_eq!(buf.content(), "hello world\nsecond line");

        // Kill on first line leaves the newline intact, second kill joins lines.
        buf.draft.cursor = 5;
        buf.kill_to_eol();
        assert_eq!(buf.content(), "hello\nsecond line");
        buf.kill_to_eol();
        assert_eq!(buf.content(), "hellosecond line");
    }

    #[test]
    fn file_and_image_chips_are_atomic_and_detected_for_at_queries() {
        let mut buf = Buffer::default();
        buf.insert("check @src/buf", false).unwrap();
        assert_eq!(buf.active_file_query(), Some((6, "src/buf".into())));
        buf.insert_file_replacing(6, "src/terminal/input/buffer.rs".into())
            .unwrap();
        assert_eq!(buf.content(), "check @src/terminal/input/buffer.rs ");
        assert_eq!(buf.attached_files(), vec!["src/terminal/input/buffer.rs"]);
        assert_eq!(buf.active_file_query(), None);

        // Email address does not trigger @file autocomplete.
        buf.insert("user@example.com", false).unwrap();
        assert_eq!(buf.active_file_query(), None);

        // Image chip records dimensions and counts cleanly.
        let label = buf
            .insert_image("/tmp/shot.png".into(), Some(1280), Some(720), true)
            .unwrap();
        assert_eq!(label, "[image 1 · 1280×720]");
        assert_eq!(buf.images(), 1);
    }
}
