//! Completed tool-call row rendering and human-friendly tool labels.
use super::{
    Renderer,
    format::{display_width, short_duration},
};
use crate::terminal::ui::{safe, theme};

impl Renderer {
    pub(super) fn print_tool_result(
        &self,
        name: &str,
        detail: &str,
        note: Option<&str>,
        failed: bool,
        elapsed: f64,
    ) {
        const LABEL_WIDTH: usize = 12;
        let width = (console::Term::stderr().size().1 as usize).clamp(20, 100);
        let label = crate::terminal::input::layout::ellipsize(&tool_label(name), LABEL_WIDTH);
        let label = format!(
            "{}{}",
            label,
            " ".repeat(LABEL_WIDTH.saturating_sub(display_width(&label)))
        );
        let exit_failed = name == "shell" && note.is_some_and(|note| note.starts_with("exit "));
        let warning = failed || exit_failed;
        let icon = if warning {
            theme::warning("!")
        } else {
            theme::success("✓")
        };
        let inline_note = note.filter(|note| !failed && display_width(note) <= 28);
        let mut metadata = inline_note
            .map(str::to_owned)
            .into_iter()
            .collect::<Vec<_>>();
        if elapsed >= 0.1 {
            metadata.push(short_duration(elapsed));
        }
        let metadata = metadata.join(" · ");
        let fixed = 4 + 2 + LABEL_WIDTH;
        let metadata_space = usize::from(!metadata.is_empty()) * 2;
        let detail_width = width
            .saturating_sub(fixed + display_width(&metadata) + metadata_space)
            .max(1);
        let detail = crate::terminal::input::layout::ellipsize(&safe(detail), detail_width);

        if width >= 52 {
            let gap = if metadata.is_empty() {
                0
            } else {
                width
                    .saturating_sub(fixed + display_width(&detail) + display_width(&metadata))
                    .max(2)
            };
            eprintln!(
                "    {icon} {label}{detail}{}{}",
                " ".repeat(gap),
                theme::muted(&metadata)
            );
        } else {
            eprintln!("    {icon} {}  {detail}", label.trim_end());
            if !metadata.is_empty() {
                eprintln!("        {}", theme::muted(&metadata));
            }
        }

        if let Some(note) = note.filter(|note| Some(*note) != inline_note) {
            for line in
                crate::terminal::input::layout::wrap(&safe(note), width.saturating_sub(8).max(12))
            {
                eprintln!("        {}", theme::muted(&line));
            }
        }
    }
}

pub(super) fn tool_label(name: &str) -> String {
    match name {
        "read_file" => "Read file".into(),
        "edit_file" | "multi_edit" => "Edit file".into(),
        builder_tools::SUBAGENT_TOOL => "Subagent".into(),
        "write_file" => "Write file".into(),
        "list_files" => "List files".into(),
        "search" => "Search".into(),
        "shell" => "Run command".into(),
        builder_core::domain::todo::TOOL => "Todo".into(),
        _ => safe(name).replace('_', " "),
    }
}
