//! The todo board: the agent's ordered plan, redrawn whenever it changes.
use super::{safe, theme};
use builder_core::domain::todo::{Item, List, Status};
use console::style;

const INDENT: &str = "    ";
/// Marker column plus a space, after `INDENT`.
const ITEM_INDENT: &str = "      ";

/// Styled board lines, each already indented, wrapped to `width` columns.
pub fn board(list: &List, width: usize) -> Vec<String> {
    let mut lines = vec![header(list)];
    for item in &list.items {
        lines.extend(item_lines(item, width));
    }
    lines
}

/// What moved from `previous` to `list`, as board lines. When `list` has the
/// same items in the same order, the header and the items whose status
/// changed, or nothing when none did; otherwise, a new plan, the whole board.
pub fn changes(previous: Option<&List>, list: &List, width: usize) -> Vec<String> {
    let Some(previous) = previous.filter(|previous| same_plan(previous, list)) else {
        return board(list, width);
    };
    let moved = previous
        .items
        .iter()
        .zip(&list.items)
        .filter(|(old, new)| old.status != new.status)
        .flat_map(|(_, new)| item_lines(new, width))
        .collect::<Vec<_>>();
    if moved.is_empty() {
        return moved;
    }
    std::iter::once(header(list)).chain(moved).collect()
}

/// Whether `a` and `b` hold the same items in the same order, whatever each
/// item's status.
fn same_plan(a: &List, b: &List) -> bool {
    a.items.len() == b.items.len()
        && a.items
            .iter()
            .zip(&b.items)
            .all(|(x, y)| x.content.trim() == y.content.trim())
}

fn header(list: &List) -> String {
    let total = list.items.len();
    let progress = match total {
        0 => "cleared".to_owned(),
        _ if list.is_finished() => format!("all {total} done"),
        _ => format!("{} of {total} done", list.completed()),
    };
    format!(
        "{INDENT}{}  {}",
        theme::accent("Todo"),
        theme::muted(&progress)
    )
}

/// One item's lines: its status marker, then its text wrapped beneath.
fn item_lines(item: &Item, width: usize) -> Vec<String> {
    let text_width = width.saturating_sub(ITEM_INDENT.len() + 2).max(12);
    let (marker, paint): (String, fn(&str) -> String) = match item.status {
        Status::Completed => (theme::success("✓"), done),
        Status::InProgress => (theme::accent("▸"), active),
        Status::Pending => (theme::muted("○"), plain),
    };
    let wrapped = crate::terminal::input::layout::wrap(&safe(item.content.trim()), text_width);
    wrapped
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let lead = if index == 0 { &marker } else { " " };
            format!("{ITEM_INDENT}{lead} {}", paint(line))
        })
        .collect()
}

fn done(text: &str) -> String {
    style(text).dim().strikethrough().to_string()
}
fn active(text: &str) -> String {
    style(text).bold().to_string()
}
fn plain(text: &str) -> String {
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_lines(list: &List, width: usize) -> Vec<String> {
        board(list, width)
            .iter()
            .map(|line| console::strip_ansi_codes(line).into_owned())
            .collect()
    }

    #[test]
    fn board_marks_each_status_and_counts_progress() {
        let list = List {
            items: vec![
                Item {
                    content: "Read the composer".into(),
                    status: Status::Completed,
                },
                Item {
                    content: "Add the /compact command".into(),
                    status: Status::InProgress,
                },
                Item {
                    content: "Render the divider".into(),
                    status: Status::Pending,
                },
            ],
        };
        assert_eq!(
            plain_lines(&list, 80),
            [
                "    Todo  1 of 3 done",
                "      ✓ Read the composer",
                "      ▸ Add the /compact command",
                "      ○ Render the divider",
            ]
        );
    }

    #[test]
    fn long_items_wrap_under_their_text_and_control_bytes_are_removed() {
        let list = List {
            items: vec![Item {
                content: "wire the repository port \x1b[31mto the summaries table and the service"
                    .into(),
                status: Status::Pending,
            }],
        };
        let lines = plain_lines(&list, 34);
        assert!(lines.len() > 2, "{lines:?}");
        assert!(lines[2].starts_with("        "), "{lines:?}");
        assert!(lines.iter().all(|line| !line.contains("[31m")), "{lines:?}");
    }

    fn list(steps: &[(&str, Status)]) -> List {
        List {
            items: steps
                .iter()
                .map(|(content, status)| Item {
                    content: (*content).into(),
                    status: *status,
                })
                .collect(),
        }
    }

    fn stripped(lines: Vec<String>) -> Vec<String> {
        lines
            .iter()
            .map(|line| console::strip_ansi_codes(line).into_owned())
            .collect()
    }

    #[test]
    fn a_step_that_moves_shows_only_the_items_that_changed() {
        use Status::*;
        let before = list(&[("read", InProgress), ("edit", Pending), ("test", Pending)]);
        let after = list(&[("read", Completed), ("edit", InProgress), ("test", Pending)]);
        assert_eq!(
            stripped(changes(Some(&before), &after, 80)),
            ["    Todo  1 of 3 done", "      ✓ read", "      ▸ edit"]
        );
        assert!(changes(Some(&after), &after, 80).is_empty());
    }

    #[test]
    fn a_new_plan_or_the_first_shows_the_whole_board() {
        use Status::*;
        let before = list(&[("read", Completed), ("edit", InProgress)]);
        let replanned = list(&[("read", Completed), ("edit", InProgress), ("test", Pending)]);
        assert_eq!(
            changes(Some(&before), &replanned, 80),
            board(&replanned, 80)
        );
        assert_eq!(changes(None, &before, 80), board(&before, 80));
    }

    #[test]
    fn empty_and_finished_lists_say_so() {
        assert_eq!(plain_lines(&List::default(), 80), ["    Todo  cleared"]);
        let finished = List {
            items: vec![Item {
                content: "ship".into(),
                status: Status::Completed,
            }],
        };
        assert_eq!(plain_lines(&finished, 80)[0], "    Todo  all 1 done");
    }
}
