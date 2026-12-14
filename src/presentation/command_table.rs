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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgOption {
    /// How the argument is written, e.g. `archived` or `--keep-files`.
    pub term: &'static str,
    /// What it does, in one line.
    pub description: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
        &[
            opt(
                "command",
                "Show the full options and flags of that command (name with or without /, or alias)",
            ),
            opt(
                "<command> help|--help|-h",
                "Append help, --help, or -h to any slash command to open its detail panel directly",
            ),
        ],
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
        "/model [name|profile/model] [--no-switch|--lazy] [--save] | reset | save",
        true,
        &[
            opt(
                "name",
                "Model ID or alias on the current profile; with no argument, opens the picker menu",
            ),
            opt(
                "profile/model",
                "Switch to another configured profile and model in one step",
            ),
            opt(
                "--no-switch",
                "Select the model without pre-warming llama-gate immediately",
            ),
            opt("--lazy", "Alias for --no-switch"),
            opt(
                "--save",
                "Persist the chosen model to config.toml (current profile only)",
            ),
            opt(
                "reset",
                "Drop the session model override and return to config.toml (alone)",
            ),
            opt("save", "Write the active model to config.toml (alone)"),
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
            "Switch to that profile mid-session (or reload the active one); with none, list profiles",
        )],
    ),
    row(
        "/connect",
        Configuration,
        "Add a profile from a built-in provider preset",
        "/connect [preset [name]]",
        false,
        &[
            opt(
                "preset",
                "Built-in provider preset ID or alias; with no argument, list all presets",
            ),
            opt(
                "name",
                "Optional profile name (defaults to the preset's ID)",
            ),
        ],
    ),
    row(
        "/effort",
        Configuration,
        "Show or set the reasoning effort",
        "/effort [none|minimal|low|medium|high|xhigh|max|unset|auto]",
        false,
        &[
            opt(
                "none",
                "Disable reasoning; with no argument, show current effort and what it sends",
            ),
            opt("minimal", "Minimal reasoning effort"),
            opt("low", "Low reasoning effort"),
            opt("medium", "Medium reasoning effort"),
            opt("high", "High reasoning effort"),
            opt("xhigh", "Extra-high reasoning effort"),
            opt("max", "Maximum reasoning effort"),
            opt(
                "unset",
                "Clear the override and let the model's own default apply",
            ),
            opt("auto", "Alias for unset"),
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
                "Ask before edits and commands; with no argument, show current mode",
            ),
            opt("read-only", "Allow read-only tools only"),
            opt(
                "trust",
                "Approve edits and commands automatically (cannot lift --approval read-only)",
            ),
        ],
    ),
    row(
        "/plan",
        Configuration,
        "Toggle plan mode (or run `/plan execute --auto` for automated implement/review)",
        "/plan [on|off|execute [--auto [--max-cycles N] [instructions]]|status]",
        true,
        &[
            opt(
                "on",
                "Turn plan mode on (blocks writes and shell execution; switches to routing.planner)",
            ),
            opt("off", "Turn plan mode off and enter implementation mode"),
            opt(
                "execute",
                "Leave plan mode and enter implementation mode (same as off)",
            ),
            opt(
                "--auto",
                "With execute: run automated implementer/reviewer cycles until approved",
            ),
            opt(
                "--max-cycles N",
                "With execute --auto: override max review cycles (1–10; --max-cycles=N also accepted)",
            ),
            opt(
                "instructions",
                "With execute --auto: extra prompt text appended to the execution instruction",
            ),
            opt(
                "status",
                "Show whether plan mode is on or off; with no argument, toggle plan mode",
            ),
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
            "Switch to that named profile; with no argument, escalate to routing.reviewer",
        )],
    ),
    row(
        "/routing",
        Configuration,
        "Choose the model or profile for each role (planner, implementer, reviewer, small)",
        "/routing [role <target|unset>|stall on|off|cycles N|reset|save]",
        true,
        &[
            opt(
                "planner <target|unset>",
                "Route plan mode to a model, profile/, or profile/model (or unset); no args opens the picker",
            ),
            opt(
                "implementer <target|unset>",
                "Route implementation turns to a model, profile/, or profile/model (or unset)",
            ),
            opt(
                "reviewer <target|unset>",
                "Route /escalate, stall escalation, and automated review passes (or unset)",
            ),
            opt(
                "small <target|unset>",
                "Route utility calls such as compaction and memory extraction (or unset)",
            ),
            opt(
                "stall on|off",
                "Escalate to the reviewer when stall recovery keeps triggering",
            ),
            opt(
                "cycles N",
                "Maximum automated implement/review cycles for /plan execute --auto (1–10)",
            ),
            opt(
                "reset",
                "Drop all session routing overrides back to config.toml",
            ),
            opt(
                "save",
                "Write only the session's routing overrides to config.toml",
            ),
        ],
    ),
    row(
        "/set",
        Configuration,
        "Override profile, sampling, or pipeline settings",
        "/set [KEY=VALUE ...] | unset KEY ... | reset [KEY ...] | save",
        false,
        &[
            opt(
                "KEY=VALUE ...",
                "Override one or more settings for this session; with no argument, show effective settings",
            ),
            opt(
                "unset KEY ...",
                "Clear optional, sampling, header, or extra_body keys so server defaults apply",
            ),
            opt(
                "reset [KEY ...]",
                "Revert all session overrides, or only the named keys, back to config.toml",
            ),
            opt(
                "save",
                "Persist all session overrides to config.toml and clear them from the session",
            ),
        ],
    ),
    row(
        "/schedule",
        Configuration,
        "Persistent automations and execution history",
        "/schedule [--json] [every|in|at|add|list|show|pause|resume|delete|run|history]",
        true,
        &[
            opt(
                "every <interval> <prompt>",
                "Shortcut for a recurring schedule (e.g. 5m, 2h, 1d; min 1m); prompt kept verbatim",
            ),
            opt(
                "in <delay> <prompt>",
                "Shortcut for a one-time schedule after a delay (e.g. 20m, 2h); prompt kept verbatim",
            ),
            opt(
                "at <rfc3339> <prompt>",
                "Shortcut for a one-time schedule at an RFC3339 timestamp with UTC offset",
            ),
            opt(
                "add <prompt>",
                "Create a schedule with explicit flags (requires one of --every, --at, --in, or --cron)",
            ),
            opt(
                "--every <duration>",
                "With add: exact fixed interval (5m, 2h, 1d; minimum 1m)",
            ),
            opt(
                "--at <rfc3339>",
                "With add: one-time RFC3339 timestamp including its UTC offset",
            ),
            opt("--in <delay>", "With add: one-time delay (20m, 2h)"),
            opt(
                "--cron <expr>",
                "With add: five-field cron expression interpreted in --timezone",
            ),
            opt(
                "--timezone <iana>",
                "With add --cron: IANA timezone name (default UTC)",
            ),
            opt(
                "--name <name>",
                "With add: display name (defaults to first 40 characters of prompt)",
            ),
            opt(
                "--allow-writes",
                "With add: authorize edits and shell commands (default read-only)",
            ),
            opt(
                "--timeout <secs>",
                "With add: per-run timeout in seconds (1–86400; default 1800)",
            ),
            opt(
                "list",
                "List saved schedules and daemon status (default with no argument)",
            ),
            opt(
                "show <id>",
                "Inspect one schedule, its settings, and its 5 most recent runs",
            ),
            opt(
                "pause <id>",
                "Pause future occurrences; a running execution finishes normally",
            ),
            opt(
                "resume <id>",
                "Resume future occurrences of a paused schedule",
            ),
            opt(
                "delete <id>",
                "Cancel future occurrences while keeping execution history",
            ),
            opt(
                "run <id>",
                "Queue one execution immediately (works even when paused)",
            ),
            opt(
                "history <id>",
                "Show execution history and saved session IDs",
            ),
            opt(
                "--limit <N>",
                "With history: maximum runs to show (1–100; default 20)",
            ),
            opt(
                "--json",
                "Global flag (before or after any subcommand): emit structured JSON",
            ),
        ],
    ),
    row(
        "/memory",
        Configuration,
        "Local memory settings, stored notes and the memory manager",
        "/memory [--json] [status|list|get|search|remember|forget|pin|unpin|consolidate|browse]",
        true,
        &[
            opt(
                "status",
                "Show memory settings and note counts; with no argument, open the settings menu",
            ),
            opt(
                "list",
                "List stored project notes (pass --user for @user preferences)",
            ),
            opt(
                "get <key>",
                "Show one memory and its revision history (accepts --revision N and --user)",
            ),
            opt(
                "search <query...>",
                "Search stored memories matching the query",
            ),
            opt(
                "remember <key> <text...>",
                "Save a @user preference under key; reusing a key revises it",
            ),
            opt(
                "forget <key>",
                "Remove a memory from retrieval while keeping audit history (pass --user for a preference)",
            ),
            opt(
                "pin <key>",
                "Keep a memory through consolidation and decay (pass --user for a preference)",
            ),
            opt(
                "unpin <key>",
                "Let a pinned memory consolidate and decay again (pass --user for a preference)",
            ),
            opt(
                "consolidate",
                "Merge near-duplicate project notes and prune stale ones; pins are kept",
            ),
            opt("browse", "Open the interactive memory manager directly"),
            opt(
                "--user",
                "With list, get, forget, pin, or unpin: target @user preferences instead of project notes",
            ),
            opt(
                "--revision <N>",
                "With get: inspect a specific historical revision number",
            ),
            opt(
                "--json",
                "Global flag (before or after any subcommand): emit structured JSON",
            ),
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
            "Show cleared, rewound and checkpointed messages instead of active ones",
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
            opt(
                "PATH",
                "Image file path (relative, absolute, ~/, file://, quoted, or escaped spaces)",
            ),
            opt(
                "message",
                "Optional message to send with the image (additional image paths in it also attach)",
            ),
        ],
    ),
    row(
        "/review",
        Conversation,
        "Review a pull request, branch or the uncommitted changes against the checklist; `lesson TEXT` adds to it",
        "/review [PR|URL|BRANCH|lesson TEXT]",
        false,
        &[
            opt(
                "PR",
                "Pull request number such as 37 or #37; with no argument, review uncommitted changes",
            ),
            opt(
                "URL",
                "GitHub pull request URL (e.g. https://github.com/org/repo/pull/37)",
            ),
            opt(
                "BRANCH",
                "Branch, tag, or commit reviewed against the default branch",
            ),
            opt(
                "lesson TEXT",
                "Append TEXT (optional surrounding double quotes stripped) to .builder/review.md",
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

/// Every alias that resolves to `name` (for example, `/quit` for `/exit`).
pub fn aliases_of(name: &str) -> Vec<&'static str> {
    ALIASES
        .iter()
        .filter_map(|(alias, target)| (*target == name).then_some(*alias))
        .collect()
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
    fn usage_and_options_agree_on_whether_a_command_takes_arguments() {
        for command in COMMANDS {
            let takes_args = command.usage != command.name;
            assert_eq!(
                takes_args,
                !command.options.is_empty(),
                "{}: usage {:?} disagrees with options count {}",
                command.name,
                command.usage,
                command.options.len()
            );
        }
        assert_eq!(aliases_of("/exit"), vec!["/quit"]);
        assert_eq!(aliases_of("/settings"), vec!["/pipeline"]);
        assert!(aliases_of("/status").is_empty());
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
