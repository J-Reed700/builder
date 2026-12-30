//! Terminal adapter facade. Streaming, panels, diffs, and input prompts stay separate.
mod ansi;
pub mod diff;
mod help;
pub mod image_render;
pub mod markdown;
pub mod memory;
pub mod osc_progress;
pub mod panel;
mod renderer;
pub mod stream;
pub mod subagent_dock;
pub mod theme;
pub mod timeline;
pub mod todo;
pub mod viewport;

pub use ansi::{file_hyperlink, file_hyperlink_with_label, hyperlink, is_safe_osc8_url};

use builder_app::agent::ApprovalMode;
pub use builder_app::short_id;
pub use help::{HelpRequest, command_detail, find_for_help, help, parse_help_request};
pub(in crate::terminal) use renderer::tool_label;
pub use renderer::{Renderer, compaction_notice, summary_stage};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

pub fn safe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    stream::Sanitizer::default().push(text, &mut out);
    out
}

/// `text` with every character a terminal would act on, or show nothing for,
/// spelled out: `␛` for an escape, `<U+202E>` for a direction override. For
/// what a person approves, where [`safe`] would silently leave a part out.
/// Newlines and tabs stay.
pub fn reveal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            '\u{7f}' => out.push('␡'),
            '\0'..='\u{1f}' => out.push(char::from_u32(0x2400 + c as u32).unwrap_or('�')),
            '\u{80}'..='\u{9f}'
            | '\u{ad}'
            | '\u{61c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{e0000}'..='\u{e007f}' => {
                out.push_str(&format!("<U+{:04X}>", c as u32));
            }
            _ => out.push(c),
        }
    }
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

/// What a session's approval mode is called in the status line, `/status` and
/// `/approval`.
pub fn approval_label(mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::Ask => "asks first",
        ApprovalMode::ReadOnly => "read only",
        ApprovalMode::Trust => "auto",
    }
}

/// Shorten a path under the user's home so panels and the header stay narrow.
pub fn short_path(path: &Path) -> String {
    std::env::var_os("HOME")
        .and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(
            || path.display().to_string(),
            |relative| format!("~/{}", relative.display()),
        )
}

/// Read the active git branch (or short detached HEAD SHA) for `workspace`
/// directly from `.git/HEAD` without spawning a subprocess.
pub fn git_branch(workspace: &Path) -> Option<String> {
    let mut dir = Some(workspace);
    while let Some(current) = dir {
        let dot_git = current.join(".git");
        if dot_git.is_dir() {
            return read_git_head(&dot_git.join("HEAD"));
        }
        if dot_git.is_file() {
            let content = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir = content.trim().strip_prefix("gitdir:")?.trim();
            let resolved = if Path::new(gitdir).is_absolute() {
                PathBuf::from(gitdir)
            } else {
                current.join(gitdir)
            };
            return read_git_head(&resolved.join("HEAD"));
        }
        dir = current.parent();
    }
    None
}

fn read_git_head(head_path: &Path) -> Option<String> {
    let head = std::fs::read_to_string(head_path).ok()?;
    let trimmed = head.trim();
    if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
        let clean = safe(branch);
        return (!clean.is_empty()).then_some(clean);
    }
    if let Some(reference) = trimmed.strip_prefix("ref: ") {
        let clean = safe(reference.rsplit('/').next().unwrap_or(reference));
        return (!clean.is_empty()).then_some(clean);
    }
    if trimmed.len() >= 7 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(trimmed[..7].to_owned());
    }
    None
}

/// How wide anything the terminal shows may be: the window less its margins,
/// and no wider than a line stays readable. The transcript, panels, menus and
/// the prompt share it, so they end at one edge.
pub fn measure(columns: usize) -> usize {
    columns.saturating_sub(2).clamp(16, 100)
}

/// [`measure`] for the window as it is now.
pub fn width() -> usize {
    measure(console::Term::stderr().size().1 as usize)
}

/// Render a complete markdown document for stdout (used for restored answers
/// and `/history` messages) using the detected terminal mode and theme.
pub fn render_markdown(text: &str, width: usize) -> String {
    let mode = markdown::Mode::detect(std::io::stdout().is_terminal(), console::colors_enabled());
    let mut md = markdown::Markdown::new(mode).with_hyperlinks(theme::supports_hyperlinks());
    let mut out = md.push(text, width);
    out.push_str(&md.finish(width));
    out
}

/// The line a session opens with: where it works. The model, the approval mode
/// and the context stay in view under the prompt.
pub fn print_header(workspace: &Path) {
    let header = format_header(
        &short_path(workspace),
        git_branch(workspace).as_deref(),
        width(),
        theme::current(),
        console::colors_enabled(),
    );
    eprintln!("\n{header}");
}

fn format_header(
    path: &str,
    branch: Option<&str>,
    width: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    const NAME: &str = "Builder";
    let room = width.saturating_sub(4 + NAME.len() + 2);
    let branch = branch
        .map(|branch| format!("  {branch}"))
        .filter(|branch| stream::cells(branch) + 12 <= room)
        .unwrap_or_default();
    let path = path_tail(&safe(path), room.saturating_sub(stream::cells(&branch)));
    format!(
        "  {} {}  {}{}",
        active_theme.accent_styled("◆", styled),
        active_theme.title_styled(NAME, styled),
        active_theme.muted_styled(&path, styled),
        active_theme.border_styled(&branch, styled),
    )
}

/// `path` cut to `width` from the front: its end says which project this is.
fn path_tail(path: &str, width: usize) -> String {
    if stream::cells(path) <= width {
        return path.to_owned();
    }
    let mut tail = path;
    while stream::cells(tail) >= width {
        let next = tail.char_indices().nth(1).map_or(tail.len(), |(at, _)| at);
        tail = &tail[next..];
    }
    let whole = tail.find('/').map_or(tail, |at| &tail[at..]);
    format!("…{whole}")
}

/// `text` wrapped to the terminal at word breaks: `first` starts the first
/// line, `rest` the others, and `paint` colors each line. Every message the
/// terminal prints outside a panel goes through here, so none breaks a word at
/// the edge or restarts in the first column.
pub fn paragraph(first: &str, rest: &str, text: &str, paint: impl Fn(&str) -> String) -> String {
    let indent = stream::cells(&console::strip_ansi_codes(first)).max(stream::cells(rest));
    let width = width().saturating_sub(indent).max(12);
    crate::terminal::input::layout::wrap(&safe(text), width)
        .iter()
        .enumerate()
        .map(|(at, line)| format!("{}{}", if at == 0 { first } else { rest }, paint(line)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A message in the transcript: `mark` in the margin, the text beside it.
pub fn note(mark: &str, text: &str) -> String {
    paragraph(&format!("  {mark} "), "    ", text, str::to_owned)
}

/// A message the person sent, as the transcript shows it.
pub fn sent(text: &str) -> String {
    paragraph(
        &format!("  {} ", theme::accent("›")),
        "    ",
        text,
        theme::bold,
    )
}

/// Answer a command, in the column answers are set in.
pub fn say(text: &str) {
    println!("{}", note(" ", text));
}

/// Say something in passing, about the work rather than in answer to anything.
pub fn aside(text: &str) {
    eprintln!("{}", paragraph("    ", "    ", text, theme::muted));
}

/// Point out something that needs the person's attention.
pub fn warn(text: &str) {
    eprintln!("{}", note(&theme::warning("!"), text));
}

/// The whole todo board.
pub fn print_todos(list: &builder_core::domain::todo::List) {
    eprintln!("\n{}", todo::board(list, width()).join("\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_path_keeps_its_end() {
        assert_eq!(path_tail("~/Code/builder", 20), "~/Code/builder");
        assert_eq!(
            path_tail("/private/var/folders/x/project", 14),
            "…/x/project"
        );
        assert_eq!(path_tail("averylongname", 6), "…gname");
    }

    #[test]
    fn a_paragraph_wraps_between_words_under_its_indent() {
        let text = paragraph("  ! ", "    ", &"steady words ".repeat(20), str::to_owned);
        let mut lines = text.lines();
        assert!(lines.next().unwrap().starts_with("  ! steady"));
        for line in text.lines() {
            assert!(stream::cells(line) <= 100, "{line}");
        }
        assert!(lines.all(|line| line.starts_with("    ") && !line.ends_with("stead")));
    }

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
        assert_eq!(approval_label(ApprovalMode::Ask), "asks first");
        assert_eq!(approval_label(ApprovalMode::ReadOnly), "read only");
        assert_eq!(approval_label(ApprovalMode::Trust), "auto");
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
    fn git_branch_reads_standard_and_worktree_head_files() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir(&git_dir).unwrap();
        std::fs::write(
            git_dir.join("HEAD"),
            "ref: refs/heads/feat/terminal-visual-upgrade\n",
        )
        .unwrap();
        let nested = dir.path().join("src/sub");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            git_branch(&nested).as_deref(),
            Some("feat/terminal-visual-upgrade")
        );

        // Detached HEAD returns 7-char SHA.
        std::fs::write(
            git_dir.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert_eq!(git_branch(dir.path()).as_deref(), Some("0123456"));

        // Worktree `.git` file pointing to external gitdir.
        let wt = tempfile::tempdir().unwrap();
        let target_git = wt.path().join("actual-git");
        std::fs::create_dir(&target_git).unwrap();
        std::fs::write(target_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let repo = wt.path().join("worktree");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(repo.join(".git"), "gitdir: ../actual-git\n").unwrap();
        assert_eq!(git_branch(&repo).as_deref(), Some("main"));
    }

    #[test]
    fn the_header_fits_one_line_and_gives_up_the_branch_first() {
        let header = |width, styled| {
            let theme = theme::Theme::dark_truecolor();
            format_header("~/Code/builder", Some("main"), width, theme, styled)
        };
        assert_eq!(header(80, false), "  ◆ Builder  ~/Code/builder  main");
        assert_eq!(header(30, false), "  ◆ Builder  ~/Code/builder");
        assert_eq!(header(24, false), "  ◆ Builder  …/builder");
        for width in 16..100 {
            let plain = console::strip_ansi_codes(&header(width, true)).into_owned();
            assert!(stream::cells(&plain) <= width, "{width}: {plain}");
        }
    }

    #[test]
    fn everything_ends_at_one_readable_edge() {
        assert_eq!([40, 80, 300].map(measure), [38, 78, 100]);
        assert_eq!(measure(4), 16);
    }

    #[test]
    fn the_header_and_todo_board_print_without_a_terminal() {
        print_header(Path::new("/tmp/project"));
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
