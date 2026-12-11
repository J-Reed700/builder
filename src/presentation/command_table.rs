//! The one table of slash commands. The interactive `/help` panel, the
//! composer's `/` menu and the remote web palette (`GET /api/commands`) are all
//! generated from it, so a command is named, described and scoped in one place.
//!
//! Adding a command to the REPL means adding a row here; a test in the binary
//! fails when the REPL dispatches a name this table does not list.

/// How `/help` groups a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Conversation,
    Context,
    Configuration,
    Session,
}

impl Group {
    /// The groups in the order `/help` prints them.
    pub const ALL: [Group; 4] = [
        Group::Conversation,
        Group::Context,
        Group::Configuration,
        Group::Session,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Group::Conversation => "Conversation",
            Group::Context => "Context",
            Group::Configuration => "Configuration",
            Group::Session => "Session",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Command {
    /// The slash name, e.g. `/model`.
    pub name: &'static str,
    pub group: Group,
    pub summary: &'static str,
    /// How the command is written, e.g. `/model [name]`. Equal to `name` when
    /// it takes no arguments. A required argument is written without brackets.
    pub usage: &'static str,
    /// Whether the remote web client can run it.
    pub remote: bool,
}

impl Command {
    /// What the composer's menu inserts: the name, plus a space when the
    /// command cannot run without an argument.
    pub fn completion(&self) -> String {
        let rest = self
            .usage
            .strip_prefix(self.name)
            .unwrap_or("")
            .trim_start();
        if rest.is_empty() || rest.starts_with('[') {
            self.name.to_owned()
        } else {
            format!("{} ", self.name)
        }
    }
}

const fn row(
    name: &'static str,
    group: Group,
    summary: &'static str,
    usage: &'static str,
    remote: bool,
) -> Command {
    Command {
        name,
        group,
        summary,
        usage,
        remote,
    }
}

use Group::{Configuration, Context, Conversation, Session};

/// In the order the composer's menu offers them.
pub const COMMANDS: &[Command] = &[
    row(
        "/help",
        Session,
        "Keyboard shortcuts and commands",
        "/help",
        false,
    ),
    row(
        "/status",
        Context,
        "Context usage and session details",
        "/status",
        true,
    ),
    row(
        "/cost",
        Context,
        "What this session has used of each model: calls and tokens",
        "/cost",
        false,
    ),
    row(
        "/settings",
        Configuration,
        "Pipeline features and budgets",
        "/settings",
        false,
    ),
    row(
        "/model",
        Configuration,
        "Switch model or view server models",
        "/model [name]",
        true,
    ),
    row(
        "/profile",
        Configuration,
        "List or switch profiles mid-session",
        "/profile [name]",
        true,
    ),
    row(
        "/connect",
        Configuration,
        "Add a profile from a built-in provider preset",
        "/connect [preset] [name]",
        false,
    ),
    row(
        "/effort",
        Configuration,
        "Show or set the reasoning effort",
        "/effort [level|unset]",
        false,
    ),
    row(
        "/approval",
        Configuration,
        "Show or change the approval mode",
        "/approval [ask|read-only|trust]",
        false,
    ),
    row(
        "/plan",
        Configuration,
        "Toggle plan mode (inspect and design without edits)",
        "/plan [on|off|execute]",
        true,
    ),
    row(
        "/escalate",
        Configuration,
        "Escalate to the reviewer profile",
        "/escalate",
        true,
    ),
    row(
        "/routing",
        Configuration,
        "Choose the model or profile for each role (planner, implementer, reviewer, small)",
        "/routing [role target|role unset|stall on|off|reset|save]",
        true,
    ),
    row(
        "/set",
        Configuration,
        "Override profile, sampling, or pipeline settings",
        "/set [key=value]",
        false,
    ),
    row(
        "/schedule",
        Configuration,
        "Persistent automations and execution history",
        "/schedule",
        true,
    ),
    row(
        "/memory",
        Configuration,
        "Local memory settings and model setup",
        "/memory",
        true,
    ),
    row(
        "/trust",
        Configuration,
        "Trust this workspace's hooks, MCP servers and settings",
        "/trust",
        false,
    ),
    row(
        "/history",
        Conversation,
        "Show the saved conversation",
        "/history [archived]",
        false,
    ),
    row(
        "/todo",
        Conversation,
        "Show the agent's current todo list",
        "/todo",
        true,
    ),
    row(
        "/retry",
        Conversation,
        "Continue an unfinished turn",
        "/retry",
        true,
    ),
    row(
        "/compact",
        Context,
        "Summarize context; preserve original history",
        "/compact",
        true,
    ),
    row(
        "/cancel",
        Conversation,
        "Cancel pending work and keep the conversation",
        "/cancel",
        true,
    ),
    row(
        "/undo",
        Conversation,
        "Undo the last turn(s) and restore workspace files",
        "/undo [N]",
        true,
    ),
    row(
        "/rewind",
        Conversation,
        "Edit the previous message and restore its files (--keep-files to keep)",
        "/rewind [--keep-files]",
        true,
    ),
    row(
        "/clear",
        Conversation,
        "Start a fresh conversation; archive the current one",
        "/clear",
        true,
    ),
    row(
        "/attach",
        Conversation,
        "Attach a file from this workspace",
        "/attach PATH",
        true,
    ),
    row(
        "/image",
        Conversation,
        "Send a picture (PNG, JPEG, GIF, WebP) to the model; a dragged-in image path is attached too",
        "/image PATH",
        false,
    ),
    row(
        "/review",
        Conversation,
        "Review a pull request, branch or the uncommitted changes against the checklist; `lesson TEXT` adds to it",
        "/review [PR|URL|BRANCH|lesson TEXT]",
        false,
    ),
    row(
        "/tasks",
        Session,
        "List running and finished subagents and inspect their transcripts",
        "/tasks",
        true,
    ),
    row("/exit", Session, "Save and leave", "/exit", false),
];

/// Slash names the REPL accepts besides the table's own. They run the command
/// they alias and are not listed in menus or help.
pub const ALIASES: &[(&str, &str)] = &[("/quit", "/exit"), ("/pipeline", "/settings")];

pub fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|command| command.name == name)
}

/// The subset the remote web client can run.
pub fn remote() -> impl Iterator<Item = &'static Command> {
    COMMANDS.iter().filter(|command| command.remote)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn names_are_unique_slash_words_and_usage_starts_with_the_name() {
        let mut seen = BTreeSet::new();
        for command in COMMANDS {
            assert!(
                seen.insert(command.name),
                "{} is listed twice",
                command.name
            );
            assert!(
                command.name.len() > 1
                    && command.name.starts_with('/')
                    && command.name[1..].chars().all(|c| c.is_ascii_lowercase()),
                "{}",
                command.name
            );
            assert!(command.usage.starts_with(command.name), "{}", command.usage);
            assert!(!command.summary.is_empty());
        }
        for (alias, target) in ALIASES {
            assert!(find(alias).is_none(), "{alias} is an alias, not a row");
            assert!(find(target).is_some(), "{alias} aliases a missing {target}");
        }
    }

    #[test]
    fn menu_completion_adds_a_space_only_for_a_required_argument() {
        let completion = |name| find(name).unwrap().completion();
        assert_eq!(completion("/attach"), "/attach ");
        assert_eq!(completion("/model"), "/model");
        assert_eq!(completion("/rewind"), "/rewind");
        assert_eq!(completion("/help"), "/help");
    }

    #[test]
    fn the_remote_subset_is_exactly_the_flagged_rows() {
        let names: Vec<_> = remote().map(|command| command.name).collect();
        assert!(names.contains(&"/model") && names.contains(&"/memory"));
        assert!(!names.contains(&"/trust") && !names.contains(&"/exit"));
        assert_eq!(names.len(), COMMANDS.iter().filter(|c| c.remote).count());
    }
}
