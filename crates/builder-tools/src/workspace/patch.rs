//! Atomic unified-diff and line-anchored patch application.
//!
//! Designed for high edit reliability with local 27B/35B models: supports both
//! standard unified-diff hunks (`@@ -old +new @@`) with bounded unique-offset
//! fuzz recovery, and [`FileEdit`]s: exact-text or 1-based line-anchored
//! replacements, with optional verification and clear mismatch diagnostics.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// Maximum number of line-anchored edits allowed in a single `apply_patch` call.
pub const MAX_PATCH_EDITS: usize = 50;
/// Maximum line offset distance when searching for a unique fuzzy hunk match.
const MAX_FUZZ_OFFSET: usize = 50;

/// One edit of a file, in either of two shapes, for `multi_edit` and
/// `apply_patch` alike: models carry one tool's argument names to the other,
/// and a different shape is no reason to fail.
///
/// * By text: `old` is replaced by `new`, once and uniquely, or at every
///   match with `replace_all`.
/// * By line: `start_line..=end_line` (1-based, inclusive) is replaced by
///   `new`. Either bound may be left out: it is inferred from the lines `old`
///   spans, or the edit covers one line. `old`, when given, must be those
///   lines, or occur within them (then only that text is replaced), so a
///   stale line number fails instead of changing the wrong lines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileEdit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    /// Optional content-hash line anchor (`"42:a3"`) verified against the
    /// file's current line hash before applying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_anchor: Option<String>,
    /// Optional inclusive end content-hash line anchor (`"58:f1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_anchor: Option<String>,
    /// Also read as `old_text`, `old_string` and `expected_old`, the names
    /// other edit tools give it.
    #[serde(
        default,
        alias = "old_text",
        alias = "old_string",
        alias = "expected_old",
        skip_serializing_if = "Option::is_none"
    )]
    pub old: Option<String>,
    /// Also read as `new_text` or `new_string`. Empty deletes.
    #[serde(alias = "new_text", alias = "new_string")]
    pub new: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_all: bool,
}

impl FileEdit {
    /// An edit of `old` text, once.
    pub fn text(old: impl Into<String>, new: impl Into<String>) -> Self {
        Self {
            old: Some(old.into()),
            new: new.into(),
            ..Self::default()
        }
    }

    /// An edit of lines `start..=end`.
    pub fn lines(start: usize, end: usize, new: impl Into<String>) -> Self {
        Self {
            start_line: Some(start),
            end_line: Some(end),
            new: new.into(),
            ..Self::default()
        }
    }

    pub fn by_line(&self) -> bool {
        self.start_line.is_some()
            || self.end_line.is_some()
            || self.start_anchor.is_some()
            || self.end_anchor.is_some()
    }

    /// `old` as the text a line edit checks, without at most one trailing line
    /// terminator: an empty `old` checks nothing, while `"\n"` checks a blank
    /// line.
    fn expected(&self) -> Option<String> {
        let raw = self.old.as_deref()?;
        if raw.is_empty() {
            return None;
        }
        let normalized = raw.replace("\r\n", "\n");
        Some(
            normalized
                .strip_suffix('\n')
                .unwrap_or(&normalized)
                .to_owned(),
        )
    }

    /// Resolved 1-based inclusive `(start, end)` line range for a line-anchored
    /// edit, inferring a missing bound from `old` using saturating arithmetic.
    pub fn line_range(&self) -> Option<(usize, usize)> {
        let spanned = self
            .expected()
            .as_ref()
            .map_or(1, |old| old.split('\n').count());
        let start = self.start_line.or_else(|| {
            self.start_anchor
                .as_deref()
                .and_then(|raw| super::hashline::parse_anchor(raw).ok())
                .map(|a| a.line)
        });
        let end = self.end_line.or_else(|| {
            self.end_anchor
                .as_deref()
                .and_then(|raw| super::hashline::parse_anchor(raw).ok())
                .map(|a| a.line)
        });
        match (start, end) {
            (Some(start), Some(end)) => Some((start, end)),
            (Some(start), None) => Some((start, start.saturating_add(spanned - 1))),
            (None, Some(end)) => Some((end.saturating_sub(spanned - 1), end)),
            (None, None) => None,
        }
    }
}

/// Summary of an applied patch produced in memory before atomic write.
#[derive(Debug, Clone)]
pub struct PatchOutcome {
    pub content: String,
    pub hunks_applied: usize,
    pub fuzzy_hunks: usize,
}

#[derive(Debug, Clone)]
enum HunkOp {
    Context(String),
    Delete(String),
    Insert(String),
}

#[derive(Debug, Clone)]
struct UnifiedHunk {
    old_start: Option<usize>,
    ops: Vec<HunkOp>,
    /// A `\ No newline at end of file` marker follows a context or deleted line:
    /// the old file's final line has no terminator.
    old_unterminated: bool,
    /// The marker follows a context or inserted line: the new file's final line
    /// has no terminator.
    new_unterminated: bool,
}

/// One line of a file: its text without the terminator, and that terminator.
#[derive(Debug, Clone)]
struct Line {
    text: String,
    /// The terminator the line had in the original file. `None` for lines the
    /// patch introduces and for an unterminated final line; both take the file's
    /// dominant ending if they end up terminated.
    eol: Option<&'static str>,
}

impl Line {
    fn new(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            eol: None,
        }
    }
}

/// Split `text` into lines, remembering each line's own terminator so lines a
/// patch does not touch are written back byte for byte.
fn split_lines(text: &str) -> Vec<Line> {
    text.split_inclusive('\n')
        .map(|segment| match segment.strip_suffix('\n') {
            Some(body) => match body.strip_suffix('\r') {
                Some(body) => Line {
                    text: body.to_owned(),
                    eol: Some("\r\n"),
                },
                None => Line {
                    text: body.to_owned(),
                    eol: Some("\n"),
                },
            },
            None => Line::new(segment),
        })
        .collect()
}

/// How to write lines back: the file's dominant line ending for lines without
/// one of their own, and whether the final line is terminated.
#[derive(Debug, Clone, Copy)]
struct Layout {
    /// `"\r\n"` when most of the file's terminated lines end in CRLF, otherwise `"\n"`.
    eol: &'static str,
    trailing_newline: bool,
}

impl Layout {
    fn detect(text: &str, lines: &[Line]) -> Self {
        let terminated = lines.iter().filter(|l| l.eol.is_some()).count();
        let crlf = lines.iter().filter(|l| l.eol == Some("\r\n")).count();
        Self {
            eol: if crlf * 2 > terminated { "\r\n" } else { "\n" },
            trailing_newline: text.ends_with('\n'),
        }
    }

    fn join(self, lines: &[Line]) -> String {
        let mut text = String::new();
        for (i, line) in lines.iter().enumerate() {
            text.push_str(&line.text);
            if i + 1 < lines.len() || self.trailing_newline {
                text.push_str(line.eol.unwrap_or(self.eol));
            }
        }
        text
    }
}

/// Apply a unified-diff patch string to `original`, returning the updated file
/// contents or a diagnostic error without modifying anything on disk.
pub fn apply_unified_diff(original: &str, patch: &str) -> Result<PatchOutcome> {
    let hunks = parse_unified_diff(patch)?;
    ensure!(
        !hunks.is_empty(),
        "Patch contains no hunks (expected one or more `@@ ... @@` sections)"
    );

    let mut lines = split_lines(original);
    let mut layout = Layout::detect(original, &lines);
    let mut line_delta: isize = 0;
    let mut fuzzy_hunks = 0usize;

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        let expected_old: Vec<&str> = hunk
            .ops
            .iter()
            .filter_map(|op| match op {
                HunkOp::Context(s) | HunkOp::Delete(s) => Some(s.as_str()),
                HunkOp::Insert(_) => None,
            })
            .collect();
        // Pure insertion hunk (no context/delete lines): anchor at old_start.
        if expected_old.is_empty() {
            let insert_at = hunk
                .old_start
                .map(|s| {
                    let base = s.saturating_sub(1) as isize + line_delta;
                    base.max(0) as usize
                })
                .unwrap_or(lines.len())
                .min(lines.len());
            let inserted = new_side(hunk, &[]);
            line_delta += inserted.len() as isize;
            lines.splice(insert_at..insert_at, inserted);
            continue;
        }

        let target_idx = hunk.old_start.map(|s| {
            let adjusted = s.saturating_sub(1) as isize + line_delta;
            adjusted.max(0) as usize
        });

        let (matched_at, used_fuzzy) =
            locate_hunk(&lines, &expected_old, target_idx, hunk_idx + 1, hunks.len())?;
        if used_fuzzy {
            fuzzy_hunks += 1;
        }

        let end = matched_at + expected_old.len();
        let replacement = new_side(hunk, &lines[matched_at..end]);
        line_delta += replacement.len() as isize - expected_old.len() as isize;
        lines.splice(matched_at..end, replacement);
    }

    // The original's terminator state stands unless the patch says otherwise: a
    // new-side marker removes the terminator, an old-side-only marker means the
    // patch adds one (the final line gained a terminator).
    if hunks.iter().any(|h| h.new_unterminated) {
        layout.trailing_newline = false;
    } else if original.is_empty() || hunks.iter().any(|h| h.old_unterminated) {
        layout.trailing_newline = true;
    }

    Ok(PatchOutcome {
        content: layout.join(&lines),
        hunks_applied: hunks.len(),
        fuzzy_hunks,
    })
}

/// Apply `edits` atomically to `original`: the line edits first, all
/// numbered against `original`, then the text edits in order, each to the
/// result of the one before. Any failure applies none.
pub fn apply_edits(original: &str, edits: &[FileEdit]) -> Result<PatchOutcome> {
    ensure!(
        (1..=MAX_PATCH_EDITS).contains(&edits.len()),
        "Takes 1–{MAX_PATCH_EDITS} edits"
    );
    let mut content = apply_line_edits(original, edits)?;
    for (index, edit) in edits.iter().enumerate().filter(|(_, e)| !e.by_line()) {
        let Some(old) = edit.old.as_deref() else {
            bail!(
                "Edit {} has neither `old` (the exact text to replace) nor start_line/end_line (the lines to replace)",
                index + 1
            );
        };
        content =
            super::edit::replace(&content, old, &edit.new, edit.replace_all).map_err(|error| {
                anyhow::anyhow!(
                    "Edit {} of {} failed, so none were applied: {error:#}",
                    index + 1,
                    edits.len()
                )
            })?;
    }
    Ok(PatchOutcome {
        content,
        hunks_applied: edits.len(),
        fuzzy_hunks: 0,
    })
}

/// A line edit resolved against the file: the lines it replaces and the
/// text that replaces them.
struct LineSpan {
    index: usize,
    start: usize,
    end: usize,
    text: String,
    /// True when `text` came from replacing a substring inside `actual`
    /// (which has no trailing line terminator), so a trailing `\n` is a real
    /// blank line and an empty string is an emptied line rather than a deletion.
    in_place_substring: bool,
}

/// Apply the line edits among `edits` to `original`; text edits are left for
/// [`apply_edits`].
fn apply_line_edits(original: &str, edits: &[FileEdit]) -> Result<String> {
    let mut lines = split_lines(original);
    let layout = Layout::detect(original, &lines);
    let total_lines = lines.len();

    let line_texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
    // Resolve and validate every range first, then reject overlaps.
    let mut spans = Vec::new();
    for (index, edit) in edits.iter().enumerate().filter(|(_, e)| e.by_line()) {
        let expected = edit.expected();
        let number = index + 1;
        let anchor_start = match edit.start_anchor.as_deref() {
            Some(raw) => {
                let parsed = super::hashline::parse_anchor(raw)?;
                super::hashline::verify_anchor(&line_texts, &parsed)?;
                if let Some(explicit) = edit.start_line {
                    ensure!(
                        explicit == parsed.line,
                        "Edit {number} has conflicting start_line {explicit} and start_anchor {}",
                        parsed.display()
                    );
                }
                Some(parsed.line)
            }
            None => None,
        };
        let anchor_end = match edit.end_anchor.as_deref() {
            Some(raw) => {
                let parsed = super::hashline::parse_anchor(raw)?;
                super::hashline::verify_anchor(&line_texts, &parsed)?;
                if let Some(explicit) = edit.end_line {
                    ensure!(
                        explicit == parsed.line,
                        "Edit {number} has conflicting end_line {explicit} and end_anchor {}",
                        parsed.display()
                    );
                }
                Some(parsed.line)
            }
            None => None,
        };
        let spanned = expected.as_ref().map_or(1, |old| old.split('\n').count());
        let (start, end) = match (
            edit.start_line.or(anchor_start),
            edit.end_line.or(anchor_end),
        ) {
            (Some(start), Some(end)) => (start, end),
            (Some(start), None) => (start, start.saturating_add(spanned - 1)),
            (None, Some(end)) => (end.saturating_sub(spanned - 1), end),
            (None, None) => unreachable!("a line edit names a line or anchor"),
        };
        ensure!(
            start >= 1,
            "Edit {number} has invalid start_line {start} (must be >= 1)"
        );
        ensure!(
            end >= start,
            "Edit {number} has end_line {end} before start_line {start}"
        );
        ensure!(
            end <= total_lines,
            "Edit {number} targets lines {start}–{end}, but file only has {total_lines} lines"
        );
        let actual = lines[start - 1..end]
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let (text, in_place_substring) = match expected {
            None => (edit.new.clone(), false),
            Some(old) if old == actual => (edit.new.clone(), false),
            Some(old) => {
                let matches = actual.matches(old.as_str()).count();
                if matches == 1 || (edit.replace_all && matches > 0) {
                    (actual.replace(old.as_str(), &edit.new), true)
                } else {
                    bail!(
                        "Edit {number} failed verification at lines {start}–{end}: `old` is neither those lines nor text found {} in them.\nExpected:\n{old}\nActual:\n{actual}",
                        if matches > 1 { "once" } else { "anywhere" }
                    );
                }
            }
        };
        spans.push(LineSpan {
            index,
            start,
            end,
            text,
            in_place_substring,
        });
    }
    if spans.is_empty() {
        return Ok(original.to_owned());
    }

    spans.sort_by_key(|span| (span.start, span.end));
    for pair in spans.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        ensure!(
            a.end < b.start,
            "Overlapping line edits: edit {} ({}–{}) overlaps edit {} ({}–{})",
            a.index + 1,
            a.start,
            a.end,
            b.index + 1,
            b.start,
            b.end
        );
    }

    // Apply from bottom to top so earlier line numbers stay valid.
    for span in spans.into_iter().rev() {
        let replacement: Vec<Line> = if span.in_place_substring {
            span.text
                .split('\n')
                .map(|l| Line::new(l.strip_suffix('\r').unwrap_or(l)))
                .collect()
        } else if span.text.is_empty() {
            Vec::new()
        } else {
            let stripped = span.text.strip_suffix('\n').unwrap_or(&span.text);
            stripped
                .split('\n')
                .map(|l| Line::new(l.strip_suffix('\r').unwrap_or(l)))
                .collect()
        };
        lines.splice(span.start - 1..span.end, replacement);
    }
    Ok(layout.join(&lines))
}

/// The lines a hunk leaves in place of the `old` lines it matched. Context
/// keeps the file's own line, terminator included; only inserted lines are new.
fn new_side(hunk: &UnifiedHunk, old: &[Line]) -> Vec<Line> {
    let mut old = old.iter();
    hunk.ops
        .iter()
        .filter_map(|op| match op {
            HunkOp::Context(_) => old.next().cloned(),
            HunkOp::Delete(_) => {
                old.next();
                None
            }
            HunkOp::Insert(text) => Some(Line::new(text)),
        })
        .collect()
}

fn parse_unified_diff(patch: &str) -> Result<Vec<UnifiedHunk>> {
    let mut hunks = Vec::new();
    let mut current: Option<UnifiedHunk> = None;

    for raw_line in patch.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with("@@") {
            if let Some(h) = current.take() {
                hunks.push(h);
            }
            let old_start = parse_hunk_header(line)?;
            current = Some(UnifiedHunk {
                old_start,
                ops: Vec::new(),
                old_unterminated: false,
                new_unterminated: false,
            });
            continue;
        }
        if current.is_none() {
            // Skip standard diff headers before the first hunk.
            if line.starts_with("--- ")
                || line.starts_with("+++ ")
                || line.starts_with("diff ")
                || line.starts_with("index ")
                || line.trim().is_empty()
            {
                continue;
            }
            bail!("Unexpected line before first `@@` hunk header: {:?}", line);
        }
        let hunk = current.as_mut().expect("active hunk");
        if line.starts_with("\\ No newline at end of file") {
            match hunk.ops.last() {
                Some(HunkOp::Delete(_)) => hunk.old_unterminated = true,
                Some(HunkOp::Insert(_)) => hunk.new_unterminated = true,
                Some(HunkOp::Context(_)) => {
                    hunk.old_unterminated = true;
                    hunk.new_unterminated = true;
                }
                None => {}
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix(' ') {
            hunk.ops.push(HunkOp::Context(rest.to_owned()));
        } else if let Some(rest) = line.strip_prefix('-') {
            hunk.ops.push(HunkOp::Delete(rest.to_owned()));
        } else if let Some(rest) = line.strip_prefix('+') {
            hunk.ops.push(HunkOp::Insert(rest.to_owned()));
        } else if line.is_empty() {
            // Many models omit the leading space on blank context lines.
            hunk.ops.push(HunkOp::Context(String::new()));
        } else {
            bail!(
                "Invalid unified diff line (expected ' ', '+', or '-' prefix): {:?}",
                line
            );
        }
    }
    if let Some(h) = current.take() {
        hunks.push(h);
    }
    Ok(hunks)
}

/// Parses `@@ -old_start[,old_count] +new_start[,new_count] @@ ...` or bare `@@ ... @@`.
fn parse_hunk_header(line: &str) -> Result<Option<usize>> {
    let rest = line.strip_prefix("@@").unwrap_or(line).trim();
    if rest.starts_with("@@") || rest.is_empty() {
        return Ok(None);
    }
    let inner = rest.split("@@").next().unwrap_or(rest).trim();
    for token in inner.split_whitespace() {
        if let Some(old_spec) = token.strip_prefix('-') {
            let start_str = old_spec.split(',').next().unwrap_or(old_spec);
            let start: usize = start_str.parse().map_err(|_| {
                anyhow::anyhow!("Invalid unified diff hunk header line number in `{line}`")
            })?;
            return Ok(Some(start));
        }
    }
    Ok(None)
}

fn locate_hunk(
    lines: &[Line],
    expected: &[&str],
    target_idx: Option<usize>,
    hunk_num: usize,
    total_hunks: usize,
) -> Result<(usize, bool)> {
    let n = expected.len();
    if n > lines.len() {
        bail!(
            "Hunk {hunk_num} of {total_hunks} expects {n} lines, but file only has {} lines",
            lines.len()
        );
    }

    // 1. Exact match at the stated line number.
    if let Some(idx) = target_idx
        && idx + n <= lines.len()
        && slice_matches_exact(&lines[idx..idx + n], expected)
    {
        return Ok((idx, false));
    }

    // 2. Exact match within bounded search window (or whole file if no line number given).
    let (lo, hi) = match target_idx {
        Some(idx) => (
            idx.saturating_sub(MAX_FUZZ_OFFSET),
            (idx + MAX_FUZZ_OFFSET).min(lines.len() - n),
        ),
        None => (0, lines.len() - n),
    };
    let exact_hits: Vec<usize> = (lo..=hi)
        .filter(|&i| slice_matches_exact(&lines[i..i + n], expected))
        .collect();
    if exact_hits.len() == 1 {
        return Ok((exact_hits[0], target_idx.is_some()));
    }
    if exact_hits.len() > 1 {
        let positions: Vec<String> = exact_hits.iter().map(|i| (i + 1).to_string()).collect();
        bail!(
            "Hunk {hunk_num} of {total_hunks} matched ambiguously at lines {}; add more surrounding context lines.",
            positions.join(", ")
        );
    }

    // 3. Unique trailing-whitespace-tolerant match within window.
    let fuzzy_hits: Vec<usize> = (lo..=hi)
        .filter(|&i| slice_matches_trim_end(&lines[i..i + n], expected))
        .collect();
    if fuzzy_hits.len() == 1 {
        return Ok((fuzzy_hits[0], true));
    }

    // Diagnostic mismatch message showing actual lines near target.
    let preview_start = target_idx.unwrap_or(0).min(lines.len().saturating_sub(1));
    let preview_end = (preview_start + n.max(6)).min(lines.len());
    let actual_preview = lines[preview_start..preview_end]
        .iter()
        .enumerate()
        .map(|(offset, l)| format!("{:>5}|{}", preview_start + offset + 1, l.text))
        .collect::<Vec<_>>()
        .join("\n");
    let expected_preview = expected
        .iter()
        .take(10)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    bail!(
        "Hunk {hunk_num} of {total_hunks} failed to match (no file changes applied).\nExpected context/old lines:\n{expected_preview}\nActual source near line {}:\n{actual_preview}",
        preview_start + 1
    );
}

fn slice_matches_exact(actual: &[Line], expected: &[&str]) -> bool {
    actual
        .iter()
        .zip(expected.iter())
        .all(|(a, e)| a.text == *e)
}

fn slice_matches_trim_end(actual: &[Line], expected: &[&str]) -> bool {
    actual
        .iter()
        .zip(expected.iter())
        .all(|(a, e)| a.text.trim_end() == e.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_applies_multiple_hunks_with_offset_tracking() {
        let original = "fn a() {\n    1\n}\n\nfn b() {\n    2\n}\n";
        let diff = "\
--- a/lib.rs
+++ b/lib.rs
@@ -1,3 +1,4 @@
 fn a() {
-    1
+    let x = 1;
+    x
 }
@@ -5,3 +6,3 @@
 fn b() {
-    2
+    20
 }
";
        let out = apply_unified_diff(original, diff).unwrap();
        assert_eq!(out.hunks_applied, 2);
        assert_eq!(out.fuzzy_hunks, 0);
        assert_eq!(
            out.content,
            "fn a() {\n    let x = 1;\n    x\n}\n\nfn b() {\n    20\n}\n"
        );
    }

    #[test]
    fn unified_diff_recovers_unique_shifted_line_number_and_rejects_mismatch() {
        let original = "line1\nline2\nline3\ntarget_a\ntarget_b\nline6\n";
        let diff = "@@ -1,2 +1,2 @@\n target_a\n-target_b\n+target_c\n";
        let out = apply_unified_diff(original, diff).unwrap();
        assert_eq!(out.fuzzy_hunks, 1);
        assert_eq!(
            out.content,
            "line1\nline2\nline3\ntarget_a\ntarget_c\nline6\n"
        );

        let bad = "@@ -1,2 +1,2 @@\n nonexistent\n-foo\n+bar\n";
        let err = apply_unified_diff(original, bad).unwrap_err().to_string();
        assert!(err.contains("Hunk 1 of 1 failed to match"), "{err}");
        assert!(err.contains("Actual source near line 1"), "{err}");
    }

    #[test]
    fn edits_read_the_field_names_of_every_edit_tool() {
        for fields in [
            r#"{"start_line": 1, "end_line": 1, "new": "x", "old": "y"}"#,
            r#"{"start_line": 1, "end_line": 1, "new_text": "x", "old_text": "y"}"#,
            r#"{"start_line": 1, "end_line": 1, "new_text": "x", "expected_old": "y"}"#,
            r#"{"start_line": 1, "end_line": 1, "new_string": "x", "old_string": "y"}"#,
        ] {
            let edit: FileEdit = serde_json::from_str(fields).unwrap();
            assert_eq!(edit.new, "x");
            assert_eq!(edit.old.as_deref(), Some("y"));
        }
        let edit: FileEdit = serde_json::from_str(r#"{"old": "y", "new": "x"}"#).unwrap();
        assert_eq!(edit, FileEdit::text("y", "x"));
        assert!(serde_json::from_str::<FileEdit>(r#"{"old":"a","new":"b","all":true}"#).is_err());
    }

    #[test]
    fn an_edit_works_by_text_by_line_or_by_both() {
        let original = "one\ntwo\nthree\nfour\nfive\n";
        let applied = |edits: Vec<FileEdit>| apply_edits(original, &edits).map(|out| out.content);

        // By text alone: no line numbers needed.
        assert_eq!(
            applied(vec![FileEdit::text("three", "THREE")]).unwrap(),
            "one\ntwo\nTHREE\nfour\nfive\n"
        );
        // A start line and old text: the end is where the old text ends.
        let edit = FileEdit {
            start_line: Some(2),
            old: Some("two\nthree".into()),
            new: "2-3".into(),
            ..FileEdit::default()
        };
        assert_eq!(applied(vec![edit]).unwrap(), "one\n2-3\nfour\nfive\n");
        // An end line alone covers that one line.
        let edit = FileEdit {
            end_line: Some(5),
            new: "FIVE".into(),
            ..FileEdit::default()
        };
        assert_eq!(
            applied(vec![edit]).unwrap(),
            "one\ntwo\nthree\nfour\nFIVE\n"
        );
        // Old text within the named line replaces only that text.
        let edit = FileEdit {
            start_line: Some(4),
            old: Some("ou".into()),
            new: "OU".into(),
            ..FileEdit::default()
        };
        assert_eq!(
            applied(vec![edit]).unwrap(),
            "one\ntwo\nthree\nfOUr\nfive\n"
        );
        // Line and text edits mix: lines count from the original.
        assert_eq!(
            applied(vec![
                FileEdit::text("five", "5"),
                FileEdit::lines(1, 1, "1")
            ])
            .unwrap(),
            "1\ntwo\nthree\nfour\n5\n"
        );
        // An edit that names neither says what it needs.
        let error = applied(vec![FileEdit {
            new: "x".into(),
            ..FileEdit::default()
        }])
        .unwrap_err()
        .to_string();
        assert!(error.contains("neither `old`"), "{error}");
        // Old text at neither the lines nor within them is a stale line number.
        let edit = FileEdit {
            start_line: Some(1),
            old: Some("three".into()),
            new: "x".into(),
            ..FileEdit::default()
        };
        let error = applied(vec![edit]).unwrap_err().to_string();
        assert!(error.contains("failed verification"), "{error}");
    }

    #[test]
    fn line_edits_verify_expected_old_and_reject_overlaps() {
        let original = "one\ntwo\nthree\nfour\nfive\n";
        let edits = vec![
            FileEdit {
                old: Some("two".into()),
                ..FileEdit::lines(2, 2, "TWO_A\nTWO_B")
            },
            FileEdit {
                old: Some("four\nfive".into()),
                ..FileEdit::lines(4, 5, "FOUR_FIVE")
            },
        ];
        let out = apply_edits(original, &edits).unwrap();
        assert_eq!(out.content, "one\nTWO_A\nTWO_B\nthree\nFOUR_FIVE\n");

        // Mismatched expected_old fails cleanly with diagnostic.
        let bad_verify = vec![FileEdit {
            old: Some("wrong".into()),
            ..FileEdit::lines(2, 2, "x")
        }];
        let err = apply_edits(original, &bad_verify).unwrap_err().to_string();
        assert!(err.contains("failed verification"), "{err}");

        // Overlapping edits are rejected atomically.
        let overlap = vec![FileEdit::lines(1, 3, "a"), FileEdit::lines(3, 4, "b")];
        let err = apply_edits(original, &overlap).unwrap_err().to_string();
        assert!(err.contains("Overlapping line edits"), "{err}");
    }

    #[test]
    fn unified_diff_keeps_missing_final_newline() {
        let diff = "@@ -1,2 +1,2 @@\n a\n-b\n+c\n";
        let out = apply_unified_diff("a\nb", diff).unwrap();
        assert_eq!(out.content, "a\nc");
    }

    #[test]
    fn unified_diff_honors_explicit_newline_markers() {
        // New side explicitly unterminated: terminator removed.
        let diff = "@@ -1,2 +1,2 @@\n a\n-b\n+c\n\\ No newline at end of file\n";
        assert_eq!(apply_unified_diff("a\nb\n", diff).unwrap().content, "a\nc");
        // Old side only unterminated: the patch adds the terminator.
        let diff = "@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n";
        assert_eq!(apply_unified_diff("a\nb", diff).unwrap().content, "a\nc\n");
    }

    #[test]
    fn line_edits_keep_missing_final_newline() {
        let edits = vec![FileEdit::lines(2, 2, "c")];
        assert_eq!(apply_edits("a\nb", &edits).unwrap().content, "a\nc");
    }

    #[test]
    fn unified_diff_preserves_crlf_endings() {
        let original = "one\r\ntwo\r\nthree\r\n";
        let diff = "@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n";
        let out = apply_unified_diff(original, diff).unwrap();
        assert_eq!(out.content, "one\r\nTWO\r\nthree\r\n");
    }

    #[test]
    fn line_edits_preserve_crlf_endings_and_lf_files_stay_lf() {
        let edits = vec![FileEdit {
            old: Some("two".into()),
            ..FileEdit::lines(2, 2, "TWO\nTWO_B")
        }];
        let out = apply_edits("one\r\ntwo\r\nthree", &edits).unwrap();
        assert_eq!(out.content, "one\r\nTWO\r\nTWO_B\r\nthree");
        let out = apply_edits("one\ntwo\nthree\n", &edits).unwrap();
        assert_eq!(out.content, "one\nTWO\nTWO_B\nthree\n");
    }

    #[test]
    fn unified_diff_keeps_each_untouched_lines_own_ending() {
        let original = "a\r\nb\nc\r\nd\ne\n";
        let diff = "@@ -2,3 +2,3 @@\n b\n-c\n+C\n d\n";
        let out = apply_unified_diff(original, diff).unwrap();
        // CRLF and LF are tied, so the changed line takes LF; every other line
        // keeps what it had.
        assert_eq!(out.content, "a\r\nb\nC\nd\ne\n");

        // Dominant CRLF: the new line is CRLF, untouched LF lines stay LF.
        let original = "a\nb\r\nc\r\nd\r\n";
        let diff = "@@ -2,2 +2,2 @@\n b\n-c\n+C\n";
        let out = apply_unified_diff(original, diff).unwrap();
        assert_eq!(out.content, "a\nb\r\nC\r\nd\r\n");
    }

    #[test]
    fn line_edits_keep_each_untouched_lines_own_ending() {
        let edits = vec![FileEdit::lines(1, 1, "A")];
        let out = apply_edits("a\nb\r\nc\r\nd\r\n", &edits).unwrap();
        assert_eq!(out.content, "A\r\nb\r\nc\r\nd\r\n");
        let out = apply_edits("a\r\nb\nc\nd\n", &edits).unwrap();
        assert_eq!(out.content, "A\nb\nc\nd\n");
        let out = apply_edits("a\r\nb\nc\nd\r", &edits).unwrap();
        assert_eq!(out.content, "A\nb\nc\nd\r");
    }

    #[test]
    fn unified_diff_handles_empty_and_newline_only_files() {
        let diff = "@@ -0,0 +1,2 @@\n+one\n+two\n";
        assert_eq!(apply_unified_diff("", diff).unwrap().content, "one\ntwo\n");

        let diff = "@@ -1 +1,2 @@\n \n+x\n";
        assert_eq!(
            apply_unified_diff("\r\n", diff).unwrap().content,
            "\r\nx\r\n"
        );
    }

    #[test]
    fn line_substring_edits_preserve_blank_lines_and_safe_bounds() {
        // Substring edit inside a span ending with a blank line must keep that blank line.
        let edit = FileEdit {
            old: Some("a".into()),
            ..FileEdit::lines(1, 2, "A")
        };
        let out = apply_edits("a\n\nc\n", &[edit]).unwrap();
        assert_eq!(out.content, "A\n\nc\n");

        // Clearing a substring on the last line of a multi-line span empties that line
        // rather than deleting it.
        let edit = FileEdit {
            old: Some("b".into()),
            ..FileEdit::lines(1, 2, "")
        };
        let out = apply_edits("a\nb\nc\n", &[edit]).unwrap();
        assert_eq!(out.content, "a\n\nc\n");

        // `old: "\n"` checks a blank line instead of silently disabling verification.
        let check_blank = FileEdit {
            start_line: Some(1),
            end_line: Some(1),
            old: Some("\n".into()),
            new: "filled".into(),
            ..FileEdit::default()
        };
        assert!(apply_edits("not blank\n", std::slice::from_ref(&check_blank)).is_err());
        assert_eq!(
            apply_edits("\n", &[check_blank]).unwrap().content,
            "filled\n"
        );

        // `old: "a\n\n"` spans two lines (line "a" plus a blank line), not one.
        let two_lines = FileEdit {
            start_line: Some(1),
            end_line: None,
            old: Some("a\n\n".into()),
            new: "A\nB".into(),
            ..FileEdit::default()
        };
        assert_eq!(two_lines.line_range(), Some((1, 2)));
        assert_eq!(
            apply_edits("a\n\nc\n", &[two_lines]).unwrap().content,
            "A\nB\nc\n"
        );

        // Huge start_line must return a clean range error rather than overflowing.
        let huge = FileEdit {
            start_line: Some(usize::MAX),
            end_line: None,
            old: Some("a\nb".into()),
            new: "x".into(),
            ..FileEdit::default()
        };
        assert!(apply_edits("a\nb\n", &[huge]).is_err());
    }

    #[test]
    fn hashline_anchors_verify_lines_and_reject_stale_hashes() {
        let original = "fn one() {}\nfn two() {\n    1\n}\n";
        let h2 = super::super::hashline::line_hash_str(2, "fn two() {");
        let h4 = super::super::hashline::line_hash_str(4, "}");
        let edit = FileEdit {
            start_anchor: Some(format!("2:{h2}")),
            end_anchor: Some(format!("4:{h4}")),
            new: "fn two() {\n    2\n}".into(),
            ..FileEdit::default()
        };
        let out = apply_edits(original, &[edit]).unwrap();
        assert_eq!(out.content, "fn one() {}\nfn two() {\n    2\n}\n");

        // Stale hash fails atomically without modifying anything.
        let stale_byte = if h2.starts_with('0') { "1" } else { "0" };
        let stale = FileEdit {
            start_anchor: Some(format!("2:{stale_byte}{}", &h2[1..])),
            end_anchor: Some(format!("4:{h4}")),
            new: "fn broken() {}".into(),
            ..FileEdit::default()
        };
        let err = apply_edits(original, &[stale]).unwrap_err().to_string();
        assert!(err.contains("Stale line anchor"), "{err}");
    }

    #[test]
    fn unified_diff_appends_after_an_unterminated_crlf_line() {
        let diff = "@@ -1,2 +1,3 @@\n a\n b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n";
        let out = apply_unified_diff("a\r\nb", diff).unwrap();
        assert_eq!(out.content, "a\r\nb\r\nc");
    }

    #[test]
    fn unified_diff_context_marker_keeps_the_final_line_unterminated() {
        let diff = "@@ -1,2 +1,2 @@\n-a\n+A\n b\n\\ No newline at end of file\n";
        assert_eq!(apply_unified_diff("a\nb", diff).unwrap().content, "A\nb");
        assert_eq!(
            apply_unified_diff("a\r\nb", diff).unwrap().content,
            "A\r\nb"
        );
    }
}
