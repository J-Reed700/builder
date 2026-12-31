//! Composer view-model types shared with the full-screen Ratatui workspace.

use super::image_render::ImagePreview;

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
