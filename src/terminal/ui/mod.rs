//! Terminal adapter facade. Streaming, panels, and input prompts stay separate.
mod ansi;
mod help;
pub mod markdown;
pub mod memory;
pub mod panel;
mod renderer;
pub mod stream;
pub mod theme;
pub mod todo;

use builder_app::agent::ApprovalMode;
pub use builder_app::short_id;
pub use help::{HelpRequest, command_detail, find_for_help, help, parse_help_request};
pub use renderer::{Renderer, compaction_notice, summary_stage};

pub fn safe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    stream::Sanitizer::default().push(text, &mut out);
    out
}

/// Format a count compactly for live progress and status rows (e.g. `42`, `12.3k`).
pub fn compact_count(count: u64) -> String {
    if count < 1000 {
        count.to_string()
    } else {
        format!("{:.1}k", count as f64 / 1000.0)
    }
}

/// Human-readable label for a session's approval mode, shared across the
/// banner, composer status bar, `/status`, and `/approval`.
pub fn approval_label(mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::Ask => "approve changes",
        ApprovalMode::ReadOnly => "read only",
        ApprovalMode::Trust => "auto · all tools approved",
    }
}

/// Shorten a path under the user's home so panels and the banner stay narrow.
pub fn short_path(path: &std::path::Path) -> String {
    std::env::var_os("HOME")
        .and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(
            || path.display().to_string(),
            |relative| format!("~/{}", relative.display()),
        )
}

pub fn banner(profile: &str, model: &str, workspace: &std::path::Path, session: &str, mode: &str) {
    let width = (console::Term::stderr().size().1 as usize)
        .saturating_sub(4)
        .clamp(1, 76);
    let fit = |text: &str| crate::terminal::input::layout::clip(&safe(text), width);
    eprintln!(
        "\n  {}  {}",
        theme::accent("builder"),
        theme::muted(env!("CARGO_PKG_VERSION"))
    );
    let profile = if profile.is_empty() { model } else { profile };
    let session = short_id(session);
    let workspace = short_path(workspace);
    eprintln!("  {}", theme::title(&fit(&workspace)));
    eprintln!("  {}", theme::muted(&fit(&format!("{profile} · {mode}"))));
    eprintln!("  {}\n", theme::muted(&fit(&format!("session {session}"))));
}
/// The whole todo board.
pub fn print_todos(list: &builder_core::domain::todo::List) {
    print_board(todo::board(list, board_width()));
}
/// What moved on the todo board since `previous` was shown; nothing when
/// nothing did.
pub fn print_todo_changes(
    previous: Option<&builder_core::domain::todo::List>,
    list: &builder_core::domain::todo::List,
) {
    print_board(todo::changes(previous, list, board_width()));
}
fn board_width() -> usize {
    (console::Term::stderr().size().1 as usize).clamp(20, 100)
}
fn print_board(lines: Vec<String>) {
    if lines.is_empty() {
        return;
    }
    eprintln!();
    for line in lines {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn safe_strips_terminal_escapes_and_controls_but_keeps_text_layout() {
        assert_eq!(safe("plain text"), "plain text");
        assert_eq!(safe("tab\tand\nnewline"), "tab\tand\nnewline");
        assert_eq!(safe("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(safe("title\x1b]0;evil\x07 kept"), "title kept");
        assert_eq!(safe("bell\x07 null\0 cr\r end"), "bell null cr end");
        assert_eq!(safe("ünïcödé · ok"), "ünïcödé · ok");
    }

    #[test]
    fn compact_count_and_approval_label_cover_standard_values() {
        assert_eq!(compact_count(42), "42");
        assert_eq!(compact_count(999), "999");
        assert_eq!(compact_count(1_000), "1.0k");
        assert_eq!(compact_count(12_345), "12.3k");
        assert_eq!(approval_label(ApprovalMode::Ask), "approve changes");
        assert_eq!(approval_label(ApprovalMode::ReadOnly), "read only");
        assert_eq!(
            approval_label(ApprovalMode::Trust),
            "auto · all tools approved"
        );
        assert_eq!(short_id("1234567890"), "12345678");
        assert_eq!(short_id("ééééééééé"), "éééééééé");
    }

    #[test]
    fn short_path_collapses_the_home_directory_only() {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
            && home != Path::new("/")
        {
            assert_eq!(short_path(&home.join("Code/builder")), "~/Code/builder");
            assert_eq!(short_path(&home), "~/");
            let elsewhere = Path::new("/nonexistent-root-9f3c/x");
            assert_eq!(short_path(elsewhere), elsewhere.display().to_string());
        }
    }

    #[test]
    fn banner_and_todo_board_render_without_a_terminal() {
        // Both write to stderr only; this checks they tolerate any width and
        // an empty profile name without panicking.
        banner(
            "",
            "qwen3:8b",
            Path::new("/tmp/project"),
            "0123456789abcdef",
            "ask",
        );
        banner(
            "local",
            "qwen3:8b",
            Path::new("/tmp/project"),
            "short",
            "auto",
        );
        let list = builder_core::domain::todo::List {
            items: vec![builder_core::domain::todo::Item {
                content: "write the tests".into(),
                status: builder_core::domain::todo::Status::InProgress,
            }],
        };
        print_todos(&list);
        print_todos(&builder_core::domain::todo::List::default());
    }
}
