//! The Mission Control sidebar (`Ctrl+B`, drag-resizable divider):
//! - Stacked `ContextAccounting` anatomy bar (`System · Files · History · Cached`)
//! - Live Subagent & GPU/Slot Telemetry HUD (`⣀⣤⣶⣿` `tok/s` sparkline + `█░` slot bars)
//! - Active tasks board
//! - Clickable `OSC 8` modified files list
//! - Routing & Review panel summaries

use super::grid::{Ink, TEXT_INSET, put, put_right};
use crate::terminal::tui::markdown_lines::{fit_cells, fit_path_tail};
use crate::terminal::tui::screen::HyperlinkLayer;
use crate::terminal::tui::state::{ClickTarget, HitRegion, TuiState};
use crate::terminal::ui::{
    ansi, compact_count, short_id,
    subagent_dock::{self, braille_sparkline, slot_utilization_bar},
};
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

/// One sidebar row: left text, right text, optional click target, optional `OSC 8` URL.
struct Row {
    left: Line<'static>,
    right: Line<'static>,
    target: Option<ClickTarget>,
    url: Option<String>,
}

impl Row {
    fn plain(left: Line<'static>, right: Line<'static>) -> Self {
        Self {
            left,
            right,
            target: None,
            url: None,
        }
    }
}

/// Draw the sidebar over `area`, with its first title on row `first_y`,
/// registering clickable file/agent/divider hit regions and `OSC 8` links.
pub fn render_sidebar(
    state: &TuiState,
    area: Rect,
    first_y: u16,
    buf: &mut Buffer,
    links: &mut HyperlinkLayer,
    ink: Ink,
    hit_regions: &mut Vec<HitRegion>,
) {
    ink.fill(buf, area, ink.sidebar);
    // Register a 2-column drag handle on the sidebar divider (`▏` + inner pad)
    // without overlapping the transcript scrollbar at `area.x - 1`.
    hit_regions.push(HitRegion {
        x: area.x,
        y: area.y,
        width: 2,
        height: area.height,
        target: ClickTarget::SidebarDivider,
    });

    if !ink.styled {
        for y in area.top()..area.bottom() {
            if let Some(cell) = buf.cell_mut((area.x, y)) {
                cell.set_symbol("│");
            }
        }
    } else {
        // Subtle hairline divider along the left edge so users can see the drag handle.
        let divider_style = ink.on(ink.faint, ink.sidebar);
        for y in area.top()..area.bottom() {
            if let Some(cell) = buf.cell_mut((area.x, y)) {
                cell.set_symbol("▏");
                cell.set_style(divider_style);
            }
        }
    }

    let inner = Rect {
        x: area.x + TEXT_INSET,
        y: first_y,
        width: area.width.saturating_sub(TEXT_INSET * 2).max(4),
        height: area.bottom().saturating_sub(first_y + 1),
    };
    let width = usize::from(inner.width);
    let paint = Paint { ink, width };

    let sections = [
        paint.context(state),
        paint.telemetry_hud(state),
        paint.tasks(state),
        paint.files(state),
        paint.routing(state),
        paint.review_panel(state),
    ];
    let mut y = inner.y;
    for section in sections.into_iter().filter(|rows| !rows.is_empty()) {
        for row_item in section {
            // The last row is reserved for the session ID.
            if y + 1 >= inner.bottom() {
                break;
            }
            let row = Rect {
                y,
                height: 1,
                ..inner
            };
            let left_w = (row_item.left.width() as u16).min(row.width);
            put(buf, row, row_item.left);
            put_right(buf, row, row_item.right);
            if let Some(url) = row_item.url
                && left_w > 0
            {
                links.set_span(row.x, row.y, left_w, &url);
            }
            if let Some(target) = row_item.target {
                hit_regions.push(HitRegion {
                    x: row.x,
                    y: row.y,
                    width: row.width,
                    height: 1,
                    target,
                });
            }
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
        Row::plain(
            Line::from(Span::styled(title, style)),
            self.text(figure, self.ink.muted),
        )
    }

    fn more(&self, count: usize) -> Row {
        Row::plain(
            self.text(format!("  +{count} more"), self.ink.muted),
            Line::default(),
        )
    }

    /// Stacked `ContextAccounting` anatomy bar (`System · Active Files · History · Cached`).
    fn context(&self, state: &TuiState) -> Vec<Row> {
        let ink = self.ink;
        let count = |tokens: usize| compact_count(tokens as u64);
        if let Some(ctx) = state.meta.context.filter(|c| c.window > 0) {
            let percent = ctx.budget_percent();
            let cached = state
                .last_telemetry
                .as_ref()
                .map_or(0, |t| (t.cached_tokens as usize).min(ctx.prompt()));
            let bar = self.stacked_context_bar(ctx, cached);
            let tokens = format!(
                "{} of {} tokens",
                count(ctx.budget_used()),
                count(ctx.window)
            );
            let legend = self.context_legend(ctx, cached);
            let mut rows = vec![
                self.title("Context", format!("{percent}%")),
                Row::plain(bar, Line::default()),
                Row::plain(self.text(tokens, ink.muted), Line::default()),
            ];
            if !legend.spans.is_empty() && self.width >= 20 {
                rows.push(Row::plain(legend, Line::default()));
            }
            return rows;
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
            Row::plain(Line::from(meter.to_vec()), Line::default()),
            Row::plain(self.text(tokens, ink.muted), Line::default()),
        ]
    }

    fn stacked_context_bar(
        &self,
        ctx: builder_core::domain::context::ContextAccounting,
        cached: usize,
    ) -> Line<'static> {
        let ink = self.ink;
        let w = self.width;
        if w == 0 || ctx.window == 0 {
            return Line::default();
        }
        // Decompose committed window into proportional segments:
        // System (overhead) · Files/Images · History (uncached conversation) · Cached · Reserved · Free
        let uncached_conv = ctx.conversation.saturating_sub(cached);
        let raw_segments: [(usize, &str, RColor); 5] = [
            (ctx.overhead, "━", ink.accent_secondary),
            (ctx.images, "━", ink.accent),
            (uncached_conv, "━", ink.context_level(ctx.level())),
            (cached, "━", ink.success),
            (ctx.reserved_output, "╌", ink.muted),
        ];
        let mut allocated = [0usize; 5];
        let mut used_cells = 0usize;
        for (i, (tokens, _, _)) in raw_segments.iter().enumerate() {
            if *tokens == 0 || used_cells >= w {
                continue;
            }
            let cells = (tokens.saturating_mul(w) / ctx.window)
                .max(1)
                .min(w - used_cells);
            allocated[i] = cells;
            used_cells += cells;
        }
        let mut spans = Vec::with_capacity(6);
        for (i, (_, glyph, color)) in raw_segments.iter().enumerate() {
            if allocated[i] > 0 {
                spans.push(self.span(glyph.repeat(allocated[i]), *color));
            }
        }
        let free = w.saturating_sub(used_cells);
        if free > 0 {
            spans.push(self.span("─".repeat(free), ink.faint));
        }
        Line::from(spans)
    }

    fn context_legend(
        &self,
        ctx: builder_core::domain::context::ContextAccounting,
        cached: usize,
    ) -> Line<'static> {
        let ink = self.ink;
        let mut spans = Vec::new();
        let mut push_item = |dot_color: RColor, label: String| {
            if !spans.is_empty() {
                spans.push(self.span(" ", ink.muted));
            }
            spans.push(self.span("●", dot_color));
            spans.push(self.span(label, ink.muted));
        };
        if ctx.overhead > 0 {
            push_item(
                ink.accent_secondary,
                format!("Sys {}", compact_count(ctx.overhead as u64)),
            );
        }
        if ctx.images > 0 {
            push_item(
                ink.accent,
                format!("Img {}", compact_count(ctx.images as u64)),
            );
        }
        let hist = ctx.conversation.saturating_sub(cached);
        if hist > 0 {
            push_item(
                ink.context_level(ctx.level()),
                format!("Hist {}", compact_count(hist as u64)),
            );
        }
        if cached > 0 {
            push_item(
                ink.success,
                format!("Cache {}", compact_count(cached as u64)),
            );
        }
        // Clip cleanly if legend exceeds narrow sidebar width.
        let total_w: usize = spans.iter().map(Span::width).sum();
        if total_w > self.width {
            let mut compact = Vec::new();
            let items: [(&str, RColor, bool); 4] = [
                ("Sys", ink.accent_secondary, ctx.overhead > 0),
                ("Files", ink.accent, ctx.images > 0),
                ("Hist", ink.context_level(ctx.level()), hist > 0),
                ("Cache", ink.success, cached > 0),
            ];
            for (name, color, show) in items {
                if !show {
                    continue;
                }
                if !compact.is_empty() {
                    compact.push(self.span(" ", ink.muted));
                }
                compact.push(self.span("●", color));
                compact.push(self.span(name, ink.muted));
            }
            return Line::from(compact);
        }
        Line::from(spans)
    }

    /// Live Subagent & GPU/Slot Telemetry HUD with Unicode braille `tok/s`
    /// sparklines (`⣀⣤⣶⣿`) and slot utilization bars (`█░`).
    fn telemetry_hud(&self, state: &TuiState) -> Vec<Row> {
        let ink = self.ink;
        let snapshot = subagent_dock::session_snapshot();
        let samples: Vec<f64> = state.tok_per_sec_history.iter().copied().collect();
        if samples.is_empty() && snapshot.entries.is_empty() && snapshot.slots.is_empty() {
            return Vec::new();
        }
        let mut rows = Vec::new();
        let latest_tps = samples
            .last()
            .copied()
            .or_else(|| state.last_telemetry.as_ref().and_then(|t| t.tok_per_sec));
        let right_fig = latest_tps
            .filter(|&r| r >= 1.0)
            .map(|r| format!("{r:.0} tok/s"))
            .unwrap_or_default();

        let title_label = if !snapshot.entries.is_empty() || !snapshot.slots.is_empty() {
            "Telemetry"
        } else {
            "Speed"
        };
        rows.push(self.title(title_label, right_fig));

        if !samples.is_empty() {
            let spark_w = self.width.min(16);
            let spark = braille_sparkline(&samples, spark_w);
            let peak = samples.iter().copied().fold(0.0_f64, f64::max);
            let peak_label = if peak >= 1.0 {
                format!("max {peak:.0}")
            } else {
                String::new()
            };
            rows.push(Row::plain(
                self.text(spark, ink.accent),
                self.text(peak_label, ink.muted),
            ));
        }

        // GPU / concurrency slot utilization bars (`█░`).
        let total_in_use: usize = snapshot.slots.iter().map(|s| s.in_use).sum();
        let total_limit: usize = snapshot.slots.iter().map(|s| s.limit).sum();
        let total_queued: usize = snapshot.slots.iter().map(|s| s.queued).sum();
        if total_limit > 0 {
            let bar_w = self.width.saturating_sub(14).clamp(4, 10);
            let bar = slot_utilization_bar(total_in_use, total_limit, bar_w);
            let bar_color = if total_queued > 0 {
                ink.warning
            } else if total_in_use > 0 {
                ink.accent
            } else {
                ink.muted
            };
            let right_text = if total_queued > 0 {
                format!("{total_in_use}/{total_limit} · {total_queued}q")
            } else {
                format!("{total_in_use}/{total_limit} slots")
            };
            rows.push(Row {
                left: Line::from(vec![
                    self.span("Slots ", ink.muted),
                    self.span(bar, bar_color),
                ]),
                right: self.text(right_text, ink.secondary),
                target: Some(ClickTarget::ToggleAgents),
                url: None,
            });
        }

        // Compact active/recent subagent summary row (clickable to expand dock!).
        if !snapshot.entries.is_empty() {
            let label = subagent_dock::session_label();
            let shown = fit_cells(
                if label.is_empty() { "Agents" } else { &label },
                self.width.saturating_sub(8),
            );
            rows.push(Row {
                left: Line::from(vec![
                    self.span("▸ ", ink.accent),
                    self.span(shown, ink.secondary),
                ]),
                right: self.text("^T", ink.muted),
                target: Some(ClickTarget::ToggleAgents),
                url: None,
            });
        }
        rows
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
            let text = fit_cells(&item.content, self.width.saturating_sub(2));
            let line = vec![
                self.span(format!("{mark} "), mark_fg),
                self.span(text, text_fg),
            ];
            rows.push(Row::plain(Line::from(line), Line::default()));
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
        let ws = (!state.meta.workspace.as_os_str().is_empty())
            .then_some(state.meta.workspace.as_path());
        for (rev_idx, file) in files.iter().enumerate().rev().take(MAX_FILES) {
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
            let url = ansi::file_url(ws, &file.path, None);
            rows.push(Row {
                left: self.text(path, ink.secondary),
                right: delta,
                target: Some(ClickTarget::SidebarFile(rev_idx)),
                url,
            });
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
            rows.push(Row::plain(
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
            rows.push(Row::plain(Line::from(line), Line::default()));
        }
        if reviewers.len() > MAX_REVIEWERS {
            rows.push(self.more(reviewers.len() - MAX_REVIEWERS));
        }
        rows
    }
}
