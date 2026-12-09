//! Atomic unified-diff and line-anchored patch application.
//!
//! Designed for high edit reliability with local 27B/35B models: supports both
//! standard unified-diff hunks (`@@ -old +new @@`) with bounded unique-offset
//! fuzz recovery, and explicit 1-based line-anchored replacements (`LineEdit`)
//! with optional `expected_old` verification and clear mismatch diagnostics.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// Maximum number of line-anchored edits allowed in a single `apply_patch` call.
pub const MAX_PATCH_EDITS: usize = 50;
/// Maximum line offset distance when searching for a unique fuzzy hunk match.
const MAX_FUZZ_OFFSET: usize = 50;

/// One 1-based inclusive line-range replacement within `apply_patch`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LineEdit {
    /// 1-based first line to replace (inclusive).
    pub start_line: usize,
    /// 1-based last line to replace (inclusive). Must be `>= start_line`.
    pub end_line: usize,
    /// Replacement text for lines `start_line..=end_line` (may span multiple lines or be empty to delete).
    pub new_text: String,
    /// Optional verification snapshot of the lines currently at `start_line..=end_line`.
    #[serde(default)]
    pub expected_old: Option<String>,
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
}

/// Apply a unified-diff patch string to `original`, returning the updated file
/// contents or a diagnostic error without modifying anything on disk.
pub fn apply_unified_diff(original: &str, patch: &str) -> Result<PatchOutcome> {
    let hunks = parse_unified_diff(patch)?;
    ensure!(
        !hunks.is_empty(),
        "Patch contains no hunks (expected one or more `@@ ... @@` sections)"
    );

    let had_trailing_newline = original.ends_with('\n');
    let mut lines: Vec<String> = split_lines_preserving_empty(original);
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
        let replacement: Vec<String> = hunk
            .ops
            .iter()
            .filter_map(|op| match op {
                HunkOp::Context(s) | HunkOp::Insert(s) => Some(s.clone()),
                HunkOp::Delete(_) => None,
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
            lines.splice(insert_at..insert_at, replacement.iter().cloned());
            line_delta += replacement.len() as isize;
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
        lines.splice(matched_at..end, replacement.iter().cloned());
        line_delta += replacement.len() as isize - expected_old.len() as isize;
    }

    let mut updated = lines.join("\n");
    if (had_trailing_newline || patch_ends_with_newline(patch)) && !lines.is_empty() {
        updated.push('\n');
    }

    Ok(PatchOutcome {
        content: updated,
        hunks_applied: hunks.len(),
        fuzzy_hunks,
    })
}

/// Apply 1-based inclusive line-anchored edits atomically to `original`.
pub fn apply_line_edits(original: &str, edits: &[LineEdit]) -> Result<PatchOutcome> {
    ensure!(
        (1..=MAX_PATCH_EDITS).contains(&edits.len()),
        "apply_patch edits takes 1–{MAX_PATCH_EDITS} line edits"
    );
    let had_trailing_newline = original.ends_with('\n');
    let mut lines: Vec<String> = split_lines_preserving_empty(original);
    let total_lines = lines.len();

    // Validate all ranges first and reject overlaps.
    let mut indexed: Vec<(usize, &LineEdit)> = edits.iter().enumerate().collect();
    for (idx, edit) in &indexed {
        ensure!(
            edit.start_line >= 1,
            "Edit {} has invalid start_line {} (must be >= 1)",
            idx + 1,
            edit.start_line
        );
        ensure!(
            edit.end_line >= edit.start_line,
            "Edit {} has end_line {} before start_line {}",
            idx + 1,
            edit.end_line,
            edit.start_line
        );
        ensure!(
            edit.end_line <= total_lines,
            "Edit {} targets lines {}–{}, but file only has {} lines",
            idx + 1,
            edit.start_line,
            edit.end_line,
            total_lines
        );
        if let Some(expected) = &edit.expected_old {
            let actual = lines[edit.start_line - 1..edit.end_line].join("\n");
            let expected_norm = expected.trim_end_matches('\n');
            if actual != expected_norm {
                bail!(
                    "Edit {} failed verification at lines {}–{}.\nExpected:\n{}\nActual:\n{}",
                    idx + 1,
                    edit.start_line,
                    edit.end_line,
                    expected_norm,
                    actual
                );
            }
        }
    }

    indexed.sort_by_key(|(_, e)| (e.start_line, e.end_line));
    for pair in indexed.windows(2) {
        let (_, a) = pair[0];
        let (_, b) = pair[1];
        ensure!(
            a.end_line < b.start_line,
            "Overlapping line edits: {}–{} overlaps {}–{}",
            a.start_line,
            a.end_line,
            b.start_line,
            b.end_line
        );
    }

    // Apply from bottom to top so earlier line numbers stay valid.
    for (_, edit) in indexed.into_iter().rev() {
        let start = edit.start_line - 1;
        let end = edit.end_line;
        let replacement: Vec<String> = if edit.new_text.is_empty() {
            Vec::new()
        } else {
            let stripped = edit.new_text.strip_suffix('\n').unwrap_or(&edit.new_text);
            stripped.split('\n').map(str::to_owned).collect()
        };
        lines.splice(start..end, replacement);
    }

    let mut updated = lines.join("\n");
    if had_trailing_newline && !lines.is_empty() {
        updated.push('\n');
    }

    Ok(PatchOutcome {
        content: updated,
        hunks_applied: edits.len(),
        fuzzy_hunks: 0,
    })
}

fn split_lines_preserving_empty(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let stripped = text.strip_suffix('\n').unwrap_or(text);
    stripped
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned())
        .collect()
}

fn patch_ends_with_newline(patch: &str) -> bool {
    !patch.contains("\\ No newline at end of file")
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
    lines: &[String],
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
        .map(|(offset, l)| format!("{:>5}|{}", preview_start + offset + 1, l))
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

fn slice_matches_exact(actual: &[String], expected: &[&str]) -> bool {
    actual
        .iter()
        .zip(expected.iter())
        .all(|(a, e)| a.as_str() == *e)
}

fn slice_matches_trim_end(actual: &[String], expected: &[&str]) -> bool {
    actual
        .iter()
        .zip(expected.iter())
        .all(|(a, e)| a.trim_end() == e.trim_end())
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
    fn line_edits_verify_expected_old_and_reject_overlaps() {
        let original = "one\ntwo\nthree\nfour\nfive\n";
        let edits = vec![
            LineEdit {
                start_line: 2,
                end_line: 2,
                new_text: "TWO_A\nTWO_B".into(),
                expected_old: Some("two".into()),
            },
            LineEdit {
                start_line: 4,
                end_line: 5,
                new_text: "FOUR_FIVE".into(),
                expected_old: Some("four\nfive".into()),
            },
        ];
        let out = apply_line_edits(original, &edits).unwrap();
        assert_eq!(out.content, "one\nTWO_A\nTWO_B\nthree\nFOUR_FIVE\n");

        // Mismatched expected_old fails cleanly with diagnostic.
        let bad_verify = vec![LineEdit {
            start_line: 2,
            end_line: 2,
            new_text: "x".into(),
            expected_old: Some("wrong".into()),
        }];
        let err = apply_line_edits(original, &bad_verify)
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed verification"), "{err}");

        // Overlapping edits are rejected atomically.
        let overlap = vec![
            LineEdit {
                start_line: 1,
                end_line: 3,
                new_text: "a".into(),
                expected_old: None,
            },
            LineEdit {
                start_line: 3,
                end_line: 4,
                new_text: "b".into(),
                expected_old: None,
            },
        ];
        let err = apply_line_edits(original, &overlap)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Overlapping line edits"), "{err}");
    }
}
