//! What a line of the document is. The decision is made from the line and what
//! the renderer holds, and only read from it: applying it is the caller's.
use super::{BASE, Markdown, Open, sp};
use crate::terminal::ui::stream::cells;

pub(super) enum Kind {
    Wait,
    Blank,
    Rule,
    FenceOpen {
        ch: char,
        len: usize,
        ws: usize,
        lang: String,
    },
    FenceClose,
    Code,
    Table,
    Inline(Open),
}

/// What a line is, and whether a table in progress ends before it.
pub(super) struct Decision {
    pub(super) ends_table: bool,
    pub(super) kind: Kind,
}

impl Markdown {
    /// Judge `line`, which is `complete` once its newline has arrived.
    pub(super) fn decide_line(&self, line: &str, complete: bool) -> Decision {
        let t = line.trim_start();
        // A table goes on with its rows: a blank line ends it, and so does any
        // other line.
        let ends_table = self.fence.is_none()
            && !self.table.is_empty()
            && if t.is_empty() {
                complete
            } else {
                !t.starts_with('|')
            };
        Decision {
            ends_table,
            kind: self.kind_of(line, complete),
        }
    }

    fn kind_of(&self, line: &str, complete: bool) -> Kind {
        if let Some(fence) = &self.fence {
            if !complete {
                return Kind::Wait;
            }
            let t = line.trim();
            let close = t.chars().all(|c| c == fence.ch) && t.chars().count() >= fence.len;
            return if close { Kind::FenceClose } else { Kind::Code };
        }
        let t = line.trim_start();
        let ws = line.len() - t.len();
        if t.is_empty() {
            return if complete { Kind::Blank } else { Kind::Wait };
        }
        if !self.table.is_empty() && t.starts_with('|') {
            return if complete { Kind::Table } else { Kind::Wait };
        }
        // Block quotes: any number of `>` markers, each with one optional space.
        let (mut quotes, mut off) = (0, 0);
        if ws <= 3 {
            off = ws;
            while line[off..].starts_with('>') {
                quotes += 1;
                off += 1;
                if line[off..].starts_with(' ') {
                    off += 1;
                }
            }
            if quotes == 0 {
                off = 0;
            }
        }
        let inner = &line[off..];
        let it = inner.trim_start();
        let iws = inner.len() - it.len();
        if it.is_empty() {
            return if complete { Kind::Blank } else { Kind::Wait };
        }
        let at = off + iws;
        let prefix = format!("{BASE}{}", self.bar().repeat(quotes));
        let first = it.chars().next().unwrap();
        let wait = |kind| if complete { kind } else { Kind::Wait };
        let para = |start: usize| {
            let indent = format!("{prefix}{}", sp(iws.min(12)));
            Kind::Inline(Open {
                plain: true,
                quotes,
                ..Open::new(indent.clone(), indent, start)
            })
        };
        let item = |this: &Self, marker: &str, start: usize| {
            let lead = format!("{prefix}{}", sp(iws.min(12)));
            Kind::Inline(Open {
                quotes,
                ..Open::new(
                    format!(
                        "{lead}{} ",
                        this.coloured(this.theme.palette.accent, marker)
                    ),
                    format!("{lead}{}", sp(cells(marker) + 1)),
                    start,
                )
            })
        };
        if quotes == 0 && (it.starts_with("```") || it.starts_with("~~~")) {
            let len = it.chars().take_while(|c| *c == first).count();
            let lang = it[len..]
                .trim()
                .split(|c: char| c.is_whitespace() || matches!(c, ',' | '{'))
                .next()
                .unwrap_or("")
                .to_owned();
            return wait(Kind::FenceOpen {
                ch: first,
                len,
                ws: ws.min(12),
                lang,
            });
        }
        if first == '#' {
            let n = it.chars().take_while(|c| *c == '#').count();
            let after = &it[n..];
            if n <= 6 && (after.is_empty() || after.starts_with(' ')) {
                if after.is_empty() && !complete {
                    return Kind::Wait;
                }
                let start = at + n + after.len() - after.trim_start().len();
                let indent = prefix.clone();
                return Kind::Inline(Open {
                    heading: n as u8,
                    quotes,
                    ..Open::new(indent.clone(), indent, start.min(line.len()))
                });
            }
        }
        if matches!(first, '-' | '*' | '+') && it[1..].starts_with(' ') {
            return item(self, &first.to_string(), at + 2);
        }
        let tt = it.trim_end();
        if matches!(first, '-' | '*' | '_') && tt.chars().all(|c| c == first) {
            if complete && tt.len() >= 3 {
                return Kind::Rule;
            }
            if !complete {
                return Kind::Wait;
            }
        }
        if !complete && it.len() == 1 && first == '+' {
            return Kind::Wait;
        }
        if !complete && matches!(first, '`' | '~') && tt.chars().all(|c| c == first) {
            return Kind::Wait;
        }
        let digits = it.bytes().take_while(u8::is_ascii_digit).count();
        if (1..=9).contains(&digits) {
            let after = &it[digits..];
            if after.is_empty() || after.len() == 1 && matches!(after, "." | ")") {
                if !complete {
                    return Kind::Wait;
                }
            } else if matches!(after.as_bytes()[0], b'.' | b')') && after[1..].starts_with(' ') {
                return item(self, &it[..=digits], at + digits + 2);
            }
        }
        if first == '|' && quotes == 0 {
            return wait(Kind::Table);
        }
        para(at)
    }
}

#[cfg(test)]
mod tests {
    use super::super::Mode;
    use super::super::tests::{plain, render, render_with_theme, strip};
    use crate::terminal::ui::theme::Theme;

    #[test]
    fn headings_lose_their_hashes_and_have_distinct_hierarchy() {
        let text = plain(
            "# Title\n\n### Sub *head*\n\none two three four five six seven\n",
            24,
        );
        assert_eq!(
            text,
            "    Title\n\n    Sub head\n\n    one two three four\n    five six seven\n"
        );
        let dark = Theme::dark_256();
        let h1 = render_with_theme("# One\n", Mode::Styled, dark, false, 40, usize::MAX);
        let h2 = render_with_theme("## Two\n", Mode::Styled, dark, false, 40, usize::MAX);
        let h3 = render_with_theme("### Three\n", Mode::Styled, dark, false, 40, usize::MAX);
        assert_eq!(h1, "    \x1b[1;4;38;5;117mOne\x1b[0m\n");
        assert_eq!(h2, "    \x1b[1;38;5;153mTwo\x1b[0m\n");
        assert_eq!(h3, "    \x1b[1;38;5;183mThree\x1b[0m\n");
        assert_ne!(h1, h2);
        assert_ne!(h2, h3);
    }

    #[test]
    fn lists_keep_markers_and_hang_wrapped_lines() {
        let text = plain(
            "- alpha beta gamma delta\n  - nested item that wraps around\n10. ten ten ten ten ten\n",
            22,
        );
        assert_eq!(
            text,
            "    - alpha beta gamma\n      delta\n      - nested item\n        that wraps\n        around\n    10. ten ten ten\n        ten ten\n"
        );
    }

    #[test]
    fn quotes_get_a_bar_and_rules_a_line() {
        assert_eq!(
            plain("> quoted *text*\n> > deeper\n", 40),
            "    │ quoted text\n    │ │ deeper\n"
        );
        assert_eq!(plain("---\n", 20), format!("    {}\n", "─".repeat(16)));
        assert_eq!(plain("a - b\n- - -\n", 40), "    a - b\n    - - -\n");
    }

    #[test]
    fn fenced_code_preserves_language_frame_and_highlights_tokens() {
        let doc = "```rust\nlet  **x** = `a`;   // a long trailing comment here\n  indented\n```\nafter\n";
        let text = plain(doc, 32);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("    ╭─ rust ─"), "{lines:?}");
        assert!(lines[1].starts_with("    │ let  **x** = `a`;"), "{lines:?}");
        assert!(lines.contains(&"    │   indented"), "{lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("    ╰─")), "{lines:?}");
        assert_eq!(*lines.last().unwrap(), "    after");
        assert!(!text.contains("```"));

        let styled = render(doc, Mode::Styled, 80, 5);
        assert_eq!(strip(&styled), plain(doc, 80));
        assert!(
            styled.contains("\x1b["),
            "expected syntax colors: {styled:?}"
        );
    }

    #[test]
    fn an_indented_fence_strips_spaces_and_never_cuts_a_character() {
        for wide in ['\u{3000}', '\u{a0}', '\u{e9}'] {
            let doc = format!("  ```\n{wide}x\n  {wide}y\n    z\n  ```\n");
            let text = plain(&doc, 40);
            let lines: Vec<&str> = text.lines().collect();
            assert!(lines[0].starts_with("      ╭─"), "{wide:?}: {lines:?}");
            assert_eq!(lines[1], format!("      │ {wide}x"), "{wide:?}");
            assert_eq!(lines[2], format!("      │ {wide}y"), "{wide:?}");
            assert_eq!(lines[3], "      │   z", "{wide:?}");
            assert!(lines[4].starts_with("      ╰─"), "{wide:?}: {lines:?}");
        }
    }
}
