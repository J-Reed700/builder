//! Interactive `/model` picker built on [`super::menu::Screen`], over the
//! models of one or several profiles, with `/` fuzzy filtering.
//!
//! Pure terminal UI view model: has no dependency on `builder-provider`,
//! HTTP transport, or SQLite storage.
use super::{
    fuzzy::fuzzy_score,
    menu::{self, Row, Screen, Value, View},
};
use crate::presentation::format_model_badges;
use crate::terminal::ui::safe;
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Pure UI view of one selectable model entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    /// The profile that serves it.
    pub profile: String,
    /// Listed first, as the user's `favorites` ask.
    pub favorite: bool,
    pub owned_by: Option<String>,
    pub active: bool,
    pub switching: bool,
    pub switchable: bool,
    pub context_tokens: Option<usize>,
    pub max_output_tokens: Option<usize>,
}

/// Pure UI view of a model catalog shown in the interactive picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPickerCatalog {
    pub subtitle: Option<String>,
    pub models: Vec<ModelOption>,
    /// Profiles whose server has not been asked, each offered as a row that
    /// asks it. Asking sends the profile's credentials to its endpoint, so
    /// only the user's choice does.
    pub unprobed: Vec<String>,
}

/// Result of running the interactive model chooser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelPick {
    Selected { profile: String, model: String },
    ResetToConfig,
    Cancelled,
}

/// What one run of the chooser ends with: a [`ModelPick`], or the user's
/// request to list another profile's models from its server, after which the
/// caller shows the menu again. [`ModelPick`] has no probe case, so the callers
/// that act on a pick never see one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chosen {
    Pick(ModelPick),
    /// The user asked to list this profile's models from its server.
    Probe(String),
}

#[derive(Debug, Clone)]
enum ChoiceTarget {
    Model(usize),
    Probe(usize),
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

/// The profile and model the session is on, which the picker marks and
/// opens on.
#[derive(Debug, Clone, Copy)]
pub struct Current<'a> {
    pub profile: &'a str,
    pub model: &'a str,
}

impl Current<'_> {
    fn is(&self, entry: &ModelOption) -> bool {
        entry.profile == self.profile && entry.id.eq_ignore_ascii_case(self.model)
    }
}

/// Format concise status badges for a [`ModelOption`]; the profile leads when
/// the list spans several.
fn model_badges(entry: &ModelOption, current: Current, show_profile: bool) -> String {
    let badges = format_model_badges(
        entry.active,
        entry.switching,
        current.is(entry),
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

fn entry_note(entry: &ModelOption, current: Current, current_note: &str) -> String {
    let mut details = Vec::new();
    if current.is(entry) {
        details.push(current_note.to_owned());
    }
    details.push(format!("profile: {}", entry.profile));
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

fn model_match_score(entry: &ModelOption, query: &str) -> Option<i32> {
    let combined = format!("{}/{}", entry.profile, entry.id);
    let mut best = fuzzy_score(query, &entry.id);
    if let Some(score) = fuzzy_score(query, &combined) {
        best = Some(best.map_or(score, |prev| prev.max(score)));
    }
    if let Some(owner) = &entry.owned_by
        && let Some(score) = fuzzy_score(query, owner)
    {
        let penalized = score - 20;
        best = Some(best.map_or(penalized, |prev| prev.max(penalized)));
    }
    best
}

fn build_state(
    catalog: &ModelPickerCatalog,
    current: Current,
    config_model: Option<&str>,
    current_note: &str,
) -> PickerState {
    build_filtered_state(catalog, current, config_model, current_note, "")
}

fn build_filtered_state(
    catalog: &ModelPickerCatalog,
    current: Current,
    config_model: Option<&str>,
    current_note: &str,
    query: &str,
) -> PickerState {
    let query_trimmed = query.trim();
    let filtering = !query_trimmed.is_empty();

    let model_indices: Vec<usize> = if filtering {
        let mut ranked: Vec<(i32, usize)> = catalog
            .models
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                model_match_score(entry, query_trimmed).map(|score| (score, idx))
            })
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        ranked.into_iter().map(|(_, idx)| idx).collect()
    } else {
        (0..catalog.models.len()).collect()
    };

    let unprobed_indices: Vec<usize> = if filtering {
        catalog
            .unprobed
            .iter()
            .enumerate()
            .filter_map(|(idx, profile)| fuzzy_score(query_trimmed, profile).map(|_| idx))
            .collect()
    } else {
        (0..catalog.unprobed.len()).collect()
    };

    let base_subtitle = catalog.subtitle.clone().unwrap_or_else(|| {
        format!(
            "{} server model{}",
            catalog.models.len(),
            if catalog.models.len() == 1 { "" } else { "s" }
        )
    });
    let subtitle = if filtering {
        format!(
            "/{} · {}/{} models",
            safe(query_trimmed),
            model_indices.len(),
            catalog.models.len()
        )
    } else {
        base_subtitle
    };

    let show_profile = !catalog.unprobed.is_empty()
        || catalog
            .models
            .iter()
            .any(|entry| entry.profile != catalog.models[0].profile);
    let mut rows = Vec::new();
    let mut selectable = Vec::new();
    let mut notes = Vec::new();
    let mut current_choice = None;
    let mut active_choice = None;

    if catalog.models.is_empty() && catalog.unprobed.is_empty() {
        rows.push(menu::heading("Models"));
        let row_index = rows.len();
        rows.push(menu::item(
            "No models advertised by server",
            Value::Text("cancel".into()),
        ));
        selectable.push((row_index, ChoiceTarget::EmptyNotice));
        notes.push("Server returned an empty model list. Press Esc or Enter to close.".into());
    } else if model_indices.is_empty() && unprobed_indices.is_empty() {
        rows.push(menu::heading("Matches"));
        let row_index = rows.len();
        rows.push(menu::item(
            format!("No models match \"{}\"", safe(query_trimmed)),
            Value::Text("esc to clear".into()),
        ));
        selectable.push((row_index, ChoiceTarget::EmptyNotice));
        notes.push("Edit the filter or press Esc to clear the filter.".into());
    } else {
        rows.push(menu::heading(if filtering {
            "Matching models"
        } else {
            "Available models"
        }));
        for idx in model_indices {
            let entry = &catalog.models[idx];
            let row_index = rows.len();
            let badge = model_badges(entry, current, show_profile);
            let value = if badge.is_empty() {
                Value::Action
            } else {
                Value::Text(badge)
            };
            let label = if entry.favorite {
                format!("★ {}", entry.id)
            } else {
                entry.id.clone()
            };
            rows.push(menu::item(label, value));
            if current_choice.is_none() && current.is(entry) {
                current_choice = Some(selectable.len());
            }
            if active_choice.is_none() && entry.active {
                active_choice = Some(selectable.len());
            }
            selectable.push((row_index, ChoiceTarget::Model(idx)));
            notes.push(entry_note(entry, current, current_note));
        }
        for idx in unprobed_indices {
            let profile = &catalog.unprobed[idx];
            let row_index = rows.len();
            rows.push(menu::item(format!("{profile}: load models"), Value::Action));
            selectable.push((row_index, ChoiceTarget::Probe(idx)));
            notes.push(format!(
                "Query '{profile}' for its models (uses its saved credentials)"
            ));
        }
    }

    if let Some(base) = config_model
        && (!filtering
            || fuzzy_score(query_trimmed, "reset").is_some()
            || fuzzy_score(query_trimmed, base).is_some())
    {
        rows.push(menu::heading("Override"));
        let row_index = rows.len();
        rows.push(menu::item(
            "Reset to config.toml",
            Value::Text(base.to_owned()),
        ));
        selectable.push((row_index, ChoiceTarget::Reset));
        notes.push(format!("Revert to '{base}' from config.toml"));
    }

    let initial_selected = if filtering {
        0
    } else {
        current_choice.or(active_choice).unwrap_or(0)
    };
    PickerState {
        subtitle,
        rows,
        selectable,
        notes,
        initial_selected,
    }
}

/// How the picker introduces itself: its title, what the [`Current`] entry
/// is called in its note, and a notice shown in place of the highlighted
/// row's note until the highlight moves (what asking a profile's server
/// reported, say).
#[derive(Debug, Clone, Copy)]
pub struct Framing<'a> {
    pub title: &'a str,
    pub current: &'a str,
    pub notice: Option<&'a str>,
}

impl Default for Framing<'_> {
    fn default() -> Self {
        Self {
            title: "Select Model",
            current: "Current session model",
            notice: None,
        }
    }
}

/// Present a full-screen picker of discovered server models (and an optional
/// reset-to-config action when `model` is currently overridden), supporting
/// interactive `/` fuzzy filtering.
///
/// Choosing a profile's "list models" row leaves the picker drawn with a note
/// saying its server is being asked; a caller that holds a [`Screen`] across
/// calls keeps that on screen while it asks.
pub fn choose(
    catalog: &ModelPickerCatalog,
    current: Current,
    config_model: Option<&str>,
    framing: Framing,
) -> Result<Chosen> {
    let mut query = String::new();
    let mut filter_mode = false;
    let mut state = build_state(catalog, current, config_model, framing.current);
    let _screen = Screen::enter()?;
    let mut selected = state.initial_selected;
    let mut scroll = 0;
    let mut notice = framing.notice;

    loop {
        let (row_index, _) = &state.selectable[selected];
        let filter_note = if filter_mode {
            Some(format!(
                "Filter: /{}  ·  {}",
                safe(&query),
                state.notes[selected]
            ))
        } else {
            None
        };
        let hint = if filter_mode {
            "type to filter · ↑↓ choose · enter select · esc clear filter"
        } else {
            "↑↓ choose · / filter · 1–9 jump · enter select · esc cancel"
        };
        let view = View {
            title: framing.title,
            subtitle: &state.subtitle,
            note: notice
                .or(filter_note.as_deref())
                .unwrap_or(&state.notes[selected]),
            alert: notice.is_some(),
            hint,
            rows: &state.rows,
            selected: *row_index,
        };
        menu::draw(&view, &mut scroll)?;

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if filter_mode {
            match filter_action(key) {
                FilterAction::Char(c) => {
                    query.push(c);
                    state = build_filtered_state(
                        catalog,
                        current,
                        config_model,
                        framing.current,
                        &query,
                    );
                    selected = 0;
                    scroll = 0;
                    notice = None;
                }
                FilterAction::Backspace => {
                    query.pop();
                    state = build_filtered_state(
                        catalog,
                        current,
                        config_model,
                        framing.current,
                        &query,
                    );
                    selected = 0;
                    scroll = 0;
                    notice = None;
                }
                FilterAction::ClearQuery => {
                    query.clear();
                    state = build_filtered_state(
                        catalog,
                        current,
                        config_model,
                        framing.current,
                        &query,
                    );
                    selected = 0;
                    scroll = 0;
                    notice = None;
                }
                FilterAction::ExitFilter => {
                    filter_mode = false;
                    query.clear();
                    state = build_state(catalog, current, config_model, framing.current);
                    selected = state.initial_selected;
                    scroll = 0;
                    notice = None;
                }
                FilterAction::Move(delta) => {
                    let len = state.selectable.len();
                    selected = (selected + len).saturating_add_signed(delta) % len;
                    notice = None;
                }
                FilterAction::Accept => {
                    if let Some(chosen) = accept_target(
                        &state.selectable[selected].1,
                        catalog,
                        &view,
                        &mut scroll,
                        true,
                    )? {
                        return Ok(chosen);
                    }
                }
                FilterAction::Cancel => return Ok(Chosen::Pick(ModelPick::Cancelled)),
                FilterAction::None => {}
            }
            continue;
        }
        match action(key, state.selectable.len()) {
            Action::StartFilter => {
                filter_mode = true;
                notice = None;
            }
            Action::Move(delta) => {
                let len = state.selectable.len();
                selected = (selected + len).saturating_add_signed(delta) % len;
                notice = None;
            }
            Action::Jump(index) => {
                selected = index;
                notice = None;
            }
            Action::Accept => {
                if let Some(chosen) = accept_target(
                    &state.selectable[selected].1,
                    catalog,
                    &view,
                    &mut scroll,
                    false,
                )? {
                    return Ok(chosen);
                }
            }
            Action::Cancel => return Ok(Chosen::Pick(ModelPick::Cancelled)),
            Action::None => {}
        }
    }
}

fn accept_target(
    target: &ChoiceTarget,
    catalog: &ModelPickerCatalog,
    view: &View<'_>,
    scroll: &mut usize,
    filtering: bool,
) -> Result<Option<Chosen>> {
    Ok(match target {
        ChoiceTarget::Model(idx) => Some(Chosen::Pick(ModelPick::Selected {
            profile: catalog.models[*idx].profile.clone(),
            model: catalog.models[*idx].id.clone(),
        })),
        ChoiceTarget::Probe(idx) => {
            let profile = &catalog.unprobed[*idx];
            let asking = format!("Asking '{profile}' which models it serves…");
            let asking_view = View {
                note: &asking,
                alert: false,
                ..*view
            };
            menu::draw(&asking_view, scroll)?;
            Some(Chosen::Probe(profile.clone()))
        }
        ChoiceTarget::Reset => Some(Chosen::Pick(ModelPick::ResetToConfig)),
        ChoiceTarget::EmptyNotice if filtering => None,
        ChoiceTarget::EmptyNotice => Some(Chosen::Pick(ModelPick::Cancelled)),
    })
}

enum Action {
    StartFilter,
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
        KeyCode::Char('/') => Action::StartFilter,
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

#[derive(Debug, PartialEq, Eq)]
enum FilterAction {
    Char(char),
    Backspace,
    ClearQuery,
    ExitFilter,
    Move(isize),
    Accept,
    Cancel,
    None,
}

fn filter_action(key: KeyEvent) -> FilterAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if ctrl {
        return match key.code {
            KeyCode::Char('c' | 'd') => FilterAction::Cancel,
            KeyCode::Char('u') => FilterAction::ClearQuery,
            KeyCode::Char('p') => FilterAction::Move(-1),
            KeyCode::Char('n') => FilterAction::Move(1),
            _ => FilterAction::None,
        };
    }
    match key.code {
        KeyCode::Esc => FilterAction::ExitFilter,
        KeyCode::Enter => FilterAction::Accept,
        KeyCode::Up => FilterAction::Move(-1),
        KeyCode::Down | KeyCode::Tab => FilterAction::Move(1),
        KeyCode::Backspace => FilterAction::Backspace,
        KeyCode::Char(c) if !alt => FilterAction::Char(c),
        _ => FilterAction::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(profile: &str, id: &str) -> ModelOption {
        ModelOption {
            id: id.into(),
            profile: profile.into(),
            ..ModelOption::default()
        }
    }

    #[test]
    fn builds_picker_state_with_preselection_badges_and_reset() {
        let catalog = ModelPickerCatalog {
            subtitle: Some("llama-gate · active: qwen3.8-flash-next · 3 slots · 254k ctx".into()),
            models: vec![
                ModelOption {
                    owned_by: Some("llama-gate".into()),
                    switchable: true,
                    ..option("local", "qwen4-35b-a3b-ud-q6_k_xl")
                },
                ModelOption {
                    owned_by: Some("llama-gate".into()),
                    active: true,
                    switchable: true,
                    context_tokens: Some(260_096),
                    max_output_tokens: Some(262_136),
                    ..option("local", "qwen3.8-flash-next")
                },
            ],
            unprobed: Vec::new(),
        };
        let current = Current {
            profile: "local",
            model: "qwen4-35b-a3b-ud-q6_k_xl",
        };

        let state = build_state(
            &catalog,
            current,
            Some("Qwen3.8-27B-Q5_K_S.gguf"),
            "Current",
        );
        assert!(state.subtitle.contains("llama-gate"));
        assert!(state.subtitle.contains("active: qwen3.8-flash-next"));
        assert_eq!(state.initial_selected, 0);
        assert_eq!(state.selectable.len(), 3);
        let loaded = Current {
            profile: "local",
            model: "qwen3.8-flash-next",
        };
        assert_eq!(
            model_badges(&catalog.models[1], loaded, false),
            "[loaded] (current) 254k ctx"
        );
    }

    #[test]
    fn several_profiles_name_the_profile_mark_the_current_pair_and_offer_to_ask_servers() {
        let catalog = ModelPickerCatalog {
            subtitle: None,
            models: vec![
                ModelOption {
                    favorite: true,
                    ..option("cloud", "gpt")
                },
                option("local", "gpt"),
            ],
            unprobed: vec!["cloud".into()],
        };
        // The same id on two profiles: only the session's own profile is current.
        let current = Current {
            profile: "local",
            model: "gpt",
        };
        assert_eq!(model_badges(&catalog.models[0], current, true), "[cloud]");
        assert_eq!(
            model_badges(&catalog.models[1], current, true),
            "[local] (current)"
        );
        let state = build_state(&catalog, current, None, "Reviewer's current target");
        assert_eq!(state.initial_selected, 1);
        // The marked entry is described as the caller names it.
        assert!(state.notes[1].starts_with("Reviewer's current target"));
        // Two models, then the row that asks the unasked profile's server.
        assert_eq!(state.selectable.len(), 3);
        assert!(matches!(state.selectable[2].1, ChoiceTarget::Probe(0)));
        assert!(state.notes[2].contains("credentials"));
    }

    #[test]
    fn fuzzy_filtering_narrows_models_and_handles_empty_matches() {
        let catalog = ModelPickerCatalog {
            subtitle: None,
            models: vec![
                option("local", "qwen3-coder-32b"),
                option("cloud", "claude-sonnet-4"),
                option("cloud", "gpt-5-mini"),
            ],
            unprobed: vec![],
        };
        let current = Current {
            profile: "local",
            model: "qwen3-coder-32b",
        };
        let filtered = build_filtered_state(&catalog, current, None, "Current", "cs4");
        assert_eq!(filtered.selectable.len(), 1);
        assert!(matches!(filtered.selectable[0].1, ChoiceTarget::Model(1)));
        assert!(filtered.subtitle.contains("/cs4"));

        let none = build_filtered_state(&catalog, current, None, "Current", "zzzz");
        assert_eq!(none.selectable.len(), 1);
        assert!(matches!(none.selectable[0].1, ChoiceTarget::EmptyNotice));
    }

    #[test]
    fn empty_catalog_does_not_panic_and_falls_back_cleanly() {
        let empty = ModelPickerCatalog {
            subtitle: None,
            models: vec![],
            unprobed: vec![],
        };
        let current = Current {
            profile: "local",
            model: "qwen3:8b",
        };
        let state = build_state(&empty, current, None, "Current");
        assert_eq!(state.selectable.len(), 1);
        assert!(matches!(state.selectable[0].1, ChoiceTarget::EmptyNotice));
        assert_eq!(state.initial_selected, 0);
    }
}
