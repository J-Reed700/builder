//! Owns terminal modes (including Kitty keyboard enhancement) and repaints the
//! responsive framed composer region directly from `Buffer` atoms.
use super::{
    buffer::{self, AtomKind, Buffer},
    commands::MAX_VISIBLE_ROWS,
    layout::{Layout, StyledSpan, clip, wrap},
};
use crate::terminal::ui::{safe, theme};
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
use unicode_width::UnicodeWidthStr;

/// Minimum and maximum auto-growing visible body lines inside the framed box.
const MIN_MAX_BODY_LINES: usize = 6;
const MAX_BODY_LINES: usize = 10;

struct FrameInput<'a> {
    buffer: &'a Buffer,
    status: &'a str,
    hint: &'a str,
    menu: &'a [String],
    panel_lines: &'a [String],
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
        // Push Kitty keyboard disambiguation non-blockingly so Shift+Enter
        // reports Shift modifier reliably; terminals without support ignore it.
        screen.kitty_keyboard = execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok();
        let (width, height) = terminal::size()?;
        screen.width = width.max(1);
        screen.content_width = content_width(width, height);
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

    pub(super) fn draw(
        &mut self,
        buffer: &Buffer,
        status: &str,
        hint: &str,
        menu: &[String],
        panel_lines: &[String],
        panel_focused: bool,
    ) -> io::Result<()> {
        let (width, height) = terminal::size()?;
        self.width = width.max(1);
        self.content_width = content_width(width, height);
        let available_rows = (height as usize).saturating_sub(1).max(1);

        let (lines, target_row, target_column) = if width < 24 || height < 7 {
            self.rows = height.saturating_sub(1).clamp(1, 6);
            self.draw_compact(buffer, status, hint, height)
        } else {
            self.draw_framed(
                &FrameInput {
                    buffer,
                    status,
                    hint,
                    menu,
                    panel_lines,
                },
                available_rows,
                height,
            )
        };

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
        if !panel_focused {
            queue!(out, cursor::Show)?;
        }
        queue!(out, terminal::EndSynchronizedUpdate)?;
        out.flush()
    }

    fn draw_compact(
        &self,
        buffer: &Buffer,
        status: &str,
        hint: &str,
        height: u16,
    ) -> (Vec<String>, u16, u16) {
        let content_width = self.content_width;
        let layout = Layout::new(buffer, content_width);
        let body = if buffer.is_empty() {
            theme::muted(&clip("Ask Builder…", content_width))
        } else {
            paint_spans(&layout.styled_lines[layout.cursor.0])
        };
        let mut lines = vec![format!("{} {}", theme::accent("›"), body)];
        if height >= 3 {
            lines.push(theme::muted(&clip(
                &safe(hint),
                self.width.saturating_sub(1) as usize,
            )));
        }
        if height >= 4 {
            lines.push(theme::muted(&clip(
                &safe(status),
                self.width.saturating_sub(1) as usize,
            )));
        }
        (
            lines,
            0,
            (layout.cursor.1 as u16 + 2).min(self.width.saturating_sub(1)),
        )
    }

    fn draw_framed(
        &mut self,
        frame: &FrameInput<'_>,
        available_rows: usize,
        height: u16,
    ) -> (Vec<String>, u16, u16) {
        let FrameInput {
            buffer,
            status,
            hint,
            menu,
            panel_lines,
        } = *frame;
        let content_width = self.content_width;
        let layout = Layout::new(buffer, content_width);
        let panel_rows = panel_lines
            .len()
            .min(6)
            .min(available_rows.saturating_sub(5));
        let menu_budget = available_rows.saturating_sub(5 + panel_rows);
        let menu_rows = menu.len().min(MAX_VISIBLE_ROWS).min(menu_budget);
        let body_budget = available_rows
            .saturating_sub(4 + menu_rows + panel_rows)
            .max(1);
        let target_body_cap = if menu_rows > 0 {
            MIN_MAX_BODY_LINES
        } else {
            ((height as usize) / 3).clamp(MIN_MAX_BODY_LINES, MAX_BODY_LINES)
        };
        let visible = layout
            .lines
            .len()
            .min(body_budget)
            .min(target_body_cap)
            .max(1);
        let offset = layout.cursor.0.saturating_sub(visible - 1);
        self.rows = (4 + visible + menu_rows + panel_rows).min(available_rows) as u16;

        let box_width = (self.width as usize).saturating_sub(4);
        let mut lines = Vec::with_capacity(4 + visible + menu_rows + panel_rows);
        lines.push(top_frame_border("Message", box_width));

        for index in 0..visible {
            let line_idx = offset + index;
            let (body, body_cells) = if buffer.is_empty() && index == 0 {
                let placeholder = clip("Ask Builder…", content_width);
                let cells = placeholder.width();
                (theme::muted(&placeholder), cells)
            } else if let Some(spans) = layout.styled_lines.get(line_idx) {
                let painted = paint_spans(spans);
                let cells = layout.line_widths.get(line_idx).copied().unwrap_or(0);
                (painted, cells)
            } else {
                (String::new(), 0)
            };
            let prompt = if line_idx == layout.cursor.0 {
                theme::accent("› ")
            } else {
                "  ".into()
            };
            let pad = content_width.saturating_sub(body_cells);
            lines.push(format!(
                "  {} {prompt}{body}{} {}",
                theme::border("│"),
                " ".repeat(pad),
                theme::border("│")
            ));
        }

        let detail = frame_detail(buffer, &layout, offset, visible);
        lines.push(bottom_frame_border(&detail, box_width));

        let selected = menu
            .iter()
            .position(|item| item.starts_with('›'))
            .unwrap_or(0);
        let menu_start = selected.saturating_sub(menu_rows.saturating_sub(1));
        for item in menu.iter().skip(menu_start).take(menu_rows) {
            let item = clip(&safe(item), box_width);
            lines.push(format!(
                "  {}",
                if item.starts_with('›') {
                    theme::selected(&format!(
                        "{item}{}",
                        " ".repeat(box_width.saturating_sub(item.width()))
                    ))
                } else {
                    theme::muted(&item)
                }
            ));
        }

        for row in panel_lines.iter().take(panel_rows) {
            lines.push(row.clone());
        }

        lines.push(format!(
            "  {}",
            super::menu::paint_hint_with(&clip(&safe(hint), box_width), "  ·  ")
        ));
        lines.push(format!(
            "  {}",
            paint_status(&clip(&safe(status), box_width))
        ));

        (
            lines,
            (layout.cursor.0 - offset + 1) as u16,
            ((layout.cursor.1 + 6) as u16).min(self.width.saturating_sub(1)),
        )
    }
}

fn content_width(width: u16, height: u16) -> usize {
    let inset = if width < 24 || height < 7 { 3 } else { 10 };
    (width as usize).saturating_sub(inset).max(1)
}

fn top_frame_border(title: &str, box_width: usize) -> String {
    let inner = box_width.saturating_sub(2);
    let label = clip(title, inner.saturating_sub(3));
    let label_cells = label.width();
    if inner < label_cells + 3 {
        return format!("  {}", theme::border(&format!("╭{}╮", "─".repeat(inner))));
    }
    let fill = inner.saturating_sub(label_cells + 3);
    format!(
        "  {}{} {}{}",
        theme::border("╭─ "),
        theme::accent(&label),
        theme::border(&"─".repeat(fill)),
        theme::border("╮")
    )
}

fn bottom_frame_border(detail: &str, box_width: usize) -> String {
    let inner = box_width.saturating_sub(2);
    if detail.is_empty() {
        return format!("  {}", theme::border(&format!("╰{}╯", "─".repeat(inner))));
    }
    let label = clip(detail, inner.saturating_sub(2));
    let label_cells = label.width();
    let left_fill = inner.saturating_sub(label_cells + 1);
    format!(
        "  {}{}{}{}",
        theme::border("╰"),
        theme::border(&"─".repeat(left_fill)),
        theme::muted(&label),
        theme::border("─╯")
    )
}

fn frame_detail(buffer: &Buffer, layout: &Layout, offset: usize, visible: usize) -> String {
    let mut parts = Vec::new();
    if layout.lines.len() > visible {
        parts.push(format!(
            "lines {}–{} of {}",
            offset + 1,
            (offset + visible).min(layout.lines.len()),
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
    if buffer.pastes() > 0 || buffer.draft.bytes >= 1024 || layout.lines.len() > visible {
        parts.push(buffer::size(buffer.draft.bytes));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" {} ", parts.join(" · "))
    }
}

/// Paint visual spans directly from their [`AtomKind`], so literal user text
/// like `[paste 1 · fake]` is never mis-styled as a paste chip.
pub(super) fn paint_spans(spans: &[StyledSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        let clean = safe(&span.text);
        match span.kind {
            AtomKind::Text => out.push_str(&clean),
            AtomKind::Paste => out.push_str(&theme::paste(&clean)),
            AtomKind::File => out.push_str(&theme::accent(&clean)),
            AtomKind::Image => out.push_str(&theme::success(&clean)),
        }
    }
    out
}

fn paint_status(status: &str) -> String {
    let (state, details) = status.split_once(" · ").unwrap_or((status, ""));
    let state = if state.starts_with("Paused") {
        theme::warning(state)
    } else if state == "Saved" {
        theme::success(state)
    } else {
        theme::muted(state)
    };
    format!(
        "{state}{}",
        theme::muted(&if details.is_empty() {
            String::new()
        } else {
            format!(" · {details}")
        })
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_paste_looking_text_is_not_styled_as_a_paste_chip() {
        let mut buf = Buffer::default();
        buf.insert("echo [paste 1 · 3 lines · 10 B]", false)
            .unwrap();
        let layout = Layout::new(&buf, 80);
        let rendered = paint_spans(&layout.styled_lines[0]);
        assert_eq!(rendered, "echo [paste 1 · 3 lines · 10 B]");
    }

    #[test]
    fn responsive_content_width_scales_past_100_columns() {
        assert_eq!(content_width(100, 32), 90);
        assert_eq!(content_width(160, 40), 150);
        assert_eq!(content_width(20, 5), 17);
    }

    #[test]
    fn frame_borders_match_requested_box_width_exactly() {
        for box_width in [20, 40, 96, 156] {
            let top =
                console::strip_ansi_codes(&top_frame_border("Message", box_width)).into_owned();
            let bottom_empty =
                console::strip_ansi_codes(&bottom_frame_border("", box_width)).into_owned();
            let bottom_detail = console::strip_ansi_codes(&bottom_frame_border(
                " lines 1–6 of 12 · 2.4 KiB ",
                box_width,
            ))
            .into_owned();
            assert_eq!(top.width(), box_width + 2, "top width={box_width}");
            assert_eq!(
                bottom_empty.width(),
                box_width + 2,
                "bottom_empty width={box_width}"
            );
            assert_eq!(
                bottom_detail.width(),
                box_width + 2,
                "bottom_detail width={box_width}"
            );
        }
    }
}
