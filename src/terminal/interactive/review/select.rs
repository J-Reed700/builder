//! Panel member resolution, default reviewer selection, and interactive
//! multi-model picker launch.

use crate::interactive::model_menu::{self, PanelPickerRequest};
use anyhow::{Context, Result, bail, ensure};
use builder::terminal::input::{
    model::Current,
    review_panel::{PanelMember, PanelPurpose},
};
use builder_app::{agent::Agent, session};
use builder_config::{Profile, RoleTarget};
use builder_provider::{Endpoint, ModelCatalog, ModelEntry};
use std::io::{self, IsTerminal};

/// The profile matching `state.router.home_profile_name()`, never splicing
/// another profile's URL/credentials when the session has escalated elsewhere.
fn routing_home_profile(state: &session::Session) -> Result<(String, Profile)> {
    let home_name = state.router.home_profile_name();
    if home_name == state.profile_name {
        Ok((home_name.to_owned(), state.home_profile()?))
    } else {
        let profile = state
            .config
            .profiles
            .get(home_name)
            .cloned()
            .with_context(|| format!("Home profile '{home_name}' does not exist in config"))?;
        Ok((home_name.to_owned(), profile))
    }
}

/// Strictly parse saved `config.review_panel` entries so a hand-edited typo
/// fails loudly instead of silently falling back to another model.
fn parse_saved_panel_members(state: &session::Session) -> Result<Vec<PanelMember>> {
    let mut members = Vec::with_capacity(state.config.review_panel.len());
    for raw in &state.config.review_panel {
        let Some((profile, model)) = raw.split_once('/') else {
            bail!("Invalid review_panel entry '{raw}' in config.toml (expected profile/model)");
        };
        let (profile, model) = (profile.trim(), model.trim());
        ensure!(
            !profile.is_empty() && !model.is_empty(),
            "Invalid review_panel entry '{raw}' in config.toml (expected profile/model)"
        );
        members.push(PanelMember {
            profile: profile.to_owned(),
            model: model.to_owned(),
        });
    }
    Ok(members)
}

/// Determine the ordered reviewers for plain `/review`:
/// 1. Saved `config.review_panel` (when non-empty).
/// 2. Configured `routing.reviewer` (resolved to a single isolated reviewer).
/// 3. `None` — caller falls back to in-place review on the active session model.
pub(super) fn resolve_default_members(
    state: &session::Session,
) -> Result<Option<Vec<PanelMember>>> {
    if !state.config.review_panel.is_empty() {
        return Ok(Some(parse_saved_panel_members(state)?));
    }
    if let Some(reviewer) = &state.router.routing().reviewer {
        let (home_name, home) = routing_home_profile(state)?;
        let (profile, resolved) = reviewer.resolve(&home_name, &home, &state.config.profiles)?;
        return Ok(Some(vec![PanelMember {
            profile,
            model: resolved.model,
        }]));
    }
    Ok(None)
}

/// Validate and resolve every panelist upfront before creating a worktree or
/// running the first model so typos and tool-less profiles fail immediately.
pub(crate) fn resolve_members(
    members: &[PanelMember],
    state: &session::Session,
) -> Result<Vec<(String, Profile)>> {
    let (home_name, home) = routing_home_profile(state)?;
    let mut resolved = Vec::with_capacity(members.len());
    for member in members {
        let role_target = RoleTarget {
            profile: Some(member.profile.clone()),
            model: Some(member.model.clone()),
        };
        let (profile_name, profile) =
            role_target.resolve(&home_name, &home, &state.config.profiles)?;
        ensure!(
            profile.tools,
            "Reviewer '{}/{}' has tools disabled; /review needs tools",
            profile_name,
            profile.model
        );
        resolved.push((profile_name, profile));
    }
    Ok(resolved)
}

pub(super) async fn select_panel_members(
    plain: bool,
    agent: &Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<Option<Vec<PanelMember>>> {
    if plain || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        let saved_members = parse_saved_panel_members(state)?;
        if saved_members.is_empty() {
            bail!(
                "No saved review_panel in config.toml. Pass --models m1,m2,... or run /review --panel in an interactive terminal."
            );
        }
        return Ok(Some(saved_members));
    }

    let saved_members = initial_panel_members(state);
    let session_home = state.home_profile()?;
    let active_catalog = match Endpoint::new(session_home.clone()) {
        Ok(endpoint) => match endpoint.discover_models().await {
            Ok(catalog) if !catalog.models.is_empty() => catalog,
            _ => fallback_catalog(&session_home),
        },
        Err(_) => fallback_catalog(&session_home),
    };
    let initial = if !saved_members.is_empty() {
        saved_members
    } else {
        default_initial_members(state, &agent.profile.model)
    };
    let config_snapshot = state.config.clone();
    let session_profile = state.profile_name.clone();
    let active_profile = state.router.active_profile_name().to_owned();
    let current = Current {
        profile: &active_profile,
        model: &agent.profile.model,
    };
    model_menu::pick_review_panel(
        PanelPickerRequest {
            config: &config_snapshot,
            active: &session_profile,
            active_catalog: &active_catalog,
            current,
            purpose: PanelPurpose::Run,
        },
        initial,
        |entries| {
            let members: Vec<PanelMember> = entries
                .iter()
                .filter_map(|raw| {
                    let (profile, model) = raw.split_once('/')?;
                    Some(PanelMember {
                        profile: profile.trim().to_owned(),
                        model: model.trim().to_owned(),
                    })
                })
                .collect();
            let _ = resolve_members(&members, state)?;
            state.save_review_panel(entries)
        },
    )
    .await
}

pub(crate) fn fallback_catalog(profile: &Profile) -> ModelCatalog {
    let models = profile
        .known_models()
        .into_iter()
        .map(|id| ModelEntry {
            active: id.eq_ignore_ascii_case(&profile.model),
            context_tokens: profile.effective_for_model(&id).context_tokens,
            max_output_tokens: Some(profile.max_output_tokens),
            id,
            owned_by: None,
            switching: false,
            switchable: false,
        })
        .collect();
    ModelCatalog { models, gate: None }
}

pub(super) fn initial_panel_members(state: &session::Session) -> Vec<PanelMember> {
    state
        .config
        .review_panel
        .iter()
        .filter_map(|raw| {
            let (profile, model) = raw.split_once('/')?;
            let (profile, model) = (profile.trim(), model.trim());
            (!profile.is_empty() && !model.is_empty()).then(|| PanelMember {
                profile: profile.to_owned(),
                model: model.to_owned(),
            })
        })
        .collect()
}

pub(super) fn default_initial_members(
    state: &session::Session,
    current_model: &str,
) -> Vec<PanelMember> {
    let mut members = Vec::new();
    let table = state.router.role_table();
    for role_name in ["reviewer", "planner"] {
        if let Some(row) = table.rows.iter().find(|r| r.role == role_name)
            && let Some(resolved) = &row.resolved
        {
            let candidate = PanelMember {
                profile: resolved.profile.clone(),
                model: resolved.model.clone(),
            };
            if !members.iter().any(|m: &PanelMember| {
                m.profile == candidate.profile && m.model.eq_ignore_ascii_case(&candidate.model)
            }) {
                members.push(candidate);
            }
        }
    }
    let current = PanelMember {
        profile: state.router.active_profile_name().to_owned(),
        model: current_model.to_owned(),
    };
    if !members
        .iter()
        .any(|m| m.profile == current.profile && m.model.eq_ignore_ascii_case(&current.model))
    {
        members.push(current);
    }
    members
}

/// Parse explicit reviewer specs (`model`, `profile/model`, `profile/`, or
/// alias) into deduplicated ordered [`PanelMember`]s, resolving bare model
/// names against the session's home profile.
pub(crate) fn parse_member_specs(
    specs: &[String],
    state: &session::Session,
) -> Result<Vec<PanelMember>> {
    let home_name = state.router.home_profile_name();
    let mut members = Vec::with_capacity(specs.len());
    for raw in specs {
        let target = match state.config.resolve_alias(raw)? {
            Some(aliased) => aliased,
            None => RoleTarget::parse(raw).with_context(|| format!("Invalid reviewer '{raw}'"))?,
        };
        let profile = target.profile.unwrap_or_else(|| home_name.to_owned());
        let model = match target.model {
            Some(model) => model,
            None => state
                .config
                .profiles
                .get(&profile)
                .with_context(|| format!("Unknown profile '{profile}'"))?
                .model
                .clone(),
        };
        if !members
            .iter()
            .any(|m: &PanelMember| m.profile == profile && m.model.eq_ignore_ascii_case(&model))
        {
            members.push(PanelMember { profile, model });
        }
    }
    ensure!(
        !members.is_empty(),
        "Pass at least one model (e.g. m1,m2,...)"
    );
    Ok(members)
}
