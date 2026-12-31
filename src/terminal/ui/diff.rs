//! Colored unified diff renderer with line numbers, hunk context windowing,
//! and intraline change emphasis, for the change a person is asked to approve.
//!
//! What is approved is what runs, so every changed line is shown whole: long
//! ones wrap, nothing is cut off, and characters a terminal would act on or
//! hide are spelled out ([`super::reveal`]). Every function degrades cleanly to
//! plain text when `styled == false` or `NO_COLOR` is active.

use super::{
    ansi, reveal,
    theme::{Color, Theme},
};
use builder_tools::{Action, FileEdit};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Bound the dynamic-programming LCS table so huge files never blow memory.
const MAX_LCS_CELLS: usize = 250_000;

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

/// Compute line-level diff operations using common prefix/suffix trimming plus
/// bounded LCS dynamic programming.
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

    if mid_old.len().saturating_mul(mid_new.len()) <= MAX_LCS_CELLS
        && !mid_old.is_empty()
        && !mid_new.is_empty()
    {
        lcs_diff(mid_old, mid_new, &mut old_ln, &mut new_ln, &mut ops);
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

fn lcs_diff<'a>(
    a: &[&'a str],
    b: &[&'a str],
    old_ln: &mut usize,
    new_ln: &mut usize,
    out: &mut Vec<DiffOp<'a>>,
) {
    let n = a.len();
    let m = b.len();
    let stride = m + 1;
    let mut dp = vec![0u32; (n + 1) * stride];

    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * stride + j] = if a[i] == b[j] {
                dp[(i + 1) * stride + (j + 1)] + 1
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
            };
        }
    }

    let mut i = 0;
    let mut j = 0;
    while i < n && j < m {
        if a[i] == b[j] {
            out.push(DiffOp {
                kind: OpKind::Context,
                old_line: Some(*old_ln),
                new_line: Some(*new_ln),
                text: a[i],
            });
            *old_ln += 1;
            *new_ln += 1;
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
            out.push(DiffOp {
                kind: OpKind::Delete,
                old_line: Some(*old_ln),
                new_line: None,
                text: a[i],
            });
            *old_ln += 1;
            i += 1;
        } else {
            out.push(DiffOp {
                kind: OpKind::Insert,
                old_line: None,
                new_line: Some(*new_ln),
                text: b[j],
            });
            *new_ln += 1;
            j += 1;
        }
    }
    while i < n {
        out.push(DiffOp {
            kind: OpKind::Delete,
            old_line: Some(*old_ln),
            new_line: None,
            text: a[i],
        });
        *old_ln += 1;
        i += 1;
    }
    while j < m {
        out.push(DiffOp {
            kind: OpKind::Insert,
            old_line: None,
            new_line: Some(*new_ln),
            text: b[j],
        });
        *new_ln += 1;
        j += 1;
    }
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
    for (op, emph) in ops.iter().zip(compute_intraline_spans(ops)) {
        render.added += usize::from(op.kind == OpKind::Insert);
        render.removed += usize::from(op.kind == OpKind::Delete);
        render
            .lines
            .extend(format_diff_line(op, emph, num_width, body_width, opts));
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

fn compute_intraline_spans(slice: &[DiffOp<'_>]) -> Vec<Option<(usize, usize)>> {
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
    changed_spans(&lines)
}

/// The bytes of each line that changed. The lines of a run of `-` are compared
/// with those of the run of `+` after it, the first with the first; lines with
/// little in common are left alone, since all of them changed.
pub fn changed_spans<S: AsRef<str>>(lines: &[(char, S)]) -> Vec<Option<(usize, usize)>> {
    let mut spans = vec![None; lines.len()];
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
            let bounds = intraline_change_bounds(lines[old].1.as_ref(), lines[new].1.as_ref());
            if let Some((in_old, in_new)) = bounds {
                spans[old] = Some(in_old);
                spans[new] = Some(in_new);
            }
        }
        at = end;
    }
    spans
}

fn intraline_change_bounds(a: &str, b: &str) -> Option<((usize, usize), (usize, usize))> {
    if a == b || a.is_empty() || b.is_empty() {
        return None;
    }
    let a_chars: Vec<(usize, char)> = a.char_indices().collect();
    let b_chars: Vec<(usize, char)> = b.char_indices().collect();

    let mut prefix = 0usize;
    while prefix < a_chars.len() && prefix < b_chars.len() && a_chars[prefix].1 == b_chars[prefix].1
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix + prefix < a_chars.len()
        && suffix + prefix < b_chars.len()
        && a_chars[a_chars.len() - 1 - suffix].1 == b_chars[b_chars.len() - 1 - suffix].1
    {
        suffix += 1;
    }

    // At least half of the shorter line is in both.
    let solid = |chars: &[(usize, char)]| chars.iter().filter(|c| !c.1.is_whitespace()).count();
    let shared = solid(&a_chars[..prefix]) + solid(&a_chars[a_chars.len() - suffix..]);
    if shared * 2 < solid(&a_chars).min(solid(&b_chars)) || shared == 0 {
        return None;
    }

    let a_start = a_chars.get(prefix).map_or(a.len(), |(idx, _)| *idx);
    let a_end = if suffix == 0 {
        a.len()
    } else {
        a_chars[a_chars.len() - suffix].0
    };
    let b_start = b_chars.get(prefix).map_or(b.len(), |(idx, _)| *idx);
    let b_end = if suffix == 0 {
        b.len()
    } else {
        b_chars[b_chars.len() - suffix].0
    };

    Some(((a_start, a_end), (b_start, b_end)))
}

/// One line of the diff, wrapped to as many rows as it takes.
fn format_diff_line(
    op: &DiffOp<'_>,
    emph: Option<(usize, usize)>,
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
            let emph = emph.and_then(|(start, end)| {
                let (start, end) = (start.max(range.start), end.min(range.end));
                (start < end).then(|| (start - range.start, end - range.start))
            });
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
            format!("{gutter} {}", paint_diff_body(sign, body, emph, tone, opts))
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

fn paint_diff_body(
    sign: &str,
    text: &str,
    emph: Option<(usize, usize)>,
    tone: DiffTone,
    opts: &DiffOptions,
) -> String {
    if !opts.styled {
        return format!("{sign}{text}");
    }
    let fg_sgr = opts.theme.fg_code(tone.fg);
    let bg_sgr = opts.theme.bg_code(tone.bg);
    let emph_sgr = opts.theme.bg_code(tone.emph_bg);

    if let Some((start, end)) = emph
        && start < end
        && end <= text.len()
        && text.is_char_boundary(start)
        && text.is_char_boundary(end)
    {
        let before = &text[..start];
        let mid = &text[start..end];
        let after = &text[end..];
        return format!(
            "\x1b[{fg_sgr};{bg_sgr}m{sign}{before}\x1b[1;{emph_sgr}m{mid}\x1b[22;{bg_sgr}m{after}\x1b[0m"
        );
    }
    format!("\x1b[{fg_sgr};{bg_sgr}m{sign}{text}\x1b[0m")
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
}
