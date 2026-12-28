//! Pipe tables: rows are collected as they arrive and laid out whole when the
//! table ends, as columns if they fit and as one record per row if not.
use super::{BASE, Markdown, sp};
use crate::terminal::ui::stream::{Reflow, cells};

impl Markdown {
    pub(super) fn end_table(&mut self, width: usize, out: &mut String) {
        let rows = std::mem::take(&mut self.table);
        if rows.is_empty() {
            return;
        }
        match self.render_table(&rows, width) {
            Some(lines) => lines.iter().for_each(|l| out.push_str(&format!("{l}\n"))),
            None => {
                for row in &rows {
                    let text = self.inline(row, false);
                    out.push_str(&self.reflow.push(
                        &format!("{text}\n"),
                        width.saturating_sub(4).max(8),
                        BASE,
                    ));
                }
            }
        }
    }

    fn render_table(&self, rows: &[String], width: usize) -> Option<Vec<String>> {
        let header = split_row(&rows[0]);
        let delimiter = split_row(rows.get(1)?);
        let n = header.len();
        let valid = |c: &String| {
            let c = c.trim_matches(':');
            !c.is_empty() && c.chars().all(|ch| ch == '-')
        };
        if n == 0 || delimiter.len() != n || !delimiter.iter().all(valid) {
            return None;
        }
        let align: Vec<u8> = delimiter
            .iter()
            .map(|c| match (c.starts_with(':'), c.ends_with(':')) {
                (true, true) => b'c',
                (false, true) => b'r',
                _ => b'l',
            })
            .collect();
        let mut table: Vec<Vec<String>> = vec![header];
        for row in &rows[2..] {
            let mut cols = split_row(row);
            cols.resize(n, String::new());
            table.push(cols);
        }
        // The header is painted bold as a whole, so its cells carry no styles of their own.
        let styled: Vec<Vec<String>> = table
            .iter()
            .enumerate()
            .map(|(r, row)| row.iter().map(|c| self.inline(c, r == 0)).collect())
            .collect();
        let widest =
            |f: fn(&str) -> usize, c: usize| styled.iter().map(|r| f(&r[c])).max().unwrap_or(0);
        let longest_word = |s: &str| s.split(' ').map(cells).max().unwrap_or(0);
        let mut w: Vec<usize> = (0..n).map(|c| widest(cells, c).max(1)).collect();
        let floors: Vec<usize> = (0..n).map(|c| widest(longest_word, c).max(1)).collect();
        let avail = width.saturating_sub(4);
        let separators = 3 * (n - 1);
        // Shrink the widest column first, never below its longest word.
        while w.iter().sum::<usize>() + separators > avail {
            match (0..n).filter(|&c| w[c] > floors[c]).max_by_key(|&c| w[c]) {
                Some(c) => w[c] -= 1,
                None => break,
            }
        }
        if w.iter().sum::<usize>() + separators > avail {
            return Some(self.record_lines(&table, width));
        }
        let border = self.coloured(self.theme.palette.border, " │ ");
        let mut lines = Vec::new();
        for (r, row) in styled.iter().enumerate() {
            let wrapped: Vec<Vec<String>> = (0..n)
                .map(|c| {
                    let mut reflow = Reflow::default();
                    let mut text = reflow.push(&row[c], w[c], "");
                    text.push_str(&reflow.finish(w[c], ""));
                    // Each line stands alone: its styles end before the padding
                    // and the border, and begin again on the next line.
                    text.split('\n').map(str::to_owned).collect()
                })
                .collect();
            let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
            for i in 0..height {
                let mut parts = Vec::new();
                for c in 0..n {
                    let mut cell = wrapped[c].get(i).cloned().unwrap_or_default();
                    if r == 0 {
                        cell = self.paint("1", "22", &cell);
                    }
                    let gap = w[c].saturating_sub(cells(&cell));
                    parts.push(match align[c] {
                        b'r' => format!("{}{cell}", sp(gap)),
                        b'c' => format!("{}{cell}{}", sp(gap / 2), sp(gap - gap / 2)),
                        _ if c + 1 == n => cell,
                        _ => format!("{cell}{}", sp(gap)),
                    });
                }
                lines.push(
                    format!("{BASE}{}", parts.join(&border))
                        .trim_end()
                        .to_owned(),
                );
            }
            if r == 0 {
                // Each piece is painted on its own, so none inherits another's end.
                let rule: Vec<String> = w
                    .iter()
                    .map(|&n| self.coloured(self.theme.palette.border, &"─".repeat(n)))
                    .collect();
                let joint = self.coloured(self.theme.palette.border, "─┼─");
                lines.push(format!("{BASE}{}", rule.join(&joint)));
            }
        }
        Some(lines)
    }

    /// One "header: value" line per cell, for tables that cannot fit.
    fn record_lines(&self, table: &[Vec<String>], width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        for (r, row) in table[1..].iter().enumerate() {
            if r > 0 {
                lines.push(String::new());
            }
            for (c, value) in row.iter().enumerate() {
                let name = self.paint("1", "22", &self.inline(&table[0][c], true));
                let text = format!("{name}: {}\n", self.inline(value, false));
                let mut reflow = Reflow::default();
                reflow.set_first_indent(BASE.to_owned());
                let mut wrapped = reflow.push(&text, width.saturating_sub(6).max(8), "      ");
                wrapped.push_str(&reflow.finish(width, "      "));
                lines.extend(wrapped.trim_end().split('\n').map(str::to_owned));
            }
        }
        lines
    }
}

fn split_row(row: &str) -> Vec<String> {
    let row = row.trim();
    let row = row.strip_prefix('|').unwrap_or(row);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = row.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => cell.push_str("\\|"),
            '|' => cells.push(std::mem::take(&mut cell).trim().to_owned()),
            c => cell.push(c),
        }
    }
    if !cell.trim().is_empty() {
        cells.push(cell.trim().to_owned());
    }
    cells
}

#[cfg(test)]
mod tests {
    use super::super::Mode;
    use super::super::tests::{plain, render, render_with_theme, strip};
    use crate::terminal::ui::ansi::Sgr;
    use crate::terminal::ui::stream::cells;
    use crate::terminal::ui::theme::Theme;

    #[test]
    fn tables_align_wrap_cells_and_fall_back_to_records() {
        let doc =
            "| Name | Note |\n|:--|--:|\n| a | one two three four five six |\n| bb | x |\nafter\n";
        assert_eq!(
            plain(doc, 26),
            "    Name │            Note\n    ─────┼────────────────\n    a    │   one two three\n         │   four five six\n    bb   │               x\n    after\n"
        );
        let narrow = plain(
            "| Name | Note |\n|--|--|\n| al | one two three four |\n",
            15,
        );
        assert_eq!(
            narrow,
            "    Name: al\n    Note: one\n      two three\n      four"
        );
        assert_eq!(plain("| not a table |\n", 40), "    | not a table |");
    }

    #[test]
    fn styles_close_before_cell_padding_and_borders() {
        let doc = "| head | note |\n|--|--|\n| ~~aaa bbb ccc ddd~~ | **one two three four five** x |\n| [link text here](http://u) | `code here and there` |\n";
        let dark = Theme::dark_256();
        for width in [24, 30, 40] {
            let out = render_with_theme(doc, Mode::Styled, dark, false, width, usize::MAX);
            let border = "\x1b[38;5;240m \u{2502} \x1b[39m";
            let mut wrapped = false;
            for line in out.lines() {
                if !line.contains('\u{2502}') {
                    continue;
                }
                for piece in line.split(border) {
                    assert!(Sgr::of(piece).is_plain(), "{width}: {piece:?} in {line:?}");
                }
                wrapped |= line.contains("\x1b[0m");
            }
            assert!(wrapped, "{width}: nothing wrapped\n{out:?}");
            assert!(strip(&out).lines().all(|l| cells(l) <= width), "{width}");
        }
    }

    #[test]
    fn a_header_cell_stays_bold_through_inline_styles() {
        let out = render(
            "| **Key** name | `x` |\n|--|--|\n| 1 | 2 |\n",
            Mode::Styled,
            40,
            usize::MAX,
        );
        let header = out.lines().next().unwrap();
        assert!(header.contains("\x1b[1mKey name\x1b[22m"), "{header:?}");
        assert_eq!(header.matches("\x1b[22m").count(), 2, "{header:?}");
    }

    #[test]
    fn the_table_rule_keeps_its_colour_after_every_joint() {
        let out = render_with_theme(
            "| a | b |\n|--|--|\n| 1 | 2 |\n",
            Mode::Styled,
            Theme::dark_256(),
            false,
            40,
            usize::MAX,
        );
        let rule = out.lines().nth(1).unwrap();
        assert_eq!(
            rule,
            "    \x1b[38;5;240m\u{2500}\x1b[39m\x1b[38;5;240m\u{2500}\u{253c}\u{2500}\x1b[39m\x1b[38;5;240m\u{2500}\x1b[39m"
        );
    }
}
