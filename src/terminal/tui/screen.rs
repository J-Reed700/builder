//! Full-screen alternate-screen terminal engine backed by `ratatui::buffer::Buffer`
//! with cell-level `prev_buf.diff(&buf)` flushing, minimal delta SGR, interned
//! `OSC 8` hyperlink side-table, and single-write synchronized updates (`DEC 2026`).
//!
//! Styled frames emit minimal delta SGR, cursor positioning (`CSI row;col H`),
//! and `OSC 8` spans into a single reusable `Vec<u8>` buffer (zero per-frame
//! `String` allocations). Plain (`NO_COLOR`) frames diff against `prev_buf`
//! row-by-row and write each dirty row contiguously so screen readers and raw
//! PTY tests observe complete, unfragmented lines.

use crate::terminal::input::menu;
use crate::terminal::ui::ansi::is_safe_osc8_url;
use crate::terminal::ui::fx::{is_plain_style, write_sgr_delta};
use crate::terminal::ui::theme;
use crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    style::Print,
    terminal::{self, Clear, ClearType, DisableLineWrap, EnableLineWrap},
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style as RStyle;
use std::collections::HashMap;
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;

/// Mouse reports for buttons, wheel, and active-button drag tracking (`?1002h`)
/// with SGR coordinates (`?1006h`). Deliberately avoids `?1003h` (any-event
/// hover motion) so idle pointer movement creates zero traffic.
const MOUSE_DRAG_AND_CLICKS: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const DISABLE_MOUSE_DRAG: &str = "\x1b[?1002l";
/// DEC private mode 2031: unsolicited OS dark/light theme change notifications.
const DEC_2031_ENABLE: &str = "\x1b[?2031h";
const DEC_2031_DISABLE: &str = "\x1b[?2031l";

/// Interned `OSC 8` hyperlink side-table paired 1:1 with a `ratatui::Buffer`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HyperlinkLayer {
    area: Rect,
    /// Per-cell URL pool index (`area.width * area.height`).
    pub hyperlinks: Vec<Option<u32>>,
    /// Deduplicated sanitized URL pool.
    urls: Vec<String>,
    intern: HashMap<String, u32>,
}

impl HyperlinkLayer {
    pub fn new(area: Rect) -> Self {
        let len = usize::from(area.width) * usize::from(area.height);
        Self {
            area,
            hyperlinks: vec![None; len],
            urls: Vec::new(),
            intern: HashMap::new(),
        }
    }

    pub fn area(&self) -> Rect {
        self.area
    }

    pub fn has_links(&self) -> bool {
        !self.urls.is_empty()
    }

    /// Reset for a new frame while reusing backing vector capacity.
    pub fn reset(&mut self, area: Rect) {
        let len = usize::from(area.width) * usize::from(area.height);
        self.area = area;
        self.hyperlinks.clear();
        self.hyperlinks.resize(len, None);
        self.urls.clear();
        self.intern.clear();
    }

    /// Intern `url` if it passes [`is_safe_osc8_url`], returning its pool ID.
    pub fn intern(&mut self, url: &str) -> Option<u32> {
        if !is_safe_osc8_url(url) {
            return None;
        }
        if let Some(&id) = self.intern.get(url) {
            return Some(id);
        }
        let id = u32::try_from(self.urls.len()).ok()?;
        let owned = url.to_owned();
        self.urls.push(owned.clone());
        self.intern.insert(owned, id);
        Some(id)
    }

    /// Assign an interned hyperlink URL across cells `[x .. x+width)` on row `y`.
    pub fn set_span(&mut self, x: u16, y: u16, width: u16, url: &str) {
        if width == 0 || y < self.area.top() || y >= self.area.bottom() {
            return;
        }
        let Some(id) = self.intern(url) else {
            return;
        };
        let row = usize::from(y - self.area.top());
        let stride = usize::from(self.area.width);
        let start_x = x.max(self.area.left());
        let end_x = x.saturating_add(width).min(self.area.right());
        for col in start_x..end_x {
            let idx = row * stride + usize::from(col - self.area.left());
            if let Some(slot) = self.hyperlinks.get_mut(idx) {
                *slot = Some(id);
            }
        }
    }

    /// Clear hyperlinks inside `rect` (e.g. when a floating modal covers the canvas).
    pub fn clear_rect(&mut self, rect: Rect) {
        let clipped = self.area.intersection(rect);
        if clipped.is_empty() || self.urls.is_empty() {
            return;
        }
        let stride = usize::from(self.area.width);
        for y in clipped.top()..clipped.bottom() {
            let row = usize::from(y - self.area.top()) * stride;
            let start = row + usize::from(clipped.left() - self.area.left());
            let end = row + usize::from(clipped.right() - self.area.left());
            if let Some(slice) = self.hyperlinks.get_mut(start..end) {
                slice.fill(None);
            }
        }
    }

    /// Look up the URL attached to cell `(x, y)`, if any.
    pub fn url_at(&self, x: u16, y: u16) -> Option<&str> {
        if x < self.area.left()
            || x >= self.area.right()
            || y < self.area.top()
            || y >= self.area.bottom()
        {
            return None;
        }
        let idx = usize::from(y - self.area.top()) * usize::from(self.area.width)
            + usize::from(x - self.area.left());
        let id = (*self.hyperlinks.get(idx)?)?;
        self.urls.get(id as usize).map(String::as_str)
    }

    /// Copy `other` reusing allocations where possible.
    fn copy_from(&mut self, other: &Self) {
        self.area = other.area;
        self.hyperlinks.clone_from(&other.hyperlinks);
        self.urls.clone_from(&other.urls);
        self.intern.clone_from(&other.intern);
    }
}

/// Active full-screen alternate-screen terminal guard and 120fps delta frame flusher.
pub struct TuiScreen {
    /// Holds the outermost [`menu::Screen`] ref-count so nested interactive
    /// menus (`/settings`, `/routing`, `/memory`, `/model`) reuse the alternate
    /// screen cleanly without flashing back to the shell buffer.
    outer: Option<menu::Screen>,
    kitty_keyboard: bool,
    mouse_enabled: bool,
    dec_2031_enabled: bool,
    hyperlinks_supported: bool,
    suspended: bool,
    prev_buf: Option<Buffer>,
    prev_links: Option<HyperlinkLayer>,
    prev_area: Rect,
    frame_bytes: Vec<u8>,
}

impl TuiScreen {
    pub fn enter() -> io::Result<Self> {
        let outer = menu::Screen::enter()?;
        // Bounded 50ms OSC 11 background luminance probe before entering alt-screen
        // rendering when no explicit theme override is set.
        theme::probe_osc_11_if_needed();
        let mut screen = Self {
            outer: Some(outer),
            kitty_keyboard: false,
            mouse_enabled: false,
            dec_2031_enabled: false,
            hyperlinks_supported: theme::supports_hyperlinks(),
            suspended: false,
            prev_buf: None,
            prev_links: None,
            prev_area: Rect::default(),
            frame_bytes: Vec::with_capacity(16 * 1024),
        };
        screen.enable_modes()?;
        Ok(screen)
    }

    fn enable_modes(&mut self) -> io::Result<()> {
        execute!(
            io::stdout(),
            EnableBracketedPaste,
            DisableLineWrap,
            Clear(ClearType::All),
            cursor::MoveTo(0, 0)
        )?;
        self.mouse_enabled = execute!(io::stdout(), Print(MOUSE_DRAG_AND_CLICKS)).is_ok();
        self.dec_2031_enabled = execute!(io::stdout(), Print(DEC_2031_ENABLE)).is_ok();
        self.kitty_keyboard = execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        )
        .is_ok();
        Ok(())
    }

    fn disable_modes(&mut self) {
        let mut out = io::stdout();
        if self.kitty_keyboard {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
            self.kitty_keyboard = false;
        }
        if self.mouse_enabled {
            let _ = execute!(out, Print(DISABLE_MOUSE_DRAG), DisableMouseCapture);
            self.mouse_enabled = false;
        }
        if self.dec_2031_enabled {
            let _ = execute!(out, Print(DEC_2031_DISABLE));
            self.dec_2031_enabled = false;
        }
        let _ = execute!(
            out,
            terminal::EndSynchronizedUpdate,
            DisableBracketedPaste,
            EnableLineWrap,
            cursor::Show
        );
    }

    /// Make the next [`Self::flush`] write every cell without erasing first
    /// (avoiding flashes in terminals without synchronized updates).
    pub fn invalidate(&mut self) {
        self.prev_buf = None;
        self.prev_links = None;
    }

    /// Make the next [`Self::flush`] erase the terminal (`CSI 2 J`) and write every cell.
    pub fn erase(&mut self) {
        self.prev_buf = None;
        self.prev_links = None;
        self.prev_area = Rect::default();
    }

    /// Mark only the bottom `rows` (the pinned composer and status dock) dirty
    /// so re-entering a fresh prompt always redraws the prompt without
    /// re-emitting unchanged transcript lines above it.
    pub fn invalidate_bottom(&mut self, rows: usize) {
        let Some(prev) = self.prev_buf.as_mut() else {
            return;
        };
        let area = *prev.area();
        let h = usize::from(area.height);
        let start = h.saturating_sub(rows);
        for y in start..h {
            for x in area.left()..area.right() {
                if let Some(cell) = prev.cell_mut((x, area.top() + y as u16)) {
                    // Private-Use-Area sentinel (width 1, non-control) that never
                    // occurs in rendered UI text, forcing both `prev.diff_iter`
                    // and plain dirty-row diffing to repaint the row.
                    cell.set_symbol("\u{E000}");
                    cell.set_diff_option(ratatui::buffer::CellDiffOption::None);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_suspended(&self) -> bool {
        self.suspended
    }

    #[cfg(test)]
    pub(crate) fn synthetic_for_test(outer: menu::Screen) -> Self {
        Self {
            outer: Some(outer),
            kitty_keyboard: false,
            mouse_enabled: false,
            dec_2031_enabled: false,
            hyperlinks_supported: true,
            suspended: false,
            prev_buf: None,
            prev_links: None,
            prev_area: Rect::default(),
            frame_bytes: Vec::with_capacity(4096),
        }
    }

    #[cfg(test)]
    pub(crate) fn headless_for_test(hyperlinks_supported: bool) -> Self {
        Self {
            outer: None,
            kitty_keyboard: false,
            mouse_enabled: false,
            dec_2031_enabled: false,
            hyperlinks_supported,
            suspended: false,
            prev_buf: None,
            prev_links: None,
            prev_area: Rect::default(),
            frame_bytes: Vec::with_capacity(4096),
        }
    }

    /// Fully leave the alternate screen and raw mode so an external process
    /// such as `$EDITOR` (`Ctrl+G`) can own the terminal cleanly.
    ///
    /// Returns the detached [`menu::Screen`] guard so callers holding
    /// `ACTIVE`'s lock can drop it *after* releasing the mutex (preventing a
    /// re-entrant deadlock with [`menu::Screen::drop`]).
    #[must_use]
    pub fn suspend_for_external(&mut self) -> Option<menu::Screen> {
        if self.suspended {
            return None;
        }
        self.disable_modes();
        // Taking `outer` lets the caller drop it outside `ACTIVE.lock()`.
        let detached = self.outer.take();
        self.suspended = true;
        self.invalidate();
        detached
    }

    /// Re-enter the alternate screen and raw mode after an external process finishes.
    pub fn resume_from_external(&mut self) -> io::Result<()> {
        if !self.suspended {
            return Ok(());
        }
        self.outer = Some(menu::Screen::enter()?);
        self.suspended = false;
        self.enable_modes()?;
        self.invalidate();
        Ok(())
    }

    /// Query current terminal dimensions, clamped to at least 1×1.
    pub fn size(&self) -> (u16, u16) {
        terminal::size()
            .map(|(w, h)| (w.max(1), h.max(1)))
            .unwrap_or((100, 32))
    }

    /// Flush `buf` to stdout using cell-level diffing inside synchronized update
    /// framing, placing the visible cursor at `cursor_pos` when `Some`.
    pub fn flush(
        &mut self,
        buf: &Buffer,
        cursor_pos: Option<(u16, u16)>,
        styled: bool,
    ) -> io::Result<()> {
        self.flush_with_links(buf, None, cursor_pos, styled)
    }

    /// Flush `buf` and optional interned `OSC 8` `links` to stdout in one write
    /// wrapped in `DEC 2026` (`?2026h` / `?2026l`).
    pub fn flush_with_links(
        &mut self,
        buf: &Buffer,
        links: Option<&HyperlinkLayer>,
        cursor_pos: Option<(u16, u16)>,
        styled: bool,
    ) -> io::Result<()> {
        if self.suspended {
            return Ok(());
        }
        self.encode_frame(buf, links, cursor_pos, styled);
        let mut out = io::stdout().lock();
        out.write_all(&self.frame_bytes)?;
        out.flush()?;
        Ok(())
    }

    /// Encode the delta frame into `self.frame_bytes` and update `prev_buf` / `prev_links`.
    pub(crate) fn encode_frame(
        &mut self,
        buf: &Buffer,
        links: Option<&HyperlinkLayer>,
        cursor_pos: Option<(u16, u16)>,
        styled: bool,
    ) -> &[u8] {
        let area = *buf.area();
        let resized = area != self.prev_area;
        let hyperlinks_enabled = styled && self.hyperlinks_supported;

        self.frame_bytes.clear();
        // Begin Synchronized Update (DEC 2026) + hide cursor.
        self.frame_bytes.extend_from_slice(b"\x1b[?2026h\x1b[?25l");
        if resized {
            self.frame_bytes.extend_from_slice(b"\x1b[2J");
        }

        if styled {
            self.encode_styled_diff(buf, links, area, resized, hyperlinks_enabled);
        } else {
            self.encode_plain_diff(buf, area, resized);
        }

        if let Some((cx, cy)) = cursor_pos {
            let clamped_x = cx.min(area.width.saturating_sub(1));
            let clamped_y = cy.min(area.height.saturating_sub(1));
            let _ = write!(
                self.frame_bytes,
                "\x1b[{};{}H\x1b[?25h",
                clamped_y + 1,
                clamped_x + 1
            );
        }
        // End Synchronized Update (DEC 2026).
        self.frame_bytes.extend_from_slice(b"\x1b[?2026l");

        // Update prev_buf reusing its allocation when dimensions match.
        match self.prev_buf.as_mut() {
            Some(prev) if *prev.area() == area => prev.clone_from(buf),
            _ => self.prev_buf = Some(buf.clone()),
        }
        if let Some(layer) = links {
            match self.prev_links.as_mut() {
                Some(prev) => prev.copy_from(layer),
                None => self.prev_links = Some(layer.clone()),
            }
        } else {
            self.prev_links = None;
        }
        self.prev_area = area;
        &self.frame_bytes
    }

    fn encode_styled_diff(
        &mut self,
        buf: &Buffer,
        links: Option<&HyperlinkLayer>,
        area: Rect,
        resized: bool,
        hyperlinks_enabled: bool,
    ) {
        let mut active_style = RStyle::default();
        let mut active_url: Option<&str> = None;
        let mut cur_pos: Option<(u16, u16)> = None;

        let full_repaint = resized || self.prev_buf.is_none();
        let prev_has_links = self
            .prev_links
            .as_ref()
            .is_some_and(HyperlinkLayer::has_links);
        let cur_has_links = links.is_some_and(HyperlinkLayer::has_links);

        if full_repaint {
            for y in area.top()..area.bottom() {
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
                    let cell_url = if hyperlinks_enabled && cur_has_links {
                        links.and_then(|l| l.url_at(x, y))
                    } else {
                        None
                    };
                    emit_styled_cell(
                        &mut self.frame_bytes,
                        x,
                        y,
                        cell,
                        cell_url,
                        &mut cur_pos,
                        &mut active_style,
                        &mut active_url,
                    );
                    skip_cols =
                        unicode_width::UnicodeWidthStr::width(cell.symbol()).saturating_sub(1);
                }
            }
        } else if let Some(prev) = &self.prev_buf {
            let link_diff_needed = hyperlinks_enabled && (prev_has_links || cur_has_links);
            if !link_diff_needed {
                for (x, y, cell) in prev.diff_iter(buf) {
                    if cell.diff_option == ratatui::buffer::CellDiffOption::Skip {
                        continue;
                    }
                    emit_styled_cell(
                        &mut self.frame_bytes,
                        x,
                        y,
                        cell,
                        None,
                        &mut cur_pos,
                        &mut active_style,
                        &mut active_url,
                    );
                }
            } else {
                // Combine `prev.diff_iter(buf)` with any hyperlink-only mutations in row-major order.
                let mut diff_iter = prev.diff_iter(buf).peekable();
                for y in area.top()..area.bottom() {
                    let mut skip_cols = 0usize;
                    for x in area.left()..area.right() {
                        let cell_changed = diff_iter
                            .peek()
                            .is_some_and(|&(dx, dy, _)| dx == x && dy == y);
                        if cell_changed {
                            diff_iter.next();
                        }
                        if skip_cols > 0 {
                            skip_cols -= 1;
                            continue;
                        }
                        let prev_url = self.prev_links.as_ref().and_then(|l| l.url_at(x, y));
                        let cur_url = links.and_then(|l| l.url_at(x, y));
                        if !cell_changed && prev_url == cur_url {
                            continue;
                        }
                        let Some(cell) = buf.cell((x, y)) else {
                            continue;
                        };
                        if cell.diff_option == ratatui::buffer::CellDiffOption::Skip {
                            continue;
                        }
                        emit_styled_cell(
                            &mut self.frame_bytes,
                            x,
                            y,
                            cell,
                            cur_url,
                            &mut cur_pos,
                            &mut active_style,
                            &mut active_url,
                        );
                        skip_cols =
                            unicode_width::UnicodeWidthStr::width(cell.symbol()).saturating_sub(1);
                    }
                }
            }
        }

        if active_url.is_some() {
            self.frame_bytes.extend_from_slice(b"\x1b]8;;\x1b\\");
        }
        if !is_plain_style(active_style) {
            self.frame_bytes.extend_from_slice(b"\x1b[0m");
        }
    }

    /// Plain (`NO_COLOR`) flushing: zero-allocation dirty-row diff against
    /// `prev_buf`, writing each modified row contiguously left-to-right so
    /// screen readers and raw PTY assertions always see complete lines.
    fn encode_plain_diff(&mut self, buf: &Buffer, area: Rect, resized: bool) {
        for y in area.top()..area.bottom() {
            let dirty = resized
                || match &self.prev_buf {
                    None => true,
                    Some(prev) => (area.left()..area.right()).any(|x| {
                        match (prev.cell((x, y)), buf.cell((x, y))) {
                            (Some(a), Some(b)) => {
                                a.symbol() != b.symbol() || a.diff_option != b.diff_option
                            }
                            _ => true,
                        }
                    }),
                };
            if !dirty {
                continue;
            }
            let _ = write!(self.frame_bytes, "\x1b[{};1H", y + 1);
            let mut last_non_space = None;
            for x in area.left()..area.right() {
                if let Some(cell) = buf.cell((x, y))
                    && cell.diff_option != ratatui::buffer::CellDiffOption::Skip
                    && cell.symbol() != " "
                {
                    last_non_space = Some(x);
                }
            }
            if let Some(end_x) = last_non_space {
                let mut skip_cols = 0usize;
                for x in area.left()..=end_x {
                    if skip_cols > 0 {
                        skip_cols -= 1;
                        continue;
                    }
                    if let Some(cell) = buf.cell((x, y))
                        && cell.diff_option != ratatui::buffer::CellDiffOption::Skip
                    {
                        let sym = cell.symbol();
                        self.frame_bytes.extend_from_slice(sym.as_bytes());
                        skip_cols = unicode_width::UnicodeWidthStr::width(sym).saturating_sub(1);
                    }
                }
            }
            self.frame_bytes.extend_from_slice(b"\x1b[0K");
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_styled_cell<'a>(
    out: &mut Vec<u8>,
    x: u16,
    y: u16,
    cell: &ratatui::buffer::Cell,
    cell_url: Option<&'a str>,
    cur_pos: &mut Option<(u16, u16)>,
    active_style: &mut RStyle,
    active_url: &mut Option<&'a str>,
) {
    if *cur_pos != Some((x, y)) {
        // Never leave an OSC 8 hyperlink open across a cursor jump.
        if active_url.is_some() {
            out.extend_from_slice(b"\x1b]8;;\x1b\\");
            *active_url = None;
        }
        let _ = write!(out, "\x1b[{};{}H", y + 1, x + 1);
    }
    if *active_url != cell_url {
        match cell_url {
            Some(url) => {
                out.extend_from_slice(b"\x1b]8;;");
                out.extend_from_slice(url.as_bytes());
                out.extend_from_slice(b"\x1b\\");
            }
            None => {
                out.extend_from_slice(b"\x1b]8;;\x1b\\");
            }
        }
        *active_url = cell_url;
    }
    let cell_style = cell.style();
    if cell_style != *active_style {
        write_sgr_delta(out, *active_style, cell_style);
        *active_style = cell_style;
    }
    let sym = cell.symbol();
    out.extend_from_slice(sym.as_bytes());
    let width = sym.width().max(1) as u16;
    *cur_pos = Some((x.saturating_add(width), y));
}

impl Drop for TuiScreen {
    fn drop(&mut self) {
        self.disable_modes();
        self.outer = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color as RColor, Modifier};

    #[test]
    fn cell_diff_emits_only_changed_cells_and_minimal_delta_sgr_wrapped_in_dec_2026() {
        let mut screen = TuiScreen::headless_for_test(true);
        let area = Rect::new(0, 0, 12, 2);
        let mut buf = Buffer::empty(area);
        let base = RStyle::default()
            .fg(RColor::Rgb(230, 230, 240))
            .bg(RColor::Rgb(10, 12, 18));
        buf.set_string(0, 0, "hello world", base);
        buf.set_string(0, 1, "second line", base);

        let frame1 =
            String::from_utf8(screen.encode_frame(&buf, None, None, true).to_vec()).unwrap();
        assert!(frame1.starts_with("\x1b[?2026h\x1b[?25l"));
        assert!(frame1.ends_with("\x1b[?2026l"));
        assert!(frame1.contains("hello world"));

        // Mutate just 1 cell on row 0; unchanged cells must NOT be re-emitted.
        buf.cell_mut((6, 0)).unwrap().set_symbol("W");
        let frame2 =
            String::from_utf8(screen.encode_frame(&buf, None, None, true).to_vec()).unwrap();
        assert!(frame2.contains("\x1b[1;7H"), "{frame2:?}");
        assert!(frame2.contains('W'));
        assert!(
            !frame2.contains("hello"),
            "unchanged text re-emitted: {frame2:?}"
        );
        assert!(
            !frame2.contains("second"),
            "unchanged row re-emitted: {frame2:?}"
        );

        // `invalidate_bottom` must never panic in `prev.diff_iter(buf)` and must
        // repaint only the invalidated bottom rows.
        screen.invalidate_bottom(1);
        let frame3 =
            String::from_utf8(screen.encode_frame(&buf, None, None, true).to_vec()).unwrap();
        assert!(
            frame3.contains("\x1b[2;"),
            "bottom row repainted: {frame3:?}"
        );
        assert!(
            !frame3.contains("\x1b[1;"),
            "top row stayed clean: {frame3:?}"
        );
    }

    #[test]
    fn osc8_hyperlink_side_table_emits_and_closes_cleanly_around_spans() {
        let mut screen = TuiScreen::headless_for_test(true);
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let style = RStyle::default()
            .fg(RColor::Rgb(108, 140, 255))
            .add_modifier(Modifier::UNDERLINED);
        buf.set_string(0, 0, "See src/main.rs now", style);

        let mut links = HyperlinkLayer::new(area);
        links.set_span(4, 0, 11, "file:///repo/src/main.rs#L10");
        // Unsafe scheme is rejected.
        links.set_span(0, 0, 3, "javascript:alert(1)");

        let frame = String::from_utf8(screen.encode_frame(&buf, Some(&links), None, true).to_vec())
            .unwrap();
        assert!(
            frame.contains("\x1b]8;;file:///repo/src/main.rs#L10\x1b\\src/main.rs\x1b]8;;\x1b\\"),
            "{frame:?}"
        );
        assert!(!frame.contains("javascript:"));
    }

    #[test]
    fn wide_char_skip_cells_and_crossed_out_and_underline_color_flush_cleanly() {
        let mut screen = TuiScreen::headless_for_test(true);
        let area = Rect::new(0, 0, 10, 1);
        let mut buf = Buffer::empty(area);
        let st = RStyle::default()
            .fg(RColor::Rgb(255, 100, 120))
            .underline_color(RColor::Rgb(255, 200, 0))
            .add_modifier(Modifier::CROSSED_OUT | Modifier::UNDERLINED);
        buf.set_string(0, 0, "日本ok", st);
        // Ratatui sets skip=true on continuation columns of wide CJK glyphs.
        let frame =
            String::from_utf8(screen.encode_frame(&buf, None, None, true).to_vec()).unwrap();
        assert!(frame.contains("4;9;38;2;255;100;120;"), "{frame:?}");
        assert!(frame.contains("58;2;255;200;0"), "{frame:?}");
        assert!(frame.contains("日本ok"), "{frame:?}");
    }
}
