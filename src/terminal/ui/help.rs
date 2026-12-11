use super::panel;
use crate::presentation::command_table::{self, ALIASES, COMMANDS, Command, Group};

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
        "For a command's full options, run /help <command> or append help to any command.",
    ));
    rows.extend([
        panel::section("Editing"),
        panel::field("enter", "Send the message"),
        panel::field("alt+enter", "Insert a new line; ctrl+j does the same"),
        panel::field("ctrl+v", "Paste directly from the clipboard (macOS)"),
        panel::field("ctrl+z ctrl+y", "Undo and redo"),
        panel::field(
            "ctrl+w ctrl+u",
            "Delete the previous word, or clear the draft",
        ),
        panel::section("Moving around"),
        panel::field(
            "up down",
            "Move between draft lines; browse history from an empty draft",
        ),
        panel::field("ctrl+p ctrl+n", "Browse history from any draft"),
        panel::field(
            "/",
            "Open the command menu; tab or enter completes, esc closes",
        ),
        panel::field(
            "ctrl+c",
            "Pause a streaming response; a follow-up redirects it",
        ),
        panel::section("Good to know"),
        panel::note(
            "Edits and commands require approval unless --auto or --approval trust is set.",
        ),
        panel::note("Large pastes fold into one block; the full text is sent on enter."),
        panel::note(
            "Every message is saved automatically, and rewound turns stay in /history archived.",
        ),
        panel::note(
            "While context is compacting, enter the next message to queue it for sending when compaction finishes.",
        ),
    ]);
    panel::render(
        concat!("builder ", env!("CARGO_PKG_VERSION")),
        "commands and keys",
        &rows,
        width,
    )
}

/// The `/help <name>` panel: what a command does and what each of its
/// arguments and flags does. Generated from the same table as the main panel.
pub fn command_detail(command: &Command, width: usize) -> String {
    let mut rows = vec![panel::field("What it does", command.summary)];
    if command.options.is_empty() {
        rows.push(panel::field("Arguments", "Takes no arguments."));
    } else {
        for option in command.options {
            rows.push(panel::field(option.term, option.description));
        }
    }
    panel::render(command.name, command.usage, &rows, width)
}

/// Resolve a command name for `/help <name>` or `<command> help`. Accepts the
/// slash-prefixed name, the bare word, and the table's aliases.
pub fn find_for_help(name: &str) -> Option<&'static Command> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let prefixed = if name.starts_with('/') {
        name.to_owned()
    } else {
        format!("/{name}")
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
    use super::{command_detail, find_for_help, help};
    use crate::presentation::command_table::{COMMANDS, find};

    #[test]
    fn detail_panels_list_every_documented_option() {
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
    }

    #[test]
    fn help_resolves_bare_words_and_aliases() {
        assert!(find_for_help("help").is_some());
        assert!(find_for_help("/help").is_some());
        assert_eq!(find_for_help("quit").unwrap().name, "/exit");
        assert_eq!(find_for_help("pipeline").unwrap().name, "/settings");
        assert!(find_for_help("nosuchcommand").is_none());
        assert!(find_for_help("").is_none());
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
        assert!(panel.contains("builder "), "{panel}");
    }
}
