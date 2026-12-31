//! The sidebar (`Ctrl+B`): what this session has in hand. Each section is a
//! title with its figure at the right edge, and then its rows. What the header
//! already says is not repeated here.

use super::grid::{Ink, TEXT_INSET, put, put_right};
use crate::terminal::tui::markdown_lines::{fit_cells, fit_path_tail};
use crate::terminal::tui::state::TuiState;
use crate::terminal::ui::{compact_count, short_id};
use builder_core::domain::todo::Status as TodoStatus;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color as RColor;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

const MAX_TASKS: usize = 8;
const MAX_FILES: usize = 6;
const MAX_ROLES: usize = 5;
const MAX_REVIEWERS: usize = 6;

/// One row: the left part, and what ends at the right edge.
type Row = (Line<'static>, Line<'static>);

/// Draw the sidebar over `area`, with its first title on row `first_y`.
pub fn render_sidebar(state: &TuiState, area: Rect, first_y: u16, buf: &mut Buffer, ink: Ink) {
    ink.fill(buf, area, ink.sidebar);
    if !ink.styled {
        for y in area.top()..area.bottom() {
            if let Some(cell) = buf.cell_mut((area.x, y)) {
                cell.set_symbol("│");
            }
        }
    }
    let inner = Rect {
        x: area.x + TEXT_INSET,
        y: first_y,
        width: area.width - TEXT_INSET * 2,
        height: area.bottom().saturating_sub(first_y + 1),
    };
    let width = usize::from(inner.width);
    let paint = Paint { ink, width };

    let sections = [
        paint.context(state),
        paint.tasks(state),
        paint.files(state),
        paint.routing(state),
        paint.review_panel(state),
    ];
    let mut y = inner.y;
    for section in sections.into_iter().filter(|rows| !rows.is_empty()) {
        for (left, right) in section {
            // The last row is for the session.
            if y + 1 >= inner.bottom() {
                break;
            }
            let row = Rect {
                y,
                height: 1,
                ..inner
            };
            put(buf, row, left);
            put_right(buf, row, right);
            y += 1;
        }
        y += 1;
    }

    let session = short_id(&state.meta.session_id);
    if !session.is_empty() && inner.height > 1 {
        let row = Rect {
            y: inner.bottom() - 1,
            height: 1,
            ..inner
        };
        put(
            buf,
            row,
            paint.text(format!("Session {session}"), ink.muted),
        );
    }
}

struct Paint {
    ink: Ink,
    width: usize,
}

impl Paint {
    fn span(&self, text: impl Into<String>, fg: RColor) -> Span<'static> {
        Span::styled(text.into(), self.ink.on(fg, self.ink.sidebar))
    }

    fn text(&self, text: impl Into<String>, fg: RColor) -> Line<'static> {
        Line::from(self.span(text, fg))
    }

    fn title(&self, title: &'static str, figure: String) -> Row {
        let style = self.ink.bold(self.ink.primary, self.ink.sidebar);
        (
            Line::from(Span::styled(title, style)),
            self.text(figure, self.ink.muted),
        )
    }

    fn more(&self, count: usize) -> Row {
        (
            self.text(format!("  +{count} more"), self.ink.muted),
            Line::default(),
        )
    }

    fn context(&self, state: &TuiState) -> Vec<Row> {
        let ink = self.ink;
        let count = |tokens: usize| compact_count(tokens as u64);
        if let Some(ctx) = state.meta.context.filter(|c| c.window > 0) {
            let percent = ctx.budget_percent();
            let meter = ink.meter(
                percent,
                self.width,
                ink.context_level(ctx.level()),
                ink.sidebar,
            );
            let tokens = format!(
                "{} of {} tokens",
                count(ctx.budget_used()),
                count(ctx.window)
            );
            return vec![
                self.title("Context", format!("{percent}%")),
                (Line::from(meter.to_vec()), Line::default()),
                (self.text(tokens, ink.muted), Line::default()),
            ];
        }
        let used = state.meta.context_used;
        let Some(limit) = state.meta.context_limit.filter(|&limit| limit > 0) else {
            let figure = format!("{} tokens", count(used));
            return vec![self.title("Context", figure)];
        };
        let percent = used.saturating_mul(100) / limit;
        let meter = ink.meter(percent, self.width, ink.level(percent), ink.sidebar);
        let tokens = format!("{} of {} tokens", count(used), count(limit));
        vec![
            self.title("Context", format!("{percent}%")),
            (Line::from(meter.to_vec()), Line::default()),
            (self.text(tokens, ink.muted), Line::default()),
        ]
    }

    fn tasks(&self, state: &TuiState) -> Vec<Row> {
        let Some(list) = state.todos.as_ref().filter(|list| !list.items.is_empty()) else {
            return Vec::new();
        };
        let ink = self.ink;
        let total = list.items.len();
        let is_done = |status| status == TodoStatus::Completed;
        let done = list.items.iter().filter(|i| is_done(i.status)).count();
        let mut rows = vec![self.title("Tasks", format!("{done} of {total}"))];
        // A long list starts just before the first task that is not done.
        let next = list.items.iter().position(|i| !is_done(i.status));
        let start = next
            .unwrap_or(total)
            .saturating_sub(1)
            .min(total.saturating_sub(MAX_TASKS));
        for item in list.items.iter().skip(start).take(MAX_TASKS) {
            let (mark, mark_fg, text_fg) = match item.status {
                TodoStatus::Completed => ("✓", ink.success, ink.muted),
                TodoStatus::InProgress => ("▸", ink.accent, ink.primary),
                TodoStatus::Pending => ("○", ink.muted, ink.secondary),
            };
            let text = fit_cells(&item.content, self.width - 2);
            let line = vec![
                self.span(format!("{mark} "), mark_fg),
                self.span(text, text_fg),
            ];
            rows.push((Line::from(line), Line::default()));
        }
        let hidden = total.saturating_sub(start + MAX_TASKS);
        if hidden > 0 {
            rows.push(self.more(hidden));
        }
        rows
    }

    fn files(&self, state: &TuiState) -> Vec<Row> {
        let files = &state.modified_files;
        if files.is_empty() {
            return Vec::new();
        }
        let ink = self.ink;
        let mut rows = vec![self.title("Files", files.len().to_string())];
        for file in files.iter().rev().take(MAX_FILES) {
            let mut delta = Vec::new();
            if file.added > 0 || file.removed == 0 {
                delta.push(self.span(format!("+{}", file.added), ink.success));
            }
            if file.removed > 0 {
                let gap = if delta.is_empty() { "" } else { " " };
                delta.push(self.span(format!("{gap}−{}", file.removed), ink.danger));
            }
            let delta = Line::from(delta);
            let path = fit_path_tail(&file.path, self.width.saturating_sub(delta.width() + 2));
            rows.push((self.text(path, ink.secondary), delta));
        }
        if files.len() > MAX_FILES {
            rows.push(self.more(files.len() - MAX_FILES));
        }
        rows
    }

    fn routing(&self, state: &TuiState) -> Vec<Row> {
        let roles = &state.meta.routing_summary;
        if roles.is_empty() {
            return Vec::new();
        }
        let mut rows = vec![self.title("Routing", String::new())];
        for (role, target) in roles.iter().take(MAX_ROLES) {
            let target = fit_cells(target, self.width.saturating_sub(role.width() + 2));
            rows.push((
                self.text(role.clone(), self.ink.muted),
                self.text(target, self.ink.secondary),
            ));
        }
        rows
    }

    fn review_panel(&self, state: &TuiState) -> Vec<Row> {
        let reviewers = &state.meta.review_panel;
        if reviewers.is_empty() {
            return Vec::new();
        }
        let ink = self.ink;
        let mut rows = vec![self.title("Review", reviewers.len().to_string())];
        for (index, reviewer) in reviewers.iter().take(MAX_REVIEWERS).enumerate() {
            let prefix = format!("{}. ", index + 1);
            let label = fit_cells(reviewer, self.width.saturating_sub(prefix.width()));
            let line = vec![
                self.span(prefix, ink.muted),
                self.span(label, ink.secondary),
            ];
            rows.push((Line::from(line), Line::default()));
        }
        if reviewers.len() > MAX_REVIEWERS {
            rows.push(self.more(reviewers.len() - MAX_REVIEWERS));
        }
        rows
    }
}
