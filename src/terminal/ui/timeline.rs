//! The tools a turn ran, listed under the composer: a rounded Ratatui card
//! that collapses to one compact header line, or expands with `Ctrl+O` into a
//! tree of each batch.
use super::fx::{CardEffect, CardSurfaces, render_card, styled_span, to_ratatui_color};
use super::theme::Theme;
use super::{renderer::tool_label, safe};
use ratatui::text::Line;
use std::sync::{Mutex, OnceLock};
use unicode_width::UnicodeWidthStr;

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

/// The lines to show, newest last.
pub fn session_timeline_lines() -> Vec<String> {
    session_timeline_slot()
        .lock()
        .map_or_else(|_| Vec::new(), |tl| tl.render_lines())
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

    fn render_lines(&self) -> Vec<String> {
        if self.groups.is_empty() {
            return Vec::new();
        }
        if self.collapsed {
            let ms = self.groups.iter().map(|group| group.wall_elapsed_ms).sum();
            let parallel = matches!(self.groups.as_slice(), [group] if group.parallel);
            let entries = self.groups.iter().flat_map(|group| &group.entries);
            return vec![summary_line(entries, ms, parallel, "[^O expand]")];
        }
        let mut lines = Vec::new();
        for group in &self.groups {
            lines.push(summary_line(
                group.entries.iter(),
                group.wall_elapsed_ms,
                group.parallel,
                "[^O collapse]",
            ));
            for (index, entry) in group.entries.iter().enumerate() {
                let branch = if index + 1 == group.entries.len() {
                    "└─"
                } else {
                    "├─"
                };
                lines.push(format!("    {branch} {}", entry_line(entry)));
            }
        }
        lines
    }

    fn render_card_lines(&self, width: usize, theme: Theme, styled: bool) -> Vec<String> {
        if self.groups.is_empty() {
            return Vec::new();
        }
        let surfaces = CardSurfaces::for_theme(theme);
        let bg = Some(surfaces.card_bg);
        let success_c = to_ratatui_color(theme.palette.success, theme.depth);
        let danger_c = to_ratatui_color(theme.palette.danger, theme.depth);
        let title_c = to_ratatui_color(theme.palette.title, theme.depth);
        let accent_c = to_ratatui_color(theme.palette.accent, theme.depth);
        let muted_c = to_ratatui_color(theme.palette.muted, theme.depth);

        let all_entries: Vec<&TimelineEntry> =
            self.groups.iter().flat_map(|g| g.entries.iter()).collect();
        let total_ms: u64 = self.groups.iter().map(|g| g.wall_elapsed_ms).sum();
        let parallel = matches!(self.groups.as_slice(), [group] if group.parallel);
        let any_failed = all_entries.iter().any(|e| e.failed);
        let count = all_entries.len();
        let noun = if count == 1 { "tool" } else { "tools" };
        let mode = if parallel && count > 1 {
            " · parallel"
        } else {
            ""
        };
        let icon = if any_failed { "!" } else { "✓" };
        let icon_color = if any_failed { danger_c } else { success_c };

        let title_left = Line::from(vec![
            styled_span(format!(" {icon} "), icon_color, bg, true, styled),
            styled_span(
                format!("{count} {noun} completed "),
                title_c,
                bg,
                true,
                styled,
            ),
            styled_span(
                format!("({}{mode}) ", format_ms(total_ms)),
                muted_c,
                bg,
                false,
                styled,
            ),
        ]);
        let toggle = if self.collapsed {
            " ▸ [^O expand] "
        } else {
            " ▾ [^O collapse] "
        };
        let title_right = Line::from(vec![styled_span(toggle, accent_c, bg, false, styled)]);

        let card_w = width.clamp(28, 120);
        let inner_w = card_w.saturating_sub(4).max(16);

        if self.collapsed {
            // Compact 1-row rounded card showing the latest batch preview inside.
            let latest = all_entries
                .last()
                .map(|e| entry_line(e))
                .unwrap_or_default();
            let preview = Line::from(vec![
                styled_span(" └─ ", muted_c, bg, false, styled),
                styled_span(latest, muted_c, bg, false, styled),
            ]);
            return render_card(
                title_left,
                Some(title_right),
                vec![preview],
                card_w,
                if any_failed {
                    danger_c
                } else {
                    surfaces.border_subtle
                },
                bg,
                CardEffect::None,
                styled,
            );
        }

        let mut body = Vec::new();
        for (idx, entry) in all_entries.iter().enumerate() {
            let branch = if idx + 1 == all_entries.len() {
                "└─"
            } else {
                "├─"
            };
            let label = tool_label(&entry.name);
            let detail = safe(&entry.detail);
            let timing = format!(
                "{}{}",
                if entry.failed { "failed · " } else { "" },
                format_ms(entry.elapsed_ms)
            );
            let left_len = 4 + label.width() + usize::from(!detail.is_empty()) + detail.width();
            let pad = inner_w.saturating_sub(left_len + timing.width()).max(2);
            let timing_c = if entry.failed { danger_c } else { success_c };
            let mut spans = vec![
                styled_span(format!(" {branch} "), muted_c, bg, false, styled),
                styled_span(label, title_c, bg, false, styled),
            ];
            if !detail.is_empty() {
                spans.push(styled_span(
                    format!(" {detail}"),
                    accent_c,
                    bg,
                    false,
                    styled,
                ));
            }
            spans.push(styled_span(" ".repeat(pad), muted_c, bg, false, styled));
            spans.push(styled_span(timing, timing_c, bg, false, styled));
            body.push(Line::from(spans));
        }

        render_card(
            title_left,
            Some(title_right),
            body,
            card_w,
            if any_failed {
                danger_c
            } else {
                surfaces.border_accent
            },
            bg,
            CardEffect::SweepReveal { elapsed_ms: 260 },
            styled,
        )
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
    let noun = if count == 1 { "tool" } else { "tools" };
    let mode = if parallel && count > 1 {
        " · parallel"
    } else {
        ""
    };
    format!(
        "  {icon} {count} {noun} completed ({}{mode}) {toggle}",
        format_ms(elapsed_ms)
    )
}

fn entry_line(entry: &TimelineEntry) -> String {
    let mut line = tool_label(&entry.name);
    if !entry.detail.is_empty() {
        line.push(' ');
        line.push_str(&safe(&entry.detail));
    }
    if let Some(note) = entry.note.as_deref().and_then(|note| note.lines().next())
        && !note.is_empty()
        && note.len() <= 32
    {
        line.push_str(&format!(" ({})", safe(note)));
    }
    let failed = if entry.failed { "failed · " } else { "" };
    line.push_str(&format!("  {failed}{}", format_ms(entry.elapsed_ms)));
    line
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
        assert!(tl.render_lines().is_empty());
        tl.push_entry(1, entry("read_file", "src/auth.rs", false), 400, true);
        tl.push_entry(1, entry("read_file", "src/exec.rs", false), 420, false);
        assert_eq!(
            tl.render_lines(),
            ["  ✓ 2 tools completed (420ms · parallel) [^O expand]"]
        );
        tl.push_entry(2, entry("shell", "cargo test\x1b[2J", true), 1_580, false);
        assert_eq!(
            tl.render_lines(),
            ["  ! 3 tools completed (2.00s) [^O expand]"]
        );

        tl.collapsed = false;
        assert_eq!(
            tl.render_lines(),
            [
                "  ✓ 2 tools completed (420ms · parallel) [^O collapse]",
                "    ├─ Read file src/auth.rs (10 lines)  24ms",
                "    └─ Read file src/exec.rs (10 lines)  24ms",
                "  ! 1 tool completed (1.58s) [^O collapse]",
                "    └─ Run command cargo test (10 lines)  failed · 24ms",
            ]
        );
    }
}
