//! Interactive multi-model `/review --panel` selector built on
//! [`super::menu::Screen`].
//!
//! Lets the user pick 1..N models (typically 2–3 distinct model families, such
//! as Glimmer + 27B + Nano) in the exact execution order they should run,
//! optionally probe unasked profiles, or save the panel to `config.toml`.
//!
//! Pure terminal UI view model: no dependency on `builder-provider`, HTTP, or
//! SQLite.

use super::menu::{self, Row, Screen, Value, View};
use super::model::{Current, ModelOption, ModelPickerCatalog};
use crate::presentation::format_model_badges;
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// One selected reviewer target `(profile, model)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelMember {
    pub profile: String,
    pub model: String,
}

impl PanelMember {
    pub fn key(&self) -> String {
        format!("{}/{}", self.profile, self.model)
    }

    fn matches(&self, option: &ModelOption) -> bool {
        self.profile == option.profile && self.model.eq_ignore_ascii_case(&option.id)
    }
}

/// Whether the picker is launching a review immediately (`/review --panel`)
/// or configuring the saved default panel (`/routing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelPurpose {
    /// Enter runs the chosen models; `s` saves them as the default panel.
    Run,
    /// Enter or `s` saves the chosen models (or clears when empty) and returns.
    Configure,
}

/// Outcome of one interactive pass of the panel selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelPick {
    /// Start the review with these models in order (or confirm selection in
    /// [`PanelPurpose::Configure`] mode).
    Run(Vec<PanelMember>),
    /// Save these models as the default `review_panel` in `config.toml` and
    /// return to the menu.
    Save(Vec<PanelMember>),
    /// Ask this profile's server for its model list, then redraw.
    Probe(String),
    Cancelled,
}

#[derive(Debug, Clone)]
enum RowTarget {
    Model(usize),
    Probe(usize),
}

struct PanelState {
    rows: Vec<Row>,
    selectable: Vec<(usize, RowTarget)>,
    notes: Vec<String>,
}

fn build_state(
    catalog: &ModelPickerCatalog,
    current: Current,
    selected: &[PanelMember],
) -> PanelState {
    let mut rows = Vec::new();
    let mut selectable = Vec::new();
    let mut notes = Vec::new();

    let profiles: std::collections::BTreeSet<&str> = catalog
        .models
        .iter()
        .map(|entry| entry.profile.as_str())
        .collect();
    let show_profile = profiles.len() > 1 || !catalog.unprobed.is_empty();

    if !catalog.models.is_empty() {
        rows.push(menu::heading(
            "Models (Space toggles · selection order = run order)",
        ));
        for (idx, entry) in catalog.models.iter().enumerate() {
            let order = selected.iter().position(|m| m.matches(entry));
            let prefix = match order {
                Some(pos) => format!("[{}] ", pos + 1),
                None => "[ ] ".to_owned(),
            };
            let label = format!("{prefix}{}", entry.id);
            let badges = format_badges(entry, current, show_profile);
            let value = if order.is_some() {
                Value::Number(if badges.is_empty() {
                    "selected".to_owned()
                } else {
                    badges
                })
            } else if badges.is_empty() {
                Value::Action
            } else {
                Value::Text(badges)
            };
            let row_idx = rows.len();
            rows.push(menu::item(label, value));
            selectable.push((row_idx, RowTarget::Model(idx)));
            notes.push(entry_note(entry, current, order));
        }
    }

    if !catalog.unprobed.is_empty() {
        rows.push(menu::heading("Other profiles"));
        for (idx, name) in catalog.unprobed.iter().enumerate() {
            let row_idx = rows.len();
            rows.push(menu::item(
                format!("List models on '{name}'"),
                Value::Text("Enter to query server".to_owned()),
            ));
            selectable.push((row_idx, RowTarget::Probe(idx)));
            notes.push(format!(
                "Query profile '{name}' for its served models so you can add them to the review panel"
            ));
        }
    }

    PanelState {
        rows,
        selectable,
        notes,
    }
}

fn format_badges(entry: &ModelOption, current: Current, show_profile: bool) -> String {
    let is_current =
        entry.profile == current.profile && entry.id.eq_ignore_ascii_case(current.model);
    let badges = format_model_badges(
        entry.active,
        entry.switching,
        is_current,
        entry.context_tokens,
    );
    if show_profile {
        format!("[{}] {badges}", entry.profile)
            .trim_end()
            .to_owned()
    } else {
        badges
    }
}

fn entry_note(entry: &ModelOption, current: Current, order: Option<usize>) -> String {
    let mut parts = Vec::new();
    if let Some(pos) = order {
        parts.push(format!("Reviewer #{} in panel", pos + 1));
    }
    if entry.profile == current.profile && entry.id.eq_ignore_ascii_case(current.model) {
        parts.push("active session model".to_owned());
    }
    parts.push(format!("profile: {}", entry.profile));
    if entry.active {
        parts.push("loaded now (no swap)".to_owned());
    } else if entry.switchable {
        parts.push("loaded when its turn comes".to_owned());
    }
    if let Some(ctx) = entry.context_tokens {
        parts.push(format!("ctx: {ctx}"));
    }
    parts.join(" · ")
}

/// Interactive multi-model picker. Keeps the user's `selected` list in place
/// so probing another profile or saving preserves their toggles cleanly.
pub fn choose(
    catalog: &ModelPickerCatalog,
    current: Current,
    selected: &mut Vec<PanelMember>,
    purpose: PanelPurpose,
    notice: Option<&str>,
) -> Result<PanelPick> {
    let _screen = Screen::enter()?;
    let mut cursor = 0usize;
    let mut scroll = 0usize;
    let mut inline_notice: Option<(String, bool)> = notice.map(|n| (n.to_owned(), false));

    let hint = match purpose {
        PanelPurpose::Run => {
            "↑↓ move · Space toggle · Enter run · s save default · c clear · Esc cancel"
        }
        PanelPurpose::Configure => "↑↓ move · Space toggle · Enter save · c clear · Esc cancel",
    };

    loop {
        let state = build_state(catalog, current, selected);
        if state.selectable.is_empty() {
            return Ok(PanelPick::Cancelled);
        }
        cursor = cursor.min(state.selectable.len() - 1);
        let (selected_row, _) = state.selectable[cursor];
        let subtitle = if selected.is_empty() {
            "0 selected".to_owned()
        } else {
            format!(
                "{} selected: {}",
                selected.len(),
                selected
                    .iter()
                    .map(|m| m.model.as_str())
                    .collect::<Vec<_>>()
                    .join(" → ")
            )
        };
        let (note, alert) = match &inline_notice {
            Some((msg, is_alert)) => (msg.as_str(), *is_alert),
            None => (state.notes[cursor].as_str(), false),
        };
        let view = View {
            title: "Multi-model /review panel",
            subtitle: &subtitle,
            note,
            alert,
            hint,
            rows: &state.rows,
            selected: selected_row,
        };
        menu::draw(&view, &mut scroll)?;

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        inline_notice = None;
        if let Some(outcome) = handle_key(
            key,
            catalog,
            &state.selectable,
            &mut cursor,
            selected,
            purpose,
        ) {
            match outcome {
                Step::Continue => {}
                Step::Alert(msg) => inline_notice = Some((msg, true)),
                Step::Done(pick) => return Ok(pick),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Continue,
    Alert(String),
    Done(PanelPick),
}

fn handle_key(
    key: KeyEvent,
    catalog: &ModelPickerCatalog,
    selectable: &[(usize, RowTarget)],
    cursor: &mut usize,
    selected: &mut Vec<PanelMember>,
    purpose: PanelPurpose,
) -> Option<Step> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
        return Some(Step::Done(PanelPick::Cancelled));
    }
    if matches!(key.code, KeyCode::Char(_))
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => Some(Step::Done(PanelPick::Cancelled)),
        KeyCode::Up | KeyCode::Char('k') => {
            *cursor = cursor.saturating_sub(1);
            Some(Step::Continue)
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if *cursor + 1 < selectable.len() {
                *cursor += 1;
            }
            Some(Step::Continue)
        }
        KeyCode::Char(' ') => {
            if let RowTarget::Model(idx) = selectable[*cursor].1 {
                toggle_model(&catalog.models[idx], selected);
            }
            Some(Step::Continue)
        }
        KeyCode::Char('c') => {
            selected.clear();
            Some(Step::Continue)
        }
        KeyCode::Char('s') => match purpose {
            PanelPurpose::Run => {
                if selected.is_empty() {
                    return Some(Step::Alert(
                        "Select at least one model with Space before saving".to_owned(),
                    ));
                }
                Some(Step::Done(PanelPick::Save(selected.clone())))
            }
            PanelPurpose::Configure => Some(Step::Done(PanelPick::Run(selected.clone()))),
        },
        KeyCode::Enter => match &selectable[*cursor].1 {
            RowTarget::Probe(idx) => {
                Some(Step::Done(PanelPick::Probe(catalog.unprobed[*idx].clone())))
            }
            RowTarget::Model(idx) => {
                if selected.is_empty() && purpose == PanelPurpose::Run {
                    toggle_model(&catalog.models[*idx], selected);
                }
                Some(Step::Done(PanelPick::Run(selected.clone())))
            }
        },
        _ => None,
    }
}

fn toggle_model(entry: &ModelOption, selected: &mut Vec<PanelMember>) {
    if let Some(pos) = selected.iter().position(|m| m.matches(entry)) {
        selected.remove(pos);
    } else {
        selected.push(PanelMember {
            profile: entry.profile.clone(),
            model: entry.id.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> ModelPickerCatalog {
        let model = |id: &str, active: bool| ModelOption {
            id: id.into(),
            profile: "workstation".into(),
            active,
            switchable: !active,
            context_tokens: Some(262_144),
            ..ModelOption::default()
        };
        ModelPickerCatalog {
            subtitle: None,
            models: vec![
                model("muse-glimmer-1.5-30b", true),
                model("qwen3.8-27b-ud-q4_k_xl", false),
                model("nemochonk-ultra", false),
            ],
            unprobed: vec!["cloud".into()],
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn space_toggles_multiple_models_in_order_and_enter_runs_all_three() {
        let cat = catalog();
        let cur = Current {
            profile: "workstation",
            model: "muse-glimmer-1.5-30b",
        };
        let state = build_state(&cat, cur, &[]);
        let mut cursor = 0;
        let mut selected = Vec::new();

        // Toggle glimmer (#1), move down & toggle 27b (#2), move down & toggle nano (#3)
        handle_key(
            key(KeyCode::Char(' ')),
            &cat,
            &state.selectable,
            &mut cursor,
            &mut selected,
            PanelPurpose::Run,
        );
        handle_key(
            key(KeyCode::Down),
            &cat,
            &state.selectable,
            &mut cursor,
            &mut selected,
            PanelPurpose::Run,
        );
        handle_key(
            key(KeyCode::Char(' ')),
            &cat,
            &state.selectable,
            &mut cursor,
            &mut selected,
            PanelPurpose::Run,
        );
        handle_key(
            key(KeyCode::Down),
            &cat,
            &state.selectable,
            &mut cursor,
            &mut selected,
            PanelPurpose::Run,
        );
        handle_key(
            key(KeyCode::Char(' ')),
            &cat,
            &state.selectable,
            &mut cursor,
            &mut selected,
            PanelPurpose::Run,
        );

        assert_eq!(selected.len(), 3);
        assert_eq!(selected[0].model, "muse-glimmer-1.5-30b");
        assert_eq!(selected[1].model, "qwen3.8-27b-ud-q4_k_xl");
        assert_eq!(selected[2].model, "nemochonk-ultra");

        let step = handle_key(
            key(KeyCode::Enter),
            &cat,
            &state.selectable,
            &mut cursor,
            &mut selected,
            PanelPurpose::Run,
        );
        assert_eq!(step, Some(Step::Done(PanelPick::Run(selected.clone()))));
    }

    #[test]
    fn save_requires_selection_and_probe_row_returns_probe() {
        let cat = catalog();
        let cur = Current {
            profile: "workstation",
            model: "muse-glimmer-1.5-30b",
        };
        let state = build_state(&cat, cur, &[]);
        let mut cursor = 0;
        let mut selected = Vec::new();

        let step = handle_key(
            key(KeyCode::Char('s')),
            &cat,
            &state.selectable,
            &mut cursor,
            &mut selected,
            PanelPurpose::Run,
        );
        assert!(matches!(step, Some(Step::Alert(_))));

        // Move to the unprobed profile row (index 3) and press Enter.
        cursor = 3;
        let step = handle_key(
            key(KeyCode::Enter),
            &cat,
            &state.selectable,
            &mut cursor,
            &mut selected,
            PanelPurpose::Run,
        );
        assert_eq!(step, Some(Step::Done(PanelPick::Probe("cloud".into()))));
    }

    #[test]
    fn configure_mode_allows_saving_empty_to_clear_and_ignores_ctrl_letters() {
        let cat = catalog();
        let cur = Current {
            profile: "workstation",
            model: "muse-glimmer-1.5-30b",
        };
        let state = build_state(&cat, cur, &[]);
        let mut cursor = 0;
        let mut selected = Vec::new();

        // Ctrl+S / Alt+C are ignored.
        assert_eq!(
            handle_key(
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
                &cat,
                &state.selectable,
                &mut cursor,
                &mut selected,
                PanelPurpose::Configure,
            ),
            None
        );
        // Enter with empty selection confirms empty (clears saved panel).
        assert_eq!(
            handle_key(
                key(KeyCode::Enter),
                &cat,
                &state.selectable,
                &mut cursor,
                &mut selected,
                PanelPurpose::Configure,
            ),
            Some(Step::Done(PanelPick::Run(Vec::new())))
        );
    }
}
