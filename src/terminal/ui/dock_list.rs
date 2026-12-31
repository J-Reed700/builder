//! The look of the lists that open around the composer: the tools of a turn
//! and the agents. A quiet header, then one row each: a mark, a name, what is
//! known about it, and its time at the right edge. The first two cells are for
//! the cursor, as in every other list.

use super::theme::{Color, Theme};
use crate::terminal::input::layout::ellipsize;
use unicode_width::UnicodeWidthStr;

/// Paints the rows of a list `width` cells wide.
#[derive(Clone, Copy)]
pub struct DockList {
    pub width: usize,
    pub theme: Theme,
    pub styled: bool,
}

/// One row. All of it is plain text on a single line.
pub struct ListRow<'a> {
    pub selected: bool,
    pub mark: &'a str,
    pub mark_color: Color,
    pub title: &'a str,
    pub detail: &'a str,
    pub time: &'a str,
}

impl DockList {
    /// `title`, what the rows add up to, and the key that closes the list.
    pub fn header(self, title: &str, summary: &str, key: &str) -> String {
        let theme = self.theme;
        let room = self.width.saturating_sub(title.width() + 6 + key.width());
        let summary = ellipsize(summary, room);
        let left = format!(
            "  {}  {}",
            theme.paint_fg_bold(theme.palette.title, title, self.styled),
            theme.muted_styled(&summary, self.styled)
        );
        let used = 4 + title.width() + summary.width();
        self.justify(&left, used, &theme.muted_styled(key, self.styled), key)
    }

    /// The time always fits; the detail gives way first, then the title.
    pub fn row(self, row: &ListRow<'_>) -> String {
        let theme = self.theme;
        let lead = 3 + row.mark.width();
        let gap = if row.time.is_empty() { 0 } else { 2 };
        let room = self.width.saturating_sub(lead + gap + row.time.width());
        let title = ellipsize(row.title, room);
        let detail_room = room.saturating_sub(title.width() + 2);
        let detail = if detail_room < 4 {
            String::new()
        } else {
            ellipsize(row.detail, detail_room)
        };

        let cursor = if row.selected { "› " } else { "  " };
        let title_color = if row.selected {
            theme.palette.accent
        } else {
            theme.palette.title
        };
        let mut left = format!(
            "{}{} {}",
            theme.accent_styled(cursor, self.styled),
            theme.paint_fg(row.mark_color, row.mark, self.styled),
            theme.paint_fg(title_color, &title, self.styled)
        );
        let mut used = lead + title.width();
        if !detail.is_empty() {
            left.push_str("  ");
            left.push_str(&theme.muted_styled(&detail, self.styled));
            used += 2 + detail.width();
        }
        let time = theme.muted_styled(row.time, self.styled);
        self.justify(&left, used, &time, row.time)
    }

    /// A line about rows that are not shown.
    pub fn note(self, text: &str) -> String {
        let text = ellipsize(text, self.width.saturating_sub(2));
        format!("  {}", self.theme.muted_styled(&text, self.styled))
    }

    fn justify(self, left: &str, left_width: usize, right: &str, plain_right: &str) -> String {
        if plain_right.is_empty() {
            return left.to_owned();
        }
        let gap = self.width.saturating_sub(left_width + plain_right.width());
        format!("{left}{}{right}", " ".repeat(gap))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_end_at_the_right_edge_and_keep_their_time() {
        for width in [24, 40, 100] {
            let list = DockList {
                width,
                theme: Theme::dark_truecolor(),
                styled: false,
            };
            let row = list.row(&ListRow {
                selected: true,
                mark: "✓",
                mark_color: list.theme.palette.success,
                title: "Read file",
                detail: "src/a/very/long/path/that/does/not/fit/in/forty/cells.rs",
                time: "24ms",
            });
            assert_eq!(row.width(), width, "{row}");
            assert!(row.starts_with("› ✓ Read file") && row.ends_with("24ms"));
            let header = list.header("Tools", "2 completed", "^O hide");
            assert_eq!(header.width(), width, "{header}");
            assert!(header.starts_with("  Tools") && header.ends_with("^O hide"));
        }
    }
}
