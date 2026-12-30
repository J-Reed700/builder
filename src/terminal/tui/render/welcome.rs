//! Flagship centered Welcome Hero canvas shown when a session has no messages yet.
//!
//! Features a sculpted 3-row half-block geometric `BUILDOG` wordmark with a smooth
//! horizontal 3-stop TrueColor gradient, a 2-column Bento studio card pairing
//! Quick Workflows with Environment & Live Theme Swatches (zero sidebar duplication),
//! and a quiet typographic quick-action bar.

use super::{fill_rect_bg, lerp_rgb, tint_surface, workspace_breadcrumb};
use crate::terminal::tui::markdown_lines::{fit_cells, rcolor};
use crate::terminal::tui::state::TuiState;
use crate::terminal::ui::theme::{ColorDepth, Theme, ThemePreset};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

/// Sculpted geometric 3-row half-block wordmark for `BUILDOG` (33 cols).
const WORDMARK: [&str; 3] = [
    "█▀▀▄ █  █ ▀█▀ █    █▀▀▄ ▄▀▀▄ ▄▀▀▀",
    "█▀▀▄ █  █  █  █    █  █ █  █ █ ▀█",
    "▀▀▀   ▀▀  ▀▀▀ ▀▀▀▀ ▀▀▀   ▀▀   ▀▀▀",
];

pub fn render_welcome(state: &TuiState, area: Rect, buf: &mut Buffer, theme: Theme, styled: bool) {
    if area.width < 28 || area.height < 6 {
        return;
    }

    let surfaces = theme.surfaces();
    let canvas_bg = rcolor(surfaces.canvas_bg, theme);
    let card_bg = rcolor(surfaces.card_bg, theme);
    let hairline_fg = rcolor(surfaces.hairline, theme);
    let accent_fg = rcolor(theme.palette.accent, theme);
    let sec_accent = rcolor(surfaces.accent_secondary, theme);
    let primary_fg = rcolor(surfaces.text_primary, theme);
    let secondary_fg = rcolor(surfaces.text_secondary, theme);
    let muted_fg = rcolor(surfaces.text_muted, theme);
    let success_fg = rcolor(theme.palette.success, theme);
    let warning_fg = rcolor(theme.palette.warning, theme);
    let badge_bg = rcolor(surfaces.badge_bg, theme);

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

    let card_w = area.width.saturating_sub(6).clamp(36, 82);
    let card_x = area.x + (area.width.saturating_sub(card_w)) / 2;
    let show_wordmark = area.height >= 17 && card_w >= 46;
    let bento_two_col = card_w >= 68 && area.height >= 14;
    let card_h: u16 = if area.height < 13 { 6 } else { 8 };
    let wordmark_h: u16 = if show_wordmark { 6 } else { 3 };
    let total_h = wordmark_h + card_h + 2;
    let start_y = area.y + area.height.saturating_sub(total_h) / 2;
    let mut y = start_y;

    // 1. Sculpted Geometric Wordmark with smooth 3-stop horizontal gradient.
    if show_wordmark && y + 4 < area.bottom() {
        let wm_w = WORDMARK[0].width() as u16;
        let wm_x = card_x + card_w.saturating_sub(wm_w) / 2;
        for row_text in WORDMARK {
            let line = gradient_line(row_text, canvas_bg, theme, styled);
            Paragraph::new(line).render(Rect::new(wm_x, y, wm_w.min(card_w), 1), buf);
            y += 1;
        }
        y += 1;

        // Centered tagline + version chip.
        let ver = format!(" v{} ", env!("CARGO_PKG_VERSION"));
        let tagline = "Autonomous local & cloud engineering workspace";
        let full_w = (ver.width() + 2 + tagline.width()) as u16;
        let tx = card_x + card_w.saturating_sub(full_w) / 2;
        let tag_line = Line::from(vec![
            Span::styled(ver, s(accent_fg, badge_bg, true)),
            Span::styled("  ", s(muted_fg, canvas_bg, false)),
            Span::styled(
                fit_cells(tagline, usize::from(card_w).saturating_sub(12)),
                s(muted_fg, canvas_bg, false),
            ),
        ]);
        Paragraph::new(tag_line).render(Rect::new(tx, y, card_w.min(full_w + 2), 1), buf);
        y += 2;
    } else if y + 2 < area.bottom() {
        let hdr = Line::from(vec![
            Span::styled("◆  ", s(accent_fg, canvas_bg, true)),
            Span::styled("BUILDOG", s(primary_fg, canvas_bg, true)),
            Span::styled(
                format!("  v{}", env!("CARGO_PKG_VERSION")),
                s(muted_fg, canvas_bg, false),
            ),
        ]);
        Paragraph::new(hdr).render(Rect::new(card_x, y, card_w, 1), buf);
        y += 2;
    }

    // 2. Elevated Bento Studio Card.
    if y + card_h <= area.bottom() {
        let card_rect = Rect::new(card_x, y, card_w, card_h);
        if styled {
            fill_rect_bg(buf, card_rect, card_bg);
        }
        let border_style = if styled {
            RStyle::default().fg(hairline_fg).bg(card_bg)
        } else {
            RStyle::default()
        };
        let ws_name = workspace_breadcrumb(&state.meta.workspace_short, 28);
        let mut title_left = vec![
            Span::styled(" ◆ ", s(accent_fg, card_bg, true)),
            Span::styled(
                if ws_name.is_empty() {
                    "Studio ".to_owned()
                } else {
                    format!("{ws_name} ")
                },
                s(primary_fg, card_bg, true),
            ),
        ];
        if let Some(branch) = state.meta.branch.as_deref() {
            let br = fit_cells(branch, 18);
            title_left.push(Span::styled(
                format!("⎇ {br} "),
                s(accent_fg, card_bg, false),
            ));
        }

        let sid = crate::terminal::ui::short_id(&state.meta.session_id);
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title_top(Line::from(title_left));
        if !sid.is_empty() {
            block = block.title_top(
                Line::from(Span::styled(
                    format!(" #{sid} "),
                    s(muted_fg, card_bg, false),
                ))
                .right_aligned(),
            );
        }
        let inner = block.inner(card_rect);
        block.render(card_rect, buf);

        if bento_two_col && inner.height >= 6 {
            let left_w = (inner.width / 2).saturating_sub(1);
            let right_x = inner.x + left_w + 3;
            let right_w = inner.right().saturating_sub(right_x);

            // Vertical hairline center divider inside card.
            let div_x = inner.x + left_w + 1;
            let div_style = if styled {
                RStyle::default().fg(hairline_fg).bg(card_bg)
            } else {
                RStyle::default()
            };
            for dy in inner.top()..inner.bottom() {
                if let Some(cell) = buf.cell_mut((div_x, dy)) {
                    cell.set_symbol("│");
                    cell.set_style(div_style);
                }
            }

            // Left Column: Quick Workflows.
            let lw = usize::from(left_w).saturating_sub(2);
            let wf_rows = vec![
                Line::from(Span::styled(" WORKFLOWS", s(muted_fg, card_bg, true))),
                workflow_row(
                    "/plan",
                    "Architect read-only first",
                    lw,
                    accent_fg,
                    secondary_fg,
                    card_bg,
                    styled,
                ),
                workflow_row(
                    "/review",
                    "Multi-model review panel",
                    lw,
                    sec_accent,
                    secondary_fg,
                    card_bg,
                    styled,
                ),
                workflow_row(
                    "/routing",
                    "Assign role models",
                    lw,
                    accent_fg,
                    secondary_fg,
                    card_bg,
                    styled,
                ),
                workflow_row(
                    "@file",
                    "Pin files into context",
                    lw,
                    success_fg,
                    secondary_fg,
                    card_bg,
                    styled,
                ),
                workflow_row(
                    "^K",
                    "Open command palette",
                    lw,
                    warning_fg,
                    secondary_fg,
                    card_bg,
                    styled,
                ),
            ];
            Paragraph::new(wf_rows)
                .render(Rect::new(inner.x + 1, inner.y, left_w, inner.height), buf);

            // Right Column: Environment + Live Theme Swatches.
            let rw = usize::from(right_w).saturating_sub(1);
            let model_str = fit_cells(&state.meta.model, rw.saturating_sub(8));
            let ctx_str = match state.meta.context_limit {
                Some(limit) if limit > 0 => format!(
                    "{} window",
                    crate::terminal::ui::compact_count(limit as u64)
                ),
                _ => "adaptive".to_owned(),
            };
            let (mode_label, mode_col) = if state.meta.plan_mode {
                (" ◈ Plan ", surfaces.accent_secondary)
            } else {
                match state.meta.approval {
                    Some(builder_app::agent::ApprovalMode::Trust) => {
                        (" ● Auto ", theme.palette.success)
                    }
                    Some(builder_app::agent::ApprovalMode::Ask) => {
                        (" ◇ Approve ", theme.palette.warning)
                    }
                    Some(builder_app::agent::ApprovalMode::ReadOnly) => {
                        (" ○ Read-only ", surfaces.text_muted)
                    }
                    None => (" ● Ready ", theme.palette.accent),
                }
            };
            let mode_bg = tint_surface(mode_col, surfaces.card_bg, theme);

            let mut swatch_spans = vec![Span::styled("Theme   ", s(muted_fg, card_bg, false))];
            for (idx, preset) in ThemePreset::ALL.iter().enumerate() {
                if idx > 0 {
                    swatch_spans.push(Span::styled(" ", s(muted_fg, card_bg, false)));
                }
                let active = *preset == theme.preset;
                let dot = if active { "●" } else { "○" };
                swatch_spans.push(Span::styled(
                    dot,
                    s(rcolor(preset.swatch(), theme), card_bg, active),
                ));
            }
            swatch_spans.push(Span::styled(
                format!("  {}", theme.preset.label()),
                s(secondary_fg, card_bg, false),
            ));

            let env_rows = vec![
                Line::from(Span::styled("ENVIRONMENT", s(muted_fg, card_bg, true))),
                Line::from(vec![
                    Span::styled("Model   ", s(muted_fg, card_bg, false)),
                    Span::styled(model_str, s(primary_fg, card_bg, true)),
                ]),
                Line::from(vec![
                    Span::styled("Context ", s(muted_fg, card_bg, false)),
                    Span::styled(
                        fit_cells(&ctx_str, rw.saturating_sub(8)),
                        s(secondary_fg, card_bg, false),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("Posture ", s(muted_fg, card_bg, false)),
                    Span::styled(mode_label, s(rcolor(mode_col, theme), mode_bg, true)),
                ]),
                Line::from(swatch_spans),
                Line::from(Span::styled(
                    "Switch look anytime with /theme",
                    s(muted_fg, card_bg, false),
                )),
            ];
            Paragraph::new(env_rows)
                .render(Rect::new(right_x, inner.y, right_w, inner.height), buf);
        } else {
            // Compact single-column summary for narrower terminals.
            let val_w = usize::from(inner.width).saturating_sub(12).max(8);
            let rows = vec![
                Line::from(vec![
                    Span::styled(" Model   ", s(muted_fg, card_bg, false)),
                    Span::styled(
                        fit_cells(&state.meta.model, val_w),
                        s(accent_fg, card_bg, true),
                    ),
                ]),
                Line::from(vec![
                    Span::styled(" Mode    ", s(muted_fg, card_bg, false)),
                    Span::styled(
                        fit_cells(&state.meta.approval_label, val_w),
                        s(success_fg, card_bg, false),
                    ),
                ]),
                Line::from(vec![
                    Span::styled(" Theme   ", s(muted_fg, card_bg, false)),
                    Span::styled(theme.preset.label(), s(secondary_fg, card_bg, false)),
                ]),
                Line::from(Span::styled(
                    " Type a task below, @files, or ^K for commands.",
                    s(muted_fg, card_bg, false),
                )),
            ];
            Paragraph::new(rows).render(inner, buf);
        }
        y += card_h + 1;
    }

    // 3. Quiet centered typographic quick-action bar below the bento card.
    if y < area.bottom() {
        let caps: &[(&str, &str)] = &[
            ("/", "commands"),
            ("@", "files"),
            ("^K", "palette"),
            ("^B", "sidebar"),
            ("/theme", "themes"),
        ];
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;
        let max_w = usize::from(card_w);
        for (idx, (key, desc)) in caps.iter().enumerate() {
            let chunk_w = key.width() + 1 + desc.width() + if idx > 0 { 3 } else { 0 };
            if used + chunk_w > max_w {
                break;
            }
            if idx > 0 {
                spans.push(Span::styled("   ", s(muted_fg, canvas_bg, false)));
            }
            spans.push(Span::styled(
                (*key).to_owned(),
                s(accent_fg, canvas_bg, true),
            ));
            spans.push(Span::styled(
                format!(" {desc}"),
                s(muted_fg, canvas_bg, false),
            ));
            used += chunk_w;
        }
        let lx = card_x + card_w.saturating_sub(used as u16) / 2;
        Paragraph::new(Line::from(spans)).render(Rect::new(lx, y, card_w, 1), buf);
    }
}

fn gradient_line(text: &str, bg: RColor, theme: Theme, styled: bool) -> Line<'static> {
    if !styled {
        return Line::from(Span::raw(text.to_owned()));
    }
    let surfaces = theme.surfaces();
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len().max(1);
    let c0 = theme.palette.accent.rgb;
    let c1 = surfaces.border_focus.rgb;
    let c2 = surfaces.accent_secondary.rgb;

    let spans: Vec<Span<'static>> = chars
        .into_iter()
        .enumerate()
        .map(|(idx, ch)| {
            let fg = if theme.depth == ColorDepth::TrueColor {
                let t = idx as f32 / (total.saturating_sub(1).max(1)) as f32;
                let (r, g, b) = if t < 0.5 {
                    lerp_rgb(c0, c1, t * 2.0)
                } else {
                    lerp_rgb(c1, c2, (t - 0.5) * 2.0)
                };
                RColor::Rgb(r, g, b)
            } else {
                rcolor(theme.palette.accent, theme)
            };
            Span::styled(
                ch.to_string(),
                RStyle::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
            )
        })
        .collect();
    Line::from(spans)
}

fn workflow_row(
    cmd: &str,
    desc: &str,
    width: usize,
    cmd_fg: RColor,
    desc_fg: RColor,
    bg: RColor,
    styled: bool,
) -> Line<'static> {
    let cmd_style = if styled {
        RStyle::default()
            .fg(cmd_fg)
            .bg(bg)
            .add_modifier(Modifier::BOLD)
    } else {
        RStyle::default()
    };
    let desc_style = if styled {
        RStyle::default().fg(desc_fg).bg(bg)
    } else {
        RStyle::default()
    };
    let desc_fit = fit_cells(desc, width.saturating_sub(10));
    Line::from(vec![
        Span::styled(format!(" {:<9}", cmd), cmd_style),
        Span::styled(desc_fit, desc_style),
    ])
}
