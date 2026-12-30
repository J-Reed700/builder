//! The line scanner: where the next segment of a line ends that can be shown
//! without waiting for more text.

pub(super) const SEGMENT_CAP: usize = 2000;
/// Delimiter runs longer than this are literal text, and the stack of open
/// spans stops growing here: both keep the scan linear.
const RUN_CAP: usize = 64;
const STACK_CAP: usize = 32;

/// An incremental scan of one line for the end of the next word-boundary
/// segment whose emphasis, code and link spans are all closed. It keeps its
/// state between chunks, so each byte of a line is looked at once.
#[derive(Clone)]
pub(super) struct Scan {
    /// Where the segment being scanned starts, and how far the scan has read.
    from: usize,
    pos: usize,
    code: usize,
    /// How many `[` of a link text are open, and how many `(` of a link
    /// destination.
    brackets: usize,
    parens: usize,
    word: bool,
    prev: char,
    /// Open emphasis, strike-through and so on: the delimiter and how many of it.
    stack: Vec<(char, usize)>,
    /// Inside a delimiter run too long to mean anything.
    literal: Option<char>,
}

impl Scan {
    pub(super) fn at(from: usize) -> Self {
        Self {
            from,
            pos: from,
            code: 0,
            brackets: 0,
            parens: 0,
            word: false,
            prev: ' ',
            stack: Vec::new(),
            literal: None,
        }
    }

    /// No span is open.
    pub(super) fn balanced(&self) -> bool {
        self.code == 0 && self.brackets == 0 && self.parens == 0 && self.stack.is_empty()
    }

    /// A closing delimiter run of `n` closes the nearest open one of its kind;
    /// what was opened inside it and never closed is dropped. What is left of
    /// the run may open a span.
    fn delimiter(&mut self, c: char, run: usize, next: char) {
        let (opens, closes) = (!next.is_whitespace(), !self.prev.is_whitespace());
        if c == '_' && self.prev.is_alphanumeric() && next.is_alphanumeric() {
            return;
        }
        let mut left = run;
        if closes {
            while left > 0 {
                let Some(k) = self.stack.iter().rposition(|(d, _)| *d == c) else {
                    break;
                };
                let n = left.min(self.stack[k].1);
                self.stack[k].1 -= n;
                left -= n;
                self.stack
                    .truncate(if self.stack[k].1 == 0 { k } else { k + 1 });
            }
        }
        if opens && left > 0 && self.stack.len() < STACK_CAP {
            self.stack.push((c, left));
        }
    }

    /// The end of the next closed segment of `text`, or `None` while the line
    /// may still extend it. Unless `last`, a delimiter run or a `]` at the very
    /// end waits for the next chunk, which may continue it.
    pub(super) fn next_cut(&mut self, text: &str, last: bool) -> Option<usize> {
        loop {
            let at = self.pos;
            let rest = &text[at..];
            let c = rest.chars().next()?;
            if at - self.from >= SEGMENT_CAP {
                return Some(at);
            }
            if let Some(lit) = self.literal {
                if c == lit {
                    self.pos += 1;
                    continue;
                }
                self.literal = None;
            }
            let mark = matches!(c, '`' | '*' | '_' | '~');
            let run = if mark {
                rest.bytes()
                    .take(RUN_CAP + 1)
                    .take_while(|b| *b == c as u8)
                    .count()
            } else {
                1
            };
            if mark && run == rest.len() && !last {
                return None;
            }
            if run > RUN_CAP {
                self.literal = Some(c);
                self.pos += run;
                (self.prev, self.word) = (c, true);
                continue;
            }
            if self.code > 0 {
                if c == '`' && run == self.code {
                    self.code = 0;
                }
                self.pos += if c == '`' { run } else { c.len_utf8() };
                self.prev = c;
                continue;
            }
            let after = &rest[c.len_utf8().max(run)..];
            match c {
                '\\' => {
                    if after.is_empty() && !last {
                        return None;
                    }
                    self.pos += 1 + after.chars().next().map_or(0, char::len_utf8);
                }
                '`' if self.parens == 0 => {
                    self.code = run;
                    self.pos += run;
                }
                '*' | '_' | '~' if self.parens == 0 => {
                    let next = after.chars().next().unwrap_or(' ');
                    self.delimiter(c, run, next);
                    self.pos += run;
                }
                // A destination is read as it is: only its parentheses count, and
                // a backtick or emphasis mark in it opens nothing.
                '(' if self.parens > 0 => {
                    self.parens += 1;
                    self.pos += 1;
                }
                ')' if self.parens > 0 => {
                    self.parens -= 1;
                    self.pos += 1;
                }
                _ if self.parens > 0 => self.pos += c.len_utf8(),
                '[' => {
                    self.brackets += 1;
                    self.pos += 1;
                }
                ']' if self.brackets > 0 => {
                    if after.is_empty() && !last {
                        return None;
                    }
                    self.brackets -= 1;
                    self.pos += 1;
                    if after.starts_with('(') {
                        self.parens = 1;
                        self.pos += 1;
                    }
                }
                c if c.is_whitespace() => {
                    if self.word && self.balanced() {
                        return Some(at);
                    }
                    self.pos += c.len_utf8();
                }
                c => self.pos += c.len_utf8(),
            }
            if !c.is_whitespace() {
                self.word = true;
            }
            self.prev = c;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Mode;
    use super::super::tests::{render, strip};
    use super::Scan;
    use std::time::{Duration, Instant};

    #[test]
    fn links_with_nested_brackets_and_parentheses_stay_whole() {
        for (doc, expected) in [
            (
                "see [a [b] c](http://u) end\n",
                "    see a [b] c (http://u) end\n",
            ),
            (
                "[x [y [z] w] v](http://u) end\n",
                "    x [y [z] w] v (http://u) end\n",
            ),
            (
                "[t](http://x/a(b) \"ti tle\") end\n",
                "    t (http://x/a(b)) end\n",
            ),
            (
                "[a [b](http://i) c](http://o) end\n",
                "    [a b (http://i) c](http://o) end\n",
            ),
            ("array[0] and x[1] done\n", "    array[0] and x[1] done\n"),
        ] {
            for chunk in [usize::MAX, 1, 3] {
                assert_eq!(
                    render(doc, Mode::Plain, 80, chunk),
                    expected,
                    "{doc:?} {chunk}"
                );
            }
        }
        // Wrapped, the link text is still one styled run.
        let out = render("[a [b] c d e](http://u)\n", Mode::Styled, 80, 1);
        assert!(out.contains("\x1b[38;5;111ma [b] c d e\x1b[39m"), "{out:?}");
    }

    #[test]
    fn a_backtick_in_a_link_destination_does_not_open_a_code_span() {
        // The segment ends at the space after the link, not at the end of
        // the line: the backtick is part of the destination.
        let line = "[x](http://a/`b) and *more* text `code` here";
        assert_eq!(Scan::at(0).next_cut(line, true), Some(16));
        // A code span that starts before the link takes the backtick.
        let line = "`[x](http://a/` b";
        assert_eq!(Scan::at(0).next_cut(line, true), Some(15));
        let doc = format!("{line}\n");
        let out = render(&doc, Mode::Plain, 80, 1);
        assert_eq!(out, "    `[x](http://a/` b\n");
        let doc = "[x](http://a/`b) and *more* text `code` here\n";
        for chunk in [usize::MAX, 1, 3] {
            let out = render(doc, Mode::Styled, 80, chunk);
            assert!(out.contains("\x1b[38;5;111mx\x1b[39m"), "{chunk}: {out:?}");
            assert!(out.contains("\x1b[3mmore\x1b[23m"), "{chunk}: {out:?}");
            assert!(
                out.contains("\x1b[38;5;147mcode\x1b[39m"),
                "{chunk}: {out:?}"
            );
        }
    }

    fn timed(doc: &str, chunk: usize) -> (std::time::Duration, String) {
        let start = Instant::now();
        let out = render(doc, Mode::Styled, 80, chunk);
        (start.elapsed(), out)
    }

    #[test]
    fn a_long_unbroken_token_renders_in_linear_time() {
        for token in ["a".repeat(1 << 20), "aB3+/".repeat(1 << 18)] {
            for chunk in [usize::MAX, 32] {
                let (took, out) = timed(&token, chunk);
                assert!(took < Duration::from_secs(2), "{chunk}: {took:?}");
                let kept: String = strip(&out).chars().filter(|c| !c.is_whitespace()).collect();
                assert_eq!(kept, token, "{chunk}");
            }
        }
        // Delimiters and brackets in a flood do not slow the scan either.
        for token in [
            "*a".repeat(1 << 17),
            "[(".repeat(1 << 17),
            "`*".repeat(1 << 17),
        ] {
            let (took, _) = timed(&token, 32);
            assert!(took < Duration::from_secs(2), "{took:?}");
        }
    }
}
