//! The terminal side of the shared permission policy: a framed approval card
//! that shows the whole action, and the answer typed below it. The policy
//! itself lives in [`builder_app::agent::permissions`].

use builder::terminal::{
    input::layout,
    ui::{
        self, diff,
        effects::EffectManager,
        theme,
        viewport::{Buffer, CellColor, Rect, Style},
    },
};
use builder_app::agent::{Approval, ApprovalMode};
use builder_tools::Action;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io::{self, IsTerminal, Write};
use std::time::Duration;

pub(crate) use builder_app::agent::permissions::PermissionPolicy;
use builder_app::agent::permissions::{ApprovalChoice, ShellGrant, parse_approval_choice};

/// What came with a refusal.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// Why, in the user's words, for the model.
    pub feedback: Option<String>,
    /// The user pressed Ctrl+C: the whole turn stops, not just this call.
    pub pause: bool,
}

/// Ask on the terminal.
pub(crate) trait TerminalPolicy {
    /// Ask with hunk-level diff approval support when multiple hunks exist.
    fn ask_interactive_approval(
        &mut self,
        approval: &Approval<'_>,
        plain: bool,
        refusal: &mut Refusal,
    ) -> bool;
    /// Authorize with hunk-level diff approval support when multiple hunks exist.
    fn authorize_interactive_approval(
        &mut self,
        mode: ApprovalMode,
        approval: &Approval<'_>,
        plain: bool,
        refusal: &mut Refusal,
    ) -> bool;
}

impl TerminalPolicy for PermissionPolicy {
    fn ask_interactive_approval(
        &mut self,
        approval: &Approval<'_>,
        plain: bool,
        refusal: &mut Refusal,
    ) -> bool {
        self.ask_with(approval.action, |a, g| {
            prompt_approval_with_hunks(approval, a, g, plain, refusal)
        })
    }
    fn authorize_interactive_approval(
        &mut self,
        mode: ApprovalMode,
        approval: &Approval<'_>,
        plain: bool,
        refusal: &mut Refusal,
    ) -> bool {
        self.authorize_with(mode, approval.action, |a, g| {
            prompt_approval_with_hunks(approval, a, g, plain, refusal)
        })
    }
}

/// What the user may answer at a card, besides yes and no.
#[derive(Clone, Copy, Debug, Default)]
struct Offered {
    always: bool,
    prefix: bool,
    feedback: bool,
}

/// What the user answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Choice(ApprovalChoice),
    DenyWithFeedback,
    Pause,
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

fn prompt_approval_with_hunks(
    approval: &Approval<'_>,
    action: &Action,
    grant: Option<&ShellGrant>,
    plain: bool,
    refusal: &mut Refusal,
) -> ApprovalChoice {
    if !io::stdin().is_terminal() {
        return ApprovalChoice::No;
    }
    if !plain {
        let hunks = diff::split_action_hunks(action);
        if hunks.len() >= 2 {
            return prompt_hunk_navigator(approval, action, hunks, grant, refusal);
        }
    }
    prompt_terminal(action, grant, plain, refusal)
}

fn prompt_terminal(
    action: &Action,
    grant: Option<&ShellGrant>,
    plain: bool,
    refusal: &mut Refusal,
) -> ApprovalChoice {
    if !io::stdin().is_terminal() {
        return ApprovalChoice::No;
    }
    let card = render_approval_card_with_options(
        action,
        grant,
        card_width(),
        theme::current(),
        console::colors_enabled(),
        theme::supports_hyperlinks(),
        !plain && console::colors_enabled(),
    );
    eprint!("\n{card}");
    let offered = Offered {
        always: offers_always(action),
        prefix: grant.is_some(),
        feedback: true,
    };
    settle(read_decision(offered, plain), grant, plain, refusal)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HunkDecision {
    Continue,
    ConfirmSelected,
    AcceptAll,
    Deny,
    DenyWithFeedback,
    Pause,
}

struct HunkNavigator {
    hunks: Vec<diff::DiffHunk>,
    selected: usize,
}

impl HunkNavigator {
    fn new(hunks: Vec<diff::DiffHunk>) -> Self {
        Self { hunks, selected: 0 }
    }

    fn handle_key(&mut self, key: KeyEvent) -> HunkDecision {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C'))
        {
            return HunkDecision::Pause;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                HunkDecision::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected + 1 < self.hunks.len() {
                    self.selected += 1;
                }
                HunkDecision::Continue
            }
            KeyCode::Char(' ' | 'y') => {
                if let Some(hunk) = self.hunks.get_mut(self.selected) {
                    hunk.accepted = !hunk.accepted;
                }
                HunkDecision::Continue
            }
            KeyCode::Char('a') => {
                for hunk in &mut self.hunks {
                    hunk.accepted = true;
                }
                HunkDecision::AcceptAll
            }
            KeyCode::Enter => HunkDecision::ConfirmSelected,
            KeyCode::Char('n') | KeyCode::Esc => HunkDecision::Deny,
            KeyCode::Char('r') => HunkDecision::DenyWithFeedback,
            _ => HunkDecision::Continue,
        }
    }

    fn accepted_flags(&self) -> Vec<bool> {
        self.hunks.iter().map(|h| h.accepted).collect()
    }

    fn render_status_line(&self, active_theme: theme::Theme, styled: bool) -> String {
        let total = self.hunks.len();
        let accepted_count = self.hunks.iter().filter(|h| h.accepted).count();
        let current = &self.hunks[self.selected];
        let mark = if current.accepted { "✓" } else { "✕" };
        let summary = format!(
            "Hunk {}/{total} [{mark}] ({accepted_count}/{total} selected) · {}",
            self.selected + 1,
            current.header
        );
        let hints = "↑↓/jk nav · Space/y toggle · a all · Enter confirm · n/Esc deny · r reason";
        format!(
            "  {}\r\n\x1b[2K  {}",
            active_theme.accent_styled(&summary, styled),
            active_theme.muted_styled(hints, styled)
        )
    }
}

fn prompt_hunk_navigator(
    approval: &Approval<'_>,
    action: &Action,
    hunks: Vec<diff::DiffHunk>,
    grant: Option<&ShellGrant>,
    refusal: &mut Refusal,
) -> ApprovalChoice {
    let active_theme = theme::current();
    let styled = console::colors_enabled();
    let card = render_approval_card_with_options(
        action,
        grant,
        card_width(),
        active_theme,
        styled,
        theme::supports_hyperlinks(),
        styled,
    );
    eprint!("\n{card}");

    let mut nav = HunkNavigator::new(hunks);
    let decision = match RawModeGuard::enter() {
        Ok(_raw) => {
            while event::poll(Duration::ZERO).unwrap_or(false) {
                let _ = event::read();
            }
            loop {
                eprint!("\r\x1b[2K{}", nav.render_status_line(active_theme, styled));
                let _ = io::stderr().flush();
                match event::read() {
                    Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                        let d = nav.handle_key(key);
                        if d != HunkDecision::Continue {
                            eprint!("\r\n");
                            break d;
                        }
                        // Move up 1 line to overwrite the 2-line hunk status cleanly.
                        eprint!("\x1b[1A");
                    }
                    Ok(_) => {}
                    Err(_) => break HunkDecision::Deny,
                }
            }
        }
        Err(_) => return prompt_terminal(action, grant, false, refusal),
    };

    let answer = match decision {
        HunkDecision::AcceptAll => {
            if offers_always(action) {
                Answer::Choice(ApprovalChoice::Always)
            } else {
                Answer::Choice(ApprovalChoice::Yes)
            }
        }
        HunkDecision::ConfirmSelected => {
            let flags = nav.accepted_flags();
            if flags.iter().all(|&f| f) {
                Answer::Choice(ApprovalChoice::Yes)
            } else if !flags.iter().any(|&f| f) {
                Answer::Choice(ApprovalChoice::No)
            } else if let Some(partial) = diff::apply_accepted_hunks(action, &flags) {
                approval.override_action(partial);
                Answer::Choice(ApprovalChoice::Yes)
            } else {
                Answer::Choice(ApprovalChoice::No)
            }
        }
        HunkDecision::Deny | HunkDecision::Continue => Answer::Choice(ApprovalChoice::No),
        HunkDecision::DenyWithFeedback => Answer::DenyWithFeedback,
        HunkDecision::Pause => Answer::Pause,
    };
    settle(answer, grant, false, refusal)
}

/// Prompt the user for a permission request raised by a running subagent,
/// naming the subagent clearly in the main session.
pub(crate) fn prompt_subagent_approval(
    req: &builder_app::agent::SubagentApprovalRequest,
    plain: bool,
    refusal: &mut Refusal,
) -> bool {
    if !io::stdin().is_terminal() {
        return false;
    }
    let card = render_subagent_card(
        req,
        card_width(),
        theme::current(),
        console::colors_enabled(),
    );
    eprint!("\n{card}");
    let answer = read_decision(Offered::default(), plain);
    settle(answer, None, plain, refusal) == ApprovalChoice::Yes
}

/// A shell command is approved one at a time, or by its prefix.
fn offers_always(action: &Action) -> bool {
    !matches!(action, Action::Shell { .. } | Action::ShellBg { .. })
}

fn read_decision(offered: Offered, plain: bool) -> Answer {
    let prompt = "Type a letter, then Enter [n]:";
    loop {
        match read_answer(prompt, plain) {
            Line::Text(text) => match parse_answer(&text, offered) {
                Some(answer) => return answer,
                // Likely the end of something typed before the card came up.
                None if !plain => eprintln!(
                    "  {}",
                    theme::muted(&format!(
                        "`{}` is not one of the choices",
                        ui::reveal(&text)
                    ))
                ),
                None => return Answer::Choice(ApprovalChoice::No),
            },
            Line::Cancelled => return Answer::Choice(ApprovalChoice::No),
            Line::Interrupted => return Answer::Pause,
        }
    }
}

/// `None` when `text` is not an answer that was offered.
fn parse_answer(text: &str, offered: Offered) -> Option<Answer> {
    let word = text.trim().to_ascii_lowercase();
    match word.as_str() {
        "" | "n" | "no" => Some(Answer::Choice(ApprovalChoice::No)),
        "r" | "reason" | "feedback" if offered.feedback => Some(Answer::DenyWithFeedback),
        _ => match parse_approval_choice(&word, offered.always, offered.prefix) {
            ApprovalChoice::No => None,
            choice => Some(Answer::Choice(choice)),
        },
    }
}

/// Say what was decided, and ask for the reason of a refusal that has one.
fn settle(
    answer: Answer,
    grant: Option<&ShellGrant>,
    plain: bool,
    refusal: &mut Refusal,
) -> ApprovalChoice {
    let choice = match answer {
        Answer::Choice(choice) => choice,
        Answer::DenyWithFeedback => {
            match read_answer("What should it do instead? (Enter to skip):", plain) {
                Line::Text(text) => {
                    let text = text.trim();
                    refusal.feedback = (!text.is_empty()).then(|| text.to_owned());
                }
                Line::Cancelled => {}
                Line::Interrupted => refusal.pause = true,
            }
            ApprovalChoice::No
        }
        Answer::Pause => {
            refusal.pause = true;
            ApprovalChoice::No
        }
    };
    let said = match choice {
        ApprovalChoice::Yes => theme::success("✓ Allowed"),
        ApprovalChoice::Always => theme::success("✓ Allowed for this session"),
        ApprovalChoice::Prefix => theme::success(&grant.map_or_else(
            || "✓ Allowed prefix".to_owned(),
            |g| format!("✓ Allowed prefix ({})", ui::reveal(&g.label())),
        )),
        ApprovalChoice::No if refusal.feedback.is_some() => {
            theme::danger("✗ Denied · your reason goes to the model")
        }
        ApprovalChoice::No => theme::danger("✗ Denied"),
    };
    eprintln!("  {said}");
    choice
}

/// A line typed at a prompt.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Line {
    Text(String),
    /// Esc, Ctrl+D or the end of the input.
    Cancelled,
    /// Ctrl+C.
    Interrupted,
}

/// Read one line below `prompt`, which nothing typed earlier can answer.
pub(super) fn read_answer(prompt: &str, plain: bool) -> Line {
    // In `--plain` (or `TERM=dumb`) mode the REPL reads lines via buffered
    // `io::stdin()`, so stay in cooked mode rather than switching to raw fd 0
    // (which would bypass bytes already buffered by `StdinLock`).
    if !plain && let Ok(line) = read_answer_raw(prompt) {
        return line;
    }
    eprint!("  {} ", theme::muted(prompt));
    let _ = io::stderr().flush();
    let mut text = String::new();
    match io::stdin().read_line(&mut text) {
        Ok(read) if read > 0 => Line::Text(text),
        _ => Line::Cancelled,
    }
}

fn read_answer_raw(prompt: &str) -> io::Result<Line> {
    let _raw = RawModeGuard::enter()?;
    // Whatever was typed before the question was on screen does not answer it.
    while event::poll(Duration::ZERO)? {
        event::read()?;
    }
    let mut typed = String::new();
    let line = loop {
        draw_answer(prompt, &typed);
        if let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
            && let Some(line) = press(&mut typed, key)
        {
            break line;
        }
    };
    eprint!("\r\n");
    Ok(line)
}

/// Edit the line by one key; the line once the key ends it.
fn press(typed: &mut String, key: KeyEvent) -> Option<Line> {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('c' | 'C') => Some(Line::Interrupted),
            KeyCode::Char('d' | 'D') => Some(Line::Cancelled),
            KeyCode::Char('u' | 'U') => {
                typed.clear();
                None
            }
            _ => None,
        };
    }
    match key.code {
        KeyCode::Enter => return Some(Line::Text(std::mem::take(typed))),
        KeyCode::Esc => return Some(Line::Cancelled),
        KeyCode::Backspace => {
            typed.pop();
        }
        KeyCode::Char(c) => typed.push(c),
        _ => {}
    }
    None
}

fn draw_answer(prompt: &str, typed: &str) {
    let width = console::Term::stderr().size().1 as usize;
    let room = width.saturating_sub(prompt.chars().count() + 5).max(1);
    // One row: the end of a longer line is what is being typed.
    let shown = ui::reveal(typed).replace('\t', " ");
    let mut from = 0;
    while ui::stream::cells(&shown[from..]) > room {
        from += shown[from..].chars().next().map_or(1, char::len_utf8);
    }
    eprint!("\r\x1b[2K  {} {}", theme::muted(prompt), &shown[from..]);
    let _ = io::stderr().flush();
}

#[cfg(test)]
fn render_approval_card(
    action: &Action,
    grant: Option<&ShellGrant>,
    width: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    render_approval_card_with_options(action, grant, width, active_theme, styled, false, false)
}

fn render_approval_card_with_options(
    action: &Action,
    grant: Option<&ShellGrant>,
    width: usize,
    active_theme: theme::Theme,
    styled: bool,
    hyperlinks: bool,
    effects_enabled: bool,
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
    let diff_width = inner.saturating_sub(3);
    let diff_opts =
        diff::DiffOptions::with_theme(diff_width, active_theme, styled).with_hyperlinks(hyperlinks);

    if let Some(rendered) = diff::render_action(action, &diff_opts) {
        let target_raw = action.target_path().map(ui::reveal).unwrap_or_default();
        let target = ui::file_hyperlink(None, &target_raw, None, styled, hyperlinks);
        let badge =
            diff::format_delta_badge(rendered.added, rendered.removed, active_theme, styled);
        let verb = action_verb(action);
        out.push_str(&format!(
            "  {gutter}  {}  {}  {badge}\n",
            active_theme.title_styled(verb, styled),
            active_theme.bold_styled(&target, styled)
        ));
        let lines = if effects_enabled && styled && !rendered.lines.is_empty() {
            apply_diff_sweep_to_lines(&rendered.lines, diff_width, active_theme)
        } else {
            rendered.lines
        };
        for line in lines {
            out.push_str(&format!("  {gutter}  {line}\n"));
        }
    } else {
        let description = ui::reveal(&action.description());
        for (idx, line) in body_lines(&description, inner).enumerate() {
            let painted = if idx == 0 {
                active_theme.title_styled(&line, styled)
            } else {
                active_theme.code_styled(&line, styled)
            };
            out.push_str(&format!("  {gutter}  {painted}\n"));
        }
    }

    // Bottom border + wrapped choices
    append_hint_footer(
        &mut out,
        &HintOptions {
            allow_always: offers_always(action),
            allow_feedback: true,
            tool_name: action.tool_name(),
            grant,
            inner,
            active_theme,
            styled,
        },
    );
    out
}

/// All of `text`: what is approved is what runs, so none of it is left out.
fn body_lines(text: &str, inner: usize) -> impl Iterator<Item = String> + '_ {
    let width = inner.saturating_sub(4).max(16);
    text.split('\n')
        .flat_map(move |line| layout::wrap(line, width))
}

fn render_subagent_card(
    req: &builder_app::agent::SubagentApprovalRequest,
    width: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    let inner = width.saturating_sub(4).max(24);
    let mut out = String::new();
    let sub_name = ui::reveal(&req.subagent_description).replace('\n', " ");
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
    if let Some(reason) = &req.ask_reason {
        let reason = ui::reveal(&format!("Asking because {reason}."));
        for line in body_lines(&reason, inner) {
            out.push_str(&format!(
                "  {gutter}  {}\n",
                active_theme.muted_styled(&line, styled)
            ));
        }
    }
    for line in body_lines(&ui::reveal(&req.description), inner) {
        out.push_str(&format!("  {gutter}  {line}\n"));
    }
    append_hint_footer(
        &mut out,
        &HintOptions {
            allow_always: false,
            allow_feedback: false,
            tool_name: "",
            grant: None,
            inner,
            active_theme,
            styled,
        },
    );
    out
}

struct HintOptions<'a> {
    allow_always: bool,
    allow_feedback: bool,
    tool_name: &'a str,
    grant: Option<&'a ShellGrant>,
    inner: usize,
    active_theme: theme::Theme,
    styled: bool,
}

fn append_hint_footer(out: &mut String, opts: &HintOptions<'_>) {
    let hint_budget = opts.inner.saturating_sub(3).max(16);
    let mut items: Vec<String> = vec![format!(
        "{} Allow",
        opts.active_theme.success_styled("[y]", opts.styled)
    )];
    if opts.allow_always {
        let label = format!("Always ({})", ui::reveal(opts.tool_name));
        let clipped = layout::ellipsize(&label, hint_budget.saturating_sub(4).max(8));
        items.push(format!(
            "{} {clipped}",
            opts.active_theme.accent_styled("[a]", opts.styled)
        ));
    }
    if let Some(grant) = opts.grant {
        let label = format!("Prefix ({})", ui::reveal(&grant.label()));
        let clipped = layout::ellipsize(&label, hint_budget.saturating_sub(4).max(8));
        items.push(format!(
            "{} {clipped}",
            opts.active_theme.accent_styled("[p]", opts.styled)
        ));
    }
    items.push(format!(
        "{} Deny",
        opts.active_theme.danger_styled("[n]", opts.styled)
    ));
    if opts.allow_feedback {
        items.push(format!(
            "{} Deny and say why",
            opts.active_theme.warning_styled("[r]", opts.styled)
        ));
    }

    let sep = opts.active_theme.muted_styled(" · ", opts.styled);
    let sep_cells = 3;
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_cells = 0usize;

    for item in items {
        let item_cells = ui::stream::cells(&item);
        if !current.is_empty() && current_cells + sep_cells + item_cells > hint_budget {
            lines.push(std::mem::take(&mut current));
            current_cells = 0;
        }
        if !current.is_empty() {
            current.push_str(&sep);
            current_cells += sep_cells;
        }
        current.push_str(&item);
        current_cells += item_cells;
    }
    if !current.is_empty() {
        lines.push(current);
    }

    let last = lines.len().saturating_sub(1);
    for (idx, line) in lines.into_iter().enumerate() {
        let lead = if idx == last {
            opts.active_theme.border_styled("╰─", opts.styled)
        } else {
            opts.active_theme.border_styled("│ ", opts.styled)
        };
        out.push_str(&format!("  {lead} {line}\n"));
    }
}

fn apply_diff_sweep_to_lines(
    lines: &[String],
    width: usize,
    active_theme: theme::Theme,
) -> Vec<String> {
    let h = lines.len().min(u16::MAX as usize) as u16;
    let w = width.clamp(1, u16::MAX as usize) as u16;
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    let add_fg = CellColor::from_theme_color(active_theme.palette.diff_add_fg, active_theme.depth);
    let del_fg = CellColor::from_theme_color(active_theme.palette.diff_del_fg, active_theme.depth);
    let hunk_fg = CellColor::from_theme_color(active_theme.palette.diff_hunk, active_theme.depth);
    let muted_fg = CellColor::from_theme_color(active_theme.palette.muted, active_theme.depth);

    for (idx, line) in lines.iter().take(usize::from(h)).enumerate() {
        let plain = console::strip_ansi_codes(line);
        let style = if plain.contains("│ + ") {
            Style::default().fg(add_fg)
        } else if plain.contains("│ - ") {
            Style::default().fg(del_fg)
        } else if plain.starts_with("@@") {
            Style::default().fg(hunk_fg)
        } else {
            Style::default().fg(muted_fg)
        };
        buf.set_string(0, idx as u16, &plain, style);
    }

    let mut fx = EffectManager::new(true);
    fx.trigger_diff_sweep(area);
    fx.tick_and_render(Duration::from_millis(120), &mut buf);
    buf.to_ansi_lines(true)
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

    #[test]
    fn only_a_whole_answer_that_was_offered_counts() {
        let all = Offered {
            always: true,
            prefix: true,
            feedback: true,
        };
        let choice = |choice| Some(Answer::Choice(choice));
        for (text, offered, expected) in [
            ("y", all, choice(ApprovalChoice::Yes)),
            (" YES ", Offered::default(), choice(ApprovalChoice::Yes)),
            ("a", all, choice(ApprovalChoice::Always)),
            ("p", all, choice(ApprovalChoice::Prefix)),
            ("r", all, Some(Answer::DenyWithFeedback)),
            ("n", all, choice(ApprovalChoice::No)),
            ("", all, choice(ApprovalChoice::No)),
            ("a", Offered::default(), None),
            ("p", Offered::default(), None),
            ("r", Offered::default(), None),
            ("okay", all, None),
            ("y please", all, None),
        ] {
            assert_eq!(parse_answer(text, offered), expected, "{text:?}");
        }
    }

    #[test]
    fn a_key_only_answers_once_enter_ends_the_line() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut typed = String::new();
        assert_eq!(press(&mut typed, key(KeyCode::Char('x'))), None);
        assert_eq!(press(&mut typed, key(KeyCode::Backspace)), None);
        assert_eq!(press(&mut typed, key(KeyCode::Char('y'))), None);
        assert_eq!(press(&mut typed, key(KeyCode::Up)), None);
        assert_eq!(
            press(&mut typed, key(KeyCode::Enter)),
            Some(Line::Text("y".into()))
        );
        assert_eq!(press(&mut typed, key(KeyCode::Esc)), Some(Line::Cancelled));
        assert_eq!(
            press(
                &mut typed,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
            ),
            Some(Line::Interrupted)
        );
    }

    #[test]
    fn a_card_shows_the_whole_command_and_hides_no_part_of_it() {
        let long = format!("echo {}", "word ".repeat(200));
        let mut lines: Vec<String> = (1..=60).map(|n| format!("echo line-{n}")).collect();
        lines.push(long.clone());
        lines.push("echo ok\r\x1b]0;rm -rf ~\x07 # \u{202e}txt".into());
        let shell = Action::Shell {
            command: lines.join("\n"),
            timeout_secs: None,
        };
        let card = render_approval_card(&shell, None, 60, Theme::dark_256(), false);
        for n in 1..=60 {
            assert!(card.contains(&format!("echo line-{n}")), "line {n}: {card}");
        }
        assert_eq!(card.matches("word").count(), 200);
        assert!(card.contains("rm -rf ~"), "{card}");
        assert!(card.contains("␍␛]0;"), "{card}");
        assert!(card.contains("<U+202E>txt"), "{card}");
        assert!(!card.contains(['\r', '\x1b', '\u{202e}']), "{card:?}");
    }

    #[test]
    fn approval_card_renders_colored_diff_for_edits_and_prefix_for_shell() {
        let edit = Action::EditFile {
            path: "src/lib.rs".into(),
            old: "let old = 1;".into(),
            new: "let new = 2;".into(),
            replace_all: None,
            start_anchor: Some("10:ab12".into()),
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
        assert!(plain.contains("[r] Deny and say why"), "{plain}");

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

        // Narrow terminal wraps key hints across footer lines without overflowing.
        let narrow = render_approval_card(&shell, Some(&grant), 44, Theme::dark_256(), false);
        for line in narrow.lines() {
            assert!(
                ui::stream::cells(line) <= 44,
                "hint line overflowed 44 cols ({} cells): {line:?}",
                ui::stream::cells(line)
            );
        }
        assert!(narrow.contains("[r] Deny and say why"), "{narrow}");
    }

    #[test]
    fn hunk_navigator_toggles_hunks_and_approval_card_supports_osc8_links() {
        let old = (1..=15)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = old
            .replace("line 2", "LINE 2")
            .replace("line 14", "LINE 14");
        let action = Action::EditFile {
            path: "src/lib.rs".into(),
            old,
            new,
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        };
        let hunks = diff::split_action_hunks(&action);
        assert_eq!(hunks.len(), 2);

        let mut nav = HunkNavigator::new(hunks);
        assert_eq!(nav.accepted_flags(), vec![true, true]);
        assert_eq!(
            nav.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            HunkDecision::Continue
        );
        assert_eq!(nav.selected, 1);
        assert_eq!(
            nav.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            HunkDecision::Continue
        );
        assert_eq!(nav.accepted_flags(), vec![true, false]);
        assert_eq!(
            nav.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            HunkDecision::ConfirmSelected
        );

        let partial = diff::apply_accepted_hunks(&action, &nav.accepted_flags()).unwrap();
        let approval = Approval::new(&action, None);
        approval.override_action(partial);
        assert!(approval.action.target_path() == Some("src/lib.rs"));

        let linked_card = render_approval_card_with_options(
            &action,
            None,
            80,
            Theme::dark_truecolor(),
            true,
            true,
            false,
        );
        assert!(linked_card.contains("\x1b]8;;file://"), "{linked_card:?}");

        let fx_card = render_approval_card_with_options(
            &action,
            None,
            80,
            Theme::dark_truecolor(),
            true,
            false,
            true,
        );
        // EffectManager diff sweep paints RGB background tint on diff cells.
        assert!(fx_card.contains("48;2;"), "{fx_card:?}");
    }
}
