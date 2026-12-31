//! Completed tool-call row rendering, `+N -M` edit delta badges, compact `⎿`
//! diff/stdout snippets, and grouped read-only summaries.
use super::{Renderer, format::display_width};
use crate::terminal::ui::{
    ansi, diff,
    format::{
        parse_tool_note, read_group_wall_elapsed, short_duration, summarize_read_group,
        summarize_targets, tool_label,
    },
    safe,
    stream::cells,
    theme::{self, Theme},
};

const MAX_SNIPPET_LINES: usize = 4;
/// Calls quicker than this show no time; it would be noise on every row.
const MIN_SHOWN_SECS: f64 = 1.0;
/// The label column, and the space that always follows a label.
const LABEL_WIDTH: usize = 12;
/// The most of a name without a label of its own, such as an MCP tool's.
const MAX_LABEL_WIDTH: usize = 28;

/// A completed read-only tool call buffered for consecutive-read grouping.
#[derive(Clone, Debug)]
pub(super) struct ReadEntry {
    pub(super) name: String,
    pub(super) detail: String,
    pub(super) note: Option<String>,
    pub(super) elapsed: f64,
    /// Identifies the parallel batch so concurrent calls share one wall-clock
    /// duration rather than multiplying elapsed time by the batch size.
    pub(super) batch_id: u64,
}

impl Renderer {
    pub(super) fn tool_result_rows(
        &self,
        name: &str,
        detail: &str,
        note: Option<&str>,
        failed: bool,
        elapsed: f64,
    ) -> Vec<String> {
        let row = ToolRowInput {
            name,
            detail,
            note,
            failed,
            elapsed,
        };
        format_tool_result_lines_with_links(
            &row,
            row_width(),
            theme::current(),
            console::colors_enabled(),
            self.hyperlinks,
        )
    }

    pub(super) fn read_group_row(&self, entries: &[ReadEntry]) -> String {
        format_read_group(
            entries,
            row_width(),
            theme::current(),
            console::colors_enabled(),
        )
    }
}

fn row_width() -> usize {
    (console::Term::stderr().size().1 as usize).clamp(20, 100)
}

pub(super) struct ToolRowInput<'a> {
    pub(super) name: &'a str,
    pub(super) detail: &'a str,
    pub(super) note: Option<&'a str>,
    pub(super) failed: bool,
    pub(super) elapsed: f64,
}

/// Format a completed tool row plus any compact `⎿` diff/stdout/error snippets.
#[cfg(test)]
pub(super) fn format_tool_result_lines(
    row: &ToolRowInput<'_>,
    width: usize,
    active_theme: Theme,
    styled: bool,
) -> Vec<String> {
    format_tool_result_lines_with_links(row, width, active_theme, styled, false)
}

pub(super) fn format_tool_result_lines_with_links(
    row: &ToolRowInput<'_>,
    width: usize,
    active_theme: Theme,
    styled: bool,
    hyperlinks: bool,
) -> Vec<String> {
    let label = crate::terminal::input::layout::ellipsize(&tool_label(row.name), MAX_LABEL_WIDTH);
    let label_width = (display_width(&label) + 1).max(LABEL_WIDTH);
    let label = format!("{label}{}", " ".repeat(label_width - display_width(&label)));
    let exit_failed = row.name == "shell" && row.note.is_some_and(|note| note.starts_with("exit "));
    let skipped = row
        .note
        .is_some_and(|note| note.starts_with(builder_tools::SKIPPED));
    let warning = row.failed || exit_failed;
    let icon = if skipped {
        active_theme.muted_styled("–", styled)
    } else if warning {
        active_theme.warning_styled("!", styled)
    } else {
        active_theme.success_styled("✓", styled)
    };

    let (delta_badge, inline_note, snippet_lines) =
        split_note(row.note, row.failed, active_theme, styled);

    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(badge) = &delta_badge {
        meta_parts.push(badge.clone());
    }
    if let Some(note) = &inline_note {
        meta_parts.push(active_theme.muted_styled(&safe(note), styled));
    }
    if row.elapsed >= MIN_SHOWN_SECS {
        meta_parts.push(active_theme.muted_styled(&short_duration(row.elapsed), styled));
    }
    let sep = active_theme.muted_styled(" · ", styled);
    let metadata = meta_parts.join(&sep);
    let metadata_cells = cells(&metadata);

    let fixed = 4 + 2 + label_width;
    let metadata_space = usize::from(metadata_cells > 0) * 2;
    let detail_width = width
        .saturating_sub(fixed + metadata_cells + metadata_space)
        .max(1);
    let detail_raw = safe(row.detail);
    let detail_plain = crate::terminal::input::layout::ellipsize(&detail_raw, detail_width);
    let detail_cells = display_width(&detail_plain);
    let detail = if is_path_tool(row.name) && !detail_raw.is_empty() && styled && hyperlinks {
        let raw_path = detail_raw
            .split_once(" · ")
            .map_or(detail_raw.as_str(), |(p, _)| p);
        if let Some((label_path, suffix)) = detail_plain.split_once(" · ") {
            let linked = ansi::file_hyperlink_with_label(
                None, raw_path, label_path, None, styled, hyperlinks,
            );
            format!("{linked} · {suffix}")
        } else {
            ansi::file_hyperlink_with_label(None, raw_path, &detail_plain, None, styled, hyperlinks)
        }
    } else {
        detail_plain
    };

    let mut out = Vec::new();
    if width >= 52 {
        let gap = if metadata_cells == 0 {
            0
        } else {
            width
                .saturating_sub(fixed + detail_cells + metadata_cells)
                .max(2)
        };
        out.push(format!(
            "    {icon} {label}{detail}{}{metadata}",
            " ".repeat(gap)
        ));
    } else {
        out.push(format!("    {icon} {}  {detail}", label.trim_end()));
        if metadata_cells > 0 {
            out.push(format!("        {metadata}"));
        }
    }

    if !snippet_lines.is_empty() {
        out.extend(format_snippet_lines(
            &snippet_lines,
            row.failed && !skipped,
            width,
            active_theme,
            styled,
        ));
    }
    out
}

/// Format a grouped summary line for 2+ consecutive read-only tool calls.
pub(super) fn format_read_group(
    entries: &[ReadEntry],
    width: usize,
    active_theme: Theme,
    styled: bool,
) -> String {
    let icon = active_theme.success_styled("✓", styled);
    let summary = summarize_read_group(entries.iter().map(|e| e.name.as_str()));
    let targets = summarize_targets(entries.iter().map(|e| e.detail.as_str()), 3);
    let total_elapsed = read_group_wall_elapsed(entries.iter().map(|e| (e.batch_id, e.elapsed)));
    let timing = if total_elapsed >= MIN_SHOWN_SECS {
        short_duration(total_elapsed)
    } else {
        String::new()
    };

    let has_targets = !targets.is_empty();
    let fixed = 6 + display_width(&summary) + if has_targets { 2 } else { 0 };
    let timing_space = if timing.is_empty() {
        0
    } else {
        timing.len() + 2
    };
    let target_budget = width.saturating_sub(fixed + timing_space).max(8);
    let fitted_targets = if has_targets {
        crate::terminal::input::layout::ellipsize(&safe(&targets), target_budget)
    } else {
        String::new()
    };

    match (fitted_targets.is_empty(), timing.is_empty()) {
        (true, true) => format!("    {icon} {summary}"),
        (true, false) if width >= 52 => {
            let gap = width
                .saturating_sub(6 + display_width(&summary) + timing.len())
                .max(2);
            format!(
                "    {icon} {summary}{}{}",
                " ".repeat(gap),
                active_theme.muted_styled(&timing, styled),
            )
        }
        (true, false) => format!(
            "    {icon} {summary}  {}",
            active_theme.muted_styled(&timing, styled)
        ),
        (false, true) => format!(
            "    {icon} {summary}  {}",
            active_theme.muted_styled(&fitted_targets, styled)
        ),
        (false, false) if width >= 52 => {
            let gap = width
                .saturating_sub(fixed + display_width(&fitted_targets) + timing.len())
                .max(2);
            format!(
                "    {icon} {summary}  {}{}{}",
                active_theme.muted_styled(&fitted_targets, styled),
                " ".repeat(gap),
                active_theme.muted_styled(&timing, styled),
            )
        }
        (false, false) => format!(
            "    {icon} {summary}  {}  {}",
            active_theme.muted_styled(&fitted_targets, styled),
            active_theme.muted_styled(&timing, styled)
        ),
    }
}

/// Separate a tool's optional note into:
/// 1. an optional colored `+N -M` delta badge (when the first line carries one),
/// 2. an optional short inline metadata string, and
/// 3. secondary / multiline / failure snippet lines rendered beneath with `⎿`.
fn split_note(
    note: Option<&str>,
    failed: bool,
    active_theme: Theme,
    styled: bool,
) -> (Option<String>, Option<String>, Vec<String>) {
    let parsed = parse_tool_note(note, failed, 28);
    let badge = match (parsed.added, parsed.removed) {
        (Some(added), Some(removed)) => Some(diff::format_delta_badge(
            added,
            removed,
            active_theme,
            styled,
        )),
        _ => None,
    };
    let snippets = if !parsed.diff_lines.is_empty() {
        parsed.diff_lines.into_iter().map(|l| l.text).collect()
    } else {
        parsed.snippet_lines
    };
    (badge, parsed.inline_note, snippets)
}

/// Render compact `⎿` snippet lines (diff lines get green/red coloring; errors
/// get danger tint; ordinary output stays muted).
fn format_snippet_lines(
    lines: &[String],
    failed: bool,
    width: usize,
    active_theme: Theme,
    styled: bool,
) -> Vec<String> {
    let text_width = width.saturating_sub(10).max(12);
    // Why a call failed must be readable, so it wraps; output is cut instead.
    let wrapped: Vec<String>;
    let lines = if failed {
        wrapped = lines
            .iter()
            .flat_map(|line| crate::terminal::input::layout::wrap(&safe(line), text_width))
            .collect();
        wrapped.as_slice()
    } else {
        lines
    };
    let branch = active_theme.border_styled("⎿", styled);
    let mut out = Vec::new();
    let shown = lines.len().min(MAX_SNIPPET_LINES);

    for (idx, raw) in lines.iter().take(shown).enumerate() {
        let clean = safe(raw);
        let clipped = crate::terminal::input::layout::ellipsize(&clean, text_width);
        let painted = if failed {
            active_theme.danger_styled(&clipped, styled)
        } else if clipped.starts_with('+') && !clipped.starts_with("+++") {
            active_theme.paint_fg(active_theme.palette.diff_add_fg, &clipped, styled)
        } else if clipped.starts_with('-') && !clipped.starts_with("---") {
            active_theme.paint_fg(active_theme.palette.diff_del_fg, &clipped, styled)
        } else {
            active_theme.muted_styled(&clipped, styled)
        };
        let lead = if idx == 0 {
            format!("      {branch}  ")
        } else {
            "         ".to_owned()
        };
        out.push(format!("{lead}{painted}"));
    }

    if lines.len() > MAX_SNIPPET_LINES {
        let more = lines.len() - MAX_SNIPPET_LINES;
        out.push(format!(
            "         {}",
            active_theme.muted_styled(
                &format!("… +{more} more line{}", if more == 1 { "" } else { "s" }),
                styled
            )
        ));
    }
    out
}

fn is_path_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "edit_file" | "multi_edit" | "write_file" | "apply_patch"
    )
}
