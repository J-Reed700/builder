//! The terminal side of the shared permission policy: prompting on stdin and
//! stderr. The policy itself lives in [`builder_app::agent::permissions`].

use builder::terminal::ui;
use builder_app::agent::ApprovalMode;
use builder_tools::Action;
use console::style;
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

fn prompt_terminal(action: &Action, grant: Option<&ShellGrant>) -> ApprovalChoice {
    if !io::stdin().is_terminal() {
        return ApprovalChoice::No;
    }
    eprintln!(
        "\n  {}\n{}",
        style("◇ approval required").yellow().bold(),
        ui::safe(&action.description())
    );
    let allow_always = !matches!(action, Action::Shell { .. } | Action::ShellBg { .. });
    let mut options = vec!["[y]es".to_owned(), "[n]o".to_owned()];
    if allow_always {
        options.push(format!(
            "[a]lways (every `{}` call this session)",
            ui::safe(action.tool_name())
        ));
    }
    if let Some(grant) = grant {
        options.push(format!("[p]refix ({})", ui::safe(&grant.label())));
    }
    eprint!("  Allow this action? {} [N]: ", options.join(" / "));
    let _ = io::stderr().flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return ApprovalChoice::No;
    }
    parse_approval_choice(&answer, allow_always, grant.is_some())
}

/// Prompt the user for a permission request raised by a running subagent,
/// naming the subagent clearly in the main session.
pub(crate) fn prompt_subagent_approval(req: &builder_app::agent::SubagentApprovalRequest) -> bool {
    if !io::stdin().is_terminal() {
        return false;
    }
    eprintln!(
        "\n  {} {}",
        style("◇ approval required").yellow().bold(),
        style(format!(
            "(subagent: {})",
            ui::safe(&req.subagent_description)
        ))
        .cyan()
    );
    if let Some(reason) = &req.ask_reason {
        eprintln!("  {}", ui::safe(&format!("Asking because {reason}.")));
    }
    eprintln!("{}", ui::safe(&req.description));
    eprint!("  Allow this subagent action? [y]es / [n]o [N]: ");
    let _ = io::stderr().flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(
        parse_approval_choice(&answer, false, false),
        ApprovalChoice::Yes
    )
}
