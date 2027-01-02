//! Colored unified diff renderer with line numbers, hunk context windowing,
//! and intraline change emphasis, for the change a person is asked to approve.
//!
//! What is approved is what runs, so every changed line is shown whole: long
//! ones wrap, nothing is cut off, and characters a terminal would act on or
//! hide are spelled out ([`super::reveal`]). Every function degrades cleanly to
//! plain text when `styled == false` or `NO_COLOR` is active.

use super::{
    ansi,
    format::{DiffCardLine, DiffLineKind},
    reveal,
    theme::{Color, Theme},
};
use builder_tools::{Action, FileEdit};
use imara_diff::{Algorithm, Diff as ImaraDiff, InternedInput};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Options controlling how a diff is windowed, wrapped, and painted.
#[derive(Clone, Copy, Debug)]
pub struct DiffOptions {
    /// Unchanged lines shown around each change.
    pub context_lines: usize,
    pub width: usize,
    pub theme: Theme,
    pub styled: bool,
    pub hyperlinks: bool,
}

impl DiffOptions {
    pub fn with_theme(width: usize, active_theme: Theme, styled: bool) -> Self {
        Self {
            context_lines: 3,
            width: width.max(24),
            theme: active_theme,
            styled,
            hyperlinks: false,
        }
    }

    pub fn with_hyperlinks(mut self, hyperlinks: bool) -> Self {
        self.hyperlinks = hyperlinks;
        self
    }
}

/// One reviewable diff hunk extracted from a file-mutating [`Action`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: usize,
    pub new_start: usize,
    pub lines: Vec<String>,
    pub accepted: bool,
}

/// Rendered diff preview along with its `+N / -M` line delta counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffRender {
    pub added: usize,
    pub removed: usize,
    pub lines: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpKind {
    Context,
    Delete,
    Insert,
}

#[derive(Clone, Debug)]
struct DiffOp<'a> {
    kind: OpKind,
    old_line: Option<usize>,
    new_line: Option<usize>,
    text: &'a str,
}

/// Format a compact `+N -M` edit delta badge.
pub fn format_delta_badge(
    added: usize,
    removed: usize,
    active_theme: Theme,
    styled: bool,
) -> String {
    let mut parts = Vec::new();
    if added > 0 || removed == 0 {
        parts.push(active_theme.paint_fg(
            active_theme.palette.diff_add_fg,
            &format!("+{added}"),
            styled,
        ));
    }
    if removed > 0 {
        parts.push(active_theme.paint_fg(
            active_theme.palette.diff_del_fg,
            &format!("-{removed}"),
            styled,
        ));
    }
    parts.join(" ")
}

/// Count added and removed lines between `old` and `new`.
pub fn diff_counts(old: &str, new: &str) -> (usize, usize) {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = compute_ops(&old_lines, &new_lines, 1);
    let added = ops.iter().filter(|op| op.kind == OpKind::Insert).count();
    let removed = ops.iter().filter(|op| op.kind == OpKind::Delete).count();
    (added, removed)
}

/// Render a colored unified diff between `old` and `new`, starting at `start_line` (1-based).
pub fn render_pair(old: &str, new: &str, start_line: usize, opts: &DiffOptions) -> DiffRender {
    let start = start_line.max(1);
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = compute_ops(&old_lines, &new_lines, start);
    render_ops(&ops, opts)
}

/// Render an already-formatted unified diff patch (e.g. `apply_patch.patch`),
/// every line of it. As `apply_patch` reads it, `---` and `+++` name files only
/// above the first hunk; in a hunk they are changes to lines that start with
/// dashes or pluses themselves.
pub fn render_unified_patch(patch: &str, opts: &DiffOptions) -> DiffRender {
    enum Row<'a> {
        Header(&'a str),
        Change(DiffOp<'a>),
    }
    let mut rows = Vec::new();
    let (mut old_ln, mut new_ln) = (1usize, 1usize);
    let mut in_hunk = false;
    for raw in patch.lines() {
        if raw.starts_with("@@") {
            in_hunk = true;
            if let Some((old, new)) = parse_hunk_header(raw) {
                (old_ln, new_ln) = (old, new);
            }
            rows.push(Row::Header(raw));
            continue;
        }
        let (kind, text) = match raw.as_bytes().first() {
            _ if !in_hunk => (None, raw),
            Some(b'+') => (Some(OpKind::Insert), &raw[1..]),
            Some(b'-') => (Some(OpKind::Delete), &raw[1..]),
            Some(b' ') => (Some(OpKind::Context), &raw[1..]),
            None => (Some(OpKind::Context), raw),
            Some(_) => (None, raw),
        };
        let Some(kind) = kind else {
            rows.push(Row::Header(raw));
            continue;
        };
        let old_line = (kind != OpKind::Insert).then_some(old_ln);
        let new_line = (kind != OpKind::Delete).then_some(new_ln);
        old_ln += usize::from(old_line.is_some());
        new_ln += usize::from(new_line.is_some());
        rows.push(Row::Change(DiffOp {
            kind,
            old_line,
            new_line,
            text,
        }));
    }

    let num_width = number_width(old_ln.max(new_ln));
    let mut render = DiffRender::default();
    let mut run: Vec<DiffOp<'_>> = Vec::new();
    for row in rows {
        match row {
            Row::Change(op) => run.push(op),
            Row::Header(line) => {
                paint_ops(&std::mem::take(&mut run), num_width, opts, &mut render);
                render.lines.extend(header_rows(line, opts));
            }
        }
    }
    paint_ops(&run, num_width, opts, &mut render);
    render
}

/// Render a new-file preview for `write_file`.
pub fn render_write_preview(content: &str, opts: &DiffOptions) -> DiffRender {
    let lines_vec = split_lines(content);
    let ops: Vec<DiffOp<'_>> = lines_vec
        .iter()
        .enumerate()
        .map(|(i, line)| DiffOp {
            kind: OpKind::Insert,
            old_line: None,
            new_line: Some(i + 1),
            text: line,
        })
        .collect();
    render_ops(&ops, opts)
}

/// Render a structured colored diff for any file-mutation [`Action`].
pub fn render_action(action: &Action, opts: &DiffOptions) -> Option<DiffRender> {
    match action {
        Action::EditFile {
            old,
            new,
            replace_all,
            start_anchor,
            end_anchor,
            ..
        } => Some(render_file_edits(
            &[FileEdit {
                start_line: None,
                end_line: None,
                start_anchor: start_anchor.clone(),
                end_anchor: end_anchor.clone(),
                old: Some(old.clone()),
                new: new.clone(),
                replace_all: *replace_all == Some(true),
            }],
            opts,
        )),
        Action::MultiEdit { edits, .. } => Some(render_file_edits(edits, opts)),
        Action::ApplyPatch {
            patch: Some(diff), ..
        } => Some(render_unified_patch(diff, opts)),
        Action::ApplyPatch {
            edits: Some(edits), ..
        } => Some(render_file_edits(edits, opts)),
        Action::WriteFile { content, .. } => Some(render_write_preview(content, opts)),
        _ => None,
    }
}

fn render_file_edits(edits: &[FileEdit], opts: &DiffOptions) -> DiffRender {
    let mut all = DiffRender::default();
    for (idx, edit) in edits.iter().enumerate() {
        let mut facts = Vec::new();
        if edits.len() > 1 {
            facts.push(format!("edit {}/{}", idx + 1, edits.len()));
        }
        let old = edit.old.as_deref().unwrap_or("");
        let lines = edit.line_range();
        // A line edit may replace lines it does not quote.
        if let Some((start, end)) = lines.filter(|_| old.is_empty()) {
            facts.push(if start == end {
                format!("replaces line {start}")
            } else {
                format!("replaces lines {start}–{end}")
            });
        }
        if edit.replace_all {
            facts.push("every match".to_owned());
        }
        if !facts.is_empty() {
            let header = format!("── {} ──", facts.join(" · "));
            all.lines.extend(header_rows(&header, opts));
        }
        let rendered = render_pair(old, &edit.new, lines.map_or(1, |(start, _)| start), opts);
        all.added += rendered.added;
        all.removed += rendered.removed;
        all.lines.extend(rendered.lines);
    }
    all
}

/// A line about the change rather than of it, wrapped to the diff's width.
fn header_rows(line: &str, opts: &DiffOptions) -> Vec<String> {
    let text = shown(line);
    if opts.styled
        && opts.hyperlinks
        && let Some(path_part) = text
            .strip_prefix("+++ b/")
            .or_else(|| text.strip_prefix("--- a/"))
            .or_else(|| text.strip_prefix("+++ "))
            .or_else(|| text.strip_prefix("--- "))
            .filter(|p| !p.is_empty() && *p != "/dev/null")
        && let Some(url) = ansi::file_url(None, path_part, None)
    {
        let prefix_len = text.len() - path_part.len();
        return wrap_ranges(&text, opts.width)
            .into_iter()
            .map(|row| {
                let segment = if row.end <= prefix_len {
                    text[row].to_owned()
                } else if row.start >= prefix_len {
                    ansi::hyperlink(&url, &text[row], opts.styled, opts.hyperlinks)
                } else {
                    format!(
                        "{}{}",
                        &text[row.start..prefix_len],
                        ansi::hyperlink(
                            &url,
                            &text[prefix_len..row.end],
                            opts.styled,
                            opts.hyperlinks
                        )
                    )
                };
                opts.theme
                    .paint_fg(opts.theme.palette.diff_hunk, &segment, opts.styled)
            })
            .collect();
    }
    wrap_ranges(&text, opts.width)
        .into_iter()
        .map(|row| {
            opts.theme
                .paint_fg(opts.theme.palette.diff_hunk, &text[row], opts.styled)
        })
        .collect()
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old_part, after) = rest.split_once(" +")?;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_part = after.split(' ').next()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start.max(1), new_start.max(1)))
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    // A `\r` stays, so a change of line endings alone is still a change.
    text.split('\n').collect()
}

/// Compute line-level diff operations using `imara-diff` (`Algorithm::Histogram`
/// with automatic Myers fallback and human-readable hunk post-processing).
/// Handles arbitrarily large files in O(N log N) without any quadratic DP cliff.
fn compute_ops<'a>(old: &[&'a str], new: &[&'a str], start_line: usize) -> Vec<DiffOp<'a>> {
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix + prefix < old.len()
        && suffix + prefix < new.len()
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(old.len() + new.len());
    let mut old_ln = start_line;
    let mut new_ln = start_line;

    for line in &old[..prefix] {
        ops.push(DiffOp {
            kind: OpKind::Context,
            old_line: Some(old_ln),
            new_line: Some(new_ln),
            text: line,
        });
        old_ln += 1;
        new_ln += 1;
    }

    let mid_old = &old[prefix..old.len() - suffix];
    let mid_new = &new[prefix..new.len() - suffix];

    if !mid_old.is_empty() && !mid_new.is_empty() {
        let mut input: InternedInput<&str> = InternedInput::default();
        input.update_before(mid_old.iter().copied());
        input.update_after(mid_new.iter().copied());
        let mut diff = ImaraDiff::compute(Algorithm::Histogram, &input);
        diff.postprocess_lines(&input);

        let mut prev_before = 0usize;
        for hunk in diff.hunks() {
            let b_start = hunk.before.start as usize;
            let b_end = hunk.before.end as usize;
            let a_start = hunk.after.start as usize;
            let a_end = hunk.after.end as usize;
            for line in &mid_old[prev_before..b_start] {
                ops.push(DiffOp {
                    kind: OpKind::Context,
                    old_line: Some(old_ln),
                    new_line: Some(new_ln),
                    text: line,
                });
                old_ln += 1;
                new_ln += 1;
            }
            for line in &mid_old[b_start..b_end] {
                ops.push(DiffOp {
                    kind: OpKind::Delete,
                    old_line: Some(old_ln),
                    new_line: None,
                    text: line,
                });
                old_ln += 1;
            }
            for line in &mid_new[a_start..a_end] {
                ops.push(DiffOp {
                    kind: OpKind::Insert,
                    old_line: None,
                    new_line: Some(new_ln),
                    text: line,
                });
                new_ln += 1;
            }
            prev_before = b_end;
        }
        for line in &mid_old[prev_before..] {
            ops.push(DiffOp {
                kind: OpKind::Context,
                old_line: Some(old_ln),
                new_line: Some(new_ln),
                text: line,
            });
            old_ln += 1;
            new_ln += 1;
        }
    } else {
        for line in mid_old {
            ops.push(DiffOp {
                kind: OpKind::Delete,
                old_line: Some(old_ln),
                new_line: None,
                text: line,
            });
            old_ln += 1;
        }
        for line in mid_new {
            ops.push(DiffOp {
                kind: OpKind::Insert,
                old_line: None,
                new_line: Some(new_ln),
                text: line,
            });
            new_ln += 1;
        }
    }

    for line in &old[old.len() - suffix..] {
        ops.push(DiffOp {
            kind: OpKind::Context,
            old_line: Some(old_ln),
            new_line: Some(new_ln),
            text: line,
        });
        old_ln += 1;
        new_ln += 1;
    }

    ops
}

fn render_ops(ops: &[DiffOp<'_>], opts: &DiffOptions) -> DiffRender {
    let mut render = DiffRender::default();
    let hunks = build_hunks(ops, opts.context_lines);
    let num_width = number_width(
        ops.iter()
            .filter_map(|op| op.old_line.max(op.new_line))
            .max()
            .unwrap_or(1),
    );
    let show_hunk_headers = hunks.len() > 1
        || hunks
            .first()
            .is_some_and(|range| range.start > 0 || range.end < ops.len());
    for range in hunks {
        let slice = &ops[range];
        if show_hunk_headers {
            let header = format_hunk_header(slice);
            render.lines.extend(header_rows(&header, opts));
        }
        paint_ops(slice, num_width, opts, &mut render);
    }
    render
}

fn number_width(max_line: usize) -> usize {
    max_line.to_string().len().max(2)
}

/// Add every line of `ops` to `render`.
fn paint_ops(ops: &[DiffOp<'_>], num_width: usize, opts: &DiffOptions, render: &mut DiffRender) {
    // Gutter: "<old> <new> │ <sign> "
    let body_width = opts.width.saturating_sub(num_width * 2 + 6).max(16);
    for (op, emphs) in ops.iter().zip(compute_intraline_word_spans(ops)) {
        render.added += usize::from(op.kind == OpKind::Insert);
        render.removed += usize::from(op.kind == OpKind::Delete);
        render
            .lines
            .extend(format_diff_line(op, &emphs, num_width, body_width, opts));
    }
}

fn build_hunks(ops: &[DiffOp<'_>], context: usize) -> Vec<std::ops::Range<usize>> {
    let mut hunks: Vec<std::ops::Range<usize>> = Vec::new();
    for (idx, op) in ops.iter().enumerate() {
        if op.kind == OpKind::Context {
            continue;
        }
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(ops.len());
        if let Some(last) = hunks.last_mut()
            && start <= last.end
        {
            last.end = last.end.max(end);
            continue;
        }
        hunks.push(start..end);
    }
    if hunks.is_empty() && !ops.is_empty() {
        let end = ops.len().min(context.max(1) * 2);
        hunks.push(0..end);
    }
    hunks
}

fn format_hunk_header(slice: &[DiffOp<'_>]) -> String {
    let old_start = slice.iter().find_map(|o| o.old_line).unwrap_or(1);
    let old_count = slice.iter().filter(|o| o.old_line.is_some()).count();
    let new_start = slice.iter().find_map(|o| o.new_line).unwrap_or(1);
    let new_count = slice.iter().filter(|o| o.new_line.is_some()).count();
    format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@")
}

fn compute_intraline_word_spans(slice: &[DiffOp<'_>]) -> Vec<Vec<(usize, usize)>> {
    let lines: Vec<_> = slice
        .iter()
        .map(|op| {
            let sign = match op.kind {
                OpKind::Delete => '-',
                OpKind::Insert => '+',
                OpKind::Context => ' ',
            };
            (sign, shown(op.text))
        })
        .collect();
    changed_word_spans(&lines)
}

/// Token/word-level multi-span intraline change ranges for each diff line.
/// Pairs runs of `-` against runs of `+` using `imara-diff` over word tokens so
/// multiple modified identifiers or values on one line each get their own crisp
/// highlight span.
pub fn changed_word_spans<S: AsRef<str>>(lines: &[(char, S)]) -> Vec<Vec<(usize, usize)>> {
    let mut spans: Vec<Vec<(usize, usize)>> = vec![Vec::new(); lines.len()];
    let run = |from: usize, sign: char| {
        let same = lines[from..].iter().take_while(|line| line.0 == sign);
        from + same.count()
    };
    let mut at = 0;
    while at < lines.len() {
        let added = run(at, '-');
        if added == at {
            at += 1;
            continue;
        }
        let end = run(added, '+');
        for (old, new) in (at..added).zip(added..end) {
            if let Some((in_old, in_new)) =
                intraline_word_change_spans(lines[old].1.as_ref(), lines[new].1.as_ref())
            {
                spans[old] = in_old;
                spans[new] = in_new;
            }
        }
        at = end;
    }
    spans
}

/// Bounding changed byte range per line (compatibility wrapper over
/// [`changed_word_spans`]).
pub fn changed_spans<S: AsRef<str>>(lines: &[(char, S)]) -> Vec<Option<(usize, usize)>> {
    changed_word_spans(lines)
        .into_iter()
        .map(|multi| {
            let first = multi.first()?.0;
            let last = multi.last()?.1;
            (first < last).then_some((first, last))
        })
        .collect()
}

/// Split `s` into word/number/punctuation/whitespace tokens with byte spans.
/// Underscores separate identifier parts so `old_name` vs `new_name` highlights
/// only `old` / `new`.
fn tokenize_intraline(s: &str) -> Vec<(usize, usize, &str)> {
    let mut tokens = Vec::new();
    let mut chars = s.char_indices().peekable();
    while let Some(&(start, ch)) = chars.peek() {
        if ch.is_alphanumeric() {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next)) = chars.peek() {
                if next.is_alphanumeric() {
                    end = idx + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push((start, end, &s[start..end]));
        } else if ch.is_whitespace() {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next)) = chars.peek() {
                if next.is_whitespace() {
                    end = idx + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push((start, end, &s[start..end]));
        } else {
            let end = start + ch.len_utf8();
            chars.next();
            tokens.push((start, end, &s[start..end]));
        }
    }
    tokens
}

type ByteSpanPair = (Vec<(usize, usize)>, Vec<(usize, usize)>);

fn intraline_word_change_spans(a: &str, b: &str) -> Option<ByteSpanPair> {
    if a == b || a.is_empty() || b.is_empty() {
        return None;
    }
    let a_toks = tokenize_intraline(a);
    let b_toks = tokenize_intraline(b);

    let mut input: InternedInput<&str> = InternedInput::default();
    input.update_before(a_toks.iter().map(|t| t.2));
    input.update_after(b_toks.iter().map(|t| t.2));
    let diff = ImaraDiff::compute(Algorithm::Histogram, &input);

    let mut a_spans: Vec<(usize, usize)> = Vec::new();
    let mut b_spans: Vec<(usize, usize)> = Vec::new();
    let mut shared_solid = 0usize;
    let mut shared_nonws_tokens = 0usize;
    let a_solid: usize = a.chars().filter(|c| !c.is_whitespace()).count();
    let b_solid: usize = b.chars().filter(|c| !c.is_whitespace()).count();
    let a_nonws_tokens = a_toks
        .iter()
        .filter(|t| !t.2.chars().all(char::is_whitespace))
        .count();
    let b_nonws_tokens = b_toks
        .iter()
        .filter(|t| !t.2.chars().all(char::is_whitespace))
        .count();

    for (idx, &(start, end, text)) in a_toks.iter().enumerate() {
        if diff.is_removed(idx as u32) {
            push_coalesced(&mut a_spans, start, end);
        } else {
            let solid = text.chars().filter(|c| !c.is_whitespace()).count();
            shared_solid += solid;
            if solid > 0 {
                shared_nonws_tokens += 1;
            }
        }
    }
    for (idx, &(start, end, _)) in b_toks.iter().enumerate() {
        if diff.is_added(idx as u32) {
            push_coalesced(&mut b_spans, start, end);
        }
    }

    // Require strong structural similarity so rewritten lines stay clean while
    // genuine multi-token edits (like `let alpha = 10;` -> `let beta = 20;`)
    // still get crisp per-token highlights.
    let max_solid = a_solid.max(b_solid);
    let max_tokens = a_nonws_tokens.max(b_nonws_tokens);
    let similar_chars = shared_solid * 2 >= max_solid;
    let similar_structure = shared_nonws_tokens * 2 >= max_tokens && shared_solid * 3 >= max_solid;
    if shared_solid == 0 || (!similar_chars && !similar_structure) {
        return None;
    }
    if a_spans.is_empty() && b_spans.is_empty() {
        return None;
    }
    Some((a_spans, b_spans))
}

fn push_coalesced(spans: &mut Vec<(usize, usize)>, start: usize, end: usize) {
    if start >= end {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.1 == start
    {
        last.1 = end;
    } else {
        spans.push((start, end));
    }
}

/// One half of a side-by-side split diff row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitSide {
    pub kind: DiffLineKind,
    pub text: String,
    /// Multi-span intraline emphasis byte ranges (relative to `text`, sign included).
    pub emphasis: Vec<(usize, usize)>,
}

/// One row of a side-by-side split diff layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitDiffRow {
    pub hunk_header: Option<String>,
    pub left: Option<SplitSide>,
    pub right: Option<SplitSide>,
}

/// Pair unified inline [`DiffCardLine`]s into side-by-side split diff rows with
/// token-level multi-span intraline emphasis on both sides.
pub fn pair_diff_lines_for_split(lines: &[DiffCardLine]) -> Vec<SplitDiffRow> {
    let without_sign: Vec<(char, &str)> = lines
        .iter()
        .map(|line| match line.kind {
            DiffLineKind::Del => ('-', line.text.get(1..).unwrap_or("")),
            DiffLineKind::Add => ('+', line.text.get(1..).unwrap_or("")),
            _ => (' ', ""),
        })
        .collect();
    let all_emph: Vec<Vec<(usize, usize)>> = changed_word_spans(&without_sign)
        .into_iter()
        .map(|spans| spans.into_iter().map(|(s, e)| (s + 1, e + 1)).collect())
        .collect();

    let mut rows = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        match lines[i].kind {
            DiffLineKind::Hunk => {
                rows.push(SplitDiffRow {
                    hunk_header: Some(lines[i].text.clone()),
                    left: None,
                    right: None,
                });
                i += 1;
            }
            DiffLineKind::Context => {
                let side = SplitSide {
                    kind: DiffLineKind::Context,
                    text: lines[i].text.clone(),
                    emphasis: Vec::new(),
                };
                rows.push(SplitDiffRow {
                    hunk_header: None,
                    left: Some(side.clone()),
                    right: Some(side),
                });
                i += 1;
            }
            DiffLineKind::Del => {
                let del_start = i;
                while i < lines.len() && lines[i].kind == DiffLineKind::Del {
                    i += 1;
                }
                let add_start = i;
                while i < lines.len() && lines[i].kind == DiffLineKind::Add {
                    i += 1;
                }
                let dels = del_start..add_start;
                let adds = add_start..i;
                let count = dels.len().max(adds.len());
                for offset in 0..count {
                    let left = (offset < dels.len()).then(|| {
                        let idx = dels.start + offset;
                        SplitSide {
                            kind: DiffLineKind::Del,
                            text: lines[idx].text.clone(),
                            emphasis: all_emph[idx].clone(),
                        }
                    });
                    let right = (offset < adds.len()).then(|| {
                        let idx = adds.start + offset;
                        SplitSide {
                            kind: DiffLineKind::Add,
                            text: lines[idx].text.clone(),
                            emphasis: all_emph[idx].clone(),
                        }
                    });
                    rows.push(SplitDiffRow {
                        hunk_header: None,
                        left,
                        right,
                    });
                }
            }
            DiffLineKind::Add => {
                let right = SplitSide {
                    kind: DiffLineKind::Add,
                    text: lines[i].text.clone(),
                    emphasis: all_emph[i].clone(),
                };
                rows.push(SplitDiffRow {
                    hunk_header: None,
                    left: None,
                    right: Some(right),
                });
                i += 1;
            }
        }
    }
    rows
}

/// One line of the diff, wrapped to as many rows as it takes.
fn format_diff_line(
    op: &DiffOp<'_>,
    emphs: &[(usize, usize)],
    num_width: usize,
    body_width: usize,
    opts: &DiffOptions,
) -> Vec<String> {
    let number = |line: Option<usize>, first: bool| {
        let line = line.filter(|_| first).map(|n| n.to_string());
        format!("{:>num_width$}", line.unwrap_or_default())
    };
    let text = shown(op.text);
    let p = opts.theme.palette;
    wrap_ranges(&text, body_width)
        .into_iter()
        .enumerate()
        .map(|(row, range)| {
            let first = row == 0;
            let gutter = opts.theme.paint_fg(
                p.diff_gutter,
                &format!(
                    "{} {} │",
                    number(op.old_line, first),
                    number(op.new_line, first)
                ),
                opts.styled,
            );
            let row_emphs: Vec<(usize, usize)> = emphs
                .iter()
                .filter_map(|&(start, end)| {
                    let s = start.max(range.start);
                    let e = end.min(range.end);
                    (s < e).then(|| (s - range.start, e - range.start))
                })
                .collect();
            let body = &text[range];
            let (sign, tone) = match op.kind {
                OpKind::Context => {
                    return format!("{gutter}   {}", opts.theme.muted_styled(body, opts.styled));
                }
                OpKind::Insert => (
                    "+ ",
                    DiffTone {
                        fg: p.diff_add_fg,
                        bg: p.diff_add_bg,
                        emph_bg: p.diff_add_emph_bg,
                    },
                ),
                OpKind::Delete => (
                    "- ",
                    DiffTone {
                        fg: p.diff_del_fg,
                        bg: p.diff_del_bg,
                        emph_bg: p.diff_del_emph_bg,
                    },
                ),
            };
            let sign = if first { sign } else { "  " };
            format!(
                "{gutter} {}",
                paint_diff_body_multi(sign, body, &row_emphs, tone, opts)
            )
        })
        .collect()
}

/// `text` as it is shown: nothing hidden, tabs as four spaces, without the
/// `\r` of a line that ends in one.
fn shown(text: &str) -> String {
    reveal(text.strip_suffix('\r').unwrap_or(text)).replace('\t', "    ")
}

/// Cut `text` into rows of at most `width` cells, losing nothing.
fn wrap_ranges(text: &str, width: usize) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let (mut start, mut cells) = (0, 0);
    for (at, grapheme) in text.grapheme_indices(true) {
        let next = grapheme.width();
        if cells + next > width && at > start {
            rows.push(start..at);
            (start, cells) = (at, 0);
        }
        cells += next;
    }
    rows.push(start..text.len());
    rows
}

#[derive(Clone, Copy)]
struct DiffTone {
    fg: Color,
    bg: Color,
    emph_bg: Color,
}

fn paint_diff_body_multi(
    sign: &str,
    text: &str,
    emphs: &[(usize, usize)],
    tone: DiffTone,
    opts: &DiffOptions,
) -> String {
    if !opts.styled {
        return format!("{sign}{text}");
    }
    let fg_sgr = opts.theme.fg_code(tone.fg);
    let bg_sgr = opts.theme.bg_code(tone.bg);
    let emph_sgr = opts.theme.bg_code(tone.emph_bg);

    if emphs.is_empty() {
        return format!("\x1b[{fg_sgr};{bg_sgr}m{sign}{text}\x1b[0m");
    }

    let mut out = format!("\x1b[{fg_sgr};{bg_sgr}m{sign}");
    let mut cursor = 0usize;
    for &(start, end) in emphs {
        if start < cursor
            || start >= end
            || end > text.len()
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        if start > cursor {
            out.push_str(&text[cursor..start]);
        }
        out.push_str(&format!(
            "\x1b[1;{emph_sgr}m{}\x1b[22;{bg_sgr}m",
            &text[start..end]
        ));
        cursor = end;
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out.push_str("\x1b[0m");
    out
}

/// Split a file-mutating [`Action`] into reviewable [`DiffHunk`] items.
pub fn split_action_hunks(action: &Action) -> Vec<DiffHunk> {
    match action {
        Action::EditFile {
            old,
            new,
            replace_all,
            start_anchor,
            ..
        } => {
            if *replace_all == Some(true) {
                return single_edit_hunk(
                    old,
                    new,
                    anchor_line(start_anchor.as_deref()).unwrap_or(1),
                );
            }
            split_pair_hunks(old, new, anchor_line(start_anchor.as_deref()).unwrap_or(1))
        }
        Action::MultiEdit { edits, .. }
        | Action::ApplyPatch {
            edits: Some(edits), ..
        } => {
            let mut all = Vec::new();
            for edit in edits {
                let start = edit.line_range().map_or(1, |(s, _)| s);
                let old = edit.old.as_deref().unwrap_or("");
                let hunks = if edit.replace_all || edit.old.is_none() {
                    single_edit_hunk(old, &edit.new, start)
                } else {
                    split_pair_hunks(old, &edit.new, start)
                };
                // An edit with nothing to show, such as the removal of lines
                // given by number, could not be chosen: all of them go in or none.
                if hunks.is_empty() {
                    return Vec::new();
                }
                all.extend(hunks);
            }
            all
        }
        Action::ApplyPatch {
            patch: Some(patch), ..
        } => split_unified_patch_hunks(patch),
        _ => Vec::new(),
    }
}

/// Reconstruct a partial [`Action`] applying only the hunks whose slot in
/// `accepted` is `true`. Returns `None` when no hunks are accepted.
pub fn apply_accepted_hunks(action: &Action, accepted: &[bool]) -> Option<Action> {
    if !accepted.iter().any(|&ok| ok) {
        return None;
    }
    match action {
        Action::EditFile {
            path,
            old,
            new,
            replace_all,
            start_anchor,
            end_anchor,
        } => {
            if *replace_all == Some(true) {
                return accepted
                    .first()
                    .copied()
                    .unwrap_or(false)
                    .then(|| action.clone());
            }
            let start = anchor_line(start_anchor.as_deref()).unwrap_or(1);
            let partial_new = reconstruct_pair_with_hunks(old, new, start, accepted)?;
            Some(Action::EditFile {
                path: path.clone(),
                old: old.clone(),
                new: partial_new,
                replace_all: *replace_all,
                start_anchor: start_anchor.clone(),
                end_anchor: end_anchor.clone(),
            })
        }
        Action::MultiEdit { path, edits } => {
            let partial_edits = filter_file_edits_by_hunks(edits, accepted);
            (!partial_edits.is_empty()).then(|| Action::MultiEdit {
                path: path.clone(),
                edits: partial_edits,
            })
        }
        Action::ApplyPatch {
            path,
            edits: Some(edits),
            patch,
        } => {
            let partial_edits = filter_file_edits_by_hunks(edits, accepted);
            (!partial_edits.is_empty()).then(|| Action::ApplyPatch {
                path: path.clone(),
                edits: Some(partial_edits),
                patch: patch.clone(),
            })
        }
        Action::ApplyPatch {
            path,
            patch: Some(patch),
            edits: None,
        } => {
            let filtered = filter_unified_patch_hunks(patch, accepted)?;
            Some(Action::ApplyPatch {
                path: path.clone(),
                patch: Some(filtered),
                edits: None,
            })
        }
        _ => None,
    }
}

fn anchor_line(anchor: Option<&str>) -> Option<usize> {
    let raw = anchor?;
    let digits: String = raw.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<usize>().ok().filter(|&n| n > 0)
}

fn split_pair_hunks(old: &str, new: &str, start_line: usize) -> Vec<DiffHunk> {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = compute_ops(&old_lines, &new_lines, start_line.max(1));
    let ranges = build_hunks(&ops, 3);
    ranges
        .into_iter()
        .map(|range| ops_to_hunk(&ops[range]))
        .collect()
}

fn single_edit_hunk(old: &str, new: &str, start_line: usize) -> Vec<DiffHunk> {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = compute_ops(&old_lines, &new_lines, start_line.max(1));
    if ops.is_empty() {
        return Vec::new();
    }
    vec![ops_to_hunk(&ops)]
}

fn ops_to_hunk(slice: &[DiffOp<'_>]) -> DiffHunk {
    let old_start = slice.iter().find_map(|o| o.old_line).unwrap_or(1);
    let new_start = slice.iter().find_map(|o| o.new_line).unwrap_or(1);
    let lines = slice
        .iter()
        .map(|op| match op.kind {
            OpKind::Context => format!(" {}", op.text),
            OpKind::Delete => format!("-{}", op.text),
            OpKind::Insert => format!("+{}", op.text),
        })
        .collect();
    DiffHunk {
        header: format_hunk_header(slice),
        old_start,
        new_start,
        lines,
        accepted: true,
    }
}

fn reconstruct_pair_with_hunks(
    old: &str,
    new: &str,
    start_line: usize,
    accepted: &[bool],
) -> Option<String> {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = compute_ops(&old_lines, &new_lines, start_line.max(1));
    let ranges = build_hunks(&ops, 3);
    if ranges.is_empty() {
        return None;
    }
    let mut out: Vec<&str> = Vec::new();
    let mut hunk_idx = 0usize;
    for (op_idx, op) in ops.iter().enumerate() {
        while hunk_idx < ranges.len() && op_idx >= ranges[hunk_idx].end {
            hunk_idx += 1;
        }
        let in_accepted_hunk = hunk_idx < ranges.len()
            && ranges[hunk_idx].contains(&op_idx)
            && accepted.get(hunk_idx).copied().unwrap_or(false);
        if in_accepted_hunk {
            if op.kind != OpKind::Delete {
                out.push(op.text);
            }
        } else if op.kind != OpKind::Insert {
            out.push(op.text);
        }
    }
    let result = out.join("\n");
    (result != old).then_some(result)
}

fn filter_file_edits_by_hunks(edits: &[FileEdit], accepted: &[bool]) -> Vec<FileEdit> {
    let mut offset = 0usize;
    let mut kept = Vec::new();
    for edit in edits {
        let start = edit.line_range().map_or(1, |(s, _)| s);
        let old = edit.old.as_deref().unwrap_or("");
        if edit.replace_all || edit.old.is_none() {
            let count = usize::from(
                !compute_ops(&split_lines(old), &split_lines(&edit.new), start).is_empty(),
            );
            if count > 0 && accepted.get(offset).copied().unwrap_or(false) {
                kept.push(edit.clone());
            }
            offset += count;
            continue;
        }
        let hunks = split_pair_hunks(old, &edit.new, start);
        let count = hunks.len();
        let slice = if offset < accepted.len() {
            &accepted[offset..(offset + count).min(accepted.len())]
        } else {
            &[]
        };
        if let Some(partial_new) = reconstruct_pair_with_hunks(old, &edit.new, start, slice) {
            let mut updated = edit.clone();
            updated.new = partial_new;
            kept.push(updated);
        }
        offset += count;
    }
    kept
}

fn split_unified_patch_hunks(patch: &str) -> Vec<DiffHunk> {
    let mut hunks = Vec::new();
    let mut current: Option<DiffHunk> = None;
    for line in patch.lines() {
        if line.starts_with("@@") {
            if let Some(done) = current.take() {
                hunks.push(done);
            }
            let (old_start, new_start) = parse_hunk_header(line).unwrap_or((1, 1));
            current = Some(DiffHunk {
                header: line.to_owned(),
                old_start,
                new_start,
                lines: Vec::new(),
                accepted: true,
            });
        } else if let Some(hunk) = &mut current {
            hunk.lines.push(line.to_owned());
        }
    }
    if let Some(done) = current {
        hunks.push(done);
    }
    hunks
}

fn filter_unified_patch_hunks(patch: &str, accepted: &[bool]) -> Option<String> {
    let mut preamble = Vec::new();
    let mut hunks: Vec<Vec<&str>> = Vec::new();
    let mut in_hunk = false;
    for line in patch.lines() {
        if line.starts_with("@@") {
            in_hunk = true;
            hunks.push(vec![line]);
        } else if !in_hunk {
            preamble.push(line);
        } else if let Some(cur) = hunks.last_mut() {
            cur.push(line);
        }
    }
    let mut kept_lines: Vec<&str> = preamble;
    let mut kept_any = false;
    for (idx, hunk_lines) in hunks.into_iter().enumerate() {
        if accepted.get(idx).copied().unwrap_or(false) {
            kept_any = true;
            kept_lines.extend(hunk_lines);
        }
    }
    if !kept_any {
        return None;
    }
    let mut out = kept_lines.join("\n");
    if patch.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ui::ansi::Sgr;

    #[test]
    fn renders_unified_diff_with_line_numbers_hunk_windowing_and_intraline_emphasis() {
        let old = "fn main() {\n    let count = 1;\n    println!(\"a\");\n    println!(\"b\");\n    println!(\"c\");\n    println!(\"d\");\n    println!(\"e\");\n    println!(\"f\");\n    println!(\"g\");\n    let end = false;\n}\n";
        let new = "fn main() {\n    let count = 2;\n    println!(\"a\");\n    println!(\"b\");\n    println!(\"c\");\n    println!(\"d\");\n    println!(\"e\");\n    println!(\"f\");\n    println!(\"g\");\n    let end = true;\n}\n";
        let theme = Theme::dark_truecolor();
        let opts = DiffOptions {
            context_lines: 1,
            width: 80,
            theme,
            styled: true,
            hyperlinks: false,
        };
        let rendered = render_pair(old, new, 1, &opts);
        assert_eq!(rendered.added, 2);
        assert_eq!(rendered.removed, 2);
        let joined = rendered.lines.join("\n");
        let plain = console::strip_ansi_codes(&joined);
        // Two hunks separated by unchanged middle lines.
        assert_eq!(plain.matches("@@ ").count(), 2, "{plain}");
        assert!(plain.contains("2    │ -     let count = 1;"), "{plain}");
        assert!(plain.contains("   2 │ +     let count = 2;"), "{plain}");
        // Intraline emphasis background code appears on the changed digit.
        assert!(
            joined.contains(&theme.bg_code(theme.palette.diff_add_emph_bg)),
            "expected intraline add emphasis: {joined:?}"
        );
        assert!(
            joined.contains(&theme.bg_code(theme.palette.diff_del_emph_bg)),
            "expected intraline del emphasis: {joined:?}"
        );
        for line in &rendered.lines {
            assert!(
                Sgr::of(line).is_plain(),
                "unclosed SGR on diff line: {line:?}"
            );
        }
    }

    #[test]
    fn changed_spans_pair_lines_in_order_and_skip_rewritten_ones() {
        let lines = [
            ('-', "fn get(age: u32) -> Option<u32> {"),
            ('-', "    (!old(age)).then(|| age)"),
            ('+', "fn get(age: u32) -> Result<u32> {"),
            ('+', "    if old(age) {"),
            ('+', "    Ok(age)"),
            (' ', "}"),
        ];
        let spans = changed_spans(&lines);
        let changed = |at: usize| spans[at].map(|(from, to)| &lines[at].1[from..to]);
        assert_eq!(changed(0), Some("Option"));
        assert_eq!(changed(2), Some("Result"));
        assert!([1, 3, 4, 5].iter().all(|&at| spans[at].is_none()));
    }

    #[test]
    fn sanitizes_hostile_escapes_in_diff_content() {
        let opts = DiffOptions::with_theme(80, Theme::dark_256(), false);
        let rendered = render_pair("old \x1b[31mred\x1b[0m", "new \x1b]0;evil\x07ok", 10, &opts);
        let joined = rendered.lines.join("\n");
        assert!(!joined.contains('\x1b'), "{joined:?}");
        assert!(!joined.contains('\x07'), "{joined:?}");
        assert!(joined.contains("10    │ - old ␛[31mred␛[0m"), "{joined}");
        assert!(joined.contains("   10 │ + new ␛]0;evil␇ok"), "{joined}");
    }

    #[test]
    fn a_patch_shows_every_line_including_ones_that_look_like_headers() {
        let patch = "--- a/q.sql\n+++ b/q.sql\n@@ -10,4 +10,3 @@\n keep\n--- DROP TABLE a;\n-- plain\n+++ counter;\n\n\\ No newline at end of file\n";
        let opts = DiffOptions::with_theme(80, Theme::light_truecolor(), true);
        let rendered = render_unified_patch(patch, &opts);
        assert_eq!((rendered.added, rendered.removed), (1, 2));
        assert_eq!(rendered.lines.len(), patch.lines().count());
        let plain = console::strip_ansi_codes(&rendered.lines.join("\n")).into_owned();
        assert!(plain.contains("11    │ - -- DROP TABLE a;"), "{plain}");
        assert!(plain.contains("12    │ - - plain"), "{plain}");
        assert!(plain.contains("   11 │ + ++ counter;"), "{plain}");
        assert!(plain.contains("+++ b/q.sql"), "{plain}");
    }

    #[test]
    fn a_new_file_is_shown_to_its_last_line() {
        let big = (1..=500)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let opts = DiffOptions::with_theme(80, Theme::dark_256(), false);
        let preview = render_write_preview(&big, &opts);
        assert_eq!((preview.added, preview.lines.len()), (500, 500));
        assert!(preview.lines[499].ends_with("+ line 500"));
    }

    #[test]
    fn every_edit_is_shown_with_what_it_replaces() {
        let edit = |old: Option<&str>, new: &str| FileEdit {
            start_line: None,
            end_line: None,
            start_anchor: None,
            end_anchor: None,
            old: old.map(str::to_owned),
            new: new.to_owned(),
            replace_all: false,
        };
        let mut edits: Vec<FileEdit> = (1..=30)
            .map(|n| edit(Some(&format!("old {n}\nsame")), &format!("new {n}\nsame")))
            .collect();
        edits[1].replace_all = true;
        edits.push(FileEdit {
            start_line: Some(40),
            end_line: Some(90),
            ..edit(None, "gone")
        });
        let action = Action::MultiEdit {
            path: "a.rs".into(),
            edits,
        };
        let opts = DiffOptions::with_theme(80, Theme::dark_256(), false);
        let text = render_action(&action, &opts).unwrap().lines.join("\n");
        for n in 1..=30 {
            assert!(text.contains(&format!("+ new {n}\n")), "edit {n}: {text}");
        }
        assert!(text.contains("edit 2/31 · every match"), "{text}");
        assert!(text.contains("edit 31/31 · replaces lines 40–90"), "{text}");
    }

    #[test]
    fn render_action_supports_all_file_mutation_variants() {
        let opts = DiffOptions::with_theme(80, Theme::dark_256(), false);
        let edit = Action::EditFile {
            path: "src/a.rs".into(),
            old: "let a = 1;".into(),
            new: "let a = 2;".into(),
            replace_all: None,
            start_anchor: Some("42:a1f3".into()),
            end_anchor: None,
        };
        let rendered = render_action(&edit, &opts).expect("edit diff");
        assert_eq!((rendered.added, rendered.removed), (1, 1));
        assert!(rendered.lines[0].contains("42"), "{:?}", rendered.lines);

        let write = Action::WriteFile {
            path: "new.txt".into(),
            content: "hello\nworld".into(),
        };
        let rendered = render_action(&write, &opts).expect("write diff");
        assert_eq!((rendered.added, rendered.removed), (2, 0));

        let shell = Action::Shell {
            command: "echo hi".into(),
            timeout_secs: None,
        };
        assert!(render_action(&shell, &opts).is_none());
    }

    #[test]
    fn intraline_highlights_align_after_tab_expansion_and_clip_without_bleeding_into_ellipsis() {
        let theme = Theme::dark_truecolor();
        let opts = DiffOptions::with_theme(80, theme, true);
        let rendered = render_pair(
            "\t\tlet value = old_name;",
            "\t\tlet value = new_name;",
            1,
            &opts,
        );
        let del_emph = format!("\x1b[1;{}m", theme.bg_code(theme.palette.diff_del_emph_bg));
        let add_emph = format!("\x1b[1;{}m", theme.bg_code(theme.palette.diff_add_emph_bg));
        assert!(
            rendered.lines[0].contains(&format!("{del_emph}old\x1b[22;")),
            "tab-expanded delete highlight misaligned: {:?}",
            rendered.lines[0]
        );
        assert!(
            rendered.lines[1].contains(&format!("{add_emph}new\x1b[22;")),
            "tab-expanded insert highlight misaligned: {:?}",
            rendered.lines[1]
        );

        // A line that does not fit wraps, with nothing lost.
        let narrow = DiffOptions::with_theme(28, theme, true);
        let old = "prefix_alpha_beta_gamma_delta";
        let wrapped = render_pair(old, "prefix_OMEGA_SIGMA_THETA_ZETA", 1, &narrow);
        assert!(wrapped.lines.len() > 2, "{:?}", wrapped.lines);
        let mut removed = String::new();
        for line in &wrapped.lines {
            assert!(Sgr::of(line).is_plain(), "unclosed SGR: {line:?}");
            let plain = console::strip_ansi_codes(line).into_owned();
            assert!(plain.width() <= 28, "{plain:?}");
            let body = plain.split_once("│ ").unwrap().1;
            if body.starts_with("- ") || (body.starts_with("  ") && !removed.is_empty()) {
                removed.push_str(&body[2..]);
            }
            if body.starts_with("+ ") {
                break;
            }
        }
        assert_eq!(removed, old);
    }

    #[test]
    fn split_and_apply_hunks_supports_partial_edit_file_and_patch() {
        let old = (1..=15)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = old
            .replace("line 2", "LINE 2")
            .replace("line 14", "LINE 14");
        let action = Action::EditFile {
            path: "src/lib.rs".into(),
            old: old.clone(),
            new: new.clone(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        };
        let hunks = split_action_hunks(&action);
        assert_eq!(hunks.len(), 2, "{hunks:?}");

        let first_only = apply_accepted_hunks(&action, &[true, false]).expect("partial edit");
        if let Action::EditFile { new: partial, .. } = first_only {
            assert!(partial.contains("LINE 2"));
            assert!(partial.contains("line 14"));
            assert!(!partial.contains("LINE 14"));
        } else {
            panic!("expected EditFile");
        }
        assert!(apply_accepted_hunks(&action, &[false, false]).is_none());

        let patch = Action::ApplyPatch {
            path: "src/lib.rs".into(),
            patch: Some(
                "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n-a\n+A\n@@ -10,2 +10,2 @@\n-b\n+B\n"
                    .into(),
            ),
            edits: None,
        };
        let patch_hunks = split_action_hunks(&patch);
        assert_eq!(patch_hunks.len(), 2);
        let kept_second = apply_accepted_hunks(&patch, &[false, true]).unwrap();
        if let Action::ApplyPatch { patch: Some(p), .. } = kept_second {
            assert!(!p.contains("-a\n+A"));
            assert!(p.contains("-b\n+B"));
        } else {
            panic!("expected ApplyPatch");
        }
    }

    #[test]
    fn multi_edit_partial_hunks_handle_short_accepted_slices_and_wrap_long_headers() {
        let edit1 = FileEdit {
            start_line: Some(1),
            end_line: Some(2),
            start_anchor: None,
            end_anchor: None,
            old: Some("a1\na2".into()),
            new: "A1\na2".into(),
            replace_all: false,
        };
        let mut lines_b: Vec<String> = (1..=15).map(|i| format!("b{i}")).collect();
        let old_b = lines_b.join("\n");
        lines_b[1] = "B2".into();
        lines_b[13] = "B14".into();
        let edit2 = FileEdit {
            start_line: Some(1),
            end_line: Some(15),
            start_anchor: None,
            end_anchor: None,
            old: Some(old_b),
            new: lines_b.join("\n"),
            replace_all: false,
        };
        let multi = Action::MultiEdit {
            path: "src/lib.rs".into(),
            edits: vec![edit1, edit2],
        };
        assert_eq!(split_action_hunks(&multi).len(), 3);
        let partial = apply_accepted_hunks(&multi, &[true, true]).expect("partial MultiEdit");
        if let Action::MultiEdit { edits, .. } = partial {
            assert_eq!(edits.len(), 2);
            assert!(edits[1].new.contains("B2"));
            assert!(!edits[1].new.contains("B14"));
        } else {
            panic!("expected MultiEdit");
        }

        let opts = DiffOptions::with_theme(28, Theme::dark_truecolor(), true).with_hyperlinks(true);
        let patch = "--- a/very/long/nested/directory/module.rs\n+++ b/very/long/nested/directory/module.rs\n@@ -1,1 +1,1 @@\n-x\n+y\n";
        let rendered = render_unified_patch(patch, &opts);
        assert!(rendered.lines.len() >= 6, "{:?}", rendered.lines);
        for line in &rendered.lines {
            assert!(Sgr::of(line).is_plain(), "unclosed SGR/OSC8: {line:?}");
            let plain = console::strip_ansi_codes(line);
            assert!(plain.width() <= 28, "overflowed 28 cols: {plain:?}");
        }
    }

    #[test]
    fn imara_diff_handles_large_files_and_multi_span_word_highlights_and_split_rows() {
        // 1,200 x 1,200 lines exceeds old 250k-cell LCS DP limit (1.44M cells) cleanly!
        let old_big: String = (0..1200)
            .map(|i| format!("let line_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let new_big = old_big.replace("let line_600 = 600;", "let line_600 = 999;");
        assert_eq!(diff_counts(&old_big, &new_big), (1, 1));

        // Multiple changed words on one line produce separate intraline spans.
        let lines = [
            ('-', "let alpha = compute(old_val, 10);"),
            ('+', "let beta = compute(new_val, 20);"),
        ];
        let multi = changed_word_spans(&lines);
        assert!(multi[0].len() >= 3, "expected 3+ spans, got {:?}", multi[0]);
        let del_pieces: Vec<&str> = multi[0].iter().map(|&(s, e)| &lines[0].1[s..e]).collect();
        assert_eq!(del_pieces, vec!["alpha", "old", "10"]);
        let add_pieces: Vec<&str> = multi[1].iter().map(|&(s, e)| &lines[1].1[s..e]).collect();
        assert_eq!(add_pieces, vec!["beta", "new", "20"]);

        // Side-by-side split pairing matches deletions alongside insertions.
        let card_lines = vec![
            DiffCardLine {
                kind: DiffLineKind::Hunk,
                text: "@@ -1,2 +1,2 @@".into(),
            },
            DiffCardLine {
                kind: DiffLineKind::Del,
                text: "-let alpha = 10;".into(),
            },
            DiffCardLine {
                kind: DiffLineKind::Add,
                text: "+let beta = 20;".into(),
            },
        ];
        let split = pair_diff_lines_for_split(&card_lines);
        assert_eq!(split.len(), 2);
        assert!(split[0].hunk_header.is_some());
        assert!(split[1].left.is_some() && split[1].right.is_some());
        assert!(!split[1].left.as_ref().unwrap().emphasis.is_empty());
        assert!(!split[1].right.as_ref().unwrap().emphasis.is_empty());
    }
}
