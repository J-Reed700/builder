//! Full-screen Ratatui + TachyonFX workspace controller.
//!
//! Coordinates [`TuiState`], [`TuiScreen`], and the modular render pipeline
//! (`render::*`) behind a clean session-scoped handle. When no interactive
//! full-screen session is active (`--plain`, piped I/O, headless `buildog run`,
//! or unit tests), every hook degrades cleanly to a no-op or standard stdio.

pub mod events;
pub mod markdown_lines;
pub mod out;
pub mod render;
pub mod screen;
pub mod state;

use crate::terminal::input::clipboard;
use crate::terminal::ui::{
    self,
    fx::reduced_motion,
    osc_progress::{OscProgressGuard, supports_osc_9_4},
    subagent_dock,
    theme::{self, ThemePreset},
    timeline,
    viewport::ViewportFrame,
};
use builder_app::agent::AgentEvent;
use builder_provider::Event as ModelEvent;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use screen::{HyperlinkLayer, TuiScreen};
use state::{
    ApprovalModalState, AskUserModalState, ClickTarget, DragKind, ModalState, ReviewHeatMarker,
    SessionMeta, SystemTone, TextSelection, TuiState,
};
use std::backtrace::{Backtrace, BacktraceStatus};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

/// Streamed text and 60fps VFX frame budget (~60fps).
const FRAME: Duration = Duration::from_millis(16);
/// Spinner glyph step cadence (keeps braille spinner smooth rather than frantic at 60fps).
const SPINNER_CADENCE: Duration = Duration::from_millis(80);

struct ActiveTui {
    state: TuiState,
    screen: TuiScreen,
    osc_progress: OscProgressGuard,
    links: HyperlinkLayer,
    last_buf: Buffer,
    painted_at: Instant,
    last_spinner_at: Instant,
    last_dock_height: u16,
    last_subagent_ver: u64,
    last_timeline_ver: u64,
    last_dock_width: usize,
    last_dock_sync_at: Instant,
}

impl ActiveTui {
    fn new(state: TuiState, screen: TuiScreen) -> Self {
        let now = Instant::now();
        Self {
            state,
            screen,
            osc_progress: OscProgressGuard::new(console::colors_enabled() && supports_osc_9_4()),
            links: HyperlinkLayer::default(),
            last_buf: Buffer::empty(Rect::default()),
            painted_at: now,
            last_spinner_at: now,
            last_dock_height: 0,
            last_subagent_ver: u64::MAX,
            last_timeline_ver: u64::MAX,
            last_dock_width: 0,
            last_dock_sync_at: now,
        }
    }
}

static ACTIVE: OnceLock<Mutex<Option<ActiveTui>>> = OnceLock::new();

/// Panics while the alternate screen was up, which takes what is printed on it
/// along when it goes.
static PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static HOLD_PANICS: AtomicBool = AtomicBool::new(false);

fn hold_panics() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            if !HOLD_PANICS.load(Ordering::Relaxed) {
                return report(panic);
            }
            let mut text = panic.to_string();
            let trace = Backtrace::capture();
            if trace.status() == BacktraceStatus::Captured {
                text.push_str(&format!("\n{trace}"));
            }
            PANICS.lock().unwrap_or_else(|e| e.into_inner()).push(text);
        }));
    });
    HOLD_PANICS.store(true, Ordering::Relaxed);
}

fn report_held_panics() {
    HOLD_PANICS.store(false, Ordering::Relaxed);
    for text in PANICS.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        eprintln!("{text}");
    }
}

fn slot() -> &'static Mutex<Option<ActiveTui>> {
    ACTIVE.get_or_init(|| Mutex::new(None))
}

/// RAII guard owning the full-screen Ratatui workspace for one interactive chat.
pub struct TuiSession {
    active: bool,
}

impl TuiSession {
    /// Enter full-screen alternate-screen mode and render the initial frame.
    pub fn enter(meta: SessionMeta) -> io::Result<Self> {
        let screen = TuiScreen::enter()?;
        hold_panics();
        let state = TuiState::new(meta);
        let previous = {
            let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
            guard.replace(ActiveTui::new(state, screen))
        };
        drop(previous);
        let session = Self { active: true };
        redraw();
        Ok(session)
    }

    /// Close the full-screen workspace explicitly before printing the final
    /// `Saved. Continue with <id>` summary on the normal shell screen.
    pub fn leave(mut self) {
        self.close_inner();
    }

    fn close_inner(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let dropped = {
            let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        drop(dropped);
        report_held_panics();
    }
}

impl Drop for TuiSession {
    fn drop(&mut self) {
        self.close_inner();
    }
}

/// RAII guard suspending the TUI completely (leaving alt-screen and raw mode)
/// for an external terminal program such as `$EDITOR` (`Ctrl+G`) or cooked prompts.
pub struct ExternalGuard {
    was_active: bool,
}

impl Drop for ExternalGuard {
    fn drop(&mut self) {
        if !self.was_active {
            return;
        }
        let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = guard.as_mut() {
            let _ = active.screen.resume_from_external();
            flush_locked(active);
        }
    }
}

/// Leave alternate screen & raw mode temporarily for an external program.
pub fn suspend_for_external() -> ExternalGuard {
    let detached_screen = {
        let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
        guard.as_mut().and_then(|active| {
            active.osc_progress.suspend();
            active.screen.suspend_for_external()
        })
    };
    let was_active = detached_screen.is_some();
    drop(detached_screen);
    ExternalGuard { was_active }
}

/// Whether the full-screen Ratatui workspace is currently active.
pub fn is_active() -> bool {
    slot().lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// Render a full-screen Ratatui Studio dialog layered over the dimmed live
/// workspace (used by `/model`, `/routing`, `/settings`, `/memory`, `/tasks`,
/// and `/review --panel` so every interactive screen shares one design system).
pub fn render_overlay<F>(paint: F) -> io::Result<()>
where
    F: FnOnce(
        Rect,
        &mut ratatui::buffer::Buffer,
        crate::terminal::ui::theme::Theme,
        bool,
    ) -> Option<(u16, u16)>,
{
    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.as_mut() else {
        return Ok(());
    };
    let (w, h) = active.screen.size();
    let area = Rect::new(0, 0, w, h);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let styled = console::colors_enabled();
    let theme = active.state.theme();
    if styled {
        let _ = render::render_workspace(&active.state, &mut buf, true);
        render::dim_backdrop(&mut buf, area, theme);
    }
    let cursor = paint(area, &mut buf, theme, styled);
    active.screen.flush(&buf, cursor, styled)?;
    active.painted_at = Instant::now();
    Ok(())
}

/// Restore the live workspace immediately after an in-process overlay closes.
pub fn restore_after_overlay() {
    with_active(|active| {
        active.screen.invalidate();
        flush_locked(active);
    });
}

/// RAII guard showing a live animated working banner during async interactive
/// commands (model discovery, profile switch, llama-gate swap) and clearing it
/// automatically on drop.
pub struct WorkingTaskGuard {
    active: bool,
}

impl Drop for WorkingTaskGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        with_active(|active| {
            active.state.working = None;
            flush_locked(active);
        });
    }
}

/// Display a live animated working banner for an async interactive command.
pub fn start_working_task(label: impl Into<String>) -> WorkingTaskGuard {
    let label = label.into();
    let mut active = false;
    with_active(|tui| {
        tui.state.working = Some(state::WorkingBanner::new(label, false));
        flush_locked(tui);
        active = true;
    });
    WorkingTaskGuard { active }
}

/// Advance the working spinner and repaint (used while awaiting network/gate work).
pub fn tick_working() {
    with_active(|active| {
        let min_step = if reduced_motion() {
            SPINNER_CADENCE
        } else {
            FRAME
        };
        if active.state.working.is_some() && active.painted_at.elapsed() >= min_step {
            if active.last_spinner_at.elapsed() >= SPINNER_CADENCE {
                active.state.tick = active.state.tick.wrapping_add(1);
                active.last_spinner_at = Instant::now();
            }
            flush_locked(active);
        }
    });
}

/// Whether the active TUI needs 60fps animation frames right now (returns
/// `false` at quiet idle so idle CPU stays near 0%).
pub fn needs_animation() -> bool {
    let guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .is_some_and(|active| active.state.needs_animation())
}

/// Advance active 60fps VFX / reveal / breathing / toast expiry frames without
/// rebuilding composer buffers when nothing animated is running.
pub fn tick_vfx() {
    with_active(|active| {
        let expired = active.state.expire_toast();
        let animating = active.state.needs_animation();
        if !expired && !animating {
            return;
        }
        let min_step = if reduced_motion() {
            SPINNER_CADENCE
        } else {
            FRAME
        };
        if !expired && active.painted_at.elapsed() < min_step {
            return;
        }
        if active.last_spinner_at.elapsed() >= SPINNER_CADENCE {
            active.state.tick = active.state.tick.wrapping_add(1);
            active.last_spinner_at = Instant::now();
        }
        sync_live_subagent_dock(active);
        flush_locked(active);
    });
}

/// Toggle side-by-side split vs unified inline diff mode and repaint.
pub fn toggle_split_diff() {
    with_active(|active| {
        active.state.toggle_split_diff();
        let mode = if active.state.split_diff {
            "Split diff enabled"
        } else {
            "Unified diff enabled"
        };
        active.state.set_toast(mode);
        flush_locked(active);
    });
}

/// Publish `/review --panel` consensus diff heatmap findings into the workspace.
pub fn set_review_heatmap(markers: Vec<ReviewHeatMarker>) {
    with_active(|active| {
        active.state.set_review_heatmap(markers);
        flush_locked(active);
    });
}

/// Look up the modified file path for a clickable sidebar file row index.
pub fn modified_file_path(index: usize) -> Option<String> {
    let guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .and_then(|active| active.state.modified_files.get(index))
        .map(|f| f.path.clone())
}

/// Show a transient subtle toast in the workspace (e.g. clipboard copy feedback).
pub fn set_toast(message: impl Into<String>) {
    let message = message.into();
    with_active(|active| {
        active.state.set_toast(message);
        flush_locked(active);
    });
}

/// Update top-bar and Mission Control sidebar session metadata.
pub fn sync_meta(meta: SessionMeta) {
    with_active(|active| {
        active.state.meta = meta;
    });
}

/// Record the active todo list (e.g. restored from disk on `resume`).
pub fn set_todos(todos: Option<builder_core::domain::todo::List>) {
    with_active(|active| {
        active.state.todos = todos;
    });
}

/// Append a user message card to the transcript and repaint.
pub fn push_user_message(text: impl Into<String>) {
    let text = text.into();
    with_active(|active| {
        active.state.push_user_message(text);
        flush_locked(active);
    });
}

/// Append a restored assistant answer from disk (used on `buildog resume`).
pub fn push_restored_assistant(markdown: impl Into<String>) {
    let markdown = markdown.into();
    with_active(|active| {
        active.state.push_restored_assistant(markdown);
    });
}

/// Append a titled system card to the transcript and repaint.
pub fn push_system_card(title: Option<String>, tone: SystemTone, lines: Vec<String>) {
    with_active(|active| {
        active.state.push_system_card(title, tone, lines);
        flush_locked(active);
    });
}

/// Append plain or ANSI-styled command output to the transcript and repaint.
pub fn push_output_text(text: &str, tone: SystemTone) {
    with_active(|active| {
        active.state.push_output_text(text, tone);
        flush_locked(active);
    });
}

/// Clear the conversation transcript (`/clear`) and force a clean repaint.
pub fn clear_transcript() {
    with_active(|active| {
        active.state.clear_transcript();
        active.screen.erase();
        flush_locked(active);
    });
}

/// Remove a cancelled pending turn from the TUI transcript (`/cancel`).
pub fn discard_cancelled_turn() {
    with_active(|active| {
        active.state.discard_cancelled_turn();
        flush_locked(active);
    });
}

/// Say that what is shown from here on belongs to the turn that message `seq`
/// of the journal started.
pub fn mark_turn(seq: i64) {
    with_active(|active| active.state.mark_turn(seq));
}

/// Remove what the turns from message `cutoff` of the journal on showed
/// (`/undo`, `/rewind`). Call it before saying what was taken back.
pub fn rewind_to(cutoff: i64) {
    with_active(|active| {
        active.state.rewind_to(cutoff);
        flush_locked(active);
    });
}

/// Mark the start of a new agent turn.
pub fn start_turn() {
    with_active(|active| {
        active.state.composer_active = false;
        // A queued prompt can start a turn while another is being typed.
        load_typeahead(&mut active.state);
        active.state.composer.subagent_dock_lines.clear();
        active.state.composer.panel_lines.clear();
        active.state.composer.tools_label.clear();
        active.state.composer.background_status.clear();
        active.state.start_turn();
        flush_locked(active);
    });
}

/// Deliver a streaming [`AgentEvent`] into the TUI state and repaint. Text
/// that streams in right after a frame waits for the next, or [`tick_turn`].
pub fn on_agent_event(event: AgentEvent) {
    with_active(|active| {
        let text = matches!(
            event,
            AgentEvent::Model(ModelEvent::Delta(_) | ModelEvent::Reasoning(_))
        );
        active.state.apply_agent_event(event);
        if !text || active.painted_at.elapsed() >= FRAME {
            sync_live_subagent_dock(active);
            flush_locked(active);
        }
    });
}

/// Update live turn type-ahead input & queued prompt previews while a turn runs.
pub fn sync_turn_typeahead() {
    with_active(|active| {
        let was_open = active.state.composer.palette_open;
        load_typeahead(&mut active.state);
        if was_open != active.state.composer.palette_open {
            active.screen.invalidate();
        }
        flush_locked(active);
    });
}

fn load_typeahead(state: &mut TuiState) {
    let (draft, cursor, menu, palette_open) = crate::terminal::input::typed_ahead();
    state.live_turn_input = draft;
    state.live_turn_cursor = cursor;
    state.composer.popup_rows = menu;
    state.composer.palette_open = palette_open;
    state.composer.queued_prompts = crate::terminal::input::peek_queued_prompts();
}

/// Advance spinner / TachyonFX 60fps animation clock and refresh live subagent dock during a turn.
pub fn tick_turn() {
    with_active(|active| {
        if active.last_spinner_at.elapsed() >= SPINNER_CADENCE {
            active.state.tick = active.state.tick.wrapping_add(1);
            active.last_spinner_at = Instant::now();
        }
        sync_live_subagent_dock(active);
        flush_locked(active);
    });
}

/// Show how far a compaction outside a turn has got, or that it ended.
pub fn set_compaction(progress: Option<(String, f64)>) {
    with_active(|active| {
        active.state.composer_active = false;
        active.state.tick = active.state.tick.wrapping_add(1);
        active.state.set_compaction(progress);
        flush_locked(active);
    });
}

/// Mark the current agent turn finished.
pub fn finish_turn(interrupted: bool) {
    with_active(|active| {
        let had_palette = active.state.composer.palette_open;
        active.state.finish_turn(interrupted);
        active.state.clear_typeahead();
        if had_palette {
            active.screen.invalidate();
        }
        sync_live_subagent_dock(active);
        flush_locked(active);
    });
}

/// Update whether the pinned composer is currently accepting user input.
pub fn set_composer_active(flag: bool) {
    with_active(|active| {
        active.state.composer_active = flag;
    });
}

/// Update the pinned composer frame and repaint the entire full-screen workspace.
pub fn draw_composer(frame: ViewportFrame) {
    with_active(|active| {
        let was_palette = active.state.composer.palette_open;
        let now_palette = frame.palette_open;
        active.state.composer = frame;
        active.state.composer_active = true;
        if !was_palette && now_palette {
            active.state.modal_opened_at = Some(Instant::now());
        } else if was_palette && !now_palette && active.state.modal.is_none() {
            active.state.modal_opened_at = None;
        }
        if active.last_spinner_at.elapsed() >= SPINNER_CADENCE {
            active.state.tick = active.state.tick.wrapping_add(1);
            active.last_spinner_at = Instant::now();
        }
        flush_locked(active);
    });
}

/// Trigger a full repaint (e.g. after resize, `/theme`, or scroll).
pub fn redraw() {
    with_active(|active| {
        flush_locked(active);
    });
}

/// Mark the next flush to redraw all rows without emitting an extra frame now.
pub fn invalidate() {
    with_active(|active| {
        active.screen.invalidate();
    });
}

/// Mark only the pinned bottom composer and docked panels dirty for the next flush.
pub fn invalidate_composer() {
    with_active(|active| {
        let (_, height) = active.screen.size();
        let below = height.saturating_sub(render::grid::header_rows(height));
        let current_dock = render::composer::Dock::plan(&active.state, below).height();
        let rows = usize::from(active.last_dock_height.max(current_dock)).max(1);
        active.screen.invalidate_bottom(rows);
    });
}

/// Force a complete repaint of all rows (e.g. after theme switch or turn resize).
pub fn force_redraw() {
    with_active(|active| {
        active.screen.invalidate();
        flush_locked(active);
    });
}

/// Toggle visibility of the right-hand Mission Control sidebar (`Ctrl+B`).
pub fn toggle_sidebar() {
    with_active(|active| {
        active.state.toggle_sidebar();
        flush_locked(active);
    });
}

/// Scroll the transcript upward by `lines`. The caller repaints, once for all
/// the input that is waiting.
pub fn scroll_up(lines: usize) {
    with_active(|active| active.state.scroll_up(lines));
}

/// Scroll the transcript downward by `lines`; the caller repaints.
pub fn scroll_down(lines: usize) {
    with_active(|active| active.state.scroll_down(lines));
}

/// Snap the transcript back to the bottom (auto-follow mode).
pub fn scroll_to_bottom() {
    with_active(|active| {
        active.state.scroll_to_bottom();
        flush_locked(active);
    });
}

/// Handle mouse wheel, click, drag-to-resize sidebar, interactive scrollbar
/// scrubbing, clickable popup/palette/modal/sidebar/diff rows, and
/// copy-on-select (`OSC 52` + toast) under `?1002h` drag tracking.
pub fn handle_mouse(ev: MouseEvent) -> Option<ClickTarget> {
    let mut clicked = None;
    with_active(|active| match ev.kind {
        MouseEventKind::ScrollUp => {
            active.state.scroll_up(3);
        }
        MouseEventKind::ScrollDown => {
            active.state.scroll_down(3);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            // Iterate in reverse so floating modals & specific buttons beat broad containers.
            let target = active
                .state
                .hit_regions
                .iter()
                .rev()
                .find(|r| r.contains(ev.column, ev.row))
                .map(|r| r.target);
            if let Some(target) = target {
                active.state.selection = None;
                clicked = Some(target);
                match target {
                    ClickTarget::ToggleSidebar => {
                        active.state.toggle_sidebar();
                        active.screen.invalidate();
                    }
                    ClickTarget::SidebarDivider => {
                        active.state.drag = Some(DragKind::SidebarResize);
                    }
                    ClickTarget::Scrollbar => {
                        active.state.drag = Some(DragKind::Scrollbar);
                        scrub_scrollbar(&mut active.state, ev.row);
                    }
                    ClickTarget::ToggleDiff(entry_id, seg_id) => {
                        active.state.toggle_diff_expanded(entry_id, seg_id);
                    }
                    ClickTarget::ToggleSplitDiff => {
                        active.state.toggle_split_diff();
                    }
                    ClickTarget::TogglePalette
                    | ClickTarget::ToggleTools
                    | ClickTarget::ToggleAgents
                    | ClickTarget::SidebarFile(_)
                    | ClickTarget::PopupRow(_)
                    | ClickTarget::ModalOption(_)
                    | ClickTarget::ApprovalChoice(_) => {}
                    ClickTarget::JumpLatest => active.state.scroll_to_bottom(),
                    ClickTarget::CycleTheme => {
                        let cur = theme::current_preset();
                        let next_idx = (cur as usize + 1) % ThemePreset::ALL.len();
                        theme::set_preset(ThemePreset::ALL[next_idx]);
                        active.screen.invalidate();
                    }
                }
            } else if active.state.modal.is_none()
                && !active.state.composer.palette_open
                && rect_contains(active.state.transcript_area, ev.column, ev.row)
            {
                active.state.drag = Some(DragKind::TextSelect);
                active.state.selection = Some(TextSelection {
                    anchor: (ev.column, ev.row),
                    focus: (ev.column, ev.row),
                    active: true,
                });
            } else {
                active.state.selection = None;
                active.state.drag = None;
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => match active.state.drag {
            Some(DragKind::SidebarResize) => {
                let (w, _) = active.screen.size();
                let desired = w.saturating_sub(ev.column);
                let next_w = render::grid::clamp_sidebar_width(w, desired);
                if next_w != active.state.sidebar_width {
                    active.state.sidebar_width = next_w;
                    active.screen.invalidate();
                }
            }
            Some(DragKind::Scrollbar) => {
                scrub_scrollbar(&mut active.state, ev.row);
            }
            Some(DragKind::TextSelect) => {
                if let Some(sel) = active.state.selection.as_mut() {
                    sel.focus = (ev.column, ev.row);
                }
            }
            None => {}
        },
        MouseEventKind::Up(MouseButton::Left) => {
            if active.state.drag == Some(DragKind::TextSelect)
                && let Some(sel) = active.state.selection.take()
                && sel.is_non_empty()
            {
                let copied =
                    extract_selected_text(&active.last_buf, active.state.transcript_area, sel);
                if !copied.is_empty() {
                    let _ = clipboard::write_osc_52(&copied);
                    let chars = copied.chars().count();
                    active
                        .state
                        .set_toast(format!("✓ Copied {chars} chars to clipboard"));
                }
            }
            active.state.drag = None;
        }
        _ => {}
    });
    clicked
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    col >= rect.left() && col < rect.right() && row >= rect.top() && row < rect.bottom()
}

fn scrub_scrollbar(state: &mut TuiState, row: u16) {
    let area = state.transcript_area;
    let total = state.last_view.total_lines;
    let viewport_h = state.last_view.height.max(1);
    let max_scroll = total.saturating_sub(viewport_h);
    if max_scroll == 0 || area.height <= 1 {
        state.scroll_to_bottom();
        return;
    }
    let rel = usize::from(row.saturating_sub(area.top()).min(area.height - 1));
    let top_index = rel * max_scroll / usize::from(area.height - 1);
    state.snap_to_entry_top = None;
    state.scroll_from_bottom = max_scroll.saturating_sub(top_index);
}

fn extract_selected_text(buf: &Buffer, bounds: Rect, sel: TextSelection) -> String {
    let ((sx, sy), (ex, ey)) = sel.ordered();
    let clipped = buf.area().intersection(bounds);
    if clipped.is_empty() {
        return String::new();
    }
    let mut lines = Vec::new();
    for y in sy.max(clipped.top())..=ey.min(clipped.bottom().saturating_sub(1)) {
        let row_start = if y == sy {
            sx.max(clipped.left())
        } else {
            clipped.left()
        };
        let row_end = if y == ey {
            ex.min(clipped.right().saturating_sub(1))
        } else {
            clipped.right().saturating_sub(1)
        };
        let mut row = String::new();
        let mut skip_cols = 0usize;
        for x in row_start..=row_end {
            if skip_cols > 0 {
                skip_cols -= 1;
                continue;
            }
            if let Some(cell) = buf.cell((x, y))
                && cell.diff_option != ratatui::buffer::CellDiffOption::Skip
            {
                let sym = cell.symbol();
                row.push_str(sym);
                let w = unicode_width::UnicodeWidthStr::width(sym);
                skip_cols = w.saturating_sub(1);
            }
        }
        lines.push(row.trim_end().to_owned());
    }
    lines.join("\n").trim().to_owned()
}

/// Switch active terminal theme preset and immediately redraw the workspace.
pub fn set_theme_preset(preset: ThemePreset) {
    theme::set_preset(preset);
    force_redraw();
}

/// Open or update the floating Permission Approval modal and repaint.
pub fn set_approval_modal(modal: Option<ApprovalModalState>) {
    with_active(|active| {
        let was_open = active.state.modal.is_some();
        active.state.modal = modal.map(ModalState::Approval);
        active.state.composer.popup_rows.clear();
        if !was_open && active.state.modal.is_some() {
            active.state.modal_opened_at = Some(Instant::now());
        } else if active.state.modal.is_none() {
            active.state.modal_opened_at = None;
            active.screen.invalidate();
        }
        flush_locked(active);
    });
}

/// Open or update the floating `ask_user` modal and repaint.
pub fn set_ask_user_modal(modal: Option<AskUserModalState>) {
    with_active(|active| {
        let was_open = active.state.modal.is_some();
        active.state.modal = modal.map(ModalState::AskUser);
        active.state.composer.popup_rows.clear();
        if !was_open && active.state.modal.is_some() {
            active.state.modal_opened_at = Some(Instant::now());
        } else if active.state.modal.is_none() {
            active.state.modal_opened_at = None;
            active.screen.invalidate();
        }
        flush_locked(active);
    });
}

/// Cells of the column the conversation and the composer share.
pub fn column_width() -> usize {
    editor_width() + usize::from(render::grid::TEXT_MARGIN)
}

/// How wide `/help`, `/status` and other panels are laid out.
pub fn panel_width() -> usize {
    if is_active() {
        // The margin on the right of a panel is outside the column.
        column_width() + usize::from(render::grid::TEXT_INSET)
    } else {
        ui::panel::width()
    }
}

/// Cells of one line of the composer's input.
pub fn editor_width() -> usize {
    let guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    let (width, height, sidebar, sidebar_w) =
        guard
            .as_ref()
            .map_or((100, 32, false, render::grid::SIDEBAR_WIDTH), |active| {
                let (width, height) = active.screen.size();
                (
                    width,
                    height,
                    active.state.sidebar_open,
                    active.state.sidebar_width,
                )
            });
    render::grid::editor_width_with_sidebar(width, height, sidebar, sidebar_w)
}

/// Current terminal width for formatting cards/panels inside TUI mode.
pub fn terminal_size() -> (u16, u16) {
    let guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .map_or((100, 32), |active| active.screen.size())
}

fn with_active(f: impl FnOnce(&mut ActiveTui)) {
    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = guard.as_mut() {
        f(active);
    }
}

fn sync_live_subagent_dock(active: &mut ActiveTui) {
    let (width, height) = active.screen.size();
    let col_width = render::grid::editor_width_with_sidebar(
        width,
        height,
        active.state.sidebar_open,
        active.state.sidebar_width,
    ) + usize::from(render::grid::TEXT_MARGIN);
    let sub_ver = subagent_dock::session_version();
    let tl_ver = timeline::session_version();
    let active_tick = subagent_dock::has_active_entries()
        && active.last_dock_sync_at.elapsed() >= Duration::from_millis(250);
    if sub_ver == active.last_subagent_ver
        && tl_ver == active.last_timeline_ver
        && col_width == active.last_dock_width
        && !active_tick
    {
        return;
    }
    active.last_subagent_ver = sub_ver;
    active.last_timeline_ver = tl_ver;
    active.last_dock_width = col_width;
    active.last_dock_sync_at = Instant::now();

    let theme = active.state.theme();
    let styled = console::colors_enabled();
    let composer = &mut active.state.composer;
    composer.subagent_dock_lines =
        subagent_dock::render_session_dock_lines_in_workspace(col_width, theme, styled, None);
    composer.agents_label = subagent_dock::session_label();
    composer.panel_lines = timeline::session_timeline_lines(col_width, theme, styled);
    composer.tools_label = timeline::session_timeline_label();
}

/// Synchronize native `OSC 9;4` terminal taskbar/tab progress bar with `TuiState`.
fn sync_osc_progress(state: &TuiState, guard: &mut OscProgressGuard) {
    if matches!(state.modal, Some(ModalState::Approval(_))) || state.is_paused() {
        guard.set_paused(None);
        return;
    }
    if let Some(work) = &state.working {
        if let Some(frac) = work.progress_fraction {
            let pct = (frac.clamp(0.0, 1.0) * 100.0).round() as u8;
            guard.set_normal(pct);
        } else {
            guard.set_indeterminate();
        }
        return;
    }
    if state.turn_started_at().is_some() {
        guard.set_indeterminate();
        return;
    }
    if state.last_turn_failed {
        guard.set_error(None);
        return;
    }
    guard.clear();
}

fn flush_locked(active: &mut ActiveTui) {
    sync_osc_progress(&active.state, &mut active.osc_progress);
    let (width, height) = active.screen.size();
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    let styled = console::colors_enabled();
    let out =
        render::render_workspace_with_links(&active.state, &mut buf, &mut active.links, styled);
    active.last_dock_height = out.dock_height;
    active.state.last_view = out.transcript;
    active.state.transcript_area = out.transcript_area;
    active.state.scroll_from_bottom = out.transcript.scroll_from_bottom;
    active.state.snap_to_entry_top = None;
    active.state.hit_regions = out.hit_regions;
    let _ = active
        .screen
        .flush_with_links(&buf, Some(&active.links), out.cursor, styled);
    active.last_buf = buf;
    active.painted_at = Instant::now();
}

#[cfg(test)]
mod tests {
    use super::render::render_workspace;
    use super::state::{ApprovalModalState, SessionMeta, SystemTone, TuiState};
    use crate::terminal::ui::theme::ThemePreset;
    use builder_app::agent::{AgentEvent, ApprovalMode};
    use builder_core::domain::protocol::Usage;
    use builder_provider::Event as ModelEvent;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use std::path::PathBuf;

    fn sample_meta() -> SessionMeta {
        SessionMeta {
            profile: "qwen".into(),
            model: "qwen3-coder".into(),
            effort: Some("high".into()),
            workspace: PathBuf::from("/tmp/acme"),
            workspace_short: "~/acme".into(),
            branch: Some("main".into()),
            session_id: "04a938db1234".into(),
            approval: Some(ApprovalMode::Trust),
            approval_label: "auto · all tools approved".into(),
            plan_mode: false,
            paused: false,
            context: None,
            context_used: 18_400,
            context_limit: Some(131_072),
            routing_summary: vec![
                ("Plan".into(), "muse-glimmer-30b".into()),
                ("Impl".into(), "qwen4-35b".into()),
            ],
            review_panel: vec![
                "muse-glimmer-30b".into(),
                "nemotron-70b".into(),
                "qwen3.8-27b".into(),
            ],
        }
    }

    fn buffer_plain_text(buf: &Buffer) -> String {
        let area = *buf.area();
        let mut out = String::new();
        for y in area.top()..area.bottom() {
            let mut row = String::new();
            for x in area.left()..area.right() {
                if let Some(cell) = buf.cell((x, y)) {
                    row.push_str(cell.symbol());
                }
            }
            out.push_str(row.trim_end());
            out.push('\n');
        }
        out
    }

    #[test]
    fn a_wide_terminal_has_the_welcome_and_the_sidebar() {
        let state = TuiState::new(sample_meta());
        let mut buf = Buffer::empty(Rect::new(0, 0, 140, 40));
        let out = render_workspace(&state, &mut buf, true);
        let text = buffer_plain_text(&buf);
        for shown in [
            "Buildog",
            "/plan",
            "Context",
            "Routing",
            "Review",
            "1. muse-glimmer-30b",
            "2. nemotron-70b",
            "3. qwen3.8-27b",
            "Session 04a938db",
        ] {
            assert!(text.contains(shown), "{shown}\n{text}");
        }
        assert!(text.contains("Ask Buildog"));
        assert!(!out.hit_regions.is_empty());
    }

    #[test]
    fn streams_turn_with_inline_diff_card_and_tracks_modified_files_in_sidebar() {
        let mut state = TuiState::new(sample_meta());
        state.push_user_message("fix the token expiry bug");
        state.start_turn();
        state.apply_agent_event(AgentEvent::Model(ModelEvent::Reasoning(
            "Checking strict greater-than boundary".into(),
        )));
        state.apply_agent_event(AgentEvent::Model(ModelEvent::Delta(
            "I will fix `is_expired`.".into(),
        )));
        state.apply_agent_event(AgentEvent::ToolStarted {
            name: "edit_file".into(),
            detail: "src/auth.rs".into(),
        });
        state.apply_agent_event(AgentEvent::ToolFinished {
            name: "edit_file".into(),
            detail: "src/auth.rs".into(),
            note: Some("+1 -1\n-    age > TOKEN_TTL\n+    age >= TOKEN_TTL".into()),
            failed: false,
        });
        state.apply_agent_event(AgentEvent::Model(ModelEvent::Usage(Usage {
            prompt_tokens: Some(18_400),
            completion_tokens: Some(420),
            cached_tokens: Some(8_000),
            ..Usage::default()
        })));
        state.finish_turn(false);

        assert_eq!(state.modified_files.len(), 1);
        assert_eq!(state.modified_files[0].path, "src/auth.rs");
        assert_eq!(state.modified_files[0].added, 1);
        assert_eq!(state.modified_files[0].removed, 1);

        let mut buf = Buffer::empty(Rect::new(0, 0, 140, 42));
        render_workspace(&state, &mut buf, true);
        let text = buffer_plain_text(&buf);
        assert!(text.contains("fix the token expiry bug"));
        assert!(text.contains("Files"));
        assert!(text.contains("src/auth.rs"));
        assert!(text.contains("age >= TOKEN_TTL"));
    }

    #[test]
    fn renders_floating_approval_modal_over_dimmed_canvas() {
        let mut state = TuiState::new(sample_meta());
        state.push_system_card(
            Some("Status".into()),
            SystemTone::Accent,
            vec!["Ready".into()],
        );
        state.modal = Some(super::state::ModalState::Approval(ApprovalModalState {
            title: "Approval required".into(),
            subtitle: Some("Edit file  src/auth.rs  +1 -1".into()),
            body_lines: std::sync::Arc::new(vec![
                "-    age > TOKEN_TTL".into(),
                "+    age >= TOKEN_TTL".into(),
            ]),
            scroll: 0,
            choices: vec!["[y] Allow · [a] Always · [n] Deny · [r] Deny and say why".into()],
            hunk_status: Some("Hunk 1/2 ✓ · 2 of 2 go in · ↑↓ choose · Space on/off".into()),
            prompt: "Type a letter, then Enter [n]:".into(),
            typed: "y".into(),
            error_note: None,
        }));
        let mut buf = Buffer::empty(Rect::new(0, 0, 120, 36));
        let out = render_workspace(&state, &mut buf, true);
        let text = buffer_plain_text(&buf);
        assert!(text.contains("Approval required"));
        assert!(text.contains("Hunk 1/2"));
        assert!(text.contains("Type a letter, then Enter [n]: y"));
        assert!(out.cursor.is_some());
    }

    /// Nothing touches the composer, and everything around it has its edges.
    #[test]
    fn the_composer_stays_clear_of_what_is_around_it() {
        let mut state = TuiState::new(sample_meta());
        state.push_user_message("fix it");
        state.start_turn();
        state.composer.queued_prompts = vec!["then the changelog".into()];
        for (width, height) in [(80, 24), (150, 44), (244, 60)] {
            let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
            render_workspace(&state, &mut buf, true);
            let text = buffer_plain_text(&buf);
            let lines: Vec<&str> = text.lines().collect();
            let rail = lines.iter().rposition(|l| l.contains('▌')).unwrap();
            let edge = lines[rail].chars().position(|c| c == '▌').unwrap();
            let first_at = |row: usize| lines[row].chars().skip(edge).take(3).collect::<String>();
            assert_eq!(first_at(rail - 1), "▄▄▄", "{text}");
            assert_eq!(first_at(rail + 1), "▀▀▀", "{text}");
            assert_eq!(first_at(rail - 2), "↳ t", "{text}");
            assert!(!text.contains("Paused"), "{text}");
        }
    }

    #[test]
    fn handles_tiny_terminals_without_panicking() {
        let state = TuiState::new(sample_meta());
        for (w, h) in [(1, 1), (12, 4), (20, 5), (44, 18), (80, 24), (200, 52)] {
            let mut buf = Buffer::empty(Rect::new(0, 0, w, h));
            let _ = render_workspace(&state, &mut buf, true);
            let _ = render_workspace(&state, &mut buf, false);
        }
        assert!(ThemePreset::parse("tokyonight").is_some());
    }

    #[test]
    fn a_scrolled_up_view_stays_on_its_lines_while_an_answer_streams_in() {
        let mut state = TuiState::new(sample_meta());
        state.push_user_message("explain");
        state.start_turn();
        let frame = |state: &mut TuiState| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 140, 30));
            let out = render_workspace(state, &mut buf, true);
            state.last_view = out.transcript;
            state.scroll_from_bottom = out.transcript.scroll_from_bottom;
            let text = buffer_plain_text(&buf);
            let first = text.lines().find_map(|l| l.split("step ").nth(1));
            first.map(|l| l.split_whitespace().next().unwrap_or("").to_owned())
        };
        let say = |state: &mut TuiState, steps: std::ops::Range<usize>| {
            for step in steps {
                let line = format!("- step {step}\n");
                state.apply_agent_event(AgentEvent::Model(ModelEvent::Delta(line)));
            }
        };
        say(&mut state, 0..80);
        frame(&mut state);
        state.scroll_up(20);
        let reading = frame(&mut state);
        assert!(reading.is_some());

        say(&mut state, 80..120);
        state.push_output_text("Queued: next", SystemTone::Info);
        assert_eq!(frame(&mut state), reading);

        state.scroll_to_bottom();
        assert_ne!(frame(&mut state), reading);
        assert_eq!(state.scroll_from_bottom, 0);
    }

    #[test]
    fn close_inner_and_suspend_for_external_never_deadlock_when_menu_depth_is_two() {
        use super::{ActiveTui, TuiScreen, TuiSession, is_active, slot, suspend_for_external};
        use crate::terminal::input::menu;
        use std::sync::mpsc;
        use std::time::Duration;

        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            // 1. Exercise `suspend_for_external` while `menu::DEPTH == 2`.
            {
                let outer = menu::Screen::synthetic_for_test();
                let _overlay = menu::Screen::synthetic_for_test();
                {
                    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(ActiveTui::new(
                        TuiState::new(sample_meta()),
                        TuiScreen::synthetic_for_test(outer),
                    ));
                }
                let ext = suspend_for_external();
                assert!(ext.was_active);
                // A nested suspend while already suspended must be a no-op so
                // dropping the inner guard does not prematurely resume the TUI.
                let nested = suspend_for_external();
                assert!(!nested.was_active);
                drop(nested);
                assert!(
                    slot()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        .is_some_and(|active| active.screen.is_suspended()),
                    "dropping an inner ExternalGuard must leave the TUI suspended"
                );
                // Clear `ACTIVE` before `ext` drops so headless test does not call enable_raw_mode.
                let dropped = slot().lock().unwrap_or_else(|e| e.into_inner()).take();
                drop(dropped);
                drop(ext);
            }

            // 2. Exercise `TuiSession::close_inner` while `menu::DEPTH == 2`.
            {
                let outer = menu::Screen::synthetic_for_test();
                let _overlay = menu::Screen::synthetic_for_test();
                {
                    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(ActiveTui::new(
                        TuiState::new(sample_meta()),
                        TuiScreen::synthetic_for_test(outer),
                    ));
                }
                let mut session = TuiSession { active: true };
                session.close_inner();
                assert!(!is_active());
            }
            let _ = done_tx.send(());
        });

        done_rx.recv_timeout(Duration::from_secs(3)).expect(
            "TUI close_inner / suspend_for_external deadlocked on ACTIVE lock with menu DEPTH == 2",
        );
    }

    #[test]
    fn osc_9_4_progress_transitions_across_tui_states() {
        use crate::terminal::ui::osc_progress::OscProgressGuard;
        use std::sync::{Arc, Mutex};

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut guard = OscProgressGuard::with_recorder(true, Arc::clone(&log));
        let mut state = TuiState::new(sample_meta());

        // Idle -> no progress emitted.
        super::sync_osc_progress(&state, &mut guard);
        assert!(log.lock().unwrap().is_empty());

        // Start turn -> Indeterminate.
        state.start_turn();
        super::sync_osc_progress(&state, &mut guard);
        // Compaction progress -> Normal(45%).
        state.set_compaction(Some(("condensing".into(), 0.45)));
        super::sync_osc_progress(&state, &mut guard);
        // Approval modal -> Paused.
        state.modal = Some(super::state::ModalState::Approval(ApprovalModalState {
            title: "Approve".into(),
            subtitle: None,
            body_lines: Arc::default(),
            scroll: 0,
            choices: Vec::new(),
            hunk_status: None,
            prompt: String::new(),
            typed: String::new(),
            error_note: None,
        }));
        super::sync_osc_progress(&state, &mut guard);
        // Failed turn finished -> Error.
        state.modal = None;
        state.working = None;
        state.last_turn_failed = true;
        state.finish_turn(false);
        super::sync_osc_progress(&state, &mut guard);
        // Recovered idle -> Clear.
        state.last_turn_failed = false;
        super::sync_osc_progress(&state, &mut guard);

        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "\x1b]9;4;3\x07",
                "\x1b]9;4;1;45\x07",
                "\x1b]9;4;4\x07",
                "\x1b]9;4;2\x07",
                "\x1b]9;4;0\x07",
            ]
        );
    }

    #[test]
    fn sidebar_context_anatomy_telemetry_hud_and_review_heatmap_render_cleanly() {
        use builder_core::domain::context::ContextAccounting;

        let mut meta = sample_meta();
        meta.set_context(ContextAccounting {
            conversation: 32_000,
            images: 4_000,
            overhead: 8_000,
            reserved_output: 6_000,
            window: 100_000,
            compact_at_percent: 80,
            calibrated: true,
        });
        let mut state = TuiState::new(meta);
        state.push_tok_per_sec(120.0);
        state.push_tok_per_sec(240.0);
        state.push_tok_per_sec(360.0);
        state.set_review_heatmap(vec![super::state::ReviewHeatMarker {
            path: "src/auth.rs".into(),
            line: Some(12),
            reviewers_flagged: 2,
            reviewers_total: 3,
            severity: "Major".into(),
            summary: "Boundary check off-by-one".into(),
        }]);
        state.push_user_message("fix auth");
        state.start_turn();
        state.apply_agent_event(AgentEvent::ToolFinished {
            name: "edit_file".into(),
            detail: "src/auth.rs".into(),
            note: Some("+1 -1\n-    age > TOKEN_TTL\n+    age >= TOKEN_TTL".into()),
            failed: false,
        });
        state.finish_turn(false);

        let mut buf = Buffer::empty(Rect::new(0, 0, 150, 44));
        let mut links = super::screen::HyperlinkLayer::new(*buf.area());
        let out = super::render::render_workspace_with_links(&state, &mut buf, &mut links, true);
        let text = buffer_plain_text(&buf);
        assert!(text.contains("Sys"), "context legend missing:\n{text}");
        assert!(text.contains("360 tok/s"), "telemetry HUD missing:\n{text}");
        assert!(
            text.contains("2/3 review"),
            "heatmap badge missing:\n{text}"
        );
        assert!(
            text.contains("[split]"),
            "split diff badge missing:\n{text}"
        );
        assert!(
            links.has_links(),
            "expected OSC 8 file links in HyperlinkLayer"
        );
        assert!(
            out.hit_regions
                .iter()
                .any(|r| r.target == super::state::ClickTarget::SidebarDivider)
        );
    }
}
