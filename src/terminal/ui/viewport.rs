//! Self-contained inline cell-grid viewport and `Buffer` delivering an inline composer frame without entering the alternate screen.

use super::image_render::ImagePreview;
use super::safe;
use super::theme::{Color, ColorDepth, Theme};
use std::fmt::Write as _;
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

    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub const fn dim(mut self) -> Self {
        self.dim = true;
        self
    }

    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    pub fn patch(self, other: Self) -> Self {
        Self {
            fg: other.fg.or(self.fg),
            bg: other.bg.or(self.bg),
            bold: self.bold || other.bold,
            dim: self.dim || other.dim,
            italic: self.italic || other.italic,
            underline: self.underline || other.underline,
        }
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

/// One cell in the inline viewport grid.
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
    pub fn reset(&mut self) {
        self.symbol.clear();
        self.symbol.push(' ');
        self.style = Style::default();
        self.skip = false;
    }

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

/// Two-dimensional cell-grid buffer backing [`render_inline_viewport`].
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

    /// Apply `style` across every cell in `rect` without changing symbols.
    pub fn set_style(&mut self, rect: Rect, style: Style) {
        let clipped = self.area.intersection(rect);
        for y in clipped.y..clipped.bottom() {
            for x in clipped.x..clipped.right() {
                if let Some(cell) = self.cell_mut(x, y) {
                    cell.style = cell.style.patch(style);
                }
            }
        }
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

    /// Render all rows as plain text joined by `\n`.
    pub fn plain_text(&self) -> String {
        (self.area.y..self.area.bottom())
            .map(|y| self.row_text(y))
            .collect::<Vec<_>>()
            .join("\n")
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

/// Complete view-model rendered by [`render_inline_viewport`].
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
    pub status: String,
    pub status_label: String,
    pub context_percent: Option<u8>,
}

/// Output of [`render_inline_viewport`].
#[derive(Debug)]
pub struct RenderedViewport {
    pub buffer: Buffer,
    pub cursor: (u16, u16),
    pub status_area: Option<Rect>,
    pub editor_area: Rect,
    pub image_area: Option<Rect>,
}

/// Render [`ViewportFrame`] into an inline cell-grid [`Buffer`] sized to `width`
/// and capped at `max_height` rows. Supports full framed layout and compact
/// (`width < 24 || height < 7`) fallback without overflowing cells.
pub fn render_inline_viewport(
    frame: &ViewportFrame,
    width: u16,
    max_height: u16,
    active_theme: Theme,
    styled: bool,
) -> RenderedViewport {
    let width = width.max(1);
    let max_height = max_height.max(1);
    let depth = active_theme.depth;
    let c = |color: Color| CellColor::from_theme_color(color, depth);

    if width < 24 || max_height < 7 {
        return render_compact_viewport(frame, width, max_height, active_theme);
    }

    let available_rows = usize::from(max_height.saturating_sub(1)).max(1);
    let queued_rows = frame.queued_prompts.len().min(3);
    // A menu the person opened comes before what is only for looking at.
    let popup_rows = frame
        .popup_rows
        .len()
        .min(9)
        .min(available_rows.saturating_sub(5 + queued_rows));
    let dock_rows = frame
        .subagent_dock_lines
        .len()
        .min(10)
        .min(available_rows.saturating_sub(5 + queued_rows + popup_rows));
    let image_rows = if frame.image_previews.is_empty() || available_rows < 10 {
        0
    } else {
        3.min(available_rows.saturating_sub(7 + dock_rows + queued_rows + popup_rows))
    };
    let panel_rows =
        frame.panel_lines.len().min(10).min(
            available_rows.saturating_sub(5 + dock_rows + queued_rows + image_rows + popup_rows),
        );
    let body_budget = available_rows
        .saturating_sub(4 + dock_rows + popup_rows + panel_rows + queued_rows + image_rows)
        .max(1);
    let body_cap = if popup_rows > 0 {
        6
    } else {
        (usize::from(max_height) / 3).clamp(6, 10)
    };
    let visible = frame
        .editor_lines
        .len()
        .max(1)
        .min(body_budget)
        .min(body_cap)
        .max(1);
    let offset = frame.cursor_line.saturating_sub(visible - 1);

    let total_rows = (dock_rows + queued_rows + 4 + visible + image_rows + popup_rows + panel_rows)
        .min(available_rows)
        .max(1);
    let mut buf = Buffer::empty(Rect::new(0, 0, width, total_rows as u16));

    let card_bg = match (active_theme.polarity, depth) {
        (super::theme::Polarity::Dark, ColorDepth::TrueColor) => Some(CellColor::Rgb(20, 24, 34)),
        (super::theme::Polarity::Dark, ColorDepth::Color256) => Some(CellColor::Indexed(234)),
        (super::theme::Polarity::Light, ColorDepth::TrueColor) => {
            Some(CellColor::Rgb(246, 247, 251))
        }
        (super::theme::Polarity::Light, ColorDepth::Color256) => Some(CellColor::Indexed(255)),
    };
    let dock_bg = match (active_theme.polarity, depth) {
        (super::theme::Polarity::Dark, ColorDepth::TrueColor) => Some(CellColor::Rgb(15, 19, 29)),
        (super::theme::Polarity::Dark, ColorDepth::Color256) => Some(CellColor::Indexed(233)),
        (super::theme::Polarity::Light, ColorDepth::TrueColor) => {
            Some(CellColor::Rgb(240, 243, 249))
        }
        (super::theme::Polarity::Light, ColorDepth::Color256) => Some(CellColor::Indexed(254)),
    };
    let pill_bg = Some(c(active_theme.palette.selected_bg));
    let on_bg = |mut s: Style, bg: Option<CellColor>| -> Style {
        if styled && let Some(bg_c) = bg {
            s.bg = Some(bg_c);
        }
        s
    };

    let border_style = on_bg(Style::default().fg(c(active_theme.palette.link)), card_bg);
    let dock_border_style = on_bg(Style::default().fg(c(active_theme.palette.link)), dock_bg);
    let accent_style = on_bg(
        Style::default().fg(c(active_theme.palette.accent)).bold(),
        card_bg,
    );
    let muted_style = Style::default().fg(c(active_theme.palette.muted));
    let card_muted_style = on_bg(muted_style, card_bg);
    let text_style = Style::default().fg(c(active_theme.palette.title));
    let card_text_style = on_bg(text_style, card_bg);
    let warning_style = Style::default().fg(c(active_theme.palette.warning)).bold();
    let success_style = Style::default().fg(c(active_theme.palette.success));
    let danger_style = Style::default().fg(c(active_theme.palette.danger));
    let selected_style = Style::default()
        .fg(c(active_theme.palette.selected_fg))
        .bg(c(active_theme.palette.selected_bg))
        .bold();
    let paste_style = Style::default()
        .fg(c(active_theme.palette.paste_fg))
        .bg(c(active_theme.palette.paste_bg));

    let box_x = 2u16;
    let box_w = usize::from(width).saturating_sub(4).max(4);
    let inner_w = box_w.saturating_sub(2);
    let content_w = usize::from(width).saturating_sub(10).max(1);

    let fill_row_bg = |buf: &mut Buffer, row_y: u16, x0: u16, w: usize, bg: Option<CellColor>| {
        if styled && let Some(bg_c) = bg {
            let s = Style::default().bg(bg_c);
            for dx in 0..w {
                let x = x0.saturating_add(dx as u16);
                if let Some(cell) = buf.cell_mut(x, row_y) {
                    cell.style = s;
                }
            }
        }
    };

    let mut y: u16 = 0;

    // 0. Subagent panel above the composer
    for line in frame.subagent_dock_lines.iter().take(dock_rows) {
        if y >= total_rows as u16 {
            break;
        }
        fill_row_bg(&mut buf, y, box_x, box_w, dock_bg);
        let stripped = console::strip_ansi_codes(line);
        // The panel is drawn with its own margin; here it lines up with the
        // composer.
        let row = safe(stripped.strip_prefix("  ").unwrap_or(&stripped));
        let clipped = clip_str(&row, box_w.max(1));
        let style = if clipped.starts_with("╭") || clipped.starts_with("╰") {
            dock_border_style
        } else if clipped.contains("✕") {
            on_bg(danger_style, dock_bg)
        } else if clipped.contains("■") {
            on_bg(muted_style, dock_bg)
        } else if clipped.contains("⏸")
            || clipped.contains("⏳")
            || clipped.contains("waiting for slot")
        {
            on_bg(warning_style, dock_bg)
        } else if clipped.contains("✓") {
            on_bg(success_style, dock_bg)
        } else if clipped.contains("⠋")
            || clipped.contains("⠙")
            || clipped.contains("⠹")
            || clipped.contains("⠸")
            || clipped.contains("⠼")
            || clipped.contains("⠴")
            || clipped.contains("⠦")
            || clipped.contains("⠧")
            || clipped.contains("⠇")
            || clipped.contains("⠏")
        {
            on_bg(
                Style::default().fg(c(active_theme.palette.accent)).bold(),
                dock_bg,
            )
        } else {
            on_bg(text_style, dock_bg)
        };
        buf.set_string(box_x, y, &clipped, style);
        y += 1;
    }

    // 1. Queued prompt rows above composer
    for queued in frame.queued_prompts.iter().take(queued_rows) {
        if y >= total_rows as u16 {
            break;
        }
        fill_row_bg(&mut buf, y, box_x, box_w, pill_bg);
        let clean = safe(queued);
        let right_tag = "next turn";
        let max_left = box_w.saturating_sub(14 + right_tag.len());
        let preview = clip_str(&clean, max_left);
        buf.set_string(
            box_x + 1,
            y,
            "↳ Queued: ",
            on_bg(
                Style::default().fg(c(active_theme.palette.accent)).bold(),
                pill_bg,
            ),
        );
        buf.set_string(box_x + 11, y, &preview, on_bg(text_style, pill_bg));
        let rx = box_x + box_w.saturating_sub(right_tag.len() + 1) as u16;
        if rx > box_x + 11 {
            buf.set_string(rx, y, right_tag, on_bg(muted_style, pill_bg));
        }
        y += 1;
    }

    // 2. Top rounded border
    let editor_top_y = y;
    if y < total_rows as u16 {
        fill_row_bg(&mut buf, y, box_x, box_w, card_bg);
        let title = if frame.palette_open {
            "Command Palette"
        } else {
            "Message"
        };
        let label = clip_str(title, inner_w.saturating_sub(3));
        let label_cells = label.width();
        if inner_w < label_cells + 3 {
            let line = format!("╭{}╮", "─".repeat(inner_w));
            buf.set_string(box_x, y, &line, border_style);
        } else {
            let fill = inner_w.saturating_sub(label_cells + 3);
            let mut cx = buf.set_string(box_x, y, "╭─ ", border_style);
            cx = buf.set_string(cx, y, &label, accent_style);
            let tail = format!(" {}╮", "─".repeat(fill));
            buf.set_string(cx, y, &tail, border_style);
        }
        y += 1;
    }

    // 3. Editor body lines
    for row_idx in 0..visible {
        if y >= total_rows as u16 {
            break;
        }
        fill_row_bg(&mut buf, y, box_x, box_w, card_bg);
        let line_idx = offset + row_idx;
        buf.set_string(box_x, y, "│ ", border_style);
        let prompt_str = if line_idx == frame.cursor_line {
            "› "
        } else {
            "  "
        };
        let mut cx = buf.set_string(box_x + 2, y, prompt_str, accent_style);

        if frame.is_empty && row_idx == 0 {
            let placeholder = clip_str("Ask Builder…", content_w);
            buf.set_string(cx, y, &placeholder, card_muted_style);
        } else if let Some(segments) = frame.editor_lines.get(line_idx) {
            for seg in segments {
                let seg_style = match seg.kind {
                    SegmentKind::Text => card_text_style,
                    SegmentKind::Paste => paste_style,
                    SegmentKind::File => accent_style,
                    SegmentKind::Image => on_bg(success_style, card_bg),
                };
                cx = buf.set_string(cx, y, &safe(&seg.text), seg_style);
            }
        }
        let right_border_x = box_x + box_w as u16 - 1;
        buf.set_string(right_border_x, y, "│", border_style);
        y += 1;
    }

    // 4. Bottom rounded border with optional line/file/image detail
    if y < total_rows as u16 {
        fill_row_bg(&mut buf, y, box_x, box_w, card_bg);
        if frame.detail_label.is_empty() {
            let line = format!("╰{}╯", "─".repeat(inner_w));
            buf.set_string(box_x, y, &line, border_style);
        } else {
            let detail = clip_str(&safe(&frame.detail_label), inner_w.saturating_sub(2));
            let detail_cells = detail.width();
            let left_fill = inner_w.saturating_sub(detail_cells + 1);
            let mut cx = buf.set_string(
                box_x,
                y,
                &format!("╰{}", "─".repeat(left_fill)),
                border_style,
            );
            cx = buf.set_string(cx, y, &detail, card_muted_style);
            buf.set_string(cx, y, "─╯", border_style);
        }
        y += 1;
    }
    let editor_area = Rect::new(
        box_x,
        editor_top_y,
        box_w as u16,
        y.saturating_sub(editor_top_y),
    );

    // 5. Inline image preview (latest attached image)
    let image_area = if image_rows > 0
        && let Some(preview) = frame.image_previews.last()
        && y < total_rows as u16
    {
        let rect = Rect::new(
            box_x,
            y,
            (box_w as u16).min(36),
            (image_rows as u16).min(total_rows as u16 - y),
        );
        preview.render_to_buffer(rect, &mut buf);
        y += rect.height;
        Some(rect)
    } else {
        None
    };

    // 6. Popup rows (command menu / @ fuzzy picker / reverse search)
    for row in frame.popup_rows.iter().take(popup_rows) {
        if y >= total_rows as u16 {
            break;
        }
        let clean_text = safe(&row.text);
        let anchor = row.anchor_hint.as_deref().map(safe).unwrap_or_default();
        let anchor_space = if anchor.is_empty() {
            0
        } else {
            anchor.width() + 2
        };
        let avail = box_w.saturating_sub(anchor_space);
        let clipped = clip_str(&clean_text, avail);
        let base_style = if row.selected {
            selected_style
        } else {
            muted_style
        };
        if row.selected {
            let padded = format!(
                "{clipped}{}",
                " ".repeat(box_w.saturating_sub(clipped.width()))
            );
            buf.set_string(box_x, y, &padded, selected_style);
        } else {
            buf.set_string(box_x, y, &clipped, base_style);
        }
        if !row.match_indices.is_empty() && !row.selected {
            // Highlight matched characters inside the path text with accent color.
            let mut char_x = box_x;
            for (ci, g) in clipped.graphemes(true).enumerate() {
                let gw = g.width() as u16;
                if row.match_indices.contains(&ci) {
                    buf.set_string(char_x, y, g, accent_style);
                }
                char_x = char_x.saturating_add(gw);
            }
        }
        if !anchor.is_empty() {
            let ax = box_x + box_w.saturating_sub(anchor.width()) as u16;
            buf.set_string(ax, y, &anchor, accent_style);
        }
        y += 1;
    }

    // 6. Collapsible tool / subagent panel rows
    // Where they do not all fit, the newest are shown.
    for (line, in_card) in fit_panel_lines(&frame.panel_lines, panel_rows) {
        if y >= total_rows as u16 {
            break;
        }
        if in_card {
            // A card says what each of its cells means, so its own colors are kept.
            fill_row_bg(&mut buf, y, box_x, box_w, card_bg);
            set_ansi_string(&mut buf, box_x, y, &line, on_bg(Style::default(), card_bg));
            y += 1;
            continue;
        }
        let clipped = clip_str(&safe(&console::strip_ansi_codes(&line)), usize::from(width));
        let style = if clipped.contains("◇") {
            warning_style
        } else if clipped.contains("✗") || clipped.contains("■") {
            danger_style
        } else if clipped.contains("◐") || clipped.contains("✓") {
            success_style
        } else {
            muted_style
        };
        buf.set_string(0, y, &clipped, style);
        y += 1;
    }

    // 7. Hint row
    if y < total_rows as u16 {
        let clipped = clip_str(&safe(&frame.hint), box_w);
        buf.set_string(box_x, y, &clipped, muted_style);
        y += 1;
    }

    // 8. Status footer (`● profile · approval · pct% ctx` + shortcut hints)
    let status_area = if y < total_rows as u16 {
        let dock_rect = Rect::new(box_x, y, box_w as u16, 1);
        let right_hints = "^T Agents · ^K Palette · Shift+⏎ Newline";
        let dock_left = build_status_dock_left(frame);
        let left_clean = safe(&dock_left);
        if box_w > left_clean.width() + right_hints.width() + 4 && !frame.status_label.is_empty() {
            let mut cx = box_x;
            cx = buf.set_string(cx, y, "● ", success_style);
            let rest = left_clean.strip_prefix("● ").unwrap_or(&left_clean);
            buf.set_string(cx, y, rest, muted_style);
            let rx = box_x + (box_w - right_hints.width()) as u16;
            buf.set_string(rx, y, right_hints, muted_style);
        } else {
            let clipped = clip_str(&safe(&frame.status), box_w);
            let status_style = if clipped.starts_with("Paused") {
                warning_style
            } else if clipped.starts_with("Saved") {
                success_style
            } else {
                muted_style
            };
            buf.set_string(box_x, y, &clipped, status_style);
        }
        Some(dock_rect)
    } else {
        None
    };

    let _ = styled;
    let cursor_row =
        (dock_rows + queued_rows + 1 + frame.cursor_line.saturating_sub(offset)) as u16;
    let cursor_col = ((frame.cursor_col + 6) as u16).min(width.saturating_sub(1));

    RenderedViewport {
        buffer: buf,
        cursor: (
            cursor_col,
            cursor_row.min(total_rows.saturating_sub(1) as u16),
        ),
        status_area,
        editor_area,
        image_area,
    }
}

fn render_compact_viewport(
    frame: &ViewportFrame,
    width: u16,
    max_height: u16,
    active_theme: Theme,
) -> RenderedViewport {
    let depth = active_theme.depth;
    let c = |color: Color| CellColor::from_theme_color(color, depth);
    let accent_style = Style::default().fg(c(active_theme.palette.accent)).bold();
    let muted_style = Style::default().fg(c(active_theme.palette.muted));

    let rows = usize::from(max_height.saturating_sub(1)).clamp(1, 3);
    let mut buf = Buffer::empty(Rect::new(0, 0, width, rows as u16));
    let content_w = usize::from(width).saturating_sub(3).max(1);

    let mut cx = buf.set_string(0, 0, "› ", accent_style);
    if frame.is_empty {
        buf.set_string(cx, 0, &clip_str("Ask Builder…", content_w), muted_style);
    } else if let Some(segments) = frame.editor_lines.get(frame.cursor_line) {
        for seg in segments {
            cx = buf.set_string(cx, 0, &safe(&seg.text), Style::default());
        }
    }
    if rows >= 2 {
        buf.set_string(
            0,
            1,
            &clip_str(&safe(&frame.hint), usize::from(width).saturating_sub(1)),
            muted_style,
        );
    }
    if rows >= 3 {
        buf.set_string(
            0,
            2,
            &clip_str(&safe(&frame.status), usize::from(width).saturating_sub(1)),
            muted_style,
        );
    }
    let cursor_col = ((frame.cursor_col + 2) as u16).min(width.saturating_sub(1));
    RenderedViewport {
        buffer: buf,
        cursor: (cursor_col, 0),
        status_area: (rows >= 3).then_some(Rect::new(0, 2, width, 1)),
        editor_area: Rect::new(0, 0, width, 1),
        image_area: None,
    }
}

/// The panel lines that fit in `rows`, each with whether it belongs to a card.
/// The newest stay, but a card always keeps its header: it holds the count, the
/// failure mark and the key that closes it. A single row shows it unframed.
fn fit_panel_lines(lines: &[String], rows: usize) -> Vec<(String, bool)> {
    let top = lines
        .iter()
        .position(|line| console::strip_ansi_codes(line).starts_with('╭'))
        .unwrap_or(lines.len());
    let (before, card) = lines.split_at(top);
    let mut shown: Vec<(String, bool)> = before
        .iter()
        .skip((before.len() + card.len()).saturating_sub(rows))
        .map(|line| (line.clone(), false))
        .collect();
    let room = rows.min(card.len());
    match room {
        0 => {}
        1 => shown.push((card[0].replace(['╭', '─', '╮'], " "), true)),
        _ => {
            shown.push((card[0].clone(), true));
            let rest = &card[card.len() - (room - 1)..];
            shown.extend(rest.iter().map(|line| (line.clone(), true)));
        }
    }
    shown
}

/// Write `text` with the colors its SGR codes give it, over `base`.
fn set_ansi_string(buf: &mut Buffer, x: u16, y: u16, text: &str, base: Style) {
    let mut style = base;
    let mut cx = x;
    for (part, is_code) in console::AnsiCodeIterator::new(text) {
        if is_code {
            style = apply_sgr(part, style, base);
        } else {
            cx = buf.set_string(cx, y, part, style);
        }
    }
}

/// `style` after an SGR sequence; a reset returns to `base`. Reads what
/// `fx::render_card` writes: attributes and 256-color or RGB colors.
fn apply_sgr(code: &str, mut style: Style, base: Style) -> Style {
    let Some(params) = code
        .strip_prefix("\x1b[")
        .and_then(|rest| rest.strip_suffix('m'))
    else {
        return style;
    };
    let mut params = params.split(';').map(|p| p.parse::<u8>().unwrap_or(0));
    while let Some(param) = params.next() {
        match param {
            0 => style = base,
            1 => style.bold = true,
            2 => style.dim = true,
            3 => style.italic = true,
            4 => style.underline = true,
            38 | 48 => {
                let mut next = || params.next().unwrap_or(0);
                let color = if next() == 2 {
                    CellColor::Rgb(next(), next(), next())
                } else {
                    CellColor::Indexed(next())
                };
                if param == 38 {
                    style.fg = Some(color);
                } else {
                    style.bg = Some(color);
                }
            }
            _ => {}
        }
    }
    style
}

fn build_status_dock_left(frame: &ViewportFrame) -> String {
    if frame.status_label.is_empty() {
        return frame.status.clone();
    }
    let mut out = format!("● {}", frame.status_label);
    if let Some(pct) = frame.context_percent {
        let _ = write!(out, " · {pct}% ctx");
    }
    out
}

fn clip_str(text: &str, max_cells: usize) -> String {
    if text.width() <= max_cells {
        return text.to_owned();
    }
    if max_cells == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let limit = max_cells.saturating_sub(1);
    for g in text.graphemes(true) {
        let w = g.width();
        if used + w > limit {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_framed_viewport_with_queue_picker_and_status_dock() {
        let frame = ViewportFrame {
            subagent_dock_lines: vec![
                "╭─ Subagents · 1/1 slots busy · 1 waiting · 12.4k tok ─ [^T toggle · ↓ inspect] ─╮".into(),
                "│ ⠋ Subagent  inspect-auth · working · sonnet-4 · 12.4k tok · reading src/auth.rs          2.4s │".into(),
                "╰───────────────────────────────────────────────────────────────────────────────────────────────╯".into(),
            ],
            queued_prompts: vec!["run cargo test".into()],
            editor_lines: vec![vec![EditorSegment {
                text: "check @auth.rs".into(),
                kind: SegmentKind::Text,
            }]],
            editor_line_widths: vec![14],
            is_empty: false,
            cursor_line: 0,
            cursor_col: 14,
            palette_open: false,
            detail_label: " 1 file ".into(),
            popup_rows: vec![PopupRow {
                text: "› @src/auth.rs".into(),
                selected: true,
                anchor_hint: Some("#42-55".into()),
                match_indices: vec![6, 7, 8, 9],
            }],
            panel_lines: vec!["✓ 3 tools completed (0.4s · parallel)".into()],
            panel_focused: false,
            image_previews: Vec::new(),
            hint: "enter send".into(),
            status: "Saved · local · approve changes · 34% context".into(),
            status_label: "local · approve changes".into(),
            context_percent: Some(34),
        };

        let rendered = render_inline_viewport(&frame, 100, 24, Theme::dark_truecolor(), true);
        let text = rendered.buffer.plain_text();
        let dock_pos = text.find("Subagents").expect("dock header rendered");
        let queued_pos = text
            .find("↳ Queued: run cargo test")
            .expect("queued prompt rendered");
        let composer_pos = text.find("╭─ Message").expect("composer rendered");
        let timeline_pos = text
            .find("✓ 3 tools completed")
            .expect("tool timeline rendered");
        assert!(dock_pos < queued_pos && queued_pos < composer_pos);
        assert!(composer_pos < timeline_pos);
        assert!(text.contains("1 file"), "{text}");
        assert!(text.contains("#42-55"), "{text}");
        assert!(
            text.contains("● local · approve changes · 34% ctx"),
            "{text}"
        );
        assert!(
            text.contains("^T Agents · ^K Palette · Shift+⏎ Newline"),
            "{text}"
        );
    }

    #[test]
    fn compact_viewport_handles_sub_24x7_terminals_without_overflow() {
        let frame = ViewportFrame {
            is_empty: true,
            hint: "hint".into(),
            status: "Saved".into(),
            ..Default::default()
        };
        let rendered = render_inline_viewport(&frame, 20, 5, Theme::dark_256(), true);
        assert!(rendered.buffer.area.width <= 20);
        assert!(rendered.buffer.area.height <= 4);
        let text = rendered.buffer.plain_text();
        assert!(text.contains("Ask Builder"), "{text}");
        for y in 0..rendered.buffer.area.height {
            assert!(rendered.buffer.row_text(y).width() <= 20);
        }
    }

    #[test]
    fn ansi_roundtrip_renders_cleanly() {
        let frame = ViewportFrame {
            editor_lines: vec![vec![EditorSegment {
                text: "!cargo test".into(),
                kind: SegmentKind::Text,
            }]],
            editor_line_widths: vec![11],
            ..Default::default()
        };
        let rendered = render_inline_viewport(&frame, 80, 16, Theme::dark_truecolor(), true);
        let ansi_lines = rendered.buffer.to_ansi_lines(true);
        assert!(ansi_lines.iter().any(|l| l.contains("\x1b[")));
        let stripped: Vec<String> = ansi_lines
            .iter()
            .map(|l| console::strip_ansi_codes(l).into_owned())
            .collect();
        assert!(stripped.join("\n").contains("!cargo test"));
    }

    #[test]
    fn a_card_keeps_its_header_and_its_own_colors() {
        let red = "\x1b[38;2;250;1;2;48;2;20;24;34m";
        let mut card = vec![format!("{red}╭ ! 12 tools ── [^O collapse] ╮\x1b[0m")];
        card.extend((0..12).map(|i| format!("│ ├─ Read file failed_{i}.rs │")));
        card.push("╰──────╯".into());
        let frame = ViewportFrame {
            is_empty: true,
            panel_lines: card,
            ..Default::default()
        };
        let draw = |height| {
            render_inline_viewport(&frame, 80, height, Theme::dark_truecolor(), true).buffer
        };

        let tall = draw(30);
        let text = tall.plain_text();
        assert!(text.contains("! 12 tools") && text.contains("[^O collapse]"));
        assert!(text.contains("failed_11.rs") && !text.contains("failed_0.rs"));
        let find = |needle: &str| {
            (0..tall.area.height)
                .find(|y| tall.row_text(*y).contains(needle))
                .unwrap()
        };
        let red = Some(CellColor::Rgb(250, 1, 2));
        assert_eq!(tall.cell(4, find("! 12 tools")).unwrap().style.fg, red);
        assert_eq!(tall.cell(4, find("failed_11.rs")).unwrap().style.fg, None);

        let short = draw(7).plain_text();
        assert!(short.contains("! 12 tools"), "{short}");
        assert!(!short.contains("╰──────╯"), "{short}");
    }

    #[test]
    fn an_open_menu_comes_first_and_the_newest_tools_stay() {
        let row = |i: usize| PopupRow {
            text: format!("  /command{i}"),
            selected: i == 7,
            anchor_hint: None,
            match_indices: Vec::new(),
        };
        let mut frame = ViewportFrame {
            is_empty: true,
            subagent_dock_lines: (0..8).map(|i| format!("agent {i}")).collect(),
            panel_lines: (0..30).map(|i| format!("tool {i}")).collect(),
            ..Default::default()
        };
        let draw = |frame: &ViewportFrame| {
            render_inline_viewport(frame, 80, 24, Theme::dark_truecolor(), true)
                .buffer
                .plain_text()
        };
        let idle = draw(&frame);
        assert!(
            idle.contains("tool 29") && !idle.contains("tool 0"),
            "{idle}"
        );
        frame.popup_rows = (0..8).map(row).collect();
        let open = draw(&frame);
        assert!(open.contains("/command7"), "{open}");
    }
}
