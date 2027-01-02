//! The dock at the bottom of the column. From the top: the tools of the last
//! turn when they are open, what is being done now, queued messages, the
//! composer, the agents when they are open, and the footer. The `/` and `@`
//! menus lie over the conversation, so opening one moves nothing.

use super::grid::{Ink, TEXT_INSET, TEXT_MARGIN, column, put, put_right};
use crate::terminal::tui::markdown_lines::{ansi_to_ratatui_line, fit_around, fit_cells};
use crate::terminal::tui::state::{ClickTarget, HitRegion, ModalState, TuiState};
use crate::terminal::ui::{
    format::{SPINNER_FRAMES, format_duration},
    fx::breathing_color,
    safe,
    theme::Theme,
    viewport::{EditorSegment, PopupRow, SegmentKind},
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color as RColor;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const MAX_EDITOR_ROWS: usize = 6;
const MAX_QUEUED_ROWS: usize = 3;
const MAX_PANEL_ROWS: usize = 10;
const MAX_AGENT_ROWS: usize = 8;
const MAX_POPUP_ROWS: usize = 9;
/// Fewer rows than this below the header leave out the space between parts.
const ROOMY_ROWS: u16 = 14;
/// Fewer than this leave out the gap below the conversation too.
const TIGHT_ROWS: u16 = 8;

/// How many rows each part of the dock gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dock {
    /// An empty row that keeps the conversation off all of this.
    gap: bool,
    panel: usize,
    /// Kept while there is nothing to say, so that a turn that starts or ends
    /// moves nothing.
    activity: bool,
    queued: usize,
    /// The rows above and below the composer's text.
    padded: bool,
    editor: usize,
    agents: usize,
}

impl Dock {
    /// Share out the `rows` below the header, of which the conversation keeps
    /// a few. What is being written comes first.
    pub fn plan(state: &TuiState, rows: u16) -> Self {
        let frame = &state.composer;
        let roomy = rows >= ROOMY_ROWS;
        let activity = roomy || Activity::of(state).is_some();
        let gap = rows >= TIGHT_ROWS;
        // One row of input and the footer always.
        let fixed = 2 + usize::from(gap) + usize::from(activity) + if roomy { 2 } else { 0 };
        let mut left = usize::from(rows).saturating_sub(3 + fixed);
        let mut take = |wanted: usize| {
            let taken = wanted.min(left);
            left -= taken;
            taken
        };
        let editor = 1 + take(frame.editor_lines.len().clamp(1, MAX_EDITOR_ROWS) - 1);
        let queued = take(frame.queued_prompts.len().min(MAX_QUEUED_ROWS));
        // An open list is followed by an empty row.
        let mut list = |wanted: usize| match wanted {
            0 => 0,
            _ => take(wanted + 1).saturating_sub(1),
        };
        let agents = list(frame.subagent_dock_lines.len().min(MAX_AGENT_ROWS));
        let panel = list(frame.panel_lines.len().min(MAX_PANEL_ROWS));
        Self {
            gap,
            panel,
            activity,
            queued,
            padded: roomy,
            editor,
            agents,
        }
    }

    pub fn height(self) -> u16 {
        let list = |rows: usize| if rows > 0 { rows + 1 } else { 0 };
        let rows = usize::from(self.gap)
            + list(self.panel)
            + usize::from(self.activity)
            + self.queued
            + if self.padded { 2 } else { 0 }
            + self.editor
            + list(self.agents)
            + 1;
        rows as u16
    }

    /// Draw the dock in `area`, and an open menu over `body` above it. There
    /// are `unseen` lines of the conversation below what is shown. Returns the
    /// cursor and where the moving label is.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        self,
        state: &TuiState,
        unseen: usize,
        (area, body): (Rect, Rect),
        buf: &mut Buffer,
        theme: Theme,
        ink: Ink,
        hit_regions: &mut Vec<HitRegion>,
    ) -> (Option<(u16, u16)>, Option<Rect>) {
        let col = column(area);
        let mut y = area.y;
        let mut next = |rows: usize| {
            let rect = Rect::new(col.x, y, col.width, rows as u16);
            y += rows as u16;
            rect
        };
        let list_rows = |rows: usize| if rows > 0 { rows + 1 } else { 0 };

        let gap = next(usize::from(self.gap));
        let panel = next(list_rows(self.panel));
        let activity_row = next(usize::from(self.activity));
        let queued = next(self.queued);
        let top = next(usize::from(self.padded));
        let editor = next(self.editor);
        let bottom = next(usize::from(self.padded));
        let agents = next(list_rows(self.agents));
        let footer = next(1);

        let frame = &state.composer;
        let lists = [
            (
                panel,
                self.panel,
                &frame.panel_lines,
                ClickTarget::ToggleTools,
            ),
            (
                agents,
                self.agents,
                &frame.subagent_dock_lines,
                ClickTarget::ToggleAgents,
            ),
        ];
        for (rect, rows, lines, target) in lists {
            for (raw, row) in lines.iter().take(rows).zip(rect.rows()) {
                let base = ink.on(ink.secondary, ink.canvas);
                put(buf, row, ansi_to_ratatui_line(raw, base, ink.styled));
            }
            if rows > 0 {
                hit_regions.push(region(Rect { height: 1, ..rect }, target));
            }
        }

        let mut said_in = activity_row;
        if unseen > 0 {
            // Without either row it is on the last of the conversation.
            let row = if self.activity {
                activity_row
            } else if self.gap {
                gap
            } else {
                Rect::new(col.x, body.bottom().saturating_sub(1), col.width, 1)
            };
            let jump = render_jump(unseen, row, buf, ink);
            said_in.width = jump.x.saturating_sub(col.x + 3);
            hit_regions.push(region(jump, ClickTarget::JumpLatest));
        }
        let activity = Activity::of(state);
        let live = activity
            .as_ref()
            .filter(|_| self.activity)
            .and_then(|activity| activity.render(said_in, state.tick, buf, ink));
        if activity.is_none() && self.activity {
            if let Some(toast) = state.active_toast() {
                let text = fit_cells(&safe(toast), usize::from(said_in.width));
                let line = Line::from(Span::styled(text, ink.on(ink.success, ink.canvas)));
                put_right(buf, said_in, line);
            } else if !frame.detail_label.is_empty() {
                let detail = fit_cells(&safe(&frame.detail_label), usize::from(said_in.width));
                let line = Line::from(Span::styled(detail, ink.on(ink.muted, ink.canvas)));
                put_right(buf, said_in, line);
            }
        }
        render_queued(state, queued, buf, ink);

        // A menu ends where the first thing said above the composer begins.
        let menu_end = if activity.is_some() || unseen > 0 || !self.activity {
            activity_row.y
        } else {
            activity_row.bottom()
        };
        let menu_area = Rect::new(col.x, body.y, col.width, menu_end - body.y);
        let menu_open = !frame.palette_open
            && render_popup(&frame.popup_rows, menu_area, buf, ink, hit_regions)
            && menu_end == top.y;

        if self.padded {
            let above = if menu_open { ink.raised } else { ink.canvas };
            ink.top_edge(buf, top, ink.card, above);
            ink.bottom_edge(buf, bottom, ink.card, ink.canvas);
        }
        let cursor = render_editor(state, editor, buf, theme, ink);
        render_footer(state, footer, buf, ink, hit_regions);
        (cursor, live)
    }
}

/// The way back to the end of the conversation. Returns where it is.
fn render_jump(unseen: usize, row: Rect, buf: &mut Buffer, ink: Ink) -> Rect {
    let line = Line::from(vec![
        Span::styled("↓ ", ink.bold(ink.accent, ink.canvas)),
        Span::styled(
            format!("Jump to latest ({unseen})"),
            ink.on(ink.secondary, ink.canvas),
        ),
    ]);
    let width = (line.width() as u16).min(row.width);
    let x = put_right(buf, row, line);
    Rect { x, width, ..row }
}

fn region(rect: Rect, target: ClickTarget) -> HitRegion {
    HitRegion {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
        target,
    }
}

/// The colour of the composer's rail: what a message sent now would meet.
/// Gently breathes on `Plan` mode or `WaitingApproval` when motion is enabled.
fn rail(state: &TuiState, theme: Theme, ink: Ink) -> RColor {
    if matches!(state.modal, Some(ModalState::Approval(_))) {
        breathing_color(
            theme.palette.warning.rgb,
            (255, 224, 130),
            state.elapsed_ms(),
            theme.depth,
            ink.warning,
        )
    } else if state.meta.plan_mode {
        breathing_color(
            theme.surfaces().accent_secondary.rgb,
            theme.palette.accent.rgb,
            state.elapsed_ms(),
            theme.depth,
            ink.accent_secondary,
        )
    } else if state.is_paused() {
        ink.warning
    } else {
        ink.accent
    }
}

/// What the row above the composer says.
struct Activity {
    /// `None` spins.
    mark: Option<&'static str>,
    alert: bool,
    label: String,
    detail: String,
    progress: Option<f32>,
    keys: &'static str,
}

impl Activity {
    /// A turn that runs comes before one that is paused, and that before
    /// background work.
    fn of(state: &TuiState) -> Option<Self> {
        if let Some(work) = &state.working {
            let mut detail = vec![format_duration(work.started_at.elapsed().as_secs_f64())];
            detail.extend(work.activity_label());
            detail.extend(work.detail.as_deref().map(safe));
            return Some(Self {
                mark: None,
                alert: false,
                label: work.label.trim_end_matches('…').to_owned(),
                detail: detail.join(" · "),
                progress: work.progress_fraction,
                keys: "esc pause",
            });
        }
        // Between two steps of a turn there is nothing to name, and the row
        // stays.
        if let Some(started_at) = state.turn_started_at() {
            return Some(Self {
                mark: None,
                alert: false,
                label: "Working".into(),
                detail: format_duration(started_at.elapsed().as_secs_f64()),
                progress: None,
                keys: "esc pause",
            });
        }
        if state.is_paused() {
            return Some(Self {
                mark: Some("‖"),
                alert: true,
                label: "Paused".into(),
                detail: "/retry to continue".into(),
                progress: None,
                keys: "",
            });
        }
        let status = safe(&state.composer.background_status);
        if status.is_empty() {
            return None;
        }
        let (status, keys) = match status.strip_suffix(" · ctrl+c cancel") {
            Some(status) => (status, "^C cancel"),
            None => (status.as_str(), ""),
        };
        let (label, detail) = status.split_once(" · ").unwrap_or((status, ""));
        Some(Self {
            mark: if keys.is_empty() { Some("·") } else { None },
            alert: false,
            label: label.trim_end_matches('…').to_owned(),
            detail: detail.to_owned(),
            progress: None,
            keys,
        })
    }

    /// Returns where the label is when it stands for something that moves.
    fn render(&self, row: Rect, tick: u64, buf: &mut Buffer, ink: Ink) -> Option<Rect> {
        let mark = self
            .mark
            .unwrap_or(SPINNER_FRAMES[tick as usize % SPINNER_FRAMES.len()]);
        let mark_fg = if self.alert { ink.warning } else { ink.accent };
        let muted = ink.on(ink.muted, ink.canvas);
        let keys_width = self.keys.width();
        let room = usize::from(row.width).saturating_sub(4 + keys_width);
        let label = fit_cells(&self.label, room);

        let mut spans = vec![
            Span::styled(format!("{mark} "), ink.bold(mark_fg, ink.canvas)),
            Span::styled(label.clone(), ink.bold(ink.primary, ink.canvas)),
        ];
        let mut room = room.saturating_sub(label.width() + 2);
        if let Some(fraction) = self.progress
            && room >= 24
        {
            let percent = (fraction.clamp(0.0, 1.0) * 100.0).round() as usize;
            spans.push(Span::styled("  ", muted));
            spans.extend(ink.meter(percent, 16, ink.accent, ink.canvas));
            spans.push(Span::styled(format!(" {percent}%"), muted));
            room = room.saturating_sub(24);
        }
        if room >= 4 && !self.detail.is_empty() {
            let detail = fit_cells(&self.detail, room);
            spans.push(Span::styled(format!("  {detail}"), muted));
        }
        put(buf, row, Line::from(spans));
        if keys_width > 0 {
            put_right(buf, row, Line::from(Span::styled(self.keys, muted)));
        }
        self.mark.is_none().then(|| Rect {
            x: row.x + TEXT_INSET,
            width: label.width() as u16,
            ..row
        })
    }
}

fn render_queued(state: &TuiState, area: Rect, buf: &mut Buffer, ink: Ink) {
    let queued = &state.composer.queued_prompts;
    let shown = usize::from(area.height);
    for (index, (text, row)) in queued.iter().zip(area.rows()).enumerate() {
        let tag = if index + 1 < shown {
            "queued".to_owned()
        } else if queued.len() > shown {
            format!("queued · +{} more", queued.len() - shown)
        } else if !state.composer_active && state.live_turn_input.is_empty() {
            "queued · ↑ edit".to_owned()
        } else {
            "queued".to_owned()
        };
        let text = fit_cells(text, usize::from(row.width).saturating_sub(tag.width() + 4));
        let muted = ink.on(ink.muted, ink.canvas);
        let line = Line::from(vec![
            Span::styled("↳ ", ink.on(ink.accent, ink.canvas)),
            Span::styled(text, ink.on(ink.secondary, ink.canvas)),
        ]);
        put(buf, row, line);
        put_right(buf, row, Line::from(Span::styled(tag, muted)));
    }
}

/// Draw the rows of a menu so that they end where `area` does. Returns whether
/// there was anything to draw, registering clickable `PopupRow` hit regions.
fn render_popup(
    rows: &[PopupRow],
    area: Rect,
    buf: &mut Buffer,
    ink: Ink,
    hit_regions: &mut Vec<HitRegion>,
) -> bool {
    let room = usize::from(area.height).saturating_sub(1);
    let shown = rows.len().min(MAX_POPUP_ROWS).min(room);
    if shown == 0 {
        return false;
    }
    let first_y = area.bottom() - shown as u16;
    let edge = Rect {
        y: first_y - 1,
        height: 1,
        ..area
    };
    ink.top_edge(buf, edge, ink.raised, ink.canvas);
    let (start_idx, slice) = window_with_offset(rows, shown);
    for (offset, (row, y)) in slice.iter().zip(first_y..).enumerate() {
        let rect = Rect {
            y,
            height: 1,
            ..area
        };
        render_choice(row, rect, buf, ink, ink.raised);
        hit_regions.push(region(rect, ClickTarget::PopupRow(start_idx + offset)));
    }
    true
}

/// The `shown` rows that have the selected one among them, plus the start index.
pub fn window_with_offset(rows: &[PopupRow], shown: usize) -> (usize, &[PopupRow]) {
    let selected = rows.iter().position(|row| row.selected).unwrap_or(0);
    let start = (selected + 1).saturating_sub(shown);
    (start, &rows[start..(start + shown).min(rows.len())])
}

/// The `shown` rows that have the selected one among them.
pub fn window(rows: &[PopupRow], shown: usize) -> &[PopupRow] {
    window_with_offset(rows, shown).1
}

/// One row of a menu. The chosen one has `›` in the mark column and its own
/// background, here and everywhere else something is chosen.
pub fn render_choice(row: &PopupRow, rect: Rect, buf: &mut Buffer, ink: Ink, surface: RColor) {
    let (bg, text_style) = if row.selected {
        (ink.selected_bg, ink.bold(ink.selected, ink.selected_bg))
    } else {
        (surface, ink.on(ink.secondary, surface))
    };
    ink.fill(buf, rect, bg);
    let match_style = ink.bold(ink.accent, bg);

    let anchor = row.anchor_hint.as_deref().map(safe).unwrap_or_default();
    let taken = usize::from(TEXT_MARGIN)
        + if anchor.is_empty() {
            0
        } else {
            anchor.width() + 2
        };
    // The rows come with a cursor of their own, for the plain prompt.
    let own_cursor = if row.text.starts_with("› ") || row.text.starts_with("  ") {
        2
    } else {
        0
    };
    let room = usize::from(rect.width).saturating_sub(taken) + own_cursor;
    let text = fit_cells(&row.text, room);
    let mut spans = vec![Span::styled(
        if row.selected { "› " } else { "  " },
        match_style,
    )];
    for (index, grapheme) in text.graphemes(true).enumerate().skip(own_cursor) {
        let style = if row.match_indices.contains(&index) {
            match_style
        } else {
            text_style
        };
        match spans.last_mut() {
            Some(last) if last.style == style && index > own_cursor => {
                last.content.to_mut().push_str(grapheme);
            }
            _ => spans.push(Span::styled(grapheme.to_owned(), style)),
        }
    }
    put(buf, rect, Line::from(spans));
    if !anchor.is_empty() {
        let anchor = Line::from(Span::styled(format!("{anchor}  "), ink.on(ink.muted, bg)));
        put_right(buf, rect, anchor);
    }
}

fn render_editor(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    ink: Ink,
) -> Option<(u16, u16)> {
    let frame = &state.composer;
    let rows = usize::from(area.height);
    let offset = frame.cursor_line.saturating_sub(rows - 1);
    let room = usize::from(area.width.saturating_sub(TEXT_MARGIN));
    ink.fill(buf, area, ink.card);

    let ahead = !state.composer_active;
    let draft = (ahead && !frame.palette_open && !state.live_turn_input.is_empty())
        .then(|| fit_around(&state.live_turn_input, state.live_turn_cursor, room));
    let placeholder = if !ahead {
        "Ask Buildog…"
    } else if state.working.is_some() || state.turn_started_at().is_some() {
        "Type to queue the next message…"
    } else {
        // Something else has the keys, such as a dialog.
        ""
    };

    for (index, row) in area.rows().enumerate() {
        let mut spans = vec![Span::styled(
            "▌ ",
            ink.on(rail(state, theme, ink), ink.card),
        )];
        if let Some((draft, _)) = &draft {
            if index == 0 {
                spans.push(Span::styled(draft.clone(), ink.on(ink.primary, ink.card)));
            }
        } else if ahead || frame.is_empty || frame.palette_open {
            if index == 0 {
                let text = fit_cells(placeholder, room);
                spans.push(Span::styled(text, ink.on(ink.muted, ink.card)));
            }
        } else if let Some(segments) = frame.editor_lines.get(offset + index) {
            spans.extend(
                segments
                    .iter()
                    .map(|segment| editor_span(segment, theme, ink)),
            );
        }
        put(buf, row, Line::from(spans));
    }

    let (row, col) = match &draft {
        Some((_, col)) => (0, *col),
        None if ahead || frame.panel_focused || frame.palette_open => return None,
        None => (frame.cursor_line - offset, frame.cursor_col),
    };
    Some((
        (area.x + TEXT_INSET + col as u16).min(area.right().saturating_sub(1)),
        area.y + row as u16,
    ))
}

fn editor_span(segment: &EditorSegment, theme: Theme, ink: Ink) -> Span<'static> {
    use crate::terminal::tui::markdown_lines::rcolor;
    let style = match segment.kind {
        SegmentKind::Text => ink.on(ink.primary, ink.card),
        SegmentKind::Paste => ink.on(
            rcolor(theme.palette.paste_fg, theme),
            rcolor(theme.palette.paste_bg, theme),
        ),
        SegmentKind::File => ink.bold(ink.accent, ink.raised),
        SegmentKind::Image => ink.bold(ink.success, ink.raised),
    };
    Span::styled(safe(&segment.text), style)
}

/// What the keys do now on the left, the ways to more on the right. When both
/// do not fit, the ones that `^K` also lists go first.
fn render_footer(
    state: &TuiState,
    row: Rect,
    buf: &mut Buffer,
    ink: Ink,
    hit_regions: &mut Vec<HitRegion>,
) {
    let frame = &state.composer;
    // The palette has the hint, and what is typed, itself.
    let hint = if frame.palette_open {
        String::new()
    } else if state.composer_active {
        safe(&frame.hint)
    } else if state.live_turn_input.is_empty() {
        String::new()
    } else {
        "enter queue".to_owned()
    };
    let mut keys = vec![("^K", "commands", ClickTarget::TogglePalette)];
    if !frame.agents_label.is_empty() {
        keys.insert(0, ("^T", &frame.agents_label, ClickTarget::ToggleAgents));
    }
    if !frame.tools_label.is_empty() {
        keys.insert(0, ("^O", &frame.tools_label, ClickTarget::ToggleTools));
    }
    if buf.area().width >= super::grid::SIDEBAR_MIN_COLS {
        keys.push(("^B", "sidebar", ClickTarget::ToggleSidebar));
    }

    const GAP: usize = 3;
    let width_of = |keys: &[(&str, &str, ClickTarget)]| {
        let cells = |(key, label, _): &(&str, &str, _)| key.width() + 1 + label.width();
        keys.iter().map(cells).sum::<usize>() + GAP * keys.len().saturating_sub(1)
    };
    let room = usize::from(row.width);
    let text_at = usize::from(TEXT_INSET);
    while !keys.is_empty() && text_at + hint.width() + GAP + width_of(&keys) > room {
        keys.pop();
    }
    let hint_room = room.saturating_sub(text_at + width_of(&keys));
    let muted = ink.on(ink.muted, ink.canvas);
    let hint = Line::from(vec![
        Span::raw("  "),
        Span::styled(fit_cells(&hint, hint_room), muted),
    ]);
    put(buf, row, hint);

    let mut spans = Vec::new();
    let mut x = row.right() - width_of(&keys) as u16;
    for (key, label, target) in keys {
        if !spans.is_empty() {
            spans.push(Span::styled(" ".repeat(GAP), muted));
            x += GAP as u16;
        }
        spans.push(Span::styled(key, ink.on(ink.secondary, ink.canvas)));
        spans.push(Span::styled(format!(" {label}"), muted));
        let width = (key.width() + 1 + label.width()) as u16;
        hit_regions.push(region(Rect { x, width, ..row }, target));
        x += width;
    }
    put_right(buf, row, Line::from(spans));
}

/// The composer alone, for a terminal too small for anything else.
pub fn render_compact(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    ink: Ink,
) -> Option<(u16, u16)> {
    let frame = &state.composer;
    let width = usize::from(area.width);
    let mut spans = vec![Span::styled("› ", ink.bold(ink.accent, ink.canvas))];
    if frame.is_empty {
        let text = fit_cells("Ask Buildog…", width.saturating_sub(2));
        spans.push(Span::styled(text, ink.on(ink.muted, ink.canvas)));
    } else if let Some(segments) = frame.editor_lines.get(frame.cursor_line) {
        let style = ink.on(ink.primary, ink.canvas);
        spans.extend(
            segments
                .iter()
                .map(|segment| Span::styled(safe(&segment.text), style)),
        );
    }
    let mut rows = area.rows();
    put(buf, rows.next()?, Line::from(spans));
    if let Some(row) = rows.next() {
        let hint = fit_cells(&frame.hint, width);
        let style = ink.on(ink.muted, ink.canvas);
        put(buf, row, Line::from(Span::styled(hint, style)));
    }
    let x = area.x + 2 + frame.cursor_col as u16;
    Some((x.min(area.right().saturating_sub(1)), area.y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::tui::state::WorkingBanner;

    #[test]
    fn a_turn_that_starts_or_ends_moves_nothing() {
        let mut state = TuiState::default();
        let idle = Dock::plan(&state, 40);
        state.working = Some(WorkingBanner::new("Thinking", true));
        assert_eq!(Dock::plan(&state, 40), idle);
        state.working = None;
        state.meta.paused = true;
        assert_eq!(Dock::plan(&state, 40), idle);
        // Too short to keep an empty row.
        state.meta.paused = false;
        assert!(!Dock::plan(&state, 9).activity);
    }

    #[test]
    fn the_dock_leaves_rows_for_the_conversation() {
        let mut state = TuiState::default();
        let many = |prefix: &str| (0..30).map(|n| format!("{prefix} {n}")).collect::<Vec<_>>();
        state.composer.queued_prompts = many("queued");
        state.composer.panel_lines = many("tool");
        state.composer.subagent_dock_lines = many("agent");
        state.composer.editor_lines = vec![Vec::new(); 20];
        for rows in 6..60 {
            let height = Dock::plan(&state, rows).height();
            assert!(height + 3 <= rows, "{height} of {rows}");
        }
    }

    #[test]
    fn a_menu_shorter_than_its_list_keeps_the_selected_row() {
        let rows: Vec<PopupRow> = (0..9)
            .map(|index| PopupRow {
                text: format!("row {index}"),
                selected: index == 7,
                anchor_hint: None,
                match_indices: Vec::new(),
            })
            .collect();
        let shown = window(&rows, 4);
        assert_eq!(shown.len(), 4);
        assert!(shown.iter().any(|row| row.selected));
        assert_eq!(window(&rows, 20).len(), 9);
    }

    #[test]
    fn working_hides_that_the_last_turn_was_paused() {
        let mut state = TuiState::default();
        state.meta.paused = true;
        assert_eq!(Activity::of(&state).unwrap().label, "Paused");
        state.working = Some(WorkingBanner::new("Thinking", true));
        assert_eq!(Activity::of(&state).unwrap().label, "Thinking");
        assert!(!state.is_paused());
    }
}
