//! Pure, I/O-free state model and [`AgentEvent`] reducer for the full-screen
//! Ratatui workspace. Every UI region (top bar, transcript, sidebar, pinned
//! composer, and floating modals) reads from [`TuiState`].

use super::render::{cache::RenderCache, transcript::TranscriptView};
use crate::terminal::input::layout::wrap;
pub use crate::terminal::ui::format::{DiffCardLine, DiffLineKind, format_duration};
use crate::terminal::ui::{
    compact_count,
    format::{is_read_only_tool, parse_tool_note, tool_label},
    safe,
    stream::StreamBuffer,
    subagent_dock,
    theme::{self, Theme},
    timeline,
    viewport::ViewportFrame,
};
use builder_app::agent::{AgentEvent, ApprovalMode, SubagentActivity};
use builder_core::domain::{context::ContextAccounting, todo::List as TodoList};
use builder_provider::{Activity, Event as ModelEvent};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Rolling history cap for `tok/s` sparkline samples in the Telemetry HUD.
const MAX_TPS_HISTORY: usize = 16;
/// Toast visibility duration (e.g. copy-on-select `"✓ Copied N chars"`).
const TOAST_TTL: Duration = Duration::from_millis(2200);

/// Maximum characters kept in the live single-line thinking preview.
const THINKING_PREVIEW_CAP: usize = 200;
/// How long an answer may pause before the pause is worth telling.
const QUIET_SECS: f64 = 3.0;
/// Minimum context share freed before emitting a trim notice.
const MIN_TRIM_PERCENT: usize = 5;

/// Semantic tone for system notices and cards in the transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemTone {
    Info,
    Accent,
    Success,
    Warning,
    Danger,
}

/// Snapshot of session metadata displayed in the top chrome bar and Mission
/// Control sidebar.
#[derive(Clone, Debug, Default)]
pub struct SessionMeta {
    pub profile: String,
    pub model: String,
    pub effort: Option<String>,
    pub workspace: PathBuf,
    pub workspace_short: String,
    pub branch: Option<String>,
    pub session_id: String,
    pub approval: Option<ApprovalMode>,
    pub approval_label: String,
    pub plan_mode: bool,
    pub paused: bool,
    /// Canonical context accounting (single source of truth for header,
    /// sidebar, and compaction banners).
    pub context: Option<ContextAccounting>,
    pub context_used: usize,
    pub context_limit: Option<usize>,
    pub routing_summary: Vec<(String, String)>,
    pub review_panel: Vec<String>,
}

impl SessionMeta {
    /// Update canonical context accounting and keep legacy `context_used` /
    /// `context_limit` fields synchronized on the same occupancy scale.
    pub fn set_context(&mut self, accounting: ContextAccounting) {
        self.context = Some(accounting);
        self.context_used = accounting.budget_used();
        self.context_limit = Some(accounting.window);
    }
}

/// Live progress indicator shown above the composer during an active turn.
#[derive(Clone, Debug)]
pub struct WorkingBanner {
    pub label: String,
    pub detail: Option<String>,
    pub started_at: Instant,
    pub last_activity_at: Option<Instant>,
    pub tracks_activity: bool,
    pub progress_fraction: Option<f32>,
}

impl WorkingBanner {
    pub fn new(label: impl Into<String>, tracks_activity: bool) -> Self {
        Self {
            label: label.into(),
            detail: None,
            started_at: Instant::now(),
            last_activity_at: None,
            tracks_activity,
            progress_fraction: None,
        }
    }

    /// Whether the answer is late: nothing while it is coming in.
    pub fn activity_label(&self) -> Option<String> {
        if !self.tracks_activity {
            return None;
        }
        let Some(last) = self.last_activity_at else {
            return Some("waiting for response".to_owned());
        };
        let quiet = last.elapsed().as_secs_f64();
        (quiet >= QUIET_SECS).then(|| format!("no data for {}", format_duration(quiet)))
    }
}

/// A file modified by `edit_file`, `write_file`, `multi_edit`, or `apply_patch`
/// during the current session, shown in the Mission Control sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModifiedFile {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub edits: usize,
}

/// One completed non-grouped tool call card in an assistant turn.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCard {
    pub name: String,
    pub label: String,
    pub detail: String,
    pub added: Option<usize>,
    pub removed: Option<usize>,
    pub inline_note: Option<String>,
    pub diff_lines: Vec<DiffCardLine>,
    pub snippet_lines: Vec<String>,
    pub failed: bool,
    pub skipped: bool,
    pub elapsed_secs: f64,
}

/// One entry in a collapsed read-only inspection group.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadGroupItem {
    pub name: String,
    pub detail: String,
    pub elapsed_secs: f64,
    pub batch_id: u64,
}

/// Collapsible reasoning block captured during an assistant turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThinkingBlock {
    pub preview: String,
    pub duration_secs: f64,
    pub active: bool,
}

/// Turn-level token/speed telemetry printed in the assistant turn footer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnTelemetry {
    pub elapsed_secs: f64,
    pub thought_secs: f64,
    pub actions: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub tok_per_sec: Option<f64>,
}

/// Ordered segments inside one assistant response turn.
#[derive(Clone, Debug, PartialEq)]
pub enum AssistantSegment {
    Markdown(String),
    ReadGroup(Vec<ReadGroupItem>),
    Tool(ToolCard),
    Todos(TodoList),
    Notice {
        icon: String,
        tone: SystemTone,
        text: String,
    },
}

/// One segment in an assistant turn paired with its monotonic cache identity
/// and mutation revision.
#[derive(Clone, Debug, PartialEq)]
pub struct SegmentItem {
    pub id: u64,
    pub revision: u64,
    pub segment: AssistantSegment,
}

/// One complete (or in-flight) assistant turn in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct AssistantBlock {
    pub model: String,
    pub thinking: Option<ThinkingBlock>,
    pub segments: Vec<SegmentItem>,
    pub telemetry: Option<TurnTelemetry>,
    pub streaming: bool,
}

/// One top-level entry in the conversation transcript.
#[derive(Clone, Debug, PartialEq)]
pub enum TranscriptEntry {
    User {
        text: String,
    },
    Assistant(AssistantBlock),
    SystemCard {
        title: Option<String>,
        tone: SystemTone,
        lines: Vec<String>,
    },
}

/// Top-level transcript entry paired with its monotonic cache identity and
/// mutation revision.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptItem {
    pub id: u64,
    pub revision: u64,
    pub entry: TranscriptEntry,
}

/// A permission question over the dimmed canvas.
#[derive(Clone, Debug)]
pub struct ApprovalModalState {
    pub title: String,
    pub subtitle: Option<String>,
    /// Everything that is being approved; what does not fit is scrolled to.
    pub body_lines: Arc<Vec<String>>,
    /// The first body line shown.
    pub scroll: usize,
    pub choices: Vec<String>,
    pub hunk_status: Option<String>,
    pub prompt: String,
    pub typed: String,
    pub error_note: Option<String>,
}

impl ApprovalModalState {
    /// Rows that are always there: the title, the answer, the lower edge and
    /// the space around the body.
    pub const AROUND: usize = 5;

    /// Cells between the borders on a screen of `columns`.
    pub fn inner_width(columns: u16) -> usize {
        usize::from(modal_width(columns, 4, 42, 108).saturating_sub(2))
    }

    pub fn subtitle_rows(&self, inner: usize) -> Vec<String> {
        self.subtitle
            .as_deref()
            .map(|subtitle| wrap(&safe(subtitle), inner.saturating_sub(2)))
            .unwrap_or_default()
    }

    /// How many body lines fit on a screen of this size.
    pub fn visible_rows(&self, (columns, rows): (u16, u16)) -> usize {
        let around = Self::AROUND
            + self.subtitle_rows(Self::inner_width(columns)).len()
            + self.choices.len()
            + usize::from(self.hunk_status.is_some())
            + usize::from(self.error_note.is_some());
        fitting(
            self.body_lines.len(),
            usize::from(rows).saturating_sub(around),
        )
    }

    pub fn max_scroll(&self, screen: (u16, u16)) -> usize {
        self.body_lines.len() - self.visible_rows(screen)
    }
}

/// `ask_user`'s questions over the dimmed canvas.
#[derive(Clone, Debug)]
pub struct AskUserModalState {
    pub progress: Option<String>,
    pub question: String,
    pub options: Vec<String>,
    pub allow_other: bool,
    pub selected_idx: usize,
    /// The first row shown, or `None` to keep the selected option in view.
    pub scroll: Option<usize>,
    pub hint: String,
    pub typed: String,
    pub custom_prompt: Option<String>,
    pub error_note: Option<String>,
}

/// One row of a question: its text, and the option it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskRow {
    pub text: String,
    /// `options.len()` for the answer of one's own.
    pub option: Option<usize>,
    /// Whether the option starts here.
    pub first: bool,
}

impl AskUserModalState {
    /// Rows that are always there: the title, the answer, the lower edge and
    /// the space around the question.
    pub const AROUND: usize = 5;

    pub fn inner_width(columns: u16) -> usize {
        usize::from(modal_width(columns, 6, 40, 86).saturating_sub(2))
    }

    /// The question and its options, all of them, wrapped.
    pub fn rows(&self, inner: usize) -> Vec<AskRow> {
        let row = |text, option, first| AskRow {
            text,
            option,
            first,
        };
        let mut rows: Vec<AskRow> = wrap(&safe(&self.question), inner.saturating_sub(2))
            .into_iter()
            .map(|text| row(text, None, false))
            .collect();
        rows.push(row(String::new(), None, false));
        let other = self
            .allow_other
            .then_some("Other (enter custom answer)".to_owned());
        for (at, option) in self.options.iter().cloned().chain(other).enumerate() {
            let lines = wrap(&safe(&option), inner.saturating_sub(8));
            for (line, text) in lines.into_iter().enumerate() {
                rows.push(row(text, Some(at), line == 0));
            }
        }
        rows
    }

    /// The first row shown and how many, of `rows`.
    pub fn window(&self, rows: &[AskRow], height: u16) -> (usize, usize) {
        let around = Self::AROUND + usize::from(self.error_note.is_some());
        let visible = fitting(rows.len(), usize::from(height).saturating_sub(around + 2));
        let last = rows.len() - visible;
        let start = self.scroll.unwrap_or_else(|| {
            let selected = |row: &AskRow| row.option == Some(self.selected_idx);
            let from = rows.iter().position(selected).unwrap_or(0);
            let to = rows.iter().rposition(selected).unwrap_or(0) + 1;
            // As little of the way down as shows all of it.
            to.saturating_sub(visible).min(from)
        });
        (start.min(last), visible)
    }
}

fn modal_width(columns: u16, margin: u16, least: u16, most: u16) -> u16 {
    columns
        .saturating_sub(margin)
        .clamp(least, most)
        .min(columns)
}

/// How many of `lines` to show in `room`, which also holds the row that says
/// there are more.
fn fitting(lines: usize, room: usize) -> usize {
    if lines <= room {
        lines
    } else {
        room.saturating_sub(1).max(1).min(lines)
    }
}

/// Active floating modal layered above the workspace canvas.
#[derive(Clone, Debug)]
pub enum ModalState {
    Approval(ApprovalModalState),
    AskUser(AskUserModalState),
}

/// Consensus review finding mapped to a file/line for the Diff Heatmap gutter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewHeatMarker {
    pub path: String,
    pub line: Option<usize>,
    pub reviewers_flagged: usize,
    pub reviewers_total: usize,
    pub severity: String,
    pub summary: String,
}

/// Active mouse text selection across the workspace buffer (copy-on-select).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor: (u16, u16),
    pub focus: (u16, u16),
    pub active: bool,
}

impl TextSelection {
    /// Normalized `(start, end)` cell coordinates in reading order (`(row, col)`).
    pub fn ordered(self) -> ((u16, u16), (u16, u16)) {
        let a = (self.anchor.1, self.anchor.0);
        let b = (self.focus.1, self.focus.0);
        if a <= b {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    pub fn is_non_empty(self) -> bool {
        self.anchor != self.focus
    }
}

/// Active pointer drag operation under `?1002h` drag tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragKind {
    SidebarResize,
    Scrollbar,
    TextSelect,
}

/// Interactive clickable hit region computed during the latest frame layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickTarget {
    ToggleSidebar,
    TogglePalette,
    ToggleTools,
    ToggleAgents,
    JumpLatest,
    CycleTheme,
    SidebarDivider,
    Scrollbar,
    ToggleDiff(u64, u64),
    ToggleSplitDiff,
    SidebarFile(usize),
    PopupRow(usize),
    ModalOption(usize),
    ApprovalChoice(char),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HitRegion {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub target: ClickTarget,
}

impl HitRegion {
    pub fn contains(self, col: u16, row: u16) -> bool {
        col >= self.x
            && col < self.x.saturating_add(self.width)
            && row >= self.y
            && row < self.y.saturating_add(self.height)
    }
}

/// Turn-scoped ephemeral metrics tracked while [`AgentEvent`]s stream in.
struct ActiveTurn {
    started_at: Instant,
    stream_started_at: Option<Instant>,
    thinking_started_at: Option<Instant>,
    thought_secs: f64,
    tool_started_at: Option<Instant>,
    tool_batch_id: u64,
    running_tools: Vec<(String, String)>,
    subagent_live: BTreeMap<String, SubagentLive>,
    actions: usize,
    prompt_tokens: usize,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    last_tok_per_sec: Option<f64>,
    compacting: bool,
    retry_count: usize,
    retry_reason: Option<String>,
    pending_stream: StreamBuffer,
    pending_reads: Vec<ReadGroupItem>,
}

#[derive(Clone, Debug)]
struct SubagentLive {
    description: String,
    actions: usize,
    round: usize,
    reporting: bool,
    total_tokens: u64,
    activity: SubagentActivity,
}

impl Default for ActiveTurn {
    fn default() -> Self {
        Self {
            started_at: Instant::now(),
            stream_started_at: None,
            thinking_started_at: None,
            thought_secs: 0.0,
            tool_started_at: None,
            tool_batch_id: 0,
            running_tools: Vec::new(),
            subagent_live: BTreeMap::new(),
            actions: 0,
            prompt_tokens: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            last_tok_per_sec: None,
            compacting: false,
            retry_count: 0,
            retry_reason: None,
            pending_stream: StreamBuffer::default(),
            pending_reads: Vec::new(),
        }
    }
}

/// Complete state of the full-screen Ratatui workspace.
pub struct TuiState {
    pub meta: SessionMeta,
    pub transcript: Vec<TranscriptItem>,
    next_id: u64,
    pub todos: Option<TodoList>,
    pub modified_files: Vec<ModifiedFile>,
    pub last_telemetry: Option<TurnTelemetry>,
    pub working: Option<WorkingBanner>,
    pub composer: ViewportFrame,
    pub composer_active: bool,
    pub modal: Option<ModalState>,
    pub sidebar_open: bool,
    /// User-resizable sidebar column width (clamped 24..=64, default 36).
    pub sidebar_width: u16,
    /// Whether wide terminals (`>= 120` cols) render inline diffs side-by-side.
    pub split_diff: bool,
    /// Truncated inline diffs expanded in place, keyed by `(entry_id, segment_id)`.
    pub expanded_diffs: HashSet<(u64, u64)>,
    /// Multi-model `/review --panel` consensus heatmap findings keyed by normalized path.
    pub review_heatmap: HashMap<String, Vec<ReviewHeatMarker>>,
    pub heatmap_rev: u64,
    /// Rolling `tok/s` telemetry history for Unicode braille sparklines.
    pub tok_per_sec_history: VecDeque<f64>,
    /// Active mouse drag state (`?1002h`).
    pub drag: Option<DragKind>,
    /// Active text selection for copy-on-select (`OSC 52`).
    pub selection: Option<TextSelection>,
    /// Transient subtle toast (e.g. `"✓ Copied 48 chars"`).
    pub toast: Option<(String, Instant)>,
    /// Timestamp when the active modal or Command Palette opened (for 140ms reveal).
    pub modal_opened_at: Option<Instant>,
    /// Timestamp when the welcome view mounted (for 150ms coalesce reveal).
    pub welcome_started_at: Instant,
    /// Whether the most recent turn or tool finished with a failure (for `OSC 9;4`).
    pub last_turn_failed: bool,
    /// Latest rendered transcript rectangle (for mouse selection & scrollbar scrubbing).
    pub transcript_area: ratatui::layout::Rect,
    /// Lines scrolled upward from the bottom (`0` = auto-follow latest).
    pub scroll_from_bottom: usize,
    /// When a tall system card (`/status`, `/help`, `/history`) is pushed,
    /// align the viewport to its top row if the card exceeds the viewport height.
    pub snap_to_entry_top: Option<usize>,
    /// The transcript as the most recent frame showed it.
    pub last_view: TranscriptView,
    /// Transcript blocks rendered for earlier frames.
    pub rendered: RefCell<RenderCache>,
    pub started_at: Instant,
    pub tick: u64,
    pub hit_regions: Vec<HitRegion>,
    pub live_turn_input: String,
    pub live_turn_cursor: usize,
    active_turn: Option<ActiveTurn>,
    /// Where in the transcript each turn of the journal starts, by the
    /// sequence number of the message that started it.
    turn_starts: Vec<(i64, usize)>,
}

impl Default for TuiState {
    fn default() -> Self {
        Self::new(SessionMeta::default())
    }
}

impl TuiState {
    pub fn new(meta: SessionMeta) -> Self {
        let now = Instant::now();
        Self {
            meta,
            transcript: Vec::new(),
            next_id: 1,
            todos: None,
            modified_files: Vec::new(),
            last_telemetry: None,
            working: None,
            composer: ViewportFrame {
                is_empty: true,
                ..ViewportFrame::default()
            },
            composer_active: true,
            modal: None,
            sidebar_open: true,
            sidebar_width: super::render::grid::SIDEBAR_WIDTH,
            split_diff: true,
            expanded_diffs: HashSet::new(),
            review_heatmap: HashMap::new(),
            heatmap_rev: 0,
            tok_per_sec_history: VecDeque::with_capacity(MAX_TPS_HISTORY),
            drag: None,
            selection: None,
            toast: None,
            modal_opened_at: None,
            welcome_started_at: now,
            last_turn_failed: false,
            transcript_area: ratatui::layout::Rect::default(),
            scroll_from_bottom: 0,
            snap_to_entry_top: None,
            last_view: TranscriptView {
                height: 1,
                ..TranscriptView::default()
            },
            rendered: RefCell::default(),
            started_at: now,
            tick: 0,
            hit_regions: Vec::new(),
            live_turn_input: String::new(),
            live_turn_cursor: 0,
            active_turn: None,
            turn_starts: Vec::new(),
        }
    }

    pub fn theme(&self) -> Theme {
        theme::current()
    }

    /// Show a transient subtle toast in the footer/activity strip.
    pub fn set_toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now()));
    }

    /// Return the active toast text if it has not expired yet.
    pub fn active_toast(&self) -> Option<&str> {
        self.toast
            .as_ref()
            .filter(|(_, at)| at.elapsed() < TOAST_TTL)
            .map(|(text, _)| text.as_str())
    }

    /// Clear an expired toast, returning `true` if one just disappeared so the
    /// caller repaints once and then drops back to 0% idle CPU.
    pub fn expire_toast(&mut self) -> bool {
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= TOAST_TTL)
        {
            self.toast = None;
            true
        } else {
            false
        }
    }

    /// Toggle in-place expansion for a truncated inline diff block and bump its
    /// cache revision so only that block re-renders.
    pub fn toggle_diff_expanded(&mut self, entry_id: u64, seg_id: u64) {
        let key = (entry_id, seg_id);
        if !self.expanded_diffs.remove(&key) {
            self.expanded_diffs.insert(key);
        }
        for item in &mut self.transcript {
            if item.id == entry_id
                && let TranscriptEntry::Assistant(block) = &mut item.entry
                && let Some(seg) = block.segments.iter_mut().find(|s| s.id == seg_id)
            {
                seg.revision = seg.revision.wrapping_add(1);
                break;
            }
        }
    }

    /// Toggle side-by-side split vs unified inline diff mode.
    pub fn toggle_split_diff(&mut self) {
        self.split_diff = !self.split_diff;
    }

    /// Record multi-model `/review --panel` consensus heatmap findings.
    pub fn set_review_heatmap(&mut self, markers: Vec<ReviewHeatMarker>) {
        self.review_heatmap.clear();
        for marker in markers {
            let key = normalize_heatmap_path(&marker.path);
            self.review_heatmap.entry(key).or_default().push(marker);
        }
        self.heatmap_rev = self.heatmap_rev.wrapping_add(1);
    }

    /// Look up review consensus heatmap findings matching `raw_path`.
    pub fn heatmap_for_path(&self, raw_path: &str) -> Option<&[ReviewHeatMarker]> {
        if self.review_heatmap.is_empty() {
            return None;
        }
        let clean = raw_path
            .split_once(" · ")
            .map_or(raw_path, |(p, _)| p)
            .trim();
        let norm = normalize_heatmap_path(clean);
        if let Some(found) = self.review_heatmap.get(&norm) {
            return Some(found.as_slice());
        }
        self.review_heatmap
            .iter()
            .find(|(k, _)| norm.ends_with(k.as_str()) || k.ends_with(norm.as_str()))
            .map(|(_, v)| v.as_slice())
    }

    /// Record a `tok/s` sample into the rolling sparkline history.
    pub fn push_tok_per_sec(&mut self, tps: f64) {
        if !tps.is_finite() || tps <= 0.0 {
            return;
        }
        if self.tok_per_sec_history.len() >= MAX_TPS_HISTORY {
            self.tok_per_sec_history.pop_front();
        }
        self.tok_per_sec_history.push_back(tps);
    }

    /// Whether the active workspace currently needs a high-refresh animation
    /// frame (`16–33ms`). Returns `false` at quiet idle so idle CPU stays ~0%.
    pub fn needs_animation(&self) -> bool {
        if self.working.is_some() || self.active_turn.is_some() {
            return true;
        }
        if !self.composer.background_status.is_empty() {
            return true;
        }
        if self.toast.is_some() {
            return true;
        }
        if subagent_dock::has_active_entries() {
            return true;
        }
        if crate::terminal::ui::fx::reduced_motion() {
            return false;
        }
        if self
            .modal_opened_at
            .is_some_and(|at| at.elapsed() < Duration::from_millis(160))
        {
            return true;
        }
        if self.transcript.is_empty()
            && self.welcome_started_at.elapsed() < Duration::from_millis(170)
        {
            return true;
        }
        if matches!(self.modal, Some(ModalState::Approval(_))) || self.meta.plan_mode {
            return true;
        }
        false
    }

    /// Whether a paused turn waits for the person, and nothing else is running.
    pub fn is_paused(&self) -> bool {
        self.meta.paused && self.working.is_none() && self.active_turn.is_none()
    }

    /// When the turn that is running started.
    pub fn turn_started_at(&self) -> Option<Instant> {
        self.active_turn.as_ref().map(|turn| turn.started_at)
    }

    pub fn elapsed_ms(&self) -> u32 {
        (self.started_at.elapsed().as_millis() % u128::from(u32::MAX)) as u32
    }

    pub fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.snap_to_entry_top = None;
        let max_scroll = self
            .last_view
            .total_lines
            .saturating_sub(self.last_view.height);
        self.scroll_from_bottom = self
            .scroll_from_bottom
            .saturating_add(lines)
            .min(max_scroll);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.snap_to_entry_top = None;
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
    }

    /// How far up to stay once the transcript has `total` lines, so that what
    /// arrives below does not move the lines being read. Lines wrapped at
    /// another width do not compare.
    pub fn held_scroll(&self, total: usize, width: usize) -> usize {
        if self.scroll_from_bottom == 0 || width != self.last_view.width {
            return self.scroll_from_bottom;
        }
        (self.scroll_from_bottom + total)
            .saturating_sub(self.last_view.total_lines)
            .max(1)
    }

    pub fn scroll_to_bottom(&mut self) {
        self.snap_to_entry_top = None;
        self.scroll_from_bottom = 0;
    }

    pub fn clear_transcript(&mut self) {
        self.transcript.clear();
        self.turn_starts.clear();
        self.todos = None;
        self.modified_files.clear();
        self.rendered.take();
        self.scroll_from_bottom = 0;
        self.snap_to_entry_top = None;
        self.active_turn = None;
        self.working = None;
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn push_entry(&mut self, entry: TranscriptEntry) -> usize {
        let id = self.alloc_id();
        let idx = self.transcript.len();
        self.transcript.push(TranscriptItem {
            id,
            revision: 0,
            entry,
        });
        idx
    }

    fn push_segment_to_last(&mut self, segment: AssistantSegment) {
        let id = self.alloc_id();
        if let Some(TranscriptItem {
            entry: TranscriptEntry::Assistant(block),
            ..
        }) = self.transcript.last_mut()
        {
            block.segments.push(SegmentItem {
                id,
                revision: 0,
                segment,
            });
        }
    }

    fn append_assistant_markdown(&mut self, text: &str) {
        if let Some(block) = active_assistant_mut(&mut self.transcript)
            && let Some(item) = block.segments.last_mut()
            && let AssistantSegment::Markdown(existing) = &mut item.segment
        {
            existing.push_str(text);
            item.revision = item.revision.wrapping_add(1);
            return;
        }
        let id = self.alloc_id();
        if let Some(block) = active_assistant_mut(&mut self.transcript) {
            block.segments.push(SegmentItem {
                id,
                revision: 0,
                segment: AssistantSegment::Markdown(text.to_owned()),
            });
        }
    }

    /// Remove the trailing cancelled partial assistant turn (and any paused
    /// notice appended right after it) when `/cancel` discards a pending turn.
    pub fn discard_cancelled_turn(&mut self) {
        while matches!(
            self.transcript.last().map(|i| &i.entry),
            Some(TranscriptEntry::SystemCard { .. })
        ) {
            self.transcript.pop();
        }
        if matches!(
            self.transcript.last().map(|i| &i.entry),
            Some(TranscriptEntry::Assistant(_))
        ) {
            self.transcript.pop();
        }
        let shown = self.transcript.len();
        for (_, start) in &mut self.turn_starts {
            *start = shown.min(*start);
        }
        self.meta.paused = false;
        self.working = None;
        self.scroll_from_bottom = 0;
        self.snap_to_entry_top = None;
    }

    /// What is shown from here on belongs to the turn that message `seq` of
    /// the journal started. Not every turn has a card of the user's: a
    /// background subagent's report starts one too.
    pub fn mark_turn(&mut self, seq: i64) {
        self.turn_starts.push((seq, self.transcript.len()));
    }

    /// `/undo` or `/rewind` took back the journal from message `cutoff` on:
    /// remove what the turns since then showed. A turn that was never marked
    /// leaves the transcript as it is, rather than take one that still counts.
    pub fn rewind_to(&mut self, cutoff: i64) {
        if let Some(at) = self.turn_starts.iter().position(|(seq, _)| *seq >= cutoff) {
            self.transcript.truncate(self.turn_starts[at].1);
            self.turn_starts.truncate(at);
            self.rendered.take();
        }
        self.meta.paused = false;
        self.active_turn = None;
        self.working = None;
        self.scroll_from_bottom = 0;
        self.snap_to_entry_top = None;
    }

    pub fn push_user_message(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        self.push_entry(TranscriptEntry::User { text });
        self.snap_to_entry_top = None;
        self.scroll_from_bottom = 0;
    }

    pub fn push_restored_assistant(&mut self, markdown: impl Into<String>) {
        let content = markdown.into();
        if content.trim().is_empty() {
            return;
        }
        let seg_id = self.alloc_id();
        let model = self.meta.model.clone();
        self.push_entry(TranscriptEntry::Assistant(AssistantBlock {
            model,
            thinking: None,
            segments: vec![SegmentItem {
                id: seg_id,
                revision: 0,
                segment: AssistantSegment::Markdown(content),
            }],
            telemetry: None,
            streaming: false,
        }));
        self.snap_to_entry_top = None;
        self.scroll_from_bottom = 0;
    }

    pub fn push_system_card(
        &mut self,
        title: Option<String>,
        tone: SystemTone,
        lines: Vec<String>,
    ) {
        if title.is_none() && lines.iter().all(|l| l.trim().is_empty()) {
            return;
        }
        let idx = self.push_entry(TranscriptEntry::SystemCard { title, tone, lines });
        self.scroll_from_bottom = 0;
        self.snap_to_entry_top = Some(idx);
    }

    pub fn push_output_text(&mut self, text: &str, tone: SystemTone) {
        let raw_lines: Vec<String> = text.lines().map(str::to_owned).collect();
        if raw_lines.is_empty() || raw_lines.iter().all(|l| l.trim().is_empty()) {
            return;
        }
        let trimmed: Vec<String> = raw_lines
            .into_iter()
            .skip_while(|l| l.trim().is_empty())
            .collect();
        if trimmed.is_empty() {
            return;
        }
        // Keep mid-turn notices inside the active assistant block so streaming
        // deltas keep appending cleanly to the same assistant turn.
        if self.active_turn.is_some() && active_assistant_mut(&mut self.transcript).is_some() {
            for line in trimmed {
                let id = self.alloc_id();
                if let Some(block) = active_assistant_mut(&mut self.transcript) {
                    block.segments.push(SegmentItem {
                        id,
                        revision: 0,
                        segment: AssistantSegment::Notice {
                            icon: "·".to_owned(),
                            tone,
                            text: line,
                        },
                    });
                }
            }
            return;
        }
        // When idle, group consecutive short untitled command lines of the same
        // tone into one clean card instead of stacking separate boxes per line.
        if trimmed.len() <= 3
            && let Some(TranscriptItem {
                revision,
                entry:
                    TranscriptEntry::SystemCard {
                        title: None,
                        tone: prev_tone,
                        lines: prev_lines,
                    },
                ..
            }) = self.transcript.last_mut()
            && *prev_tone == tone
            && prev_lines.len() + trimmed.len() <= 8
        {
            prev_lines.extend(trimmed);
            *revision = revision.wrapping_add(1);
            self.scroll_from_bottom = 0;
            return;
        }
        let idx = self.push_entry(TranscriptEntry::SystemCard {
            title: None,
            tone,
            lines: trimmed,
        });
        self.scroll_from_bottom = 0;
        self.snap_to_entry_top = Some(idx);
    }

    pub fn start_turn(&mut self) {
        self.last_turn_failed = false;
        self.active_turn = Some(ActiveTurn::default());
        self.working = Some(WorkingBanner::new("Starting turn…", false));
        let model = self.meta.model.clone();
        self.push_entry(TranscriptEntry::Assistant(AssistantBlock {
            model,
            thinking: None,
            segments: Vec::new(),
            telemetry: None,
            streaming: true,
        }));
        self.snap_to_entry_top = None;
        self.scroll_from_bottom = 0;
        self.meta.paused = false;
    }

    pub fn finish_turn(&mut self, interrupted: bool) {
        self.flush_pending_reads();
        self.flush_pending_stream();
        self.collapse_active_thinking();
        let Some(turn) = self.active_turn.take() else {
            self.working = None;
            return;
        };
        if interrupted {
            for (name, detail) in &turn.running_tools {
                let id = self.alloc_id();
                if let Some(block) = active_assistant_mut(&mut self.transcript) {
                    let text = builder_core::text::one_line(&format!("{name} {detail}"), 200);
                    block.segments.push(SegmentItem {
                        id,
                        revision: 0,
                        segment: AssistantSegment::Notice {
                            icon: "·".to_owned(),
                            tone: SystemTone::Warning,
                            text: format!("Interrupted: {}", text.trim_end()),
                        },
                    });
                }
            }
        }
        let elapsed_secs = turn.started_at.elapsed().as_secs_f64();
        let telemetry = TurnTelemetry {
            elapsed_secs,
            thought_secs: turn.thought_secs,
            actions: turn.actions,
            input_tokens: turn.input_tokens,
            output_tokens: turn.output_tokens,
            cached_tokens: turn.cached_tokens,
            tok_per_sec: turn.last_tok_per_sec,
        };
        if let Some(block) = active_assistant_mut(&mut self.transcript) {
            block.streaming = false;
            if let Some(thinking) = block.thinking.as_mut() {
                thinking.active = false;
            }
            if !interrupted
                && (turn.actions > 0 || turn.output_tokens > 0 || !block.segments.is_empty())
            {
                block.telemetry = Some(telemetry.clone());
            }
        }
        if turn.input_tokens > 0 || turn.output_tokens > 0 {
            self.last_telemetry = Some(telemetry);
        }
        self.working = None;
        self.meta.paused = interrupted;
        subagent_dock::end_calls();
    }

    /// The composer takes over what was typed ahead.
    pub fn clear_typeahead(&mut self) {
        self.live_turn_input.clear();
        self.live_turn_cursor = 0;
        self.composer.popup_rows.clear();
        self.composer.palette_open = false;
    }

    /// How far a compaction outside a turn has got; `None` once it ended.
    pub fn set_compaction(&mut self, progress: Option<(String, f64)>) {
        if progress.is_none() {
            self.clear_typeahead();
        }
        let started = self.working.as_ref().map(|banner| banner.started_at);
        self.working = progress.map(|(stage, fraction)| {
            let mut banner = WorkingBanner::new(format!("Summarizing context · {stage}"), false);
            banner.progress_fraction = Some((fraction as f32).clamp(0.0, 1.0));
            banner.started_at = started.unwrap_or(banner.started_at);
            banner
        });
    }

    /// Feed a live [`AgentEvent`] into the TUI transcript, working banner,
    /// tool timeline, subagent monitor, and Mission Control sidebar.
    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        if self.active_turn.is_none() {
            self.start_turn();
        }
        match event {
            AgentEvent::Model(model_event) => self.apply_model_event(model_event),
            // Auxiliary calls (compaction fragments, user memory) are recorded
            // in the session usage ledger and must not overwrite main-turn
            // telemetry or the context meter.
            AgentEvent::AuxiliaryUsage { .. } => {}
            AgentEvent::ContextUpdated(accounting) => {
                self.meta.set_context(accounting);
            }
            AgentEvent::PromptSize { tokens } => {
                if self.meta.context.is_none() {
                    self.meta.context_used = tokens;
                }
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.compacting = false;
                    turn.prompt_tokens = tokens;
                }
            }
            AgentEvent::AutoCompact {
                conversation,
                images,
                overhead,
                reserved,
                threshold,
                context_tokens,
            } => {
                let threshold_pct = threshold
                    .saturating_mul(100)
                    .saturating_add(context_tokens / 2)
                    .checked_div(context_tokens)
                    .unwrap_or(0);
                let accounting = ContextAccounting {
                    conversation,
                    images,
                    overhead,
                    reserved_output: reserved,
                    window: context_tokens,
                    compact_at_percent: u8::try_from(threshold_pct.min(100)).unwrap_or(100),
                    calibrated: self.meta.context.is_some_and(|c| c.calibrated),
                };
                self.meta.set_context(accounting);
                let percent = accounting.budget_percent();
                let text = format!(
                    "Context at {percent}% (auto-compact at {threshold_pct}%) · compacting older turns…"
                );
                self.push_assistant_notice("⟳", SystemTone::Info, text);
            }
            AgentEvent::ContextTrimmed {
                before,
                after,
                superseded_reads,
                folded_outputs,
            } => {
                if self.meta.context.is_none() {
                    self.meta.context_used = after;
                }
                let freed = before.saturating_sub(after);
                let percent = freed.saturating_mul(100) / before.max(1);
                if percent >= MIN_TRIM_PERCENT {
                    let line = crate::presentation::context_trimmed_line(
                        before,
                        after,
                        superseded_reads,
                        folded_outputs,
                    );
                    self.push_assistant_notice("✂", SystemTone::Info, line);
                }
            }
            AgentEvent::Compacting {
                before,
                context_tokens,
            } => {
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.compacting = true;
                }
                let pct = match self
                    .meta
                    .context
                    .filter(|c| c.window > 0 && c.window == context_tokens)
                {
                    Some(ctx) => ctx.budget_percent(),
                    None => {
                        self.meta.context_used = before;
                        self.meta.context_limit = (context_tokens > 0).then_some(context_tokens);
                        before
                            .saturating_mul(100)
                            .checked_div(context_tokens)
                            .unwrap_or(0)
                    }
                };
                let mut banner = WorkingBanner::new("Summarizing context", false);
                banner.detail = Some(format!("from {pct}%"));
                banner.progress_fraction = Some(0.0);
                self.working = Some(banner);
            }
            AgentEvent::Compacted {
                before,
                after,
                context_tokens,
            } => {
                if self.meta.context.is_none() {
                    self.meta.context_used = after;
                    self.meta.context_limit = (context_tokens > 0).then_some(context_tokens);
                }
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.compacting = false;
                }
                self.working = None;
                self.push_assistant_notice(
                    "✓",
                    SystemTone::Success,
                    format!(
                        "Compacted · {} → {} tokens",
                        compact_count(before as u64),
                        compact_count(after as u64)
                    ),
                );
            }
            AgentEvent::CompactionProgress {
                fraction,
                fragment,
                stage,
            } => {
                let stage_text = crate::terminal::ui::summary_stage(fragment, stage);
                let label = format!("Summarizing context · {stage_text}");
                let started = self.working.as_ref().map(|b| b.started_at);
                let mut banner = WorkingBanner::new(label, false);
                banner.progress_fraction = Some((fraction as f32).clamp(0.0, 1.0));
                if let Some(started_at) = started {
                    banner.started_at = started_at;
                }
                self.working = Some(banner);
            }
            AgentEvent::SummaryRecovery { size, limit } => {
                self.push_assistant_notice(
                    "!",
                    SystemTone::Warning,
                    format!(
                        "Summary over target ({} vs {} token limit) · condensing again",
                        compact_count(size as u64),
                        compact_count(limit as u64)
                    ),
                );
            }
            AgentEvent::MemoryNotice(note) => {
                self.push_assistant_notice("◈", SystemTone::Info, safe(&note));
            }
            AgentEvent::ModelLoading { model } => {
                self.working = Some(WorkingBanner::new(
                    format!("Loading {}", safe(&model)),
                    false,
                ));
            }
            AgentEvent::ExplorationRecovery { calls } => {
                self.push_assistant_notice(
                    "↺",
                    SystemTone::Warning,
                    format!("Recovering after {calls} failed calls"),
                );
            }
            AgentEvent::OutputRecovery { budget, compacting } => {
                let subject = if compacting { "Summary" } else { "Response" };
                self.push_assistant_notice(
                    "↺",
                    SystemTone::Warning,
                    format!(
                        "{subject} hit output limit · retrying with {} tokens",
                        compact_count(budget as u64)
                    ),
                );
            }
            AgentEvent::RepetitionNotice { name, count, limit } => {
                self.push_assistant_notice(
                    "↺",
                    SystemTone::Warning,
                    format!("Repeated {name} {count}× · nudging model (limit {limit})"),
                );
            }
            AgentEvent::ToolStarted { name, detail } => {
                self.collapse_active_thinking();
                self.flush_pending_stream();
                if subagent_dock::MonitorKind::from_tool_name(&name).is_some() {
                    subagent_dock::record_tool_started(&name, &detail);
                }
                let is_subagent = name == builder_tools::SUBAGENT_TOOL;
                if let Some(turn) = self.active_turn.as_mut() {
                    if turn.running_tools.is_empty() {
                        turn.tool_started_at = Some(Instant::now());
                        turn.tool_batch_id = turn.tool_batch_id.wrapping_add(1);
                    }
                    turn.running_tools.push((name.clone(), detail.clone()));
                    let msg = format_running_tools(turn);
                    self.working = Some(WorkingBanner::new(msg, is_subagent));
                }
            }
            AgentEvent::ToolFinished {
                name,
                detail,
                note,
                failed,
            } => {
                self.handle_tool_finished(name, detail, note, failed);
            }
            AgentEvent::SubagentProgress {
                call_id,
                description,
                model,
                actions,
                round,
                reporting,
                context_used,
                context_window,
                total_tokens,
                elapsed_ms,
                activity,
                ..
            } => {
                let waiting_approval = false;
                let slot_wait = match activity {
                    SubagentActivity::WaitingForSlot {
                        in_use,
                        limit,
                        queue_position,
                    } => Some((in_use, limit, queue_position)),
                    _ => None,
                };
                let activity_text = crate::presentation::subagent_activity(&activity);
                subagent_dock::record_subagent_progress(subagent_dock::SubagentProgressInput {
                    call_id: &call_id,
                    description: &description,
                    model: &model,
                    activity: &activity_text,
                    actions,
                    round,
                    reporting,
                    context_used,
                    context_window,
                    total_tokens,
                    elapsed_ms,
                    waiting_approval,
                    slot_wait,
                });
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.subagent_live.insert(
                        call_id,
                        SubagentLive {
                            description,
                            actions,
                            round,
                            reporting,
                            total_tokens,
                            activity,
                        },
                    );
                    let msg = format_running_tools(turn);
                    let mut banner = WorkingBanner::new(msg, true);
                    banner.last_activity_at = Some(Instant::now());
                    self.working = Some(banner);
                }
            }
            AgentEvent::SubagentNotice(message) => {
                self.push_assistant_notice("◐", SystemTone::Accent, safe(&message));
            }
            AgentEvent::TodosUpdated(list) => {
                self.todos = Some(list.clone());
                self.flush_pending_reads();
                self.flush_pending_stream();
                if let Some(TranscriptItem {
                    entry: TranscriptEntry::Assistant(block),
                    ..
                }) = self.transcript.last_mut()
                    && let Some(item) = block.segments.last_mut()
                    && let AssistantSegment::Todos(prev) = &mut item.segment
                {
                    *prev = list;
                    item.revision = item.revision.wrapping_add(1);
                } else {
                    self.push_segment_to_last(AssistantSegment::Todos(list));
                }
            }
            AgentEvent::PhaseRouted {
                profile,
                model,
                same_endpoint,
                reason,
                context_tokens,
                effort,
                ..
            } => {
                self.meta.model = model.clone();
                if !same_endpoint {
                    self.meta.profile = profile.clone();
                }
                self.meta.effort = effort;
                if context_tokens > 0 {
                    self.meta.context_limit = Some(context_tokens);
                    if let Some(ctx) = self.meta.context.as_mut() {
                        ctx.window = context_tokens;
                    }
                }
                let place = if same_endpoint {
                    String::new()
                } else {
                    format!(" on {profile}")
                };
                self.push_assistant_notice(
                    "⇄",
                    SystemTone::Accent,
                    format!("{model}{place} · {}", reason.label()),
                );
            }
            AgentEvent::WorkflowStageChanged {
                stage,
                cycle,
                max_cycles,
                detail,
            } => {
                self.push_assistant_notice(
                    "▸",
                    SystemTone::Accent,
                    format!("{stage} {cycle} of {max_cycles} · {detail}"),
                );
            }
        }
    }

    fn apply_model_event(&mut self, event: ModelEvent) {
        match event {
            ModelEvent::Prompt { .. } => {}
            ModelEvent::Attempt { number, maximum } => {
                self.collapse_active_thinking();
                self.flush_pending_stream();
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.stream_started_at = Some(Instant::now());
                    turn.pending_stream.reset();
                }
                let prompt_desc = self
                    .active_turn
                    .as_ref()
                    .map(prompt_size_label)
                    .unwrap_or_else(|| "the conversation".to_owned());
                let label = if self.active_turn.as_ref().is_some_and(|t| t.compacting) {
                    "Summarizing context".to_owned()
                } else if number > 1 {
                    format!("Sending {prompt_desc} · try {number} of {maximum}")
                } else {
                    format!("Waiting on {prompt_desc}")
                };
                self.working = Some(WorkingBanner::new(label, true));
            }
            ModelEvent::PromptProgress { processed, total } => {
                let now = Instant::now();
                let mut banner = WorkingBanner::new(
                    format!(
                        "Reading {} of {} prompt tokens",
                        compact_count(processed),
                        compact_count(total)
                    ),
                    true,
                );
                banner.last_activity_at = Some(now);
                if total > 0 {
                    banner.progress_fraction =
                        Some((processed as f32 / total as f32).clamp(0.0, 1.0));
                }
                self.working = Some(banner);
            }
            ModelEvent::Activity(act) => {
                let now = Instant::now();
                let prompt_desc = self
                    .active_turn
                    .as_ref()
                    .map(prompt_size_label)
                    .unwrap_or_else(|| "the conversation".to_owned());
                if matches!(act, Activity::PreparingTools) {
                    self.collapse_active_thinking();
                }
                let label = if self.active_turn.as_ref().is_some_and(|t| t.compacting) {
                    "Summarizing context".to_owned()
                } else {
                    match act {
                        Activity::Connected => format!("Waiting on {prompt_desc}"),
                        Activity::Thinking => "Thinking".to_owned(),
                        Activity::PreparingTools => "Preparing actions".to_owned(),
                    }
                };
                if let Some(banner) = self.working.as_mut() {
                    if !matches!(act, Activity::Connected) {
                        banner.last_activity_at = Some(now);
                    }
                    banner.label = label;
                } else {
                    let mut banner = WorkingBanner::new(label, true);
                    if !matches!(act, Activity::Connected) {
                        banner.last_activity_at = Some(now);
                    }
                    self.working = Some(banner);
                }
            }
            ModelEvent::Reasoning(chunk) => {
                self.settle_retries();
                let now = Instant::now();
                if let Some(turn) = self.active_turn.as_mut()
                    && turn.thinking_started_at.is_none()
                {
                    turn.thinking_started_at = Some(now);
                }
                let clean_chunk = safe(&chunk);
                if let Some(TranscriptItem {
                    entry: TranscriptEntry::Assistant(block),
                    ..
                }) = self.transcript.last_mut()
                {
                    let thinking = block.thinking.get_or_insert_with(|| ThinkingBlock {
                        preview: String::new(),
                        duration_secs: 0.0,
                        active: true,
                    });
                    thinking.active = true;
                    append_thinking_preview(&mut thinking.preview, &clean_chunk);
                }
                let mut banner = WorkingBanner::new("Thinking", true);
                banner.last_activity_at = Some(now);
                if let Some(turn) = self.active_turn.as_ref()
                    && let Some(started) = turn.thinking_started_at
                {
                    banner.started_at = started;
                }
                self.working = Some(banner);
            }
            ModelEvent::Delta(chunk) => {
                self.settle_retries();
                self.collapse_active_thinking();
                self.flush_pending_reads();
                let now = Instant::now();
                let out = if let Some(turn) = self.active_turn.as_mut() {
                    if turn.stream_started_at.is_none() {
                        turn.stream_started_at = Some(now);
                    }
                    turn.pending_stream.push(&chunk);
                    turn.pending_stream.take()
                } else {
                    String::new()
                };
                if !out.is_empty() {
                    self.append_assistant_markdown(&out);
                }
                if let Some(banner) = self.working.as_mut() {
                    banner.label = "Streaming response".to_owned();
                    banner.detail = None;
                    banner.last_activity_at = Some(now);
                }
            }
            ModelEvent::ToolProgress { name, calls, bytes } => {
                self.settle_retries();
                let now = Instant::now();
                let detail = if calls > 1 {
                    format!("{calls} tool calls · {bytes} B")
                } else {
                    format!("{} · {bytes} B", tool_label(&name))
                };
                if let Some(banner) = self.working.as_mut() {
                    banner.last_activity_at = Some(now);
                    banner.label = "Preparing actions".to_owned();
                    banner.detail = Some(detail);
                }
            }
            ModelEvent::Usage(usage) => {
                let eff = usage.effective();
                if let Some(turn) = self.active_turn.as_mut() {
                    if let Some(prompt) = eff.prompt_tokens {
                        turn.input_tokens = turn.input_tokens.saturating_add(prompt);
                    }
                    if let Some(completion) = eff.completion_tokens {
                        turn.output_tokens = turn.output_tokens.saturating_add(completion);
                    }
                    if let Some(cached) = eff.cached_tokens {
                        turn.cached_tokens = turn.cached_tokens.saturating_add(cached);
                    }
                    if let Some(tps) = eff.predicted_per_second {
                        turn.last_tok_per_sec = Some(tps);
                    } else if let (Some(completion), Some(started)) =
                        (eff.completion_tokens, turn.stream_started_at)
                    {
                        let secs = started.elapsed().as_secs_f64();
                        if secs >= 0.05 && completion > 0 {
                            turn.last_tok_per_sec = Some(completion as f64 / secs);
                        }
                    }
                }
                if let Some(tps) = self
                    .active_turn
                    .as_ref()
                    .and_then(|turn| turn.last_tok_per_sec)
                {
                    self.push_tok_per_sec(tps);
                }
                // A summary request carries a part of the history, not the
                // conversation the gauge measures.
                let summarizing = self.active_turn.as_ref().is_some_and(|t| t.compacting);
                if self.meta.context.is_none()
                    && let Some(prompt) = eff.prompt_tokens
                    && prompt > 0
                    && !summarizing
                {
                    self.meta.context_used = prompt as usize;
                }
            }
            ModelEvent::Retry { delay_ms, reason } => {
                let reason_text = crate::presentation::retry_line(&reason, delay_ms);
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.retry_count += 1;
                    turn.retry_reason = Some(reason_text.clone());
                }
                self.working = Some(WorkingBanner::new(format!("↻ {reason_text}"), false));
            }
        }
    }

    fn handle_tool_finished(
        &mut self,
        name: String,
        detail: String,
        note: Option<String>,
        failed: bool,
    ) {
        let mut elapsed_secs = 0.0;
        let mut batch_id = 0;
        let mut parallel = false;

        if let Some(turn) = self.active_turn.as_mut() {
            turn.actions += 1;
            batch_id = turn.tool_batch_id;
            parallel = turn.running_tools.len() > 1;
            if let Some(pos) = turn
                .running_tools
                .iter()
                .position(|(n, d)| n == &name && d == &detail)
            {
                turn.running_tools.remove(pos);
            } else if !turn.running_tools.is_empty() {
                turn.running_tools.remove(0);
            }
            elapsed_secs = turn
                .tool_started_at
                .map_or(0.0, |t| t.elapsed().as_secs_f64());
            if turn.running_tools.is_empty() {
                turn.tool_started_at = None;
                turn.subagent_live.clear();
                self.working = None;
            } else {
                let msg = format_running_tools(turn);
                let has_sub = turn
                    .running_tools
                    .iter()
                    .any(|(n, _)| n == builder_tools::SUBAGENT_TOOL);
                self.working = Some(WorkingBanner::new(msg, has_sub));
            }
        }

        let elapsed_ms = (elapsed_secs * 1000.0).round() as u64;
        timeline::record_session_entry(
            batch_id,
            timeline::TimelineEntry {
                name: name.clone(),
                detail: detail.clone(),
                note: note.clone(),
                failed,
                elapsed_ms,
            },
            elapsed_ms,
            parallel,
        );

        // Successful subagents & research stay in the dedicated monitor panel
        // (and sidebar); failed ones still surface in the transcript so errors
        // are never silently swallowed.
        if subagent_dock::MonitorKind::from_tool_name(&name).is_some() {
            subagent_dock::record_tool_finished(
                &name,
                &detail,
                note.as_deref(),
                failed,
                elapsed_ms,
            );
            if !failed {
                return;
            }
        }

        // Successful `todo_write` is rendered directly via the dedicated `TodosUpdated` board.
        if !failed && name == builder_core::domain::todo::TOOL {
            return;
        }

        // Pure read-only calls collapse into a grouped summary card.
        if !failed && is_read_only_tool(&name) {
            if let Some(turn) = self.active_turn.as_mut() {
                turn.pending_reads.push(ReadGroupItem {
                    name,
                    detail,
                    elapsed_secs,
                    batch_id,
                });
            }
            return;
        }

        self.flush_pending_reads();

        let parsed = parse_tool_note(note.as_deref(), failed, 36);
        let skipped = note
            .as_deref()
            .is_some_and(|n| n.starts_with(builder_tools::SKIPPED));
        let exit_failed =
            name == "shell" && note.as_deref().is_some_and(|n| n.starts_with("exit "));

        // Track modified files in the Mission Control sidebar.
        if !failed
            && !skipped
            && matches!(
                name.as_str(),
                "edit_file" | "write_file" | "multi_edit" | "apply_patch"
            )
        {
            let file_path = detail
                .split_once(" · ")
                .map_or(detail.as_str(), |(p, _)| p)
                .trim();
            if !file_path.is_empty() {
                self.record_modified_file(
                    file_path,
                    parsed.added.unwrap_or(0),
                    parsed.removed.unwrap_or(0),
                );
            }
        }

        let card = ToolCard {
            label: tool_label(&name),
            name,
            detail,
            added: parsed.added,
            removed: parsed.removed,
            inline_note: parsed.inline_note,
            diff_lines: parsed.diff_lines,
            snippet_lines: parsed.snippet_lines,
            failed: failed || exit_failed,
            skipped,
            elapsed_secs,
        };
        if card.failed && !card.skipped {
            self.last_turn_failed = true;
        }
        self.push_segment_to_last(AssistantSegment::Tool(card));
    }

    fn record_modified_file(&mut self, path: &str, added: usize, removed: usize) {
        if let Some(existing) = self.modified_files.iter_mut().find(|f| f.path == path) {
            existing.added = existing.added.saturating_add(added);
            existing.removed = existing.removed.saturating_add(removed);
            existing.edits += 1;
        } else {
            self.modified_files.push(ModifiedFile {
                path: path.to_owned(),
                added,
                removed,
                edits: 1,
            });
        }
    }

    fn collapse_active_thinking(&mut self) {
        let elapsed = self
            .active_turn
            .as_mut()
            .and_then(|t| t.thinking_started_at.take())
            .map(|started| started.elapsed().as_secs_f64());
        if let Some(secs) = elapsed {
            if let Some(turn) = self.active_turn.as_mut() {
                turn.thought_secs += secs;
            }
            if let Some(TranscriptItem {
                entry: TranscriptEntry::Assistant(block),
                ..
            }) = self.transcript.last_mut()
                && let Some(thinking) = block.thinking.as_mut()
            {
                thinking.duration_secs += secs;
                thinking.active = false;
            }
        }
    }

    fn flush_pending_stream(&mut self) {
        let tail = self
            .active_turn
            .as_mut()
            .map(|turn| turn.pending_stream.take());
        if let Some(text) = tail
            && !text.is_empty()
        {
            self.append_assistant_markdown(&text);
        }
    }

    fn flush_pending_reads(&mut self) {
        let reads = self
            .active_turn
            .as_mut()
            .map(|turn| std::mem::take(&mut turn.pending_reads))
            .unwrap_or_default();
        if reads.is_empty() {
            return;
        }
        self.push_segment_to_last(AssistantSegment::ReadGroup(reads));
    }

    fn settle_retries(&mut self) {
        let settled = self.active_turn.as_mut().and_then(|turn| {
            if turn.retry_count == 0 {
                return None;
            }
            let count = turn.retry_count;
            let reason = turn.retry_reason.take().unwrap_or_default();
            turn.retry_count = 0;
            Some((count, reason))
        });
        if let Some((count, reason)) = settled {
            let summary = if count == 1 {
                format!("Recovered after 1 retry ({reason})")
            } else {
                format!("Recovered after {count} retries ({reason})")
            };
            self.push_assistant_notice("↻", SystemTone::Info, summary);
        }
    }

    fn push_assistant_notice(&mut self, icon: &str, tone: SystemTone, text: String) {
        self.flush_pending_reads();
        self.flush_pending_stream();
        if matches!(
            self.transcript.last().map(|i| &i.entry),
            Some(TranscriptEntry::Assistant(_))
        ) {
            self.push_segment_to_last(AssistantSegment::Notice {
                icon: icon.to_owned(),
                tone,
                text,
            });
        } else {
            self.push_system_card(None, tone, vec![format!("{icon} {text}")]);
        }
    }
}

fn normalize_heatmap_path(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("./")
        .trim_start_matches("a/")
        .trim_start_matches("b/")
        .replace('\\', "/")
}

fn active_assistant_mut(transcript: &mut [TranscriptItem]) -> Option<&mut AssistantBlock> {
    transcript
        .iter_mut()
        .rev()
        .find_map(|item| match &mut item.entry {
            TranscriptEntry::Assistant(block) if block.streaming => Some(block),
            _ => None,
        })
}

fn append_thinking_preview(buf: &mut String, chunk: &str) {
    for ch in chunk.chars() {
        if ch.is_control() {
            if !buf.ends_with(' ') && !buf.is_empty() {
                buf.push(' ');
            }
            continue;
        }
        buf.push(ch);
    }
    if buf.chars().count() > THINKING_PREVIEW_CAP {
        let keep = THINKING_PREVIEW_CAP - 1;
        let tail: String = buf
            .chars()
            .rev()
            .take(keep)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        *buf = format!("…{tail}");
    }
}

fn prompt_size_label(turn: &ActiveTurn) -> String {
    match turn.prompt_tokens {
        0 => "the conversation".to_owned(),
        n if n < 1000 => format!("a ~{n}-token prompt"),
        n => format!("a ~{}k-token prompt", n / 1000),
    }
}

fn format_running_tools(turn: &ActiveTurn) -> String {
    let subagents = turn
        .running_tools
        .iter()
        .filter(|(n, _)| n == builder_tools::SUBAGENT_TOOL)
        .count();
    let latest = turn.subagent_live.values().max_by_key(|s| s.actions);
    match (turn.running_tools.as_slice(), latest) {
        ([(name, detail)], None) => {
            let label = tool_label(name);
            let clean = safe(detail);
            if clean.is_empty() {
                label
            } else {
                format!("{label}  {clean}")
            }
        }
        ([_], Some(st)) => {
            let stage = if matches!(st.activity, SubagentActivity::WaitingForSlot { .. }) {
                "waiting for slot".to_owned()
            } else {
                crate::presentation::subagent_round(st.round, st.reporting)
            };
            format!(
                "Subagent  {} · {stage} · {} actions · {}",
                st.description,
                st.actions,
                crate::presentation::subagent_activity(&st.activity)
            )
        }
        (running, Some(st)) => {
            let waiting = turn
                .subagent_live
                .values()
                .filter(|s| matches!(s.activity, SubagentActivity::WaitingForSlot { .. }))
                .count();
            let total_tok: u64 = turn.subagent_live.values().map(|s| s.total_tokens).sum();
            let tok = if total_tok > 0 {
                format!(" · {} tok", compact_count(total_tok))
            } else {
                String::new()
            };
            let wait_note = if waiting > 0 {
                format!(", {waiting} waiting for slot")
            } else {
                String::new()
            };
            format!(
                "{} running ({subagents} subagents{wait_note}){tok} · {}: {}",
                running.len(),
                st.description,
                crate::presentation::subagent_activity(&st.activity)
            )
        }
        (running, None) => format!("Running {} actions in parallel", running.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::agent::SummaryStage;

    #[test]
    fn a_summary_request_does_not_move_the_context_meter() {
        let usage = |tokens| {
            AgentEvent::Model(ModelEvent::Usage(builder_core::domain::protocol::Usage {
                prompt_tokens: Some(tokens),
                ..Default::default()
            }))
        };
        let mut state = TuiState::new(SessionMeta::default());
        state.apply_agent_event(AgentEvent::Compacting {
            before: 240_000,
            context_tokens: 260_096,
        });
        state.apply_agent_event(usage(61_800));
        assert_eq!(state.meta.context_used, 240_000);
        state.apply_agent_event(AgentEvent::PromptSize { tokens: 90_000 });
        state.apply_agent_event(usage(88_000));
        assert_eq!(state.meta.context_used, 88_000);
    }

    #[test]
    fn auto_compact_reports_threshold_as_percentage_and_syncs_context_meter() {
        let mut state = TuiState::new(SessionMeta {
            context_used: 832_200,
            context_limit: Some(260_096),
            ..SessionMeta::default()
        });
        state.apply_agent_event(AgentEvent::ContextTrimmed {
            before: 832_200,
            after: 310_600,
            superseded_reads: 108,
            folded_outputs: 102,
        });
        assert_eq!(state.meta.context_used, 310_600);

        state.apply_agent_event(AgentEvent::AutoCompact {
            conversation: 290_000,
            images: 0,
            overhead: 20_600,
            reserved: 32_768,
            threshold: 234_086,
            context_tokens: 260_096,
        });
        let Some(TranscriptItem {
            entry: TranscriptEntry::Assistant(block),
            ..
        }) = state.transcript.last()
        else {
            panic!("expected assistant turn");
        };
        let notice_texts: Vec<&str> = block
            .segments
            .iter()
            .filter_map(|s| match &s.segment {
                AssistantSegment::Notice { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notice_texts
                .iter()
                .any(|t| t.contains("auto-compact at 90%") && !t.contains("234086%")),
            "expected percentage threshold, got: {notice_texts:?}"
        );
    }

    #[test]
    fn compaction_progress_preserves_original_started_at_timestamp() {
        let mut state = TuiState::new(SessionMeta::default());
        state.apply_agent_event(AgentEvent::Compacting {
            before: 250_000,
            context_tokens: 260_000,
        });
        let initial_started = state.working.as_ref().unwrap().started_at;
        std::thread::sleep(std::time::Duration::from_millis(15));
        state.apply_agent_event(AgentEvent::CompactionProgress {
            fraction: 0.33,
            fragment: 0,
            stage: SummaryStage::Writing {
                summary_bytes: 1400,
                reasoning_bytes: 0,
                expected: 6800,
            },
        });
        assert_eq!(state.working.as_ref().unwrap().started_at, initial_started);
    }

    #[test]
    fn a_rewind_takes_back_only_what_its_turns_showed() {
        let users = |state: &TuiState| -> Vec<String> {
            state
                .transcript
                .iter()
                .filter_map(|item| match &item.entry {
                    TranscriptEntry::User { text } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        let mut state = TuiState::new(SessionMeta::default());
        state.push_output_text("Welcome", SystemTone::Info);
        state.mark_turn(2);
        state.push_user_message("first");
        state.push_restored_assistant("one");
        state.mark_turn(4);
        state.push_user_message("second");
        state.push_restored_assistant("two");
        // A subagent's report starts a turn without a card of the user's.
        state.mark_turn(6);
        state.push_output_text("1 background subagent finished", SystemTone::Info);
        state.push_restored_assistant("about the report");
        let before_report = state.transcript.len() - 2;

        state.rewind_to(6);
        assert_eq!(state.transcript.len(), before_report);
        assert_eq!(users(&state), ["first", "second"]);

        // What is said about the rewind stays, and goes with an earlier one.
        state.push_output_text("Undid last turn", SystemTone::Info);
        assert_eq!(state.transcript.len(), before_report + 1);
        state.rewind_to(4);
        assert_eq!(users(&state), ["first"]);

        // Nothing marked since: the transcript is left alone.
        let shown = state.transcript.len();
        state.rewind_to(4);
        assert_eq!(state.transcript.len(), shown);
        state.rewind_to(2);
        assert_eq!(state.transcript.len(), 1, "the welcome is no turn's");
    }

    #[test]
    fn tui_state_uses_canonical_context_accounting_and_handles_all_phase1_events() {
        use builder_app::agent::{MacroPhase, TransitionReason};
        use builder_core::domain::context::{ContextAccounting, ContextLevel};
        use builder_core::domain::protocol::{Timings, Usage};

        let mut state = TuiState::new(SessionMeta::default());
        state.start_turn();

        // 1. Canonical ContextUpdated drives meta.context, context_used, context_limit.
        let accounting = ContextAccounting {
            conversation: 58_000,
            images: 4_000,
            overhead: 10_000,
            reserved_output: 8_000,
            window: 100_000,
            compact_at_percent: 80,
            calibrated: true,
        };
        assert_eq!(accounting.budget_used(), 80_000);
        assert_eq!(accounting.budget_percent(), 80);
        assert_eq!(accounting.level(), ContextLevel::Critical);
        state.apply_agent_event(AgentEvent::ContextUpdated(accounting));
        assert_eq!(state.meta.context, Some(accounting));
        assert_eq!(state.meta.context_used, 80_000);
        assert_eq!(state.meta.context_limit, Some(100_000));

        // 2. AutoCompact with images matches exact budget_percent (80%).
        state.apply_agent_event(AgentEvent::AutoCompact {
            conversation: 58_000,
            images: 4_000,
            overhead: 10_000,
            reserved: 8_000,
            threshold: 80_000,
            context_tokens: 100_000,
        });
        // 3. Compacting banner uses the exact same canonical budget_percent (80%).
        state.apply_agent_event(AgentEvent::Compacting {
            before: 62_000,
            context_tokens: 100_000,
        });
        assert_eq!(
            state.working.as_ref().and_then(|w| w.detail.as_deref()),
            Some("from 80%")
        );

        // 4. AuxiliaryUsage must NOT overwrite context meter or turn telemetry.
        state.apply_agent_event(AgentEvent::AuxiliaryUsage {
            model: "m".into(),
            local: true,
            usage: Usage {
                prompt_tokens: Some(3_333),
                completion_tokens: Some(222),
                cached_tokens: Some(1_111),
                ..Usage::default()
            },
        });
        assert_eq!(state.meta.context_used, 80_000);

        // 5. Timings-only main Usage populates turn telemetry via Usage::effective().
        state.apply_agent_event(AgentEvent::Model(ModelEvent::Usage(Usage {
            timings: Some(Timings {
                cache_n: Some(1_500),
                prompt_n: Some(500),
                predicted_n: Some(120),
                prompt_per_second: None,
                predicted_per_second: Some(61.5),
            }),
            ..Usage::default()
        })));

        // 6. OutputRecovery distinguishes normal responses from compaction summaries.
        state.apply_agent_event(AgentEvent::OutputRecovery {
            budget: 16_384,
            compacting: false,
        });
        state.apply_agent_event(AgentEvent::OutputRecovery {
            budget: 8_192,
            compacting: true,
        });

        // 7. Failed monitored subagent tool is NOT swallowed in the transcript.
        state.apply_agent_event(AgentEvent::ToolStarted {
            name: builder_tools::SUBAGENT_TOOL.into(),
            detail: "inspect parser".into(),
        });
        state.apply_agent_event(AgentEvent::ToolFinished {
            name: builder_tools::SUBAGENT_TOOL.into(),
            detail: "inspect parser".into(),
            note: Some("subagent failed: timeout".into()),
            failed: true,
        });

        // 8. PhaseRouted updates model, effort, and context_limit immediately.
        state.apply_agent_event(AgentEvent::PhaseRouted {
            phase: MacroPhase::Implement,
            profile: "cloud".into(),
            model: "claude-sonnet-4-6".into(),
            same_endpoint: false,
            reason: TransitionReason::ImplementationEntered,
            context_tokens: 200_000,
            effort: Some("high".into()),
        });
        assert_eq!(state.meta.model, "claude-sonnet-4-6");
        assert_eq!(state.meta.effort.as_deref(), Some("high"));
        assert_eq!(state.meta.context_limit, Some(200_000));

        state.finish_turn(false);
        let telemetry = state.last_telemetry.as_ref().expect("turn telemetry");
        assert_eq!(telemetry.input_tokens, 2_000);
        assert_eq!(telemetry.output_tokens, 120);
        assert_eq!(telemetry.cached_tokens, 1_500);
        assert_eq!(telemetry.tok_per_sec, Some(61.5));

        let Some(TranscriptItem {
            entry: TranscriptEntry::Assistant(block),
            ..
        }) = state.transcript.last()
        else {
            panic!("expected assistant block");
        };
        let notices: Vec<&str> = block
            .segments
            .iter()
            .filter_map(|s| match &s.segment {
                AssistantSegment::Notice { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notices.iter().any(|n| n.contains("Context at 80%")),
            "{notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|n| n.contains("Response hit output limit")),
            "{notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|n| n.contains("Summary hit output limit")),
            "{notices:?}"
        );
        assert!(
            block.segments.iter().any(|s| matches!(
                &s.segment,
                AssistantSegment::Tool(card) if card.name == builder_tools::SUBAGENT_TOOL && card.failed
            )),
            "failed subagent tool must appear as a ToolCard in the transcript"
        );
    }
}
