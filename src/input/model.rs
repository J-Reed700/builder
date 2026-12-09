//! Interactive `/model` picker built on [`super::menu::Screen`].
use super::menu::{self, Row, Screen, Value, View};
use anyhow::Result;
use builder_provider::{GateStatus, ModelCatalog, ModelEntry};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Result of running the interactive model chooser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelPick {
    Selected(String),
    ResetToConfig,
    Cancelled,
}

#[derive(Debug, Clone)]
enum ChoiceTarget {
    Model(usize),
    Reset,
    EmptyNotice,
}

struct PickerState {
    subtitle: String,
    rows: Vec<Row>,
    selectable: Vec<(usize, ChoiceTarget)>,
    notes: Vec<String>,
    initial_selected: usize,
}

/// Format a context window compactly for badges and status lines (e.g. `260k ctx`).
pub fn format_context_compact(tokens: usize) -> String {
    if tokens >= 1024 && tokens.is_multiple_of(1024) {
        format!("{}k ctx", tokens / 1024)
    } else if tokens >= 1000 {
        format!("{}k ctx", tokens / 1000)
    } else {
        format!("{tokens} ctx")
    }
}

/// Format concise status badges for a [`ModelEntry`].
pub fn model_badges(entry: &ModelEntry, current_model: &str) -> String {
    let mut parts = Vec::new();
    if entry.active {
        parts.push("[loaded]".to_owned());
    }
    if entry.switching {
        parts.push("[switching]".to_owned());
    }
    if entry.id.eq_ignore_ascii_case(current_model) {
        parts.push("(current)".to_owned());
    }
    if let Some(ctx) = entry.context_tokens {
        parts.push(format_context_compact(ctx));
    }
    parts.join(" ")
}

fn gate_subtitle(gate: &GateStatus) -> String {
    let mut parts = Vec::new();
    if let Some(active) = &gate.active_model {
        parts.push(format!("active: {active}"));
    }
    if let Some(target) = &gate.switching_to {
        parts.push(format!("switching -> {target}"));
    }
    if let Some(slots) = gate.total_slots {
        parts.push(format!("{slots} slot{}", if slots == 1 { "" } else { "s" }));
    }
    if let Some(ctx) = gate.per_slot_context {
        parts.push(format_context_compact(ctx));
    }
    if parts.is_empty() {
        "llama-gate".into()
    } else {
        format!("llama-gate · {}", parts.join(" · "))
    }
}

fn entry_note(entry: &ModelEntry, current_model: &str) -> String {
    let mut details = Vec::new();
    if entry.id.eq_ignore_ascii_case(current_model) {
        details.push("Current session model".to_owned());
    }
    if entry.active {
        details.push("Loaded on server (instant)".to_owned());
    } else if entry.switching {
        details.push("Currently switching on llama-gate".to_owned());
    } else if entry.switchable {
        details.push("Switchable via llama-gate (~1–2 min pre-warm)".to_owned());
    }
    if let Some(ctx) = entry.context_tokens {
        details.push(format!("context: {ctx} tokens"));
    }
    if let Some(out) = entry.max_output_tokens {
        details.push(format!("max output: {out}"));
    }
    if let Some(owner) = &entry.owned_by {
        details.push(format!("provider: {owner}"));
    }
    if details.is_empty() {
        format!("Select model '{}'", entry.id)
    } else {
        details.join(" · ")
    }
}

fn build_state(
    catalog: &ModelCatalog,
    current_model: &str,
    config_model: Option<&str>,
) -> PickerState {
    let subtitle = catalog.gate.as_ref().map_or_else(
        || {
            format!(
                "{} server model{}",
                catalog.models.len(),
                if catalog.models.len() == 1 { "" } else { "s" }
            )
        },
        gate_subtitle,
    );

    let mut rows = Vec::new();
    let mut selectable = Vec::new();
    let mut notes = Vec::new();
    let mut current_choice = None;
    let mut active_choice = None;

    if catalog.models.is_empty() {
        rows.push(menu::heading("Models"));
        let row_index = rows.len();
        rows.push(menu::item(
            "No models advertised by server",
            Value::Text("cancel".into()),
        ));
        selectable.push((row_index, ChoiceTarget::EmptyNotice));
        notes.push("Server returned an empty model list. Press Esc or Enter to close.".into());
    } else {
        rows.push(menu::heading("Available models"));
        for (idx, entry) in catalog.models.iter().enumerate() {
            let row_index = rows.len();
            let badge = model_badges(entry, current_model);
            let value = if badge.is_empty() {
                Value::Action
            } else {
                Value::Text(badge)
            };
            rows.push(menu::item(entry.id.clone(), value));
            if current_choice.is_none() && entry.id.eq_ignore_ascii_case(current_model) {
                current_choice = Some(selectable.len());
            }
            if active_choice.is_none() && entry.active {
                active_choice = Some(selectable.len());
            }
            selectable.push((row_index, ChoiceTarget::Model(idx)));
            notes.push(entry_note(entry, current_model));
        }
    }

    if let Some(base) = config_model {
        rows.push(menu::heading("Override"));
        let row_index = rows.len();
        rows.push(menu::item(
            "Reset to config.toml",
            Value::Text(base.to_owned()),
        ));
        selectable.push((row_index, ChoiceTarget::Reset));
        notes.push(format!(
            "Clear dynamic model override and revert to '{base}' from config.toml"
        ));
    }

    let initial_selected = current_choice.or(active_choice).unwrap_or(0);
    PickerState {
        subtitle,
        rows,
        selectable,
        notes,
        initial_selected,
    }
}

/// Present a full-screen picker of discovered server models (and an optional
/// reset-to-config action when `model` is currently overridden).
pub fn choose(
    catalog: &ModelCatalog,
    current_model: &str,
    config_model: Option<&str>,
) -> Result<ModelPick> {
    let state = build_state(catalog, current_model, config_model);
    let _screen = Screen::enter()?;
    let mut selected = state.initial_selected;
    let mut scroll = 0;

    loop {
        let (row_index, _) = &state.selectable[selected];
        menu::draw(
            &View {
                title: "Select Model",
                subtitle: &state.subtitle,
                note: &state.notes[selected],
                alert: false,
                hint: "↑↓ choose · 1–9 jump · enter switch · esc cancel",
                rows: &state.rows,
                selected: *row_index,
            },
            &mut scroll,
        )?;

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match action(key, state.selectable.len()) {
            Action::Move(delta) => {
                let len = state.selectable.len();
                selected = (selected + len).saturating_add_signed(delta) % len;
            }
            Action::Jump(index) => selected = index,
            Action::Accept => {
                return Ok(match &state.selectable[selected].1 {
                    ChoiceTarget::Model(idx) => {
                        ModelPick::Selected(catalog.models[*idx].id.clone())
                    }
                    ChoiceTarget::Reset => ModelPick::ResetToConfig,
                    ChoiceTarget::EmptyNotice => ModelPick::Cancelled,
                });
            }
            Action::Cancel => return Ok(ModelPick::Cancelled),
            Action::None => {}
        }
    }
}

enum Action {
    Move(isize),
    Jump(usize),
    Accept,
    Cancel,
    None,
}

fn action(key: KeyEvent, len: usize) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd'))
    {
        return Action::Cancel;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => Action::Cancel,
        KeyCode::Up | KeyCode::Char('k') => Action::Move(-1),
        KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => Action::Move(1),
        KeyCode::Enter => Action::Accept,
        KeyCode::Char(c) if c.is_ascii_digit() => match c.to_digit(10).unwrap_or(0) as usize {
            choice if (1..=len).contains(&choice) => Action::Jump(choice - 1),
            _ => Action::None,
        },
        _ => Action::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_picker_state_with_preselection_badges_and_reset() {
        let catalog = ModelCatalog {
            models: vec![
                ModelEntry {
                    id: "qwen4-35b-a3b-ud-q6_k_xl".into(),
                    owned_by: Some("llama-gate".into()),
                    active: false,
                    switching: false,
                    switchable: true,
                    context_tokens: None,
                    max_output_tokens: None,
                },
                ModelEntry {
                    id: "qwen3.8-flash-next".into(),
                    owned_by: Some("llama-gate".into()),
                    active: true,
                    switching: false,
                    switchable: true,
                    context_tokens: Some(260_096),
                    max_output_tokens: Some(262_136),
                },
            ],
            gate: Some(GateStatus {
                active_model: Some("qwen3.8-flash-next".into()),
                switching_to: None,
                switcher_models: vec![
                    "qwen4-35b-a3b-ud-q6_k_xl".into(),
                    "qwen3.8-flash-next".into(),
                ],
                per_slot_context: Some(260_096),
                total_slots: Some(3),
                backend_aliases: vec![],
            }),
        };

        let state = build_state(
            &catalog,
            "qwen4-35b-a3b-ud-q6_k_xl",
            Some("Qwen3.8-27B-Q5_K_S.gguf"),
        );
        assert!(state.subtitle.contains("llama-gate"));
        assert!(state.subtitle.contains("active: qwen3.8-flash-next"));
        assert_eq!(state.initial_selected, 0);
        assert_eq!(state.selectable.len(), 3);
        assert_eq!(
            model_badges(&catalog.models[1], "qwen3.8-flash-next"),
            "[loaded] (current) 254k ctx"
        );
    }

    #[test]
    fn empty_catalog_does_not_panic_and_falls_back_cleanly() {
        let empty = ModelCatalog {
            models: vec![],
            gate: None,
        };
        let state = build_state(&empty, "qwen3:8b", None);
        assert_eq!(state.selectable.len(), 1);
        assert!(matches!(state.selectable[0].1, ChoiceTarget::EmptyNotice));
        assert_eq!(state.initial_selected, 0);
    }
}
