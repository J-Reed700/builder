//! Mission Control right-hand sidebar (`36` cols on wide terminals, toggleable
//! with `Ctrl+B`). Displays live Session info, Context Gauge & Telemetry,
//! Active Tasks, Modified Files with `+N -M`, Subagents & Slots, and Routing.

use super::fill_rect_bg;
use crate::terminal::tui::markdown_lines::{fit_cells, fit_path_tail, rcolor};
use crate::terminal::tui::state::{TuiState, format_duration};
use crate::terminal::ui::{compact_count, subagent_dock, theme::Theme};
use builder_core::domain::todo::Status as TodoStatus;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn render_sidebar(state: &TuiState, area: Rect, buf: &mut Buffer, theme: Theme, styled: bool) {
    if area.width < 20 || area.height < 6 {
        return;
    }

    let surfaces = theme.surfaces();
    let sb_bg = rcolor(surfaces.sidebar_bg, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let sec_accent = rcolor(surfaces.accent_secondary, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let secondary_fg = rcolor(surfaces.text_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let success_fg = rcolor(theme.palette.success, theme);
    let warning_fg = rcolor(theme.palette.warning, theme);
    let danger_fg = rcolor(theme.palette.danger, theme);
    let badge_bg = rcolor(surfaces.badge_bg, theme);

    if styled {
        fill_rect_bg(buf, area, sb_bg);
    }

    // Crisp left hairline separator (`│`).
    let sep_style = if styled {
        RStyle::default().fg(hairline_fg).bg(sb_bg)
    } else {
        RStyle::default()
    };
    for y in area.top()..area.bottom() {
        if let Some(cell) = buf.cell_mut((area.x, y)) {
            cell.set_symbol("│");
            cell.set_style(sep_style);
        }
    }

    let inner = Rect::new(
        area.x + 2,
        area.y + 1,
        area.width.saturating_sub(3),
        area.height.saturating_sub(1),
    );
    let w = usize::from(inner.width).max(10);

    let s = |fg: RColor, bold: bool| -> RStyle {
        if !styled {
            return RStyle::default();
        }
        let mut st = RStyle::default().fg(fg).bg(sb_bg);
        if bold {
            st = st.add_modifier(Modifier::BOLD);
        }
        st
    };

    let mut lines: Vec<Line<'static>> = Vec::new();

    // ── SECTION 1: SESSION ─────────────────────────────────────────────────
    lines.push(section_header(
        "SESSION",
        None,
        w,
        muted_fg,
        hairline_fg,
        sb_bg,
        styled,
    ));
    let ws = fit_path_tail(&state.meta.workspace_short, w.saturating_sub(9));
    lines.push(kv(
        "Project", &ws, primary_fg, true, muted_fg, sb_bg, styled,
    ));
    if let Some(branch) = state.meta.branch.as_deref() {
        lines.push(kv(
            "Branch",
            &fit_cells(&format!("⎇ {branch}"), w.saturating_sub(9)),
            accent_fg,
            false,
            muted_fg,
            sb_bg,
            styled,
        ));
    }
    if !state.meta.model.is_empty() {
        let model = fit_cells(&state.meta.model, w.saturating_sub(9));
        lines.push(kv(
            "Model",
            &model,
            secondary_fg,
            false,
            muted_fg,
            sb_bg,
            styled,
        ));
    }
    if let Some(effort) = state.meta.effort.as_deref() {
        lines.push(kv(
            "Effort",
            &fit_cells(effort, w.saturating_sub(9)),
            sec_accent,
            false,
            muted_fg,
            sb_bg,
            styled,
        ));
    }
    let (mode_text, mode_color) = if state.meta.plan_mode {
        ("◈ Plan mode".to_owned(), sec_accent)
    } else if state.meta.paused {
        ("⏸ Paused".to_owned(), warning_fg)
    } else {
        match state.meta.approval {
            Some(builder_app::agent::ApprovalMode::Trust) => {
                ("● Auto (all tools)".to_owned(), success_fg)
            }
            Some(builder_app::agent::ApprovalMode::Ask) => {
                ("◇ Approve changes".to_owned(), warning_fg)
            }
            Some(builder_app::agent::ApprovalMode::ReadOnly) => {
                ("○ Read-only".to_owned(), muted_fg)
            }
            None => (format!("● {}", state.meta.approval_label), secondary_fg),
        }
    };
    lines.push(kv(
        "Mode",
        &fit_cells(&mode_text, w.saturating_sub(9)),
        mode_color,
        false,
        muted_fg,
        sb_bg,
        styled,
    ));
    lines.push(kv(
        "Theme",
        theme.preset.label(),
        muted_fg,
        false,
        muted_fg,
        sb_bg,
        styled,
    ));

    // ── SECTION 2: CONTEXT & TELEMETRY ────────────────────────────────────
    lines.push(Line::from(""));
    let limit = state.meta.context_limit.unwrap_or(0);
    let pct = if limit > 0 {
        state.meta.context_used.saturating_mul(100) / limit.max(1)
    } else {
        0
    };
    let pct_badge = if limit > 0 {
        Some(format!("{pct}%"))
    } else {
        None
    };
    lines.push(section_header(
        "CONTEXT",
        pct_badge.as_deref(),
        w,
        muted_fg,
        hairline_fg,
        sb_bg,
        styled,
    ));
    if limit > 0 {
        let bar_w = w.saturating_sub(1).clamp(10, 28);
        let filled = (pct.min(100) * bar_w).div_ceil(100).min(bar_w);
        let bar_color = match pct {
            0..=59 => success_fg,
            60..=84 => warning_fg,
            _ => danger_fg,
        };
        lines.push(Line::from(vec![
            Span::styled("█".repeat(filled), s(bar_color, false)),
            Span::styled("░".repeat(bar_w - filled), s(hairline_fg, false)),
        ]));
        lines.push(Line::from(Span::styled(
            format!(
                "{} / {} tokens",
                compact_count(state.meta.context_used as u64),
                compact_count(limit as u64)
            ),
            s(secondary_fg, false),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            format!(
                "{} tokens used",
                compact_count(state.meta.context_used as u64)
            ),
            s(secondary_fg, false),
        )));
    }
    if let Some(tel) = &state.last_telemetry {
        let mut metrics = format!(
            "In {} · Out {}",
            compact_count(tel.input_tokens),
            compact_count(tel.output_tokens)
        );
        if let Some(tps) = tel.tok_per_sec
            && tps >= 1.0
        {
            metrics.push_str(&format!(" · {tps:.0} t/s"));
        }
        lines.push(Line::from(Span::styled(
            fit_cells(&metrics, w),
            s(muted_fg, false),
        )));
    }

    // ── SECTION 3: TASKS (when todos exist) ───────────────────────────────
    if let Some(list) = &state.todos
        && !list.items.is_empty()
    {
        lines.push(Line::from(""));
        let done = list
            .items
            .iter()
            .filter(|i| i.status == TodoStatus::Completed)
            .count();
        let total = list.items.len();
        let tag = format!("{done}/{total}");
        lines.push(section_header(
            "TASKS",
            Some(&tag),
            w,
            muted_fg,
            hairline_fg,
            sb_bg,
            styled,
        ));
        for item in list.items.iter().take(6) {
            let (glyph, g_fg, t_fg, bold) = match item.status {
                TodoStatus::Completed => ("✓", success_fg, muted_fg, false),
                TodoStatus::InProgress => ("▸", accent_fg, primary_fg, true),
                TodoStatus::Pending => ("○", muted_fg, secondary_fg, false),
            };
            let text = fit_cells(&item.content, w.saturating_sub(3));
            lines.push(Line::from(vec![
                Span::styled(format!("{glyph} "), s(g_fg, true)),
                Span::styled(text, s(t_fg, bold)),
            ]));
        }
        if list.items.len() > 6 {
            lines.push(Line::from(Span::styled(
                format!("  +{} more tasks", list.items.len() - 6),
                s(muted_fg, false),
            )));
        }
    }

    // ── SECTION 4: MODIFIED FILES (when edits happened) ───────────────────
    if !state.modified_files.is_empty() {
        lines.push(Line::from(""));
        let count_tag = format!("{}", state.modified_files.len());
        lines.push(section_header(
            "MODIFIED FILES",
            Some(&count_tag),
            w,
            muted_fg,
            hairline_fg,
            sb_bg,
            styled,
        ));
        for file in state.modified_files.iter().rev().take(6) {
            let add_str = if file.added > 0 || file.removed == 0 {
                format!("+{}", file.added)
            } else {
                String::new()
            };
            let del_str = if file.removed > 0 {
                format!("-{}", file.removed)
            } else {
                String::new()
            };
            let stats_w = add_str.width()
                + del_str.width()
                + usize::from(!add_str.is_empty() && !del_str.is_empty())
                + 1;
            let path_w = w.saturating_sub(stats_w + 3).max(8);
            let name = fit_cells(&file.path, path_w);
            let gap = w.saturating_sub(2 + name.width() + stats_w);
            let mut row = vec![
                Span::styled("M ", s(warning_fg, true)),
                Span::styled(name, s(primary_fg, false)),
                Span::styled(" ".repeat(gap + 1), s(muted_fg, false)),
            ];
            if !add_str.is_empty() {
                row.push(Span::styled(add_str, s(success_fg, true)));
            }
            if !del_str.is_empty() {
                if file.added > 0 {
                    row.push(Span::styled(" ", s(muted_fg, false)));
                }
                row.push(Span::styled(del_str, s(danger_fg, true)));
            }
            lines.push(Line::from(row));
        }
    }

    // ── SECTION 5: SUBAGENTS (live monitor snapshot) ──────────────────────
    let subagent_snap = subagent_dock::session_snapshot();
    if !subagent_snap.entries.is_empty() {
        lines.push(Line::from(""));
        let slot_tag = subagent_snap
            .slots
            .first()
            .map(|sl| format!("{}/{} slots", sl.in_use, sl.limit))
            .or_else(|| Some(format!("{}", subagent_snap.entries.len())));
        lines.push(section_header(
            "SUBAGENTS",
            slot_tag.as_deref(),
            w,
            muted_fg,
            hairline_fg,
            sb_bg,
            styled,
        ));
        let spin = SPINNER_FRAMES[(state.tick as usize) % SPINNER_FRAMES.len()];
        for entry in subagent_snap.entries.iter().take(5) {
            let (glyph, g_fg) = match entry.state {
                subagent_dock::MonitorState::Running => (spin, accent_fg),
                subagent_dock::MonitorState::WaitingForSlot => ("⏳", warning_fg),
                subagent_dock::MonitorState::WaitingApproval => ("◇", warning_fg),
                subagent_dock::MonitorState::Done => ("✓", success_fg),
                subagent_dock::MonitorState::Failed => ("✕", danger_fg),
                subagent_dock::MonitorState::Cancelled => ("■", muted_fg),
            };
            let dur = format_duration(entry.elapsed_ms as f64 / 1000.0);
            let title_w = w.saturating_sub(dur.width() + 4).max(8);
            let title = fit_cells(&entry.title, title_w);
            let gap = w.saturating_sub(2 + title.width() + dur.width());
            lines.push(Line::from(vec![
                Span::styled(format!("{glyph} "), s(g_fg, true)),
                Span::styled(title, s(primary_fg, false)),
                Span::styled(" ".repeat(gap), s(muted_fg, false)),
                Span::styled(dur, s(muted_fg, false)),
            ]));
            let mut sub_meta = entry.state.label().to_owned();
            if entry.total_tokens > 0 {
                sub_meta.push_str(&format!(" · {} tok", compact_count(entry.total_tokens)));
            }
            lines.push(Line::from(Span::styled(
                format!("  {}", fit_cells(&sub_meta, w.saturating_sub(2))),
                s(muted_fg, false),
            )));
        }
    }

    // ── SECTION 6: ROLE ROUTING (when configured) ─────────────────────────
    if !state.meta.routing_summary.is_empty() {
        lines.push(Line::from(""));
        lines.push(section_header(
            "ROUTING",
            None,
            w,
            muted_fg,
            hairline_fg,
            sb_bg,
            styled,
        ));
        for (role, target) in state.meta.routing_summary.iter().take(4) {
            lines.push(kv(
                role,
                &fit_cells(target, w.saturating_sub(9)),
                accent_fg,
                false,
                muted_fg,
                sb_bg,
                styled,
            ));
        }
    }

    // Footer tip pinned at bottom of sidebar if room remains.
    let inner_h = usize::from(inner.height);
    if lines.len() + 2 <= inner_h {
        let pad = inner_h - lines.len() - 1;
        for _ in 0..pad {
            lines.push(Line::from(""));
        }
        let tip = Line::from(vec![
            Span::styled(
                " ^B ",
                if styled {
                    RStyle::default()
                        .fg(accent_fg)
                        .bg(badge_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    RStyle::default()
                },
            ),
            Span::styled(" Sidebar  ·  ", s(muted_fg, false)),
            Span::styled("PgUp/Dn", s(secondary_fg, false)),
            Span::styled(" Scroll", s(muted_fg, false)),
        ]);
        lines.push(tip);
    }

    Paragraph::new(lines).render(inner, buf);
}

fn section_header(
    title: &str,
    right: Option<&str>,
    width: usize,
    muted_fg: RColor,
    hairline_fg: RColor,
    bg: RColor,
    styled: bool,
) -> Line<'static> {
    let title_style = if styled {
        RStyle::default()
            .fg(muted_fg)
            .bg(bg)
            .add_modifier(Modifier::BOLD)
    } else {
        RStyle::default()
    };
    let rule_style = if styled {
        RStyle::default().fg(hairline_fg).bg(bg)
    } else {
        RStyle::default()
    };
    let right_str = right.unwrap_or("");
    let right_w = if right_str.is_empty() {
        0
    } else {
        right_str.width() + 1
    };
    let rule_w = width.saturating_sub(title.width() + right_w + 2);
    let mut spans = vec![
        Span::styled(title.to_owned(), title_style),
        Span::styled(format!(" {}", "─".repeat(rule_w)), rule_style),
    ];
    if !right_str.is_empty() {
        spans.push(Span::styled(format!(" {right_str}"), title_style));
    }
    Line::from(spans)
}

fn kv(
    label: &str,
    value: &str,
    val_fg: RColor,
    val_bold: bool,
    muted_fg: RColor,
    bg: RColor,
    styled: bool,
) -> Line<'static> {
    let l_style = if styled {
        RStyle::default().fg(muted_fg).bg(bg)
    } else {
        RStyle::default()
    };
    let mut v_style = if styled {
        RStyle::default().fg(val_fg).bg(bg)
    } else {
        RStyle::default()
    };
    if styled && val_bold {
        v_style = v_style.add_modifier(Modifier::BOLD);
    }
    Line::from(vec![
        Span::styled(format!("{:<8} ", label), l_style),
        Span::styled(value.to_owned(), v_style),
    ])
}
