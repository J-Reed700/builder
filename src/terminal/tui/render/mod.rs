//! Top-level full-screen Ratatui layout orchestrator and TachyonFX shader pass.

pub mod cache;
pub mod composer;
pub mod modals;
pub mod sidebar;
pub mod transcript;
pub mod welcome;

use super::markdown_lines::{fit_cells, rcolor};
use super::state::{ClickTarget, HitRegion, TuiState};
use crate::terminal::ui::theme::{ColorDepth, Polarity, Theme};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use tachyonfx::{Duration as FxDuration, EffectRenderer, Interpolation, fx};
use transcript::TranscriptView;
use unicode_width::UnicodeWidthStr;

/// Minimum terminal width required to show the right-hand Mission Control sidebar.
pub const SIDEBAR_MIN_COLS: u16 = 108;
/// Fixed width of the Mission Control sidebar when visible.
pub const SIDEBAR_WIDTH: u16 = 36;
/// Unified readable column measure shared across transcript cards, code panels, and diffs.
pub const TRANSCRIPT_MEASURE: usize = 96;

/// Output of a full-screen render pass.
#[derive(Debug, Default)]
pub struct FrameOutput {
    pub cursor: Option<(u16, u16)>,
    pub transcript: TranscriptView,
    pub hit_regions: Vec<HitRegion>,
}

/// Render the entire full-screen workspace into `buf`.
pub fn render_workspace(state: &TuiState, buf: &mut Buffer, styled: bool) -> FrameOutput {
    let area = *buf.area();
    if area.width == 0 || area.height == 0 {
        return FrameOutput::default();
    }

    let theme = state.theme();
    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);

    // 1. Paint full canvas background so every cell belongs to our surface palette.
    if styled {
        fill_rect_bg(buf, area, canvas_bg);
    }

    let mut hit_regions = Vec::new();

    // Very small terminals (< 24×7): drop chrome and render compact composer only.
    if area.width < 24 || area.height < 7 {
        let cursor = composer::render_compact(state, area, buf, theme, styled);
        // A question is never asked unseen.
        let cursor = modals::render_active_modal(state, area, buf, theme, styled).or(cursor);
        return FrameOutput {
            cursor,
            transcript: TranscriptView {
                height: 1,
                ..TranscriptView::default()
            },
            hit_regions,
        };
    }

    // 2. Top chrome bar (2 rows: bar + crisp hairline divider).
    let header_h = if area.height >= 12 { 2 } else { 1 };
    let composer_h =
        composer::measure_height(state, area.width, area.height.saturating_sub(header_h));
    let body_h = area.height.saturating_sub(header_h + composer_h);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_h),
            Constraint::Length(body_h),
            Constraint::Length(composer_h),
        ])
        .split(area);

    let header_area = chunks[0];
    let body_area = chunks[1];
    let composer_area = chunks[2];

    render_top_bar(state, header_area, buf, theme, styled, &mut hit_regions);

    // 3. Split main canvas into Transcript/Hero + optional Mission Control Sidebar.
    let show_sidebar =
        state.sidebar_open && body_area.width >= SIDEBAR_MIN_COLS && body_area.height >= 8;
    let (main_area, sidebar_area) = if show_sidebar {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(50), Constraint::Length(SIDEBAR_WIDTH)])
            .split(body_area);
        (cols[0], Some(cols[1]))
    } else {
        (body_area, None)
    };

    let transcript = if state.transcript.is_empty() {
        welcome::render_welcome(state, main_area, buf, theme, styled);
        TranscriptView {
            height: usize::from(main_area.height).max(1),
            ..TranscriptView::default()
        }
    } else {
        transcript::render_transcript(state, main_area, buf, theme, styled, &mut hit_regions)
    };

    if let Some(sb_area) = sidebar_area {
        sidebar::render_sidebar(state, sb_area, buf, theme, styled);
    }

    // 4. Pinned bottom composer dock (working strip, subagents, queue, popup, editor, tools, status bar).
    let (composer_cursor, working_area) =
        composer::render_dock(state, composer_area, buf, theme, styled, &mut hit_regions);

    // 5. Real TachyonFX shader passes on active motion elements.
    if styled {
        apply_live_shaders(state, buf, header_area, working_area, theme);
    }

    // 6. Floating centered modal layer (Command Palette, Approval Dialog, AskUser Dialog).
    let modal_cursor = modals::render_active_modal(state, area, buf, theme, styled);

    FrameOutput {
        cursor: modal_cursor.or(composer_cursor),
        transcript,
        hit_regions,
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

/// Smooth 1/8th-cell precision progress gauge (`█▉▊▋▌▍▎▏`) on a clean recessed track.
pub fn smooth_bar_spans(
    pct: usize,
    width: usize,
    fill_fg: RColor,
    track_bg: RColor,
    empty_fg: RColor,
    styled: bool,
) -> Vec<Span<'static>> {
    const EIGHTHS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let w = width.max(1);
    let clamped = pct.min(100);
    let total_eighths = if clamped == 0 {
        0
    } else {
        ((clamped * w * 8) + 50) / 100
    };
    let total_eighths = total_eighths.min(w * 8);
    let full = total_eighths / 8;
    let rem = total_eighths % 8;
    let empty = w.saturating_sub(full + usize::from(rem > 0));

    let fill_style = if styled {
        RStyle::default().fg(fill_fg).bg(track_bg)
    } else {
        RStyle::default()
    };
    let empty_style = if styled {
        RStyle::default().fg(empty_fg).bg(track_bg)
    } else {
        RStyle::default()
    };

    let mut spans = Vec::with_capacity(3);
    if full > 0 {
        spans.push(Span::styled("█".repeat(full), fill_style));
    }
    if rem > 0 {
        spans.push(Span::styled(EIGHTHS[rem].to_string(), fill_style));
    }
    if empty > 0 {
        spans.push(Span::styled("─".repeat(empty), empty_style));
    }
    spans
}

/// Linearly interpolate two RGB colors (`t` in `0.0..=1.0`).
pub fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        ((f32::from(x) * (1.0 - t) + f32::from(y) * t).round()).clamp(0.0, 255.0) as u8
    };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// Blend an accent color lightly into a base surface to create a tinted semantic pill background.
pub fn tint_surface(
    accent: crate::terminal::ui::theme::Color,
    base: crate::terminal::ui::theme::Color,
    theme: Theme,
) -> RColor {
    if theme.depth == ColorDepth::TrueColor {
        let ratio = if theme.polarity == Polarity::Dark {
            0.16
        } else {
            0.12
        };
        let (r, g, b) = lerp_rgb(base.rgb, accent.rgb, ratio);
        RColor::Rgb(r, g, b)
    } else {
        rcolor(theme.surfaces().badge_bg, theme)
    }
}

fn render_top_bar(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    styled: bool,
    hit_regions: &mut Vec<HitRegion>,
) {
    let surfaces = theme.surfaces();
    let bar_bg = rcolor(surfaces.sidebar_bg, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let focus_fg = rcolor(surfaces.border_focus, theme);
    let sec_accent = rcolor(surfaces.accent_secondary, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let secondary_fg = rcolor(surfaces.text_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let success_fg = rcolor(theme.palette.success, theme);
    let warning_fg = rcolor(theme.palette.warning, theme);
    let danger_fg = rcolor(theme.palette.danger, theme);
    let badge_bg = rcolor(surfaces.badge_bg, theme);

    let top_row = Rect::new(area.x, area.y, area.width, 1);
    if styled {
        fill_rect_bg(buf, top_row, bar_bg);
    }

    let s = |fg: RColor, bg: RColor, bold: bool| -> RStyle {
        if !styled {
            return RStyle::default();
        }
        let mut st = RStyle::default().fg(fg).bg(bg);
        if bold {
            st = st.add_modifier(Modifier::BOLD);
        }
        st
    };

    // Left cluster: ◆ BUILDOG  ╱╱╱  acme › ⎇ main  #session
    let mut left_spans: Vec<Span<'static>> = vec![
        Span::styled(" ◆ ", s(accent_fg, bar_bg, true)),
        Span::styled("BUILDOG", s(primary_fg, bar_bg, true)),
    ];
    if area.width >= 68 {
        left_spans.push(Span::styled(" ", s(muted_fg, bar_bg, false)));
        left_spans.push(Span::styled("╱", s(accent_fg, bar_bg, true)));
        left_spans.push(Span::styled("╱", s(focus_fg, bar_bg, true)));
        left_spans.push(Span::styled("╱", s(sec_accent, bar_bg, true)));
    }
    if !state.meta.workspace_short.is_empty() {
        let ws = workspace_breadcrumb(&state.meta.workspace_short, 26);
        left_spans.push(Span::styled(
            format!("  {ws}"),
            s(primary_fg, bar_bg, false),
        ));
    }
    if let Some(branch) = state.meta.branch.as_deref()
        && area.width >= 62
    {
        let br = fit_cells(branch, 20);
        left_spans.push(Span::styled(" › ", s(hairline_fg, bar_bg, false)));
        left_spans.push(Span::styled(format!("⎇ {br}"), s(accent_fg, bar_bg, false)));
    }
    if !state.meta.session_id.is_empty() && area.width >= 96 {
        let sid = crate::terminal::ui::short_id(&state.meta.session_id);
        left_spans.push(Span::styled(
            format!("  #{sid}"),
            s(muted_fg, bar_bg, false),
        ));
    }

    // Right cluster: [MODE]  model  ███─── 18%  ◧ ^B
    let mut right_spans: Vec<Span<'static>> = Vec::new();
    let (mode_label, mode_color) = if state.meta.plan_mode {
        (" ◈ PLAN ", surfaces.accent_secondary)
    } else if state.meta.paused {
        (" ⏸ PAUSED ", theme.palette.warning)
    } else {
        match state.meta.approval {
            Some(builder_app::agent::ApprovalMode::Trust) => (" ● AUTO ", theme.palette.success),
            Some(builder_app::agent::ApprovalMode::ReadOnly) => {
                (" ○ READ-ONLY ", surfaces.text_muted)
            }
            Some(builder_app::agent::ApprovalMode::Ask) => (" ◇ ASK ", theme.palette.warning),
            None => (" ● READY ", theme.palette.accent),
        }
    };
    let mode_bg = tint_surface(mode_color, surfaces.sidebar_bg, theme);
    right_spans.push(Span::styled(
        mode_label,
        s(rcolor(mode_color, theme), mode_bg, true),
    ));

    if !state.meta.model.is_empty() && area.width >= 76 {
        let model = fit_cells(&state.meta.model, 28);
        right_spans.push(Span::styled(
            format!("  {model}"),
            s(secondary_fg, bar_bg, false),
        ));
    }

    if let Some(limit) = state.meta.context_limit
        && limit > 0
        && area.width >= 88
    {
        let pct = state.meta.context_used.saturating_mul(100) / limit.max(1);
        let bar_color = match pct {
            0..=59 => success_fg,
            60..=84 => warning_fg,
            _ => danger_fg,
        };
        right_spans.push(Span::styled("  ", s(muted_fg, bar_bg, false)));
        right_spans.extend(smooth_bar_spans(
            pct,
            7,
            bar_color,
            bar_bg,
            hairline_fg,
            styled,
        ));
        right_spans.push(Span::styled(format!(" {pct}%"), s(muted_fg, bar_bg, false)));
    }

    let sb_badge = if area.width >= SIDEBAR_MIN_COLS {
        if state.sidebar_open {
            " ◧ ^B "
        } else {
            " ◨ ^B "
        }
    } else {
        ""
    };
    if !sb_badge.is_empty() {
        right_spans.push(Span::styled("  ", s(muted_fg, bar_bg, false)));
        right_spans.push(Span::styled(sb_badge, s(muted_fg, badge_bg, false)));
    }
    right_spans.push(Span::styled(" ", s(muted_fg, bar_bg, false)));

    let left_line = Line::from(left_spans);
    let right_line = Line::from(right_spans);
    let left_w = left_line.width() as u16;
    let right_w = right_line.width() as u16;

    Paragraph::new(left_line).render(top_row, buf);
    if right_w < area.width {
        let rx = area.x + area.width - right_w;
        if rx >= area.x + left_w.min(area.width.saturating_sub(right_w)) {
            let right_rect = Rect::new(rx, area.y, right_w, 1);
            Paragraph::new(right_line).render(right_rect, buf);
            if !sb_badge.is_empty() {
                let bw = sb_badge.width() as u16;
                let bx = area.x + area.width - bw - 1;
                hit_regions.push(HitRegion {
                    x: bx,
                    y: area.y,
                    width: bw,
                    height: 1,
                    target: ClickTarget::ToggleSidebar,
                });
            }
        }
    }

    // Subtle hairline bottom separator row.
    if area.height >= 2 {
        let sep_y = area.y + 1;
        let sep_style = if styled {
            RStyle::default()
                .fg(hairline_fg)
                .bg(rcolor(surfaces.canvas_bg, theme))
        } else {
            RStyle::default()
        };
        let rule = "─".repeat(usize::from(area.width));
        Paragraph::new(Line::from(Span::styled(rule, sep_style)))
            .render(Rect::new(area.x, sep_y, area.width, 1), buf);
    }
}

fn apply_live_shaders(
    state: &TuiState,
    buf: &mut Buffer,
    header_area: Rect,
    working_area: Option<Rect>,
    theme: Theme,
) {
    if theme.depth != ColorDepth::TrueColor {
        return;
    }
    let phase_ms = state.elapsed_ms() % 1800;

    // Gentle living sheen on the top-left diagonal brand accent `╱╱╱`.
    if header_area.width >= 68 {
        let flourish = Rect::new(header_area.x + 11, header_area.y, 3, 1);
        let shift = if theme.polarity == Polarity::Dark {
            [14.0, 6.0, 6.0]
        } else {
            [10.0, 4.0, -4.0]
        };
        let mut eff = fx::hsl_shift_fg(shift, (900, Interpolation::SineInOut));
        buf.render_effect(&mut eff, flourish, FxDuration::from_millis(phase_ms % 900));
    }

    // Shimmer wave across the active Working Activity Strip while a turn runs.
    if let Some(w_area) = working_area
        && w_area.width >= 8
        && w_area.height >= 1
    {
        let shift = if theme.polarity == Polarity::Dark {
            [12.0, 8.0, 10.0]
        } else {
            [8.0, 6.0, -6.0]
        };
        let mut eff = fx::hsl_shift_fg(shift, (800, Interpolation::SineInOut));
        buf.render_effect(&mut eff, w_area, FxDuration::from_millis(phase_ms % 800));
    }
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
