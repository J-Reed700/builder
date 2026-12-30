//! Converts Markdown and pre-styled ANSI lines into native `ratatui::text::Line`
//! lists with Zed/OpenCode-style studio code panels (elevated header bar,
//! syntax-highlighted recessed well, crisp line-number gutter), clean headings,
//! and surface-aware background preservation.

use super::render::TRANSCRIPT_MEASURE;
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

/// Convert a Markdown document into styled Ratatui lines fitted to `width`,
/// preserving the active `canvas_bg` while transforming fenced code blocks
/// into full-measure studio code panels with header bars and line numbers.
pub fn render_markdown_lines(
    markdown_text: &str,
    width: usize,
    theme: Theme,
    styled: bool,
) -> Vec<Line<'static>> {
    let measure = width.min(TRANSCRIPT_MEASURE.saturating_sub(2)).max(16);
    let mode = if styled { Mode::Styled } else { Mode::Plain };
    let mut md = markdown::Markdown::new(mode);
    let mut raw = md.push(markdown_text, measure);
    raw.push_str(&md.finish(measure));

    let surfaces = theme.surfaces();
    let canvas_bg = to_ratatui_color(surfaces.canvas_bg, theme.depth);
    let text_fg = to_ratatui_color(surfaces.text_primary, theme.depth);
    let base_text_style = if styled {
        RStyle::default().fg(text_fg).bg(canvas_bg)
    } else {
        RStyle::default()
    };

    let raw_lines: Vec<&str> = raw.lines().collect();
    let mut out = Vec::with_capacity(raw_lines.len());
    let mut i = 0;

    while i < raw_lines.len() {
        let stripped = console::strip_ansi_codes(raw_lines[i]);
        let trimmed = stripped.trim_start();
        if trimmed.starts_with("╭─") && trimmed.chars().count() >= 4 {
            let lang = extract_code_lang(trimmed);
            let mut body: Vec<&str> = Vec::new();
            i += 1;
            while i < raw_lines.len() {
                let b_stripped = console::strip_ansi_codes(raw_lines[i]);
                let b_trimmed = b_stripped.trim_start();
                if b_trimmed.starts_with("╰─") {
                    i += 1;
                    break;
                }
                body.push(raw_lines[i]);
                i += 1;
            }
            render_studio_code_panel(lang.as_deref(), &body, measure, theme, styled, &mut out);
            continue;
        }
        out.push(ansi_to_ratatui_line(raw_lines[i], base_text_style, styled));
        i += 1;
    }

    // Trim leading/trailing empty lines so surrounding cards control spacing cleanly.
    while out
        .first()
        .is_some_and(|l| l.spans.iter().all(|s| s.content.trim().is_empty()))
    {
        out.remove(0);
    }
    while out
        .last()
        .is_some_and(|l| l.spans.iter().all(|s| s.content.trim().is_empty()))
    {
        out.pop();
    }
    out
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

fn render_studio_code_panel(
    lang: Option<&str>,
    body: &[&str],
    panel_w: usize,
    theme: Theme,
    styled: bool,
    out: &mut Vec<Line<'static>>,
) {
    let surfaces = theme.surfaces();
    let card_bg = to_ratatui_color(surfaces.card_bg, theme.depth);
    let code_bg = to_ratatui_color(surfaces.code_bg, theme.depth);
    let accent_fg = to_ratatui_color(theme.palette.accent, theme.depth);
    let hairline_fg = to_ratatui_color(surfaces.hairline, theme.depth);
    let muted_fg = to_ratatui_color(surfaces.text_muted, theme.depth);
    let text_fg = to_ratatui_color(surfaces.text_primary, theme.depth);

    let s = |fg: RColor, bg: RColor, bold: bool| -> RStyle {
        if !styled {
            return RStyle::default();
        }
        let mut st = RStyle::default().fg(fg).bg(bg);
        if bold {
            st = st.add_modifier(Modifier::BOLD);
        }
        st
    };

    // 1. Studio Header Bar (`card_bg`): `▎ rust                     6 lines `
    let label = lang.unwrap_or("code");
    let count_str = format!(
        "{} line{}",
        body.len(),
        if body.len() == 1 { "" } else { "s" }
    );
    let left_w = 2 + label.width();
    let right_w = count_str.width() + 1;
    let gap = panel_w.saturating_sub(left_w + right_w);
    out.push(Line::from(vec![
        Span::styled("▎ ", s(accent_fg, card_bg, true)),
        Span::styled(label.to_owned(), s(accent_fg, card_bg, true)),
        Span::styled(" ".repeat(gap), s(muted_fg, card_bg, false)),
        Span::styled(format!("{count_str} "), s(muted_fg, card_bg, false)),
    ]));

    // 2. Recessed Syntax-Highlighted Code Body (`code_bg`) with line-number gutter.
    let num_digits = body.len().max(1).to_string().len().max(2);
    let base_code_style = if styled {
        RStyle::default().fg(text_fg).bg(code_bg)
    } else {
        RStyle::default()
    };
    let gutter_style = s(muted_fg, code_bg, false);
    let bar_style = s(hairline_fg, code_bg, false);

    for (idx, raw_line) in body.iter().enumerate() {
        let stripped_code = strip_markdown_code_prefix(raw_line);
        let mut parsed = ansi_to_ratatui_line(&stripped_code, base_code_style, styled);
        let num = format!(" {:>width$} ", idx + 1, width = num_digits);
        parsed.spans.insert(0, Span::styled("│ ", bar_style));
        parsed.spans.insert(0, Span::styled(num, gutter_style));
        let used = parsed.width();
        if styled && used < panel_w {
            parsed.spans.push(Span::styled(
                " ".repeat(panel_w - used),
                RStyle::default().bg(code_bg),
            ));
        }
        out.push(parsed);
    }

    // 3. Subtle bottom hairline closing the recessed code well.
    if styled {
        out.push(Line::from(Span::styled(
            "─".repeat(panel_w),
            RStyle::default().fg(hairline_fg).bg(code_bg),
        )));
    }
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
