//! Interactive `/model` picker built on [`super::menu::Screen`], over the
//! models of one or several profiles.
//!
//! Pure terminal UI view model: has no dependency on `builder-provider`,
//! HTTP transport, or SQLite storage.
use super::menu::{self, Row, Screen, Value, View};
use crate::presentation::format_model_badges;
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

fn build_state(
    catalog: &ModelPickerCatalog,
    current: Current,
    config_model: Option<&str>,
    current_note: &str,
) -> PickerState {
    let subtitle = catalog.subtitle.clone().unwrap_or_else(|| {
        format!(
            "{} server model{}",
            catalog.models.len(),
            if catalog.models.len() == 1 { "" } else { "s" }
        )
    });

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
    } else {
        rows.push(menu::heading("Available models"));
        for (idx, entry) in catalog.models.iter().enumerate() {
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
        for (idx, profile) in catalog.unprobed.iter().enumerate() {
            let row_index = rows.len();
            rows.push(menu::item(
                format!("{profile}: list models from its server"),
                Value::Action,
            ));
            selectable.push((row_index, ChoiceTarget::Probe(idx)));
            notes.push(format!(
                "Ask profile '{profile}' which models it serves (sends its credentials to its endpoint)"
            ));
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
/// reset-to-config action when `model` is currently overridden).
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
    let state = build_state(catalog, current, config_model, framing.current);
    let _screen = Screen::enter()?;
    let mut selected = state.initial_selected;
    let mut scroll = 0;
    let mut notice = framing.notice;

    loop {
        let (row_index, _) = &state.selectable[selected];
        let mut view = View {
            title: framing.title,
            subtitle: &state.subtitle,
            note: notice.unwrap_or(&state.notes[selected]),
            alert: notice.is_some(),
            hint: "↑↓ choose · 1–9 jump · enter select · esc cancel",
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
        match action(key, state.selectable.len()) {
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
                return Ok(match &state.selectable[selected].1 {
                    ChoiceTarget::Model(idx) => Chosen::Pick(ModelPick::Selected {
                        profile: catalog.models[*idx].profile.clone(),
                        model: catalog.models[*idx].id.clone(),
                    }),
                    ChoiceTarget::Probe(idx) => {
                        let profile = &catalog.unprobed[*idx];
                        let asking = format!("Asking '{profile}' which models it serves…");
                        view.note = &asking;
                        view.alert = false;
                        menu::draw(&view, &mut scroll)?;
                        Chosen::Probe(profile.clone())
                    }
                    ChoiceTarget::Reset => Chosen::Pick(ModelPick::ResetToConfig),
                    ChoiceTarget::EmptyNotice => Chosen::Pick(ModelPick::Cancelled),
                });
            }
            Action::Cancel => return Ok(Chosen::Pick(ModelPick::Cancelled)),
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
