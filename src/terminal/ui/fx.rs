//! Real Ratatui + TachyonFX card and effect renderer for the terminal UI.
//!
//! Renders rounded, surface-tinted Obsidian/Tokyo Night cards into a
//! `ratatui::buffer::Buffer`, runs `tachyonfx` shader passes (diff-line sweep
//! and subtle shimmer) on the buffer, and serializes the styled cells into
//! ANSI lines that integrate seamlessly into the inline terminal stream.

use super::theme::{Color as ThemeColor, ColorDepth, Polarity, Theme};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use std::fmt::Write as _;
use tachyonfx::{Duration as FxDuration, EffectRenderer, Interpolation, Motion, fx};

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
        match (theme.polarity, theme.depth) {
            (Polarity::Dark, ColorDepth::TrueColor) => Self {
                card_bg: RColor::Rgb(20, 24, 34),          // #141822
                header_bg: RColor::Rgb(26, 32, 46),        // #1a202e
                diff_card_bg: RColor::Rgb(14, 19, 27),     // #0e131b
                border_accent: RColor::Rgb(108, 140, 255), // #6c8cff
                border_subtle: RColor::Rgb(62, 74, 102),
                border_success: RColor::Rgb(52, 211, 153), // #34d399
                border_warning: RColor::Rgb(251, 191, 36), // #fbbf24
            },
            (Polarity::Dark, ColorDepth::Color256) => Self {
                card_bg: RColor::Indexed(234),
                header_bg: RColor::Indexed(236),
                diff_card_bg: RColor::Indexed(233),
                border_accent: RColor::Indexed(75),
                border_subtle: RColor::Indexed(240),
                border_success: RColor::Indexed(114),
                border_warning: RColor::Indexed(215),
            },
            (Polarity::Light, ColorDepth::TrueColor) => Self {
                card_bg: RColor::Rgb(246, 247, 251),
                header_bg: RColor::Rgb(236, 240, 249),
                diff_card_bg: RColor::Rgb(250, 251, 254),
                border_accent: RColor::Rgb(79, 70, 229),
                border_subtle: RColor::Rgb(180, 188, 204),
                border_success: RColor::Rgb(5, 150, 105),
                border_warning: RColor::Rgb(180, 83, 9),
            },
            (Polarity::Light, ColorDepth::Color256) => Self {
                card_bg: RColor::Indexed(255),
                header_bg: RColor::Indexed(254),
                diff_card_bg: RColor::Indexed(255),
                border_accent: RColor::Indexed(26),
                border_subtle: RColor::Indexed(248),
                border_success: RColor::Indexed(28),
                border_warning: RColor::Indexed(136),
            },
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
    /// Gentle hue/lightness shimmer used on active working badges.
    Shimmer {
        elapsed_ms: u32,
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
            let mut fx_inst = fx::hsl_shift_fg([8.0, 6.0, 8.0], (600, Interpolation::SineInOut));
            buf.render_effect(&mut fx_inst, area, FxDuration::from_millis(elapsed_ms));
        }
    }
}

/// Serialize a `ratatui::buffer::Buffer` to ANSI lines with minimal SGR transitions.
pub fn buffer_to_ansi_lines(buf: &Buffer, styled: bool) -> Vec<String> {
    let area = *buf.area();
    let mut lines = Vec::with_capacity(usize::from(area.height));
    for y in area.top()..area.bottom() {
        let mut line = String::with_capacity(usize::from(area.width) * 2);
        let mut active_style = RStyle::default();
        let mut has_open_style = false;
        let mut x = area.left();
        while x < area.right() {
            let Some(cell) = buf.cell((x, y)) else {
                x += 1;
                continue;
            };
            let sym = cell.symbol();
            let cell_style = cell.style();
            if styled && cell_style != active_style {
                if has_open_style {
                    line.push_str("\x1b[0m");
                }
                let seq = ratatui_style_to_sgr(cell_style);
                if seq.is_empty() {
                    has_open_style = false;
                } else {
                    line.push_str(&seq);
                    has_open_style = true;
                }
                active_style = cell_style;
            }
            line.push_str(sym);
            let adv = unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
            x = x.saturating_add(adv);
        }
        if styled && has_open_style {
            line.push_str("\x1b[0m");
        }
        if !styled {
            let trimmed = line.trim_end().to_owned();
            lines.push(trimmed);
        } else {
            lines.push(line);
        }
    }
    lines
}

fn ratatui_style_to_sgr(style: RStyle) -> String {
    let mut parts: Vec<String> = Vec::new();
    if style.add_modifier.contains(Modifier::BOLD) {
        parts.push("1".into());
    }
    if style.add_modifier.contains(Modifier::DIM) {
        parts.push("2".into());
    }
    if style.add_modifier.contains(Modifier::ITALIC) {
        parts.push("3".into());
    }
    if style.add_modifier.contains(Modifier::UNDERLINED) {
        parts.push("4".into());
    }
    if let Some(fg) = style.fg
        && let Some(code) = rcolor_sgr(fg, false)
    {
        parts.push(code);
    }
    if let Some(bg) = style.bg
        && let Some(code) = rcolor_sgr(bg, true)
    {
        parts.push(code);
    }
    if parts.is_empty() {
        String::new()
    } else {
        let mut s = String::from("\x1b[");
        let _ = write!(s, "{}m", parts.join(";"));
        s
    }
}

fn rcolor_sgr(color: RColor, background: bool) -> Option<String> {
    let prefix = if background { "48" } else { "38" };
    match color {
        RColor::Rgb(r, g, b) => Some(format!("{prefix};2;{r};{g};{b}")),
        RColor::Indexed(i) => Some(format!("{prefix};5;{i}")),
        RColor::Reset => None,
        RColor::Black => Some(if background { "40" } else { "30" }.into()),
        RColor::Red => Some(if background { "41" } else { "31" }.into()),
        RColor::Green => Some(if background { "42" } else { "32" }.into()),
        RColor::Yellow => Some(if background { "43" } else { "33" }.into()),
        RColor::Blue => Some(if background { "44" } else { "34" }.into()),
        RColor::Magenta => Some(if background { "45" } else { "35" }.into()),
        RColor::Cyan => Some(if background { "46" } else { "36" }.into()),
        RColor::Gray => Some(if background { "47" } else { "37" }.into()),
        RColor::DarkGray => Some(if background { "100" } else { "90" }.into()),
        RColor::LightRed => Some(if background { "101" } else { "91" }.into()),
        RColor::LightGreen => Some(if background { "102" } else { "92" }.into()),
        RColor::LightYellow => Some(if background { "103" } else { "93" }.into()),
        RColor::LightBlue => Some(if background { "104" } else { "94" }.into()),
        RColor::LightMagenta => Some(if background { "105" } else { "95" }.into()),
        RColor::LightCyan => Some(if background { "106" } else { "96" }.into()),
        RColor::White => Some(if background { "107" } else { "97" }.into()),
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
        // Verify TrueColor card surface background (#141822) was emitted.
        assert!(lines[1].contains("48;2;20;24;34"));
    }
}
