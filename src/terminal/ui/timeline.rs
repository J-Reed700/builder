//! The tools a turn ran, listed under the composer: a rounded Ratatui card
//! that collapses to one compact header line, or expands with `Ctrl+O` into a
//! tree of each batch.
use super::fx::{CardEffect, CardSurfaces, render_card, styled_span, to_ratatui_color};
use super::theme::Theme;
use super::{renderer::tool_label, safe};
use crate::terminal::input::layout::ellipsize;
use ratatui::text::Line;
use std::sync::{Mutex, OnceLock};
use unicode_width::UnicodeWidthStr;

/// The narrowest list drawn as a card.
const MIN_CARD_WIDTH: usize = 32;

static SESSION_TIMELINE: OnceLock<Mutex<ToolTimeline>> = OnceLock::new();

fn session_timeline_slot() -> &'static Mutex<ToolTimeline> {
    SESSION_TIMELINE.get_or_init(|| Mutex::new(ToolTimeline::new()))
}

/// Record a completed tool of the current turn.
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

/// Forget the tools of the last turn. Whether the list is expanded stays.
pub fn clear_session_timeline() {
    if let Ok(mut tl) = session_timeline_slot().lock() {
        tl.groups.clear();
    }
}

/// Expand or collapse the list (`Ctrl+O`); whether it is collapsed now.
pub fn toggle_session_collapsed() -> bool {
    session_timeline_slot().lock().is_ok_and(|mut tl| {
        tl.collapsed = !tl.collapsed;
        tl.collapsed
    })
}

/// Whether the last turn recorded any tool calls to display in the timeline.
pub fn has_session_entries() -> bool {
    session_timeline_slot()
        .lock()
        .is_ok_and(|tl| !tl.groups.is_empty())
}

/// Render the session tool timeline as a rounded Ratatui card with Obsidian
/// surface tinting and right-aligned timing badges.
pub fn session_timeline_card_lines(width: usize, theme: Theme, styled: bool) -> Vec<String> {
    session_timeline_slot().lock().map_or_else(
        |_| Vec::new(),
        |tl| tl.render_card_lines(width, theme, styled),
    )
}

/// One completed tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEntry {
    pub name: String,
    pub detail: String,
    pub note: Option<String>,
    pub failed: bool,
    pub elapsed_ms: u64,
}

/// Calls that ran together.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BatchGroup {
    id: u64,
    entries: Vec<TimelineEntry>,
    wall_elapsed_ms: u64,
    parallel: bool,
}

impl BatchGroup {
    fn failed(&self) -> bool {
        self.entries.iter().any(|entry| entry.failed)
    }
}

#[derive(Clone, Debug)]
struct ToolTimeline {
    groups: Vec<BatchGroup>,
    collapsed: bool,
}

impl ToolTimeline {
    fn new() -> Self {
        Self {
            groups: Vec::new(),
            collapsed: true,
        }
    }

    fn push_entry(
        &mut self,
        batch_id: u64,
        entry: TimelineEntry,
        wall_elapsed_ms: u64,
        parallel: bool,
    ) {
        if let Some(group) = self.groups.iter_mut().find(|g| g.id == batch_id) {
            group.wall_elapsed_ms = group.wall_elapsed_ms.max(wall_elapsed_ms);
            group.parallel = true;
            group.entries.push(entry);
        } else {
            self.groups.push(BatchGroup {
                id: batch_id,
                entries: vec![entry],
                wall_elapsed_ms,
                parallel,
            });
        }
    }

    /// The list without a frame, for a terminal too narrow for a card.
    fn render_lines(&self, width: usize) -> Vec<String> {
        if self.groups.is_empty() {
            return Vec::new();
        }
        if self.collapsed {
            let ms = self.groups.iter().map(|group| group.wall_elapsed_ms).sum();
            let parallel = matches!(self.groups.as_slice(), [group] if group.parallel);
            let entries = self.groups.iter().flat_map(|group| &group.entries);
            let line = summary_line(entries, ms, parallel, "[^O expand]");
            return vec![ellipsize(&line, width)];
        }
        let mut lines = Vec::new();
        for group in &self.groups {
            let line = summary_line(
                group.entries.iter(),
                group.wall_elapsed_ms,
                group.parallel,
                "[^O collapse]",
            );
            lines.push(ellipsize(&line, width));
            for (index, entry) in group.entries.iter().enumerate() {
                let row = EntryRow::fit(entry, width.saturating_sub(7));
                let gap = if row.label.is_empty() { "" } else { "  " };
                lines.push(format!(
                    "    {} {}{}{gap}{}",
                    branch(index, group.entries.len()),
                    row.label,
                    row.detail,
                    row.timing
                ));
            }
        }
        lines
    }

    fn render_card_lines(&self, width: usize, theme: Theme, styled: bool) -> Vec<String> {
        if self.groups.is_empty() {
            return Vec::new();
        }
        if width < MIN_CARD_WIDTH {
            return self.render_lines(width);
        }
        let surfaces = CardSurfaces::for_theme(theme);
        let bg = Some(surfaces.card_bg);
        let color = |color| to_ratatui_color(color, theme.depth);
        let success_c = color(theme.palette.success);
        let danger_c = color(theme.palette.danger);
        let title_c = color(theme.palette.title);
        let accent_c = color(theme.palette.accent);
        let muted_c = color(theme.palette.muted);
        let span = |text: String, fg, bold| styled_span(text, fg, bg, bold, styled);

        let count: usize = self.groups.iter().map(|group| group.entries.len()).sum();
        let total_ms: u64 = self.groups.iter().map(|g| g.wall_elapsed_ms).sum();
        let parallel = matches!(self.groups.as_slice(), [group] if group.parallel);
        let any_failed = self.groups.iter().any(BatchGroup::failed);
        let mark = |failed| {
            if failed {
                ("!", danger_c)
            } else {
                ("✓", success_c)
            }
        };

        let card_w = width.min(120);
        let inner_w = card_w - 2;
        let (icon, icon_color) = mark(any_failed);
        let title_left = Line::from(vec![
            span(format!(" {icon} "), icon_color, true),
            span(format!("{} completed ", tools(count)), title_c, true),
            span(
                format!("({}{}) ", format_ms(total_ms), mode(parallel, count)),
                muted_c,
                false,
            ),
        ]);
        let toggle = if self.collapsed {
            " ▸ [^O expand] "
        } else {
            " ▾ [^O collapse] "
        };
        let toggle = if title_left.width() + toggle.width() <= inner_w {
            toggle
        } else {
            " [^O] "
        };
        let title_right = Line::from(vec![span(toggle.into(), accent_c, false)]);

        let entry_line = |entry: &TimelineEntry, branch: &str| {
            // The branch takes four cells, and one stays free at the right edge.
            let room = inner_w - 5;
            let row = EntryRow::fit(entry, room);
            let used = row.label.width() + row.detail.width() + row.timing.width();
            Line::from(vec![
                span(format!(" {branch} "), muted_c, false),
                span(row.label, title_c, false),
                span(row.detail, accent_c, false),
                span(" ".repeat(room.saturating_sub(used)), muted_c, false),
                span(row.timing, mark(entry.failed).1, false),
            ])
        };

        let mut body = Vec::new();
        if self.collapsed {
            let latest = self.groups.last().and_then(|group| group.entries.last());
            body.extend(latest.map(|entry| entry_line(entry, "└─")));
        } else {
            for group in &self.groups {
                let count = group.entries.len();
                // With one batch the header already says all of this.
                if self.groups.len() > 1 {
                    let (icon, icon_color) = mark(group.failed());
                    body.push(Line::from(vec![
                        span(format!(" {icon} "), icon_color, true),
                        span(format!("{} ", tools(count)), title_c, false),
                        span(
                            format!(
                                "({}{})",
                                format_ms(group.wall_elapsed_ms),
                                mode(group.parallel, count)
                            ),
                            muted_c,
                            false,
                        ),
                    ]));
                }
                for (index, entry) in group.entries.iter().enumerate() {
                    body.push(entry_line(entry, branch(index, count)));
                }
            }
        }

        let border = if any_failed {
            danger_c
        } else if self.collapsed {
            surfaces.border_subtle
        } else {
            surfaces.border_accent
        };
        render_card(
            title_left,
            Some(title_right),
            body,
            card_w,
            border,
            bg,
            CardEffect::None,
            styled,
        )
    }
}

/// The text of one call's row. The time and the `failed` mark always fit; the
/// detail gives way to them.
struct EntryRow {
    label: String,
    detail: String,
    timing: String,
}

impl EntryRow {
    fn fit(entry: &TimelineEntry, width: usize) -> Self {
        let failed = if entry.failed { "failed · " } else { "" };
        let timing = format!("{failed}{}", format_ms(entry.elapsed_ms));
        let room = width.saturating_sub(timing.width() + 2);
        let label = ellipsize(&tool_label(&entry.name), room);
        let room = room.saturating_sub(label.width());
        // A command can span lines; its row cannot.
        let text = safe(&entry.detail);
        let mut detail = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !detail.is_empty() {
            detail.insert(0, ' ');
        }
        if let Some(note) = entry.note.as_deref().and_then(|note| note.lines().next())
            && !note.is_empty()
            && note.len() <= 32
        {
            let note = format!(" ({})", safe(note));
            if detail.width() + note.width() <= room {
                detail.push_str(&note);
            }
        }
        Self {
            detail: ellipsize(&detail, room),
            label,
            timing,
        }
    }
}

fn branch(index: usize, count: usize) -> &'static str {
    if index + 1 == count {
        "└─"
    } else {
        "├─"
    }
}

fn tools(count: usize) -> String {
    format!("{count} {}", if count == 1 { "tool" } else { "tools" })
}

fn mode(parallel: bool, count: usize) -> &'static str {
    if parallel && count > 1 {
        " · parallel"
    } else {
        ""
    }
}

fn summary_line<'a>(
    entries: impl Iterator<Item = &'a TimelineEntry> + Clone,
    elapsed_ms: u64,
    parallel: bool,
    toggle: &str,
) -> String {
    let count = entries.clone().count();
    let icon = if entries.clone().any(|entry| entry.failed) {
        "!"
    } else {
        "✓"
    };
    format!(
        "  {icon} {} completed ({}{}) {toggle}",
        tools(count),
        format_ms(elapsed_ms),
        mode(parallel, count)
    )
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

    fn entry(name: &str, detail: &str, failed: bool) -> TimelineEntry {
        TimelineEntry {
            name: name.into(),
            detail: detail.into(),
            note: Some("10 lines".into()),
            failed,
            elapsed_ms: 24,
        }
    }

    #[test]
    fn a_turn_takes_one_line_until_it_is_expanded() {
        let mut tl = ToolTimeline::new();
        assert!(tl.render_lines(80).is_empty());
        tl.push_entry(1, entry("read_file", "src/auth.rs", false), 400, true);
        tl.push_entry(1, entry("read_file", "src/exec.rs", false), 420, false);
        assert_eq!(
            tl.render_lines(80),
            ["  ✓ 2 tools completed (420ms · parallel) [^O expand]"]
        );
        tl.push_entry(2, entry("shell", "cargo test\x1b[2J", true), 1_580, false);
        assert_eq!(
            tl.render_lines(80),
            ["  ! 3 tools completed (2.00s) [^O expand]"]
        );

        tl.collapsed = false;
        assert_eq!(
            tl.render_lines(80),
            [
                "  ✓ 2 tools completed (420ms · parallel) [^O collapse]",
                "    ├─ Read file src/auth.rs (10 lines)  24ms",
                "    └─ Read file src/exec.rs (10 lines)  24ms",
                "  ! 1 tool completed (1.58s) [^O collapse]",
                "    └─ Run command cargo test (10 lines)  failed · 24ms",
            ]
        );
    }

    #[test]
    fn a_card_names_its_batches_and_never_cuts_a_time() {
        let mut tl = ToolTimeline::new();
        let card = |tl: &ToolTimeline, width| {
            let lines = tl.render_card_lines(width, Theme::dark_truecolor(), false);
            assert!(lines.iter().all(|line| line.width() <= width), "{lines:?}");
            lines.join("\n")
        };
        tl.push_entry(1, entry("read_file", "src/auth.rs", false), 400, true);
        tl.push_entry(1, entry("read_file", "src/exec.rs", false), 420, false);
        let long = "cargo test\n --workspace ".repeat(12);
        tl.push_entry(2, entry("shell", &long, true), 1_580, false);

        let collapsed = card(&tl, 76);
        assert_eq!(collapsed.lines().count(), 3);
        assert!(collapsed.contains("! 3 tools completed (2.00s)"));
        assert!(collapsed.contains("…") && collapsed.contains("failed · 24ms │"));

        tl.collapsed = false;
        let expanded = card(&tl, 76);
        assert!(expanded.contains("✓ 2 tools (420ms · parallel)"));
        assert!(expanded.contains("! 1 tool (1.58s)"));
        assert!(expanded.contains("Read file src/auth.rs (10 lines)"));
        assert!(expanded.contains("failed · 24ms │"), "{expanded}");

        for width in [20, 31, 32, 44] {
            assert!(card(&tl, width).contains("failed · 24ms"));
        }
    }
}
