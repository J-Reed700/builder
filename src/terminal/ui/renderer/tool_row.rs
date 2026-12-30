//! Completed tool-call row rendering, `+N -M` edit delta badges, compact `⎿`
//! diff/stdout snippets, and grouped read-only summaries.
use super::{
    Renderer,
    format::{display_width, short_duration},
};
use crate::terminal::ui::{
    ansi, diff, safe,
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
    let total = entries.len();
    let all_reads = entries.iter().all(|e| e.name == "read_file");
    let all_searches = entries
        .iter()
        .all(|e| matches!(e.name.as_str(), "search" | "code_search"));
    let all_lists = entries.iter().all(|e| e.name == "list_files");

    let summary = if all_reads {
        format!("Read {total} files")
    } else if all_searches {
        format!("Ran {total} searches")
    } else if all_lists {
        format!("Listed {total} paths")
    } else {
        let reads = entries.iter().filter(|e| e.name == "read_file").count();
        let searches = entries
            .iter()
            .filter(|e| matches!(e.name.as_str(), "search" | "code_search"))
            .count();
        let other = total.saturating_sub(reads + searches);
        let mut breakdown = Vec::new();
        if reads > 0 {
            breakdown.push(format!("{reads} read{}", if reads == 1 { "" } else { "s" }));
        }
        if searches > 0 {
            breakdown.push(format!(
                "{searches} search{}",
                if searches == 1 { "" } else { "es" }
            ));
        }
        if other > 0 {
            breakdown.push(format!("{other} inspect"));
        }
        format!("Inspected {total} ({})", breakdown.join(", "))
    };

    let targets = summarize_targets(entries, 3);
    let total_elapsed = read_group_wall_elapsed(entries);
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
    let Some(raw) = note.filter(|s| !s.trim().is_empty()) else {
        return (None, None, Vec::new());
    };
    let mut lines = raw.lines();
    let first = lines.next().unwrap_or("").trim();
    let rest: Vec<String> = lines.map(str::to_owned).collect();

    if !failed && let Some((added, removed, remainder)) = parse_delta_prefix(first) {
        let badge = diff::format_delta_badge(added, removed, active_theme, styled);
        let inline =
            (!remainder.is_empty() && display_width(remainder) <= 28).then(|| remainder.to_owned());
        return (Some(badge), inline, rest);
    }

    if !failed && rest.is_empty() && display_width(first) <= 28 {
        return (None, Some(first.to_owned()), Vec::new());
    }

    // A failed command's status is short; the room below is for its output.
    if first.starts_with("exit ") && display_width(first) <= 28 {
        return (None, Some(first.to_owned()), rest);
    }

    let mut snippets = Vec::with_capacity(1 + rest.len());
    snippets.push(first.to_owned());
    snippets.extend(rest);
    (None, None, snippets)
}

/// Parse a leading `+N -M`, `+N`, or `-M` edit delta badge from a note line.
fn parse_delta_prefix(line: &str) -> Option<(usize, usize, &str)> {
    let mut rest = line.trim_start();
    let mut added = None;
    let mut removed = None;

    if let Some(after_plus) = rest.strip_prefix('+') {
        let digits = after_plus.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            added = after_plus[..digits].parse::<usize>().ok();
            rest = after_plus[digits..].trim_start();
        }
    }
    if let Some(after_minus) = rest.strip_prefix('-') {
        let digits = after_minus.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            removed = after_minus[..digits].parse::<usize>().ok();
            rest = after_minus[digits..].trim_start();
        }
    }
    if added.is_none() && removed.is_none() {
        return None;
    }
    let remainder = rest.strip_prefix('·').map_or(rest, str::trim_start);
    Some((added.unwrap_or(0), removed.unwrap_or(0), remainder))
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

pub(in crate::terminal::ui) fn tool_label(name: &str) -> String {
    match name {
        "read_file" => "Read file".into(),
        "edit_file" | "multi_edit" | "apply_patch" => "Edit file".into(),
        builder_tools::SUBAGENT_TOOL => "Subagent".into(),
        "write_file" => "Write file".into(),
        "list_files" => "List files".into(),
        "search" => "Search".into(),
        "code_search" => "Code search".into(),
        "shell" => "Run command".into(),
        "shell_bg" => "Start job".into(),
        "shell_logs" => "Job output".into(),
        "shell_stop" => "Stop job".into(),
        "web_fetch" => "Fetch page".into(),
        "web_search" => "Web search".into(),
        "lsp" => "Code lookup".into(),
        "read_skill" => "Read skill".into(),
        builder_tools::REVIEW_TOOL => "Report".into(),
        builder_tools::ASK_USER_TOOL => "Question".into(),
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
