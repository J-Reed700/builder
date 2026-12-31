//! The terminal side of the shared permission policy: a framed approval card
//! that shows the whole action, and the answer typed below it. The policy
//! itself lives in [`builder_app::agent::permissions`].

use builder::terminal::{
    input::layout,
    tui::{self, events, state::ApprovalModalState},
    ui::{self, diff, theme},
};
use builder_app::agent::{Approval, ApprovalMode};
use builder_tools::Action;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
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
        self.ask_with(approval.action, |_, grant| {
            prompt_terminal(approval, grant, plain, refusal)
        })
    }
    fn authorize_interactive_approval(
        &mut self,
        mode: ApprovalMode,
        approval: &Approval<'_>,
        plain: bool,
        refusal: &mut Refusal,
    ) -> bool {
        self.authorize_with(mode, approval.action, |_, grant| {
            prompt_terminal(approval, grant, plain, refusal)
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

/// Ask about `approval`; an edit of more than one hunk can be allowed in part.
fn prompt_terminal(
    approval: &Approval<'_>,
    grant: Option<&ShellGrant>,
    plain: bool,
    refusal: &mut Refusal,
) -> ApprovalChoice {
    if !io::stdin().is_terminal() {
        return ApprovalChoice::No;
    }
    let action = approval.action;
    let offered = Offered {
        always: offers_always(action),
        prefix: grant.is_some(),
        feedback: true,
    };
    let mut picker = if plain {
        None
    } else {
        HunkPicker::new(diff::split_action_hunks(action))
    };

    if !plain && tui::is_active() {
        let answer = prompt_tui_modal(action, grant, offered, picker.as_mut());
        if let (Some(picker), Answer::Choice(choice)) = (picker, answer)
            && choice != ApprovalChoice::No
            && !picker.narrow(approval)
        {
            return settle_tui(Answer::Choice(ApprovalChoice::No), grant, refusal);
        }
        return settle_tui(answer, grant, refusal);
    }

    let card = render_approval_card(
        action,
        grant,
        card_width(),
        theme::current(),
        console::colors_enabled(),
        theme::supports_hyperlinks(),
    );
    eprint!("\n{card}");
    let mut answer = read_decision(offered, plain, picker.as_mut());
    if let (Some(picker), Answer::Choice(choice)) = (picker, answer)
        && choice != ApprovalChoice::No
        && !picker.narrow(approval)
    {
        answer = Answer::Choice(ApprovalChoice::No);
    }
    settle(answer, grant, plain, refusal)
}

/// Which hunks of an edit an approval lets through. Only the arrow keys and
/// Space choose them. The answer is typed below, as at every card, so no
/// single key approves anything.
struct HunkPicker {
    hunks: Vec<diff::DiffHunk>,
    selected: usize,
}

impl HunkPicker {
    /// `None` when there is nothing to choose between.
    fn new(hunks: Vec<diff::DiffHunk>) -> Option<Self> {
        (hunks.len() > 1).then_some(Self { hunks, selected: 0 })
    }

    /// Whether `key` chose a hunk, and is no part of the answer.
    fn press(&mut self, typed: &str, key: KeyEvent) -> bool {
        if !typed.is_empty() || !key.modifiers.is_empty() {
            return false;
        }
        match key.code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.hunks.len() - 1),
            KeyCode::Char(' ') => {
                let hunk = &mut self.hunks[self.selected];
                hunk.accepted = !hunk.accepted;
            }
            _ => return false,
        }
        true
    }

    /// Leave out of `approval` the hunks that were switched off. False when
    /// that leaves nothing.
    fn narrow(&self, approval: &Approval<'_>) -> bool {
        let accepted: Vec<bool> = self.hunks.iter().map(|hunk| hunk.accepted).collect();
        if accepted.iter().all(|&kept| kept) {
            return true;
        }
        let Some(partial) = diff::apply_accepted_hunks(approval.action, &accepted) else {
            return false;
        };
        approval.override_action(partial);
        true
    }

    /// One row of at most `width` cells.
    fn status_line(&self, width: usize) -> String {
        let hunk = &self.hunks[self.selected];
        let total = self.hunks.len();
        let kept = self.hunks.iter().filter(|hunk| hunk.accepted).count();
        let line = format!(
            "Hunk {}/{total} {} · {kept} of {total} go in · ↑↓ choose · Space on/off · {}",
            self.selected + 1,
            if hunk.accepted { "✓" } else { "✕" },
            ui::reveal(&hunk.header).replace('\t', " "),
        );
        layout::ellipsize(&line, width)
    }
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
    if !plain && tui::is_active() {
        let sub_name = ui::reveal(&req.subagent_description).replace('\n', " ");
        let mut text = ui::reveal(&req.description);
        if let Some(reason) = &req.ask_reason {
            text = format!(
                "{}\n{text}",
                ui::reveal(&format!("Asking because {reason}."))
            );
        }
        let answer = run_approval_modal(
            format!("Subagent approval · {sub_name}"),
            &|inner| (None, body_lines(&text, inner).collect()),
            &|inner| modal_choices(Offered::default(), "", None, inner),
            Offered::default(),
            None,
        );
        return settle_tui(answer, None, refusal) == ApprovalChoice::Yes;
    }
    let card = render_subagent_card(
        req,
        card_width(),
        theme::current(),
        console::colors_enabled(),
    );
    eprint!("\n{card}");
    let answer = read_decision(Offered::default(), plain, None);
    settle(answer, None, plain, refusal) == ApprovalChoice::Yes
}

fn prompt_tui_modal(
    action: &Action,
    grant: Option<&ShellGrant>,
    offered: Offered,
    picker: Option<&mut HunkPicker>,
) -> Answer {
    let content = |inner: usize| {
        let active_theme = theme::current();
        let options = diff::DiffOptions::with_theme(
            inner.saturating_sub(4),
            active_theme,
            console::colors_enabled(),
        );
        let Some(rendered) = diff::render_action(action, &options) else {
            let description = ui::reveal(&action.description());
            return (None, body_lines(&description, inner).collect());
        };
        let target = action.target_path().map(ui::reveal).unwrap_or_default();
        let badge = diff::format_delta_badge(rendered.added, rendered.removed, active_theme, false);
        let subtitle = format!("{}  {target}  {badge}", action_verb(action));
        (Some(subtitle), rendered.lines)
    };
    run_approval_modal(
        "Approval required".to_owned(),
        &content,
        &|inner| modal_choices(offered, action.tool_name(), grant, inner),
        offered,
        picker,
    )
}

/// The answers on offer, on as many rows of `inner` cells as they take.
fn modal_choices(
    offered: Offered,
    tool_name: &str,
    grant: Option<&ShellGrant>,
    inner: usize,
) -> Vec<String> {
    let active_theme = theme::current();
    let styled = console::colors_enabled();
    let mut choices = vec![(
        active_theme.success_styled("[y]", styled),
        "Allow".to_owned(),
    )];
    if offered.always {
        choices.push((
            active_theme.accent_styled("[a]", styled),
            format!("Always ({})", ui::reveal(tool_name)),
        ));
    }
    if let Some(grant) = grant {
        choices.push((
            active_theme.accent_styled("[p]", styled),
            format!(
                "Prefix ({})",
                ui::reveal(&grant.label()).replace('\n', " ⏎ ")
            ),
        ));
    }
    choices.push((active_theme.danger_styled("[n]", styled), "Deny".to_owned()));
    if offered.feedback {
        choices.push((
            active_theme.warning_styled("[r]", styled),
            "Deny and say why".to_owned(),
        ));
    }

    let room = inner.saturating_sub(2);
    let separator = active_theme.muted_styled(" · ", styled);
    let mut rows: Vec<String> = Vec::new();
    let mut used = 0;
    for (key, label) in choices {
        let label = layout::ellipsize(&label, room.saturating_sub(4));
        let cells = 4 + console::measure_text_width(&label);
        match rows.last_mut() {
            Some(row) if used + 3 + cells <= room => {
                row.push_str(&format!("{separator}{key} {label}"));
                used += 3 + cells;
            }
            _ => {
                rows.push(format!("{key} {label}"));
                used = cells;
            }
        }
    }
    rows
}

/// Ask in a dialog. `content` gives the subtitle and the whole body, and
/// `choices` the answers, for a number of cells.
fn run_approval_modal(
    title: String,
    content: &dyn Fn(usize) -> (Option<String>, Vec<String>),
    choices: &dyn Fn(usize) -> Vec<String>,
    offered: Offered,
    mut picker: Option<&mut HunkPicker>,
) -> Answer {
    events::discard_waiting();
    let mut modal = ApprovalModalState {
        title,
        subtitle: None,
        body_lines: Arc::default(),
        scroll: 0,
        choices: Vec::new(),
        hunk_status: None,
        prompt: "Type a letter, then Enter [n]:".to_owned(),
        typed: String::new(),
        error_note: None,
    };
    let mut drawn_for = None;
    let answer = loop {
        let screen = tui::terminal_size();
        let inner = ApprovalModalState::inner_width(screen.0);
        if drawn_for != Some(inner) {
            let (subtitle, body) = content(inner);
            modal.subtitle = subtitle;
            modal.body_lines = Arc::new(body);
            modal.choices = choices(inner);
            drawn_for = Some(inner);
        }
        modal.hunk_status = picker
            .as_ref()
            .map(|picker| picker.status_line(inner.saturating_sub(2)));
        modal.scroll = modal.scroll.min(modal.max_scroll(screen));
        let event = match next_for_modal(|| tui::set_approval_modal(Some(modal.clone()))) {
            Ok(event) => event,
            Err(_) => break Answer::Choice(ApprovalChoice::No),
        };
        if let Some(lines) = events::scrolls(&event) {
            modal.scroll = modal.scroll.saturating_add_signed(lines);
            continue;
        }
        let Event::Key(key) = event else { continue };
        modal.error_note = None;
        if picker
            .as_mut()
            .is_some_and(|picker| picker.press(&modal.typed, key))
        {
            continue;
        }
        match key.code {
            KeyCode::Up => modal.scroll = modal.scroll.saturating_sub(1),
            KeyCode::Down => modal.scroll += 1,
            _ => {}
        }
        match press(&mut modal.typed, key) {
            None => {}
            Some(Line::Text(text)) => match parse_answer(&text, offered) {
                Some(answer) => break answer,
                None => {
                    modal.error_note =
                        Some(format!("`{}` is not one of the choices", ui::reveal(&text)));
                }
            },
            Some(Line::Cancelled) => break Answer::Choice(ApprovalChoice::No),
            Some(Line::Interrupted) => break Answer::Pause,
        }
    };
    tui::set_approval_modal(None);
    answer
}

/// The next key press, paste, wheel turn or resize for a dialog that `draw`
/// puts on the screen, once for all the input that is waiting.
pub(super) fn next_for_modal(draw: impl Fn()) -> io::Result<Event> {
    if !events::poll(Duration::ZERO)? {
        draw();
    }
    loop {
        match events::wait()? {
            event @ Event::Resize(_, _) => {
                tui::invalidate();
                return Ok(event);
            }
            Event::Key(key) if key.kind == KeyEventKind::Release => {}
            event => return Ok(event),
        }
    }
}

/// One line typed into a dialog.
fn read_modal_line(modal: &mut ApprovalModalState) -> Line {
    loop {
        match next_for_modal(|| tui::set_approval_modal(Some(modal.clone()))) {
            Ok(Event::Key(key)) => {
                if let Some(line) = press(&mut modal.typed, key) {
                    return line;
                }
            }
            Ok(Event::Paste(text)) => modal.typed.push_str(&one_line(&text)),
            Ok(_) => {}
            Err(_) => return Line::Cancelled,
        }
    }
}

/// Pasted text for an answer of one line.
pub(super) fn one_line(text: &str) -> String {
    text.trim_end()
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
}

fn settle_tui(answer: Answer, grant: Option<&ShellGrant>, refusal: &mut Refusal) -> ApprovalChoice {
    let choice = match answer {
        Answer::Choice(choice) => choice,
        Answer::DenyWithFeedback => {
            let line = read_modal_line(&mut ApprovalModalState {
                title: "Refusal feedback".to_owned(),
                subtitle: Some("Tell Buildog what to do instead.".to_owned()),
                body_lines: Arc::default(),
                scroll: 0,
                choices: vec!["Enter submit · Esc skip · ^C pause".to_owned()],
                hunk_status: None,
                prompt: "What should it do instead? (Enter to skip):".to_owned(),
                typed: String::new(),
                error_note: None,
            });
            tui::set_approval_modal(None);
            match line {
                Line::Text(text) => {
                    let trimmed = text.trim();
                    refusal.feedback = (!trimmed.is_empty()).then(|| trimmed.to_owned());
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
    let (tone, text) = match choice {
        ApprovalChoice::Yes => (tui::state::SystemTone::Success, "✓ Allowed".to_owned()),
        ApprovalChoice::Always => (
            tui::state::SystemTone::Success,
            "✓ Allowed for this session".to_owned(),
        ),
        ApprovalChoice::Prefix => (
            tui::state::SystemTone::Success,
            grant.map_or_else(
                || "✓ Allowed prefix".to_owned(),
                |g| format!("✓ Allowed prefix ({})", ui::reveal(&g.label())),
            ),
        ),
        ApprovalChoice::No if refusal.feedback.is_some() => (
            tui::state::SystemTone::Danger,
            "✗ Denied · your reason goes to the model".to_owned(),
        ),
        ApprovalChoice::No => (tui::state::SystemTone::Danger, "✗ Denied".to_owned()),
    };
    // A plain yes or no is told by the tool's own row.
    if !matches!(choice, ApprovalChoice::Yes)
        && !(choice == ApprovalChoice::No && refusal.feedback.is_none())
    {
        tui::push_output_text(&text, tone);
    }
    choice
}

/// A shell command is approved one at a time, or by its prefix.
fn offers_always(action: &Action) -> bool {
    !matches!(action, Action::Shell { .. } | Action::ShellBg { .. })
}

fn read_decision(offered: Offered, plain: bool, mut picker: Option<&mut HunkPicker>) -> Answer {
    let prompt = "Type a letter, then Enter [n]:";
    loop {
        match read_line(prompt, plain, picker.as_deref_mut()) {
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
    read_line(prompt, plain, None)
}

fn read_line(prompt: &str, plain: bool, picker: Option<&mut HunkPicker>) -> Line {
    // In `--plain` (or `TERM=dumb`) mode the REPL reads lines via buffered
    // `io::stdin()`, so stay in cooked mode rather than switching to raw fd 0
    // (which would bypass bytes already buffered by `StdinLock`).
    if !plain && let Ok(line) = read_line_raw(prompt, picker) {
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

fn read_line_raw(prompt: &str, mut picker: Option<&mut HunkPicker>) -> io::Result<Line> {
    let _raw = RawModeGuard::enter()?;
    // Whatever was typed before the question was on screen does not answer it.
    while event::poll(Duration::ZERO)? {
        event::read()?;
    }
    let mut typed = String::new();
    let line = loop {
        if let Some(picker) = &picker {
            let width = console::Term::stderr().size().1 as usize;
            let status = picker.status_line(width.saturating_sub(3).max(1));
            eprint!("\r\x1b[2K  {}\r\n", theme::accent(&status));
        }
        draw_answer(prompt, &typed);
        if let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
            && !picker
                .as_mut()
                .is_some_and(|picker| picker.press(&typed, key))
            && let Some(line) = press(&mut typed, key)
        {
            break line;
        }
        if picker.is_some() {
            // Back to the row of the hunk, which is drawn again.
            eprint!("\x1b[1A");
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

fn render_approval_card(
    action: &Action,
    grant: Option<&ShellGrant>,
    width: usize,
    active_theme: theme::Theme,
    styled: bool,
    hyperlinks: bool,
) -> String {
    let inner = width.saturating_sub(4).max(24);
    let mut out = String::new();

    // Top rounded border with Obsidian accent
    let title = "◇ Approval required";
    let rule_len = inner.saturating_sub(title.chars().count() + 5).max(2);
    let border_color = active_theme.palette.link;
    let border_paint = |s: &str| active_theme.paint_fg(border_color, s, styled);
    out.push_str(&format!(
        "  {}{} {}{}\n",
        border_paint("╭─ "),
        active_theme.warning_bold_styled(title, styled),
        border_paint(&"─".repeat(rule_len)),
        border_paint("╮")
    ));

    let gutter = border_paint("│");
    let diff_width = inner.saturating_sub(4);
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
        for line in rendered.lines {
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
        let card = render_approval_card(&shell, None, 60, Theme::dark_256(), false, false);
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
        let card = render_approval_card(&edit, None, 80, Theme::dark_truecolor(), true, false);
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
        let shell_card =
            render_approval_card(&shell, Some(&grant), 80, Theme::dark_256(), false, false);
        assert!(!shell_card.contains("[a] Always"), "{shell_card}");
        assert!(
            shell_card.contains("[p] Prefix (`cargo test` with any arguments)"),
            "{shell_card}"
        );

        // Narrow terminal wraps key hints across footer lines without overflowing.
        let narrow =
            render_approval_card(&shell, Some(&grant), 44, Theme::dark_256(), false, false);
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
    fn hunks_are_chosen_apart_from_the_answer() {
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
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut picker = HunkPicker::new(diff::split_action_hunks(&action)).unwrap();
        // Letters, and a space within an answer, are the answer's.
        for (typed, code) in [
            ("", KeyCode::Char('a')),
            ("", KeyCode::Char('y')),
            ("", KeyCode::Enter),
            ("also", KeyCode::Char(' ')),
        ] {
            assert!(!picker.press(typed, key(code)), "{typed:?} {code:?}");
        }
        assert!(picker.status_line(200).contains("2 of 2 go in"));

        assert!(picker.press("", key(KeyCode::Down)));
        assert!(picker.press("", key(KeyCode::Down)));
        assert!(picker.press("", key(KeyCode::Char(' '))));
        assert!(
            picker
                .status_line(200)
                .contains("Hunk 2/2 ✕ · 1 of 2 go in")
        );
        assert!(ui::stream::cells(&picker.status_line(40)) <= 40);

        let approval = Approval::new(&action, None);
        assert!(picker.narrow(&approval));
        let Some(Action::EditFile { new, .. }) = approval.take_approved_action() else {
            panic!("the edit goes in without the second hunk");
        };
        assert!(new.contains("LINE 2") && new.contains("line 14"), "{new}");

        picker.press("", key(KeyCode::Up));
        picker.press("", key(KeyCode::Char(' ')));
        assert!(!picker.narrow(&approval), "nothing is left of the edit");
        assert!(HunkPicker::new(Vec::new()).is_none());
    }

    #[test]
    fn a_patch_cannot_draw_over_the_question() {
        let patch = "@@ -1 +1 @@ \x1b[2K\r\x1b]0;title\x07 fine\n-a\n+b\n@@ -9 +9 @@\n-c\n+d\n";
        let action = Action::ApplyPatch {
            path: "a.txt".into(),
            patch: Some(patch.into()),
            edits: None,
        };
        let picker = HunkPicker::new(diff::split_action_hunks(&action)).unwrap();
        let line = picker.status_line(200);
        assert!(!line.contains(['\x1b', '\r', '\x07']), "{line:?}");
        assert!(line.contains("␛[2K"), "{line}");
    }
}
