//! The grid every part of the workspace lines up on, and the inks it is
//! painted with.
//!
//! The main pane holds one column that fills it but for a gutter on each side.
//! Its first cell is for a mark (a rail, a tick, a cursor), its text starts two
//! cells in, and surfaces such as the composer or a code block span all of it.
//! Header, conversation, composer and footer use the same column, so their
//! edges always meet.

use super::fill_rect_bg;
use crate::terminal::tui::markdown_lines::{StyledLine, rcolor};
use crate::terminal::tui::screen::HyperlinkLayer;
use crate::terminal::ui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

/// The narrowest terminal that has room for the sidebar.
pub const SIDEBAR_MIN_COLS: u16 = 108;
pub const SIDEBAR_WIDTH: u16 = 36;
pub const SIDEBAR_MIN_WIDTH: u16 = 24;
pub const SIDEBAR_MAX_WIDTH: u16 = 64;
/// Cells from the column's left edge to its text.
pub const TEXT_INSET: u16 = 2;
/// Cells between the column's edges that hold no text: the inset, and as much
/// on the right.
pub const TEXT_MARGIN: u16 = TEXT_INSET * 2;

/// Below this there is only room for the composer's input.
pub fn is_tiny(width: u16, height: u16) -> bool {
    width < 24 || height < 7
}

/// Clamp `requested` sidebar width to safe bounds for a terminal of `total_width`.
pub fn clamp_sidebar_width(total_width: u16, requested: u16) -> u16 {
    let max_fit = total_width
        .saturating_sub(52)
        .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
    requested.clamp(SIDEBAR_MIN_WIDTH, max_fit)
}

/// The main pane, and the sidebar when it is open and fits (using default width).
pub fn panes(area: Rect, sidebar_open: bool) -> (Rect, Option<Rect>) {
    panes_with_width(area, sidebar_open, SIDEBAR_WIDTH)
}

/// The main pane, and the user-resized sidebar when it is open and fits.
pub fn panes_with_width(
    area: Rect,
    sidebar_open: bool,
    sidebar_width: u16,
) -> (Rect, Option<Rect>) {
    if !sidebar_open || area.width < SIDEBAR_MIN_COLS || area.height < 12 {
        return (area, None);
    }
    let side_w = clamp_sidebar_width(area.width, sidebar_width);
    let main = Rect {
        width: area.width - side_w,
        ..area
    };
    let side = Rect {
        x: main.right(),
        width: side_w,
        ..area
    };
    (main, Some(side))
}

/// The column inside `pane`, over all of its rows.
pub fn column(pane: Rect) -> Rect {
    let gutter = if pane.width < 60 { 1 } else { 2 };
    Rect {
        x: pane.x + gutter.min(pane.width),
        width: pane.width.saturating_sub(gutter * 2),
        ..pane
    }
}

/// Cells of the composer's input on a terminal of this size.
pub fn editor_width(width: u16, height: u16, sidebar_open: bool) -> usize {
    editor_width_with_sidebar(width, height, sidebar_open, SIDEBAR_WIDTH)
}

/// Cells of the composer's input on a terminal of this size with a custom sidebar width.
pub fn editor_width_with_sidebar(
    width: u16,
    height: u16,
    sidebar_open: bool,
    sidebar_width: u16,
) -> usize {
    let cells = if is_tiny(width, height) {
        width.saturating_sub(3)
    } else {
        let (main, _) =
            panes_with_width(Rect::new(0, 0, width, height), sidebar_open, sidebar_width);
        column(main).width.saturating_sub(TEXT_MARGIN)
    };
    usize::from(cells).max(1)
}

/// Rows of the header. The middle one of three, or the first, has the text.
pub fn header_rows(height: u16) -> u16 {
    match height {
        ..12 => 1,
        12..30 => 2,
        _ => 3,
    }
}

/// The theme's colours as this terminal shows them; without styling, every
/// style is plain.
#[derive(Clone, Copy)]
pub struct Ink {
    pub styled: bool,
    pub canvas: RColor,
    pub sidebar: RColor,
    pub card: RColor,
    pub raised: RColor,
    pub well: RColor,
    pub primary: RColor,
    pub secondary: RColor,
    pub muted: RColor,
    pub faint: RColor,
    pub accent: RColor,
    pub accent_secondary: RColor,
    pub success: RColor,
    pub warning: RColor,
    pub danger: RColor,
    pub selected: RColor,
    pub selected_bg: RColor,
}

impl Ink {
    pub fn new(theme: Theme, styled: bool) -> Self {
        let surfaces = theme.surfaces();
        let palette = theme.palette;
        let color = |color| rcolor(color, theme);
        Self {
            styled,
            canvas: color(surfaces.canvas_bg),
            sidebar: color(surfaces.sidebar_bg),
            card: color(surfaces.card_bg),
            raised: color(surfaces.elevated_bg),
            well: color(surfaces.code_bg),
            primary: color(surfaces.text_primary),
            secondary: color(surfaces.text_secondary),
            muted: color(surfaces.text_muted),
            faint: color(surfaces.hairline),
            accent: color(palette.accent),
            accent_secondary: color(surfaces.accent_secondary),
            success: color(palette.success),
            warning: color(palette.warning),
            danger: color(palette.danger),
            selected: color(palette.selected_fg),
            selected_bg: color(palette.selected_bg),
        }
    }

    pub fn on(self, fg: RColor, bg: RColor) -> RStyle {
        if self.styled {
            RStyle::default().fg(fg).bg(bg)
        } else {
            RStyle::default()
        }
    }

    pub fn bold(self, fg: RColor, bg: RColor) -> RStyle {
        if self.styled {
            self.on(fg, bg).add_modifier(Modifier::BOLD)
        } else {
            RStyle::default()
        }
    }

    pub fn italic(self, fg: RColor, bg: RColor) -> RStyle {
        if self.styled {
            self.on(fg, bg).add_modifier(Modifier::ITALIC)
        } else {
            RStyle::default()
        }
    }

    /// Empty `rect` onto `bg`.
    pub fn fill(self, buf: &mut Buffer, rect: Rect, bg: RColor) {
        let bg = if self.styled { bg } else { RColor::Reset };
        fill_rect_bg(buf, rect, bg);
    }

    /// The upper edge of a `bg` surface: half a row of it over `above`, so a
    /// card has padding without taking whole rows. A rule without colours.
    pub fn top_edge(self, buf: &mut Buffer, row: Rect, bg: RColor, above: RColor) {
        self.edge(buf, row, "▄", bg, above);
    }

    /// The lower edge of a `bg` surface over `below`.
    pub fn bottom_edge(self, buf: &mut Buffer, row: Rect, bg: RColor, below: RColor) {
        self.edge(buf, row, "▀", bg, below);
    }

    fn edge(self, buf: &mut Buffer, row: Rect, half: &str, bg: RColor, beyond: RColor) {
        let line = Line::from(self.edge_span(half, usize::from(row.width), bg, beyond));
        put(buf, row, line);
    }

    pub fn edge_span(self, half: &str, width: usize, bg: RColor, beyond: RColor) -> Span<'static> {
        let symbol = if self.styled { half } else { "─" };
        Span::styled(symbol.repeat(width), self.on(bg, beyond))
    }

    /// One edge of a surface among lines of text on the canvas.
    pub fn edge_line(self, half: &str, width: usize, bg: RColor) -> Line<'static> {
        Line::from(self.edge_span(half, width, bg, self.canvas))
    }

    /// The colour of how full something is: quiet until it matters.
    pub fn level(self, percent: usize) -> RColor {
        match percent {
            0..60 => self.secondary,
            60..85 => self.warning,
            _ => self.danger,
        }
    }

    /// The colour for a canonical [`builder_core::domain::context::ContextLevel`].
    pub fn context_level(self, level: builder_core::domain::context::ContextLevel) -> RColor {
        match level {
            builder_core::domain::context::ContextLevel::Ok => self.secondary,
            builder_core::domain::context::ContextLevel::Warn => self.warning,
            builder_core::domain::context::ContextLevel::Critical => self.danger,
        }
    }

    /// A thin gauge `width` cells wide.
    pub fn meter(self, percent: usize, width: usize, fg: RColor, bg: RColor) -> [Span<'static>; 2] {
        let percent = percent.min(100);
        // Anything above nothing shows.
        let filled = (percent * width).div_ceil(100);
        [
            Span::styled("━".repeat(filled), self.on(fg, bg)),
            Span::styled("─".repeat(width - filled), self.on(self.faint, bg)),
        ]
    }
}

/// Draw one line at the start of `row`.
pub fn put(buf: &mut Buffer, row: Rect, line: Line<'_>) {
    Paragraph::new(line).render(Rect { height: 1, ..row }, buf);
}

/// Draw one [`StyledLine`] at the start of `row`, populating any `OSC 8`
/// hyperlink spans in `links`.
pub fn put_styled(buf: &mut Buffer, links: &mut HyperlinkLayer, row: Rect, styled: &StyledLine) {
    put(buf, row, styled.line.clone());
    for link in &styled.links {
        let start = (link.start_col as u16).min(row.width);
        let end = (link.end_col as u16).min(row.width);
        if end > start {
            links.set_span(row.x + start, row.y, end - start, &link.url);
        }
    }
}

/// Draw one line that ends where `row` does, and tell where it starts.
pub fn put_right(buf: &mut Buffer, row: Rect, line: Line<'_>) -> u16 {
    let width = (line.width() as u16).min(row.width);
    let x = row.right() - width;
    put(buf, Rect { x, width, ..row }, line);
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_column_fills_the_pane_and_the_editor_fits_inside_it() {
        let pane = |width| column(Rect::new(0, 0, width, 40));
        assert_eq!((pane(80).x, pane(80).width), (2, 76));
        assert_eq!((pane(200).x, pane(200).width), (2, 196));

        assert_eq!(editor_width(80, 24, true), 72);
        assert_eq!(editor_width(120, 40, true), 76);
        assert_eq!(editor_width(120, 40, false), 112);
        assert_eq!(editor_width(20, 5, true), 17);
    }

    #[test]
    fn a_meter_keeps_its_width() {
        let ink = Ink::new(Theme::dark_truecolor(), false);
        for (percent, filled) in [(0, 0), (1, 1), (50, 5), (100, 10), (250, 10)] {
            let [full, rest] = ink.meter(percent, 10, ink.accent, ink.canvas);
            assert_eq!((full.width(), rest.width()), (filled, 10 - filled));
        }
    }
}
