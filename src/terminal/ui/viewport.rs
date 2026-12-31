//! Composer view-model types and lightweight cell-grid primitives shared with
//! half-block image previews and the full-screen Ratatui workspace.

use super::image_render::ImagePreview;
use super::theme::{Color, ColorDepth};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Rectangular region in terminal cell coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn right(self) -> u16 {
        self.x.saturating_add(self.width)
    }

    pub const fn bottom(self) -> u16 {
        self.y.saturating_add(self.height)
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub fn intersection(self, other: Self) -> Self {
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = self.right().min(other.right());
        let y2 = self.bottom().min(other.bottom());
        if x2 <= x1 || y2 <= y1 {
            Self::default()
        } else {
            Self::new(x1, y1, x2 - x1, y2 - y1)
        }
    }
}

/// Terminal cell color (RGB or 256-palette fallback).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellColor {
    Rgb(u8, u8, u8),
    Indexed(u8),
}

impl CellColor {
    pub fn from_theme_color(color: Color, depth: ColorDepth) -> Self {
        match depth {
            ColorDepth::TrueColor => Self::Rgb(color.rgb.0, color.rgb.1, color.rgb.2),
            ColorDepth::Color256 => Self::Indexed(color.ansi256),
        }
    }

    fn fg_sgr(self) -> String {
        match self {
            Self::Rgb(r, g, b) => format!("38;2;{r};{g};{b}"),
            Self::Indexed(idx) => format!("38;5;{idx}"),
        }
    }

    fn bg_sgr(self) -> String {
        match self {
            Self::Rgb(r, g, b) => format!("48;2;{r};{g};{b}"),
            Self::Indexed(idx) => format!("48;5;{idx}"),
        }
    }
}

/// Visual attributes for a single terminal cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Option<CellColor>,
    pub bg: Option<CellColor>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
}

impl Style {
    pub const fn fg(mut self, color: CellColor) -> Self {
        self.fg = Some(color);
        self
    }

    pub const fn bg(mut self, color: CellColor) -> Self {
        self.bg = Some(color);
        self
    }

    fn is_plain(self) -> bool {
        self.fg.is_none()
            && self.bg.is_none()
            && !self.bold
            && !self.dim
            && !self.italic
            && !self.underline
    }

    fn sgr_sequence(self) -> String {
        if self.is_plain() {
            return String::new();
        }
        let mut parts: Vec<String> = Vec::new();
        if self.bold {
            parts.push("1".into());
        }
        if self.dim {
            parts.push("2".into());
        }
        if self.italic {
            parts.push("3".into());
        }
        if self.underline {
            parts.push("4".into());
        }
        if let Some(fg) = self.fg {
            parts.push(fg.fg_sgr());
        }
        if let Some(bg) = self.bg {
            parts.push(bg.bg_sgr());
        }
        format!("\x1b[{}m", parts.join(";"))
    }
}

/// One cell in a half-block preview buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub symbol: String,
    pub style: Style,
    /// Marks trailing columns occupied by a wide (2-cell) grapheme.
    pub skip: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            symbol: " ".to_owned(),
            style: Style::default(),
            skip: false,
        }
    }
}

impl Cell {
    pub fn set_char(&mut self, ch: char) {
        self.symbol.clear();
        self.symbol.push(ch);
        self.skip = false;
    }

    pub fn set_symbol(&mut self, sym: &str) {
        self.symbol.clear();
        self.symbol.push_str(sym);
        self.skip = false;
    }
}

/// Two-dimensional cell-grid buffer used by [`ImagePreview::render_to_buffer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Buffer {
    pub area: Rect,
    pub content: Vec<Cell>,
}

impl Buffer {
    pub fn empty(area: Rect) -> Self {
        let len = usize::from(area.width) * usize::from(area.height);
        Self {
            area,
            content: vec![Cell::default(); len],
        }
    }

    pub fn index_of(&self, x: u16, y: u16) -> Option<usize> {
        if x < self.area.x || y < self.area.y || x >= self.area.right() || y >= self.area.bottom() {
            return None;
        }
        let dx = usize::from(x - self.area.x);
        let dy = usize::from(y - self.area.y);
        Some(dy * usize::from(self.area.width) + dx)
    }

    pub fn cell(&self, x: u16, y: u16) -> Option<&Cell> {
        let idx = self.index_of(x, y)?;
        self.content.get(idx)
    }

    pub fn cell_mut(&mut self, x: u16, y: u16) -> Option<&mut Cell> {
        let idx = self.index_of(x, y)?;
        self.content.get_mut(idx)
    }

    /// Write `text` starting at `(x, y)` clipped to the buffer width.
    pub fn set_string(&mut self, x: u16, y: u16, text: &str, style: Style) -> u16 {
        if y < self.area.y || y >= self.area.bottom() || x >= self.area.right() {
            return x;
        }
        let mut cx = x;
        let max_x = self.area.right();
        for grapheme in text.graphemes(true) {
            if grapheme.chars().any(char::is_control) {
                continue;
            }
            let w = grapheme.width() as u16;
            if w == 0 {
                continue;
            }
            if cx.saturating_add(w) > max_x {
                break;
            }
            if let Some(cell) = self.cell_mut(cx, y) {
                cell.set_symbol(grapheme);
                cell.style = style;
            }
            if w == 2
                && let Some(next) = self.cell_mut(cx + 1, y)
            {
                next.symbol.clear();
                next.style = style;
                next.skip = true;
            }
            cx += w;
        }
        cx
    }

    /// Render the row at `y` as plain text (trimmed of trailing spaces).
    pub fn row_text(&self, y: u16) -> String {
        if y < self.area.y || y >= self.area.bottom() {
            return String::new();
        }
        let mut row = String::new();
        for x in self.area.x..self.area.right() {
            if let Some(cell) = self.cell(x, y)
                && !cell.skip
            {
                row.push_str(&cell.symbol);
            }
        }
        row.trim_end().to_owned()
    }

    /// Convert all buffer rows to terminal lines (with ANSI SGR when `styled`).
    pub fn to_ansi_lines(&self, styled: bool) -> Vec<String> {
        let mut lines = Vec::with_capacity(usize::from(self.area.height));
        for y in self.area.y..self.area.bottom() {
            let mut last_non_empty = self.area.x;
            for x in (self.area.x..self.area.right()).rev() {
                if let Some(cell) = self.cell(x, y)
                    && (cell.symbol != " " || !cell.style.is_plain() || cell.skip)
                {
                    last_non_empty = x + 1;
                    break;
                }
            }
            let mut out = String::new();
            let mut active = Style::default();
            for x in self.area.x..last_non_empty {
                let Some(cell) = self.cell(x, y) else {
                    continue;
                };
                if cell.skip {
                    continue;
                }
                if styled && cell.style != active {
                    if !active.is_plain() {
                        out.push_str("\x1b[0m");
                    }
                    if !cell.style.is_plain() {
                        out.push_str(&cell.style.sgr_sequence());
                    }
                    active = cell.style;
                }
                out.push_str(&cell.symbol);
            }
            if styled && !active.is_plain() {
                out.push_str("\x1b[0m");
            }
            lines.push(out);
        }
        lines
    }
}

/// Span kind inside the composer editor body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    Text,
    Paste,
    File,
    Image,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorSegment {
    pub text: String,
    pub kind: SegmentKind,
}

/// Row inside the inline `@` file / `/` command / reverse search popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PopupRow {
    pub text: String,
    pub selected: bool,
    /// Optional line anchor hint (e.g. `#42-55`) rendered right-aligned.
    pub anchor_hint: Option<String>,
    /// Character indices inside `text` matched by fuzzy query for highlighting.
    pub match_indices: Vec<usize>,
}

/// Composer state snapshot rendered into the full-screen Ratatui workspace.
#[derive(Clone, Debug, Default)]
pub struct ViewportFrame {
    pub subagent_dock_lines: Vec<String>,
    pub queued_prompts: Vec<String>,
    pub editor_lines: Vec<Vec<EditorSegment>>,
    pub editor_line_widths: Vec<usize>,
    pub is_empty: bool,
    pub cursor_line: usize,
    pub cursor_col: usize,
    pub palette_open: bool,
    pub detail_label: String,
    pub popup_rows: Vec<PopupRow>,
    pub panel_lines: Vec<String>,
    pub panel_focused: bool,
    pub image_previews: Vec<ImagePreview>,
    pub hint: String,
    /// What runs beside the conversation, such as a compaction; empty for
    /// nothing.
    pub background_status: String,
    /// What `^O` opens, such as `3 tools`; empty when there is nothing.
    pub tools_label: String,
    /// What `^T` opens, such as `2 agents working`.
    pub agents_label: String,
}
