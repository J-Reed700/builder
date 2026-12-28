//! The `/model` and `--pick-model` menu over every configured profile.
//!
//! Only the active profile's server is asked up front. The other profiles are
//! listed from what is already known (the configured model, the `models`
//! table and the preset), and a profile's server is asked only when the user
//! selects its row, because asking sends that profile's credentials to its
//! endpoint.
use anyhow::Result;
use builder::{
    presentation::format_gate_subtitle,
    terminal::input::{
        menu::Screen,
        model::{Chosen, Current, Framing, ModelOption, ModelPick, ModelPickerCatalog, choose},
        review_panel::{self, PanelMember, PanelPick, PanelPurpose},
    },
};
use builder_config::{Config, Profile};
use builder_provider::{ModelCatalog, ProfileModel, discover_profile_models};
use std::collections::BTreeMap;

/// The models of the profiles the user has asked the server of, by profile.
pub(crate) type Probed = BTreeMap<String, Vec<ProfileModel>>;

fn option(profile: &str, favorite: bool, model: &ProfileModel) -> ModelOption {
    ModelOption {
        id: model.model.clone(),
        profile: profile.to_owned(),
        favorite,
        active: model.active,
        switching: model.switching,
        context_tokens: model.context_tokens,
        max_output_tokens: model.max_output_tokens,
        ..ModelOption::default()
    }
}

/// What the menu lists: the active profile's server catalog, the models the
/// user has asked other servers for, and the known models of every other
/// chat profile that has not been asked.
pub(crate) fn picker_catalog(
    config: &Config,
    active: &str,
    active_catalog: &ModelCatalog,
    probed: &Probed,
) -> ModelPickerCatalog {
    let is_favorite = |profile: &str, model: &str| {
        config
            .favorites
            .iter()
            .any(|favorite| favorite.eq_ignore_ascii_case(&format!("{profile}/{model}")))
    };
    let mut models: Vec<ModelOption> = active_catalog
        .models
        .iter()
        .map(|entry| ModelOption {
            id: entry.id.clone(),
            profile: active.to_owned(),
            favorite: is_favorite(active, &entry.id),
            owned_by: entry.owned_by.clone(),
            active: entry.active,
            switching: entry.switching,
            switchable: entry.switchable,
            context_tokens: entry.context_tokens,
            max_output_tokens: entry.max_output_tokens,
        })
        .collect();
    let mut unprobed = Vec::new();
    for (name, profile) in config
        .profiles
        .iter()
        .filter(|(name, profile)| name.as_str() != active && profile.supports_chat())
    {
        match probed.get(name) {
            Some(listed) => models.extend(
                listed
                    .iter()
                    .map(|model| option(name, is_favorite(name, &model.model), model)),
            ),
            None => {
                models.extend(profile.known_models().into_iter().map(|model| ModelOption {
                    favorite: is_favorite(name, &model),
                    context_tokens: profile.effective_for_model(&model).context_tokens,
                    id: model,
                    profile: name.clone(),
                    max_output_tokens: Some(profile.max_output_tokens),
                    ..ModelOption::default()
                }));
                unprobed.push(name.clone());
            }
        }
    }
    // Favorites first; the sort is stable, so each group keeps its order.
    models.sort_by_key(|entry| !entry.favorite);
    ModelPickerCatalog {
        subtitle: active_catalog.gate.as_ref().map(format_gate_subtitle),
        models,
        unprobed,
    }
}

/// Show the menu until the user selects a model, resets or cancels, asking
/// the server of a profile when its row is chosen.
pub(crate) async fn pick(
    config: &Config,
    active: &str,
    active_catalog: &ModelCatalog,
    current: Current<'_>,
    config_model: Option<&str>,
) -> Result<ModelPick> {
    let framing = Framing::default();
    let mut probed = Probed::new();
    pick_with(
        config,
        active,
        active_catalog,
        current,
        config_model,
        framing,
        &mut probed,
    )
    .await
}

/// [`pick`] framed by the caller, over `probed`: the profiles whose servers
/// the user has already asked, which a caller that opens the menu several
/// times (`/routing`, once per role) keeps so a server is asked only once.
///
/// The screen stays up while a server is asked, with a note saying so, and
/// what the server reported is shown in the menu that follows.
pub(crate) async fn pick_with(
    config: &Config,
    active: &str,
    active_catalog: &ModelCatalog,
    current: Current<'_>,
    config_model: Option<&str>,
    framing: Framing<'_>,
    probed: &mut Probed,
) -> Result<ModelPick> {
    let _screen = Screen::enter()?;
    let mut notice = None;
    loop {
        let catalog = picker_catalog(config, active, active_catalog, probed);
        let framing = Framing {
            notice: notice.as_deref(),
            ..framing
        };
        match choose(&catalog, current, config_model, framing)? {
            Chosen::Probe(name) => {
                let Some(profile) = config.profiles.get(&name) else {
                    continue;
                };
                notice = probe(&name, profile, probed).await;
            }
            Chosen::Pick(pick) => return Ok(pick),
        }
    }
}

/// Parameters describing one interactive `/review --panel` or `/routing`
/// multi-model picker session.
pub(crate) struct PanelPickerRequest<'a> {
    pub config: &'a Config,
    pub active: &'a str,
    pub active_catalog: &'a ModelCatalog,
    pub current: Current<'a>,
    pub purpose: PanelPurpose,
}

/// Interactive multi-model selector for `/review --panel` and `/routing`.
/// Keeps the user's toggles across profile probes and saves via `on_save`.
pub(crate) async fn pick_review_panel<F>(
    request: PanelPickerRequest<'_>,
    initial: Vec<PanelMember>,
    on_save: F,
) -> Result<Option<Vec<PanelMember>>>
where
    F: FnMut(Vec<String>) -> Result<Option<String>>,
{
    let mut probed = Probed::new();
    pick_review_panel_with(request, initial, &mut probed, on_save).await
}

/// Same as [`pick_review_panel`], sharing a caller's [`Probed`] cache so
/// switching between `/routing` roles and the review panel never re-queries
/// servers.
pub(crate) async fn pick_review_panel_with<F>(
    request: PanelPickerRequest<'_>,
    initial: Vec<PanelMember>,
    probed: &mut Probed,
    mut on_save: F,
) -> Result<Option<Vec<PanelMember>>>
where
    F: FnMut(Vec<String>) -> Result<Option<String>>,
{
    let _screen = Screen::enter()?;
    let mut selected = initial;
    let mut notice: Option<String> = None;
    loop {
        let catalog = picker_catalog(
            request.config,
            request.active,
            request.active_catalog,
            probed,
        );
        match review_panel::choose(
            &catalog,
            request.current,
            &mut selected,
            request.purpose,
            notice.as_deref(),
        )? {
            PanelPick::Probe(name) => {
                let Some(profile) = request.config.profiles.get(&name) else {
                    continue;
                };
                notice = probe(&name, profile, probed).await;
            }
            PanelPick::Save(members) => {
                let keys: Vec<String> = members.iter().map(PanelMember::key).collect();
                let count = keys.len();
                match on_save(keys) {
                    Ok(Some(warn)) => {
                        notice = Some(format!("Saved {count} models to config.toml ({warn})"));
                    }
                    Ok(None) => {
                        notice = Some(format!(
                            "Saved {count} default panel {} to config.toml",
                            if count == 1 { "model" } else { "models" }
                        ));
                    }
                    Err(err) => {
                        notice = Some(format!("! Could not save panel: {err:#}"));
                    }
                }
            }
            PanelPick::Run(members) => return Ok(Some(members)),
            PanelPick::Cancelled => return Ok(None),
        }
    }
}

/// List `name`'s models from its server; the value is what went wrong, if
/// anything did.
async fn probe(name: &str, profile: &Profile, probed: &mut Probed) -> Option<String> {
    let catalog = discover_profile_models(&[(name, profile)]).await;
    probed.insert(name.to_owned(), catalog.models);
    (!catalog.warnings.is_empty()).then(|| format!("! {}", catalog.warnings.join(" · ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_provider::ModelEntry;

    fn config() -> Config {
        let chat = |base_url: &str, model: &str| Profile {
            base_url: base_url.into(),
            model: model.into(),
            ..Profile::default()
        };
        let mut embeddings = chat("http://127.0.0.1:2/v1", "embed");
        embeddings.roles = vec![builder_config::ModelRole::Embed];
        let mut cloud = chat("https://cloud.example/v1", "big");
        cloud.models.insert("small".into(), Default::default());
        Config {
            default_profile: "local".into(),
            profiles: BTreeMap::from([
                ("cloud".into(), cloud),
                ("embeddings".into(), embeddings),
                ("local".into(), chat("http://127.0.0.1:1/v1", "qwen")),
            ]),
            favorites: vec!["cloud/small".into()],
            ..Config::default()
        }
    }

    fn served(id: &str) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            owned_by: None,
            active: false,
            switching: false,
            switchable: false,
            context_tokens: None,
            max_output_tokens: None,
        }
    }

    #[test]
    fn only_the_active_profile_is_listed_from_its_server() {
        let active = ModelCatalog {
            models: vec![served("qwen"), served("qwen-large")],
            gate: None,
        };
        let catalog = picker_catalog(&config(), "local", &active, &Probed::new());
        let listed: Vec<(&str, &str)> = catalog
            .models
            .iter()
            .map(|entry| (entry.profile.as_str(), entry.id.as_str()))
            .collect();
        // The favorite leads; the others keep server order, then config order.
        assert_eq!(
            listed,
            [
                ("cloud", "small"),
                ("local", "qwen"),
                ("local", "qwen-large"),
                ("cloud", "big"),
            ]
        );
        assert!(catalog.models[0].favorite && !catalog.models[1].favorite);
        // An unasked profile is offered to be asked; an embedding-only one is not listed at all.
        assert_eq!(catalog.unprobed, ["cloud"]);
        assert!(
            catalog
                .models
                .iter()
                .all(|entry| entry.profile != "embeddings")
        );
    }

    #[test]
    fn a_profile_the_user_asked_is_listed_from_its_server_and_not_offered_again() {
        let active = ModelCatalog {
            models: vec![served("qwen")],
            gate: None,
        };
        let probed = Probed::from([(
            "cloud".to_owned(),
            vec![ProfileModel {
                profile: "cloud".into(),
                model: "from-server".into(),
                active: false,
                switching: false,
                context_tokens: Some(200_000),
                max_output_tokens: None,
            }],
        )]);
        let catalog = picker_catalog(&config(), "local", &active, &probed);
        assert!(catalog.unprobed.is_empty());
        let cloud: Vec<&str> = catalog
            .models
            .iter()
            .filter(|entry| entry.profile == "cloud")
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(cloud, ["from-server"]);
    }
}
