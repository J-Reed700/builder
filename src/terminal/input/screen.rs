//! Bridges the interactive composer buffer and [`crate::terminal::tui`]
//! full-screen Ratatui workspace.
use super::{
    buffer::{self, AtomKind, Buffer},
    commands::MAX_VISIBLE_ROWS,
    layout::Layout,
};
use crate::terminal::ui::{
    image_render::ImagePreview,
    viewport::{EditorSegment, PopupRow, SegmentKind, ViewportFrame},
};
use std::io;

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
    pub(super) palette_open: bool,
    pub(super) status_label: &'a str,
    pub(super) context_percent: Option<u8>,
}

pub(super) struct Screen {
    pub(super) width: u16,
    pub(super) content_width: usize,
}

impl Screen {
    pub(super) fn enter() -> io::Result<Self> {
        crate::terminal::tui::invalidate_composer();
        let (width, height) = crate::terminal::tui::terminal_size();
        Ok(Self {
            width: width.max(1),
            content_width: content_width(width, height),
        })
    }

    pub(super) fn clear(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Post notices into the active transcript above the composer.
    pub(super) fn print_above(&mut self, lines: &[String]) -> io::Result<()> {
        for line in lines {
            crate::terminal::tui::out::notice(line);
        }
        Ok(())
    }

    pub(super) fn draw(&mut self, frame: &FrameInput<'_>) -> io::Result<()> {
        let (width, height) = crate::terminal::tui::terminal_size();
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
            palette_open: frame.palette_open,
            detail_label: frame_detail(frame.buffer, &layout, offset, visible),
            popup_rows: frame.popup_rows.to_vec(),
            panel_lines: frame.panel_lines.to_vec(),
            panel_focused: frame.panel_focused,
            image_previews: frame.image_previews.to_vec(),
            hint: frame.hint.to_owned(),
            status: frame.status.to_owned(),
            status_label: frame.status_label.to_owned(),
            context_percent: frame.context_percent,
        };

        crate::terminal::tui::draw_composer(viewport_frame);
        Ok(())
    }
}

fn content_width(width: u16, height: u16) -> usize {
    let inset = if width < 24 || height < 7 { 3 } else { 10 };
    (width as usize).saturating_sub(inset).max(1)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responsive_content_width_scales_past_100_columns() {
        assert_eq!(content_width(100, 32), 90);
        assert_eq!(content_width(160, 40), 150);
        assert_eq!(content_width(20, 5), 17);
    }
}
