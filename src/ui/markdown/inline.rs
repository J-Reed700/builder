//! Inline spans of a segment of text, by `pulldown-cmark`: emphasis, code and
//! links, styled for a terminal. What the parser decodes is filtered again,
//! because entities can decode to escapes.
use super::{Markdown, Mode};
use crate::ui::stream::Sanitizer;
use crate::ui::theme;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

impl Markdown {
    pub(super) fn inline(&self, text: &str, flat: bool) -> String {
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
        let mut links: Vec<(String, String)> = Vec::new();
        let mut clean = Sanitizer::default();
        for event in Parser::new_ext(&source, Options::ENABLE_STRIKETHROUGH) {
            match event {
                Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => {
                    if let Some((_, plain)) = links.last_mut() {
                        plain.push_str(&crate::ui::safe(&t));
                    }
                    // Entities can decode to escapes, so filter after parsing.
                    clean.push(&t, &mut out);
                }
                Event::Code(c) => {
                    if let Some((_, plain)) = links.last_mut() {
                        plain.push_str(&crate::ui::safe(&c));
                    }
                    let mark = |out: &mut String, s: &str| out.push_str(s);
                    if styled {
                        mark(&mut out, &format!("\x1b[{}m", theme::fg(theme::CODE)));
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
                    links.push((crate::ui::safe(&dest_url), String::new()));
                    out.push_str(&on(&theme::fg(theme::LINK)));
                }
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    out.push_str(&on("39"));
                    if let Some((url, plain)) = links.pop() {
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
    use super::super::tests::{render, strip};

    #[test]
    fn inline_elements_and_emphasis_edge_cases() {
        let text = render(
            "**b** *i* `c *x*` snake_case_words 2 * 3 * 4 \\*lit\\* [t](http://u) <http://a.b> ~~s~~\n",
            Mode::Styled,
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
