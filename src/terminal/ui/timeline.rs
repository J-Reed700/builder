//! The tools a turn ran. The footer counts them, and `Ctrl+O` opens the list
//! above the composer.
use super::dock_list::{DockList, ListRow};
use super::format::tool_label;
use super::safe;
use super::theme::Theme;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicU64, Ordering},
};

/// The most rows of calls an open list shows: the last ones.
const MAX_ROWS: usize = 8;

static SESSION_TIMELINE: OnceLock<Mutex<ToolTimeline>> = OnceLock::new();
static TIMELINE_VERSION: AtomicU64 = AtomicU64::new(0);

fn bump_timeline_version() {
    TIMELINE_VERSION.fetch_add(1, Ordering::Relaxed);
}

/// Monotonic revision counter bumped whenever session timeline entries or
/// collapse state change, letting the render loop avoid redundant lock+rebuild.
pub fn session_version() -> u64 {
    TIMELINE_VERSION.load(Ordering::Relaxed)
}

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
        bump_timeline_version();
    }
}

/// Forget the tools of the last turn. Whether the list is expanded stays.
pub fn clear_session_timeline() {
    if let Ok(mut tl) = session_timeline_slot().lock() {
        tl.groups.clear();
        bump_timeline_version();
    }
}

/// Expand or collapse the list (`Ctrl+O`); whether it is collapsed now.
pub fn toggle_session_collapsed() -> bool {
    session_timeline_slot().lock().is_ok_and(|mut tl| {
        tl.collapsed = !tl.collapsed;
        bump_timeline_version();
        tl.collapsed
    })
}

/// Whether the last turn recorded any tool calls to display in the timeline.
pub fn has_session_entries() -> bool {
    session_timeline_slot()
        .lock()
        .is_ok_and(|tl| !tl.groups.is_empty())
}

/// The open list, or nothing while it is closed or empty.
pub fn session_timeline_lines(width: usize, theme: Theme, styled: bool) -> Vec<String> {
    let list = DockList {
        width,
        theme,
        styled,
    };
    session_timeline_slot()
        .lock()
        .map_or_else(|_| Vec::new(), |tl| tl.render_lines(list))
}

/// What the footer says about the tools of the last turn: `3 tools`.
pub fn session_timeline_label() -> String {
    session_timeline_slot()
        .lock()
        .map_or_else(|_| String::new(), |tl| tl.label())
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

    fn count(&self) -> usize {
        self.groups.iter().map(|group| group.entries.len()).sum()
    }

    fn failed(&self) -> usize {
        let entries = self.groups.iter().flat_map(|group| &group.entries);
        entries.filter(|entry| entry.failed).count()
    }

    fn label(&self) -> String {
        match (self.count(), self.failed()) {
            (0, _) => String::new(),
            (count, 0) => tools(count),
            (count, failed) => format!("{} · {failed} failed", tools(count)),
        }
    }

    fn render_lines(&self, list: DockList) -> Vec<String> {
        if self.collapsed || self.groups.is_empty() {
            return Vec::new();
        }
        let count = self.count();
        let failed = self.failed();
        let elapsed = self.groups.iter().map(|group| group.wall_elapsed_ms).sum();
        let mut summary = vec![format!("{} completed", count - failed)];
        if failed > 0 {
            summary.push(format!("{failed} failed"));
        }
        summary.push(format_ms(elapsed));
        if matches!(self.groups.as_slice(), [group] if group.parallel && count > 1) {
            summary.push("parallel".to_owned());
        }
        let mut lines = vec![list.header("Tools", &summary.join(" · "), "^O hide")];

        let hidden = if count > MAX_ROWS {
            count - (MAX_ROWS - 1)
        } else {
            0
        };
        if hidden > 0 {
            lines.push(list.note(&format!("… {hidden} earlier")));
        }
        let entries = self.groups.iter().flat_map(|group| &group.entries);
        lines.extend(entries.skip(hidden).map(|entry| entry_row(entry, list)));
        lines
    }
}

fn entry_row(entry: &TimelineEntry, list: DockList) -> String {
    let palette = list.theme.palette;
    let (mark, mark_color, failed) = if entry.failed {
        ("!", palette.danger, "failed · ")
    } else {
        ("✓", palette.success, "")
    };
    // A command can span lines; its row cannot.
    let detail = safe(&entry.detail);
    let mut detail = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(note) = entry.note.as_deref().and_then(|note| note.lines().next())
        && !note.is_empty()
        && note.len() <= 32
    {
        if !detail.is_empty() {
            detail.push_str(" · ");
        }
        detail.push_str(&safe(note));
    }
    list.row(&ListRow {
        selected: false,
        mark,
        mark_color,
        title: &tool_label(&entry.name),
        detail: &detail,
        time: &format!("{failed}{}", format_ms(entry.elapsed_ms)),
    })
}

fn tools(count: usize) -> String {
    format!("{count} {}", if count == 1 { "tool" } else { "tools" })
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

    fn list(width: usize) -> DockList {
        DockList {
            width,
            theme: Theme::dark_truecolor(),
            styled: false,
        }
    }

    #[test]
    fn the_footer_counts_tools_and_the_list_opens_on_demand() {
        let mut tl = ToolTimeline::new();
        assert_eq!(tl.label(), "");
        tl.push_entry(1, entry("read_file", "src/auth.rs", false), 400, true);
        assert_eq!(tl.label(), "1 tool");
        tl.push_entry(1, entry("read_file", "src/exec.rs", false), 420, false);
        assert!(tl.render_lines(list(80)).is_empty());

        tl.collapsed = false;
        let lines = tl.render_lines(list(80));
        assert!(lines[0].starts_with("  Tools  2 completed · 420ms · parallel  "));
        assert!(lines[1].starts_with("  ✓ Read file  src/auth.rs · 10 lines  "));
        assert_eq!(lines.len(), 3);

        tl.push_entry(2, entry("shell", "cargo test\x1b[2J", true), 1_580, false);
        assert_eq!(tl.label(), "3 tools · 1 failed");
        let lines = tl.render_lines(list(80));
        assert!(
            lines[0].contains("2 completed · 1 failed · 2.00s"),
            "{lines:?}"
        );
        assert!(
            lines[3].starts_with("  ! Run command  cargo test"),
            "{lines:?}"
        );
    }

    #[test]
    fn a_long_list_keeps_the_last_calls_and_never_cuts_a_time() {
        let mut tl = ToolTimeline::new();
        tl.collapsed = false;
        for call in 0..12 {
            tl.push_entry(
                1,
                entry("read_file", &format!("f{call}.rs"), false),
                9,
                true,
            );
        }
        let long = "cargo test\n --workspace ".repeat(12);
        tl.push_entry(2, entry("shell", &long, true), 1_580, false);
        for width in [32, 44, 76] {
            let lines = tl.render_lines(list(width));
            assert_eq!(lines.len(), MAX_ROWS + 1);
            assert!(lines[1].contains("… 6 earlier"), "{lines:?}");
            assert!(
                lines.last().unwrap().ends_with("failed · 24ms"),
                "{lines:?}"
            );
            assert!(lines.iter().all(|line| line.chars().count() <= width));
        }
    }
}
