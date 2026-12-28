//! Inline spans of a segment of text, by `pulldown-cmark`: emphasis, code and
//! links, styled for a terminal. What the parser decodes is filtered again,
//! because entities can decode to escapes.
use super::{Markdown, Mode};
use crate::terminal::ui::stream::Sanitizer;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

impl Markdown {
    /// The terminal text of one segment. A word with no inline syntax in it
    /// needs no parse: it is shown as it reads, filtered once.
    pub(super) fn inline(&self, text: &str, flat: bool) -> String {
        if !text.chars().any(is_syntax) {
            let mut out = String::new();
            Sanitizer::default().push(text, &mut out);
            return out;
        }
        self.parsed(text, flat)
    }

    fn parsed(&self, text: &str, flat: bool) -> String {
        let styled = self.mode == Mode::Styled && !flat;
        let source = neutralize(text);
        let on = |code: &str| {
            if styled {
                format!("\x1b[{code}m")
            } else {
                String::new()
            }
        };
        let mut out = String::new();
        let mut links: Vec<(String, String, bool)> = Vec::new();
        let mut clean = Sanitizer::default();
        for event in Parser::new_ext(&source, Options::ENABLE_STRIKETHROUGH) {
            match event {
                Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => {
                    if let Some((_, plain, _)) = links.last_mut() {
                        plain.push_str(&crate::terminal::ui::safe(&t));
                    }
                    // Entities can decode to escapes, so filter after parsing.
                    clean.push(&t, &mut out);
                }
                Event::Code(c) => {
                    if let Some((_, plain, _)) = links.last_mut() {
                        plain.push_str(&crate::terminal::ui::safe(&c));
                    }
                    let mark = |out: &mut String, s: &str| out.push_str(s);
                    if styled {
                        mark(
                            &mut out,
                            &format!("\x1b[{}m", self.theme.fg_code(self.theme.palette.code)),
                        );
                    } else if !flat {
                        mark(&mut out, "`");
                    }
                    clean.push(&c, &mut out);
                    if styled {
                        mark(&mut out, "\x1b[39m");
                    } else if !flat {
                        mark(&mut out, "`");
                    }
                }
                Event::SoftBreak | Event::HardBreak => out.push(' '),
                Event::Start(Tag::Emphasis) => out.push_str(&on("3")),
                Event::End(TagEnd::Emphasis) => out.push_str(&on("23")),
                Event::Start(Tag::Strong) => out.push_str(&on("1")),
                Event::End(TagEnd::Strong) => out.push_str(&on("22")),
                Event::Start(Tag::Strikethrough) => out.push_str(&on("9")),
                Event::End(TagEnd::Strikethrough) => out.push_str(&on("29")),
                Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                    let url = crate::terminal::ui::safe(&dest_url);
                    let osc8 = styled && self.hyperlinks && is_safe_osc8_url(&url);
                    if osc8 {
                        out.push_str(&format!("\x1b]8;;{url}\x1b\\"));
                    }
                    links.push((url, String::new(), osc8));
                    out.push_str(&on(&self.theme.fg_code(self.theme.palette.link)));
                }
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    out.push_str(&on("39"));
                    if let Some((url, plain, osc8)) = links.pop() {
                        if osc8 {
                            out.push_str("\x1b]8;;\x1b\\");
                        }
                        let bare = url.strip_prefix("mailto:").unwrap_or(&url);
                        if !url.is_empty() && plain != url && plain != bare {
                            let url = if styled {
                                format!("\x1b[2m{url}\x1b[22m")
                            } else {
                                url
                            };
                            out.push_str(&format!(" ({url})"));
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// Only allow well-formed standard schemes without whitespace or control chars
/// in OSC-8 hyperlink escapes so untrusted markdown can never break framing.
fn is_safe_osc8_url(url: &str) -> bool {
    let allowed = url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("mailto:")
        || url.starts_with("file://");
    allowed && !url.is_empty() && url.chars().all(|c| !c.is_control() && !c.is_whitespace())
}

/// Whether `c` can change how a segment reads: markup, an escape, an entity,
/// whitespace the parser folds, or a control character it replaces. The
/// punctuation that is not listed stays as typed even at a line's start,
/// where [`neutralize`] would only have escaped it.
fn is_syntax(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(
            c,
            '\\' | '`' | '*' | '_' | '~' | '[' | ']' | '<' | '>' | '&'
        )
}

/// Keep a line start from being read as block syntax when parsed on its own.
fn neutralize(text: &str) -> String {
    let first = text.chars().next();
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let spaced = |c: char| first == Some(c) && text.chars().nth(1).is_none_or(char::is_whitespace);
    let rule = text.chars().all(|c| "*_-=".contains(c)) && !text.is_empty();
    if matches!(first, Some('#' | '>' | '-' | '+' | '=' | '|'))
        || spaced('*')
        || spaced('_')
        || rule
    {
        format!("\\{text}")
    } else if (1..=9).contains(&digits) && matches!(text.as_bytes().get(digits), Some(b'.' | b')'))
    {
        format!("{}\\{}", &text[..digits], &text[digits..])
    } else if (first == Some('[') && text.contains("]:"))
        || text.starts_with("```")
        || text.starts_with("~~~")
        || text.starts_with("    ")
    {
        format!("\\{text}")
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::super::Mode;
    use super::super::tests::{render, render_with_theme, strip};
    use super::{Markdown, is_syntax};
    use crate::terminal::ui::ansi::Sgr;
    use crate::terminal::ui::theme::Theme;

    /// Every text of up to three characters, drawn from all of printable
    /// ASCII and the characters a model can send that a parser treats
    /// specially, that skips the parser must read exactly as the parser says.
    #[test]
    fn a_word_skips_the_parser_only_where_the_parser_would_leave_it_as_typed() {
        let mut alphabet: Vec<char> = (' '..='~').collect();
        alphabet.extend([
            '\0', '\t', '\x1b', '\u{85}', '\u{a0}', '\u{9b}', '\u{200b}', '\u{202e}', '\u{2028}',
            'é', '日', '\u{301}', '🙂',
        ]);
        let mut texts = vec![String::new()];
        for _ in 0..3 {
            let longer: Vec<String> = texts
                .iter()
                .filter(|text| text.chars().count() < 3)
                .flat_map(|text| alphabet.iter().map(move |c| format!("{text}{c}")))
                .collect();
            texts.extend(longer);
        }
        texts.extend(
            [
                "don't", "(see)", "#1", "-5", "1.", "a=b", "{x}", "100%", "$HOME", "a|b", "&lt;",
                "&amp;", "&#27;", "&#x41;", "a&b",
            ]
            .map(String::from),
        );
        for mode in [Mode::Styled, Mode::Plain] {
            let md = Markdown::new(mode);
            for text in texts.iter().filter(|text| !text.chars().any(is_syntax)) {
                for flat in [false, true] {
                    assert_eq!(md.inline(text, flat), md.parsed(text, flat), "{text:?}");
                }
            }
        }
    }

    #[test]
    fn many_short_words_on_one_line_read_the_same_at_any_chunking() {
        let words: Vec<String> = (0..3000)
            .map(|n| match n % 6 {
                0 => format!("w{n}"),
                1 => format!("**b{n}**"),
                2 => "a".to_owned(),
                3 => format!("`c{n}`"),
                4 => format!("[l{n}](http://u/{n})"),
                _ => "it's".to_owned(),
            })
            .collect();
        let doc = format!("{}\n", words.join(" "));
        let whole = render(&doc, Mode::Styled, 100, usize::MAX);
        assert_eq!(whole, render(&doc, Mode::Styled, 100, 7));
        assert_eq!(whole, render(&doc, Mode::Styled, 100, 1));
        let text = strip(&whole)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let expected = words
            .iter()
            .enumerate()
            .map(|(n, word)| match n % 6 {
                1 => format!("b{n}"),
                3 => format!("c{n}"),
                4 => format!("l{n} (http://u/{n})"),
                _ => word.clone(),
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(text, expected);
        assert!(
            strip(&whole)
                .lines()
                .all(|line| line.chars().count() <= 100)
        );
    }

    #[test]
    fn inline_elements_and_emphasis_edge_cases() {
        let dark = Theme::dark_256();
        let text = render_with_theme(
            "**b** *i* `c *x*` snake_case_words 2 * 3 * 4 \\*lit\\* [t](http://u) <http://a.b> ~~s~~\n",
            Mode::Styled,
            dark,
            false,
            200,
            usize::MAX,
        );
        assert!(text.contains("\x1b[1mb\x1b[22m"));
        assert!(text.contains("\x1b[3mi\x1b[23m"));
        assert!(text.contains("\x1b[38;5;180mc *x*\x1b[39m"));
        let flat = strip(&text);
        assert!(
            flat.contains("snake_case_words 2 * 3 * 4 *lit* t (http://u) http://a.b s"),
            "{flat}"
        );
    }

    #[test]
    fn osc8_clickable_links_wrap_cleanly_and_block_unsafe_schemes() {
        let dark = Theme::dark_256();
        let out = render_with_theme(
            "See [very long clickable link text here](https://example.com/docs) and [bad](javascript:alert(1))\n",
            Mode::Styled,
            dark,
            true,
            28,
            3,
        );
        assert!(
            out.contains("\x1b]8;;https://example.com/docs\x1b\\"),
            "{out:?}"
        );
        assert!(!out.contains("\x1b]8;;javascript:"), "{out:?}");
        for line in out.lines() {
            assert!(
                Sgr::of(line).is_plain(),
                "unclosed style/link on line: {line:?}"
            );
        }
        assert_eq!(
            out,
            render_with_theme(
                "See [very long clickable link text here](https://example.com/docs) and [bad](javascript:alert(1))\n",
                Mode::Styled,
                dark,
                true,
                28,
                usize::MAX,
            )
        );
    }

    #[test]
    fn nested_emphasis_is_styled_not_printed() {
        for (doc, styled) in [
            ("**a *b* c**", "\x1b[1ma \x1b[3mb\x1b[23m c\x1b[22m"),
            ("*a **b** c*", "\x1b[3ma \x1b[1mb\x1b[22m c\x1b[23m"),
            ("***both***", "\x1b[3m\x1b[1mboth\x1b[22m\x1b[23m"),
            ("~~a **b** c~~", "\x1b[9ma \x1b[1mb\x1b[22m c\x1b[29m"),
            ("__a _b_ c__", "\x1b[1ma \x1b[3mb\x1b[23m c\x1b[22m"),
        ] {
            let out = render(&format!("{doc}\n"), Mode::Styled, 80, usize::MAX);
            assert!(out.contains(styled), "{doc}: {out:?}");
            assert!(!strip(&out).contains(['*', '_', '~']), "{doc}: {out:?}");
            assert_eq!(out, render(&format!("{doc}\n"), Mode::Styled, 80, 1));
        }
    }

    #[test]
    fn bidirectional_overrides_are_dropped_from_text_and_link_urls() {
        let out = render(
            "a \u{202e}b [x](http://e.com/\u{202e}gpj.exe) \u{2066}c\n",
            Mode::Styled,
            80,
            3,
        );
        assert!(!out.contains(['\u{202e}', '\u{2066}']), "{out:?}");
        assert!(strip(&out).contains("http://e.com/gpj.exe"));
    }
}
