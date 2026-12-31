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

/// One documented argument or flag of a command, as shown by its help panel
/// and used to drive subcommand autocomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgOption {
    /// How the argument is written, e.g. `archived` or `--keep-files`.
    pub term: &'static str,
    /// What it does, in one line.
    pub description: &'static str,
    /// Subcommand completions inserted after `<cmd> ` for the composer palette:
    /// each entry is `(arg, trailing_space)`. Empty for placeholder arguments.
    pub completions: &'static [(&'static str, bool)],
}

/// One subcommand completion entry derived from [`Command::options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubcommandOption {
    pub arg: &'static str,
    pub trailing_space: bool,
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

    /// Subcommand completions driven directly from [`Self::options`].
    pub fn subcommands(&self) -> Vec<SubcommandOption> {
        let mut out = Vec::new();
        for option in self.options {
            for &(arg, trailing_space) in option.completions {
                out.push(SubcommandOption {
                    arg,
                    trailing_space,
                    description: option.description,
                });
            }
        }
        out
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
    ArgOption {
        term,
        description,
        completions: &[],
    }
}

const fn opt_sub(
    term: &'static str,
    description: &'static str,
    completions: &'static [(&'static str, bool)],
) -> ArgOption {
    ArgOption {
        term,
        description,
        completions,
    }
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
            opt_sub(
                "--no-switch",
                "Select without asking the server to load it first",
                &[("--no-switch", true)],
            ),
            opt_sub("--lazy", "Alias for --no-switch", &[("--lazy", true)]),
            opt_sub(
                "--save",
                "Save the chosen model to config.toml",
                &[("--save", true)],
            ),
            opt_sub(
                "reset",
                "Revert session model to config.toml",
                &[("reset", false)],
            ),
            opt_sub(
                "save",
                "Save the active model to config.toml",
                &[("save", false)],
            ),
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
            opt_sub(
                "none",
                "Disable reasoning (omit arg to view current)",
                &[("none", false)],
            ),
            opt_sub("minimal", "Minimal reasoning", &[("minimal", false)]),
            opt_sub("low", "Low reasoning", &[("low", false)]),
            opt_sub("medium", "Medium reasoning", &[("medium", false)]),
            opt_sub("high", "High reasoning", &[("high", false)]),
            opt_sub("xhigh", "Extra-high reasoning", &[("xhigh", false)]),
            opt_sub("max", "Maximum reasoning", &[("max", false)]),
            opt_sub("unset", "Use the model's default", &[("unset", false)]),
            opt_sub("auto", "Alias for unset", &[("auto", false)]),
        ],
    ),
    row(
        "/approval",
        Configuration,
        "Show or change approval mode",
        "/approval [ask|read-only|trust]",
        false,
        &[
            opt_sub(
                "ask",
                "Ask before edits and commands (omit arg to view)",
                &[("ask", false)],
            ),
            opt_sub("read-only", "Read-only tools only", &[("read-only", false)]),
            opt_sub(
                "trust",
                "Auto-approve edits and commands",
                &[("trust", false)],
            ),
        ],
    ),
    row(
        "/plan",
        Configuration,
        "Toggle plan mode or auto-execute a plan",
        "/plan [on|off|execute [--auto [--max-cycles N] [instructions]]|status]",
        true,
        &[
            opt_sub(
                "on",
                "Enter read-only plan mode (uses routing.planner)",
                &[("on", false)],
            ),
            opt_sub("off", "Leave plan mode and allow edits", &[("off", false)]),
            opt_sub(
                "execute",
                "Leave plan mode and start implementing",
                &[("execute", false)],
            ),
            opt_sub(
                "--auto",
                "With execute: run automated implement/review cycles",
                &[("execute --auto", false)],
            ),
            opt_sub(
                "--max-cycles N",
                "With execute --auto: max review cycles (1–10)",
                &[("execute --auto --max-cycles", true)],
            ),
            opt("instructions", "With execute --auto: extra prompt text"),
            opt_sub(
                "status",
                "Show whether plan mode is on",
                &[("status", false)],
            ),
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
            opt_sub(
                "planner <target|unset>",
                "Model or profile/model for plan mode (omit args for menu)",
                &[("planner", true)],
            ),
            opt_sub(
                "implementer <target|unset>",
                "Model or profile/model for implementation",
                &[("implementer", true)],
            ),
            opt_sub(
                "reviewer <target|unset>",
                "Model or profile/model for reviews and escalation",
                &[("reviewer", true)],
            ),
            opt_sub(
                "small <target|unset>",
                "Model or profile/model for compaction and memory",
                &[("small", true)],
            ),
            opt_sub(
                "panel [m1,m2,...|unset]",
                "Ordered models for sequential /review (omit args for picker)",
                &[("panel", false)],
            ),
            opt_sub(
                "tune [role]",
                "Tune per-model reasoning, budget, and sampling settings",
                &[("tune", false)],
            ),
            opt_sub(
                "stall on|off",
                "Escalate to reviewer on repeated stalls",
                &[("stall on", false), ("stall off", false)],
            ),
            opt_sub(
                "cycles N",
                "Max review cycles for /plan execute --auto (1–10)",
                &[("cycles", true)],
            ),
            opt_sub(
                "reset",
                "Revert session routing to config.toml",
                &[("reset", false)],
            ),
            opt_sub(
                "save",
                "Save session routing to config.toml",
                &[("save", false)],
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
            opt("lesson TEXT", "Add a rule to .builder/review.md"),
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

/// Typed representation of every built-in slash command dispatched by the
/// interactive REPL. Adding a command to [`COMMANDS`] requires a variant here
/// and an exhaustive arm in the REPL dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCommand<'a> {
    Help(&'a str),
    Exit,
    Tasks,
    Trust,
    Settings,
    Status,
    Cost,
    History { archived: bool },
    Todo,
    Cancel,
    Compact,
    Clear,
    Retry,
    Schedule(&'a str),
    Memory(&'a str),
    Model(&'a str),
    Set(&'a str),
    Profile(&'a str),
    Connect(&'a str),
    Approval(&'a str),
    Plan(&'a str),
    Escalate(&'a str),
    Effort(&'a str),
    Routing(&'a str),
    Theme(&'a str),
    Rewind(&'a str),
    Undo(&'a str),
    Fork(&'a str),
    Attach(&'a str),
    Review(&'a str),
    Image(&'a str),
}

impl<'a> SlashCommand<'a> {
    /// Parse a trimmed input line into a typed built-in [`SlashCommand`].
    /// Returns `None` for ordinary prompts, custom workspace commands, or
    /// malformed/unknown slash invocations (which fall through to
    /// `unknown_command`).
    pub fn parse(line: &'a str) -> Option<Self> {
        let exact = match line {
            "/exit" | "/quit" => Some(Self::Exit),
            "/tasks" => Some(Self::Tasks),
            "/trust" => Some(Self::Trust),
            "/settings" | "/pipeline" => Some(Self::Settings),
            "/status" => Some(Self::Status),
            "/cost" => Some(Self::Cost),
            "/history" => Some(Self::History { archived: false }),
            "/history archived" => Some(Self::History { archived: true }),
            "/todo" => Some(Self::Todo),
            "/cancel" => Some(Self::Cancel),
            "/compact" => Some(Self::Compact),
            "/clear" => Some(Self::Clear),
            "/retry" => Some(Self::Retry),
            _ => None,
        };
        if exact.is_some() {
            return exact;
        }
        if let Some(args) = arguments(line, "/help") {
            return Some(Self::Help(args));
        }
        if arguments(line, "/schedule").is_some() {
            return Some(Self::Schedule(line));
        }
        if let Some(args) = arguments(line, "/memory") {
            return Some(Self::Memory(args));
        }
        if let Some(args) = arguments(line, "/model") {
            return Some(Self::Model(args));
        }
        if let Some(args) = arguments(line, "/set") {
            return Some(Self::Set(args));
        }
        if let Some(args) = arguments(line, "/profile") {
            return Some(Self::Profile(args));
        }
        if let Some(args) = arguments(line, "/connect") {
            return Some(Self::Connect(args));
        }
        if let Some(args) = arguments(line, "/approval") {
            return Some(Self::Approval(args));
        }
        if let Some(args) = arguments(line, "/plan") {
            return Some(Self::Plan(args));
        }
        if let Some(args) = arguments(line, "/escalate") {
            return Some(Self::Escalate(args));
        }
        if let Some(args) = arguments(line, "/effort") {
            return Some(Self::Effort(args));
        }
        if let Some(args) = arguments(line, "/routing") {
            return Some(Self::Routing(args));
        }
        if let Some(args) = arguments(line, "/theme") {
            return Some(Self::Theme(args));
        }
        if arguments(line, "/rewind").is_some() {
            return Some(Self::Rewind(line));
        }
        if arguments(line, "/undo").is_some() {
            return Some(Self::Undo(line));
        }
        if let Some(args) = arguments(line, "/fork") {
            return Some(Self::Fork(args));
        }
        if let Some(path) = line.strip_prefix("/attach ")
            && !line.contains('\n')
        {
            return Some(Self::Attach(path.trim()));
        }
        if let Some(args) = arguments(line, "/review") {
            return Some(Self::Review(args));
        }
        if let Some(args) = arguments(line, "/image") {
            return Some(Self::Image(args));
        }
        None
    }

    /// Canonical table name for this command (matches [`Command::name`]).
    pub const fn canonical_name(self) -> &'static str {
        match self {
            Self::Help(_) => "/help",
            Self::Exit => "/exit",
            Self::Tasks => "/tasks",
            Self::Trust => "/trust",
            Self::Settings => "/settings",
            Self::Status => "/status",
            Self::Cost => "/cost",
            Self::History { .. } => "/history",
            Self::Todo => "/todo",
            Self::Cancel => "/cancel",
            Self::Compact => "/compact",
            Self::Clear => "/clear",
            Self::Retry => "/retry",
            Self::Schedule(_) => "/schedule",
            Self::Memory(_) => "/memory",
            Self::Model(_) => "/model",
            Self::Set(_) => "/set",
            Self::Profile(_) => "/profile",
            Self::Connect(_) => "/connect",
            Self::Approval(_) => "/approval",
            Self::Plan(_) => "/plan",
            Self::Escalate(_) => "/escalate",
            Self::Effort(_) => "/effort",
            Self::Routing(_) => "/routing",
            Self::Theme(_) => "/theme",
            Self::Rewind(_) => "/rewind",
            Self::Undo(_) => "/undo",
            Self::Fork(_) => "/fork",
            Self::Attach(_) => "/attach",
            Self::Review(_) => "/review",
            Self::Image(_) => "/image",
        }
    }
}

/// The arguments of `line` when it is the command `name`: what follows the
/// name, from the space on.
pub fn arguments<'l>(line: &'l str, name: &str) -> Option<&'l str> {
    let rest = line.strip_prefix(name)?;
    (rest.is_empty() || rest.starts_with(' ')).then_some(rest)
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

    #[test]
    fn slash_command_parser_matches_every_command_and_alias_in_the_table() {
        for command in COMMANDS {
            let sample = if command.name == "/attach" {
                "/attach src/lib.rs"
            } else {
                command.name
            };
            let parsed = SlashCommand::parse(sample)
                .unwrap_or_else(|| panic!("{} failed to parse", command.name));
            assert_eq!(parsed.canonical_name(), command.name);
        }
        for &(alias, target) in ALIASES {
            let parsed = SlashCommand::parse(alias)
                .unwrap_or_else(|| panic!("alias {alias} failed to parse"));
            assert_eq!(parsed.canonical_name(), target);
        }
        assert_eq!(arguments("/model", "/model"), Some(""));
        assert_eq!(arguments("/model qwen", "/model"), Some(" qwen"));
        assert_eq!(arguments("/settings", "/set"), None);
        assert_eq!(arguments("/models", "/model"), None);
        assert_eq!(arguments("hello /model", "/model"), None);
        assert_eq!(SlashCommand::parse("/attach"), None);
        assert_eq!(SlashCommand::parse("/attach a\nb"), None);
        assert_eq!(
            SlashCommand::parse("/history archived"),
            Some(SlashCommand::History { archived: true })
        );
        assert_eq!(SlashCommand::parse("/status extra"), None);
        assert_eq!(SlashCommand::parse("/unknown"), None);
    }
}
