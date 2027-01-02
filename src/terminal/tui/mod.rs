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

use crate::terminal::ui::{
    self, subagent_dock,
    theme::{self, ThemePreset},
    timeline,
    viewport::ViewportFrame,
};
use builder_app::agent::AgentEvent;
use builder_provider::Event as ModelEvent;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use screen::TuiScreen;
use state::{
    ApprovalModalState, AskUserModalState, ClickTarget, ModalState, SessionMeta, SystemTone,
    TuiState,
};
use std::backtrace::{Backtrace, BacktraceStatus};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

/// Streamed text arriving faster than this shares a repaint.
const FRAME: Duration = Duration::from_millis(16);

struct ActiveTui {
    state: TuiState,
    screen: TuiScreen,
    painted_at: Instant,
    last_dock_height: u16,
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
            guard.replace(ActiveTui {
                state,
                screen,
                painted_at: Instant::now(),
                last_dock_height: 0,
            })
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
        guard
            .as_mut()
            .and_then(|active| active.screen.suspend_for_external())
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
        if active.state.working.is_some()
            && active.painted_at.elapsed() >= Duration::from_millis(60)
        {
            active.state.tick = active.state.tick.wrapping_add(1);
            flush_locked(active);
        }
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

/// Advance spinner / TachyonFX animation clock and refresh live subagent dock during a turn.
pub fn tick_turn() {
    with_active(|active| {
        active.state.tick = active.state.tick.wrapping_add(1);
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
        active.state.composer = frame;
        active.state.composer_active = true;
        active.state.tick = active.state.tick.wrapping_add(1);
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

/// Handle a mouse wheel or click event on the full-screen workspace. The
/// caller repaints: a trackpad sends far more events than there are frames,
/// and painting each one leaves the view trailing behind the fingers.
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
            let target = active
                .state
                .hit_regions
                .iter()
                .find(|r| r.contains(ev.column, ev.row))
                .map(|r| r.target);
            if let Some(target) = target {
                clicked = Some(target);
                match target {
                    ClickTarget::ToggleSidebar => {
                        active.state.toggle_sidebar();
                        active.screen.invalidate();
                    }
                    ClickTarget::TogglePalette
                    | ClickTarget::ToggleTools
                    | ClickTarget::ToggleAgents => {}
                    ClickTarget::JumpLatest => active.state.scroll_to_bottom(),
                    ClickTarget::CycleTheme => {
                        let cur = theme::current_preset();
                        let next_idx = (cur as usize + 1) % ThemePreset::ALL.len();
                        theme::set_preset(ThemePreset::ALL[next_idx]);
                        active.screen.invalidate();
                    }
                }
            }
        }
        _ => {}
    });
    clicked
}

/// Switch active terminal theme preset and immediately redraw the workspace.
pub fn set_theme_preset(preset: ThemePreset) {
    theme::set_preset(preset);
    force_redraw();
}

/// Open or update the floating Permission Approval modal and repaint.
pub fn set_approval_modal(modal: Option<ApprovalModalState>) {
    with_active(|active| {
        active.state.modal = modal.map(ModalState::Approval);
        active.state.composer.popup_rows.clear();
        if active.state.modal.is_none() {
            active.screen.invalidate();
        }
        flush_locked(active);
    });
}

/// Open or update the floating `ask_user` modal and repaint.
pub fn set_ask_user_modal(modal: Option<AskUserModalState>) {
    with_active(|active| {
        active.state.modal = modal.map(ModalState::AskUser);
        active.state.composer.popup_rows.clear();
        if active.state.modal.is_none() {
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
    let (width, height, sidebar) = guard.as_ref().map_or((100, 32, false), |active| {
        let (width, height) = active.screen.size();
        (width, height, active.state.sidebar_open)
    });
    render::grid::editor_width(width, height, sidebar)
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
    let width = render::grid::editor_width(width, height, active.state.sidebar_open)
        + usize::from(render::grid::TEXT_MARGIN);
    let theme = active.state.theme();
    let styled = console::colors_enabled();
    let composer = &mut active.state.composer;
    composer.subagent_dock_lines =
        subagent_dock::render_session_dock_lines_in_workspace(width, theme, styled, None);
    composer.agents_label = subagent_dock::session_label();
    composer.panel_lines = timeline::session_timeline_lines(width, theme, styled);
    composer.tools_label = timeline::session_timeline_label();
}

fn flush_locked(active: &mut ActiveTui) {
    let (width, height) = active.screen.size();
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    let styled = console::colors_enabled();
    let out = render::render_workspace(&active.state, &mut buf, styled);
    active.last_dock_height = out.dock_height;
    active.state.last_view = out.transcript;
    active.state.scroll_from_bottom = out.transcript.scroll_from_bottom;
    active.state.snap_to_entry_top = None;
    active.state.hit_regions = out.hit_regions;
    let _ = active.screen.flush(&buf, out.cursor, styled);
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
        use std::time::{Duration, Instant};

        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            // 1. Exercise `suspend_for_external` while `menu::DEPTH == 2`.
            {
                let outer = menu::Screen::synthetic_for_test();
                let _overlay = menu::Screen::synthetic_for_test();
                {
                    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(ActiveTui {
                        state: TuiState::new(sample_meta()),
                        screen: TuiScreen::synthetic_for_test(outer),
                        painted_at: Instant::now(),
                        last_dock_height: 0,
                    });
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
                    *guard = Some(ActiveTui {
                        state: TuiState::new(sample_meta()),
                        screen: TuiScreen::synthetic_for_test(outer),
                        painted_at: Instant::now(),
                        last_dock_height: 0,
                    });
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
}
