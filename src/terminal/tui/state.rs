//! Pure, I/O-free state model and [`AgentEvent`] reducer for the full-screen
//! Ratatui workspace. Every UI region (top bar, transcript, sidebar, pinned
//! composer, and floating modals) reads from [`TuiState`].

use super::render::{cache::RenderCache, transcript::TranscriptView};
use crate::terminal::input::layout::wrap;
use crate::terminal::ui::{
    compact_count, safe,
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
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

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

/// One complete (or in-flight) assistant turn in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct AssistantBlock {
    pub model: String,
    pub thinking: Option<ThinkingBlock>,
    pub segments: Vec<AssistantSegment>,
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

/// Interactive clickable hit region computed during the latest frame layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickTarget {
    ToggleSidebar,
    TogglePalette,
    ToggleTools,
    ToggleAgents,
    JumpLatest,
    CycleTheme,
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
    pub transcript: Vec<TranscriptEntry>,
    pub todos: Option<TodoList>,
    pub modified_files: Vec<ModifiedFile>,
    pub last_telemetry: Option<TurnTelemetry>,
    pub working: Option<WorkingBanner>,
    pub composer: ViewportFrame,
    pub composer_active: bool,
    pub modal: Option<ModalState>,
    pub sidebar_open: bool,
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
        Self {
            meta,
            transcript: Vec::new(),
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
            scroll_from_bottom: 0,
            snap_to_entry_top: None,
            last_view: TranscriptView {
                height: 1,
                ..TranscriptView::default()
            },
            rendered: RefCell::default(),
            started_at: Instant::now(),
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

    /// Remove the trailing cancelled partial assistant turn (and any paused
    /// notice appended right after it) when `/cancel` discards a pending turn.
    pub fn discard_cancelled_turn(&mut self) {
        while matches!(
            self.transcript.last(),
            Some(TranscriptEntry::SystemCard { .. })
        ) {
            self.transcript.pop();
        }
        if matches!(self.transcript.last(), Some(TranscriptEntry::Assistant(_))) {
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
        self.transcript.push(TranscriptEntry::User { text });
        self.snap_to_entry_top = None;
        self.scroll_from_bottom = 0;
    }

    pub fn push_restored_assistant(&mut self, markdown: impl Into<String>) {
        let content = markdown.into();
        if content.trim().is_empty() {
            return;
        }
        self.transcript
            .push(TranscriptEntry::Assistant(AssistantBlock {
                model: self.meta.model.clone(),
                thinking: None,
                segments: vec![AssistantSegment::Markdown(content)],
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
        let idx = self.transcript.len();
        self.transcript
            .push(TranscriptEntry::SystemCard { title, tone, lines });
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
        if self.active_turn.is_some()
            && let Some(block) = active_assistant_mut(&mut self.transcript)
        {
            for line in trimmed {
                block.segments.push(AssistantSegment::Notice {
                    icon: "·".to_owned(),
                    tone,
                    text: line,
                });
            }
            return;
        }
        // When idle, group consecutive short untitled command lines of the same
        // tone into one clean card instead of stacking separate boxes per line.
        if trimmed.len() <= 3
            && let Some(TranscriptEntry::SystemCard {
                title: None,
                tone: prev_tone,
                lines: prev_lines,
            }) = self.transcript.last_mut()
            && *prev_tone == tone
            && prev_lines.len() + trimmed.len() <= 8
        {
            prev_lines.extend(trimmed);
            self.scroll_from_bottom = 0;
            return;
        }
        let idx = self.transcript.len();
        self.transcript.push(TranscriptEntry::SystemCard {
            title: None,
            tone,
            lines: trimmed,
        });
        self.scroll_from_bottom = 0;
        self.snap_to_entry_top = Some(idx);
    }

    pub fn start_turn(&mut self) {
        self.active_turn = Some(ActiveTurn::default());
        self.working = Some(WorkingBanner::new("Starting turn…", false));
        self.transcript
            .push(TranscriptEntry::Assistant(AssistantBlock {
                model: self.meta.model.clone(),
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
                if let Some(TranscriptEntry::Assistant(block)) = self.transcript.last_mut() {
                    // Replace latest trailing todo card if consecutive, else append.
                    if let Some(AssistantSegment::Todos(prev)) = block.segments.last_mut() {
                        *prev = list;
                    } else {
                        block.segments.push(AssistantSegment::Todos(list));
                    }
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
                if let Some(TranscriptEntry::Assistant(block)) = self.transcript.last_mut() {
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
                if let Some(turn) = self.active_turn.as_mut() {
                    if turn.stream_started_at.is_none() {
                        turn.stream_started_at = Some(now);
                    }
                    turn.pending_stream.push(&chunk);
                    let out = turn.pending_stream.take();
                    if !out.is_empty() {
                        append_assistant_markdown(&mut self.transcript, &out);
                    }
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
                    format!("{} · {bytes} B", tool_display_label(&name))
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

        let (added, removed, inline_note, diff_lines, snippet_lines) =
            parse_tool_note(note.as_deref(), failed);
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
                self.record_modified_file(file_path, added.unwrap_or(0), removed.unwrap_or(0));
            }
        }

        let card = ToolCard {
            label: tool_display_label(&name),
            name,
            detail,
            added,
            removed,
            inline_note,
            diff_lines,
            snippet_lines,
            failed: failed || exit_failed,
            skipped,
            elapsed_secs,
        };
        if let Some(TranscriptEntry::Assistant(block)) = self.transcript.last_mut() {
            block.segments.push(AssistantSegment::Tool(card));
        }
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
            if let Some(TranscriptEntry::Assistant(block)) = self.transcript.last_mut()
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
            append_assistant_markdown(&mut self.transcript, &text);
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
        if let Some(TranscriptEntry::Assistant(block)) = self.transcript.last_mut() {
            block.segments.push(AssistantSegment::ReadGroup(reads));
        }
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
        if let Some(TranscriptEntry::Assistant(block)) = self.transcript.last_mut() {
            block.segments.push(AssistantSegment::Notice {
                icon: icon.to_owned(),
                tone,
                text,
            });
        } else {
            self.push_system_card(None, tone, vec![format!("{icon} {text}")]);
        }
    }
}

fn active_assistant_mut(transcript: &mut [TranscriptEntry]) -> Option<&mut AssistantBlock> {
    transcript.iter_mut().rev().find_map(|entry| match entry {
        TranscriptEntry::Assistant(block) if block.streaming => Some(block),
        _ => None,
    })
}

fn append_assistant_markdown(transcript: &mut [TranscriptEntry], text: &str) {
    if let Some(block) = active_assistant_mut(transcript) {
        if let Some(AssistantSegment::Markdown(existing)) = block.segments.last_mut() {
            existing.push_str(text);
        } else {
            block
                .segments
                .push(AssistantSegment::Markdown(text.to_owned()));
        }
    }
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
            let label = tool_display_label(name);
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

fn is_read_only_tool(name: &str) -> bool {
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

pub fn tool_display_label(name: &str) -> String {
    match name {
        "read_file" => "Read".into(),
        "edit_file" | "multi_edit" | "apply_patch" => "Edit".into(),
        "write_file" => "Write".into(),
        "list_files" => "List".into(),
        "search" => "Search".into(),
        "code_search" => "Code search".into(),
        "shell" => "Run".into(),
        "shell_bg" => "Start job".into(),
        "shell_logs" => "Job logs".into(),
        "shell_stop" => "Stop job".into(),
        "web_fetch" => "Fetch".into(),
        "web_search" => "Web search".into(),
        "lsp" => "LSP".into(),
        "read_skill" => "Skill".into(),
        builder_tools::SUBAGENT_TOOL => "Subagent".into(),
        builder_tools::REVIEW_TOOL => "Review".into(),
        builder_tools::ASK_USER_TOOL => "Question".into(),
        builder_tools::PHASE_HANDOFF_TOOL => "Handoff".into(),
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

type ParsedToolNote = (
    Option<usize>,
    Option<usize>,
    Option<String>,
    Vec<DiffCardLine>,
    Vec<String>,
);

fn parse_tool_note(note: Option<&str>, failed: bool) -> ParsedToolNote {
    let Some(raw) = note.filter(|s| !s.trim().is_empty()) else {
        return (None, None, None, Vec::new(), Vec::new());
    };
    let mut lines = raw.lines();
    let first = lines.next().unwrap_or("").trim();
    let rest: Vec<String> = lines.map(str::to_owned).collect();

    if !failed && let Some((added, removed, rem)) = parse_delta_prefix(first) {
        let inline = (!rem.is_empty()).then(|| rem.to_owned());
        let mut diff_lines = Vec::new();
        for line in rest {
            let kind = if line.starts_with("@@") {
                DiffLineKind::Hunk
            } else if line.starts_with('+') && !line.starts_with("+++") {
                DiffLineKind::Add
            } else if line.starts_with('-') && !line.starts_with("---") {
                DiffLineKind::Del
            } else {
                DiffLineKind::Context
            };
            diff_lines.push(DiffCardLine { kind, text: line });
        }
        return (Some(added), Some(removed), inline, diff_lines, Vec::new());
    }

    if first.starts_with("exit ") && first.len() <= 28 {
        return (None, None, Some(first.to_owned()), Vec::new(), rest);
    }

    if !failed && rest.is_empty() && first.len() <= 36 {
        return (None, None, Some(first.to_owned()), Vec::new(), Vec::new());
    }

    let mut snippets = Vec::with_capacity(1 + rest.len());
    snippets.push(first.to_owned());
    snippets.extend(rest);
    (None, None, None, Vec::new(), snippets)
}

fn parse_delta_prefix(line: &str) -> Option<(usize, usize, &str)> {
    let mut rest = line.trim_start();
    let mut added = None;
    let mut removed = None;
    if let Some(after) = rest.strip_prefix('+') {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            added = after[..digits].parse::<usize>().ok();
            rest = after[digits..].trim_start();
        }
    }
    if let Some(after) = rest.strip_prefix('-') {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            removed = after[..digits].parse::<usize>().ok();
            rest = after[digits..].trim_start();
        }
    }
    if added.is_none() && removed.is_none() {
        return None;
    }
    let rem = rest.strip_prefix('·').map_or(rest, str::trim_start);
    Some((added.unwrap_or(0), removed.unwrap_or(0), rem))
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
        let Some(TranscriptEntry::Assistant(block)) = state.transcript.last() else {
            panic!("expected assistant turn");
        };
        let notice_texts: Vec<&str> = block
            .segments
            .iter()
            .filter_map(|s| match s {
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
                .filter_map(|entry| match entry {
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
                cache_creation_tokens: None,
                timings: None,
            },
        });
        assert_eq!(state.meta.context_used, 80_000);

        // 5. Timings-only main Usage populates turn telemetry via Usage::effective().
        state.apply_agent_event(AgentEvent::Model(ModelEvent::Usage(Usage {
            prompt_tokens: None,
            completion_tokens: None,
            cached_tokens: None,
            cache_creation_tokens: None,
            timings: Some(Timings {
                cache_n: Some(1_500),
                prompt_n: Some(500),
                predicted_n: Some(120),
                prompt_per_second: None,
                predicted_per_second: Some(61.5),
            }),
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

        let Some(TranscriptEntry::Assistant(block)) = state.transcript.last() else {
            panic!("expected assistant block");
        };
        let notices: Vec<&str> = block
            .segments
            .iter()
            .filter_map(|s| match s {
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
                s,
                AssistantSegment::Tool(card) if card.name == builder_tools::SUBAGENT_TOOL && card.failed
            )),
            "failed subagent tool must appear as a ToolCard in the transcript"
        );
    }
}
