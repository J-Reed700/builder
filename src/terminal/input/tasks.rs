//! Interactive `/tasks` subagent list and scrollable subagent transcript viewer
//! (with inline follow-up messaging and stop controls). Pure terminal UI with no
//! dependency on providers, HTTP, or SQLite (`tests/architecture/main.rs`).
use crate::terminal::input::{
    menu::{self, Row, Screen, Value, View},
    subagents::{compact_tokens, format_context, format_elapsed},
};
use crate::terminal::ui::{safe, short_id, theme};
use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    queue,
    terminal::{self, Clear, ClearType},
};
use std::io::{self, Write};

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

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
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
    let mut scroll = 0usize;
    let mut composing = false;
    let mut draft = String::new();

    loop {
        let (cols, rows) = terminal::size()?;
        let width = (cols as usize).clamp(24, 120);
        let body_lines = build_transcript_lines(&view.messages, width.saturating_sub(4));
        let header_rows = 3usize;
        let footer_rows = if composing { 3usize } else { 2usize };
        let viewport = (rows as usize)
            .saturating_sub(header_rows + footer_rows)
            .max(1);
        let max_scroll = body_lines.len().saturating_sub(viewport);
        if scroll > max_scroll {
            scroll = max_scroll;
        }

        draw_transcript(
            view,
            &body_lines,
            scroll,
            viewport,
            width,
            composing,
            &draft,
        )?;

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if composing {
            match key.code {
                KeyCode::Esc => {
                    composing = false;
                    draft.clear();
                }
                KeyCode::Char('c') if ctrl => {
                    composing = false;
                    draft.clear();
                }
                KeyCode::Enter => {
                    let msg = draft.trim().to_owned();
                    if !msg.is_empty() {
                        return Ok(TranscriptOutcome::SendMessage {
                            session_id: view.session_id.clone(),
                            message: msg,
                        });
                    }
                    composing = false;
                }
                KeyCode::Backspace => {
                    draft.pop();
                }
                KeyCode::Char(c) if !ctrl => {
                    draft.push(c);
                }
                _ => {}
            }
            continue;
        }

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
                draft.clear();
            }
            KeyCode::Char('x') if view.is_active => {
                return Ok(TranscriptOutcome::Stop(view.call_id.clone()));
            }
            _ => {}
        }
    }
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
            for chunk in wrap_plain(&cleaned, width) {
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

fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let limit = width.max(8);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_w = 0;
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if current_w + w > limit && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_w = 0;
        }
        current.push(ch);
        current_w += w;
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn draw_transcript(
    view: &TranscriptView,
    body_lines: &[String],
    scroll: usize,
    viewport: usize,
    width: usize,
    composing: bool,
    draft: &str,
) -> io::Result<()> {
    let mut out = io::stdout().lock();
    queue!(
        out,
        terminal::BeginSynchronizedUpdate,
        cursor::Hide,
        cursor::MoveTo(0, 0),
        Clear(ClearType::All)
    )?;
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
    write!(
        out,
        "  {} {}\r\n  {}\r\n  {}\r\n",
        theme::title(&safe(&view.description)),
        theme::muted(&format!("({})", safe(short_id(&view.session_id)))),
        theme::muted(&safe(&meta)),
        theme::border(&"─".repeat(width.saturating_sub(4)))
    )?;
    for line in body_lines.iter().skip(scroll).take(viewport) {
        write!(out, "{line}\r\n")?;
    }
    write!(
        out,
        "  {}\r\n",
        theme::border(&"─".repeat(width.saturating_sub(4)))
    )?;
    if composing {
        write!(
            out,
            "  {} {}\r\n  {}",
            theme::accent("Message agent ›"),
            safe(draft),
            theme::muted("enter send follow-up · esc cancel")
        )?;
    } else {
        let stop_hint = if view.is_active { " · x stop" } else { "" };
        write!(
            out,
            "  {}",
            theme::muted(&format!(
                "↑/↓ scroll · m message agent{stop_hint} · esc back"
            ))
        )?;
    }
    queue!(out, terminal::EndSynchronizedUpdate)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
