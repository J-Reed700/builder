//! Where in its file an edit falls, for showing it to a person.
use super::{FileEdit, MAX_FILE, Workspace, edit::read_regular_file_bounded};
use crate::Action;

/// A change to a file, and what a diff of it needs besides.
#[derive(Clone, Debug)]
pub struct FileChange {
    pub action: Action,
    /// The line each edit of `action` starts at; `None` when that is not known.
    pub lines: Vec<Option<usize>>,
}

impl FileChange {
    /// The change `action` is about to make; `None` when it changes no file.
    pub fn before(action: &Action, workspace: &Workspace) -> Option<Self> {
        Self::locate(action, workspace, |old, _| old)
    }

    /// The change `action` has made.
    pub fn after(action: &Action, workspace: &Workspace) -> Option<Self> {
        Self::locate(action, workspace, |_, new| new)
    }

    /// Find each edit by the side of it that is in the file now.
    fn locate(
        action: &Action,
        workspace: &Workspace,
        side: for<'a> fn(&'a str, &'a str) -> &'a str,
    ) -> Option<Self> {
        let path = action.target_path().filter(|_| action.is_file_mutation())?;
        let edits: Vec<(&str, &str)> = match action {
            Action::EditFile { old, new, .. } => vec![(old, new)],
            Action::MultiEdit { edits, .. }
            | Action::ApplyPatch {
                edits: Some(edits), ..
            } => edits
                .iter()
                .map(|FileEdit { old, new, .. }| (old.as_deref().unwrap_or(""), new.as_str()))
                .collect(),
            _ => Vec::new(),
        };
        let text = (!edits.is_empty())
            .then(|| workspace.resolve(path).ok())
            .flatten()
            .and_then(|path| read_regular_file_bounded(&path, MAX_FILE, "", "").ok()?)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_default();
        let lines = edits
            .iter()
            .map(|(old, new)| only_line_of(&text, side(old, new)))
            .collect();
        Some(Self {
            action: action.clone(),
            lines,
        })
    }
}

/// The line `part` starts at in `text`, when it is there exactly once.
fn only_line_of(text: &str, part: &str) -> Option<usize> {
    if part.trim().is_empty() {
        return None;
    }
    let at = text.find(part)?;
    let next = at + part.chars().next().map_or(1, char::len_utf8);
    (!text[next..].contains(part)).then(|| text[..at].matches('\n').count() + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_is_found_before_and_after_it_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let file = dir.path().join("a.txt");
        let action = Action::EditFile {
            path: "a.txt".into(),
            old: "three".into(),
            new: "3".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        };
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        let lines = |change: Option<FileChange>| change.unwrap().lines;
        assert_eq!(lines(FileChange::before(&action, &workspace)), [Some(3)]);
        assert_eq!(lines(FileChange::after(&action, &workspace)), [None]);
        std::fs::write(&file, "one\ntwo\n3\n").unwrap();
        assert_eq!(lines(FileChange::after(&action, &workspace)), [Some(3)]);
        std::fs::write(&file, "3\ntwo\n3\n").unwrap();
        assert_eq!(lines(FileChange::after(&action, &workspace)), [None]);
    }
}
