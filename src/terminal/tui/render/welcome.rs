//! What an empty conversation shows: the wordmark and a few ways to begin.
//! The project, model and mode are in the header already.

use super::grid::{Ink, column, put};
use super::lerp_rgb;
use crate::terminal::ui::{
    fx::apply_welcome_coalesce,
    theme::{ColorDepth, Theme},
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color as RColor;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

const WORDMARK: [&str; 3] = [
    "█▀▀▄ █  █ ▀█▀ █    █▀▀▄ ▄▀▀▄ ▄▀▀▀",
    "█▀▀▄ █  █  █  █    █  █ █  █ █ ▀█",
    "▀▀▀   ▀▀  ▀▀▀ ▀▀▀▀ ▀▀▀   ▀▀   ▀▀▀",
];

/// Ways to begin, the most useful first: a low window drops the last ones.
const STARTS: [(&str, &str); 5] = [
    ("/plan", "Think a change through before making it"),
    ("/review", "Have the current changes reviewed"),
    ("@file", "Add a file to the message"),
    ("/routing", "Choose a model for each role"),
    ("^K", "Find any command"),
];
const KEY_WIDTH: usize = 11;

pub fn render_welcome(
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    ink: Ink,
    welcome_elapsed_ms: u32,
) {
    let col = column(area);
    let mark_width = WORDMARK[0].width() as u16;
    let rows = usize::from(area.height);
    let list_width = STARTS
        .iter()
        .map(|(_, text)| KEY_WIDTH + text.width())
        .max()
        .unwrap_or(0) as u16;

    let wordmark = rows >= 9 && col.width >= mark_width;
    let version = format!("Version {}", env!("CARGO_PKG_VERSION"));
    let head = if wordmark { WORDMARK.len() + 3 } else { 0 };
    let starts = STARTS.len().min(rows.saturating_sub(head));
    let height = (head + starts) as u16;

    // One block, with one left edge, in the middle of the column. It sits a
    // little above the centre, where the eye takes it for centred.
    let width = list_width.min(col.width);
    let block = Rect {
        x: col.x + (col.width - width) / 2,
        y: area.y + (area.height - height) * 2 / 5,
        width,
        height,
    };
    let mut lines = Vec::with_capacity(usize::from(height));
    if wordmark {
        lines.extend(WORDMARK.map(|row| gradient(row, theme, ink)));
        lines.push(Line::default());
        let style = ink.on(ink.muted, ink.canvas);
        lines.push(Line::from(Span::styled(version, style)));
        lines.push(Line::default());
    }
    lines.extend(STARTS.iter().take(starts).map(|(key, text)| {
        Line::from(vec![
            Span::styled(format!("{key:<KEY_WIDTH$}"), ink.on(ink.accent, ink.canvas)),
            Span::styled(*text, ink.on(ink.secondary, ink.canvas)),
        ])
    }));
    for (line, row) in lines.into_iter().zip(block.rows()) {
        put(buf, row, line);
    }
    // Crisp 150ms `coalesce` reveal on the ASCII wordmark art (gated behind truecolor & reduced motion).
    if wordmark && ink.styled && theme.depth == ColorDepth::TrueColor {
        let wordmark_rect = Rect::new(
            block.x,
            block.y,
            mark_width.min(block.width),
            WORDMARK.len() as u16,
        );
        apply_welcome_coalesce(buf, wordmark_rect, welcome_elapsed_ms);
    }
}

/// `text` going from the theme's first accent to its second.
fn gradient(text: &str, theme: Theme, ink: Ink) -> Line<'static> {
    let from = theme.palette.accent.rgb;
    let to = theme.surfaces().accent_secondary.rgb;
    let last = text.chars().count().saturating_sub(1).max(1);
    let letters = text.chars().enumerate().map(|(index, letter)| {
        let fg = if theme.depth == ColorDepth::TrueColor {
            let (r, g, b) = lerp_rgb(from, to, index as f32 / last as f32);
            RColor::Rgb(r, g, b)
        } else {
            ink.accent
        };
        Span::styled(letter.to_string(), ink.on(fg, ink.canvas))
    });
    Line::from(letters.collect::<Vec<_>>())
}
