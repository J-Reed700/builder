//! Converts Markdown and pre-styled ANSI lines into native `ratatui::text::Line`
//! lists with elevated code blocks, syntax highlighting, clean headings, and
//! surface-aware background preservation.

use crate::terminal::ui::{
    fx::to_ratatui_color,
    markdown::{self, Mode},
    safe,
    theme::{Color as ThemeColor, Theme},
};
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Convert a Markdown document into styled Ratatui lines fitted to `width`,
/// preserving the active `canvas_bg` while giving fenced code blocks their own
/// elevated `code_bg` surface.
pub fn render_markdown_lines(
    markdown_text: &str,
    width: usize,
    theme: Theme,
    styled: bool,
) -> Vec<Line<'static>> {
    let w = width.max(16);
    let mode = if styled { Mode::Styled } else { Mode::Plain };
    let mut md = markdown::Markdown::new(mode);
    let mut raw = md.push(markdown_text, w);
    raw.push_str(&md.finish(w));

    let surfaces = theme.surfaces();
    let canvas_bg = to_ratatui_color(surfaces.canvas_bg, theme.depth);
    let code_bg = to_ratatui_color(surfaces.code_bg, theme.depth);
    let text_fg = to_ratatui_color(surfaces.text_primary, theme.depth);

    let mut in_code_box = false;
    let mut raw_lines: Vec<(String, bool)> = Vec::new();
    for raw_line in raw.lines() {
        let stripped = console::strip_ansi_codes(raw_line);
        let trimmed = stripped.trim_start();
        let is_code_top = trimmed.starts_with("╭─") && trimmed.len() > 4;
        let is_code_bot = trimmed.starts_with("╰─");
        if is_code_top {
            in_code_box = true;
        }
        let is_code = in_code_box || is_code_top || is_code_bot;
        raw_lines.push((raw_line.to_owned(), is_code));
        if is_code_bot {
            in_code_box = false;
        }
    }

    // Measure each contiguous code block's max width so its elevated `code_bg`
    // surface hugs the frame evenly with symmetric padding.
    let mut block_widths = vec![0usize; raw_lines.len()];
    let mut i = 0;
    while i < raw_lines.len() {
        if raw_lines[i].1 {
            let start = i;
            let mut max_w = 0usize;
            while i < raw_lines.len() && raw_lines[i].1 {
                let plain = console::strip_ansi_codes(&raw_lines[i].0);
                max_w = max_w.max(plain.width());
                i += 1;
            }
            let target = (max_w + 2).min(w.min(104));
            for slot in &mut block_widths[start..i] {
                *slot = target;
            }
        } else {
            i += 1;
        }
    }

    let mut out = Vec::with_capacity(raw_lines.len());
    for ((raw_line, is_code), target_w) in raw_lines.into_iter().zip(block_widths) {
        let line_bg = if styled && is_code {
            Some(code_bg)
        } else if styled {
            Some(canvas_bg)
        } else {
            None
        };
        let default_style = if styled {
            let mut s = RStyle::default().fg(text_fg);
            if let Some(bg) = line_bg {
                s = s.bg(bg);
            }
            s
        } else {
            RStyle::default()
        };
        let mut parsed = ansi_to_ratatui_line(&raw_line, default_style, styled);
        if styled && is_code {
            let used = parsed.width();
            if used < target_w {
                parsed.spans.push(Span::styled(
                    " ".repeat(target_w - used),
                    RStyle::default().bg(code_bg),
                ));
            }
        }
        out.push(parsed);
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
            // CSI sequence: ESC [ ... m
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
                // OSC sequence (e.g. OSC-8 hyperlink): skip until BEL or ST.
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
    }
}
