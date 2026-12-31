//! Bridges the interactive composer buffer and [`crate::terminal::tui`]
//! full-screen Ratatui workspace.
use super::{
    buffer::{self, AtomKind, Buffer},
    layout::Layout,
};
use crate::terminal::tui;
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
    pub(super) tools_label: &'a str,
    pub(super) agents_label: &'a str,
}

pub(super) struct Screen {
    pub(super) content_width: usize,
}

impl Screen {
    pub(super) fn enter() -> io::Result<Self> {
        tui::invalidate_composer();
        Ok(Self {
            content_width: tui::editor_width(),
        })
    }

    pub(super) fn clear(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Post notices into the active transcript above the composer.
    pub(super) fn print_above(&mut self, lines: &[String]) -> io::Result<()> {
        for line in lines {
            tui::out::notice(line);
        }
        Ok(())
    }

    pub(super) fn draw(&mut self, frame: &FrameInput<'_>) -> io::Result<()> {
        self.content_width = tui::editor_width();
        let layout = Layout::new(frame.buffer, self.content_width);
        let visible = layout
            .lines
            .len()
            .clamp(1, tui::render::composer::MAX_EDITOR_ROWS);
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
            background_status: frame.status.to_owned(),
            tools_label: frame.tools_label.to_owned(),
            agents_label: frame.agents_label.to_owned(),
        };

        tui::draw_composer(viewport_frame);
        Ok(())
    }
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
        parts.join(" · ")
    }
}
