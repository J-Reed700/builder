//! Lays out the full-screen workspace: one column with the header, the
//! conversation, the composer and the footer, and a drag-resizable sidebar
//! beside all of it, paired with an interned `OSC 8` [`HyperlinkLayer`].

pub mod cache;
pub mod composer;
pub mod grid;
pub mod modals;
pub mod sidebar;
pub mod transcript;
pub mod welcome;

use super::markdown_lines::fit_cells;
use super::screen::HyperlinkLayer;
use super::state::{HitRegion, TextSelection, TuiState};
use crate::terminal::ui::{
    fx::apply_traveling_shimmer,
    theme::{ColorDepth, Polarity, Theme},
};
use grid::{Ink, put, put_right};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use transcript::TranscriptView;

/// Output of a full-screen render pass.
#[derive(Debug, Default)]
pub struct FrameOutput {
    pub cursor: Option<(u16, u16)>,
    pub transcript: TranscriptView,
    pub transcript_area: Rect,
    pub hit_regions: Vec<HitRegion>,
    pub dock_height: u16,
}

/// Render the entire full-screen workspace into `buf` (discarding links).
pub fn render_workspace(state: &TuiState, buf: &mut Buffer, styled: bool) -> FrameOutput {
    let mut links = HyperlinkLayer::new(*buf.area());
    render_workspace_with_links(state, buf, &mut links, styled)
}

/// Render the entire full-screen workspace into `buf` and populate `links`
/// with interned `OSC 8` hyperlink spans.
pub fn render_workspace_with_links(
    state: &TuiState,
    buf: &mut Buffer,
    links: &mut HyperlinkLayer,
    styled: bool,
) -> FrameOutput {
    let area = *buf.area();
    links.reset(area);
    if area.width == 0 || area.height == 0 {
        return FrameOutput::default();
    }
    let theme = state.theme();
    let ink = Ink::new(theme, styled);
    if styled {
        fill_rect_bg(buf, area, ink.canvas);
    }
    let mut hit_regions = Vec::new();

    if grid::is_tiny(area.width, area.height) {
        let cursor = composer::render_compact(state, area, buf, ink);
        // A question is never asked unseen.
        let cursor =
            modals::render_active_modal(state, area, buf, links, theme, ink, &mut hit_regions)
                .or(cursor);
        return FrameOutput {
            cursor,
            transcript: TranscriptView {
                height: 1,
                ..TranscriptView::default()
            },
            transcript_area: Rect::default(),
            hit_regions,
            dock_height: area.height,
        };
    }

    let (main, side) = grid::panes_with_width(area, state.sidebar_open, state.sidebar_width);
    let header_rows = grid::header_rows(area.height);
    let below_header = Rect {
        y: main.y + header_rows,
        height: main.height - header_rows,
        ..main
    };
    let dock = composer::Dock::plan(state, below_header.height);
    let body = Rect {
        height: below_header.height - dock.height(),
        ..below_header
    };

    let title_row = Rect::new(main.x, main.y + header_rows / 3, main.width, 1);
    render_header(state, title_row, side.is_none(), buf, ink);

    let transcript = if state.transcript.is_empty() {
        let welcome_ms = state
            .welcome_started_at
            .elapsed()
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;
        welcome::render_welcome(body, buf, theme, ink, welcome_ms);
        TranscriptView {
            height: usize::from(body.height).max(1),
            ..TranscriptView::default()
        }
    } else {
        transcript::render_transcript(state, body, buf, links, theme, ink, &mut hit_regions)
    };
    if let Some(side) = side {
        sidebar::render_sidebar(state, side, title_row.y, buf, links, ink, &mut hit_regions);
    }

    let dock_area = Rect {
        y: body.bottom(),
        height: dock.height(),
        ..below_header
    };
    let unseen = transcript.scroll_from_bottom;
    let areas = (dock_area, body);
    let (cursor, live) = dock.render(state, unseen, areas, buf, theme, ink, &mut hit_regions);
    if styled && let Some(live) = live {
        shimmer(state, buf, live, theme);
    }

    if let Some(sel) = state.selection
        && sel.active
        && sel.is_non_empty()
    {
        paint_selection_overlay(buf, body, sel, ink);
    }

    let modal_cursor =
        modals::render_active_modal(state, area, buf, links, theme, ink, &mut hit_regions);
    FrameOutput {
        cursor: modal_cursor.or(cursor),
        transcript,
        transcript_area: body,
        hit_regions,
        dock_height: dock.height(),
    }
}

fn paint_selection_overlay(buf: &mut Buffer, bounds: Rect, sel: TextSelection, ink: Ink) {
    let ((sx, sy), (ex, ey)) = sel.ordered();
    let clipped = buf.area().intersection(bounds);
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
        for x in row_start..=row_end {
            if let Some(cell) = buf.cell_mut((x, y)) {
                if ink.styled {
                    cell.set_bg(ink.selected_bg);
                    cell.set_fg(ink.selected);
                } else {
                    cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
                }
            }
        }
    }
}

/// Extract a crisp workspace breadcrumb (e.g. `~/Code/acme` or `acme` for noisy temp paths).
pub fn workspace_breadcrumb(raw: &str, max_cells: usize) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if (trimmed.contains("/var/folders/")
        || trimmed.contains("/tmp/")
        || trimmed.starts_with("/T/"))
        && let Some(base) = trimmed.rsplit('/').next()
        && !base.is_empty()
    {
        return fit_cells(base, max_cells);
    }
    super::markdown_lines::fit_path_tail(trimmed, max_cells)
}

/// Linearly interpolate two RGB colors (`t` in `0.0..=1.0`).
pub fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        ((f32::from(x) * (1.0 - t) + f32::from(y) * t).round()).clamp(0.0, 255.0) as u8
    };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// The project on the left; how the next message runs on the right. How full
/// the context is belongs to the sidebar, and is here only without one.
fn render_header(state: &TuiState, row: Rect, meter: bool, buf: &mut Buffer, ink: Ink) {
    let meta = &state.meta;
    let row = grid::column(row);
    let span = |text: String, fg| Span::styled(text, ink.on(fg, ink.canvas));

    let (mark, mode, mode_fg) = if meta.plan_mode {
        ("◈", "Plan", ink.accent_secondary)
    } else {
        use builder_app::agent::ApprovalMode;
        match meta.approval {
            Some(ApprovalMode::Trust) => ("●", "Auto", ink.success),
            Some(ApprovalMode::Ask) => ("◇", "Ask", ink.warning),
            Some(ApprovalMode::ReadOnly) => ("○", "Read-only", ink.muted),
            None => ("●", "Ready", ink.accent),
        }
    };
    let mut right = vec![
        span(format!("{mark} "), mode_fg),
        span(mode.to_owned(), ink.secondary),
    ];
    if !meta.model.is_empty() && row.width >= 56 {
        let model = fit_cells(&meta.model, usize::from(row.width / 3).min(36));
        right.push(span(format!("   {model}"), ink.secondary));
        if let Some(effort) = &meta.effort
            && row.width >= 66
        {
            right.push(span(format!(" · {effort}"), ink.muted));
        }
    }
    if meter && row.width >= 66 {
        let meter_spec = if let Some(ctx) = meta.context.filter(|c| c.window > 0) {
            Some((ctx.budget_percent(), ink.context_level(ctx.level())))
        } else {
            meta.context_limit.filter(|&limit| limit > 0).map(|limit| {
                let percent = meta.context_used.saturating_mul(100) / limit;
                (percent, ink.level(percent))
            })
        };
        if let Some((percent, color)) = meter_spec {
            let width = if row.width >= 90 { 8 } else { 0 };
            right.push(span("   ".to_owned(), ink.muted));
            right.extend(ink.meter(percent, width, color, ink.canvas));
            let gap = if width > 0 { " " } else { "" };
            right.push(span(format!("{gap}{percent}%"), ink.muted));
        }
    }
    let right = Line::from(right);

    let mut left = vec![
        Span::styled("◆ ", ink.bold(ink.accent, ink.canvas)),
        Span::styled("Buildog", ink.bold(ink.primary, ink.canvas)),
    ];
    let mut room = usize::from(row.width).saturating_sub(right.width() + 9 + 3);
    let project = workspace_breadcrumb(&meta.workspace_short, room.saturating_sub(2).min(40));
    if !project.is_empty() && room >= 10 {
        room = room.saturating_sub(project.chars().count() + 2);
        left.push(span(format!("  {project}"), ink.secondary));
        if let Some(branch) = &meta.branch
            && room >= 8
        {
            let branch = fit_cells(branch, (room - 3).min(28));
            left.push(span(format!(" · {branch}"), ink.muted));
        }
    }
    put(buf, row, Line::from(left));
    put_right(buf, row, right);
}

/// Directional per-cell traveling shimmer wave sweeping across the working label.
fn shimmer(state: &TuiState, buf: &mut Buffer, label: Rect, theme: Theme) {
    if theme.depth != ColorDepth::TrueColor {
        return;
    }
    apply_traveling_shimmer(
        buf,
        label,
        state.elapsed_ms(),
        theme.palette.accent.rgb,
        theme.polarity == Polarity::Dark,
    );
}

/// Fill every cell inside `rect` with background `bg` (clearing symbols to space).
pub fn fill_rect_bg(buf: &mut Buffer, rect: Rect, bg: RColor) {
    let clipped = buf.area().intersection(rect);
    let style = RStyle::default().bg(bg);
    for y in clipped.top()..clipped.bottom() {
        for x in clipped.left()..clipped.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_style(style);
            }
        }
    }
}

/// Apply a true RGB translucent backdrop scrim across `rect` so floating modals
/// physically lift off the workspace with desktop-class depth.
pub fn dim_backdrop(buf: &mut Buffer, rect: Rect, theme: Theme) {
    let clipped = buf.area().intersection(rect);
    let truecolor = theme.depth == ColorDepth::TrueColor;
    let scrim_target = match theme.polarity {
        Polarity::Dark => (4u8, 6u8, 10u8),
        Polarity::Light => (196u8, 206u8, 222u8),
    };
    let fg_ratio = match theme.polarity {
        Polarity::Dark => 0.62,
        Polarity::Light => 0.52,
    };
    let bg_ratio = match theme.polarity {
        Polarity::Dark => 0.55,
        Polarity::Light => 0.36,
    };

    for y in clipped.top()..clipped.bottom() {
        for x in clipped.left()..clipped.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                let mut st = cell.style();
                if truecolor {
                    if let Some(RColor::Rgb(r, g, b)) = st.fg {
                        let (nr, ng, nb) = lerp_rgb((r, g, b), scrim_target, fg_ratio);
                        st.fg = Some(RColor::Rgb(nr, ng, nb));
                    }
                    if let Some(RColor::Rgb(r, g, b)) = st.bg {
                        let (nr, ng, nb) = lerp_rgb((r, g, b), scrim_target, bg_ratio);
                        st.bg = Some(RColor::Rgb(nr, ng, nb));
                    }
                    st = st.remove_modifier(Modifier::BOLD);
                } else {
                    st = st.add_modifier(Modifier::DIM);
                }
                cell.set_style(st);
            }
        }
    }
}
