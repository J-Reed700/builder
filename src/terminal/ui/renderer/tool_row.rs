//! Completed tool-call row rendering, `+N -M` edit delta badges, short
//! diff/stdout snippets, and grouped read-only summaries.
use super::{
    Renderer,
    format::{display_width, short_duration},
};
use crate::terminal::ui::{
    ansi, diff, safe,
    stream::cells,
    theme::{self, Theme},
    width,
};
use builder_tools::FileChange;

const MAX_SNIPPET_LINES: usize = 4;
/// The most of a change that is shown; `git diff` has the rest.
const MAX_DIFF_LINES: usize = 12;
/// Calls quicker than this show no time; it would be noise on every row.
const MIN_SHOWN_SECS: f64 = 1.0;
/// Where a row's label starts, after the mark in the margin.
const LABEL_COLUMN: usize = 4;
/// What belongs to the row above starts here.
const NESTED: &str = "      ";
/// The label column, and the space that always follows a label.
const LABEL_WIDTH: usize = 8;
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

/// Whether `name` is a pure read-only inspection tool eligible for grouped
/// consecutive summaries.
pub(super) fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file"
            | "list_files"
            | "search"
            | "code_search"
            | "memory_search"
            | "memory_get"
            | "read_skill"
            | "shell_logs"
    )
}

impl Renderer {
    pub(super) fn tool_result_rows(
        &self,
        name: &str,
        detail: &str,
        note: Option<&str>,
        change: Option<&FileChange>,
        failed: bool,
        elapsed: f64,
    ) -> Vec<String> {
        let row = ToolRowInput {
            name,
            detail,
            note,
            change,
            failed,
            elapsed,
        };
        format_tool_result_lines_with_links(
            &row,
            width(),
            theme::current(),
            console::colors_enabled(),
            self.hyperlinks,
        )
    }

    pub(super) fn read_group_row(&self, entries: &[ReadEntry]) -> String {
        format_read_group(
            entries,
            width(),
            theme::current(),
            console::colors_enabled(),
        )
    }
}

pub(super) struct ToolRowInput<'a> {
    pub(super) name: &'a str,
    pub(super) detail: &'a str,
    pub(super) note: Option<&'a str>,
    /// What the call changed, shown under its row.
    pub(super) change: Option<&'a FileChange>,
    pub(super) failed: bool,
    pub(super) elapsed: f64,
}

/// Format a completed tool row plus any short diff/stdout/error snippets.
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
        active_theme.muted_styled("✓", styled)
    };

    let (inline_note, snippet_lines) = split_note(row.note, row.failed);
    let changed = row.change.and_then(|change| {
        let room = width.saturating_sub(NESTED.len());
        let options = diff::DiffOptions::with_theme(room, active_theme, styled);
        diff::render_action(&change.action, &change.lines, &options)
    });

    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(changed) = &changed {
        meta_parts.push(diff::format_delta_badge(
            changed.added,
            changed.removed,
            active_theme,
            styled,
        ));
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

    let fixed = LABEL_COLUMN + label_width;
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
            "  {icon} {label}{}{}{metadata}",
            active_theme.muted_styled(&detail, styled),
            " ".repeat(gap)
        ));
    } else {
        out.push(format!(
            "  {icon} {label}{}",
            active_theme.muted_styled(&detail, styled)
        ));
        if metadata_cells > 0 {
            out.push(format!("{NESTED}{metadata}"));
        }
    }

    if let Some(changed) = changed {
        let hidden = changed.lines.len().saturating_sub(MAX_DIFF_LINES);
        let lines = changed.lines.iter().take(MAX_DIFF_LINES);
        out.extend(lines.map(|line| format!("{NESTED}{line}")));
        out.extend(more_lines(hidden, active_theme, styled));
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

/// Format a grouped summary line for 2+ consecutive read-only tool calls: the
/// row of one call that took several targets.
pub(super) fn format_read_group(
    entries: &[ReadEntry],
    width: usize,
    active_theme: Theme,
    styled: bool,
) -> String {
    let total = entries.len();
    let every = |names: &[&str]| entries.iter().all(|e| names.contains(&e.name.as_str()));
    let (label, count) = if every(&["read_file"]) {
        ("Read", format!("{total} files"))
    } else if every(&["search", "code_search"]) {
        ("Search", format!("{total} queries"))
    } else if every(&["list_files"]) {
        ("List", format!("{total} folders"))
    } else {
        ("Look", format!("{total} places"))
    };
    let elapsed = read_group_wall_elapsed(entries);
    let timing = if elapsed >= MIN_SHOWN_SECS {
        short_duration(elapsed)
    } else {
        String::new()
    };
    let room = width.saturating_sub(LABEL_COLUMN + LABEL_WIDTH + timing.len() + 2);
    let targets = safe(&summarize_targets(entries, 3));
    let detail = if targets.is_empty() {
        count
    } else {
        format!("{count}  {targets}")
    };
    let detail = crate::terminal::input::layout::ellipsize(&detail, room);
    let row = format!(
        "  {} {label:LABEL_WIDTH$}{}",
        active_theme.muted_styled("✓", styled),
        active_theme.muted_styled(&detail, styled),
    );
    if timing.is_empty() {
        return row;
    }
    let gap = room + 2 - display_width(&detail);
    format!(
        "{row}{}{}",
        " ".repeat(gap),
        active_theme.muted_styled(&timing, styled)
    )
}

/// Sum wall-clock elapsed duration across distinct batches, taking the max
/// elapsed within each parallel batch so concurrent reads are not N×-counted.
fn read_group_wall_elapsed(entries: &[ReadEntry]) -> f64 {
    let mut batches: std::collections::BTreeMap<u64, f64> = std::collections::BTreeMap::new();
    for entry in entries {
        batches
            .entry(entry.batch_id)
            .and_modify(|max| *max = max.max(entry.elapsed))
            .or_insert(entry.elapsed);
    }
    batches.values().sum()
}

fn summarize_targets(entries: &[ReadEntry], limit: usize) -> String {
    let mut shown: Vec<String> = Vec::new();
    for entry in entries {
        let d = entry.detail.trim();
        if d.is_empty() {
            continue;
        }
        if !shown.iter().any(|existing| existing == d) {
            shown.push(d.to_owned());
        }
    }
    if shown.len() <= limit {
        shown.join(", ")
    } else {
        let extra = shown.len() - limit;
        format!("{} +{extra}", shown[..limit].join(", "))
    }
}

/// Separate a tool's note into what fits on its row and the lines beneath.
fn split_note(note: Option<&str>, failed: bool) -> (Option<String>, Vec<String>) {
    const SHORT: usize = 28;
    let Some(note) = note.filter(|note| !note.trim().is_empty()) else {
        return (None, Vec::new());
    };
    let mut lines: Vec<String> = note.lines().map(str::to_owned).collect();
    let first = lines[0].trim().to_owned();
    // A failed command's status is short; the room below is for its output.
    let on_the_row = first.starts_with("exit ") || (!failed && lines.len() == 1);
    if on_the_row && display_width(&first) <= SHORT {
        lines.remove(0);
        return (Some(first), lines);
    }
    (None, lines)
}

/// Render the lines under a row, muted: the mark says whether the call failed.
fn format_snippet_lines(
    lines: &[String],
    failed: bool,
    width: usize,
    active_theme: Theme,
    styled: bool,
) -> Vec<String> {
    let text_width = width.saturating_sub(NESTED.len()).max(12);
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
    let mut out = Vec::new();
    let shown = lines.len().min(MAX_SNIPPET_LINES);

    for raw in lines.iter().take(shown) {
        let clean = safe(raw);
        let clipped = crate::terminal::input::layout::ellipsize(&clean, text_width);
        out.push(format!(
            "{NESTED}{}",
            active_theme.muted_styled(&clipped, styled)
        ));
    }
    let hidden = lines.len().saturating_sub(MAX_SNIPPET_LINES);
    out.extend(more_lines(hidden, active_theme, styled));
    out
}

/// Says that `hidden` lines are left out; nothing when none are.
fn more_lines(hidden: usize, active_theme: Theme, styled: bool) -> Option<String> {
    let lines = if hidden == 1 { "line" } else { "lines" };
    (hidden > 0).then(|| {
        let more = active_theme.muted_styled(&format!("… {hidden} more {lines}"), styled);
        format!("{NESTED}{more}")
    })
}

fn is_path_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "edit_file" | "multi_edit" | "write_file" | "apply_patch"
    )
}

pub(in crate::terminal) fn tool_label(name: &str) -> String {
    match name {
        "read_file" => "Read".into(),
        "edit_file" | "multi_edit" | "apply_patch" => "Edit".into(),
        builder_tools::SUBAGENT_TOOL => "Agent".into(),
        "write_file" => "Write".into(),
        "list_files" => "List".into(),
        "search" | "code_search" => "Search".into(),
        "shell" => "Run".into(),
        "shell_bg" => "Start".into(),
        "shell_logs" => "Logs".into(),
        "shell_stop" => "Stop".into(),
        "web_fetch" => "Fetch".into(),
        "web_search" => "Web".into(),
        "lsp" => "Lookup".into(),
        "read_skill" => "Skill".into(),
        builder_tools::REVIEW_TOOL => "Report".into(),
        builder_tools::ASK_USER_TOOL => "Ask".into(),
        builder_tools::PHASE_HANDOFF_TOOL => "Hand off".into(),
        builder_core::domain::todo::TOOL => "Todo".into(),
        _ => {
            let words = safe(name).replace('_', " ");
            let mut chars = words.trim().chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
    }
}
