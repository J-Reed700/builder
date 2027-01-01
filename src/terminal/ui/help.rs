use super::panel;
use crate::presentation::command_table::{self, ALIASES, COMMANDS, Command, Group};

/// A parsed interactive help invocation from a slash line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpRequest {
    /// `/help` with no argument: render the full overview panel.
    Overview,
    /// `/help <cmd>`, `<cmd> help`, `<cmd> --help`, `<cmd> -h`, or
    /// `<cmd> <subcommand> --help|-h`.
    Detail(&'static Command),
    /// `/help <unknown>`: tell the user the command does not exist.
    Unknown(String),
}

/// Commands whose first argument is a subcommand/role name, so
/// `<cmd> <subcmd> --help` / `-h` also opens the command's help panel without
/// interfering with free-text arguments (like `/image PATH msg` or `/review lesson ...`).
const SUBCOMMAND_HELP_COMMANDS: &[&str] = &[
    "/model",
    "/plan",
    "/routing",
    "/set",
    "/schedule",
    "/memory",
];

fn is_help_flag(token: &str) -> bool {
    matches!(token.to_ascii_lowercase().as_str(), "--help" | "-h")
}

fn is_help_word(token: &str) -> bool {
    token.eq_ignore_ascii_case("help") || is_help_flag(token)
}

/// Parse any interactive help invocation from a trimmed input line.
///
/// Recognizes:
/// - `/help` (overview)
/// - `/help <command>` (case-insensitive, bare or slash-prefixed, or alias)
/// - `<command> help`, `<command> --help`, `<command> -h`
/// - `<command> <subcommand> --help` / `-h` for subcommand-structured commands
///
/// Ordinary prompts and non-help invocations return `None`.
pub fn parse_help_request(line: &str) -> Option<HelpRequest> {
    let line = line.trim();
    if !line.starts_with('/') {
        return None;
    }
    let mut parts = line.split_whitespace();
    let head = parts.next()?;
    let rest: Vec<&str> = parts.collect();

    if head.eq_ignore_ascii_case("/help") {
        return match rest.as_slice() {
            [] => Some(HelpRequest::Overview),
            [only] if is_help_word(only) => Some(HelpRequest::Detail(
                command_table::find("/help").expect("/help is in COMMANDS"),
            )),
            [target] => match find_for_help(target) {
                Some(command) => Some(HelpRequest::Detail(command)),
                None => Some(HelpRequest::Unknown((*target).to_owned())),
            },
            _ => Some(HelpRequest::Unknown(rest.join(" "))),
        };
    }

    let command = find_for_help(head)?;
    match rest.as_slice() {
        [only] if is_help_word(only) => Some(HelpRequest::Detail(command)),
        [_, flag] if is_help_flag(flag) && SUBCOMMAND_HELP_COMMANDS.contains(&command.name) => {
            Some(HelpRequest::Detail(command))
        }
        _ => None,
    }
}

/// The `/help` panel: commands grouped by what they do, then the editing keys.
/// The commands come from the one command table, which also feeds the
/// composer's `/` menu and the remote palette.
pub fn help(width: usize) -> String {
    let mut rows = Vec::new();
    for group in Group::ALL {
        rows.push(panel::section(group.title()));
        rows.extend(
            COMMANDS
                .iter()
                .filter(|command| command.group == group)
                .map(|command| panel::field(command.usage, command.summary)),
        );
    }
    rows.push(panel::note(
        "Run /help <command> or `<command> --help` for full options.",
    ));
    rows.extend([
        panel::section("Editing"),
        panel::field("enter", "Send message"),
        panel::field("alt+enter", "New line (or ctrl+j)"),
        panel::field("ctrl+g", "Open draft in $EDITOR"),
        panel::field("ctrl+v", "Paste from clipboard (macOS)"),
        panel::field("ctrl+z ctrl+y", "Undo / redo"),
        panel::field("ctrl+w ctrl+u", "Delete word / clear draft"),
        panel::field("@file", "Attach a workspace file via picker"),
        panel::section("Navigation"),
        panel::field("up down", "Move lines, or browse history when empty"),
        panel::field("ctrl+p ctrl+n", "Browse history"),
        panel::field("ctrl+r", "Reverse history search"),
        panel::field("pgup pgdn", "Scroll transcript up / down"),
        panel::field("/", "Command menu (tab/enter picks, esc closes)"),
        panel::field("ctrl+k", "Command palette"),
        panel::field(
            "ctrl+b",
            "Toggle sidebar (or send active subagent to background)",
        ),
        panel::field("ctrl+t", "Toggle subagent dock"),
        panel::field("ctrl+o", "Toggle tool log"),
        panel::field("ctrl+c", "Pause response (send a follow-up to redirect)"),
        panel::section("Notes"),
        panel::note("Edits and commands ask for approval unless --auto is set."),
        panel::note("Large pastes fold in the box; full text is sent on enter."),
        panel::note("All messages save automatically; rewound turns stay in /history archived."),
        panel::note("You can send a message while compacting to queue it."),
    ]);
    panel::render(
        "Help",
        concat!("buildog ", env!("CARGO_PKG_VERSION")),
        &rows,
        width,
    )
}

/// The `/help <name>` panel: what a command does and every argument, flag,
/// subcommand, key, or preset it accepts. Generated from the shared command
/// table plus live catalogs in `builder-config` so nothing can drift.
pub fn command_detail(command: &Command, width: usize) -> String {
    let mut rows = vec![
        panel::field("What it does", command.summary),
        panel::field("Usage", command.usage),
    ];
    let aliases = command_table::aliases_of(command.name);
    if !aliases.is_empty() {
        rows.push(panel::field("Aliases", aliases.join(", ")));
    }
    if command.options.is_empty() {
        rows.push(panel::field("Arguments", "Takes no arguments."));
    } else {
        rows.push(panel::section("Options & arguments"));
        for option in command.options {
            rows.push(panel::field(option.term, option.description));
        }
    }
    match command.name {
        "/set" => {
            rows.push(panel::section("Supported keys"));
            for (key, description) in builder_config::supported_keys() {
                rows.push(panel::field(*key, *description));
            }
            let pipeline_keys = builder_config::PipelineSettings::keys();
            if !pipeline_keys.is_empty() {
                rows.push(panel::section("Pipeline keys (pipeline.<key>)"));
                rows.push(panel::note(pipeline_keys.join(", ")));
            }
        }
        "/connect" => {
            rows.push(panel::section("Built-in presets"));
            for preset in builder_config::all_presets() {
                let label = if preset.aliases.is_empty() {
                    preset.id.to_owned()
                } else {
                    format!("{} ({})", preset.id, preset.aliases.join(", "))
                };
                rows.push(panel::field(label, preset.description));
            }
        }
        _ => {}
    }
    panel::render(command.name, command.usage, &rows, width)
}

/// Resolve a command name for `/help <name>` or `<command> help`. Accepts the
/// slash-prefixed name, the bare word, and the table's aliases, case-insensitively.
pub fn find_for_help(name: &str) -> Option<&'static Command> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let lowered = name.to_ascii_lowercase();
    let prefixed = if lowered.starts_with('/') {
        lowered
    } else {
        format!("/{lowered}")
    };
    // The table's alias list is the one source for alias names, so a new
    // alias is resolved by help without touching this function.
    let target = ALIASES
        .iter()
        .find_map(|(alias, target)| (*alias == prefixed).then_some(*target))
        .unwrap_or(prefixed.as_str());
    command_table::find(target)
}

#[cfg(test)]
mod tests {
    use super::{HelpRequest, command_detail, find_for_help, help, parse_help_request};
    use crate::presentation::command_table::{COMMANDS, find};

    #[test]
    fn detail_panels_list_every_documented_option_and_dynamic_catalog() {
        for command in COMMANDS {
            // Wide enough that no summary, usage or description wraps, so the
            // single-line checks below read the panel as one flat document.
            let panel = console::strip_ansi_codes(&command_detail(command, 500)).into_owned();
            assert!(panel.contains(command.summary), "{panel}");
            assert!(panel.contains(command.usage), "{panel}");
            for option in command.options {
                assert!(panel.contains(option.term), "{panel}");
                assert!(panel.contains(option.description), "{panel}");
            }
        }
        let empty =
            console::strip_ansi_codes(&command_detail(find("/clear").unwrap(), 500)).into_owned();
        assert!(empty.contains("Takes no arguments"), "{empty}");

        // Aliases appear on the commands that have them.
        let exit_panel =
            console::strip_ansi_codes(&command_detail(find("/exit").unwrap(), 500)).into_owned();
        assert!(exit_panel.contains("/quit"), "{exit_panel}");
        let settings_panel =
            console::strip_ansi_codes(&command_detail(find("/settings").unwrap(), 500))
                .into_owned();
        assert!(settings_panel.contains("/pipeline"), "{settings_panel}");

        // `/set help` lists every key from `builder_config::supported_keys()`
        // and every active key from `PipelineSettings::keys()`.
        let set_panel =
            console::strip_ansi_codes(&command_detail(find("/set").unwrap(), 500)).into_owned();
        for (key, _) in builder_config::supported_keys() {
            assert!(
                set_panel.contains(key),
                "`/set` detail panel omits key {key:?}"
            );
        }
        for key in builder_config::PipelineSettings::keys() {
            assert!(
                set_panel.contains(&key),
                "`/set` detail panel omits pipeline key {key:?}"
            );
        }

        // `/connect help` lists every built-in preset from `builder_config::all_presets()`.
        let connect_panel =
            console::strip_ansi_codes(&command_detail(find("/connect").unwrap(), 500)).into_owned();
        for preset in builder_config::all_presets() {
            assert!(
                connect_panel.contains(preset.id),
                "`/connect` detail panel omits preset {:?}",
                preset.id
            );
        }
    }

    #[test]
    fn help_resolves_bare_words_case_insensitively_and_aliases() {
        assert!(find_for_help("help").is_some());
        assert!(find_for_help("/help").is_some());
        assert_eq!(find_for_help("PLAN").unwrap().name, "/plan");
        assert_eq!(find_for_help("/Model").unwrap().name, "/model");
        assert_eq!(find_for_help("quit").unwrap().name, "/exit");
        assert_eq!(find_for_help("QUIT").unwrap().name, "/exit");
        assert_eq!(find_for_help("pipeline").unwrap().name, "/settings");
        assert!(find_for_help("nosuchcommand").is_none());
        assert!(find_for_help("").is_none());
    }

    #[test]
    fn parse_help_request_handles_all_help_forms_for_every_command() {
        assert_eq!(parse_help_request("/help"), Some(HelpRequest::Overview));
        assert_eq!(parse_help_request("/HELP"), Some(HelpRequest::Overview));
        assert_eq!(
            parse_help_request("/help unknown"),
            Some(HelpRequest::Unknown("unknown".into()))
        );
        for command in COMMANDS {
            for form in [
                format!("{} help", command.name),
                format!("{} --help", command.name),
                format!("{} -h", command.name),
                format!("/help {}", command.name),
                format!("/help {}", command.name.trim_start_matches('/')),
            ] {
                assert_eq!(
                    parse_help_request(&form),
                    Some(HelpRequest::Detail(command)),
                    "{form:?} did not open help for {}",
                    command.name
                );
            }
        }
        // Aliases work with help, --help, -h.
        for form in ["/quit --help", "/pipeline -h", "/help quit"] {
            assert!(matches!(
                parse_help_request(form),
                Some(HelpRequest::Detail(_))
            ));
        }
        // Subcommand --help/-h opens the command's help panel.
        for (line, expected) in [
            ("/plan execute --help", "/plan"),
            ("/schedule add -h", "/schedule"),
            ("/memory get --help", "/memory"),
            ("/set unset --help", "/set"),
            ("/routing planner -h", "/routing"),
        ] {
            assert_eq!(
                parse_help_request(line),
                Some(HelpRequest::Detail(find(expected).unwrap())),
                "{line:?}"
            );
        }
        // Ordinary commands and free-text prompts are never intercepted.
        for non_help in [
            "help me with this",
            "/plan execute --auto",
            "/review lesson help me check edges",
            "/image /tmp/a.png --help",
            "/schedule every 1h remind me --help",
            "/unknown --help",
        ] {
            assert_eq!(parse_help_request(non_help), None, "{non_help:?}");
        }
    }

    #[test]
    fn help_is_generated_from_the_command_table() {
        let panel = console::strip_ansi_codes(&help(200)).into_owned();
        for command in COMMANDS {
            let line = panel
                .lines()
                .find(|line| line.contains(command.usage))
                .unwrap_or_else(|| panic!("{} is missing from /help:\n{panel}", command.name));
            assert!(line.contains(command.summary), "{line}");
        }
        let listed: std::collections::BTreeSet<&str> = panel
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix('/'))
            // The `/` row documents the command menu itself, not a command.
            .filter(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()))
            .map(|line| line.split_whitespace().next().unwrap_or_default())
            .collect();
        let table: std::collections::BTreeSet<&str> = COMMANDS
            .iter()
            .map(|command| command.name.trim_start_matches('/'))
            .collect();
        assert_eq!(listed, table, "/help lists a command the table lacks");
        assert!(panel.contains("buildog "), "{panel}");
        for binding in [
            "ctrl+k",
            "ctrl+b",
            "ctrl+t",
            "ctrl+o",
            "ctrl+r",
            "ctrl+g",
            "@file",
            "pgup pgdn",
        ] {
            assert!(panel.contains(binding), "/help omits {binding}:\n{panel}");
        }
    }
}
