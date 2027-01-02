//! Dialogs over the dimmed workspace: the command palette, approvals and
//! `ask_user`'s questions. The full-screen menus paint theirs with the same
//! [`frame`].

use super::composer::{render_choice, window_with_offset};
use super::dim_backdrop;
use super::grid::{Ink, put, put_right};
use crate::terminal::tui::markdown_lines::{ansi_to_ratatui_line, fit_cells, fit_tail};
use crate::terminal::tui::screen::HyperlinkLayer;
use crate::terminal::tui::state::{
    ApprovalModalState, AskUserModalState, ClickTarget, HitRegion, ModalState, TuiState,
};
use crate::terminal::ui::{
    fx::{apply_modal_reveal, breathing_color},
    safe,
    theme::{ColorDepth, Theme},
    viewport::PopupRow,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Widget};
use unicode_width::UnicodeWidthStr;

/// What stands on a dialog's title row.
pub struct Title<'a> {
    pub mark: &'a str,
    /// The mark's colour, which says what kind of dialog it is.
    pub tone: RColor,
    pub text: &'a str,
    /// Said quietly at the right, where there is room.
    pub aside: &'a str,
}

/// Paint an empty dialog and return where its content goes: `rect` without its
/// outermost cells. The title is on the first row of `rect`. The dialog is a
/// raised surface; only without colours does it need a border.
pub fn frame(buf: &mut Buffer, rect: Rect, bounds: Rect, ink: Ink, title: &Title<'_>) -> Rect {
    let rect = rect.intersection(bounds);
    ink.fill(buf, rect, ink.card);
    let block = Block::default().borders(Borders::ALL);
    let inner = block.inner(rect);
    if ink.styled {
        let mut edge = |y: u16, half: &str| {
            for x in rect.left()..rect.right() {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(half);
                    cell.fg = ink.card;
                }
            }
        };
        if rect.y > bounds.y {
            edge(rect.y - 1, "▄");
        }
        if rect.bottom() < bounds.bottom() {
            edge(rect.bottom(), "▀");
        }
    } else {
        block.render(rect, buf);
    }

    let row = Rect {
        y: rect.y,
        height: 1,
        ..inner
    };
    let room = usize::from(row.width);
    let text = fit_cells(title.text, room.saturating_sub(4));
    // Without colours the title interrupts the border.
    let end = if ink.styled { "" } else { " " };
    let line = Line::from(vec![
        Span::styled(format!("{} ", title.mark), ink.bold(title.tone, ink.card)),
        Span::styled(format!("{text}{end}"), ink.bold(ink.primary, ink.card)),
    ]);
    let left = room.saturating_sub(line.width() + 3);
    put(buf, row, line);
    let aside = fit_cells(title.aside, left);
    if aside.width() >= 4 {
        let aside = Line::from(Span::styled(
            format!("{end}{aside} "),
            ink.on(ink.muted, ink.card),
        ));
        put_right(buf, row, aside);
    }
    inner
}

/// A row of a dialog: text starts two cells in, under the title's.
fn row(text: impl std::fmt::Display, style: RStyle) -> Line<'static> {
    Line::from(Span::styled(format!("  {text}"), style))
}

/// Where the answer to a dialog is typed. Returns the cursor.
fn answer(label: &str, typed: &str, rect: Rect, buf: &mut Buffer, ink: Ink) -> (u16, u16) {
    ink.fill(buf, rect, ink.raised);
    let label = format!("  {label} ");
    let room = usize::from(rect.width).saturating_sub(label.width() + 2);
    let typed = fit_tail(&safe(typed), room);
    let x = rect.x + (label.width() + typed.width()) as u16;
    let line = Line::from(vec![
        Span::styled(label, ink.on(ink.secondary, ink.raised)),
        Span::styled(typed, ink.bold(ink.primary, ink.raised)),
    ]);
    put(buf, rect, line);
    (x.min(rect.right().saturating_sub(1)), rect.y)
}

/// The rows of a dialog above its answer, from the top. On a screen too short
/// for all of them, the last ones are left out.
struct Rows<'a> {
    buf: &'a mut Buffer,
    ink: Ink,
    left: Rect,
}

impl Rows<'_> {
    fn push(&mut self, line: Line<'_>, bg: RColor) {
        if self.left.height == 0 {
            return;
        }
        let row = Rect {
            height: 1,
            ..self.left
        };
        self.ink.fill(self.buf, row, bg);
        put(self.buf, row, line);
        self.left.y += 1;
        self.left.height -= 1;
    }

    fn blank(&mut self) {
        self.push(Line::default(), self.ink.card);
    }
}

/// Paint the open dialog, if there is one. Returns where the cursor is when it
/// takes text. Clears underlying hyperlinks and registers clickable modal rows.
pub fn render_active_modal(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    links: &mut HyperlinkLayer,
    theme: Theme,
    ink: Ink,
    hit_regions: &mut Vec<HitRegion>,
) -> Option<(u16, u16)> {
    if state.modal.is_none() && !state.composer.palette_open {
        return None;
    }
    // Underlying workspace hit regions and hyperlinks should not intercept clicks
    // while a modal covers the screen.
    hit_regions.clear();
    links.clear_rect(area);
    if ink.styled {
        dim_backdrop(buf, area, theme);
    }
    let modal_elapsed = state.modal_opened_at.map_or(u32::MAX, |at| {
        at.elapsed().as_millis().min(u128::from(u32::MAX)) as u32
    });
    let (cursor, modal_rect) = match &state.modal {
        Some(ModalState::Approval(approval)) => {
            render_approval(state, approval, area, buf, theme, ink, hit_regions)
        }
        Some(ModalState::AskUser(ask)) => render_ask_user(ask, area, buf, ink, hit_regions),
        None => render_palette(state, area, buf, ink, hit_regions),
    };
    if ink.styled && theme.depth == ColorDepth::TrueColor {
        apply_modal_reveal(buf, modal_rect, ink.canvas, modal_elapsed);
    }
    cursor
}

fn render_palette(
    state: &TuiState,
    area: Rect,
    buf: &mut Buffer,
    ink: Ink,
    hit_regions: &mut Vec<HitRegion>,
) -> (Option<(u16, u16)>, Rect) {
    let composer = &state.composer;
    // The title, the filter, the hint and the space between them.
    const AROUND: u16 = 7;
    let rows = composer.popup_rows.len().clamp(1, 12) as u16;
    let width = area.width.saturating_sub(6).clamp(40, 84);
    let height = (rows + AROUND).min(area.height.saturating_sub(2)).max(8);
    let rect = centered_rect(area, width, height);
    let title = Title {
        mark: "◆",
        tone: ink.accent,
        text: "Commands",
        aside: "",
    };
    let inner = frame(buf, rect, area, ink, &title);
    if inner.height < 3 {
        return (None, rect);
    }
    let line_at = |y| Rect {
        y,
        height: 1,
        ..inner
    };

    let filter = line_at(inner.y + 1);
    ink.fill(buf, filter, ink.raised);
    let (typed, cursor_col, footer_hint): (String, usize, &str) = if state.composer_active {
        let typed = composer
            .editor_lines
            .first()
            .map(|segments| segments.iter().map(|s| s.text.as_str()).collect())
            .unwrap_or_default();
        (typed, composer.cursor_col, composer.hint.as_str())
    } else {
        (
            state.live_turn_input.clone(),
            state.live_turn_cursor,
            "↑↓ choose · tab complete · enter queue · esc close",
        )
    };
    let text = if typed.is_empty() {
        Span::styled("Type to filter", ink.on(ink.muted, ink.raised))
    } else {
        let room = usize::from(inner.width).saturating_sub(4);
        let typed = fit_cells(&typed, room);
        Span::styled(typed, ink.on(ink.primary, ink.raised))
    };
    let prompt = Span::styled("› ", ink.bold(ink.accent, ink.raised));
    put(buf, filter, Line::from(vec![prompt, text]));

    let list = Rect {
        y: filter.y + 2,
        height: inner.bottom().saturating_sub(filter.y + 4),
        ..inner
    };
    if composer.popup_rows.is_empty() && list.height > 0 {
        let none = row("No matching commands", ink.on(ink.muted, ink.card));
        put(buf, list, none);
    }
    let (start_idx, shown) = window_with_offset(&composer.popup_rows, usize::from(list.height));
    for (offset, (y, choice)) in (list.y..).zip(shown).enumerate() {
        let category = command_category(&choice.text);
        let choice = PopupRow {
            anchor_hint: (!category.is_empty()).then(|| category.to_owned()),
            ..choice.clone()
        };
        let row_rect = line_at(y);
        render_choice(&choice, row_rect, buf, ink, ink.card);
        hit_regions.push(HitRegion {
            x: row_rect.x,
            y: row_rect.y,
            width: row_rect.width,
            height: 1,
            target: ClickTarget::PopupRow(start_idx + offset),
        });
    }

    let hint = fit_cells(footer_hint, usize::from(inner.width).saturating_sub(3));
    let hint = row(hint, ink.on(ink.muted, ink.card));
    put(buf, line_at(inner.bottom() - 1), hint);

    let x = filter.x + 2 + cursor_col as u16;
    (Some((x.min(filter.right() - 1), filter.y)), rect)
}

fn command_category(row_text: &str) -> &'static str {
    let cmd = row_text
        .trim_start_matches([' ', '›', '▸'])
        .split_whitespace()
        .next()
        .unwrap_or("");
    crate::presentation::command_table::find(cmd)
        .map(|command| command.group.title())
        .unwrap_or("")
}

fn render_approval(
    state: &TuiState,
    approval: &ApprovalModalState,
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    ink: Ink,
    hit_regions: &mut Vec<HitRegion>,
) -> (Option<(u16, u16)>, Rect) {
    let screen = (area.width, area.height);
    let width = ApprovalModalState::inner_width(area.width);
    let subtitle = approval.subtitle_rows(width);
    let total = approval.body_lines.len();
    let visible = approval.visible_rows(screen);
    let scroll = approval.scroll.min(approval.max_scroll(screen));
    let height = ApprovalModalState::AROUND
        + subtitle.len()
        + visible
        + usize::from(visible < total)
        + approval.choices.len()
        + usize::from(approval.hunk_status.is_some())
        + usize::from(approval.error_note.is_some());
    let height = height.min(usize::from(area.height)) as u16;
    let rect = centered_rect(area, width as u16 + 2, height);
    let breath_tone = breathing_color(
        theme.palette.warning.rgb,
        (255, 224, 130),
        state.elapsed_ms(),
        theme.depth,
        ink.warning,
    );
    let title = Title {
        mark: "◆",
        tone: breath_tone,
        text: &approval.title,
        aside: "esc deny · ^C pause",
    };
    let inner = frame(buf, rect, area, ink, &title);
    let input = Rect {
        y: inner.bottom().saturating_sub(1),
        height: 1,
        ..inner
    };
    let mut rows = Rows {
        buf,
        ink,
        left: Rect {
            height: inner.height.saturating_sub(1),
            ..inner
        },
    };

    for text in subtitle {
        rows.push(row(text, ink.on(ink.secondary, ink.card)), ink.card);
    }
    rows.blank();
    let quoted = ink.on(ink.secondary, ink.well);
    for raw in approval.body_lines.iter().skip(scroll).take(visible) {
        let mut line = ansi_to_ratatui_line(raw, quoted, ink.styled);
        line.spans.insert(0, Span::styled("  ", quoted));
        rows.push(line, ink.well);
    }
    if visible < total {
        let (text, fg) = more_rows(scroll, visible, total, ink.warning, ink.muted);
        rows.push(row(text, ink.on(fg, ink.well)), ink.well);
    }
    if let Some(hunk) = &approval.hunk_status {
        let text = fit_cells(hunk, width.saturating_sub(3));
        rows.push(row(text, ink.on(ink.accent, ink.card)), ink.card);
    }
    rows.blank();
    let base = ink.on(ink.secondary, ink.card);
    for choices in &approval.choices {
        let row_y = rows.left.y;
        let row_x = rows.left.x;
        let mut line = ansi_to_ratatui_line(choices, base, ink.styled);
        line.spans.insert(0, Span::styled("  ", base));
        // Register clickable `[y]`/`[a]`/`[n]`/`[r]` choice segments along the row.
        register_approval_choice_hits(choices, row_x + 2, row_y, hit_regions);
        rows.push(line, ink.card);
    }
    if let Some(error) = &approval.error_note {
        let text = fit_cells(error, width.saturating_sub(3));
        rows.push(row(text, ink.on(ink.danger, ink.card)), ink.card);
    }
    (
        Some(answer(&approval.prompt, &approval.typed, input, buf, ink)),
        rect,
    )
}

fn register_approval_choice_hits(
    raw_choices: &str,
    start_x: u16,
    y: u16,
    hit_regions: &mut Vec<HitRegion>,
) {
    let plain = console::strip_ansi_codes(raw_choices);
    let mut col = 0usize;
    for part in plain.split('·') {
        let trimmed = part.trim();
        let lead = part.len() - part.trim_start().len();
        if let Some(after_l) = trimmed.strip_prefix('[')
            && let Some(ch) = after_l.chars().next()
            && after_l[ch.len_utf8()..].starts_with(']')
        {
            hit_regions.push(HitRegion {
                x: start_x + (col + lead) as u16,
                y,
                width: trimmed.width() as u16,
                height: 1,
                target: ClickTarget::ApprovalChoice(ch.to_ascii_lowercase()),
            });
        }
        col += part.width() + 1;
    }
}

fn render_ask_user(
    ask: &AskUserModalState,
    area: Rect,
    buf: &mut Buffer,
    ink: Ink,
    hit_regions: &mut Vec<HitRegion>,
) -> (Option<(u16, u16)>, Rect) {
    let width = AskUserModalState::inner_width(area.width);
    let lines = ask.rows(width);
    let (start, visible) = ask.window(&lines, area.height);
    let height = AskUserModalState::AROUND
        + visible
        + usize::from(visible < lines.len())
        + usize::from(ask.error_note.is_some());
    let height = height.min(usize::from(area.height)) as u16;
    let rect = centered_rect(area, width as u16 + 2, height);
    let text = match &ask.progress {
        Some(progress) => format!("Question {progress}"),
        None => "Question".to_owned(),
    };
    let title = Title {
        mark: "?",
        tone: ink.accent,
        text: &text,
        aside: "esc cancel · ^C pause",
    };
    let inner = frame(buf, rect, area, ink, &title);
    let input = Rect {
        y: inner.bottom().saturating_sub(1),
        height: 1,
        ..inner
    };
    let mut rows = Rows {
        buf,
        ink,
        left: Rect {
            height: inner.height.saturating_sub(1),
            ..inner
        },
    };

    rows.blank();
    for line in lines.iter().skip(start).take(visible) {
        let Some(option) = line.option else {
            rows.push(row(&line.text, ink.bold(ink.primary, ink.card)), ink.card);
            continue;
        };
        let row_y = rows.left.y;
        let row_x = rows.left.x;
        let row_w = rows.left.width;
        let own = option == ask.options.len();
        let selected = option == ask.selected_idx && ask.typed.is_empty() && !own;
        let (fg, bg) = match (selected, own) {
            (true, _) => (ink.selected, ink.selected_bg),
            (_, true) => (ink.muted, ink.card),
            _ => (ink.secondary, ink.card),
        };
        let mark = if selected && line.first { "›" } else { " " };
        let key = match (line.first, own) {
            (false, _) => String::new(),
            (true, true) => "o.".to_owned(),
            (true, false) => format!("{}.", option + 1),
        };
        let text_style = if selected {
            ink.bold(fg, bg)
        } else {
            ink.on(fg, bg)
        };
        let spans = vec![
            Span::styled(format!("{mark} {key:<3} "), ink.bold(ink.accent, bg)),
            Span::styled(line.text.clone(), text_style),
        ];
        rows.push(Line::from(spans), bg);
        hit_regions.push(HitRegion {
            x: row_x,
            y: row_y,
            width: row_w,
            height: 1,
            target: ClickTarget::ModalOption(option),
        });
    }
    if visible < lines.len() {
        let (text, fg) = more_rows(start, visible, lines.len(), ink.accent, ink.muted);
        rows.push(row(text, ink.on(fg, ink.card)), ink.card);
    }
    if let Some(error) = &ask.error_note {
        let text = fit_cells(error, width.saturating_sub(3));
        rows.push(row(text, ink.on(ink.danger, ink.card)), ink.card);
    }
    rows.blank();

    let label = ask.custom_prompt.as_deref().unwrap_or(&ask.hint);
    let label = fit_cells(label, width / 2);
    (Some(answer(&label, &ask.typed, input, buf, ink)), rect)
}

/// What to say below a part of a longer list, and in which colour: that there
/// is more to read, or only what has been read.
fn more_rows(
    start: usize,
    visible: usize,
    total: usize,
    unread: RColor,
    read: RColor,
) -> (String, RColor) {
    let below = total - start - visible;
    match below {
        0 => (format!("↑ {start} more above · PgUp"), read),
        _ => (format!("↓ {below} more below · PgDn"), unread),
    }
}

pub(crate) fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}
