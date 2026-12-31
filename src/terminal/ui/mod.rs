//! Terminal adapter facade. Streaming, panels, diffs, and input prompts stay separate.
mod ansi;
pub mod diff;
mod dock_list;
pub mod fx;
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

/// Width budget for rendered markdown blocks on stdout.
pub fn markdown_width() -> usize {
    (console::Term::stdout().size().1 as usize).clamp(16, 100)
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

/// Miniature colored context meter for banners and status lines (e.g. `━━────── 24%`).
pub fn mini_context_meter(used: usize, limit: usize) -> String {
    mini_context_meter_with_theme(used, limit, theme::current(), console::colors_enabled())
}

pub fn mini_context_meter_with_theme(
    used: usize,
    limit: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    let percent = used.saturating_mul(100) / limit.max(1);
    let bar = panel::meter_with_theme(percent, 8, active_theme, styled);
    format!(
        "{bar} {}",
        active_theme.muted_styled(&format!("{percent}%"), styled)
    )
}

/// Optional session telemetry displayed in the startup banner.
#[derive(Default, Clone, Copy, Debug)]
pub struct BannerMeta<'a> {
    pub effort: Option<&'a str>,
    pub context_used: Option<usize>,
    pub context_limit: Option<usize>,
    pub context_level: Option<builder_core::domain::context::ContextLevel>,
}

/// Complete inputs for pure banner formatting.
#[derive(Clone, Copy, Debug)]
pub struct BannerSpec<'a> {
    pub profile: &'a str,
    pub model: &'a str,
    pub workspace: &'a Path,
    pub session: &'a str,
    pub mode: &'a str,
    pub meta: BannerMeta<'a>,
}

pub fn banner(profile: &str, model: &str, workspace: &Path, session: &str, mode: &str) {
    banner_with_meta(
        profile,
        model,
        workspace,
        session,
        mode,
        &BannerMeta::default(),
    );
}

pub fn banner_with_meta(
    profile: &str,
    model: &str,
    workspace: &Path,
    session: &str,
    mode: &str,
    meta: &BannerMeta<'_>,
) {
    let width = (console::Term::stderr().size().1 as usize)
        .saturating_sub(4)
        .clamp(12, 92);
    let spec = BannerSpec {
        profile,
        model,
        workspace,
        session,
        mode,
        meta: *meta,
    };
    let rendered = format_banner(&spec, width, theme::current(), console::colors_enabled());
    eprint!("\n{rendered}\n");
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

/// The narrowest banner drawn as a card; below it the lines go unframed.
const MIN_BANNER_CARD: usize = 32;

/// Pure banner formatter for deterministic tests. No line is wider than
/// `width` and its two-cell indent.
pub fn format_banner(
    spec: &BannerSpec<'_>,
    width: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    use ratatui::text::Line;

    let card_w = width.min(92);
    let inner_w = card_w.saturating_sub(4).max(8);
    let fit = |text: &str| crate::terminal::input::layout::ellipsize(&safe(text), inner_w);
    let surfaces = fx::CardSurfaces::for_theme(active_theme);
    let bg = Some(surfaces.card_bg);
    let accent_c = fx::to_ratatui_color(active_theme.palette.accent, active_theme.depth);
    let title_c = fx::to_ratatui_color(active_theme.palette.title, active_theme.depth);
    let muted_c = fx::to_ratatui_color(active_theme.palette.muted, active_theme.depth);
    let success_c = fx::to_ratatui_color(active_theme.palette.success, active_theme.depth);
    let warning_c = fx::to_ratatui_color(active_theme.palette.warning, active_theme.depth);
    let danger_c = fx::to_ratatui_color(active_theme.palette.danger, active_theme.depth);
    let border_c = fx::to_ratatui_color(active_theme.palette.border, active_theme.depth);

    let title_left = Line::from(vec![
        fx::styled_span(" ◆ ", accent_c, bg, true, styled),
        fx::styled_span("buildog ", title_c, bg, true, styled),
        fx::styled_span(
            format!("v{} ", env!("CARGO_PKG_VERSION")),
            muted_c,
            bg,
            false,
            styled,
        ),
    ]);

    let branch_opt = git_branch(spec.workspace);
    let title_right = branch_opt.as_ref().map(|branch| {
        let room = card_w.saturating_sub(title_left.width() + 4);
        let tag = crate::terminal::input::layout::ellipsize(
            &safe(&format!("⎇ {branch}")),
            room.min(inner_w / 2),
        );
        Line::from(vec![fx::styled_span(
            format!(" {tag} "),
            accent_c,
            bg,
            true,
            styled,
        )])
    });

    let mut body: Vec<Line<'static>> = Vec::new();

    // Row 1: workspace path
    let ws = short_path(spec.workspace);
    let ws_fit = path_tail(&safe(&ws), inner_w.saturating_sub(2));
    body.push(Line::from(vec![fx::styled_span(
        format!(" {ws_fit}"),
        title_c,
        bg,
        true,
        styled,
    )]));

    // Row 2: profile · active model · effort · approval mode
    let mut parts: Vec<String> = Vec::new();
    let profile_clean = safe(spec.profile);
    let model_clean = safe(spec.model);
    if !profile_clean.is_empty() {
        parts.push(profile_clean.clone());
    }
    if !model_clean.is_empty() && model_clean != profile_clean {
        parts.push(model_clean);
    }
    if let Some(effort) = spec.meta.effort.map(safe).filter(|e| !e.is_empty()) {
        parts.push(format!("effort: {effort}"));
    }
    let mode_clean = safe(spec.mode);
    if !mode_clean.is_empty() {
        parts.push(mode_clean);
    }
    if !parts.is_empty() {
        body.push(Line::from(vec![fx::styled_span(
            format!(" {}", fit(&parts.join(" · "))),
            muted_c,
            bg,
            false,
            styled,
        )]));
    }

    // Row 3: session id + colored segmented context meter
    let session_label = format!("session {}", short_id(spec.session));
    if let (Some(used), Some(limit)) = (spec.meta.context_used, spec.meta.context_limit)
        && limit > 0
    {
        let percent = used.saturating_mul(100) / limit.max(1);
        let cells = 8usize;
        let filled = (percent.min(100) * cells).div_ceil(100).min(cells);
        let bar_fill = "━".repeat(filled);
        let bar_rest = "─".repeat(cells - filled);
        let bar_color = match spec.meta.context_level {
            Some(builder_core::domain::context::ContextLevel::Ok) => success_c,
            Some(builder_core::domain::context::ContextLevel::Warn) => warning_c,
            Some(builder_core::domain::context::ContextLevel::Critical) => danger_c,
            None => match percent {
                0..=59 => success_c,
                60..=84 => warning_c,
                _ => danger_c,
            },
        };
        body.push(Line::from(vec![
            fx::styled_span(
                format!(" {}  ", fit(&session_label)),
                muted_c,
                bg,
                false,
                styled,
            ),
            fx::styled_span(bar_fill, bar_color, bg, false, styled),
            fx::styled_span(bar_rest, border_c, bg, false, styled),
            fx::styled_span(format!(" {percent}%"), muted_c, bg, false, styled),
        ]));
    } else {
        body.push(Line::from(vec![fx::styled_span(
            format!(" {}", fit(&session_label)),
            muted_c,
            bg,
            false,
            styled,
        )]));
    }

    // Row 4: quick shortcuts strip when terminal is wide enough
    if card_w >= 58 {
        body.push(Line::from(vec![
            fx::styled_span(" @", accent_c, bg, true, styled),
            fx::styled_span(" files · ", muted_c, bg, false, styled),
            fx::styled_span("/", accent_c, bg, true, styled),
            fx::styled_span(" commands · ", muted_c, bg, false, styled),
            fx::styled_span("^K", accent_c, bg, true, styled),
            fx::styled_span(" palette · ", muted_c, bg, false, styled),
            fx::styled_span("^T", accent_c, bg, true, styled),
            fx::styled_span(" agents · ", muted_c, bg, false, styled),
            fx::styled_span("^O", accent_c, bg, true, styled),
            fx::styled_span(" tools", muted_c, bg, false, styled),
        ]));
    }

    if card_w < MIN_BANNER_CARD {
        return std::iter::once(&title_left)
            .chain(&body)
            .map(|line| {
                let text = line.to_string();
                let text = crate::terminal::input::layout::ellipsize(text.trim(), card_w);
                format!("  {text}\n")
            })
            .collect();
    }

    let lines = fx::render_card(
        title_left,
        title_right,
        body,
        card_w,
        surfaces.border_accent,
        bg,
        fx::CardEffect::SweepReveal { elapsed_ms: 260 },
        styled,
    );
    let mut out = String::new();
    for line in lines {
        out.push_str("  ");
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// `text` wrapped to the terminal at word breaks: `first` starts the first
/// line, `rest` the others, and `paint` colors each line. Every message the
/// terminal prints outside a panel goes through here, so none breaks a word at
/// the edge or restarts in the first column.
pub fn paragraph(first: &str, rest: &str, text: &str, paint: impl Fn(&str) -> String) -> String {
    let indent = stream::cells(first).max(stream::cells(rest));
    let width = board_width().saturating_sub(indent).max(12);
    crate::terminal::input::layout::wrap(&safe(text), width)
        .iter()
        .enumerate()
        .map(|(at, line)| format!("{}{}", if at == 0 { first } else { rest }, paint(line)))
        .collect::<Vec<_>>()
        .join("\n")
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
    fn banner_displays_model_git_branch_effort_and_colored_context_meter() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let meta = BannerMeta {
            effort: Some("high"),
            context_used: Some(48_000),
            context_limit: Some(200_000),
            context_level: None,
        };
        let spec = BannerSpec {
            profile: "local",
            model: "qwen3:8b",
            workspace: dir.path(),
            session: "0123456789abcdef",
            mode: "approve changes",
            meta,
        };
        let dark = theme::Theme::dark_truecolor();
        let out = format_banner(&spec, 80, dark, true);
        let plain = console::strip_ansi_codes(&out);
        assert!(plain.contains("⎇ main"), "{plain}");
        assert!(
            plain.contains("local · qwen3:8b · effort: high · approve changes"),
            "{plain}"
        );
        assert!(plain.contains("session 01234567"), "{plain}");
        assert!(plain.contains("24%"), "{plain}");
        assert!(out.contains(&dark.fg_code(dark.palette.success)), "{out:?}");

        // Explicit ContextLevel overrides fixed percentage bands.
        let crit_spec = BannerSpec {
            meta: BannerMeta {
                context_level: Some(builder_core::domain::context::ContextLevel::Critical),
                ..spec.meta
            },
            ..spec
        };
        let crit_out = format_banner(&crit_spec, 80, dark, true);
        assert!(
            crit_out.contains(&dark.fg_code(dark.palette.danger)),
            "{crit_out:?}"
        );

        for width in [12, 26, 31, 32, 40, 92] {
            let out = format_banner(&spec, width, dark, true);
            let plain = console::strip_ansi_codes(&out);
            assert_eq!(plain.contains('╭'), width >= MIN_BANNER_CARD, "{plain}");
            for line in plain.lines() {
                assert!(stream::cells(line) <= width + 2, "{width}: {line}");
            }
        }
    }

    #[test]
    fn banner_and_todo_board_render_without_a_terminal() {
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
