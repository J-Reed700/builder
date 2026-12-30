//! Full-screen alternate-screen terminal engine backed by `ratatui::buffer::Buffer`
//! with row-level diff flushing inside synchronized updates (`CSI ?2026h/l`).
//!
//! Row-level diffing emits zero bytes for unchanged rows (keeping repaints fast
//! and flicker-free even during 60fps streaming or 1MB pastes) while writing
//! every modified row contiguously left-to-right so screen readers, multiplexers,
//! and PTY integration tests always observe complete, unfragmented lines.

use crate::terminal::input::menu;
use crate::terminal::ui::fx::buffer_to_ansi_lines;
use crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    style::Print,
    terminal::{self, Clear, ClearType, DisableLineWrap, EnableLineWrap},
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use std::io::{self, Write};

/// Mouse reports for the wheel and buttons only. crossterm's own command also
/// asks for every movement of the pointer, which nothing here uses.
const WHEEL_AND_CLICKS: &str = "\x1b[?1000h\x1b[?1006h";

/// Active full-screen alternate-screen terminal guard and frame flusher.
pub struct TuiScreen {
    /// Holds the outermost [`menu::Screen`] ref-count so nested interactive
    /// menus (`/settings`, `/routing`, `/memory`, `/model`) reuse the alternate
    /// screen cleanly without flashing back to the shell buffer.
    outer: Option<menu::Screen>,
    kitty_keyboard: bool,
    mouse_enabled: bool,
    suspended: bool,
    prev_rows: Vec<String>,
    prev_area: Rect,
}

impl TuiScreen {
    pub fn enter() -> io::Result<Self> {
        let outer = menu::Screen::enter()?;
        let mut screen = Self {
            outer: Some(outer),
            kitty_keyboard: false,
            mouse_enabled: false,
            suspended: false,
            prev_rows: Vec::new(),
            prev_area: Rect::default(),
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
        self.mouse_enabled = execute!(io::stdout(), Print(WHEEL_AND_CLICKS)).is_ok();
        self.kitty_keyboard = execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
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
            let _ = execute!(out, DisableMouseCapture);
            self.mouse_enabled = false;
        }
        let _ = execute!(
            out,
            terminal::EndSynchronizedUpdate,
            DisableBracketedPaste,
            EnableLineWrap,
            cursor::Show
        );
    }

    /// Force the next [`Self::flush`] to emit every row cleanly.
    pub fn invalidate(&mut self) {
        self.prev_rows.clear();
        self.prev_area = Rect::default();
    }

    /// Mark only the bottom `rows` (the pinned composer and status dock) dirty
    /// so re-entering a fresh prompt always redraws the prompt without
    /// re-emitting unchanged transcript lines above it.
    pub fn invalidate_bottom(&mut self, rows: usize) {
        let len = self.prev_rows.len();
        let start = len.saturating_sub(rows);
        for row in &mut self.prev_rows[start..] {
            row.clear();
        }
    }

    /// Temporarily yield control to an in-process alternate-screen menu
    /// (`/settings`, `/routing`, `/memory`, `/model`) while keeping the
    /// alternate screen open so the terminal does not flicker.
    pub fn suspend_for_subscreen(&mut self) {
        if self.suspended {
            return;
        }
        self.disable_modes();
        let _ = execute!(io::stdout(), Clear(ClearType::All), cursor::MoveTo(0, 0));
        self.suspended = true;
        self.invalidate();
    }

    /// Resume after an in-process alternate-screen menu finishes.
    pub fn resume_from_subscreen(&mut self) -> io::Result<()> {
        if !self.suspended {
            return Ok(());
        }
        // Sub-screens drop their inner `menu::Screen` without disabling raw mode,
        // so re-arming modes and clearing the buffer brings the workspace back cleanly.
        self.suspended = false;
        self.enable_modes()?;
        self.invalidate();
        Ok(())
    }

    /// Fully leave the alternate screen and raw mode so an external process
    /// such as `$EDITOR` (`Ctrl+G`) can own the terminal cleanly.
    pub fn suspend_for_external(&mut self) {
        if self.suspended {
            return;
        }
        self.disable_modes();
        // Dropping `outer` brings `menu::Screen` depth to 0 -> LeaveAlternateScreen + disable_raw_mode.
        self.outer = None;
        self.suspended = true;
        self.invalidate();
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

    /// Flush `buf` to stdout using row-level diffing inside synchronized update
    /// framing, placing the visible cursor at `cursor_pos` when `Some`.
    pub fn flush(
        &mut self,
        buf: &Buffer,
        cursor_pos: Option<(u16, u16)>,
        styled: bool,
    ) -> io::Result<()> {
        if self.suspended {
            return Ok(());
        }
        let area = *buf.area();
        let rows = buffer_to_ansi_lines(buf, styled);
        let resized = area != self.prev_area;

        let mut out = io::stdout().lock();
        queue!(out, terminal::BeginSynchronizedUpdate, cursor::Hide)?;
        if resized {
            queue!(out, Clear(ClearType::All))?;
        }
        for (y, line) in rows.iter().enumerate() {
            let changed = resized || self.prev_rows.get(y).is_none_or(|prev| prev != line);
            if !changed {
                continue;
            }
            queue!(out, cursor::MoveTo(0, y as u16))?;
            write!(out, "{line}")?;
            if !styled {
                queue!(out, Clear(ClearType::UntilNewLine))?;
            }
        }
        if let Some((cx, cy)) = cursor_pos {
            let clamped_x = cx.min(area.width.saturating_sub(1));
            let clamped_y = cy.min(area.height.saturating_sub(1));
            queue!(out, cursor::MoveTo(clamped_x, clamped_y), cursor::Show)?;
        }
        queue!(out, terminal::EndSynchronizedUpdate)?;
        out.flush()?;

        self.prev_rows = rows;
        self.prev_area = area;
        Ok(())
    }
}

impl Drop for TuiScreen {
    fn drop(&mut self) {
        self.disable_modes();
        self.outer = None;
    }
}
