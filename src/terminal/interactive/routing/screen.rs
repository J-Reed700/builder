//! Full-screen interactive `/routing` menu loop and model picker flow.
use super::{
    key_of,
    mutate::{Saved, change, reset, save},
    tune::tune_role,
    view::{print_table, view_of},
};
use crate::interactive::{
    model_menu::{self, PanelPickerRequest, Probed},
    review,
};
use anyhow::Result;
use builder::terminal::input::{
    menu::Screen,
    model::{Current, Framing, ModelPick},
    review_panel::{PanelMember, PanelPurpose},
    routing::{Command, RoutingMenu, role_label},
};
use builder_app::{agent::Agent, session};
use builder_provider::{Endpoint, ModelCatalog};
use builder_store::Store;

/// What the screen's footer says after a command, and whether it alerts.
pub(super) type Report = (String, bool);

pub(super) fn said(note: impl Into<String>) -> Report {
    (note.into(), false)
}

/// The routing screen: every role on one screen, changed in place until the
/// user leaves it, then the table printed where the conversation goes on.
pub(super) async fn edit(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let screen = Screen::enter()?;
    let mut menu = RoutingMenu::default();
    // Asked for once, the first time a role's model is chosen; the other
    // profiles' servers once each, the first time the user asks one.
    let mut models = Models::default();
    loop {
        let command = menu.next(&view_of(state))?;
        let outcome = match command {
            Command::Done => break,
            Command::Choose(role) => {
                choose(&role, &mut menu, &mut models, agent, store, state).await
            }
            Command::Tune(role) => tune_role(&role, agent, state).await,
            Command::Unset(role) => change(&[], &[key_of(&role)?], agent, store, state)
                .await
                .map(|()| said(format!("{} unset.", role_label(&role)))),
            Command::ChoosePanel => choose_panel(&mut menu, &mut models, agent, state).await,
            Command::ClearPanel => clear_panel(state),
            Command::Stall(on) => {
                let set = [format!("routing.escalate_on_stall={on}")];
                change(&set, &[], agent, store, state).await.map(|()| {
                    said(format!(
                        "Stall escalation {}.",
                        if on { "on" } else { "off" }
                    ))
                })
            }
            Command::Cycles(cycles) => {
                let set = [format!("routing.max_review_cycles={cycles}")];
                change(&set, &[], agent, store, state)
                    .await
                    .map(|()| said(format!("Up to {cycles} review cycles.")))
            }
            Command::Save => save(agent, store, state).await.map(|saved| match saved {
                Saved::Nothing => said("Nothing set in this session to save."),
                Saved::Written(warning) => {
                    let saved = format!(
                        "Saved the routing for '{}' to config.toml.",
                        state.profile_name
                    );
                    // Written, but perhaps not to the disk: that is worth
                    // the alert.
                    match warning {
                        Some(warning) => (format!("{saved} {warning}"), true),
                        None => said(saved),
                    }
                }
            }),
            Command::Reset => reset(agent, store, state).await.map(|any| {
                said(if any {
                    "Routing reset to config.toml."
                } else {
                    "Nothing set in this session to reset."
                })
            }),
        };
        match outcome {
            Ok((note, alert)) => menu.report(note, alert),
            Err(error) => menu.report(format!("{error:#}"), true),
        }
    }
    drop(screen);
    print_table(state);
    Ok(())
}

/// What the model menu lists, kept while the routing screen is open.
#[derive(Default)]
struct Models {
    /// The session's own profile's server catalog.
    home: Option<ModelCatalog>,
    /// The other profiles' servers the user has asked.
    probed: Probed,
}

impl Models {
    async fn home_catalog(
        &mut self,
        menu: &mut RoutingMenu,
        agent: &Agent<Endpoint>,
        state: &session::Session,
        allow_fallback: bool,
    ) -> Result<&ModelCatalog> {
        if self.home.is_none() {
            menu.busy(
                &view_of(state),
                &format!("Asking '{}' which models it serves…", state.profile_name),
            )?;
            // The menu lists the session's own profile, whichever profile a
            // role has the agent on, and credits what it finds to that profile.
            let discovered = if state.router.is_away_from_home() {
                match Endpoint::new(state.home_profile()?) {
                    Ok(endpoint) => endpoint.discover_models().await,
                    Err(err) => Err(err),
                }
            } else {
                agent.provider.discover_models().await
            };
            let catalog = match discovered {
                Ok(catalog) if !catalog.models.is_empty() || !allow_fallback => catalog,
                Ok(_) => review::select::fallback_catalog(&state.home_profile()?),
                Err(_) if allow_fallback => {
                    review::select::fallback_catalog(&state.home_profile()?)
                }
                Err(err) => return Err(err),
            };
            self.home = Some(catalog);
        }
        Ok(self.home.as_ref().expect("home catalog populated above"))
    }
}

/// Choose `role`'s target from the model menu over every configured profile,
/// opened on the role's current target.
async fn choose(
    role: &str,
    menu: &mut RoutingMenu,
    models: &mut Models,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<Report> {
    let key = key_of(role)?;
    let label = role_label(role);
    let _ = models.home_catalog(menu, agent, state, false).await?;
    let catalog = models.home.as_ref().expect("home catalog populated");
    let resolved = state
        .router
        .role_table()
        .rows
        .into_iter()
        .find(|row| row.role == role)
        .and_then(|row| row.resolved);
    let (current, current_note) = match &resolved {
        Some(resolved) => (
            Current {
                profile: &resolved.profile,
                model: &resolved.model,
            },
            format!("{label}'s current target"),
        ),
        None => (
            Current {
                profile: &state.profile_name,
                model: state.session_model(),
            },
            format!(
                "The session's model ({} is unset)",
                label.to_ascii_lowercase()
            ),
        ),
    };
    let title = format!("Model for {}", label.to_ascii_lowercase());
    let framing = Framing {
        title: &title,
        current: &current_note,
        notice: None,
    };
    let picked = model_menu::pick_with(
        state.stack.config(),
        &state.profile_name,
        catalog,
        current,
        None,
        framing,
        &mut models.probed,
    )
    .await?;
    let ModelPick::Selected { profile, model } = picked else {
        return Ok(said(format!("{label} unchanged.")));
    };
    // A bare model is one on the profile whose roles route the session, which
    // is not the session's own after a routed move to another profile.
    let target = if profile == state.router.home_profile_name() {
        model
    } else {
        format!("{profile}/{model}")
    };
    change(&[format!("{key}={target}")], &[], agent, store, state).await?;
    Ok(chosen(role, &target, state))
}

/// Configure `config.review_panel` (ordered sequential reviewers for `/review`)
/// using the shared multi-select panel picker, reusing cached catalogs.
async fn choose_panel(
    menu: &mut RoutingMenu,
    models: &mut Models,
    agent: &Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<Report> {
    let _ = models.home_catalog(menu, agent, state, true).await?;
    let catalog = models.home.as_ref().expect("home catalog populated");
    let initial = review::saved_panel_members(state);
    let config_snapshot = state.config.clone();
    let session_profile = state.profile_name.clone();
    let active_profile = state.router.active_profile_name().to_owned();
    let current = Current {
        profile: &active_profile,
        model: &agent.profile.model,
    };
    let picked = model_menu::pick_review_panel_with(
        PanelPickerRequest {
            config: &config_snapshot,
            active: &session_profile,
            active_catalog: catalog,
            current,
            purpose: PanelPurpose::Configure,
        },
        initial,
        &mut models.probed,
        |_| Ok(None),
    )
    .await?;
    let Some(members) = picked else {
        return Ok(said("Review panel unchanged."));
    };
    if members.is_empty() {
        return clear_panel(state);
    }
    let _ = review::select::resolve_members(&members, state)?;
    let keys: Vec<String> = members.iter().map(PanelMember::key).collect();
    let summary = members
        .iter()
        .map(|m| m.model.as_str())
        .collect::<Vec<_>>()
        .join(" → ");
    let warning = state.save_review_panel(keys)?;
    let note = format!("Review panel → {summary} (saved to config.toml).");
    Ok(match warning {
        Some(warning) => (format!("{note} {warning}"), true),
        None => said(note),
    })
}

/// Standalone `/routing panel` picker outside the full `/routing` screen.
pub(super) async fn choose_panel_standalone(
    agent: &Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<()> {
    let mut menu = RoutingMenu::default();
    let mut models = Models::default();
    let screen = Screen::enter()?;
    let report = choose_panel(&mut menu, &mut models, agent, state).await?;
    drop(screen);
    tui_println!("{}", builder::terminal::ui::safe(&report.0));
    Ok(())
}

fn clear_panel(state: &mut session::Session) -> Result<Report> {
    let warning = state.save_review_panel(Vec::new())?;
    let note = "Review panel cleared (saved to config.toml).";
    Ok(match warning {
        Some(warning) => (format!("{note} {warning}"), true),
        None => said(note),
    })
}

/// The report for `role` set to `target`. A target the router refuses is
/// still set, as `/set` would leave it, so the report alerts with the
/// router's reason rather than reading as done.
pub(super) fn chosen(role: &str, target: &str, state: &session::Session) -> Report {
    let label = role_label(role);
    let refusal = state
        .router
        .role_table()
        .rows
        .into_iter()
        .find(|row| row.role == role)
        .and_then(|row| row.refusal);
    match refusal {
        Some(reason) => (
            format!("{label} → {target}, which the router refuses: {reason}"),
            true,
        ),
        None => said(format!("{label} → {target}.")),
    }
}
