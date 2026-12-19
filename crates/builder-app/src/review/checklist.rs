//! The checklist: Builder's built-in items, then every bullet of the
//! project's `.builder/review.md`, where `/review lesson` adds what a review
//! once missed.

use super::{Item, Source};
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

/// The project's checklist, relative to the workspace root.
pub const PROJECT_FILE: &str = ".builder/review.md";

/// Project items read, at most; the rest are left out with a notice.
pub const MAX_PROJECT_ITEMS: usize = 40;
/// The longest item, in bytes; a longer one is cut.
pub const MAX_ITEM_BYTES: usize = 400;
/// The longest lesson `/review lesson` accepts, in bytes.
pub const MAX_LESSON_BYTES: usize = 400;

const LESSONS: &str = "## Lessons";

/// Each written against a way a review has gone wrong: a claim nobody
/// checked, a call path nobody followed, a branch read halfway, a value
/// whose units or timezone nobody looked up.
pub const BUILTIN: [&str; 8] = [
    "Every claim about the code rests on a tool call in this review: a read of the lines, or a search showing something present or absent. Nothing from memory or the PR description.",
    "Each new command, flag, setting, tool, event or public function is wired: called where it should be, in the help and command tables, documented, tested, and on every surface its siblings are on (terminal, remote, web).",
    "Each changed conditional is traced on both branches, with its early returns, defaults and error paths.",
    "Each value shown to the user is checked where it is written: units, timezone (UTC or local), format, rounding.",
    "Tests cover the new behavior and would fail without the change; changed tests still test what their names say.",
    "Docs, help text and messages match what the code now does.",
    "Errors are not swallowed: a failure reaches the user or the log, and is not reported as success.",
    "The change adds no stray files (backups, .orig, .rej, debug output) and no secrets.",
];

/// The built-in items, the project's, then `derived`, each source numbered
/// from 1. `notices` gets one line for anything left out.
pub fn items(root: &Path, derived: Vec<String>, notices: &mut Vec<String>) -> Result<Vec<Item>> {
    let mut items = Item::numbered(
        Source::Builtin,
        BUILTIN.iter().map(|text| (*text).to_owned()),
    );
    let path = root.join(PROJECT_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let mut project = bullets(&text);
            if project.len() > MAX_PROJECT_ITEMS {
                notices.push(format!(
                    "{PROJECT_FILE} has {} items; the review uses the first {MAX_PROJECT_ITEMS}.",
                    project.len()
                ));
                project.truncate(MAX_PROJECT_ITEMS);
            }
            items.extend(Item::numbered(Source::Project, project));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("Could not read {}", path.display()));
        }
    }
    items.extend(Item::numbered(Source::Diff, derived));
    Ok(items)
}

/// Every bullet of `markdown` (`-`, `*`, `+` or `1.`), its continuation lines
/// joined, each cut to [`MAX_ITEM_BYTES`]. Headings and prose are not items.
pub fn bullets(markdown: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    let mut open = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if let Some(text) = bullet(trimmed) {
            items.push(text.to_owned());
            open = true;
        } else if open
            && !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && line.starts_with([' ', '\t'])
        {
            let last = items.last_mut().expect("an open bullet");
            last.push(' ');
            last.push_str(trimmed);
        } else {
            open = false;
        }
    }
    items
        .into_iter()
        .map(|text| {
            builder_core::text::clip(text.trim(), MAX_ITEM_BYTES)
                .0
                .to_owned()
        })
        .filter(|text| !text.is_empty())
        .collect()
}

fn bullet(line: &str) -> Option<&str> {
    if let Some(rest) = line.strip_prefix(['-', '*', '+'])
        && rest.starts_with(' ')
    {
        return Some(rest.trim());
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let rest = line[digits..].strip_prefix(['.', ')'])?;
    (digits > 0 && rest.starts_with(' ')).then(|| rest.trim())
}

/// Adds `lesson` as a bullet at the end of the project checklist's
/// `## Lessons` section, creating the file or the section as needed.
/// Returns the file written.
pub fn append_lesson(root: &Path, lesson: &str) -> Result<PathBuf> {
    let lesson = lesson.split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!(
        !lesson.is_empty(),
        "Usage: /review lesson <what the review must check>"
    );
    ensure!(
        lesson.len() <= MAX_LESSON_BYTES,
        "A lesson is at most {MAX_LESSON_BYTES} bytes; this one is {}",
        lesson.len()
    );
    let path = root.join(PROJECT_FILE);
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("Could not read {}", path.display()));
        }
    };
    let text = with_lesson(&existing, &lesson);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Could not create {}", parent.display()))?;
    }
    std::fs::write(&path, text).with_context(|| format!("Could not write {}", path.display()))?;
    Ok(path)
}

fn with_lesson(existing: &str, lesson: &str) -> String {
    if existing.trim().is_empty() {
        return format!(
            "# Review checklist\n\nBuilder's `/review` adds every bullet in this file to its built-in checklist.\n\n{LESSONS}\n\n- {lesson}\n"
        );
    }
    let lines: Vec<&str> = existing.lines().collect();
    let Some(heading) = lines.iter().position(|line| line.trim() == LESSONS) else {
        return format!("{}\n\n{LESSONS}\n\n- {lesson}\n", existing.trim_end());
    };
    // The section ends at the next heading; the lesson goes after its last
    // non-blank line.
    let end = lines[heading + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('#'))
        .map_or(lines.len(), |offset| heading + 1 + offset);
    let last = (heading..end)
        .rev()
        .find(|&index| !lines[index].trim().is_empty())
        .unwrap_or(heading);
    let mut out: Vec<String> = lines[..=last]
        .iter()
        .map(|line| (*line).to_owned())
        .collect();
    if last == heading {
        out.push(String::new());
    }
    out.push(format!("- {lesson}"));
    if end < lines.len() {
        out.push(String::new());
        out.extend(lines[end..].iter().map(|line| (*line).to_owned()));
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

#[cfg(test)]
pub(super) fn with_lesson_for_test(existing: &str, lesson: &str) -> String {
    with_lesson(existing, lesson)
}
