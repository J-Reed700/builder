//! Owns terminal modes (including Kitty keyboard enhancement) and repaints the
//! responsive inline viewport region directly from `Buffer` atoms and
//! [`crate::terminal::ui::viewport`].
#[cfg(test)]
use super::layout::StyledSpan;
use super::{
    buffer::{self, AtomKind, Buffer},
    commands::MAX_VISIBLE_ROWS,
    layout::{Layout, wrap},
};
use crate::terminal::ui::{
    effects::EffectManager,
    image_render::{ImagePreview, ImageProtocol},
    safe, theme,
    viewport::{EditorSegment, PopupRow, SegmentKind, ViewportFrame, render_inline_viewport},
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
use std::time::Instant;
#[cfg(test)]
use unicode_width::UnicodeWidthStr;

pub(super) struct FrameInput<'a> {
    pub(super) buffer: &'a Buffer,
    pub(super) status: &'a str,
    pub(super) hint: &'a str,
    pub(super) popup_rows: &'a [PopupRow],
    pub(super) subagent_dock_lines: &'a [String],
    pub(super) panel_lines: &'a [String],
    pub(super) panel_focused: bool,
    pub(super) queued_prompts: &'a [String],
    pub(super) image_previews: &'a [ImagePreview],
    pub(super) trigger_diff_sweep: bool,
    pub(super) palette_open: bool,
    pub(super) model_label: &'a str,
    pub(super) context_percent: Option<u8>,
    pub(super) cost_label: Option<&'a str>,
}

pub(super) struct Screen {
    row: u16,
    rows: u16,
    kitty_keyboard: bool,
    pub(super) width: u16,
    pub(super) content_width: usize,
    effects: EffectManager,
    last_frame_at: Instant,
}

impl Screen {
    pub(super) fn enter() -> io::Result<Self> {
        Self::enter_with_plain(super::is_plain_terminal(false))
    }

    pub(super) fn enter_with_plain(plain: bool) -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        // Construct the guard before fallible setup, so errors restore raw mode.
        let mut screen = Self {
            row: 0,
            rows: 0,
            kitty_keyboard: false,
            width: 80,
            content_width: 70,
            effects: EffectManager::detect(true, plain),
            last_frame_at: Instant::now(),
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

    pub(super) fn draw(&mut self, frame: &FrameInput<'_>) -> io::Result<()> {
        let (width, height) = terminal::size()?;
        self.width = width.max(1);
        self.content_width = content_width(width, height);

        let content_width = self.content_width;
        let layout = Layout::new(frame.buffer, content_width);
        let available_rows = (height as usize).saturating_sub(1).max(1);
        let reserved_dock = frame.subagent_dock_lines.len().min(8);
        let menu_budget =
            available_rows.saturating_sub(5 + reserved_dock + frame.panel_lines.len().min(6));
        let visible_cap = if !frame.popup_rows.is_empty() {
            6
        } else {
            ((height as usize) / 3).clamp(6, 10)
        };
        let visible = layout
            .lines
            .len()
            .min(
                available_rows.saturating_sub(
                    4 + reserved_dock
                        + frame
                            .popup_rows
                            .len()
                            .min(MAX_VISIBLE_ROWS)
                            .min(menu_budget),
                ),
            )
            .min(visible_cap)
            .max(1);
        let offset = layout.cursor.0.saturating_sub(visible - 1);

        let shell_badge = frame.buffer.content().trim_start().starts_with('!');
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
            editor_line_widths: layout.line_widths.clone(),
            is_empty: frame.buffer.is_empty(),
            cursor_line: layout.cursor.0,
            cursor_col: layout.cursor.1,
            shell_badge,
            palette_open: frame.palette_open,
            detail_label: frame_detail(frame.buffer, &layout, offset, visible),
            popup_rows: frame.popup_rows.to_vec(),
            panel_lines: frame.panel_lines.to_vec(),
            panel_focused: frame.panel_focused,
            image_previews: frame.image_previews.to_vec(),
            hint: frame.hint.to_owned(),
            status: frame.status.to_owned(),
            model_label: frame.model_label.to_owned(),
            context_percent: frame.context_percent,
            cost_label: frame.cost_label.map(str::to_owned),
        };

        let styled = console::colors_enabled();
        let active_theme = theme::current();
        let mut rendered = render_inline_viewport(
            &viewport_frame,
            self.width,
            height.max(1),
            active_theme,
            styled,
        );

        let elapsed = self.last_frame_at.elapsed();
        self.last_frame_at = Instant::now();
        let active_status = !frame.queued_prompts.is_empty()
            || frame.status.starts_with("Compacting")
            || frame.status.starts_with("Summarizing")
            || !frame.subagent_dock_lines.is_empty()
            || !frame.panel_lines.is_empty();
        if active_status && let Some(status_area) = rendered.status_area {
            self.effects.trigger_status_shimmer(status_area);
        }
        if frame.trigger_diff_sweep || rendered.image_area.is_some() {
            self.effects.trigger_diff_sweep(rendered.editor_area);
        }
        if self.effects.has_active_effects() {
            self.effects.tick_and_render(elapsed, &mut rendered.buffer);
        }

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
        if styled
            && let Some(img_area) = rendered.image_area
            && let Some(preview) = frame.image_previews.last()
            && preview.protocol == ImageProtocol::Kitty
            && let Some(apc) = preview.render_kitty_apc(img_area.width, img_area.height)
        {
            write!(out, "{apc}")?;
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

fn content_width(width: u16, height: u16) -> usize {
    let inset = if width < 24 || height < 7 { 3 } else { 10 };
    (width as usize).saturating_sub(inset).max(1)
}

#[cfg(test)]
fn top_frame_border(title: &str, box_width: usize) -> String {
    let inner = box_width.saturating_sub(2);
    let label = super::layout::clip(title, inner.saturating_sub(3));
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

#[cfg(test)]
fn bottom_frame_border(detail: &str, box_width: usize) -> String {
    let inner = box_width.saturating_sub(2);
    if detail.is_empty() {
        return format!("  {}", theme::border(&format!("╰{}╯", "─".repeat(inner))));
    }
    let label = super::layout::clip(detail, inner.saturating_sub(2));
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
#[cfg(test)]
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
