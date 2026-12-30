//! Owns terminal modes (including Kitty keyboard enhancement) and repaints the
//! responsive inline viewport region directly from `Buffer` atoms and
//! [`crate::terminal::ui::viewport`].
use super::{
    buffer::{self, AtomKind, Buffer},
    layout::{Layout, wrap},
};
use crate::terminal::ui::{
    image_render::ImagePreview,
    safe, theme,
    viewport::{
        EditorSegment, PopupRow, SegmentKind, Status, ViewportFrame, editor_width,
        render_inline_viewport,
    },
};
use crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    terminal::{self, Clear, ClearType, DisableLineWrap, EnableLineWrap},
};
use std::io::{self, Write};

pub(super) struct FrameInput<'a> {
    pub(super) buffer: &'a Buffer,
    pub(super) status: &'a Status,
    pub(super) hint: &'a str,
    pub(super) popup_rows: &'a [PopupRow],
    pub(super) subagent_dock_lines: &'a [String],
    pub(super) panel_lines: &'a [String],
    pub(super) panel_focused: bool,
    pub(super) queued_prompts: &'a [String],
    pub(super) image_previews: &'a [ImagePreview],
}

pub(super) struct Screen {
    row: u16,
    rows: u16,
    kitty_keyboard: bool,
    pub(super) width: u16,
    pub(super) content_width: usize,
}

impl Screen {
    pub(super) fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        // Construct the guard before fallible setup, so errors restore raw mode.
        let mut screen = Self {
            row: 0,
            rows: 0,
            kitty_keyboard: false,
            width: 80,
            content_width: 70,
        };
        execute!(io::stdout(), EnableBracketedPaste, DisableLineWrap)?;
        // Push Kitty keyboard disambiguation and alternate-key reporting so
        // Shift+Enter and modified keys report reliably; terminals without support ignore it.
        screen.kitty_keyboard = execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
            )
        )
        .is_ok();
        let (width, height) = terminal::size()?;
        screen.width = width.max(1);
        screen.content_width = editor_width(width, height);
        screen.rows = height.saturating_sub(1).clamp(1, 8);
        for _ in 0..screen.rows {
            write!(io::stdout(), "\r\n")?;
        }
        execute!(
            io::stdout(),
            cursor::MoveUp(screen.rows),
            cursor::MoveToColumn(0)
        )?;
        Ok(screen)
    }

    pub(super) fn clear(&mut self) -> io::Result<()> {
        let mut out = io::stdout().lock();
        queue!(out, cursor::MoveToColumn(0))?;
        if self.row > 0 {
            queue!(out, cursor::MoveUp(self.row))?;
        }
        queue!(out, Clear(ClearType::FromCursorDown))?;
        self.row = 0;
        out.flush()
    }

    /// Leave `lines` in the scrollback where the composer was; the next
    /// [`Self::draw`] puts it below them.
    pub(super) fn print_above(&mut self, lines: &[String]) -> io::Result<()> {
        self.clear()?;
        let mut out = io::stdout().lock();
        for line in lines {
            write!(out, "\r\n")?;
            // The terminal does not wrap while the composer is up.
            for row in wrap(&safe(line), self.width.saturating_sub(4).max(1) as usize) {
                write!(out, "  {}\r\n", theme::muted(&row))?;
            }
        }
        write!(out, "\r\n")?;
        out.flush()
    }

    pub(super) fn draw(&mut self, frame: &FrameInput<'_>) -> io::Result<()> {
        let (width, height) = terminal::size()?;
        self.width = width.max(1);
        self.content_width = editor_width(width, height);

        let content_width = self.content_width;
        let layout = Layout::new(frame.buffer, content_width);
        let editor_lines: Vec<Vec<EditorSegment>> = layout
            .styled_lines
            .iter()
            .map(|spans| {
                spans
                    .iter()
                    .map(|span| EditorSegment {
                        text: span.text.clone(),
                        kind: match span.kind {
                            AtomKind::Text => SegmentKind::Text,
                            AtomKind::Paste => SegmentKind::Paste,
                            AtomKind::File => SegmentKind::File,
                            AtomKind::Image => SegmentKind::Image,
                        },
                    })
                    .collect()
            })
            .collect();

        let viewport_frame = ViewportFrame {
            subagent_dock_lines: frame.subagent_dock_lines.to_vec(),
            queued_prompts: frame.queued_prompts.to_vec(),
            editor_lines,
            is_empty: frame.buffer.is_empty(),
            cursor_line: layout.cursor.0,
            cursor_col: layout.cursor.1,
            detail_label: frame_detail(frame.buffer, &layout),
            popup_rows: frame.popup_rows.to_vec(),
            panel_lines: frame.panel_lines.to_vec(),
            image_previews: frame.image_previews.to_vec(),
            hint: frame.hint.to_owned(),
            status: frame.status.clone(),
        };

        let styled = console::colors_enabled();
        let rendered =
            render_inline_viewport(&viewport_frame, self.width, height, theme::current());

        let lines = rendered.buffer.to_ansi_lines(styled);
        self.rows = lines.len().max(1) as u16;
        let target_row = rendered.cursor.1;
        let target_column = rendered.cursor.0;

        let mut out = io::stdout().lock();
        // One synchronized write per input burst; terminals without support
        // safely ignore synchronized-update mode.
        queue!(
            out,
            terminal::BeginSynchronizedUpdate,
            cursor::Hide,
            cursor::MoveToColumn(0)
        )?;
        if self.row > 0 {
            queue!(out, cursor::MoveUp(self.row))?;
        }
        queue!(out, Clear(ClearType::FromCursorDown))?;
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                write!(out, "\r\n")?;
            }
            write!(out, "{line}")?;
        }
        self.row = target_row;
        let up = (lines.len() as u16)
            .saturating_sub(1)
            .saturating_sub(self.row);
        if up > 0 {
            queue!(out, cursor::MoveUp(up))?;
        }
        queue!(out, cursor::MoveToColumn(target_column))?;
        if !frame.panel_focused {
            queue!(out, cursor::Show)?;
        }
        queue!(out, terminal::EndSynchronizedUpdate)?;
        out.flush()
    }
}

/// The most draft lines that go without a line count.
const SHORT_DRAFT: usize = 6;

/// What the rule under the draft says about it.
fn frame_detail(buffer: &Buffer, layout: &Layout) -> String {
    let mut parts = Vec::new();
    let long = layout.lines.len() > SHORT_DRAFT;
    if long {
        parts.push(format!(
            "line {} of {}",
            layout.cursor.0 + 1,
            layout.lines.len()
        ));
    }
    let files = buffer.files();
    if files > 0 {
        parts.push(format!(
            "{files} {}",
            if files == 1 { "file" } else { "files" }
        ));
    }
    let images = buffer.images();
    if images > 0 {
        parts.push(format!(
            "{images} {}",
            if images == 1 { "image" } else { "images" }
        ));
    }
    if buffer.pastes() > 0 || buffer.draft.bytes >= 1024 || long {
        parts.push(buffer::size(buffer.draft.bytes));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" {} ", parts.join(" · "))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.kitty_keyboard {
            let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            io::stdout(),
            terminal::EndSynchronizedUpdate,
            cursor::Show,
            EnableLineWrap,
            DisableBracketedPaste
        );
        let _ = terminal::disable_raw_mode();
    }
}
