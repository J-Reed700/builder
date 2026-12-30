//! The memory manager's frames: the full screen as terminal lines and the
//! line-oriented view for `--plain` terminals. Both only read the state.
use super::state::{InputMode, ManagerState, ScopeFilter, ToastKind, layout, scope_tag};
use crate::terminal::input::layout::{clip, ellipsize, wrap};
use crate::terminal::ui::{measure, memory as present, safe, theme};
use builder_app::memory::ops::{self, Entry, Scope};
use console::measure_text_width;
use unicode_width::UnicodeWidthStr;

/// The full-screen frame as terminal lines, each at most `columns` cells wide.
/// It only reads `state`; [`ManagerState::fit`] and the keys keep the selection
/// and scroll where the frame needs them.
pub(super) fn render_manager(state: &ManagerState, columns: u16, rows: u16) -> Vec<String> {
    let width = measure(usize::from(columns)).saturating_sub(2).max(32);
    let (detail_lines, list_height) = layout(rows);
    let visible = state.visible();
    let hairline = theme::border(&"─".repeat(width));

    let mut lines = vec![String::new(), top_bar(state, width)];
    lines.push(tab_row(state, &visible, width));
    lines.push(hairline.clone());
    lines.extend(list_rows(state, &visible, width, list_height));
    lines.push(hairline.clone());
    lines.extend(detail_rows(state, width, detail_lines));
    lines.push(hairline);
    lines.push(footer(state, width));
    lines
}

fn top_bar(state: &ManagerState, width: usize) -> String {
    const TITLE: &str = "Memory";
    let (project, user) = state.counts();
    let meta = ellipsize(
        &format!("{} · {project} project · {user} @user", state.backend),
        width.saturating_sub(TITLE.len() + 2),
    );
    let gap = " ".repeat(width.saturating_sub(TITLE.len() + meta.width()));
    format!("{}{gap}{}", theme::title(TITLE), theme::muted(&meta))
}

fn tab_row(state: &ManagerState, visible: &[usize], inner: usize) -> String {
    let tab = |label: &str, filter: ScopeFilter| {
        if state.scope_filter == filter {
            theme::selected(label)
        } else {
            theme::muted(label)
        }
    };
    let tabs = format!(
        "{}   {}   {}",
        tab("All", ScopeFilter::All),
        tab("Project", ScopeFilter::Project),
        tab("@user", ScopeFilter::User),
    );
    let position = if state.mode == InputMode::Search {
        format!("/ {}▏", safe(&state.search_query))
    } else if !state.search_query.trim().is_empty() {
        format!(
            "filter: {} ({}/{})",
            safe(state.search_query.trim()),
            if visible.is_empty() {
                0
            } else {
                state.selected + 1
            },
            visible.len()
        )
    } else if visible.is_empty() {
        "0 items".into()
    } else {
        format!("{}/{}", state.selected + 1, visible.len())
    };
    let room = inner.saturating_sub(measure_text_width(&tabs) + 2);
    let position = ellipsize(&position, room);
    let gap = inner.saturating_sub(measure_text_width(&tabs) + position.width());
    format!("{tabs}{}{}", " ".repeat(gap), theme::muted(&position))
}

fn list_rows(state: &ManagerState, visible: &[usize], inner: usize, height: usize) -> Vec<String> {
    let mut rows = Vec::with_capacity(height);
    if visible.is_empty() {
        let message = if state.search_query.trim().is_empty() {
            "No memories stored yet · press a to add an @user preference".to_owned()
        } else {
            format!(
                "No memories match '{}' in this scope (press / then Esc to clear)",
                safe(state.search_query.trim())
            )
        };
        rows.push(theme::muted(&ellipsize(&message, inner)));
    }
    for (position, &index) in visible.iter().enumerate().skip(state.scroll).take(height) {
        rows.push(memory_row(
            &state.entries[index],
            position == state.selected,
            inner,
        ));
    }
    while rows.len() < height {
        rows.push(String::new());
    }
    rows
}

/// Cells before and after a row's key and preview.
const ROW_PREFIX: usize = 2 + 1 + 1 + 10 + 1 + 5 + 2;
const ROW_SUFFIX: usize = 2 + 4;

fn memory_row(entry: &Entry, selected: bool, width: usize) -> String {
    let memory = &entry.memory;
    let budget = width.saturating_sub(ROW_PREFIX + ROW_SUFFIX).max(6);
    let preview = safe(&memory.text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let key = ellipsize(&safe(&memory.key), (budget / 2).clamp(6, 26).min(budget));
    let room = budget.saturating_sub(key.width());
    let preview = if room >= 5 {
        format!(" · {}", ellipsize(&preview, room - 3))
    } else {
        String::new()
    };
    let pad = " ".repeat(budget.saturating_sub(key.width() + preview.width()));
    let pin = if memory.pinned { "★" } else { " " };
    let kind = format!("{:<10}", ops::kind_name(memory.kind));
    let scope = format!("{:<5}", scope_tag(entry.scope));
    let percent = format!("{:>4}", format!("{}%", entry.percent()));
    if selected {
        let line = format!("› {pin} {kind} {scope}  {key}{preview}{pad}  {percent}");
        return theme::selected(&clip(&line, width));
    }
    format!(
        "  {} {} {}  {}{}{pad}  {}",
        if memory.pinned {
            theme::accent(pin)
        } else {
            pin.into()
        },
        theme::muted(&kind),
        if entry.scope == Scope::User {
            theme::accent(&scope)
        } else {
            theme::muted(&scope)
        },
        theme::title(&key),
        theme::muted(&preview),
        theme::muted(&percent),
    )
}

/// The selected entry: `text_lines` of its text, then two about it.
fn detail_rows(state: &ManagerState, inner: usize, text_lines: usize) -> Vec<String> {
    let Some(entry) = state.selected_entry() else {
        return vec![String::new(); text_lines + 2];
    };
    let memory = &entry.memory;
    let mut rows = Vec::with_capacity(text_lines + 2);
    let wrapped = wrap(&safe(&memory.text), inner);
    for index in 0..text_lines {
        let line = match wrapped.get(index) {
            Some(line) if index + 1 == text_lines && wrapped.len() > text_lines => {
                ellipsize(&format!("{line}…"), inner)
            }
            Some(line) => line.clone(),
            None => String::new(),
        };
        rows.push(line);
    }
    let evidence = if memory.evidence.is_empty() {
        "no evidence".to_owned()
    } else {
        let paths: Vec<String> = memory
            .evidence
            .iter()
            .take(3)
            .map(|e| safe(&e.path))
            .collect();
        let more = memory.evidence.len().saturating_sub(3);
        format!(
            "{} sources ({}{})",
            memory.evidence.len(),
            paths.join(", "),
            if more > 0 {
                format!(" +{more}")
            } else {
                String::new()
            }
        )
    };
    let first = ellipsize(
        &format!(
            "{} · {} · {} · {evidence}",
            safe(&memory.key),
            present::tags(memory),
            entry.scope.label()
        ),
        inner,
    );
    let origin = if memory.origin_session.is_empty() {
        "manual".to_owned()
    } else {
        safe(&memory.origin_session).chars().take(8).collect()
    };
    let created = if memory.created_at.is_empty() {
        "-".to_owned()
    } else {
        safe(&memory.created_at)
    };
    let second = ellipsize(
        &format!(
            "revision {} · {}% · from {origin} · created {created}",
            memory.revision,
            entry.percent()
        ),
        inner,
    );
    rows.push(theme::muted(&first));
    rows.push(theme::muted(&second));
    rows
}

fn footer(state: &ManagerState, inner: usize) -> String {
    match &state.mode {
        InputMode::Search => theme::title(&ellipsize(
            &format!(
                "/ Search: {}▏   enter keep · esc clear",
                safe(&state.search_query)
            ),
            inner,
        )),
        InputMode::AddKey(buffer) => theme::accent(&ellipsize(
            &format!(
                "+ New @user key: {}▏   enter next · esc cancel",
                safe(buffer)
            ),
            inner,
        )),
        InputMode::AddText { key, text } => theme::accent(&ellipsize(
            &format!(
                "+ '{}' text: {}▏   enter save · esc cancel",
                safe(key),
                safe(text)
            ),
            inner,
        )),
        InputMode::ConfirmForget { scope, key } => theme::warning(&ellipsize(
            &format!(
                "Press y to forget '{}' from {}; any other key cancels",
                safe(key),
                scope.label()
            ),
            inner,
        )),
        InputMode::Normal => match &state.toast {
            Some((kind, message)) => {
                let message = ellipsize(&safe(message), inner);
                match kind {
                    ToastKind::Success => theme::success(&message),
                    ToastKind::Warning => theme::warning(&message),
                    ToastKind::Info => theme::muted(&message),
                }
            }
            None => {
                crate::terminal::input::menu::paint_hint(&crate::terminal::input::menu::fit_hint(
                    "↑↓/jk move · tab scope · / filter · p pin · a add · d forget · c consolidate · esc/q exit",
                    inner,
                ))
            }
        },
    }
}

/// A line-oriented view for `--plain` terminals.
pub(super) fn render_plain_view(state: &ManagerState) -> String {
    let (project, user) = state.counts();
    let scope = match state.scope_filter {
        ScopeFilter::All => "All",
        ScopeFilter::Project => "Project",
        ScopeFilter::User => "@user",
    };
    let mut out = format!(
        "\nMemory Manager · {} · {project} project · {user} @user · scope: [{scope}]\n",
        state.backend
    );
    if !state.search_query.trim().is_empty() {
        out.push_str(&format!("Filter: {}\n", safe(state.search_query.trim())));
    }
    let visible = state.visible();
    if visible.is_empty() {
        out.push_str("  (no matching memories)\n");
    }
    for (position, &index) in visible.iter().enumerate() {
        let entry = &state.entries[index];
        let preview = ellipsize(
            &safe(&entry.memory.text)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            56,
        );
        out.push_str(&format!(
            "  {:>2}. {} {:<5} {:>3}%  {} — {preview}\n",
            position + 1,
            safe(&present::tags(&entry.memory)),
            scope_tag(entry.scope),
            entry.percent(),
            safe(&entry.memory.key),
        ));
    }
    if let Some((_, message)) = &state.toast {
        out.push_str(&format!("  > {}\n", safe(message)));
    }
    out
}
