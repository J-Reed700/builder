//! The tools a turn ran, one row each, listed under the prompt while `Ctrl+O`
//! has them shown. The transcript groups reads; here each has its own row.
use super::theme::Theme;
use super::{renderer::tool_label, safe};
use crate::terminal::input::layout::ellipsize;
use std::sync::{Mutex, OnceLock};
use unicode_width::UnicodeWidthStr;

/// The label column, as in the transcript.
const LABEL_WIDTH: usize = 8;

static SESSION_TIMELINE: OnceLock<Mutex<ToolTimeline>> = OnceLock::new();

fn session_timeline_slot() -> &'static Mutex<ToolTimeline> {
    SESSION_TIMELINE.get_or_init(Mutex::default)
}

/// Record a completed tool of the current turn.
pub fn record_session_entry(entry: TimelineEntry) {
    if let Ok(mut timeline) = session_timeline_slot().lock() {
        timeline.entries.push(entry);
    }
}

/// Forget the tools of the last turn. Whether the list is shown stays.
pub fn clear_session_timeline() {
    if let Ok(mut timeline) = session_timeline_slot().lock() {
        timeline.entries.clear();
    }
}

/// Show or hide the list (`Ctrl+O`): how many tools it now shows, `None` once
/// hidden.
pub fn toggle_session_list() -> Option<usize> {
    let mut timeline = session_timeline_slot().lock().ok()?;
    timeline.shown = !timeline.shown;
    timeline.shown.then_some(timeline.entries.len())
}

/// The list as it goes under the prompt; nothing while it is hidden.
pub fn session_timeline_lines(width: usize, theme: Theme, styled: bool) -> Vec<String> {
    session_timeline_slot().lock().map_or_else(
        |_| Vec::new(),
        |timeline| timeline.lines(width, theme, styled),
    )
}

/// One completed tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEntry {
    pub name: String,
    pub detail: String,
    pub failed: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Default)]
struct ToolTimeline {
    entries: Vec<TimelineEntry>,
    shown: bool,
}

impl ToolTimeline {
    fn lines(&self, width: usize, theme: Theme, styled: bool) -> Vec<String> {
        if !self.shown || self.entries.is_empty() {
            return Vec::new();
        }
        let title = format!(
            "    {}  {}",
            theme.title_styled("Tools", styled),
            theme.muted_styled(&format!("{} in the last turn", self.entries.len()), styled)
        );
        std::iter::once(title)
            .chain(
                self.entries
                    .iter()
                    .map(|entry| row(entry, width, theme, styled)),
            )
            .collect()
    }
}

/// The time always fits; the detail gives way to it.
fn row(entry: &TimelineEntry, width: usize, theme: Theme, styled: bool) -> String {
    let mark = if entry.failed {
        theme.warning_styled("!", styled)
    } else {
        theme.muted_styled("✓", styled)
    };
    let time = format_ms(entry.elapsed_ms);
    let label = ellipsize(&tool_label(&entry.name), 20);
    let label = format!("{label:LABEL_WIDTH$}");
    let label = if label.ends_with(' ') {
        label
    } else {
        label + " "
    };
    let room = width.saturating_sub(4 + label.width() + time.width() + 2);
    // A command can span lines; its row cannot.
    let detail = safe(&entry.detail);
    let detail = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let detail = ellipsize(&detail, room);
    format!(
        "  {mark} {label}{}{}{}",
        theme.muted_styled(&detail, styled),
        " ".repeat((room + 2).saturating_sub(detail.width())),
        theme.muted_styled(&time, styled)
    )
}

fn format_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, detail: &str, failed: bool, elapsed_ms: u64) -> TimelineEntry {
        TimelineEntry {
            name: name.into(),
            detail: detail.into(),
            failed,
            elapsed_ms,
        }
    }

    #[test]
    fn the_list_shows_only_when_asked_for_and_never_cuts_a_time() {
        let mut timeline = ToolTimeline {
            entries: vec![
                entry("read_file", "src/auth.rs", false, 24),
                entry("shell", "cargo test\x1b[2J\n --workspace", true, 1_580),
            ],
            shown: false,
        };
        let lines =
            |timeline: &ToolTimeline, width| timeline.lines(width, Theme::dark_truecolor(), false);
        assert!(lines(&timeline, 48).is_empty());
        timeline.shown = true;
        assert_eq!(
            lines(&timeline, 48),
            [
                "    Tools  2 in the last turn",
                "  ✓ Read    src/auth.rs                     24ms",
                "  ! Run     cargo test --workspace          1.6s",
            ]
        );
        assert!(lines(&timeline, 24)[2].ends_with("1.6s"));
    }
}
