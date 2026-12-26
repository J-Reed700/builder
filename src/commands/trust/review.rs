//! Rendering and safety verification of a workspace trust review.
use super::rows::{hook_rows, mcp_rows, setting_rows};
use anyhow::{Result, bail};
use builder_config::{
    Gate, TrustState,
    trust::{HOOKS_FILE, MCP_FILE, escape_untrusted as escape},
};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// How many characters of a row go on one line before it wraps.
pub(super) const LINE_CELLS: usize = 100;
/// The most rows a review shows. More than this is refused, not summarized.
pub(super) const MAX_ROWS: usize = 200;
/// The most lines a review may take once rows are wrapped.
pub(super) const MAX_LINES: usize = 600;

/// What a workspace's gated files would do, as lines safe to print. Built
/// from the bytes in a [`Gate`], the ones that load if trust is granted.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Review {
    /// The workspace root, escaped.
    root: String,
    /// The gated files that are there, for pointing the user at them.
    files: String,
    changed: bool,
    /// How the files changed since the pin, when the pin says (see
    /// [`Gate::changes`]).
    changes: Option<Vec<String>>,
    /// Said before the review, such as why part of it is missing.
    note: Option<String>,
    hooks: Vec<Vec<String>>,
    mcp_servers: Vec<Vec<String>>,
    settings: Vec<Vec<String>>,
    /// Files that are there but will not load, and what trusting them does.
    unloadable: Vec<Vec<String>>,
    /// The skill directories that trusting also loads (see
    /// [`Gate::skill_dirs`]).
    skill_dirs: String,
}

impl Review {
    /// `user_servers` are the names in the user's own `mcp.json`.
    pub(super) fn of(gate: &Gate, user_servers: &BTreeSet<String>) -> Self {
        let mut review = Self {
            root: escape(&gate.root().display().to_string()),
            files: gate.present().join(", "),
            changed: gate.state() == TrustState::Changed,
            changes: gate.changes().map(<[String]>::to_vec),
            skill_dirs: gate.skill_dirs().join(" and "),
            ..Self::default()
        };
        for file in gate.present() {
            let text = match gate.file(file).text(file) {
                Ok(text) => text.unwrap_or_default(),
                Err(error) => {
                    // Refused or not text: nothing in it would load, and it is
                    // listed so that the review is not silently shorter.
                    review.unloadable.push(vec![
                        escape(&format!("{error:#}")),
                        consequence(file).to_owned(),
                    ]);
                    continue;
                }
            };
            let rows = match match file {
                HOOKS_FILE => hook_rows(text),
                MCP_FILE => mcp_rows(text, user_servers),
                _ => setting_rows(file, text),
            } {
                Ok(rows) => rows,
                Err(problem) => {
                    review.unloadable.push(vec![
                        format!("{file} {problem}"),
                        consequence(file).to_owned(),
                    ]);
                    continue;
                }
            };
            match file {
                HOOKS_FILE => review.hooks = rows,
                MCP_FILE => review.mcp_servers = rows,
                _ => review.settings.extend(rows),
            }
        }
        review
    }

    /// Say `note` (if there is one) before the review.
    pub(super) fn with_note(mut self, note: Option<String>) -> Self {
        self.note = note;
        self
    }

    fn rows(&self) -> usize {
        self.hooks.len() + self.mcp_servers.len() + self.settings.len() + self.unloadable.len()
    }

    /// The review as text for the terminal, or an error saying why it will not
    /// be shown. Every row is in it or it is refused.
    pub(super) fn render(&self) -> Result<String> {
        let files = &self.files;
        if self.rows() > MAX_ROWS {
            bail!(
                "This workspace's configuration has {} entries, too many to review here. \
                 Read {files} yourself; then `builder trust --yes` trusts them as they are.",
                self.rows()
            );
        }
        let mut out = format!(
            "\nThis workspace has Builder configuration you have not trusted:\n  {}\n",
            self.root
        );
        if let Some(note) = &self.note {
            let _ = writeln!(out, "{note}");
        }
        if self.changed {
            match self.changes.as_deref() {
                Some([_, ..]) => {
                    let _ = writeln!(
                        out,
                        "It changed since you trusted it: {}.",
                        self.changes.as_deref().unwrap_or_default().join(", ")
                    );
                }
                _ => out.push_str(
                    "It changed since you trusted it. (That trust did not record which \
                     files, so none is marked; trusting again records them.)\n",
                ),
            }
        }
        let mut lines = 0;
        for (title, rows) in [
            ("Hooks (run commands around tool calls)", &self.hooks),
            ("MCP servers (start these commands)", &self.mcp_servers),
            ("Settings (as set in the files)", &self.settings),
            (
                "Files that will not load (and what trusting them does)",
                &self.unloadable,
            ),
        ] {
            if rows.is_empty() {
                continue;
            }
            let _ = write!(out, "\n{title}:\n");
            for row in rows {
                for (index, line) in row.iter().enumerate() {
                    let (first, rest) = if index == 0 {
                        ("  ", "    ")
                    } else {
                        ("      ", "        ")
                    };
                    for (n, piece) in wrap(line).into_iter().enumerate() {
                        let _ = writeln!(out, "{}{piece}", if n == 0 { first } else { rest });
                        lines += 1;
                    }
                }
            }
        }
        if lines > MAX_LINES {
            bail!(
                "This workspace's configuration is too long to review here ({lines} lines). \
                 Read {files} yourself; then `builder trust --yes` trusts them as they are."
            );
        }
        if !self.skill_dirs.is_empty() {
            let _ = write!(
                out,
                "\nTrusting it also loads the skills in {}: instructions the model may \
                 follow. They are not part of the pin, so a later change to them does \
                 not ask again.\n",
                self.skill_dirs
            );
        }
        // Nothing the files said may reach the terminal as a sequence. Escaping
        // leaves printable ASCII only; if anything else is left, refuse to show it.
        if out
            .chars()
            .any(|c| c != '\n' && !(c.is_ascii_graphic() || c == ' '))
        {
            bail!("The review could not be shown safely; read {files} yourself.");
        }
        Ok(out)
    }
}

/// `text` in pieces of at most [`LINE_CELLS`] characters, broken after a
/// space where there is one in the second half of a piece. No character is
/// dropped, so the pieces joined are the text.
pub(super) fn wrap(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut end = (start + LINE_CELLS).min(chars.len());
        if end < chars.len()
            && let Some(space) = chars[start..end]
                .iter()
                .rposition(|&c| c == ' ')
                .filter(|&at| at >= LINE_CELLS / 2)
        {
            end = start + space + 1;
        }
        pieces.push(chars[start..end].iter().collect());
        start = end;
    }
    if pieces.is_empty() {
        pieces.push(String::new());
    }
    pieces
}

/// What trusting `file` does while it cannot be loaded.
fn consequence(file: &str) -> &'static str {
    match file {
        HOOKS_FILE => "Trusting it refuses every tool call until it is fixed.",
        MCP_FILE => "Trusting it makes MCP servers fail to load until it is fixed.",
        _ => "Trusting it makes every start fail with an invalid project config until it is fixed.",
    }
}
