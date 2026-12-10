use super::panel;
use crate::presentation::command_table::{COMMANDS, Group};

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

#[cfg(test)]
mod tests {
    use super::help;
    use crate::presentation::command_table::COMMANDS;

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
