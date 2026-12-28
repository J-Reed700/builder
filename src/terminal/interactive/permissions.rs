//! The terminal side of the shared permission policy: a framed approval card
//! with colored diffs and single-keystroke raw-mode confirmation (plus clean
//! non-TTY / cooked-mode fallbacks). The policy itself lives in
//! [`builder_app::agent::permissions`].

use builder::terminal::ui::{self, diff, theme};
use builder_app::agent::ApprovalMode;
use builder_tools::Action;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io::{self, IsTerminal, Write};

pub(crate) use builder_app::agent::permissions::PermissionPolicy;
use builder_app::agent::permissions::{ApprovalChoice, ShellGrant, parse_approval_choice};

/// Ask on the terminal.
pub(crate) trait TerminalPolicy {
    /// [`PermissionPolicy::ask_with`] on the terminal.
    fn ask_interactive(&mut self, action: &Action) -> bool;
    /// Authorize an action interactively on the terminal. Returns `false` when
    /// stdin is not a TTY and the action is not covered by an allowlist.
    fn authorize_interactive(&mut self, mode: ApprovalMode, action: &Action) -> bool;
}

impl TerminalPolicy for PermissionPolicy {
    fn ask_interactive(&mut self, action: &Action) -> bool {
        self.ask_with(action, prompt_terminal)
    }
    fn authorize_interactive(&mut self, mode: ApprovalMode, action: &Action) -> bool {
        self.authorize_with(mode, action, prompt_terminal)
    }
}

/// Logical decision parsed from a single keystroke or fallback line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyAction {
    Allow,
    Always,
    Prefix,
    Deny,
    DenyWithFeedback,
}

/// RAII guard guaranteeing terminal raw mode is restored even on early return
/// or panic.
struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

fn card_width() -> usize {
    (console::Term::stderr().size().1 as usize).clamp(40, 96)
}

fn prompt_terminal(action: &Action, grant: Option<&ShellGrant>) -> ApprovalChoice {
    if !io::stdin().is_terminal() {
        return ApprovalChoice::No;
    }
    let allow_always = !matches!(action, Action::Shell { .. } | Action::ShellBg { .. });
    let width = card_width();
    let card = render_approval_card(
        action,
        grant,
        width,
        theme::current(),
        console::colors_enabled(),
    );
    eprint!("\n{card}");
    let _ = io::stderr().flush();

    let key_action = read_decision(allow_always, grant.is_some());
    finish_decision(key_action, grant)
}

/// Prompt the user for a permission request raised by a running subagent,
/// naming the subagent clearly in the main session.
pub(crate) fn prompt_subagent_approval(req: &builder_app::agent::SubagentApprovalRequest) -> bool {
    if !io::stdin().is_terminal() {
        return false;
    }
    let width = card_width();
    let card = render_subagent_card(req, width, theme::current(), console::colors_enabled());
    eprint!("\n{card}");
    let _ = io::stderr().flush();

    let key_action = read_decision(false, false);
    matches!(finish_decision(key_action, None), ApprovalChoice::Yes)
}

fn read_decision(allow_always: bool, allow_prefix: bool) -> KeyAction {
    if let Ok(_guard) = RawModeGuard::enter() {
        loop {
            match event::read() {
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                    if let Some(action) = interpret_key(key, allow_always, allow_prefix) {
                        return action;
                    }
                }
                Ok(_) => continue,
                Err(_) => return KeyAction::Deny,
            }
        }
    }
    // Clean cooked-mode fallback when raw mode is unavailable (e.g. dumb PTY).
    read_decision_cooked(allow_always, allow_prefix)
}

fn read_decision_cooked(allow_always: bool, allow_prefix: bool) -> KeyAction {
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return KeyAction::Deny;
    }
    let trimmed = answer.trim().to_ascii_lowercase();
    if matches!(trimmed.as_str(), "r" | "reason" | "feedback") {
        return KeyAction::DenyWithFeedback;
    }
    match parse_approval_choice(&answer, allow_always, allow_prefix) {
        ApprovalChoice::Yes => KeyAction::Allow,
        ApprovalChoice::Always => KeyAction::Always,
        ApprovalChoice::Prefix => KeyAction::Prefix,
        ApprovalChoice::No => KeyAction::Deny,
    }
}

fn finish_decision(action: KeyAction, grant: Option<&ShellGrant>) -> ApprovalChoice {
    match action {
        KeyAction::Allow => {
            eprintln!("  {}", theme::success("✓ Allowed"));
            ApprovalChoice::Yes
        }
        KeyAction::Always => {
            eprintln!("  {}", theme::success("✓ Allowed for this session"));
            ApprovalChoice::Always
        }
        KeyAction::Prefix => {
            let label = grant
                .map(|g| format!("✓ Allowed prefix ({})", ui::safe(&g.label())))
                .unwrap_or_else(|| "✓ Allowed prefix".to_owned());
            eprintln!("  {}", theme::success(&label));
            ApprovalChoice::Prefix
        }
        KeyAction::Deny => {
            eprintln!("  {}", theme::danger("✗ Denied"));
            ApprovalChoice::No
        }
        KeyAction::DenyWithFeedback => {
            eprint!("  {} ", theme::warning("Feedback (Enter to skip):"));
            let _ = io::stderr().flush();
            let mut feedback = String::new();
            let _ = io::stdin().read_line(&mut feedback);
            let note = ui::safe(feedback.trim());
            if note.is_empty() {
                eprintln!("  {}", theme::danger("✗ Denied"));
            } else {
                eprintln!(
                    "  {} {}",
                    theme::danger("✗ Denied ·"),
                    theme::muted(&format!("feedback noted: {note}"))
                );
            }
            ApprovalChoice::No
        }
    }
}

fn interpret_key(key: KeyEvent, allow_always: bool, allow_prefix: bool) -> Option<KeyAction> {
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('c' | 'C' | 'd' | 'D'))
    {
        return Some(KeyAction::Deny);
    }
    match key.code {
        KeyCode::Char('y' | 'Y') => Some(KeyAction::Allow),
        KeyCode::Char('a' | 'A') if allow_always => Some(KeyAction::Always),
        KeyCode::Char('p' | 'P') if allow_prefix => Some(KeyAction::Prefix),
        KeyCode::Char('n' | 'N') | KeyCode::Esc | KeyCode::Enter => Some(KeyAction::Deny),
        KeyCode::Char('r' | 'R') => Some(KeyAction::DenyWithFeedback),
        _ => None,
    }
}

fn render_approval_card(
    action: &Action,
    grant: Option<&ShellGrant>,
    width: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    let inner = width.saturating_sub(4).max(24);
    let mut out = String::new();

    // Top border
    let title = "◇ Approval required";
    let rule_len = inner.saturating_sub(title.chars().count() + 4).max(2);
    out.push_str(&format!(
        "  {}{} {}{}\n",
        active_theme.border_styled("╭─ ", styled),
        active_theme.warning_bold_styled(title, styled),
        active_theme.border_styled(&"─".repeat(rule_len), styled),
        ""
    ));

    let gutter = active_theme.border_styled("│", styled);
    let diff_opts = diff::DiffOptions::with_theme(inner.saturating_sub(3), active_theme, styled);

    if let Some(rendered) = diff::render_action(action, &diff_opts) {
        let target = action.target_path().map(ui::safe).unwrap_or_default();
        let badge =
            diff::format_delta_badge(rendered.added, rendered.removed, active_theme, styled);
        let verb = action_verb(action);
        out.push_str(&format!(
            "  {gutter}  {}  {}  {badge}\n",
            active_theme.title_styled(verb, styled),
            active_theme.bold_styled(&target, styled)
        ));
        for line in rendered.lines {
            out.push_str(&format!("  {gutter}  {line}\n"));
        }
    } else {
        let body_width = inner.saturating_sub(4).max(16);
        let desc = ui::safe(&action.description());
        for (idx, raw_line) in desc.lines().take(24).enumerate() {
            for wrapped in builder::terminal::input::layout::wrap(raw_line, body_width) {
                let painted = if idx == 0 {
                    active_theme.title_styled(&wrapped, styled)
                } else {
                    active_theme.code_styled(&wrapped, styled)
                };
                out.push_str(&format!("  {gutter}  {painted}\n"));
            }
        }
    }

    // Bottom border + action key hints
    let allow_always = !matches!(action, Action::Shell { .. } | Action::ShellBg { .. });
    let hints = format_key_hints(
        allow_always,
        action.tool_name(),
        grant,
        active_theme,
        styled,
    );
    out.push_str(&format!(
        "  {} {hints}\n",
        active_theme.border_styled("╰─", styled)
    ));
    out.push_str(&format!(
        "  {} ",
        active_theme.muted_styled("Press key [y/n]:", styled)
    ));
    out
}

fn render_subagent_card(
    req: &builder_app::agent::SubagentApprovalRequest,
    width: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    let inner = width.saturating_sub(4).max(24);
    let mut out = String::new();
    let sub_name = ui::safe(&req.subagent_description);
    let header_title = format!("◇ Subagent approval · {sub_name}");
    let rule_len = inner
        .saturating_sub(header_title.chars().count() + 4)
        .max(2);
    out.push_str(&format!(
        "  {}{}{}\n",
        active_theme.border_styled("╭─ ", styled),
        active_theme.warning_bold_styled(&header_title, styled),
        active_theme.border_styled(&format!(" {}", "─".repeat(rule_len)), styled),
    ));

    let gutter = active_theme.border_styled("│", styled);
    let body_width = inner.saturating_sub(4).max(16);
    if let Some(reason) = &req.ask_reason {
        let reason_line = ui::safe(&format!("Asking because {reason}."));
        out.push_str(&format!(
            "  {gutter}  {}\n",
            active_theme.muted_styled(&reason_line, styled)
        ));
    }
    for raw_line in ui::safe(&req.description).lines().take(24) {
        for wrapped in builder::terminal::input::layout::wrap(raw_line, body_width) {
            out.push_str(&format!("  {gutter}  {wrapped}\n"));
        }
    }
    let hints = format_key_hints(false, "", None, active_theme, styled);
    out.push_str(&format!(
        "  {} {hints}\n",
        active_theme.border_styled("╰─", styled)
    ));
    out.push_str(&format!(
        "  {} ",
        active_theme.muted_styled("Press key [y/n]:", styled)
    ));
    out
}

fn format_key_hints(
    allow_always: bool,
    tool_name: &str,
    grant: Option<&ShellGrant>,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    let mut parts = vec![format!(
        "{} Allow",
        active_theme.success_styled("[y]", styled)
    )];
    if allow_always {
        parts.push(format!(
            "{} Always ({})",
            active_theme.accent_styled("[a]", styled),
            ui::safe(tool_name)
        ));
    }
    if let Some(grant) = grant {
        parts.push(format!(
            "{} Prefix ({})",
            active_theme.accent_styled("[p]", styled),
            ui::safe(&grant.label())
        ));
    }
    parts.push(format!(
        "{} Deny",
        active_theme.danger_styled("[n]", styled)
    ));
    parts.push(format!(
        "{} Deny w/ feedback",
        active_theme.warning_styled("[r]", styled)
    ));
    let sep = active_theme.muted_styled(" · ", styled);
    parts.join(&sep)
}

fn action_verb(action: &Action) -> &'static str {
    match action {
        Action::EditFile { .. } | Action::MultiEdit { .. } => "Edit file",
        Action::ApplyPatch { .. } => "Apply patch",
        Action::WriteFile { .. } => "Write file",
        _ => "Action",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder::terminal::ui::theme::Theme;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn key_interpreter_maps_single_keystrokes_and_enforces_offered_options() {
        assert_eq!(
            interpret_key(key(KeyCode::Char('y')), true, true),
            Some(KeyAction::Allow)
        );
        assert_eq!(
            interpret_key(key(KeyCode::Char('Y')), false, false),
            Some(KeyAction::Allow)
        );
        assert_eq!(
            interpret_key(key(KeyCode::Char('a')), true, false),
            Some(KeyAction::Always)
        );
        // Shell actions do not offer Always.
        assert_eq!(interpret_key(key(KeyCode::Char('a')), false, true), None);
        assert_eq!(
            interpret_key(key(KeyCode::Char('p')), false, true),
            Some(KeyAction::Prefix)
        );
        assert_eq!(interpret_key(key(KeyCode::Char('p')), true, false), None);
        assert_eq!(
            interpret_key(key(KeyCode::Char('n')), true, true),
            Some(KeyAction::Deny)
        );
        assert_eq!(
            interpret_key(key(KeyCode::Esc), true, true),
            Some(KeyAction::Deny)
        );
        assert_eq!(
            interpret_key(key(KeyCode::Enter), true, true),
            Some(KeyAction::Deny)
        );
        assert_eq!(
            interpret_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                true,
                true
            ),
            Some(KeyAction::Deny)
        );
        assert_eq!(
            interpret_key(key(KeyCode::Char('r')), true, true),
            Some(KeyAction::DenyWithFeedback)
        );
        // Unrelated keys are ignored instead of accidentally approving/denying.
        assert_eq!(interpret_key(key(KeyCode::Char('x')), true, true), None);
        assert_eq!(interpret_key(key(KeyCode::Up), true, true), None);
    }

    #[test]
    fn approval_card_renders_colored_diff_for_edits_and_prefix_for_shell() {
        let edit = Action::EditFile {
            path: "src/lib.rs".into(),
            old: "let old = 1;".into(),
            new: "let new = 2;".into(),
            replace_all: None,
            start_anchor: Some("10:ab".into()),
            end_anchor: None,
        };
        let card = render_approval_card(&edit, None, 80, Theme::dark_truecolor(), true);
        let plain = console::strip_ansi_codes(&card);
        assert!(plain.contains("Approval required"), "{plain}");
        assert!(plain.contains("Edit file  src/lib.rs  +1 -1"), "{plain}");
        assert!(plain.contains("10    │ - let old = 1;"), "{plain}");
        assert!(plain.contains("   10 │ + let new = 2;"), "{plain}");
        assert!(plain.contains("[y] Allow"), "{plain}");
        assert!(plain.contains("[a] Always (edit_file)"), "{plain}");
        assert!(plain.contains("[r] Deny w/ feedback"), "{plain}");

        let shell = Action::Shell {
            command: "cargo test --workspace".into(),
            timeout_secs: None,
        };
        let grant = ShellGrant::Prefix("cargo test".into());
        let shell_card = render_approval_card(&shell, Some(&grant), 80, Theme::dark_256(), false);
        assert!(!shell_card.contains("[a] Always"), "{shell_card}");
        assert!(
            shell_card.contains("[p] Prefix (`cargo test` with any arguments)"),
            "{shell_card}"
        );
    }
}
