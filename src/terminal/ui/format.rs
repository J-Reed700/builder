//! Canonical tool display labels, read-group summarization, note/delta parsing,
//! duration formatting, and shared spinner frames used by both [`crate::terminal::tui`]
//! and [`crate::terminal::ui::Renderer`] so formatting never drifts between modes.

use super::safe;
use std::collections::BTreeMap;

/// Braille spinner frames shared across the TUI activity bar, subagent dock,
/// and inline progress indicators.
pub const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Format a count compactly for live progress and status rows (e.g. `42`, `12.3k`).
pub fn compact_count(count: u64) -> String {
    if count < 1000 {
        count.to_string()
    } else {
        format!("{:.1}k", count as f64 / 1000.0)
    }
}

/// Human-readable label for a tool name, shared across the full-screen TUI,
/// inline renderer, and tool timeline.
pub fn tool_label(name: &str) -> String {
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

/// Whether `name` is a pure read-only inspection tool eligible for grouped
/// consecutive summaries.
pub fn is_read_only_tool(name: &str) -> bool {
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

/// Parse a leading `+N -M`, `+N`, or `-M` edit delta badge from a note line.
pub fn parse_delta_prefix(line: &str) -> Option<(usize, usize, &str)> {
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

/// One line inside a compact inline diff card in the transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Hunk,
    Add,
    Del,
    Context,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffCardLine {
    pub kind: DiffLineKind,
    pub text: String,
}

/// Canonical decomposition of a tool completion note into structured fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedToolNote {
    pub added: Option<usize>,
    pub removed: Option<usize>,
    pub inline_note: Option<String>,
    pub diff_lines: Vec<DiffCardLine>,
    pub snippet_lines: Vec<String>,
}

/// Parse a tool completion note into delta counts, short inline metadata,
/// diff preview lines (when the first line carries a `+N -M` delta), and
/// secondary snippet lines.
pub fn parse_tool_note(
    note: Option<&str>,
    failed: bool,
    max_inline_width: usize,
) -> ParsedToolNote {
    let Some(raw) = note.filter(|s| !s.trim().is_empty()) else {
        return ParsedToolNote::default();
    };
    let mut lines = raw.lines();
    let first = lines.next().unwrap_or("").trim();
    let rest: Vec<String> = lines.map(str::to_owned).collect();

    if !failed && let Some((added, removed, rem)) = parse_delta_prefix(first) {
        let inline_note = (!rem.is_empty()
            && unicode_width::UnicodeWidthStr::width(rem) <= max_inline_width)
            .then(|| rem.to_owned());
        let diff_lines = rest
            .into_iter()
            .map(|line| {
                let kind = if line.starts_with("@@") {
                    DiffLineKind::Hunk
                } else if line.starts_with('+') && !line.starts_with("+++") {
                    DiffLineKind::Add
                } else if line.starts_with('-') && !line.starts_with("---") {
                    DiffLineKind::Del
                } else {
                    DiffLineKind::Context
                };
                DiffCardLine { kind, text: line }
            })
            .collect();
        return ParsedToolNote {
            added: Some(added),
            removed: Some(removed),
            inline_note,
            diff_lines,
            snippet_lines: Vec::new(),
        };
    }

    let first_width = unicode_width::UnicodeWidthStr::width(first);
    if !failed && rest.is_empty() && first_width <= max_inline_width {
        return ParsedToolNote {
            inline_note: Some(first.to_owned()),
            ..ParsedToolNote::default()
        };
    }

    if first.starts_with("exit ") && first_width <= 28 {
        return ParsedToolNote {
            inline_note: Some(first.to_owned()),
            snippet_lines: rest,
            ..ParsedToolNote::default()
        };
    }

    let mut snippet_lines = Vec::with_capacity(1 + rest.len());
    snippet_lines.push(first.to_owned());
    snippet_lines.extend(rest);
    ParsedToolNote {
        snippet_lines,
        ..ParsedToolNote::default()
    }
}

/// Summarize a group of consecutive read-only tool names into one concise heading.
pub fn summarize_read_group<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.into_iter().collect();
    let total = names.len();
    if names.iter().all(|&name| name == "read_file") {
        format!("Read {total} {}", if total == 1 { "file" } else { "files" })
    } else if names
        .iter()
        .all(|&name| matches!(name, "search" | "code_search"))
    {
        format!(
            "Ran {total} {}",
            if total == 1 { "search" } else { "searches" }
        )
    } else if names.iter().all(|&name| name == "list_files") {
        format!(
            "Listed {total} {}",
            if total == 1 { "path" } else { "paths" }
        )
    } else {
        let reads = names.iter().filter(|&&name| name == "read_file").count();
        let searches = names
            .iter()
            .filter(|&&name| matches!(name, "search" | "code_search"))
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
    }
}

/// Deduplicate and summarize up to `limit` sanitized target details for a read group.
pub fn summarize_targets<'a>(details: impl IntoIterator<Item = &'a str>, limit: usize) -> String {
    let mut shown: Vec<String> = Vec::new();
    for raw in details {
        let detail = safe(raw.trim());
        if !detail.is_empty() && !shown.iter().any(|existing| existing == &detail) {
            shown.push(detail);
        }
    }
    if shown.len() <= limit {
        shown.join(", ")
    } else {
        let extra = shown.len() - limit;
        format!("{} +{extra}", shown[..limit].join(", "))
    }
}

/// Sum wall-clock elapsed duration across distinct parallel batches, taking the
/// max elapsed within each batch so concurrent calls are not N×-counted.
pub fn read_group_wall_elapsed(items: impl IntoIterator<Item = (u64, f64)>) -> f64 {
    let mut batches: BTreeMap<u64, f64> = BTreeMap::new();
    for (batch_id, elapsed) in items {
        batches
            .entry(batch_id)
            .and_modify(|max| *max = max.max(elapsed))
            .or_insert(elapsed);
    }
    batches.values().sum()
}

/// Format an elapsed duration with millisecond precision below `0.1s` (for TUI
/// activity banners, tool rows, and telemetry).
pub fn format_duration(secs: f64) -> String {
    if secs < 0.1 {
        format!("{}ms", (secs * 1000.0).round() as u64)
    } else if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let mins = (secs / 60.0).floor() as u64;
        let rem = (secs % 60.0).round() as u64;
        format!("{mins}m {rem}s")
    }
}

/// Compact duration for inline tool rows and silence labels (`0.4s`, `13s`, `1m 00s`).
pub fn short_duration(seconds: f64) -> String {
    if seconds < 10.0 {
        format!("{seconds:.1}s")
    } else if seconds < 60.0 {
        format!("{seconds:.0}s")
    } else {
        long_duration(seconds)
    }
}

/// Long duration for turn footers and retry summaries (`<1s`, `5.6s`, `1m 01s`, `2h 03m`).
pub fn long_duration(seconds: f64) -> String {
    if seconds < 1.0 {
        return "<1s".into();
    }
    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }
    let seconds = seconds.round() as u64;
    match seconds {
        0..=3599 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_tool_metadata_and_read_groups_are_consistent() {
        assert_eq!(tool_label("read_file"), "Read file");
        assert_eq!(tool_label("edit_file"), "Edit file");
        assert_eq!(tool_label("shell"), "Run command");
        assert!(is_read_only_tool("read_file"));
        assert!(!is_read_only_tool("edit_file"));

        assert_eq!(parse_delta_prefix("+12 -3 · ok"), Some((12, 3, "ok")));
        assert_eq!(parse_delta_prefix("+5"), Some((5, 0, "")));
        assert_eq!(parse_delta_prefix("-2"), Some((0, 2, "")));
        assert_eq!(parse_delta_prefix("plain note"), None);

        assert_eq!(
            summarize_read_group(["read_file", "read_file"]),
            "Read 2 files"
        );
        assert_eq!(summarize_read_group(["search"]), "Ran 1 search");
        assert_eq!(
            summarize_read_group(["read_file", "code_search", "list_files"]),
            "Inspected 3 (1 read, 1 search, 1 inspect)"
        );
        assert_eq!(
            summarize_targets(["a.rs", "b.rs", "a.rs", "c.rs", "d.rs"], 3),
            "a.rs, b.rs, c.rs +1"
        );
        assert!((read_group_wall_elapsed([(1, 0.5), (1, 1.2), (2, 0.8)]) - 2.0).abs() < 1e-9);
    }

    #[test]
    fn parse_tool_note_separates_deltas_diffs_exit_codes_and_snippets() {
        let parsed = parse_tool_note(Some("+2 -1\n@@ -1 +1 @@\n-old\n+new"), false, 28);
        assert_eq!(parsed.added, Some(2));
        assert_eq!(parsed.removed, Some(1));
        assert_eq!(parsed.diff_lines.len(), 3);
        assert_eq!(parsed.diff_lines[0].kind, DiffLineKind::Hunk);
        assert_eq!(parsed.diff_lines[1].kind, DiffLineKind::Del);
        assert_eq!(parsed.diff_lines[2].kind, DiffLineKind::Add);

        let failed = parse_tool_note(Some("exit 1\nerror line"), true, 28);
        assert_eq!(failed.inline_note.as_deref(), Some("exit 1"));
        assert_eq!(failed.snippet_lines, vec!["error line"]);
    }
}
