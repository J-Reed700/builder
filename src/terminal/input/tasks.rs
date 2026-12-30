//! Interactive `/tasks` subagent list and scrollable subagent transcript viewer
//! (with full cursor/editing/paste follow-up messaging and stop controls). Pure
//! terminal UI with no dependency on providers, HTTP, or SQLite
//! (`tests/architecture/main.rs`).
use crate::terminal::input::{
    buffer::Buffer,
    layout::Layout,
    menu::{self, Row, Screen, Value, View},
    subagents::{compact_tokens, format_context, format_elapsed},
};
use crate::terminal::tui::{events, render::modals::centered_rect};
use crate::terminal::ui::{safe, short_id, theme};
use crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
    },
    execute, terminal,
};
use ratatui::layout::Rect;
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone)]
pub struct TaskEntry {
    pub call_id: String,
    pub session_id: String,
    pub description: String,
    pub model: String,
    pub status_label: String,
    pub is_active: bool,
    pub actions: usize,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    pub summary: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TasksOutcome {
    Close,
    Inspect(String),
    Stop(String),
}

#[derive(Debug, Clone)]
pub struct TranscriptView {
    pub session_id: String,
    pub call_id: String,
    pub description: String,
    pub model: String,
    pub status_label: String,
    pub is_active: bool,
    pub actions: usize,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    pub messages: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptOutcome {
    Close,
    Stop(String),
    SendMessage { session_id: String, message: String },
}

pub fn format_task_meta(entry: &TaskEntry) -> String {
    let mut parts = vec![entry.status_label.clone()];
    if !entry.model.is_empty() {
        parts.push(entry.model.clone());
    }
    parts.push(format!(
        "{} {}",
        entry.actions,
        if entry.actions == 1 {
            "action"
        } else {
            "actions"
        }
    ));
    if let Some(ctx) = format_context(entry.context_used, entry.context_window) {
        parts.push(ctx);
    } else if entry.total_tokens > 0 {
        parts.push(format!(
            "{} tok",
            compact_tokens(entry.total_tokens as usize)
        ));
    }
    if entry.elapsed_ms > 0 {
        parts.push(format_elapsed(entry.elapsed_ms));
    }
    parts.join(" · ")
}

/// Interactive `/tasks` picker listing running and finished subagents.
pub fn browse_tasks(entries: &[TaskEntry], plain: bool) -> io::Result<TasksOutcome> {
    if entries.is_empty() {
        println!(
            "\n  {}",
            theme::muted("No subagent tasks in this session yet.")
        );
        return Ok(TasksOutcome::Close);
    }
    if plain {
        println!("\n  Subagent tasks ({}):", entries.len());
        for (i, entry) in entries.iter().enumerate() {
            println!(
                "  {:>2}. {} — {}",
                i + 1,
                safe(&entry.description),
                safe(&format_task_meta(entry))
            );
        }
        print!("  Enter number to inspect (or blank to close): ");
        io::stdout().flush()?;
        let Some(choice) = menu::read_choice()? else {
            return Ok(TasksOutcome::Close);
        };
        if let Ok(num) = choice.trim().parse::<usize>()
            && let Some(entry) = num.checked_sub(1).and_then(|i| entries.get(i))
        {
            return Ok(TasksOutcome::Inspect(entry.session_id.clone()));
        }
        return Ok(TasksOutcome::Close);
    }

    let _screen = Screen::enter()?;
    let mut selected = 0usize;
    let mut scroll = 0usize;
    loop {
        let rows: Vec<Row> = entries
            .iter()
            .map(|entry| Row::Item {
                label: entry.description.clone(),
                value: Value::Text(format_task_meta(entry)),
            })
            .collect();
        let entry = &entries[selected];
        let note = entry
            .error
            .as_deref()
            .or(entry.summary.as_deref())
            .unwrap_or("Enter opens transcript · x stops a running agent");
        let view = View {
            title: "Subagent tasks",
            subtitle: &format!("{} task(s) in this session", entries.len()),
            rows: &rows,
            selected,
            note,
            alert: false,
            hint: "↑/↓ select · enter inspect transcript · x stop · esc close",
        };
        menu::draw(&view, &mut scroll)?;

        let Some(key) = menu::read_key(false)? else {
            continue;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Ok(TasksOutcome::Close),
            KeyCode::Char('c') | KeyCode::Char('d') if ctrl => return Ok(TasksOutcome::Close),
            KeyCode::Up | KeyCode::Char('k') => {
                selected = selected.checked_sub(1).unwrap_or(entries.len() - 1);
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                selected = (selected + 1) % entries.len();
            }
            KeyCode::Enter => {
                return Ok(TasksOutcome::Inspect(entries[selected].session_id.clone()));
            }
            KeyCode::Char('x') => {
                if entries[selected].is_active {
                    return Ok(TasksOutcome::Stop(entries[selected].call_id.clone()));
                }
            }
            KeyCode::Char(c @ '1'..='9') => {
                let idx = (c as usize) - ('1' as usize);
                if let Some(target) = entries.get(idx) {
                    return Ok(TasksOutcome::Inspect(target.session_id.clone()));
                }
            }
            _ => {}
        }
    }
}

struct PasteModeGuard;

impl PasteModeGuard {
    fn enter() -> io::Result<Self> {
        execute!(io::stdout(), EnableBracketedPaste)?;
        Ok(Self)
    }
}

impl Drop for PasteModeGuard {
    fn drop(&mut self) {
        // The chat underneath takes pastes too, and goes on needing them.
        if !crate::terminal::tui::is_active() {
            let _ = execute!(io::stdout(), DisableBracketedPaste, cursor::Hide);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ComposeAction {
    Continue,
    Cancel,
    Submit(String),
}

fn handle_compose_event(draft: &mut Buffer, event: Event) -> ComposeAction {
    match event {
        Event::Paste(text) => {
            let _ = draft.insert(&text, true);
            ComposeAction::Continue
        }
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            match key.code {
                KeyCode::Esc => {
                    draft.clear();
                    ComposeAction::Cancel
                }
                KeyCode::Char('c') if ctrl => {
                    draft.clear();
                    ComposeAction::Cancel
                }
                KeyCode::Enter => {
                    let msg = draft.content().trim().to_owned();
                    if msg.is_empty() {
                        ComposeAction::Cancel
                    } else {
                        ComposeAction::Submit(msg)
                    }
                }
                KeyCode::Left if alt || ctrl => {
                    draft.word_left();
                    ComposeAction::Continue
                }
                KeyCode::Right if alt || ctrl => {
                    draft.word_right();
                    ComposeAction::Continue
                }
                KeyCode::Left => {
                    draft.left();
                    ComposeAction::Continue
                }
                KeyCode::Right => {
                    draft.right();
                    ComposeAction::Continue
                }
                KeyCode::Home => {
                    draft.home();
                    ComposeAction::Continue
                }
                KeyCode::End => {
                    draft.end();
                    ComposeAction::Continue
                }
                KeyCode::Backspace if alt => {
                    draft.delete_word();
                    ComposeAction::Continue
                }
                KeyCode::Backspace => {
                    draft.backspace();
                    ComposeAction::Continue
                }
                KeyCode::Delete => {
                    draft.delete();
                    ComposeAction::Continue
                }
                KeyCode::Char('a') if ctrl => {
                    draft.home();
                    ComposeAction::Continue
                }
                KeyCode::Char('e') if ctrl => {
                    draft.end();
                    ComposeAction::Continue
                }
                KeyCode::Char('u') if ctrl => {
                    draft.clear();
                    ComposeAction::Continue
                }
                KeyCode::Char('w') if ctrl => {
                    draft.delete_word();
                    ComposeAction::Continue
                }
                KeyCode::Char('k') if ctrl => {
                    draft.kill_to_eol();
                    ComposeAction::Continue
                }
                KeyCode::Char('z') if ctrl => {
                    draft.undo();
                    ComposeAction::Continue
                }
                KeyCode::Char('y') if ctrl => {
                    draft.redo();
                    ComposeAction::Continue
                }
                KeyCode::Char('b' | 'B') if alt => {
                    draft.word_left();
                    ComposeAction::Continue
                }
                KeyCode::Char('f' | 'F') if alt => {
                    draft.word_right();
                    ComposeAction::Continue
                }
                KeyCode::Char('d' | 'D') if alt => {
                    draft.delete_word_forward();
                    ComposeAction::Continue
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    let _ = draft.insert(&c.to_string(), false);
                    ComposeAction::Continue
                }
                _ => ComposeAction::Continue,
            }
        }
        _ => ComposeAction::Continue,
    }
}

/// Interactive scrollable transcript viewer for a single subagent child session.
pub fn view_transcript(view: &TranscriptView, plain: bool) -> io::Result<TranscriptOutcome> {
    if plain {
        println!(
            "\n  Subagent · {} ({})",
            safe(&view.description),
            safe(&view.status_label)
        );
        for (role, body) in &view.messages {
            println!("\n  [{}]\n{}", safe(role), safe(body));
        }
        return Ok(TranscriptOutcome::Close);
    }

    let _screen = Screen::enter()?;
    let _paste = PasteModeGuard::enter()?;
    let mut scroll = 0usize;
    let mut composing = false;
    let mut draft = Buffer::default();

    loop {
        let (cols, rows) = terminal::size()?;
        let (dialog, viewport) = transcript_layout(menu::dialog_area(cols, rows), composing);
        let width = usize::from(dialog.width).saturating_sub(6);
        let body_lines = build_transcript_lines(&view.messages, width);
        let max_scroll = body_lines.len().saturating_sub(viewport);
        if scroll > max_scroll {
            scroll = max_scroll;
        }

        draw_transcript(view, &body_lines, scroll, composing, &draft)?;

        let event = events::wait()?;
        if let Some(lines) = events::wheel(&event)? {
            scroll = scroll.saturating_add_signed(lines).min(max_scroll);
            continue;
        }
        if composing {
            match handle_compose_event(&mut draft, event) {
                ComposeAction::Continue => {}
                ComposeAction::Cancel => composing = false,
                ComposeAction::Submit(message) => {
                    return Ok(TranscriptOutcome::SendMessage {
                        session_id: view.session_id.clone(),
                        message,
                    });
                }
            }
            continue;
        }

        let Event::Key(key) = event else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Ok(TranscriptOutcome::Close),
            KeyCode::Char('c') | KeyCode::Char('d') if ctrl => return Ok(TranscriptOutcome::Close),
            KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => scroll = (scroll + 1).min(max_scroll),
            KeyCode::PageUp => scroll = scroll.saturating_sub(viewport),
            KeyCode::PageDown => scroll = (scroll + viewport).min(max_scroll),
            KeyCode::Home | KeyCode::Char('g') => scroll = 0,
            KeyCode::End | KeyCode::Char('G') => scroll = max_scroll,
            KeyCode::Char('m') => {
                composing = true;
                draft = Buffer::default();
            }
            KeyCode::Char('x') if view.is_active => {
                return Ok(TranscriptOutcome::Stop(view.call_id.clone()));
            }
            _ => {}
        }
    }
}

/// The transcript dialog inside `area`, and how many transcript rows it shows:
/// what its border, the two header rows and the footer leave.
fn transcript_layout(area: Rect, composing: bool) -> (Rect, usize) {
    let width = area.width.saturating_sub(4).clamp(44, 114);
    let height = area.height.saturating_sub(2).clamp(10, 42);
    let rect = centered_rect(area, width, height);
    let chrome = if composing { 7 } else { 6 };
    (rect, usize::from(rect.height.saturating_sub(chrome)).max(1))
}

fn build_transcript_lines(messages: &[(String, String)], width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for (role, body) in messages {
        out.push(format!(
            "  {}",
            theme::accent(&format!("── {} ──", safe(role)))
        ));
        for raw in body.lines() {
            let cleaned = safe(raw);
            if cleaned.is_empty() {
                out.push(String::new());
                continue;
            }
            for chunk in super::layout::wrap(&cleaned, width.max(8)) {
                out.push(format!("  {chunk}"));
            }
        }
        out.push(String::new());
    }
    if out.is_empty() {
        out.push(format!("  {}", theme::muted("(No messages yet)")));
    }
    out
}

fn draw_transcript(
    view: &TranscriptView,
    body_lines: &[String],
    scroll: usize,
    composing: bool,
    draft: &Buffer,
) -> io::Result<()> {
    use crate::terminal::tui::markdown_lines::{ansi_to_ratatui_line, fit_cells, rcolor};
    use crate::terminal::tui::render::{fill_rect_bg, modals::paint_modal_shadow};
    use ratatui::buffer::Buffer as RBuf;
    use ratatui::style::{Modifier, Style as RStyle};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};

    let ctx = format_context(view.context_used, view.context_window)
        .map(|c| format!(" · {c}"))
        .unwrap_or_default();
    let meta = format!(
        "{} · {} · {} actions{ctx} · {}",
        view.status_label,
        view.model,
        view.actions,
        format_elapsed(view.elapsed_ms)
    );

    let paint = |area: Rect, buf: &mut RBuf, active_theme: theme::Theme, styled: bool| {
        let surfaces = active_theme.surfaces();
        let modal_bg = rcolor(surfaces.card_bg, active_theme);
        let code_bg = rcolor(surfaces.code_bg, active_theme);
        let input_bg = rcolor(surfaces.elevated_bg, active_theme);
        let border_fg = rcolor(surfaces.border_focus, active_theme);
        let hairline_fg = rcolor(surfaces.hairline, active_theme);
        let accent_fg = rcolor(active_theme.palette.accent, active_theme);
        let primary_fg = rcolor(surfaces.text_primary, active_theme);
        let secondary_fg = rcolor(surfaces.text_secondary, active_theme);
        let muted_fg = rcolor(surfaces.text_muted, active_theme);

        let s = |fg, bg, bold| -> RStyle {
            if !styled {
                return RStyle::default();
            }
            let mut st = RStyle::default().fg(fg).bg(bg);
            if bold {
                st = st.add_modifier(Modifier::BOLD);
            }
            st
        };

        let (rect, body_h) = transcript_layout(area, composing);
        if styled {
            paint_modal_shadow(buf, rect, area, active_theme);
            fill_rect_bg(buf, rect, modal_bg);
        }

        let title = fit_cells(&view.description, usize::from(rect.width) / 2);
        let sid = safe(short_id(&view.session_id));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(s(border_fg, modal_bg, false))
            .title_top(Line::from(vec![
                Span::styled(" ◈ ", s(accent_fg, modal_bg, true)),
                Span::styled(format!("{title} "), s(primary_fg, modal_bg, true)),
            ]))
            .title_top(
                Line::from(Span::styled(
                    format!(" #{sid} "),
                    s(muted_fg, modal_bg, false),
                ))
                .right_aligned(),
            );
        let inner = block.inner(rect);
        block.render(rect, buf);
        if inner.height < 4 {
            return None;
        }

        // Meta bar + hairline.
        Paragraph::new(Line::from(Span::styled(
            format!(
                "  {}",
                fit_cells(&meta, usize::from(inner.width).saturating_sub(3))
            ),
            s(muted_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, inner.y, inner.width, 1), buf);
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(usize::from(inner.width)),
            s(hairline_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, inner.y + 1, inner.width, 1), buf);

        let footer_h: u16 = if composing { 3 } else { 2 };
        let base_body = s(secondary_fg, code_bg, false);
        for (idx, line) in body_lines.iter().skip(scroll).take(body_h).enumerate() {
            let rrect = Rect::new(inner.x, inner.y + 2 + idx as u16, inner.width, 1);
            if styled {
                fill_rect_bg(buf, rrect, code_bg);
            }
            let parsed = ansi_to_ratatui_line(line, base_body, styled);
            Paragraph::new(parsed).render(rrect, buf);
        }

        let sep_y = inner.bottom().saturating_sub(footer_h);
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(usize::from(inner.width)),
            s(hairline_fg, modal_bg, false),
        )))
        .render(Rect::new(inner.x, sep_y, inner.width, 1), buf);

        if composing {
            let prompt_label = "Message agent › ";
            let input_y = sep_y + 1;
            let input_rect = Rect::new(inner.x, input_y, inner.width, 1);
            if styled {
                fill_rect_bg(buf, input_rect, input_bg);
            }
            let input_w = usize::from(inner.width)
                .saturating_sub(prompt_label.width() + 4)
                .max(8);
            let layout = Layout::new(draft, input_w);
            let visible_line = layout.lines.get(layout.cursor.0).map_or("", String::as_str);
            Paragraph::new(Line::from(vec![
                Span::styled(format!("  {prompt_label}"), s(accent_fg, input_bg, true)),
                Span::styled(safe(visible_line), s(primary_fg, input_bg, false)),
            ]))
            .render(input_rect, buf);
            let hint_y = inner.bottom().saturating_sub(1);
            Paragraph::new(Line::from(Span::styled(
                "  enter send · ←/→ edit · ctrl+z undo · esc cancel",
                s(muted_fg, modal_bg, false),
            )))
            .render(Rect::new(inner.x, hint_y, inner.width, 1), buf);
            let cx = (inner.x + 2 + prompt_label.width() as u16 + layout.cursor.1 as u16)
                .min(inner.right().saturating_sub(1));
            Some((cx, input_y))
        } else {
            let stop_hint = if view.is_active { " · x stop" } else { "" };
            let hint_y = inner.bottom().saturating_sub(1);
            Paragraph::new(Line::from(Span::styled(
                format!("  ↑/↓ scroll · m message agent{stop_hint} · esc back"),
                s(muted_fg, modal_bg, false),
            )))
            .render(Rect::new(inner.x, hint_y, inner.width, 1), buf);
            None
        }
    };

    if crate::terminal::tui::is_active() {
        return crate::terminal::tui::render_overlay(paint);
    }

    let (cols, rows) = terminal::size()?;
    let area = Rect::new(0, 0, cols.max(20), rows.max(8));
    let mut buf = RBuf::empty(area);
    let active_theme = theme::current();
    let styled = console::colors_enabled();
    menu::paint_standalone_backdrop(area, &mut buf, active_theme, styled);
    let body = menu::dialog_area(cols, rows);
    let cursor = paint(body, &mut buf, active_theme, styled);
    menu::flush_standalone_buffer(&buf, cursor, styled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn format_task_meta_shows_model_actions_context_and_time() {
        let entry = TaskEntry {
            call_id: "c1".into(),
            session_id: "12345678-abcd".into(),
            description: "Explore auth".into(),
            model: "qwen3-32b".into(),
            status_label: "running".into(),
            is_active: true,
            actions: 7,
            context_used: 18_000,
            context_window: Some(64_000),
            total_tokens: 29_800,
            elapsed_ms: 201_000,
            summary: None,
            error: None,
        };
        let meta = format_task_meta(&entry);
        assert!(meta.contains("running"));
        assert!(meta.contains("qwen3-32b"));
        assert!(meta.contains("7 actions"));
        assert!(meta.contains("18k/64k"));
        assert!(meta.contains("3m 21s"));
    }

    #[test]
    fn transcript_lines_sanitize_escape_sequences_in_roles_and_bodies() {
        let lines = build_transcript_lines(
            &[(
                "Tool \u{1b}[31mcall_1\u{1b}[0m".into(),
                "hello \u{1b}]0;evil\u{7}world".into(),
            )],
            80,
        );
        let joined = console::strip_ansi_codes(&lines.join("\n")).into_owned();
        assert!(!joined.contains("evil"), "{joined:?}");
        assert!(!joined.contains('\u{1b}'), "{joined:?}");
        assert!(joined.contains("call_1"), "{joined:?}");
        assert!(joined.contains("world"), "{joined:?}");
    }

    #[test]
    fn tasks_message_box_supports_cursor_editing_readline_and_paste() {
        let mut draft = Buffer::default();
        assert_eq!(
            handle_compose_event(&mut draft, Event::Paste("check file now".into())),
            ComposeAction::Continue
        );
        // Move cursor before "now" and insert "the "
        handle_compose_event(&mut draft, key(KeyCode::Left, KeyModifiers::ALT));
        for c in "the ".chars() {
            handle_compose_event(&mut draft, key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(draft.content(), "check file the now");

        // Kill to EOL removes "now", then Ctrl+Z restores it.
        handle_compose_event(&mut draft, key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(draft.content(), "check file the ");
        handle_compose_event(&mut draft, key(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(draft.content(), "check file the now");

        // Enter submits trimmed text.
        assert_eq!(
            handle_compose_event(&mut draft, key(KeyCode::Enter, KeyModifiers::NONE)),
            ComposeAction::Submit("check file the now".into())
        );
    }
}
