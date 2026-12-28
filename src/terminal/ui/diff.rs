//! Colored unified diff renderer with line numbers, hunk context windowing,
//! and intraline change emphasis for file-mutation previews and completed rows.
//!
//! All untrusted text is sanitized through [`super::safe`] before styling
//! escapes are added, and every function degrades cleanly to plain text when
//! `styled == false` or `NO_COLOR` is active.

use super::{
    safe,
    theme::{self, Color, Theme},
};
use builder_tools::Action;
use unicode_width::UnicodeWidthStr;

/// Bound the dynamic-programming LCS table so huge files never blow memory.
const MAX_LCS_CELLS: usize = 250_000;

/// Options controlling how a diff is windowed, clipped, and painted.
#[derive(Clone, Copy, Debug)]
pub struct DiffOptions {
    pub context_lines: usize,
    pub max_lines: usize,
    pub width: usize,
    pub theme: Theme,
    pub styled: bool,
}

impl DiffOptions {
    pub fn for_terminal(width: usize) -> Self {
        Self {
            context_lines: 3,
            max_lines: 40,
            width: width.max(24),
            theme: theme::current(),
            styled: console::colors_enabled(),
        }
    }

    pub fn with_theme(width: usize, active_theme: Theme, styled: bool) -> Self {
        Self {
            context_lines: 3,
            max_lines: 40,
            width: width.max(24),
            theme: active_theme,
            styled,
        }
    }
}

/// Rendered diff preview along with its `+N / -M` line delta counts.
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// Render an already-formatted unified diff patch (e.g. `apply_patch.patch`).
pub fn render_unified_patch(patch: &str, opts: &DiffOptions) -> DiffRender {
    let mut ops: Vec<DiffOp<'_>> = Vec::new();
    let mut old_ln = 1usize;
    let mut new_ln = 1usize;
    let mut saw_hunk = false;

    for raw in patch.lines() {
        if raw.starts_with("--- ") || raw.starts_with("+++ ") || raw.starts_with("diff ") {
            continue;
        }
        if let Some((o, n)) = parse_hunk_header(raw) {
            old_ln = o;
            new_ln = n;
            saw_hunk = true;
            continue;
        }
        if let Some(rest) = raw.strip_prefix('+') {
            ops.push(DiffOp {
                kind: OpKind::Insert,
                old_line: None,
                new_line: Some(new_ln),
                text: rest,
            });
            new_ln += 1;
        } else if let Some(rest) = raw.strip_prefix('-') {
            ops.push(DiffOp {
                kind: OpKind::Delete,
                old_line: Some(old_ln),
                new_line: None,
                text: rest,
            });
            old_ln += 1;
        } else if let Some(rest) = raw.strip_prefix(' ') {
            ops.push(DiffOp {
                kind: OpKind::Context,
                old_line: Some(old_ln),
                new_line: Some(new_ln),
                text: rest,
            });
            old_ln += 1;
            new_ln += 1;
        } else if !saw_hunk && !raw.is_empty() {
            ops.push(DiffOp {
                kind: OpKind::Context,
                old_line: Some(old_ln),
                new_line: Some(new_ln),
                text: raw,
            });
            old_ln += 1;
            new_ln += 1;
        }
    }

    render_ops(&ops, opts)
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
            start_anchor,
            ..
        } => {
            let start = start_anchor
                .as_deref()
                .and_then(parse_anchor_line)
                .unwrap_or(1);
            Some(render_pair(old, new, start, opts))
        }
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

fn render_file_edits(edits: &[builder_tools::FileEdit], opts: &DiffOptions) -> DiffRender {
    let mut total_added = 0usize;
    let mut total_removed = 0usize;
    let mut lines = Vec::new();
    let multi = edits.len() > 1;
    let mut remaining_budget = opts.max_lines;

    for (idx, edit) in edits.iter().enumerate() {
        let start = edit
            .line_range()
            .map(|(s, _)| s)
            .or_else(|| edit.start_anchor.as_deref().and_then(parse_anchor_line))
            .unwrap_or(1);
        let old = edit.old.as_deref().unwrap_or("");
        let sub_opts = DiffOptions {
            max_lines: remaining_budget.max(4),
            ..*opts
        };
        let rendered = render_pair(old, &edit.new, start, &sub_opts);
        total_added += rendered.added;
        total_removed += rendered.removed;

        if remaining_budget == 0 {
            continue;
        }
        if multi {
            let header = format!("── edit {}/{} ──", idx + 1, edits.len());
            lines.push(
                opts.theme
                    .paint_fg(opts.theme.palette.diff_hunk, &header, opts.styled),
            );
            remaining_budget = remaining_budget.saturating_sub(1);
        }
        let take = rendered.lines.len().min(remaining_budget);
        lines.extend(rendered.lines.into_iter().take(take));
        remaining_budget = remaining_budget.saturating_sub(take);
    }

    DiffRender {
        added: total_added,
        removed: total_removed,
        lines,
    }
}

fn parse_anchor_line(anchor: &str) -> Option<usize> {
    anchor.split(':').next()?.trim().parse::<usize>().ok()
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
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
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
    let added = ops.iter().filter(|op| op.kind == OpKind::Insert).count();
    let removed = ops.iter().filter(|op| op.kind == OpKind::Delete).count();

    if ops.is_empty() {
        return DiffRender {
            added: 0,
            removed: 0,
            lines: Vec::new(),
        };
    }

    let hunks = build_hunks(ops, opts.context_lines);
    let max_ln = ops
        .iter()
        .filter_map(|op| op.old_line.max(op.new_line))
        .max()
        .unwrap_or(1);
    let num_width = max_ln.to_string().len().max(2);
    // Gutter: "<old> <new> │ <sign> "
    let gutter_cells = num_width * 2 + 6;
    let body_width = opts.width.saturating_sub(gutter_cells).max(16);

    let show_hunk_headers = hunks.len() > 1
        || hunks
            .first()
            .is_some_and(|range| range.start > 0 || range.end < ops.len());

    let mut rendered = Vec::new();
    let mut total_emittable = 0usize;

    for range in &hunks {
        let slice = &ops[range.clone()];
        let intraline = compute_intraline_spans(slice);

        if show_hunk_headers {
            total_emittable += 1;
            if rendered.len() < opts.max_lines {
                let header = format_hunk_header(slice);
                rendered.push(opts.theme.paint_fg(
                    opts.theme.palette.diff_hunk,
                    &header,
                    opts.styled,
                ));
            }
        }

        for (idx, op) in slice.iter().enumerate() {
            total_emittable += 1;
            if rendered.len() >= opts.max_lines {
                continue;
            }
            let emph = intraline.get(idx).copied().flatten();
            rendered.push(format_diff_line(op, emph, num_width, body_width, opts));
        }
    }

    if total_emittable > opts.max_lines {
        let omitted = total_emittable - opts.max_lines;
        rendered.push(opts.theme.muted_styled(
            &format!(
                "… +{omitted} more line{}",
                if omitted == 1 { "" } else { "s" }
            ),
            opts.styled,
        ));
    }

    DiffRender {
        added,
        removed,
        lines: rendered,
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

/// For paired consecutive delete/insert runs of equal length, compute the byte
/// range `(start, end)` of the changed interior on each line for intraline
/// highlight emphasis.
fn compute_intraline_spans(slice: &[DiffOp<'_>]) -> Vec<Option<(usize, usize)>> {
    let mut spans = vec![None; slice.len()];
    let mut i = 0;
    while i < slice.len() {
        if slice[i].kind != OpKind::Delete {
            i += 1;
            continue;
        }
        let del_start = i;
        while i < slice.len() && slice[i].kind == OpKind::Delete {
            i += 1;
        }
        let del_end = i;
        let ins_start = i;
        while i < slice.len() && slice[i].kind == OpKind::Insert {
            i += 1;
        }
        let ins_end = i;

        let count = del_end - del_start;
        if count == ins_end - ins_start && count <= 8 {
            for k in 0..count {
                let a = sanitize_diff_line(slice[del_start + k].text);
                let b = sanitize_diff_line(slice[ins_start + k].text);
                if let Some((sa, sb)) = intraline_change_bounds(&a, &b) {
                    spans[del_start + k] = Some(sa);
                    spans[ins_start + k] = Some(sb);
                }
            }
        }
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

    // Only emphasize when there is meaningful shared context on the line.
    if prefix == 0 && suffix == 0 {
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

fn format_diff_line(
    op: &DiffOp<'_>,
    emph: Option<(usize, usize)>,
    num_width: usize,
    body_width: usize,
    opts: &DiffOptions,
) -> String {
    let old_num = op
        .old_line
        .map_or_else(|| " ".repeat(num_width), |n| format!("{n:>num_width$}"));
    let new_num = op
        .new_line
        .map_or_else(|| " ".repeat(num_width), |n| format!("{n:>num_width$}"));
    let gutter_raw = format!("{old_num} {new_num} │");
    let gutter = opts
        .theme
        .paint_fg(opts.theme.palette.diff_gutter, &gutter_raw, opts.styled);

    let sanitized = sanitize_diff_line(op.text);
    let (clipped, visible_prefix_bytes) = clip_to_width(&sanitized, body_width);
    let clamped_emph = emph.and_then(|(start, end)| {
        if start >= visible_prefix_bytes {
            return None;
        }
        let end = end.min(visible_prefix_bytes);
        (start < end && clipped.is_char_boundary(start) && clipped.is_char_boundary(end))
            .then_some((start, end))
    });
    let p = opts.theme.palette;

    match op.kind {
        OpKind::Context => format!(
            "{gutter}   {}",
            opts.theme.muted_styled(&clipped, opts.styled)
        ),
        OpKind::Insert => {
            let tone = DiffTone {
                fg: p.diff_add_fg,
                bg: p.diff_add_bg,
                emph_bg: p.diff_add_emph_bg,
            };
            let body = paint_diff_body("+ ", &clipped, clamped_emph, tone, opts);
            format!("{gutter} {body}")
        }
        OpKind::Delete => {
            let tone = DiffTone {
                fg: p.diff_del_fg,
                bg: p.diff_del_bg,
                emph_bg: p.diff_del_emph_bg,
            };
            let body = paint_diff_body("- ", &clipped, clamped_emph, tone, opts);
            format!("{gutter} {body}")
        }
    }
}

fn sanitize_diff_line(text: &str) -> String {
    safe(text).replace('\t', "    ")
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

fn clip_to_width(text: &str, max_cells: usize) -> (String, usize) {
    if text.width() <= max_cells {
        let len = text.len();
        return (text.to_owned(), len);
    }
    let clipped = crate::terminal::input::layout::ellipsize(text, max_cells);
    let prefix_len = clipped.strip_suffix('…').map_or(clipped.len(), str::len);
    (clipped, prefix_len)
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
            max_lines: 40,
            width: 80,
            theme,
            styled: true,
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
    fn sanitizes_hostile_escapes_in_diff_content() {
        let opts = DiffOptions::with_theme(80, Theme::dark_256(), false);
        let rendered = render_pair("old \x1b[31mred\x1b[0m", "new \x1b]0;evil\x07ok", 10, &opts);
        let joined = rendered.lines.join("\n");
        assert!(!joined.contains('\x1b'), "{joined:?}");
        assert!(!joined.contains('\x07'), "{joined:?}");
        assert!(joined.contains("10    │ - old red"), "{joined}");
        assert!(joined.contains("   10 │ + new ok"), "{joined}");
    }

    #[test]
    fn renders_unified_patch_and_write_preview_with_truncation() {
        let patch = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -10,3 +10,3 @@\n keep\n-before\n+after\n tail\n";
        let opts = DiffOptions::with_theme(80, Theme::light_truecolor(), true);
        let rendered = render_unified_patch(patch, &opts);
        assert_eq!((rendered.added, rendered.removed), (1, 1));
        let joined = rendered.lines.join("\n");
        let plain = console::strip_ansi_codes(&joined);
        assert!(plain.contains("11    │ - before"), "{plain}");
        assert!(plain.contains("   11 │ + after"), "{plain}");

        let big = (1..=20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let small_opts = DiffOptions {
            max_lines: 5,
            ..opts
        };
        let preview = render_write_preview(&big, &small_opts);
        assert_eq!(preview.added, 20);
        assert_eq!(preview.removed, 0);
        assert!(
            console::strip_ansi_codes(preview.lines.last().unwrap()).contains("+15 more lines"),
            "{:?}",
            preview.lines
        );
    }

    #[test]
    fn render_action_supports_all_file_mutation_variants() {
        let opts = DiffOptions::with_theme(80, Theme::dark_256(), false);
        let edit = Action::EditFile {
            path: "src/a.rs".into(),
            old: "let a = 1;".into(),
            new: "let a = 2;".into(),
            replace_all: None,
            start_anchor: Some("42:a1".into()),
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

        // Clip inside the changed span: highlight must stop before the trailing `…`.
        let narrow = DiffOptions::with_theme(28, theme, true);
        let clipped = render_pair(
            "prefix_alpha_beta_gamma_delta",
            "prefix_OMEGA_SIGMA_THETA_ZETA",
            1,
            &narrow,
        );
        for line in &clipped.lines {
            assert!(Sgr::of(line).is_plain(), "unclosed SGR: {line:?}");
            let plain = console::strip_ansi_codes(line);
            assert!(plain.ends_with('…'), "expected clipped line: {plain:?}");
            // Ensure the ellipsis itself is outside the bold intraline emphasis span.
            assert!(
                !line.contains("…\x1b[22;"),
                "intraline highlight bled into ellipsis: {line:?}"
            );
        }
    }
}
