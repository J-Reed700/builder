//! The one table of slash commands. The interactive `/help` panel, the
//! composer's `/` menu, the per-command help panels (`/help <name>` and
//! `<command> help`) and the remote web palette (`GET /api/commands`) are all
//! generated from it, so a command is named, described and scoped in one
//! place.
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

/// One documented argument or flag of a command, as shown by its help panel.
#[derive(Debug, Clone, Copy)]
pub struct ArgOption {
    /// How the argument is written, e.g. `archived` or `--keep-files`.
    pub term: &'static str,
    /// What it does, in one line.
    pub description: &'static str,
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
    /// The arguments and flags the command accepts, in the order they are
    /// introduced. Empty when the command takes no arguments.
    pub options: &'static [ArgOption],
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
    options: &'static [ArgOption],
) -> Command {
    Command {
        name,
        group,
        summary,
        usage,
        remote,
        options,
    }
}

const fn opt(term: &'static str, description: &'static str) -> ArgOption {
    ArgOption { term, description }
}

use Group::{Configuration, Context, Conversation, Session};

/// In the order the composer's menu offers them.
pub const COMMANDS: &[Command] = &[
    row(
        "/help",
        Session,
        "Keyboard shortcuts and commands",
        "/help [command]",
        false,
        &[opt(
            "command",
            "Show the full options of that command instead of this panel",
        )],
    ),
    row(
        "/status",
        Context,
        "Context usage and session details",
        "/status",
        true,
        &[],
    ),
    row(
        "/cost",
        Context,
        "What this session has used of each model: calls and tokens",
        "/cost",
        false,
        &[],
    ),
    row(
        "/settings",
        Configuration,
        "Pipeline features and budgets",
        "/settings",
        false,
        &[],
    ),
    row(
        "/model",
        Configuration,
        "Switch model or view server models",
        "/model [name] [--no-switch|--lazy] [--save] | reset | save",
        true,
        &[
            opt(
                "name",
                "A model ID or alias; with no name, a picker menu opens",
            ),
            opt(
                "--no-switch|--lazy",
                "Accept the pick without switching immediately",
            ),
            opt("--save", "Persist the choice to config.toml"),
            opt("reset", "Drop the model override (alone)"),
            opt("save", "Write the current model to config.toml (alone)"),
        ],
    ),
    row(
        "/profile",
        Configuration,
        "List or switch profiles mid-session",
        "/profile [name]",
        true,
        &[opt(
            "name",
            "Switch to that profile; with no name, list them",
        )],
    ),
    row(
        "/connect",
        Configuration,
        "Add a profile from a built-in provider preset",
        "/connect [preset] [name]",
        false,
        &[
            opt("preset", "A built-in provider preset; with none, list them"),
            opt("name", "Name for the new profile"),
        ],
    ),
    row(
        "/effort",
        Configuration,
        "Show or set the reasoning effort",
        "/effort [level|unset]",
        false,
        &[
            opt(
                "level",
                "none|minimal|low|medium|high|xhigh|max; with none, show current",
            ),
            opt("unset", "Clear the override (auto does the same)"),
        ],
    ),
    row(
        "/approval",
        Configuration,
        "Show or change the approval mode",
        "/approval [ask|read-only|trust]",
        false,
        &[
            opt(
                "ask",
                "Ask before edits and commands; with none, show current",
            ),
            opt("read-only", "Allow reads only"),
            opt("trust", "Run without approval prompts"),
        ],
    ),
    row(
        "/plan",
        Configuration,
        "Toggle plan mode (or run `/plan execute --auto` for automated implement/review)",
        "/plan [on|off|execute [--auto]|status]",
        true,
        &[
            opt("on", "Turn plan mode on"),
            opt("off", "Turn plan mode off (execute does the same)"),
            opt(
                "execute [--auto]",
                "Leave plan mode; --auto runs the implement/review cycles (--max-cycles N, instructions)",
            ),
            opt("status", "Show whether plan mode is on; with none, toggle"),
        ],
    ),
    row(
        "/escalate",
        Configuration,
        "Escalate to the reviewer profile, or one by name",
        "/escalate [profile]",
        true,
        &[opt(
            "profile",
            "Switch to that profile; with none, the routing reviewer",
        )],
    ),
    row(
        "/routing",
        Configuration,
        "Choose the model or profile for each role (planner, implementer, reviewer, small)",
        "/routing [role target|role unset|stall on|off|cycles N|reset|save]",
        true,
        &[
            opt(
                "role target",
                "Route a role (planner, implementer, reviewer, small) to a model or profile",
            ),
            opt("role unset", "Remove that role's override"),
            opt(
                "stall on|off",
                "Escalate to the reviewer when a turn stalls",
            ),
            opt(
                "cycles N",
                "Most implement/review cycles for /plan execute --auto",
            ),
            opt("reset", "Drop all routing overrides"),
            opt("save", "Write the overrides to config.toml"),
        ],
    ),
    row(
        "/set",
        Configuration,
        "Override profile, sampling, or pipeline settings",
        "/set [key=value] | save | reset [KEY ...] | unset KEY ...",
        false,
        &[
            opt(
                "key=value",
                "Override one setting (e.g. model=ID, completion=auto)",
            ),
            opt("save", "Persist session overrides to config.toml"),
            opt(
                "reset [KEY ...]",
                "Drop all overrides, or only the named keys",
            ),
            opt("unset KEY ...", "Drop the named overrides"),
        ],
    ),
    row(
        "/schedule",
        Configuration,
        "Persistent automations and execution history",
        "/schedule [--json] [add|list|show|pause|resume|delete|run|history]",
        true,
        &[
            opt(
                "add",
                "Create one; --every, --at, --in or --cron sets the cadence, --name, --timezone, --allow-writes and --timeout tune it",
            ),
            opt("list", "List automations; the default with no argument"),
            opt("show ID", "Inspect one automation and its recent runs"),
            opt("pause ID", "Pause its future occurrences"),
            opt("resume ID", "Resume its future occurrences"),
            opt("delete ID", "Cancel future occurrences; history remains"),
            opt("run ID", "Queue one execution now"),
            opt(
                "history ID",
                "Show its execution history (--limit N, 1–100)",
            ),
            opt("--json", "Emit structured records for scripts"),
        ],
    ),
    row(
        "/memory",
        Configuration,
        "Local memory settings, stored notes and the memory manager",
        "/memory [status|list|get|search|remember|forget|pin|unpin|consolidate|browse]",
        true,
        &[
            opt(
                "status",
                "Show memory settings and note counts; with no argument, a settings menu opens",
            ),
            opt(
                "list [--user]",
                "List stored notes; --user for the user's own preferences",
            ),
            opt(
                "get KEY",
                "Show one memory and its revision history (--revision N, --user)",
            ),
            opt("search QUERY", "Search memories"),
            opt(
                "remember KEY TEXT",
                "Save a preference; the same key revises it",
            ),
            opt(
                "forget KEY",
                "Remove a memory from retrieval, retaining audit history; --user names a preference",
            ),
            opt(
                "pin KEY",
                "Keep a memory through consolidation and decay (--user)",
            ),
            opt(
                "unpin KEY",
                "Let a pinned memory consolidate and decay again (--user)",
            ),
            opt(
                "consolidate",
                "Merge near-duplicate notes and prune stale ones; pins are kept",
            ),
            opt("browse", "Open the interactive memory manager menu"),
        ],
    ),
    row(
        "/trust",
        Configuration,
        "Trust this workspace's hooks, MCP servers and settings",
        "/trust",
        false,
        &[],
    ),
    row(
        "/history",
        Conversation,
        "Show the saved conversation",
        "/history [archived]",
        false,
        &[opt(
            "archived",
            "Show cleared, rewound and checkpointed messages instead of the active ones",
        )],
    ),
    row(
        "/todo",
        Conversation,
        "Show the agent's current todo list",
        "/todo",
        true,
        &[],
    ),
    row(
        "/retry",
        Conversation,
        "Continue an unfinished turn",
        "/retry",
        true,
        &[],
    ),
    row(
        "/compact",
        Context,
        "Summarize context; preserve original history",
        "/compact",
        true,
        &[],
    ),
    row(
        "/cancel",
        Conversation,
        "Cancel pending work and keep the conversation",
        "/cancel",
        true,
        &[],
    ),
    row(
        "/undo",
        Conversation,
        "Undo the last turn(s) and restore workspace files",
        "/undo [N]",
        true,
        &[opt(
            "N",
            "How many turns to undo (a positive integer; default 1)",
        )],
    ),
    row(
        "/rewind",
        Conversation,
        "Edit the previous message and restore its files (--keep-files to keep)",
        "/rewind [--keep-files]",
        true,
        &[opt(
            "--keep-files",
            "Keep the workspace files the rewound turn changed",
        )],
    ),
    row(
        "/clear",
        Conversation,
        "Start a fresh conversation; archive the current one",
        "/clear",
        true,
        &[],
    ),
    row(
        "/attach",
        Conversation,
        "Attach a file from this workspace",
        "/attach PATH",
        true,
        &[opt("PATH", "A file in the workspace; its content is sent")],
    ),
    row(
        "/image",
        Conversation,
        "Send a picture (PNG, JPEG, GIF, WebP) to the model; a dragged-in image path is attached too",
        "/image PATH [message]",
        false,
        &[
            opt("PATH", "An image file"),
            opt("message", "Optional message to send with the image"),
        ],
    ),
    row(
        "/review",
        Conversation,
        "Review a pull request, branch or the uncommitted changes against the checklist; `lesson TEXT` adds to it",
        "/review [PR|URL|BRANCH|lesson TEXT]",
        false,
        &[
            opt("PR", "A pull request number such as 37 or #37, or its URL"),
            opt(
                "BRANCH",
                "A branch, tag or commit, reviewed against the default branch",
            ),
            opt(
                "lesson TEXT",
                "Add TEXT to this project's checklist (.builder/review.md)",
            ),
        ],
    ),
    row(
        "/tasks",
        Session,
        "List running and finished subagents and inspect their transcripts",
        "/tasks",
        true,
        &[],
    ),
    row("/exit", Session, "Save and leave", "/exit", false, &[]),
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
    fn options_are_well_formed_unique_terms_with_descriptions() {
        for command in COMMANDS {
            let mut seen = BTreeSet::new();
            for option in command.options {
                assert!(
                    !option.term.is_empty() && !option.description.is_empty(),
                    "{} documents an empty option",
                    command.name
                );
                assert!(
                    seen.insert(option.term),
                    "{} documents {term:?} twice",
                    command.name,
                    term = option.term,
                );
            }
        }
        // Commands with no options keep an empty list, not a stale one.
        assert!(find("/clear").unwrap().options.is_empty());
        assert!(!find("/undo").unwrap().options.is_empty());
    }

    #[test]
    fn usage_mentions_every_documented_option() {
        // The lead word of each option's term (before a space or `|`) must
        // appear in the row's usage or summary, so the usage line and the
        // option list cannot drift apart.
        for command in COMMANDS {
            let documented = format!("{} {}", command.usage, command.summary);
            for option in command.options {
                let lead = option
                    .term
                    .split(|c: char| c.is_whitespace() || c == '|')
                    .next()
                    .unwrap_or(option.term);
                assert!(
                    documented.contains(lead),
                    "{} documents {term:?} but neither its usage nor summary mentions {lead:?}",
                    command.name,
                    term = option.term,
                );
            }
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
