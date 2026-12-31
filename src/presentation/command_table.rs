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
        "Commands and keyboard shortcuts",
        "/help [command]",
        false,
        &[
            opt("command", "Show a command's options (name or alias)"),
            opt(
                "<command> help|--help|-h",
                "Open that command's help directly",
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
        "Calls and tokens used per model",
        "/cost",
        false,
        &[],
    ),
    row(
        "/settings",
        Configuration,
        "Pipeline features and limits",
        "/settings",
        false,
        &[],
    ),
    row(
        "/model",
        Configuration,
        "Switch model or browse server models",
        "/model [name|profile/model] [--no-switch|--lazy] [--save] | reset | save",
        true,
        &[
            opt("name", "Model ID or alias (omit to open picker)"),
            opt("profile/model", "Switch profile and model together"),
            opt(
                "--no-switch",
                "Select without asking the server to load it first",
            ),
            opt("--lazy", "Alias for --no-switch"),
            opt("--save", "Save the chosen model to config.toml"),
            opt("reset", "Revert session model to config.toml"),
            opt("save", "Save the active model to config.toml"),
        ],
    ),
    row(
        "/profile",
        Configuration,
        "List or switch profiles",
        "/profile [name]",
        true,
        &[opt(
            "name",
            "Switch to or reload this profile (omit to list)",
        )],
    ),
    row(
        "/connect",
        Configuration,
        "Add a profile from a built-in preset",
        "/connect [preset [name]]",
        false,
        &[
            opt("preset", "Preset ID or alias (omit to list)"),
            opt("name", "Profile name (defaults to preset ID)"),
        ],
    ),
    row(
        "/effort",
        Configuration,
        "Show or set reasoning effort",
        "/effort [none|minimal|low|medium|high|xhigh|max|unset|auto]",
        false,
        &[
            opt("none", "Disable reasoning (omit arg to view current)"),
            opt("minimal", "Minimal reasoning"),
            opt("low", "Low reasoning"),
            opt("medium", "Medium reasoning"),
            opt("high", "High reasoning"),
            opt("xhigh", "Extra-high reasoning"),
            opt("max", "Maximum reasoning"),
            opt("unset", "Use the model's default"),
            opt("auto", "Alias for unset"),
        ],
    ),
    row(
        "/approval",
        Configuration,
        "Show or change approval mode",
        "/approval [ask|read-only|trust]",
        false,
        &[
            opt("ask", "Ask before edits and commands (omit arg to view)"),
            opt("read-only", "Read-only tools only"),
            opt("trust", "Auto-approve edits and commands"),
        ],
    ),
    row(
        "/plan",
        Configuration,
        "Toggle plan mode or auto-execute a plan",
        "/plan [on|off|execute [--auto [--max-cycles N] [instructions]]|status]",
        true,
        &[
            opt("on", "Enter read-only plan mode (uses routing.planner)"),
            opt("off", "Leave plan mode and allow edits"),
            opt("execute", "Leave plan mode and start implementing"),
            opt(
                "--auto",
                "With execute: run automated implement/review cycles",
            ),
            opt(
                "--max-cycles N",
                "With execute --auto: max review cycles (1–10)",
            ),
            opt("instructions", "With execute --auto: extra prompt text"),
            opt("status", "Show whether plan mode is on"),
        ],
    ),
    row(
        "/escalate",
        Configuration,
        "Ask the reviewer (or a named profile) for a review",
        "/escalate [profile]",
        true,
        &[opt(
            "profile",
            "Profile to review on (defaults to routing.reviewer)",
        )],
    ),
    row(
        "/routing",
        Configuration,
        "Assign models or profiles to roles",
        "/routing [role <target|unset>|panel|tune [role]|stall on|off|cycles N|reset|save]",
        true,
        &[
            opt(
                "planner <target|unset>",
                "Model or profile/model for plan mode (omit args for menu)",
            ),
            opt(
                "implementer <target|unset>",
                "Model or profile/model for implementation",
            ),
            opt(
                "reviewer <target|unset>",
                "Model or profile/model for reviews and escalation",
            ),
            opt(
                "small <target|unset>",
                "Model or profile/model for compaction and memory",
            ),
            opt(
                "panel [m1,m2,...|unset]",
                "Ordered models for sequential /review (omit args for picker)",
            ),
            opt(
                "tune [role]",
                "Tune per-model reasoning, budget, and sampling settings",
            ),
            opt("stall on|off", "Escalate to reviewer on repeated stalls"),
            opt(
                "cycles N",
                "Max review cycles for /plan execute --auto (1–10)",
            ),
            opt("reset", "Revert session routing to config.toml"),
            opt("save", "Save session routing to config.toml"),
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
                "Override settings for this session (omit to view)",
            ),
            opt(
                "unset KEY ...",
                "Clear optional keys so server defaults apply",
            ),
            opt(
                "reset [KEY ...]",
                "Revert all or named overrides to config.toml",
            ),
            opt("save", "Save session overrides to config.toml"),
        ],
    ),
    row(
        "/schedule",
        Configuration,
        "Manage scheduled tasks and run history",
        "/schedule [--json] [every|in|at|add|list|show|pause|resume|delete|run|history]",
        true,
        &[
            opt(
                "every <interval> <prompt>",
                "Recurring schedule (e.g. 5m, 2h, 1d; min 1m)",
            ),
            opt(
                "in <delay> <prompt>",
                "One-time schedule after a delay (e.g. 20m, 2h)",
            ),
            opt(
                "at <rfc3339> <prompt>",
                "One-time schedule at an RFC3339 timestamp",
            ),
            opt(
                "add <prompt>",
                "Create with explicit flags (--every/--at/--in/--cron)",
            ),
            opt(
                "--every <duration>",
                "With add: repeat interval (5m, 2h, 1d; min 1m)",
            ),
            opt(
                "--at <rfc3339>",
                "With add: one-time RFC3339 timestamp with offset",
            ),
            opt("--in <delay>", "With add: one-time delay (20m, 2h)"),
            opt("--cron <expr>", "With add: 5-field cron expression"),
            opt(
                "--timezone <iana>",
                "With add --cron: IANA timezone (default: UTC)",
            ),
            opt("--name <name>", "With add: display name"),
            opt(
                "--allow-writes",
                "With add: allow edits and commands (default: read-only)",
            ),
            opt(
                "--timeout <secs>",
                "With add: run timeout in seconds (1–86400; default: 1800)",
            ),
            opt("list", "List schedules and daemon status (default)"),
            opt("show <id>", "Show a schedule and its 5 most recent runs"),
            opt("pause <id>", "Pause future runs"),
            opt("resume <id>", "Resume a paused schedule"),
            opt("delete <id>", "Delete future runs (keeps history)"),
            opt("run <id>", "Queue one run immediately"),
            opt("history <id>", "Show run history and session IDs"),
            opt(
                "--limit <N>",
                "With history: max runs to show (1–100; default: 20)",
            ),
            opt("--json", "Output JSON"),
        ],
    ),
    row(
        "/memory",
        Configuration,
        "Memory settings, notes, and manager",
        "/memory [--json] [status|list|get|search|remember|forget|pin|unpin|consolidate|browse]",
        true,
        &[
            opt(
                "status",
                "Show settings and note counts (omit arg for menu)",
            ),
            opt("list", "List project notes (--user for preferences)"),
            opt(
                "get <key>",
                "Show one memory and revision (--revision N, --user)",
            ),
            opt("search <query...>", "Search stored memories"),
            opt(
                "remember <key> <text...>",
                "Save or update a @user preference",
            ),
            opt(
                "forget <key>",
                "Forget a memory, keeping history (--user for preference)",
            ),
            opt(
                "pin <key>",
                "Keep a memory through consolidation (--user for preference)",
            ),
            opt("unpin <key>", "Unpin a memory (--user for preference)"),
            opt(
                "consolidate",
                "Merge duplicate project notes and prune stale ones",
            ),
            opt("browse", "Open the memory manager"),
            opt(
                "--user",
                "Target @user preferences instead of project notes",
            ),
            opt("--revision <N>", "With get: view a specific revision"),
            opt("--json", "Output JSON"),
        ],
    ),
    row(
        "/trust",
        Configuration,
        "Trust this workspace's hooks, MCP servers, and settings",
        "/trust",
        false,
        &[],
    ),
    row(
        "/history",
        Conversation,
        "Show saved messages",
        "/history [archived]",
        false,
        &[opt(
            "archived",
            "Show cleared, rewound, and compacted messages",
        )],
    ),
    row(
        "/todo",
        Conversation,
        "Show the current todo list",
        "/todo",
        true,
        &[],
    ),
    row(
        "/retry",
        Conversation,
        "Continue a paused turn",
        "/retry",
        true,
        &[],
    ),
    row(
        "/compact",
        Context,
        "Summarize older context",
        "/compact",
        true,
        &[],
    ),
    row(
        "/cancel",
        Conversation,
        "Cancel a paused turn",
        "/cancel",
        true,
        &[],
    ),
    row(
        "/undo",
        Conversation,
        "Undo recent turn(s) and restore files",
        "/undo [N]",
        true,
        &[opt("N", "Turns to undo (default: 1)")],
    ),
    row(
        "/rewind",
        Conversation,
        "Edit last message and restore its files",
        "/rewind [--keep-files]",
        true,
        &[opt("--keep-files", "Keep file edits from the rewound turn")],
    ),
    row(
        "/clear",
        Conversation,
        "Archive this chat and start fresh",
        "/clear",
        true,
        &[],
    ),
    row(
        "/attach",
        Conversation,
        "Attach a workspace file",
        "/attach PATH",
        true,
        &[opt("PATH", "Workspace file to send")],
    ),
    row(
        "/image",
        Conversation,
        "Attach an image (PNG, JPEG, GIF, WebP)",
        "/image PATH [message]",
        false,
        &[
            opt("PATH", "Image file path (or drag-and-drop into prompt)"),
            opt("message", "Optional prompt text to send with the image"),
        ],
    ),
    row(
        "/review",
        Conversation,
        "Review a PR, branch, or local changes (panel or single reviewer)",
        "/review [--panel|--models m1,m2,...|--current] [PR|URL|BRANCH|lesson TEXT]",
        false,
        &[
            opt(
                "--panel",
                "Pick models interactively in run order for a panel review (alias: panel)",
            ),
            opt(
                "--models m1,m2,...",
                "Run a sequential review across comma-separated models (profile/model or id)",
            ),
            opt(
                "--current",
                "Review in place on the active session model (alias: --single)",
            ),
            opt("PR", "PR number like 37 or #37 (omit for uncommitted diff)"),
            opt("URL", "GitHub pull request URL"),
            opt("BRANCH", "Branch, tag, or commit vs default branch"),
            opt("lesson TEXT", "Add a rule to .buildog/review.md"),
        ],
    ),
    row(
        "/tasks",
        Session,
        "List subagents and inspect transcripts",
        "/tasks",
        true,
        &[],
    ),
    row(
        "/fork",
        Session,
        "Fork this conversation into a new session",
        "/fork [title]",
        false,
        &[opt("title", "Optional title for the forked session")],
    ),
    row(
        "/theme",
        Configuration,
        "Switch terminal color theme (obsidian, tokyonight, catppuccin, nord, daylight)",
        "/theme [name]",
        false,
        &[opt(
            "name",
            "Theme preset: obsidian, tokyonight, catppuccin, nord, or daylight",
        )],
    ),
    row("/exit", Session, "Save and exit", "/exit", false, &[]),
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
