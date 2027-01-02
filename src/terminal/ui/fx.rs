//! Real Ratatui + TachyonFX card and effect renderer for the terminal UI.
//!
//! Renders rounded, surface-tinted Obsidian/Tokyo Night cards into a
//! `ratatui::buffer::Buffer`, runs `tachyonfx` shader passes (diff-line sweep
//! and subtle shimmer) on the buffer, and serializes the styled cells into
//! ANSI lines that integrate seamlessly into the inline terminal stream.

use super::theme::{Color as ThemeColor, ColorDepth, Theme};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use std::io::Write as _;
use tachyonfx::{Duration as FxDuration, EffectRenderer, Interpolation, Motion, fx};

/// Whether motion/VFX shaders should be suppressed for accessibility or plain
/// non-color terminals (`BUILDOG_REDUCED_MOTION=1`, `NO_COLOR`, or plain mode).
pub fn reduced_motion() -> bool {
    if !console::colors_enabled() || std::env::var_os("NO_COLOR").is_some() {
        return true;
    }
    std::env::var("BUILDOG_REDUCED_MOTION").is_ok_and(|val| {
        matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Surface colors for Obsidian / Tokyo Night cards (dark & light polarity).
#[derive(Clone, Copy, Debug)]
pub struct CardSurfaces {
    pub card_bg: RColor,
    pub header_bg: RColor,
    pub diff_card_bg: RColor,
    pub border_accent: RColor,
    pub border_subtle: RColor,
    pub border_success: RColor,
    pub border_warning: RColor,
}

impl CardSurfaces {
    pub fn for_theme(theme: Theme) -> Self {
        let surfaces = theme.surfaces();
        let palette = theme.palette;
        let depth = theme.depth;
        Self {
            card_bg: to_ratatui_color(surfaces.card_bg, depth),
            header_bg: to_ratatui_color(surfaces.elevated_bg, depth),
            diff_card_bg: to_ratatui_color(surfaces.code_bg, depth),
            border_accent: to_ratatui_color(surfaces.border_focus, depth),
            border_subtle: to_ratatui_color(palette.border, depth),
            border_success: to_ratatui_color(palette.success, depth),
            border_warning: to_ratatui_color(palette.warning, depth),
        }
    }
}

/// Convert a Builder `theme::Color` into a `ratatui::style::Color`.
pub fn to_ratatui_color(color: ThemeColor, depth: ColorDepth) -> RColor {
    match depth {
        ColorDepth::TrueColor => RColor::Rgb(color.rgb.0, color.rgb.1, color.rgb.2),
        ColorDepth::Color256 => RColor::Indexed(color.ansi256),
    }
}

/// Visual effect pass to run on a rendered Ratatui buffer via `tachyonfx`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardEffect {
    None,
    /// Subtle left-to-right emerald/accent sweep used on newly rendered cards.
    SweepReveal {
        elapsed_ms: u32,
    },
    /// Directional per-cell traveling shimmer used on active working badges.
    Shimmer {
        elapsed_ms: u32,
    },
    /// Crisp fade-from reveal used on modal opens.
    FadeReveal {
        elapsed_ms: u32,
        duration_ms: u32,
    },
    /// Crisp coalesce reveal used on welcome wordmark.
    CoalesceReveal {
        elapsed_ms: u32,
        duration_ms: u32,
    },
}

/// Render a rounded Ratatui card with optional surface tinting and TachyonFX
/// post-processing, returning one ANSI-encoded terminal line per row.
#[allow(clippy::too_many_arguments)]
pub fn render_card<'a>(
    title_left: Line<'a>,
    title_right: Option<Line<'a>>,
    body_lines: Vec<Line<'a>>,
    width: usize,
    border_color: RColor,
    surface_bg: Option<RColor>,
    effect: CardEffect,
    styled: bool,
) -> Vec<String> {
    let w = (width.clamp(24, 160)) as u16;
    let h = (body_lines.len().saturating_add(2)).min(u16::MAX as usize) as u16;
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);

    if styled && let Some(bg) = surface_bg {
        let base_style = RStyle::default().bg(bg);
        for y in 0..h {
            for x in 0..w {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_style(base_style);
                }
            }
        }
    }

    let border_style = if styled {
        let mut s = RStyle::default().fg(border_color);
        if let Some(bg) = surface_bg {
            s = s.bg(bg);
        }
        s
    } else {
        RStyle::default()
    };

    // Titles that do not both fit would be drawn over each other.
    let title_right =
        title_right.filter(|right| title_left.width() + right.width() + 2 <= usize::from(w));
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title_top(title_left);
    if let Some(right) = title_right {
        block = block.title_top(right.right_aligned());
    }

    let inner = block.inner(area);
    block.render(area, &mut buf);

    let paragraph = Paragraph::new(body_lines);
    paragraph.render(inner, &mut buf);

    if styled {
        apply_effect(&mut buf, area, surface_bg.unwrap_or(RColor::Reset), effect);
    }

    buffer_to_ansi_lines(&buf, styled)
}

/// Apply a real `tachyonfx` shader effect to `buf`.
pub fn apply_effect(buf: &mut Buffer, area: Rect, bg: RColor, effect: CardEffect) {
    match effect {
        CardEffect::None => {}
        CardEffect::SweepReveal { elapsed_ms } => {
            let mut fx_inst = fx::sweep_in(
                Motion::LeftToRight,
                10,
                0,
                bg,
                (260, Interpolation::CubicOut),
            );
            buf.render_effect(&mut fx_inst, area, FxDuration::from_millis(elapsed_ms));
        }
        CardEffect::Shimmer { elapsed_ms } => {
            apply_traveling_shimmer(buf, area, elapsed_ms, (125, 207, 255), true);
        }
        CardEffect::FadeReveal {
            elapsed_ms,
            duration_ms,
        } => {
            if elapsed_ms < duration_ms {
                let mut fx_inst = fx::fade_from_fg(bg, (duration_ms, Interpolation::CubicOut));
                buf.render_effect(&mut fx_inst, area, FxDuration::from_millis(elapsed_ms));
            }
        }
        CardEffect::CoalesceReveal {
            elapsed_ms,
            duration_ms,
        } => {
            if elapsed_ms < duration_ms {
                let mut fx_inst = fx::coalesce((duration_ms, Interpolation::CubicOut));
                buf.render_effect(&mut fx_inst, area, FxDuration::from_millis(elapsed_ms));
            }
        }
    }
}

/// Directional per-cell traveling shimmer wave sweeping smoothly left-to-right
/// across active working labels via `tachyonfx::fx::effect_fn`.
pub fn apply_traveling_shimmer(
    buf: &mut Buffer,
    area: Rect,
    elapsed_ms: u32,
    highlight_rgb: (u8, u8, u8),
    dark: bool,
) {
    if area.is_empty() || reduced_motion() {
        return;
    }
    const PERIOD_MS: u32 = 1200;
    let phase = elapsed_ms % PERIOD_MS;
    let target = if dark {
        (
            highlight_rgb.0.saturating_add(40),
            highlight_rgb.1.saturating_add(40),
            highlight_rgb.2.saturating_add(40),
        )
    } else {
        (
            highlight_rgb.0.saturating_sub(24),
            highlight_rgb.1.saturating_sub(24),
            highlight_rgb.2.saturating_sub(24),
        )
    };
    let mut effect = fx::effect_fn(
        (),
        (PERIOD_MS, Interpolation::Linear),
        move |_, ctx, cells| {
            let width = f32::from(ctx.area.width.max(1));
            // Wave crest sweeps from -0.25 to 1.25 across the label width.
            let center = ctx.alpha() * 1.5 - 0.25;
            let sigma = 0.22f32;
            for (pos, cell) in cells {
                if let RColor::Rgb(r, g, b) = cell.fg {
                    let rel_x = f32::from(pos.x.saturating_sub(ctx.area.x)) / width;
                    let dist = (rel_x - center) / sigma;
                    let strength = (-0.5 * dist * dist).exp() * 0.65;
                    if strength > 0.02 {
                        let mix = |a: u8, t: u8| -> u8 {
                            (f32::from(a) * (1.0 - strength) + f32::from(t) * strength)
                                .round()
                                .clamp(0.0, 255.0) as u8
                        };
                        cell.fg = RColor::Rgb(mix(r, target.0), mix(g, target.1), mix(b, target.2));
                    }
                }
            }
        },
    );
    buf.render_effect(&mut effect, area, FxDuration::from_millis(phase));
}

/// Crisp 140ms `fade_from_fg` reveal applied when a modal or palette opens.
pub fn apply_modal_reveal(buf: &mut Buffer, area: Rect, from_bg: RColor, elapsed_ms: u32) {
    const DURATION_MS: u32 = 140;
    if area.is_empty() || elapsed_ms >= DURATION_MS || reduced_motion() {
        return;
    }
    let mut effect = fx::fade_from_fg(from_bg, (DURATION_MS, Interpolation::CubicOut));
    buf.render_effect(&mut effect, area, FxDuration::from_millis(elapsed_ms));
}

/// Crisp 150ms `coalesce` reveal applied on initial welcome wordmark launch.
pub fn apply_welcome_coalesce(buf: &mut Buffer, area: Rect, elapsed_ms: u32) {
    const DURATION_MS: u32 = 150;
    if area.is_empty() || elapsed_ms >= DURATION_MS || reduced_motion() {
        return;
    }
    let mut effect = fx::coalesce((DURATION_MS, Interpolation::CubicOut));
    buf.render_effect(&mut effect, area, FxDuration::from_millis(elapsed_ms));
}

/// Smooth sinusoidal breathing tint for `WaitingApproval` / `Plan` rails.
pub fn breathing_color(
    base_rgb: (u8, u8, u8),
    peak_rgb: (u8, u8, u8),
    elapsed_ms: u32,
    depth: ColorDepth,
    fallback: RColor,
) -> RColor {
    if depth != ColorDepth::TrueColor {
        return fallback;
    }
    if reduced_motion() {
        return RColor::Rgb(base_rgb.0, base_rgb.1, base_rgb.2);
    }
    let phase = (elapsed_ms % 1800) as f32 / 1800.0 * std::f32::consts::TAU;
    let t = (phase.sin() * 0.5 + 0.5) * 0.55;
    let mix = |a: u8, b: u8| -> u8 {
        (f32::from(a) * (1.0 - t) + f32::from(b) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    RColor::Rgb(
        mix(base_rgb.0, peak_rgb.0),
        mix(base_rgb.1, peak_rgb.1),
        mix(base_rgb.2, peak_rgb.2),
    )
}

/// Serialize a `ratatui::buffer::Buffer` to ANSI lines with minimal delta SGR transitions.
pub fn buffer_to_ansi_lines(buf: &Buffer, styled: bool) -> Vec<String> {
    let area = *buf.area();
    let mut lines = Vec::with_capacity(usize::from(area.height));
    let mut row_bytes = Vec::with_capacity(usize::from(area.width) * 4);
    for y in area.top()..area.bottom() {
        row_bytes.clear();
        let mut active_style = RStyle::default();
        let mut skip_cols = 0usize;
        for x in area.left()..area.right() {
            if skip_cols > 0 {
                skip_cols -= 1;
                continue;
            }
            let Some(cell) = buf.cell((x, y)) else {
                continue;
            };
            if cell.diff_option == ratatui::buffer::CellDiffOption::Skip {
                continue;
            }
            let cell_style = cell.style();
            if styled && cell_style != active_style {
                write_sgr_delta(&mut row_bytes, active_style, cell_style);
                active_style = cell_style;
            }
            let sym = cell.symbol();
            row_bytes.extend_from_slice(sym.as_bytes());
            skip_cols = unicode_width::UnicodeWidthStr::width(sym).saturating_sub(1);
        }
        if styled && !is_plain_style(active_style) {
            row_bytes.extend_from_slice(b"\x1b[0m");
        }
        let text = String::from_utf8_lossy(&row_bytes);
        if !styled {
            lines.push(text.trim_end().to_owned());
        } else {
            lines.push(text.into_owned());
        }
    }
    lines
}

/// Whether `style` carries no modifiers and default/reset colors.
pub fn is_plain_style(style: RStyle) -> bool {
    style.add_modifier.is_empty()
        && norm_color(style.fg) == RColor::Reset
        && norm_color(style.bg) == RColor::Reset
        && norm_color(style.underline_color) == RColor::Reset
}

fn norm_color(color: Option<RColor>) -> RColor {
    color.unwrap_or(RColor::Reset)
}

/// Write the minimal delta SGR sequence transitioning terminal style from
/// `from` to `to` directly into `out` with zero intermediate `String`
/// allocations. Preserves `Modifier::CROSSED_OUT` (SGR `9`/`29`) and
/// `underline_color` (`58;2;r;g;b`, `58;5;i`, `59`).
pub fn write_sgr_delta(out: &mut Vec<u8>, from: RStyle, to: RStyle) {
    let from_fg = norm_color(from.fg);
    let to_fg = norm_color(to.fg);
    let from_bg = norm_color(from.bg);
    let to_bg = norm_color(to.bg);
    let from_ul = norm_color(from.underline_color);
    let to_ul = norm_color(to.underline_color);

    if from.add_modifier == to.add_modifier
        && from_fg == to_fg
        && from_bg == to_bg
        && from_ul == to_ul
    {
        return;
    }
    if is_plain_style(to) {
        out.extend_from_slice(b"\x1b[0m");
        return;
    }

    let mut started = false;
    let sep = |out: &mut Vec<u8>, started: &mut bool| {
        if *started {
            out.push(b';');
        } else {
            out.extend_from_slice(b"\x1b[");
            *started = true;
        }
    };

    let from_m = from.add_modifier;
    let to_m = to.add_modifier;

    // BOLD (1) and DIM (2) share the single reset SGR 22.
    let bold_off = from_m.contains(Modifier::BOLD) && !to_m.contains(Modifier::BOLD);
    let dim_off = from_m.contains(Modifier::DIM) && !to_m.contains(Modifier::DIM);
    if bold_off || dim_off {
        sep(out, &mut started);
        out.extend_from_slice(b"22");
        if to_m.contains(Modifier::BOLD) {
            sep(out, &mut started);
            out.push(b'1');
        }
        if to_m.contains(Modifier::DIM) {
            sep(out, &mut started);
            out.push(b'2');
        }
    } else {
        if !from_m.contains(Modifier::BOLD) && to_m.contains(Modifier::BOLD) {
            sep(out, &mut started);
            out.push(b'1');
        }
        if !from_m.contains(Modifier::DIM) && to_m.contains(Modifier::DIM) {
            sep(out, &mut started);
            out.push(b'2');
        }
    }

    let toggle = |out: &mut Vec<u8>, started: &mut bool, flag: Modifier, on: &[u8], off: &[u8]| {
        let had = from_m.contains(flag);
        let want = to_m.contains(flag);
        if had != want {
            sep(out, started);
            out.extend_from_slice(if want { on } else { off });
        }
    };
    toggle(out, &mut started, Modifier::ITALIC, b"3", b"23");
    toggle(out, &mut started, Modifier::UNDERLINED, b"4", b"24");
    toggle(out, &mut started, Modifier::REVERSED, b"7", b"27");
    toggle(out, &mut started, Modifier::CROSSED_OUT, b"9", b"29");

    if from_fg != to_fg {
        sep(out, &mut started);
        write_rcolor_sgr(out, to_fg, ColorSlot::Fg);
    }
    if from_bg != to_bg {
        sep(out, &mut started);
        write_rcolor_sgr(out, to_bg, ColorSlot::Bg);
    }
    if from_ul != to_ul {
        sep(out, &mut started);
        write_rcolor_sgr(out, to_ul, ColorSlot::Underline);
    }

    if started {
        out.push(b'm');
    }
}

#[derive(Clone, Copy)]
enum ColorSlot {
    Fg,
    Bg,
    Underline,
}

fn write_rcolor_sgr(out: &mut Vec<u8>, color: RColor, slot: ColorSlot) {
    match slot {
        ColorSlot::Underline => match color {
            RColor::Rgb(r, g, b) => {
                let _ = write!(out, "58;2;{r};{g};{b}");
            }
            RColor::Indexed(i) => {
                let _ = write!(out, "58;5;{i}");
            }
            RColor::Reset => out.extend_from_slice(b"59"),
            basic => {
                if let Some(idx) = basic_color_index(basic) {
                    let _ = write!(out, "58;5;{idx}");
                } else {
                    out.extend_from_slice(b"59");
                }
            }
        },
        ColorSlot::Fg | ColorSlot::Bg => {
            let bg = matches!(slot, ColorSlot::Bg);
            let prefix = if bg { 48u8 } else { 38u8 };
            match color {
                RColor::Rgb(r, g, b) => {
                    let _ = write!(out, "{prefix};2;{r};{g};{b}");
                }
                RColor::Indexed(i) => {
                    let _ = write!(out, "{prefix};5;{i}");
                }
                RColor::Reset => out.extend_from_slice(if bg { b"49" } else { b"39" }),
                RColor::Black => out.extend_from_slice(if bg { b"40" } else { b"30" }),
                RColor::Red => out.extend_from_slice(if bg { b"41" } else { b"31" }),
                RColor::Green => out.extend_from_slice(if bg { b"42" } else { b"32" }),
                RColor::Yellow => out.extend_from_slice(if bg { b"43" } else { b"33" }),
                RColor::Blue => out.extend_from_slice(if bg { b"44" } else { b"34" }),
                RColor::Magenta => out.extend_from_slice(if bg { b"45" } else { b"35" }),
                RColor::Cyan => out.extend_from_slice(if bg { b"46" } else { b"36" }),
                RColor::Gray => out.extend_from_slice(if bg { b"47" } else { b"37" }),
                RColor::DarkGray => out.extend_from_slice(if bg { b"100" } else { b"90" }),
                RColor::LightRed => out.extend_from_slice(if bg { b"101" } else { b"91" }),
                RColor::LightGreen => out.extend_from_slice(if bg { b"102" } else { b"92" }),
                RColor::LightYellow => out.extend_from_slice(if bg { b"103" } else { b"93" }),
                RColor::LightBlue => out.extend_from_slice(if bg { b"104" } else { b"94" }),
                RColor::LightMagenta => out.extend_from_slice(if bg { b"105" } else { b"95" }),
                RColor::LightCyan => out.extend_from_slice(if bg { b"106" } else { b"96" }),
                RColor::White => out.extend_from_slice(if bg { b"107" } else { b"97" }),
            }
        }
    }
}

fn basic_color_index(color: RColor) -> Option<u8> {
    match color {
        RColor::Black => Some(0),
        RColor::Red => Some(1),
        RColor::Green => Some(2),
        RColor::Yellow => Some(3),
        RColor::Blue => Some(4),
        RColor::Magenta => Some(5),
        RColor::Cyan => Some(6),
        RColor::Gray => Some(7),
        RColor::DarkGray => Some(8),
        RColor::LightRed => Some(9),
        RColor::LightGreen => Some(10),
        RColor::LightYellow => Some(11),
        RColor::LightBlue => Some(12),
        RColor::LightMagenta => Some(13),
        RColor::LightCyan => Some(14),
        RColor::White => Some(15),
        _ => None,
    }
}

/// Convenience helper for creating a styled `Span` with an optional card background.
pub fn styled_span<'a>(
    text: impl Into<String>,
    fg: RColor,
    bg: Option<RColor>,
    bold: bool,
    styled: bool,
) -> Span<'a> {
    let text = text.into();
    if !styled {
        return Span::raw(text);
    }
    let mut style = RStyle::default().fg(fg);
    if let Some(bg) = bg {
        style = style.bg(bg);
    }
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    Span::styled(text, style)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratatui_card_renders_rounded_borders_and_tachyonfx_sweep() {
        let theme = Theme::dark_truecolor();
        let surfaces = CardSurfaces::for_theme(theme);
        let title = Line::from(vec![styled_span(
            " ✓ 3 tools completed ",
            surfaces.border_success,
            Some(surfaces.card_bg),
            true,
            true,
        )]);
        let right = Line::from(vec![styled_span(
            " ▾ collapse ",
            surfaces.border_accent,
            Some(surfaces.card_bg),
            false,
            true,
        )]);
        let body = vec![Line::from(" ├─ Read file auth.rs  18ms")];
        let lines = render_card(
            title,
            Some(right),
            body,
            64,
            surfaces.border_accent,
            Some(surfaces.card_bg),
            CardEffect::SweepReveal { elapsed_ms: 260 },
            true,
        );
        assert_eq!(lines.len(), 3);
        let plain0 = console::strip_ansi_codes(&lines[0]);
        assert!(plain0.starts_with('╭'));
        assert!(plain0.ends_with('╮'));
        assert!(plain0.contains("3 tools completed"));
        assert!(plain0.contains("collapse"));
        let plain2 = console::strip_ansi_codes(&lines[2]);
        assert!(plain2.starts_with('╰'));
        assert!(plain2.ends_with('╯'));
        // Verify TrueColor card surface background from Theme::surfaces() (#141a26) was emitted.
        assert!(lines[1].contains("48;2;20;26;38"), "{:?}", lines[1]);

        // Verify CardSurfaces honors distinct ThemePresets instead of only polarity.
        let nord = CardSurfaces::for_theme(Theme::from_preset(
            crate::terminal::ui::theme::ThemePreset::Nord,
            ColorDepth::TrueColor,
        ));
        assert_eq!(nord.card_bg, RColor::Rgb(46, 52, 64));
        assert_ne!(nord.card_bg, surfaces.card_bg);
    }

    #[test]
    fn delta_sgr_preserves_crossed_out_and_underline_color_and_minimal_transitions() {
        let mut out = Vec::new();
        let plain = RStyle::default();
        let struck_ul = RStyle::default()
            .fg(RColor::Rgb(200, 100, 50))
            .underline_color(RColor::Rgb(255, 80, 90))
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED | Modifier::CROSSED_OUT);
        write_sgr_delta(&mut out, plain, struck_ul);
        let first = String::from_utf8(out.clone()).unwrap();
        assert_eq!(
            first, "\x1b[1;4;9;38;2;200;100;50;58;2;255;80;90m",
            "{first:?}"
        );

        // Transition: drop CROSSED_OUT and switch underline_color to 256-color index.
        out.clear();
        let next = RStyle::default()
            .fg(RColor::Rgb(200, 100, 50))
            .underline_color(RColor::Indexed(196))
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        write_sgr_delta(&mut out, struck_ul, next);
        let delta = String::from_utf8(out.clone()).unwrap();
        assert_eq!(delta, "\x1b[29;58;5;196m", "{delta:?}");

        // Reset underline_color while keeping BOLD.
        out.clear();
        let only_bold = RStyle::default()
            .fg(RColor::Rgb(200, 100, 50))
            .add_modifier(Modifier::BOLD);
        write_sgr_delta(&mut out, next, only_bold);
        assert_eq!(String::from_utf8(out.clone()).unwrap(), "\x1b[24;59m");

        // Equivalent Reset vs None produces zero bytes.
        out.clear();
        let cell_reset = RStyle::default()
            .fg(RColor::Reset)
            .bg(RColor::Reset)
            .underline_color(RColor::Reset);
        write_sgr_delta(&mut out, plain, cell_reset);
        assert!(out.is_empty(), "{out:?}");
    }
}
