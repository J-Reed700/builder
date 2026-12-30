//! Self-contained inline cell-grid viewport and `Buffer` delivering an inline composer frame without entering the alternate screen.

use super::image_render::ImagePreview;
use super::safe;
use super::theme::{Color, ColorDepth, Theme};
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PopupRow {
    pub label: String,
    /// What the label does, already padded to its column.
    pub detail: String,
    pub selected: bool,
    /// Optional line anchor hint (e.g. `#42-55`) rendered right-aligned.
    pub anchor_hint: Option<String>,
    /// Character indices inside `label` matched by fuzzy query.
    pub match_indices: Vec<usize>,
}

/// The line under the prompt: the session on the left, how full its context is
/// on the right.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// What is out of the ordinary: plan mode, a paused turn, a compaction.
    pub note: String,
    /// The model, its effort and the approval mode.
    pub session: String,
    pub context_percent: Option<usize>,
}

/// Complete view-model rendered by [`render_inline_viewport`].
#[derive(Clone, Debug, Default)]
pub struct ViewportFrame {
    /// Lines above the prompt, with their own margin and colours.
    pub subagent_dock_lines: Vec<String>,
    pub queued_prompts: Vec<String>,
    pub editor_lines: Vec<Vec<EditorSegment>>,
    pub is_empty: bool,
    pub cursor_line: usize,
    pub cursor_col: usize,
    pub detail_label: String,
    pub popup_rows: Vec<PopupRow>,
    /// Lines below the prompt, with their own margin and colours.
    pub panel_lines: Vec<String>,
    pub image_previews: Vec<ImagePreview>,
    /// What the keys do right now. It takes the place of the status.
    pub hint: String,
    pub status: Status,
}

/// Output of [`render_inline_viewport`].
#[derive(Debug)]
pub struct RenderedViewport {
    pub buffer: Buffer,
    pub cursor: (u16, u16),
}

/// The column marks stand in, and the one text starts in.
const GUTTER: u16 = 2;
const TEXT: u16 = 4;
const PLACEHOLDER: &str = "Ask Builder…";
const PLACEHOLDER_KEYS: &str = "   / commands   @ files";

/// A window too small for the rules around the prompt.
pub fn is_compact(width: u16, height: u16) -> bool {
    width < 24 || height < 7
}

/// The cells a line of the draft may take.
pub fn editor_width(width: u16, height: u16) -> usize {
    if is_compact(width, height) {
        usize::from(width).saturating_sub(3).max(1)
    } else {
        super::measure(usize::from(width)) - usize::from(TEXT)
    }
}

/// The styles of the prompt area. Text and background are the terminal's own.
struct Styles {
    accent: Style,
    mark: Style,
    muted: Style,
    rule: Style,
    warning: Style,
    danger: Style,
}

impl Styles {
    fn new(theme: Theme) -> Self {
        let fg = |color: Color| Style::default().fg(theme.to_cell_color(color));
        Self {
            accent: fg(theme.palette.accent),
            mark: fg(theme.palette.accent).bold(),
            muted: fg(theme.palette.muted),
            rule: fg(theme.palette.border),
            warning: fg(theme.palette.warning),
            danger: fg(theme.palette.danger),
        }
    }
}

/// Render [`ViewportFrame`] into an inline cell-grid [`Buffer`] sized to `width`
/// and capped at `max_height` rows.
pub fn render_inline_viewport(
    frame: &ViewportFrame,
    width: u16,
    max_height: u16,
    active_theme: Theme,
) -> RenderedViewport {
    let width = width.max(1);
    let max_height = max_height.max(1);
    let styles = Styles::new(active_theme);
    if is_compact(width, max_height) {
        return render_compact_viewport(frame, width, max_height, &styles);
    }

    // An empty row above, two rules, one line of draft and the status always
    // show.
    const FIXED: usize = 5;
    let available = usize::from(max_height - 1);
    let mut room = available - FIXED;
    let mut take = |wanted: usize, most: usize| {
        let rows = wanted.min(most).min(room);
        room -= rows;
        rows
    };
    let queued_rows = take(frame.queued_prompts.len(), 3);
    // A menu the person opened comes before what is only for looking at.
    let popup_rows = take(frame.popup_rows.len(), 9);
    let body_cap = if popup_rows > 0 {
        6
    } else {
        (usize::from(max_height) / 3).clamp(6, 10)
    };
    let visible = 1 + take(frame.editor_lines.len().saturating_sub(1), body_cap - 1);
    // The dock is set off from the prompt by an empty row.
    let dock_rows = match frame.subagent_dock_lines.len() {
        0 => 0,
        lines => take(lines + 1, 11).saturating_sub(1),
    };
    let image_rows = if frame.image_previews.is_empty() || available < 10 {
        0
    } else {
        take(3, 3)
    };
    let panel_rows = take(frame.panel_lines.len(), 10);
    let offset = frame.cursor_line.saturating_sub(visible - 1);
    let dock_gap = usize::from(dock_rows > 0);
    let total = dock_rows + dock_gap + queued_rows + FIXED - 1
        + visible
        + image_rows
        + popup_rows
        + panel_rows;

    let mut buf = Buffer::empty(Rect::new(0, 0, width, total as u16));
    let right = super::measure(usize::from(width));
    let across = right - usize::from(GUTTER);
    let text_width = right - usize::from(TEXT);
    let mut y: u16 = 1;

    for line in frame.subagent_dock_lines.iter().take(dock_rows) {
        set_ansi_string(&mut buf, 0, y, line, Style::default());
        y += 1;
    }
    y += dock_gap as u16;

    for queued in frame.queued_prompts.iter().take(queued_rows) {
        const NEXT: &str = "Next  ";
        let x = buf.set_string(GUTTER, y, "↳ ", styles.accent);
        let x = buf.set_string(x, y, NEXT, styles.muted);
        let preview = clip_str(&safe(queued), text_width.saturating_sub(NEXT.len()));
        buf.set_string(x, y, &preview, Style::default());
        y += 1;
    }

    let rule = "─".repeat(across);
    buf.set_string(GUTTER, y, &rule, styles.rule);
    y += 1;
    let editor_top = y;
    for row in 0..visible {
        if row == 0 {
            buf.set_string(GUTTER, y, "›", styles.mark);
        }
        if frame.is_empty {
            // Clear of the cursor, which would hide its first letter.
            let x = TEXT + 1;
            let room = text_width - 1;
            let mut text = PLACEHOLDER.to_owned();
            if PLACEHOLDER.width() + PLACEHOLDER_KEYS.width() <= room {
                text.push_str(PLACEHOLDER_KEYS);
            }
            buf.set_string(x, y, &clip_str(&text, room), styles.muted);
        } else if let Some(segments) = frame.editor_lines.get(offset + row) {
            let mut x = TEXT;
            for segment in segments {
                let style = match segment.kind {
                    SegmentKind::Text => Style::default(),
                    SegmentKind::Paste | SegmentKind::File | SegmentKind::Image => styles.accent,
                };
                x = buf.set_string(x, y, &safe(&segment.text), style);
            }
        }
        y += 1;
    }
    buf.set_string(GUTTER, y, &rule, styles.rule);
    if !frame.detail_label.is_empty() {
        let detail = clip_str(&safe(&frame.detail_label), across.saturating_sub(4));
        let x = right.saturating_sub(detail.width() + 2) as u16;
        buf.set_string(x, y, &detail, styles.muted);
    }
    y += 1;

    if image_rows > 0
        && let Some(preview) = frame.image_previews.last()
    {
        let area = Rect::new(TEXT, y, (text_width as u16).min(36), image_rows as u16);
        preview.render_to_buffer(area, &mut buf);
        y += area.height;
    }

    for row in frame.popup_rows.iter().take(popup_rows) {
        draw_popup_row(&mut buf, y, row, right, &styles);
        y += 1;
    }

    for line in fit_panel_lines(&frame.panel_lines, panel_rows) {
        set_ansi_string(&mut buf, 0, y, line, Style::default());
        y += 1;
    }

    draw_status(&mut buf, GUTTER, y, right, frame, &styles);

    let cursor_row = editor_top + frame.cursor_line.saturating_sub(offset) as u16;
    RenderedViewport {
        buffer: buf,
        cursor: ((TEXT + frame.cursor_col as u16).min(width - 1), cursor_row),
    }
}

fn draw_popup_row(buf: &mut Buffer, y: u16, row: &PopupRow, right: usize, styles: &Styles) {
    let anchor = row.anchor_hint.as_deref().map(safe).unwrap_or_default();
    let taken = if anchor.is_empty() {
        0
    } else {
        anchor.width() + 2
    };
    let room = right.saturating_sub(usize::from(TEXT) + taken);
    let label = clip_str(&safe(&row.label), room);
    let label_style = if row.selected {
        buf.set_string(GUTTER, y, "›", styles.mark);
        styles.mark
    } else {
        Style::default()
    };
    let mut x = TEXT;
    for (at, grapheme) in label.graphemes(true).enumerate() {
        let style = if row.match_indices.contains(&at) {
            styles.mark
        } else {
            label_style
        };
        x = buf.set_string(x, y, grapheme, style);
    }
    let detail = clip_str(&safe(&row.detail), room.saturating_sub(label.width()));
    buf.set_string(x, y, &detail, styles.muted);
    if !anchor.is_empty() {
        let x = right.saturating_sub(anchor.width()) as u16;
        buf.set_string(x, y, &anchor, styles.accent);
    }
}

/// One row: what the keys do when that matters, the session otherwise, and how
/// full the context is at the right edge.
fn draw_status(
    buf: &mut Buffer,
    left: u16,
    y: u16,
    right: usize,
    frame: &ViewportFrame,
    styles: &Styles,
) {
    let status = &frame.status;
    let (context, context_style) = match status.context_percent {
        None => (String::new(), styles.muted),
        Some(percent @ 0..80) => (format!("{percent}% context"), styles.muted),
        Some(percent @ 80..100) => (format!("{percent}% context"), styles.warning),
        Some(_) => ("context full".into(), styles.danger),
    };
    let room = right.saturating_sub(usize::from(left));
    let context_fits = !context.is_empty() && room >= context.width() + 12;
    let room = if context_fits {
        buf.set_string((right - context.width()) as u16, y, &context, context_style);
        room - context.width() - 2
    } else {
        room
    };
    if !frame.hint.is_empty() {
        buf.set_string(left, y, &clip_str(&safe(&frame.hint), room), styles.muted);
        return;
    }
    let note = clip_str(&safe(&status.note), room);
    let mut x = buf.set_string(left, y, &note, styles.warning);
    let mut room = room.saturating_sub(note.width());
    if !note.is_empty() && !status.session.is_empty() {
        x = buf.set_string(x, y, &clip_str(" · ", room), styles.muted);
        room = room.saturating_sub(3);
    }
    buf.set_string(x, y, &clip_str(&safe(&status.session), room), styles.muted);
}

/// The prompt without its rules, for a window with no room for them.
fn render_compact_viewport(
    frame: &ViewportFrame,
    width: u16,
    max_height: u16,
    styles: &Styles,
) -> RenderedViewport {
    let rows = (max_height - 1).clamp(1, 2);
    let mut buf = Buffer::empty(Rect::new(0, 0, width, rows));
    let mut x = buf.set_string(0, 0, "› ", styles.mark);
    if frame.is_empty {
        let room = usize::from(width).saturating_sub(4);
        buf.set_string(x + 1, 0, &clip_str(PLACEHOLDER, room), styles.muted);
    } else if let Some(segments) = frame.editor_lines.get(frame.cursor_line) {
        for segment in segments {
            x = buf.set_string(x, 0, &safe(&segment.text), Style::default());
        }
    }
    if rows > 1 {
        draw_status(&mut buf, 0, 1, usize::from(width) - 1, frame, styles);
    }
    RenderedViewport {
        buffer: buf,
        cursor: ((frame.cursor_col as u16 + 2).min(width - 1), 0),
    }
}

/// The panel lines that fit in `rows`: the first, which says what the panel is,
/// and the newest of the others.
fn fit_panel_lines(lines: &[String], rows: usize) -> impl Iterator<Item = &String> {
    let (head, rest) = lines.split_at(lines.len().min(1).min(rows));
    let skip = rest.len() - rest.len().min(rows - head.len());
    head.iter().chain(rest.iter().skip(skip))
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

    fn draw(frame: &ViewportFrame, width: u16, height: u16) -> Buffer {
        render_inline_viewport(frame, width, height, Theme::dark_truecolor()).buffer
    }

    fn typed(text: &str) -> Vec<Vec<EditorSegment>> {
        vec![vec![EditorSegment {
            text: text.into(),
            kind: SegmentKind::Text,
        }]]
    }

    #[test]
    fn everything_around_the_prompt_shares_its_margins() {
        let frame = ViewportFrame {
            subagent_dock_lines: vec!["  Subagents  1 working".into()],
            queued_prompts: vec!["run cargo test".into()],
            editor_lines: typed("check @auth.rs"),
            cursor_col: 14,
            detail_label: " 1 file ".into(),
            popup_rows: vec![PopupRow {
                label: "@src/auth.rs".into(),
                selected: true,
                anchor_hint: Some("#42-55".into()),
                match_indices: vec![5, 6, 7, 8],
                ..PopupRow::default()
            }],
            panel_lines: vec!["  3 tools".into()],
            status: Status {
                note: "plan".into(),
                session: "qwen3 · asks first".into(),
                context_percent: Some(34),
            },
            ..ViewportFrame::default()
        };
        let rendered = render_inline_viewport(&frame, 62, 24, Theme::dark_truecolor());
        assert_eq!(
            rendered
                .buffer
                .plain_text()
                .lines()
                .map(str::trim_end)
                .collect::<Vec<_>>(),
            [
                "",
                "  Subagents  1 working",
                "",
                "  ↳ Next  run cargo test",
                "  ──────────────────────────────────────────────────────────",
                "  › check @auth.rs",
                "  ──────────────────────────────────────────────── 1 file ──",
                "  › @src/auth.rs                                      #42-55",
                "  3 tools",
                "  plan · qwen3 · asks first                      34% context",
            ]
        );
        assert_eq!(rendered.cursor, (18, 5));
    }

    #[test]
    fn an_empty_prompt_says_what_can_be_typed_without_hiding_under_the_cursor() {
        let frame = ViewportFrame {
            is_empty: true,
            ..ViewportFrame::default()
        };
        let rendered = render_inline_viewport(&frame, 80, 24, Theme::dark_truecolor());
        assert_eq!(rendered.cursor, (4, 2));
        let row = rendered.buffer.row_text(2);
        assert_eq!(row.trim_end(), "  ›  Ask Builder…   / commands   @ files");
    }

    #[test]
    fn a_hint_takes_the_place_of_the_session_and_a_full_context_says_so() {
        let mut frame = ViewportFrame {
            hint: "esc cancel".into(),
            status: Status {
                session: "qwen3".into(),
                context_percent: Some(260),
                ..Status::default()
            },
            ..ViewportFrame::default()
        };
        let text = draw(&frame, 80, 24).plain_text();
        assert!(
            text.contains("esc cancel") && !text.contains("qwen3"),
            "{text}"
        );
        assert!(text.contains("context full"), "{text}");
        frame.hint.clear();
        assert!(draw(&frame, 80, 24).plain_text().contains("qwen3"));
    }

    #[test]
    fn no_window_is_too_small_and_no_row_too_long() {
        let row = |i: usize| PopupRow {
            label: format!("/command{i}"),
            detail: "  what it does, at length".into(),
            ..PopupRow::default()
        };
        let frame = ViewportFrame {
            subagent_dock_lines: (0..8).map(|i| format!("  agent {i}")).collect(),
            queued_prompts: vec!["next".into(); 5],
            editor_lines: vec![typed("words").remove(0); 20],
            cursor_line: 19,
            popup_rows: (0..12).map(row).collect(),
            panel_lines: (0..30).map(|i| format!("  tool {i}")).collect(),
            status: Status {
                note: "paused".into(),
                session: "a-long-model-name · high · asks first".into(),
                context_percent: Some(85),
            },
            ..ViewportFrame::default()
        };
        for width in 1..60 {
            for height in 1..40 {
                let out = render_inline_viewport(&frame, width, height, Theme::dark_256());
                assert!(out.buffer.area.height < height.max(2), "{width}x{height}");
                assert!(out.cursor.1 < out.buffer.area.height);
                for y in 0..out.buffer.area.height {
                    assert!(out.buffer.row_text(y).width() <= usize::from(width));
                }
            }
        }
    }

    #[test]
    fn an_open_menu_comes_first_and_a_panel_keeps_its_title_and_newest_rows() {
        let mut frame = ViewportFrame {
            is_empty: true,
            panel_lines: (0..30).map(|i| format!("  tool {i}")).collect(),
            ..ViewportFrame::default()
        };
        let idle = draw(&frame, 80, 24).plain_text();
        assert!(
            idle.contains("tool 0") && idle.contains("tool 29"),
            "{idle}"
        );
        assert!(!idle.contains("tool 20"), "{idle}");
        frame.popup_rows = (0..9)
            .map(|i| PopupRow {
                label: format!("/command{i}"),
                ..PopupRow::default()
            })
            .collect();
        let open = draw(&frame, 80, 16).plain_text();
        assert!(open.contains("/command8"), "{open}");
    }

    #[test]
    fn a_line_with_its_own_colours_keeps_them() {
        let frame = ViewportFrame {
            panel_lines: vec!["  \x1b[38;2;250;1;2m!\x1b[0m 12 tools".into()],
            ..ViewportFrame::default()
        };
        let buffer = draw(&frame, 80, 24);
        let y = (0..buffer.area.height)
            .find(|y| buffer.row_text(*y).contains("12 tools"))
            .unwrap();
        let red = Some(CellColor::Rgb(250, 1, 2));
        assert_eq!(buffer.cell(2, y).unwrap().style.fg, red);
        assert_eq!(buffer.cell(4, y).unwrap().style.fg, None);
        assert!(buffer.to_ansi_lines(true).join("").contains("\x1b["));
        assert!(!buffer.to_ansi_lines(false).join("").contains('\x1b'));
    }
}
