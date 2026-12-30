//! Collapsible tool timeline model and renderer for completed tool batches.
//!
//! Tracks grouped tool calls with wall-clock timing, supports per-group or
//! global collapse/expand (`Ctrl+O`), and renders OSC 8 file hyperlinks when
//! styled & supported.

use super::ansi::file_hyperlink_with_label;
use super::safe;
use super::theme::Theme;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static SESSION_TIMELINE: OnceLock<Mutex<ToolTimeline>> = OnceLock::new();

fn session_timeline_slot() -> &'static Mutex<ToolTimeline> {
    SESSION_TIMELINE.get_or_init(|| Mutex::new(ToolTimeline::new(true)))
}

/// Record a completed tool entry in the interactive session timeline.
pub fn record_session_entry(
    batch_id: u64,
    entry: TimelineEntry,
    wall_elapsed_ms: u64,
    parallel: bool,
) {
    if let Ok(mut tl) = session_timeline_slot().lock() {
        tl.push_entry(batch_id, entry, wall_elapsed_ms, parallel);
    }
}

/// Clear stored tool batches in the interactive session timeline (preserving
/// the user's collapse/expand preference).
pub fn clear_session_timeline() {
    if let Ok(mut tl) = session_timeline_slot().lock() {
        tl.clear();
    }
}

/// Toggle global collapse/expand on the session timeline (`Ctrl+O`), returning
/// the new `collapsed` state.
pub fn toggle_session_collapsed() -> bool {
    if let Ok(mut tl) = session_timeline_slot().lock() {
        tl.toggle_all()
    } else {
        true
    }
}

/// Current global collapsed state of the session timeline.
pub fn session_collapsed() -> bool {
    session_timeline_slot()
        .lock()
        .map_or(true, |tl| tl.default_collapsed)
}

/// Set the global collapsed state of the session timeline.
pub fn set_session_collapsed(collapsed: bool) {
    if let Ok(mut tl) = session_timeline_slot().lock() {
        tl.set_all_collapsed(collapsed);
    }
}

/// Render all batches currently held in the interactive session timeline.
pub fn session_timeline_lines(
    width: usize,
    active_theme: Theme,
    styled: bool,
    hyperlinks: bool,
    workspace: Option<&Path>,
) -> Vec<String> {
    let Ok(tl) = session_timeline_slot().lock() else {
        return Vec::new();
    };
    tl.render_lines(width, active_theme, styled, hyperlinks, workspace)
}

/// One completed tool execution in a timeline batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEntry {
    pub name: String,
    pub detail: String,
    pub note: Option<String>,
    pub failed: bool,
    pub elapsed_ms: u64,
}

/// A sequential or parallel batch of tool calls that can collapse to one summary
/// row or expand into a `├─` / `└─` tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchGroup {
    pub id: u64,
    pub entries: Vec<TimelineEntry>,
    pub collapsed: bool,
    pub wall_elapsed_ms: u64,
    pub parallel: bool,
}

impl BatchGroup {
    pub fn has_failures(&self) -> bool {
        self.entries.iter().any(|e| e.failed)
    }

    pub fn summary_line(&self, active_theme: Theme, styled: bool) -> String {
        let count = self.entries.len();
        let noun = if count == 1 { "tool" } else { "tools" };
        let icon = if self.has_failures() {
            active_theme.warning_styled("!", styled)
        } else {
            active_theme.success_styled("✓", styled)
        };
        let timing = format_ms(self.wall_elapsed_ms);
        let mode = if self.parallel && count > 1 {
            " · parallel"
        } else {
            ""
        };
        let toggle = if self.collapsed {
            "[▸ expand]"
        } else {
            "[▾ collapse]"
        };
        let summary = format!("{count} {noun} completed");
        let meta = format!("({timing}{mode}) {toggle}");
        format!(
            "  {icon} {} {}",
            active_theme.bold_styled(&summary, styled),
            active_theme.muted_styled(&meta, styled)
        )
    }
}

/// Ordered collection of tool batches in the active turn or session.
#[derive(Clone, Debug, Default)]
pub struct ToolTimeline {
    groups: Vec<BatchGroup>,
    default_collapsed: bool,
}

impl ToolTimeline {
    pub fn new(default_collapsed: bool) -> Self {
        Self {
            groups: Vec::new(),
            default_collapsed,
        }
    }

    pub fn groups(&self) -> &[BatchGroup] {
        &self.groups
    }

    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub fn clear(&mut self) {
        self.groups.clear();
    }

    /// Record a completed tool entry into batch `batch_id`, creating the group
    /// if needed and updating wall-clock elapsed duration.
    pub fn push_entry(
        &mut self,
        batch_id: u64,
        entry: TimelineEntry,
        wall_elapsed_ms: u64,
        parallel: bool,
    ) {
        if let Some(group) = self.groups.iter_mut().find(|g| g.id == batch_id) {
            group.wall_elapsed_ms = group.wall_elapsed_ms.max(wall_elapsed_ms);
            group.parallel = group.parallel || parallel || !group.entries.is_empty();
            group.entries.push(entry);
        } else {
            self.groups.push(BatchGroup {
                id: batch_id,
                entries: vec![entry],
                collapsed: self.default_collapsed,
                wall_elapsed_ms,
                parallel,
            });
        }
    }

    /// Toggle collapse state for `group_id`. Returns the new `collapsed` state
    /// if the group exists.
    pub fn toggle_collapsed(&mut self, group_id: u64) -> Option<bool> {
        let group = self.groups.iter_mut().find(|g| g.id == group_id)?;
        group.collapsed = !group.collapsed;
        Some(group.collapsed)
    }

    /// Collapse or expand every batch group (`Ctrl+O`).
    pub fn set_all_collapsed(&mut self, collapsed: bool) {
        self.default_collapsed = collapsed;
        for group in &mut self.groups {
            group.collapsed = collapsed;
        }
    }

    /// Toggle collapse/expand across all groups, returning the new global state.
    pub fn toggle_all(&mut self) -> bool {
        let any_expanded = self.groups.iter().any(|g| !g.collapsed);
        let next = if self.groups.is_empty() {
            !self.default_collapsed
        } else {
            any_expanded
        };
        self.set_all_collapsed(next);
        next
    }

    /// Render a single batch group (summary row, plus `├─`/`└─` rows when expanded).
    pub fn render_group_lines(
        group: &BatchGroup,
        width: usize,
        active_theme: Theme,
        styled: bool,
        hyperlinks: bool,
        workspace: Option<&Path>,
    ) -> Vec<String> {
        let mut lines = vec![group.summary_line(active_theme, styled)];
        if group.collapsed {
            return lines;
        }
        let total = group.entries.len();
        for (idx, entry) in group.entries.iter().enumerate() {
            let branch = if idx + 1 == total { "└─" } else { "├─" };
            let clean_name = safe(&entry.name);
            let clean_detail = safe(&entry.detail);
            let detail_text = if is_path_tool(&entry.name) && !clean_detail.is_empty() {
                let (path_part, line) = split_path_and_line(&clean_detail);
                let linked = file_hyperlink_with_label(
                    workspace,
                    path_part,
                    &clean_detail,
                    line,
                    styled,
                    hyperlinks,
                );
                active_theme.paint_fg(active_theme.palette.accent, &linked, styled)
            } else {
                active_theme.muted_styled(&clean_detail, styled)
            };
            let timing = format_ms(entry.elapsed_ms);
            let timing_painted = if entry.failed {
                active_theme.danger_styled(&format!("failed · {timing}"), styled)
            } else {
                active_theme.success_styled(&timing, styled)
            };
            let note_suffix = entry
                .note
                .as_deref()
                .map(|n| safe(n.lines().next().unwrap_or("")))
                .filter(|n| !n.is_empty() && n.len() <= 32)
                .map(|n| format!(" ({n})"))
                .unwrap_or_default();
            let line = if detail_text.is_empty() {
                format!("    {branch} {clean_name}{note_suffix}  {timing_painted}")
            } else {
                format!("    {branch} {clean_name} {detail_text}{note_suffix}  {timing_painted}")
            };
            let _ = width;
            lines.push(line);
        }
        lines
    }

    /// Render all timeline groups for inline viewport or transcript display.
    pub fn render_lines(
        &self,
        width: usize,
        active_theme: Theme,
        styled: bool,
        hyperlinks: bool,
        workspace: Option<&Path>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for group in &self.groups {
            out.extend(Self::render_group_lines(
                group,
                width,
                active_theme,
                styled,
                hyperlinks,
                workspace,
            ));
        }
        out
    }
}

fn is_path_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "edit_file" | "multi_edit" | "write_file" | "apply_patch"
    )
}

fn split_path_and_line(detail: &str) -> (&str, Option<usize>) {
    if let Some((path, suffix)) = detail.rsplit_once(':')
        && !path.is_empty()
    {
        let digits: String = suffix.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(line) = digits.parse::<usize>()
            && line > 0
        {
            return (path, Some(line));
        }
    }
    (detail, None)
}

fn format_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.2}s", ms as f64 / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_collapses_and_expands_with_osc8_links() {
        let mut tl = ToolTimeline::new(true);
        tl.push_entry(
            1,
            TimelineEntry {
                name: "read_file".into(),
                detail: "src/auth.rs".into(),
                note: Some("214 lines".into()),
                failed: false,
                elapsed_ms: 18,
            },
            420,
            true,
        );
        tl.push_entry(
            1,
            TimelineEntry {
                name: "read_file".into(),
                detail: "src/exec.rs".into(),
                note: Some("410 lines".into()),
                failed: false,
                elapsed_ms: 24,
            },
            420,
            true,
        );
        tl.push_entry(
            1,
            TimelineEntry {
                name: "lsp".into(),
                detail: "TokenStore::refresh".into(),
                note: None,
                failed: false,
                elapsed_ms: 380,
            },
            420,
            true,
        );

        let dark = Theme::dark_truecolor();
        let collapsed = tl.render_lines(90, dark, false, false, None);
        assert_eq!(collapsed.len(), 1);
        assert!(
            collapsed[0].contains("✓ 3 tools completed (420ms · parallel) [▸ expand]"),
            "{collapsed:?}"
        );

        assert_eq!(tl.toggle_collapsed(1), Some(false));
        let ws = tempfile::tempdir().unwrap();
        let expanded = tl.render_lines(90, dark, true, true, Some(ws.path()));
        assert_eq!(expanded.len(), 4);
        assert!(console::strip_ansi_codes(&expanded[0]).contains("[▾ collapse]"));
        assert!(expanded[1].contains("├─ read_file"));
        assert!(
            expanded[1].contains("\x1b]8;;file://"),
            "expected OSC 8 link: {:?}",
            expanded[1]
        );
        assert!(expanded[3].contains("└─ lsp"));

        tl.set_all_collapsed(true);
        assert!(tl.groups()[0].collapsed);
    }

    #[test]
    fn session_timeline_records_toggles_and_clears() {
        set_session_collapsed(true);
        clear_session_timeline();
        record_session_entry(
            42,
            TimelineEntry {
                name: "read_file".into(),
                detail: "src/main.rs".into(),
                note: Some("10 lines".into()),
                failed: false,
                elapsed_ms: 15,
            },
            15,
            false,
        );
        let dark = Theme::dark_256();
        let collapsed = session_timeline_lines(80, dark, false, false, None);
        assert_eq!(collapsed.len(), 1);
        assert!(collapsed[0].contains("[▸ expand]"), "{collapsed:?}");

        assert!(!toggle_session_collapsed());
        let expanded = session_timeline_lines(80, dark, false, false, None);
        assert_eq!(expanded.len(), 2);
        assert!(expanded[0].contains("[▾ collapse]"), "{expanded:?}");
        assert!(
            expanded[1].contains("└─ read_file src/main.rs"),
            "{expanded:?}"
        );

        assert!(toggle_session_collapsed());
        clear_session_timeline();
        assert!(session_timeline_lines(80, dark, false, false, None).is_empty());
    }
}
