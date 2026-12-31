//! Turns Markdown and lines with ANSI colours into Ratatui lines for the
//! column of the workspace ([`super::render::grid`]).

use super::render::grid::{Ink, TEXT_INSET, TEXT_MARGIN};
use crate::terminal::ui::{
    fx::to_ratatui_color,
    markdown::{self, Mode},
    safe,
    theme::{Color as ThemeColor, Theme},
};
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Lay a Markdown document out over a column `width` cells wide: text starts
/// at its text inset, and code is a surface over all of it.
pub fn render_markdown_lines(markdown_text: &str, width: usize, ink: Ink) -> Vec<Line<'static>> {
    // The renderer indents text by as much as the column's margins take.
    let measure = width.max(16);
    let mode = if ink.styled {
        Mode::Styled
    } else {
        Mode::Plain
    };
    let mut md = markdown::Markdown::new(mode);
    let mut raw = md.push(markdown_text, measure);
    raw.push_str(&md.finish(measure));
    let base = ink.on(ink.primary, ink.canvas);

    let mut out = Vec::new();
    let mut lines = raw.lines();
    while let Some(line) = lines.next() {
        let plain = console::strip_ansi_codes(line);
        let trimmed = plain.trim_start();
        if trimmed.starts_with("╭─") {
            let is_end = |line: &str| {
                let plain = console::strip_ansi_codes(line);
                plain.trim_start().starts_with("╰─")
            };
            let body: Vec<&str> = lines.by_ref().take_while(|line| !is_end(line)).collect();
            let lang = extract_code_lang(trimmed);
            render_code(lang.as_deref(), &body, width, ink, &mut out);
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        let text = &line[indent.min(usize::from(TEXT_MARGIN))..];
        let mut line = ansi_to_ratatui_line(text, base, ink.styled);
        round_bullet(&mut line);
        line.spans.insert(0, inset(base));
        out.push(line);
    }

    // What is around the text decides about the space before and after it.
    let empty = |line: &Line| line.spans.iter().all(|s| s.content.trim().is_empty());
    let end = out.iter().rposition(|l| !empty(l)).map_or(0, |at| at + 1);
    out.truncate(end);
    let start = out.iter().position(|l| !empty(l)).unwrap_or(0);
    out.drain(..start);
    out
}

fn inset(style: RStyle) -> Span<'static> {
    Span::styled(" ".repeat(usize::from(TEXT_INSET)), style)
}

/// Lists are written with `-` and read with `•`.
fn round_bullet(line: &mut Line<'static>) {
    let Some(first) = line
        .spans
        .iter_mut()
        .find(|span| !span.content.trim().is_empty())
    else {
        return;
    };
    let text = first.content.trim_start();
    let lead = first.content.len() - text.len();
    let item = matches!(text, "-" | "*" | "+")
        || ["- ", "* ", "+ "].iter().any(|mark| text.starts_with(mark));
    if item {
        first.content.to_mut().replace_range(lead..=lead, "•");
    }
}

fn extract_code_lang(trimmed_top: &str) -> Option<String> {
    let inner = trimmed_top
        .trim_start_matches('╭')
        .trim_start_matches('─')
        .trim_start();
    let lang = inner.split(['─', '╮']).next().map(str::trim).unwrap_or("");
    if lang.is_empty() {
        None
    } else {
        Some(lang.to_owned())
    }
}

/// Strip the markdown box's leading indent + `│ ` gutter while preserving all
/// ANSI syntax-highlighting sequences inside the code body.
fn strip_markdown_code_prefix(raw: &str) -> String {
    let mut out = String::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut removed_bar = false;
    let mut skipped_space_after_bar = false;

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() {
                if removed_bar {
                    out.push_str(&raw[i..=j]);
                }
                i = j + 1;
                continue;
            }
        }
        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        if !removed_bar {
            if ch == ' ' {
                i += ch.len_utf8();
                continue;
            }
            if ch == '│' {
                removed_bar = true;
                i += ch.len_utf8();
                continue;
            }
            out.push_str(&raw[i..]);
            break;
        }
        if !skipped_space_after_bar && ch == ' ' {
            skipped_space_after_bar = true;
            i += ch.len_utf8();
            continue;
        }
        out.push_str(&raw[i..]);
        break;
    }
    out
}

fn render_code(
    lang: Option<&str>,
    body: &[&str],
    width: usize,
    ink: Ink,
    out: &mut Vec<Line<'static>>,
) {
    let base = ink.on(ink.primary, ink.well);
    out.push(ink.edge_line("▄", width, ink.well));
    for (index, raw) in body.iter().enumerate() {
        let code = strip_markdown_code_prefix(raw);
        let mut line = ansi_to_ratatui_line(&code, base, ink.styled);
        line.spans.insert(0, inset(base));
        // The language is at the end of the first line, where there is room.
        let tag = lang.filter(|_| index == 0).unwrap_or_default();
        let left = width.saturating_sub(line.width());
        let tag_width = tag.width() + usize::from(TEXT_INSET);
        if !tag.is_empty() && left > tag_width + 2 {
            line.spans
                .push(Span::styled(" ".repeat(left - tag_width), base));
            line.spans
                .push(Span::styled(tag.to_owned(), ink.on(ink.muted, ink.well)));
            line.spans.push(inset(base));
        } else {
            line.spans.push(Span::styled(" ".repeat(left), base));
        }
        out.push(line);
    }
    out.push(ink.edge_line("▀", width, ink.well));
}

/// `line` broken at words into lines of at most `width` cells. What follows
/// the first starts as far in as its text does.
pub fn wrap_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if line.width() <= width || width == 0 {
        return vec![line];
    }
    let cells: Vec<(String, RStyle)> = line
        .spans
        .iter()
        .flat_map(|span| {
            let style = span.style;
            span.content
                .graphemes(true)
                .map(move |g| (g.to_owned(), style))
        })
        .collect();
    let is_space = |(text, _): &(String, RStyle)| text.trim().is_empty();
    let indent = cells.iter().take_while(|cell| is_space(cell)).count();
    let indent = if indent * 2 > width { 0 } else { indent };

    let mut out = Vec::new();
    let mut rest = &cells[..];
    while !rest.is_empty() {
        let lead = if out.is_empty() { 0 } else { indent };
        let mut used = lead;
        let fits = rest
            .iter()
            .take_while(|(text, _)| {
                used += text.width();
                used <= width
            })
            .count()
            .max(1);
        let after_indent = if out.is_empty() { indent } else { 0 };
        let mut end = fits;
        if fits < rest.len() && !is_space(&rest[fits]) {
            let space = rest[..fits].iter().rposition(is_space);
            end = space.filter(|&at| at > after_indent).unwrap_or(fits);
        }
        let mut spans = vec![Span::raw(" ".repeat(lead))];
        for (text, style) in &rest[..end] {
            match spans.last_mut() {
                Some(last) if last.style == *style => last.content.to_mut().push_str(text),
                _ => spans.push(Span::styled(text.clone(), *style)),
            }
        }
        out.push(Line::from(spans));
        rest = &rest[end..];
        let skipped = rest.iter().take_while(|cell| is_space(cell)).count();
        rest = &rest[skipped..];
    }
    out
}

/// Parse a single ANSI SGR-encoded string into a `ratatui::text::Line<'static>`,
/// preserving truecolor, 256-color, standard ANSI, and bold/dim/italic/underline.
/// Any OSC-8 hyperlink wrappers are stripped cleanly while retaining link text.
pub fn ansi_to_ratatui_line(input: &str, base: RStyle, styled: bool) -> Line<'static> {
    if !styled {
        let plain = safe(&console::strip_ansi_codes(input));
        return Line::from(Span::raw(plain));
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut current_style = base;
    let mut buf = String::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            if bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() {
                    if bytes[j] == b'm' {
                        if !buf.is_empty() {
                            spans.push(Span::styled(std::mem::take(&mut buf), current_style));
                        }
                        let params = &input[i + 2..j];
                        apply_sgr_params(params, &mut current_style, base);
                    }
                    i = j + 1;
                    continue;
                }
            } else if bytes[i + 1] == b']' {
                let mut j = i + 2;
                while j < bytes.len() {
                    if bytes[j] == 0x07 {
                        j += 1;
                        break;
                    }
                    if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                        j += 2;
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        if let Some(ch) = input[i..].chars().next() {
            if !ch.is_control() || ch == '\t' {
                if ch == '\t' {
                    buf.push_str("    ");
                } else {
                    buf.push(ch);
                }
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    if !buf.is_empty() {
        spans.push(Span::styled(buf, current_style));
    }
    if spans.is_empty() {
        Line::from(Span::styled(String::new(), base))
    } else {
        Line::from(spans)
    }
}

fn apply_sgr_params(params: &str, style: &mut RStyle, base: RStyle) {
    if params.is_empty() {
        *style = base;
        return;
    }
    let nums: Vec<u16> = params
        .split(';')
        .map(|p| p.parse::<u16>().unwrap_or(0))
        .collect();
    let mut i = 0;
    while i < nums.len() {
        match nums[i] {
            0 => *style = base,
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            9 => *style = style.add_modifier(Modifier::CROSSED_OUT),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            29 => *style = style.remove_modifier(Modifier::CROSSED_OUT),
            39 => style.fg = base.fg,
            49 => style.bg = base.bg,
            30..=37 => style.fg = Some(basic_color(nums[i] - 30, false)),
            90..=97 => style.fg = Some(basic_color(nums[i] - 90, true)),
            40..=47 => style.bg = Some(basic_color(nums[i] - 40, false)),
            100..=107 => style.bg = Some(basic_color(nums[i] - 100, true)),
            38 if i + 2 < nums.len() && nums[i + 1] == 5 => {
                style.fg = Some(RColor::Indexed(nums[i + 2] as u8));
                i += 2;
            }
            38 if i + 4 < nums.len() && nums[i + 1] == 2 => {
                style.fg = Some(RColor::Rgb(
                    nums[i + 2] as u8,
                    nums[i + 3] as u8,
                    nums[i + 4] as u8,
                ));
                i += 4;
            }
            48 if i + 2 < nums.len() && nums[i + 1] == 5 => {
                style.bg = Some(RColor::Indexed(nums[i + 2] as u8));
                i += 2;
            }
            48 if i + 4 < nums.len() && nums[i + 1] == 2 => {
                style.bg = Some(RColor::Rgb(
                    nums[i + 2] as u8,
                    nums[i + 3] as u8,
                    nums[i + 4] as u8,
                ));
                i += 4;
            }
            _ => {}
        }
        i += 1;
    }
}

fn basic_color(code: u16, bright: bool) -> RColor {
    match (code, bright) {
        (0, false) => RColor::Black,
        (1, false) => RColor::Red,
        (2, false) => RColor::Green,
        (3, false) => RColor::Yellow,
        (4, false) => RColor::Blue,
        (5, false) => RColor::Magenta,
        (6, false) => RColor::Cyan,
        (7, false) => RColor::Gray,
        (0, true) => RColor::DarkGray,
        (1, true) => RColor::LightRed,
        (2, true) => RColor::LightGreen,
        (3, true) => RColor::LightYellow,
        (4, true) => RColor::LightBlue,
        (5, true) => RColor::LightMagenta,
        (6, true) => RColor::LightCyan,
        _ => RColor::White,
    }
}

/// Convert a semantic theme color into a `ratatui::style::Color`.
pub fn rcolor(color: ThemeColor, theme: Theme) -> RColor {
    to_ratatui_color(color, theme.depth)
}

/// Helper to clip a string cleanly to `max_cells` display columns with `…`.
pub fn fit_cells(text: &str, max_cells: usize) -> String {
    if max_cells == 0 {
        return String::new();
    }
    let clean = safe(text);
    if clean.width() <= max_cells {
        return clean;
    }
    crate::terminal::input::layout::ellipsize(&clean, max_cells)
}

/// The end of `text`, marked with `…` when it does not all fit.
pub fn fit_tail(text: &str, max_cells: usize) -> String {
    let tail = tail_within(text, max_cells);
    if tail.len() == text.len() {
        return text.to_owned();
    }
    format!("…{}", tail_within(text, max_cells.saturating_sub(1)))
}

/// The part of `text` around the cell `cursor`, and the cell it is in there.
/// The end shows for as long as the cursor is in it.
pub fn fit_around(text: &str, cursor: usize, max_cells: usize) -> (String, usize) {
    let tail = fit_tail(text, max_cells);
    let hidden = text.width().saturating_sub(tail.width());
    if hidden == 0 || cursor > hidden {
        return (tail, cursor.saturating_sub(hidden));
    }
    let (mut skipped, mut start) = (0, 0);
    for grapheme in text.graphemes(true) {
        if skipped + max_cells / 2 >= cursor {
            break;
        }
        skipped += grapheme.width();
        start += grapheme.len();
    }
    let mark = if start > 0 { "…" } else { "" };
    let shown = fit_cells(&text[start..], max_cells.saturating_sub(mark.width()));
    (format!("{mark}{shown}"), cursor + mark.width() - skipped)
}

fn tail_within(text: &str, max_cells: usize) -> &str {
    let mut cells = 0;
    let start = text
        .char_indices()
        .rev()
        .take_while(|(_, c)| {
            cells += c.width().unwrap_or(0);
            cells <= max_cells
        })
        .last()
        .map_or(text.len(), |(at, _)| at);
    &text[start..]
}

/// Keep the trailing project components of a path when it exceeds `max_cells`
/// (e.g. `…/acme` instead of `/private/var/folders/qc/w86…`).
pub fn fit_path_tail(path: &str, max_cells: usize) -> String {
    if max_cells == 0 {
        return String::new();
    }
    let clean = safe(path);
    if clean.width() <= max_cells {
        return clean;
    }
    let tail = tail_within(&clean, max_cells - 1);
    let whole = tail.find('/').map_or(tail, |at| &tail[at..]);
    format!("…{whole}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        let text = |line: &Line| line.spans.iter().map(|s| s.content.as_ref()).collect();
        lines.iter().map(text).collect()
    }

    #[test]
    fn markdown_starts_at_the_text_column_and_code_spans_the_whole_one() {
        let ink = Ink::new(Theme::dark_truecolor(), true);
        let source = "Two things:\n\n- one\n- two\n\n```rust\nfn a() {}\n```\n";
        let lines = text(&render_markdown_lines(source, 40, ink));
        assert_eq!(lines[0], "  Two things:");
        assert!(lines.iter().any(|line| line.starts_with("  • one")));
        let code = lines
            .iter()
            .position(|l| l.starts_with("  fn a() {}"))
            .unwrap();
        assert_eq!(lines[code - 1], "▄".repeat(40));
        assert_eq!(lines[code].width(), 40);
        assert!(lines[code].ends_with("rust  "));
        assert_eq!(lines[code + 1], "▀".repeat(40));
    }

    #[test]
    fn long_lines_wrap_at_words_under_their_own_start() {
        let wrap = |raw: &str, width| {
            let line = ansi_to_ratatui_line(raw, RStyle::default(), true);
            text(&wrap_line(line, width))
        };
        assert_eq!(wrap("short", 10), ["short"]);
        assert_eq!(
            wrap("  a \x1b[1mbold word\x1b[0m here", 10),
            ["  a bold", "  word", "  here"]
        );
        assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
    }

    #[test]
    fn a_long_draft_shows_its_end() {
        assert_eq!(fit_tail("short", 8), "short");
        assert_eq!(fit_tail("a longer draft", 8), "…r draft");
        assert_eq!(fit_tail("日本語の文", 6), "…の文");
        assert_eq!(fit_tail("text", 0), "…");

        assert_eq!(fit_around("short", 2, 8), ("short".into(), 2));
        assert_eq!(fit_around("a longer draft", 14, 8), ("…r draft".into(), 8));
        assert_eq!(fit_around("a longer draft", 0, 8), ("a longe…".into(), 0));
        assert_eq!(fit_around("a longer draft", 6, 8), ("…longer…".into(), 5));
    }
}
