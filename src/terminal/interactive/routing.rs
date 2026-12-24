//! Interactive `/routing`: which model or profile each role runs on. A view
//! and a front end to the `routing.*` settings; every change goes through the
//! same override set and unset `/set routing.*` uses, so there is no second
//! write path, and the refusals shown are the router's own admission.
//!
//! With no arguments in a terminal it opens one screen over every role
//! ([`builder::terminal::input::routing`]) that stays open while the user
//! changes them; each change is applied as it is made and the screen is drawn
//! again from the router's table.
use super::{
    TerminalSession,
    model_menu::{self, Probed},
    overrides::split_args,
};
use anyhow::{Context, Result, bail, ensure};
use builder::terminal::{
    input::{
        menu::Screen,
        model::{Current, Framing, ModelPick},
        model_settings::{self, EditOutcome, ModelSettingsMenu},
        routing::{Command, Resolved, RoleLine, RoutingMenu, RoutingView, role_label},
    },
    ui,
};
use builder_app::{
    agent::{Agent, RoleRow},
    session,
};
use builder_config::{ModelSettings, ROUTING_KEYS, ROUTING_ROLES};
use builder_provider::{Endpoint, ModelCatalog};
use builder_store::Store;
use std::io::{self, IsTerminal};

const USAGE: &str = "Usage: /routing [<role> <target>|<role> unset|tune [role]|stall on|off|cycles <1-10>|reset|save] (roles: planner, implementer, reviewer, small)";

fn key_of(role: &str) -> Result<String> {
    let role = role.to_ascii_lowercase();
    ensure!(
        ROUTING_ROLES.contains(&role.as_str()),
        "Unknown role '{role}' (roles: {})",
        ROUTING_ROLES.join(", ")
    );
    Ok(format!("routing.{role}"))
}

pub(super) async fn handle_routing_command(
    arg_str: &str,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let args = split_args(arg_str)?;
    state.refresh_config_from_disk();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] if !plain && io::stdin().is_terminal() && io::stdout().is_terminal() => {
            edit(agent, store, state).await
        }
        [] => {
            print_table(state);
            Ok(())
        }
        ["reset"] => {
            if !reset(agent, store, state).await? {
                println!("No routing overrides to reset.");
                return Ok(());
            }
            println!("Reset the routing overrides to config.toml.");
            print_table(state);
            Ok(())
        }
        ["save"] => {
            match save(agent, store, state).await? {
                Saved::Nothing => println!("No routing overrides to save."),
                Saved::Written(warning) => {
                    crate::commands::config::report_unflushed(warning);
                    println!(
                        "Saved the routing for '{}' to config.toml and cleared it from the session.",
                        ui::safe(&state.profile_name)
                    );
                    print_table(state);
                }
            }
            Ok(())
        }
        ["stall", flag @ ("on" | "off")] => {
            let value = if *flag == "on" { "true" } else { "false" };
            let set = [format!("routing.escalate_on_stall={value}")];
            apply(&set, &[], agent, store, state).await
        }
        ["cycles", value] => {
            let set = [format!("routing.max_review_cycles={value}")];
            apply(&set, &[], agent, store, state).await
        }
        ["tune"] => tune_standalone(None, plain, agent, state).await,
        ["tune", role] => {
            key_of(role)?;
            tune_standalone(Some(role), plain, agent, state).await
        }
        [role, "unset"] => apply(&[], &[key_of(role)?], agent, store, state).await,
        [role, target] => {
            let set = [format!("{}={target}", key_of(role)?)];
            apply(&set, &[], agent, store, state).await
        }
        _ => bail!("{USAGE}"),
    }
}

/// Set or unset routing keys on the session, then show the table.
async fn apply(
    set: &[String],
    unset: &[String],
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    change(set, unset, agent, store, state).await?;
    print_table(state);
    Ok(())
}

/// Set or unset routing keys on the session.
async fn change(
    set: &[String],
    unset: &[String],
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let mut candidate = state.overrides().clone();
    for key in unset {
        candidate.unset_field(key)?;
    }
    candidate.apply_assignments(set)?;
    state
        .apply_override_candidate(candidate, agent, store)
        .await
}

/// Drop the session's routing overrides; false when there were none.
async fn reset(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<bool> {
    let mut candidate = state.overrides().clone();
    let mut any = false;
    for key in ROUTING_KEYS {
        any |= candidate.reset_key(key)?;
    }
    if any {
        state
            .apply_override_candidate(candidate, agent, store)
            .await?;
    }
    Ok(any)
}

enum Saved {
    /// The session set no routing.
    Nothing,
    /// Written, with the warning config.toml's update gave, if any.
    Written(Option<String>),
}

/// Write the session's routing overrides, and only those, to config.toml and
/// clear them from the session.
async fn save(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<Saved> {
    let mut snapshot = state.overrides().clone();
    let others: Vec<String> = snapshot
        .iter()
        .map(|(key, _)| key)
        .filter(|key| !ROUTING_KEYS.contains(&key.as_str()))
        .collect();
    for key in &others {
        snapshot.reset_key(key)?;
    }
    if snapshot.is_empty() {
        return Ok(Saved::Nothing);
    }
    let warning = state.save_to_config(agent, store, snapshot).await?;
    Ok(Saved::Written(warning))
}

/// The routing keys the session set for itself.
fn session_keys(state: &session::Session) -> Vec<String> {
    state
        .overrides()
        .iter()
        .map(|(key, _)| key)
        .filter(|key| ROUTING_KEYS.contains(&key.as_str()))
        .collect()
}

/// The role table, as the router sees the session's roles.
fn print_table(state: &session::Session) {
    let table = state.router.role_table();
    let session = session_keys(state);
    let origin = |key: &str| {
        if session.iter().any(|set| set == key) {
            " [session]"
        } else {
            ""
        }
    };
    println!("\n  Role routing for '{}'", ui::safe(&state.profile_name));
    for row in &table.rows {
        println!(
            "{}",
            row_line(row, origin(&format!("routing.{}", row.role)))
        );
        if let Some(reason) = &row.refusal {
            println!("    {:<12} refused: {}", "", ui::safe(reason));
        } else if let Some(resolved) = &row.resolved
            && let Some(summary) = model_settings_for(state, &resolved.profile, &resolved.model)
                .and_then(|s| model_settings::summarize(&s))
        {
            println!("    {:<12} tuned: {}", "", ui::safe(&summary));
        }
    }
    println!(
        "    {:<12} {}{}",
        "stall",
        if table.escalate_on_stall { "on" } else { "off" },
        origin("routing.escalate_on_stall")
    );
    println!(
        "    {:<12} {}{}",
        "cycles",
        table.max_review_cycles,
        origin("routing.max_review_cycles")
    );
    if let Some(note) = plan_mode_note(state) {
        println!("\n  {note}");
    }
    println!();
}

/// While plan mode is active, remind the user right below the routing table
/// what model is currently running and whether the next turn or only `/plan on`
/// will switch to `routing.planner`. Queries the router directly so `/model`
/// and `/escalate` choices made inside plan mode never promise a next-turn
/// switch the router will not make.
fn plan_mode_note(state: &session::Session) -> Option<String> {
    if !state.router.plan_mode() {
        return None;
    }
    let active = format!(
        "{} · {}",
        ui::safe(state.router.active_profile_name()),
        ui::safe(state.router.active_model()),
    );
    let next_turn_to_planner = state
        .router
        .propose_round(builder_app::agent::RoundSignal::default())
        .ok()
        .and_then(|proposal| proposal.transition().cloned())
        .filter(|transition| transition.to_phase == builder_app::agent::MacroPhase::Plan);
    if let Some(transition) = next_turn_to_planner {
        return Some(format!(
            "Plan mode is ON (active: {active}) — next turn or `/plan on` will switch to planner ({} · {}).",
            ui::safe(&transition.to_profile),
            ui::safe(&transition.to_model),
        ));
    }
    let manual_to_planner = state
        .router
        .propose_plan_mode(true)
        .ok()
        .and_then(|proposal| proposal.transition().cloned());
    if let Some(transition) = manual_to_planner {
        return Some(format!(
            "Plan mode is ON (active: {active}) — run `/plan on` to switch to planner ({} · {}).",
            ui::safe(&transition.to_profile),
            ui::safe(&transition.to_model),
        ));
    }
    Some(format!(
        "Plan mode is ON (active: {active}; use `/plan off` or `/plan execute` to leave plan mode).",
    ))
}

/// The table line of one role, with `marker` after its target (or after
/// `(unset)`, since an unset role can be the session's own change too).
fn row_line(row: &RoleRow, marker: &str) -> String {
    let Some(target) = &row.target else {
        return format!("    {:<12} (unset){marker}", row.role);
    };
    match &row.resolved {
        Some(resolved) => format!(
            "    {:<12} {}{marker} -> {} · {} @ {}",
            row.role,
            ui::safe(target),
            ui::safe(&resolved.profile),
            ui::safe(&resolved.model),
            ui::safe(&resolved.base_url)
        ),
        None => format!(
            "    {:<12} {}{marker} -> unresolved",
            row.role,
            ui::safe(target)
        ),
    }
}

/// The routing screen's view of the session, from the router's own table.
fn view_of(state: &session::Session) -> RoutingView {
    let table = state.router.role_table();
    let session = session_keys(state);
    let set = |key: &str| session.iter().any(|k| k == key);
    RoutingView {
        profile: state.profile_name.clone(),
        roles: table
            .rows
            .into_iter()
            .map(|row| {
                let settings = runs_on(&row, state)
                    .and_then(|(profile, model)| model_settings_for(state, &profile, &model));
                let tuned_count = settings.as_ref().map_or(0, |s| s.set_keys().len());
                let tuned = settings.as_ref().and_then(model_settings::summarize);
                RoleLine {
                    session: set(&format!("routing.{}", row.role)),
                    role: row.role.to_owned(),
                    target: row.target,
                    resolved: row.resolved.map(|resolved| Resolved {
                        profile: resolved.profile,
                        model: resolved.model,
                        base_url: resolved.base_url,
                    }),
                    refusal: row.refusal,
                    tuned_count,
                    tuned,
                }
            })
            .collect(),
        stall: table.escalate_on_stall,
        stall_session: set("routing.escalate_on_stall"),
        cycles: table.max_review_cycles,
        cycles_session: set("routing.max_review_cycles"),
        session_changes: session.len(),
    }
}

fn model_settings_for(
    state: &session::Session,
    profile_name: &str,
    model: &str,
) -> Option<ModelSettings> {
    let profile = if profile_name == state.profile_name {
        state.stack.base()
    } else {
        state.config.profiles.get(profile_name)?
    };
    profile.models.get(model).cloned()
}

/// What the screen's footer says after a command, and whether it alerts.
type Report = (String, bool);

fn said(note: impl Into<String>) -> Report {
    (note.into(), false)
}

/// The routing screen: every role on one screen, changed in place until the
/// user leaves it, then the table printed where the conversation goes on.
async fn edit(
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
    let catalog = match &mut models.home {
        Some(listed) => listed,
        None => {
            menu.busy(
                &view_of(state),
                &format!("Asking '{}' which models it serves…", state.profile_name),
            )?;
            // The menu lists the session's own profile, whichever profile a
            // role has the agent on, and credits what it finds to that profile.
            models.home.insert(if state.router.is_away_from_home() {
                Endpoint::new(state.home_profile()?)?
                    .discover_models()
                    .await?
            } else {
                agent.provider.discover_models().await?
            })
        }
    };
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

/// The profile and model a role runs on: its target's, or, for a role that is
/// unset, the model of the profile whose roles these are. `None` when its
/// target does not resolve, and for an unset reviewer, which nothing runs on.
fn runs_on(row: &RoleRow, state: &session::Session) -> Option<(String, String)> {
    match (&row.target, &row.resolved) {
        (_, Some(resolved)) => Some((resolved.profile.clone(), resolved.model.clone())),
        (None, None) if row.role != "reviewer" => Some((
            state.router.home_profile_name().to_owned(),
            state.router.home_model().to_owned(),
        )),
        _ => None,
    }
}

/// The profile and model whose settings `/routing tune [role]` edits: the ones
/// the role runs on ([`runs_on`]), or without a role the session's own.
fn resolve_tune_target(role: Option<&str>, state: &session::Session) -> Result<(String, String)> {
    let Some(role) = role else {
        return Ok((state.profile_name.clone(), state.session_model().to_owned()));
    };
    let table = state.router.role_table();
    let row = table
        .rows
        .iter()
        .find(|row| row.role.eq_ignore_ascii_case(role))
        .with_context(|| format!("Unknown role '{role}'"))?;
    runs_on(row, state).with_context(|| match &row.target {
        Some(target) => format!(
            "{}'s target '{target}' does not resolve; choose a model first.",
            role_label(row.role)
        ),
        None => format!("{} is unset; choose a model first.", role_label(row.role)),
    })
}

/// Open the interactive per-model settings editor from inside `/routing` and
/// persist any saved change to `config.toml` immediately.
async fn tune_role(
    role: &str,
    agent: &mut Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<Report> {
    let (profile_name, model) = resolve_tune_target(Some(role), state)?;
    run_tune_editor(&profile_name, &model, agent, state).await
}

/// Handle `/routing tune [role]` directly from chat.
async fn tune_standalone(
    role: Option<&str>,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<()> {
    let (profile_name, model) = resolve_tune_target(role, state)?;
    if plain || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        let current = model_settings_for(state, &profile_name, &model).unwrap_or_default();
        match model_settings::summarize(&current) {
            Some(summary) => println!(
                "\n  Model settings for '{}' on '{}': {}\n",
                ui::safe(&model),
                ui::safe(&profile_name),
                ui::safe(&summary)
            ),
            None => println!(
                "\n  Model '{}' on '{}' inherits all profile defaults (open `/routing` in an interactive terminal to tune).\n",
                ui::safe(&model),
                ui::safe(&profile_name)
            ),
        }
        return Ok(());
    }
    let (note, alert) = run_tune_editor(&profile_name, &model, agent, state).await?;
    if alert {
        println!("\n  Warning: {}\n", ui::safe(&note));
    } else {
        println!("\n  {}\n", ui::safe(&note));
    }
    print_table(state);
    Ok(())
}

/// Edit the settings of `model` on `profile_name` until they are saved or the
/// edit is cancelled. A save that is refused says why in the editor, with the
/// edit still there.
async fn run_tune_editor(
    profile_name: &str,
    model: &str,
    agent: &mut Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<Report> {
    state.reload_config()?;
    let base = if profile_name == state.profile_name {
        state.stack.base().clone()
    } else {
        let profile = state.config.profiles.get(profile_name).cloned();
        profile.with_context(|| format!("Profile '{profile_name}' not found in config.toml"))?
    };
    let current = base.models.get(model).cloned().unwrap_or_default();
    let mut editor = ModelSettingsMenu::new(profile_name, model, &base, current);
    let _screen = Screen::enter()?;
    loop {
        let EditOutcome::Save(next) = editor.run()? else {
            return Ok(said(format!("Settings for '{model}' unchanged.")));
        };
        match state
            .save_model_settings(profile_name, model, next.clone(), agent)
            .await
        {
            Ok(warning) => return Ok(tuned(profile_name, model, &next, warning, state)),
            Err(error) => editor.refuse(format!("{error:#}")),
        }
    }
}

/// The report for settings saved for `model` on `profile_name`. It alerts when
/// config.toml may not have reached the disk, and when the session sets some
/// of them itself, which then still win.
fn tuned(
    profile_name: &str,
    model: &str,
    saved: &ModelSettings,
    warning: Option<String>,
    state: &session::Session,
) -> Report {
    let mut note = match model_settings::summarize(saved) {
        Some(summary) => format!("Saved settings for '{model}' on '{profile_name}': {summary}."),
        None => format!(
            "Cleared tuned settings for '{model}' on '{profile_name}' (now inherits profile)."
        ),
    };
    let mut kept = saved.set_keys();
    kept.retain(|key| profile_name == state.profile_name && state.overrides().get(key).is_some());
    if !kept.is_empty() {
        note.push_str(&format!(
            " This session sets {} itself, and that still wins here.",
            kept.join(", ")
        ));
    }
    let alert = warning.is_some() || !kept.is_empty();
    if let Some(warning) = warning {
        note = format!("{note} {warning}");
    }
    (note, alert)
}

/// The report for `role` set to `target`. A target the router refuses is
/// still set, as `/set` would leave it, so the report alerts with the
/// router's reason rather than reading as done.
fn chosen(role: &str, target: &str, state: &session::Session) -> Report {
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

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::agent::ApprovalMode;
    use builder_config::{Config, Profile, ProfileOverrides};
    use builder_core::domain::session::SessionRepository;
    use std::collections::BTreeMap;

    struct Fixture {
        agent: Agent<Endpoint>,
        store: Store,
        state: session::Session,
        home: tempfile::TempDir,
        _workspace: tempfile::TempDir,
    }

    fn fixture() -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let local = Profile {
            model: "local-model".into(),
            ..Profile::default()
        };
        let cloud = Profile {
            model: "cloud-model".into(),
            base_url: "https://cloud.example/v1".into(),
            ..Profile::default()
        };
        let config = Config {
            default_profile: "local".into(),
            profiles: BTreeMap::from([("local".into(), local.clone()), ("cloud".into(), cloud)]),
            ..Config::default()
        };
        config.save(home.path()).unwrap();
        let state = crate::interactive::session_for_tests(
            home.path(),
            config,
            "local",
            ProfileOverrides::default(),
        );
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("t", "local", workspace.path(), "sys").unwrap();
        let agent = Agent::new(
            Endpoint::new(local.clone()).unwrap(),
            local,
            builder_tools::Workspace::unenforced(workspace.path()).unwrap(),
            session,
            ApprovalMode::ReadOnly,
            None,
        );
        Fixture {
            agent,
            store,
            state,
            home,
            _workspace: workspace,
        }
    }

    async fn run(f: &mut Fixture, args: &str) -> Result<()> {
        handle_routing_command(args, true, &mut f.agent, &mut f.store, &mut f.state).await
    }

    fn row(f: &Fixture, role: &str) -> RoleRow {
        let table = f.state.router.role_table();
        table.rows.into_iter().find(|r| r.role == role).unwrap()
    }

    #[tokio::test]
    async fn a_role_is_set_unset_and_reset_through_the_session_overrides() {
        let mut f = fixture();
        run(&mut f, "reviewer cloud/").await.unwrap();
        let reviewer = row(&f, "reviewer");
        assert_eq!(reviewer.target.as_deref(), Some("cloud/"));
        assert_eq!(reviewer.resolved.unwrap().model, "cloud-model");
        assert!(
            f.state
                .overrides()
                .iter()
                .any(|(k, _)| k == "routing.reviewer")
        );
        // The agent's own profile carries the role the router now reads.
        assert!(f.agent.profile.routing.reviewer.is_some());

        run(&mut f, "stall on").await.unwrap();
        assert!(f.state.router.role_table().escalate_on_stall);
        run(&mut f, "reviewer unset").await.unwrap();
        assert!(row(&f, "reviewer").target.is_none());

        run(&mut f, "planner cloud/big").await.unwrap();
        assert_eq!(row(&f, "planner").resolved.unwrap().model, "big");
        run(&mut f, "reset").await.unwrap();
        assert!(row(&f, "planner").target.is_none());
        assert!(!f.state.router.role_table().escalate_on_stall);
        assert!(f.state.overrides().is_empty());

        assert!(run(&mut f, "boss cloud/").await.is_err());
        // A target the router cannot use is shown with its reason, as `/set`
        // would leave it, and never proposed.
        run(&mut f, "planner ghost/").await.unwrap();
        assert!(row(&f, "planner").refusal.unwrap().contains("ghost"));
    }

    #[tokio::test]
    async fn save_writes_only_the_routing_keys_and_clears_only_those() {
        let mut f = fixture();
        let before = serde_json::to_value(&f.state.config.profiles["local"]).unwrap();
        let mut other = f.state.overrides().clone();
        other
            .apply_assignments(&["temperature=0.3".to_owned()])
            .unwrap();
        f.state
            .apply_override_candidate(other, &mut f.agent, &mut f.store)
            .await
            .unwrap();
        run(&mut f, "reviewer cloud/").await.unwrap();
        run(&mut f, "stall on").await.unwrap();
        run(&mut f, "save").await.unwrap();

        let stored = Config::load(f.home.path()).unwrap().profiles["local"].clone();
        assert_eq!(
            stored.routing.reviewer.as_ref().map(ToString::to_string),
            Some("cloud/".to_owned())
        );
        assert!(stored.routing.escalate_on_stall);
        let mut rest = stored;
        rest.routing = builder_config::RoleRouting::default();
        assert_eq!(serde_json::to_value(&rest).unwrap(), before);
        let left: Vec<String> = f.state.overrides().iter().map(|(k, _)| k).collect();
        assert_eq!(left, ["completion.temperature"]);
        assert_eq!(row(&f, "reviewer").target.as_deref(), Some("cloud/"));
    }

    #[tokio::test]
    async fn a_change_while_routed_to_another_profile_keeps_the_agent_on_it() {
        let mut f = fixture();
        run(&mut f, "reviewer cloud/").await.unwrap();
        let proposal = f.state.router.propose_escalation(None).unwrap();
        let transition = proposal.transition().unwrap().clone();
        f.state.router.commit(proposal).unwrap();
        f.agent.apply_transition(&transition).await.unwrap();
        assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
        run(&mut f, "stall on").await.unwrap();
        // Never the home endpoint carrying the cloud model's name.
        assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
        assert_eq!(f.agent.profile.model, "cloud-model");
        assert_eq!(f.state.router.active_profile_name(), "cloud");
        assert!(f.state.router.routing().escalate_on_stall);
    }

    #[tokio::test]
    async fn routing_small_moves_the_agents_utility_calls() {
        let mut f = fixture();
        assert_eq!(f.agent.utility_profile().model, "local-model");
        run(&mut f, "small cloud/").await.unwrap();
        assert_eq!(f.agent.utility_profile().model, "cloud-model");
        run(&mut f, "small unset").await.unwrap();
        assert_eq!(f.agent.utility_profile().model, "local-model");
        run(&mut f, "small cloud/").await.unwrap();
        run(&mut f, "reset").await.unwrap();
        assert_eq!(f.agent.utility_profile().model, "local-model");
    }

    #[tokio::test]
    async fn the_screen_shows_the_routers_table_and_counts_only_routing_changes() {
        let mut f = fixture();
        set(&mut f, "temperature=0.3").await;
        run(&mut f, "reviewer cloud/").await.unwrap();
        run(&mut f, "planner ghost/").await.unwrap();
        run(&mut f, "stall on").await.unwrap();
        let view = view_of(&f.state);
        let line = |role: &str| view.roles.iter().find(|line| line.role == role).unwrap();

        assert_eq!(view.profile, "local");
        // Three routing values; the temperature is not the screen's to save.
        assert_eq!(view.session_changes, 3);
        assert!(view.stall && view.stall_session);
        assert!(!view.cycles_session);
        let reviewer = line("reviewer");
        assert!(reviewer.session && reviewer.refusal.is_none());
        assert_eq!(reviewer.target.as_deref(), Some("cloud/"));
        assert_eq!(reviewer.resolved.as_ref().unwrap().model, "cloud-model");
        assert!(line("planner").refusal.as_ref().unwrap().contains("ghost"));
        let implementer = line("implementer");
        assert!(implementer.target.is_none() && !implementer.session);
    }

    #[tokio::test]
    async fn a_chosen_target_the_router_refuses_is_reported_as_an_alert() {
        let mut f = fixture();
        run(&mut f, "planner ghost/").await.unwrap();
        let (note, alert) = chosen("planner", "ghost/", &f.state);
        assert!(alert, "{note}");
        assert!(note.starts_with("Planner → ghost/") && note.contains("ghost"));
        run(&mut f, "reviewer cloud/").await.unwrap();
        assert_eq!(
            chosen("reviewer", "cloud/", &f.state),
            ("Reviewer → cloud/.".to_owned(), false)
        );
    }

    /// The fixture's session routed to its reviewer, `cloud`.
    async fn routed_to_cloud() -> Fixture {
        let mut f = fixture();
        run(&mut f, "reviewer cloud/").await.unwrap();
        let proposal = f.state.router.propose_escalation(None).unwrap();
        let transition = proposal.transition().unwrap().clone();
        f.state.router.commit(proposal).unwrap();
        f.agent.apply_transition(&transition).await.unwrap();
        assert!(f.state.router.is_away_from_home());
        f
    }

    /// The model and sampling temperature the session's own profile would run
    /// on returning to it.
    fn returning_home(f: &Fixture) -> (String, Option<f64>) {
        let proposal = f.state.router.propose_plan_mode(false).unwrap();
        let target = &proposal.transition().unwrap().target_profile;
        (target.model.clone(), target.completion.temperature)
    }

    async fn set(f: &mut Fixture, text: &str) {
        super::super::overrides::handle_set_command(text, &mut f.agent, &mut f.store, &mut f.state)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn settings_changed_while_routed_away_apply_where_the_session_returns() {
        let mut f = routed_to_cloud().await;
        set(&mut f, "temperature=0.3").await;
        // The agent stays on the profile a role put it on.
        assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
        assert_eq!(f.agent.profile.completion.temperature, None);
        // The session's own profile has the setting, and its own model.
        assert_eq!(returning_home(&f), ("local-model".to_owned(), Some(0.3)));
    }

    #[tokio::test]
    async fn save_while_routed_away_keeps_the_agent_on_its_profile_and_the_setting() {
        let mut f = routed_to_cloud().await;
        set(&mut f, "temperature=0.3").await;
        set(&mut f, "save").await;
        assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
        assert_eq!(f.agent.profile.model, "cloud-model");
        let stored = Config::load(f.home.path()).unwrap().profiles["local"].clone();
        assert_eq!(stored.completion.temperature, Some(0.3));
        assert!(f.state.overrides().is_empty());
        assert_eq!(returning_home(&f), ("local-model".to_owned(), Some(0.3)));
    }

    /// The fixture's session after `/escalate` to its reviewer, `cloud`, which
    /// the session follows: `cloud` is its own profile now, and the roles are
    /// still those of `local`, the profile it came from.
    async fn escalated_to_cloud() -> Fixture {
        let mut f = fixture();
        run(&mut f, "planner cloud/big").await.unwrap();
        run(&mut f, "reviewer cloud/").await.unwrap();
        run(&mut f, "save").await.unwrap();
        escalate(&mut f).await;
        assert_eq!(f.state.profile_name, "cloud");
        assert!(f.state.router.is_away_from_home());
        f
    }

    async fn escalate(f: &mut Fixture) {
        super::super::session_commands::handle_escalate_command(
            "",
            &mut f.agent,
            &mut f.store,
            &mut f.state,
        )
        .await
        .unwrap();
    }

    /// The profile, model and server the session goes back to.
    fn way_home(f: &Fixture) -> (String, String, String) {
        let proposal = f.state.router.propose_plan_mode(false).unwrap();
        let transition = proposal.transition().unwrap();
        let target = &transition.target_profile;
        (
            transition.to_profile.clone(),
            target.model.clone(),
            target.base_url.clone(),
        )
    }

    fn targets(f: &Fixture) -> [Option<String>; 2] {
        ["planner", "reviewer"].map(|role| row(f, role).target)
    }

    #[tokio::test]
    async fn a_setting_changed_after_escalating_is_the_reviewers_and_leaves_the_way_home() {
        let mut f = escalated_to_cloud().await;
        let (roles, home) = (targets(&f), way_home(&f));
        assert_eq!(home.0, "local");
        assert_eq!(home.1, "local-model");

        set(&mut f, "temperature=0.3").await;
        // The setting is on the model that answers, not kept for later.
        assert_eq!(f.agent.profile.model, "cloud-model");
        assert_eq!(f.agent.profile.base_url, "https://cloud.example/v1");
        assert_eq!(f.agent.profile.completion.temperature, Some(0.3));
        assert_eq!(f.state.session_model(), "cloud-model");
        // The roles, and the server the session returns to, are untouched.
        assert_eq!(targets(&f), roles);
        assert_eq!(way_home(&f), home);

        // Saving it writes the reviewer's profile, and moves nothing either.
        set(&mut f, "save").await;
        let stored = Config::load(f.home.path()).unwrap();
        assert_eq!(stored.profiles["cloud"].completion.temperature, Some(0.3));
        assert_eq!(stored.profiles["local"].completion.temperature, None);
        assert_eq!(targets(&f), roles);
    }

    #[tokio::test]
    async fn a_role_changed_after_escalating_leaves_the_others() {
        let mut f = escalated_to_cloud().await;
        let target = |name: &str| Some(name.to_owned());
        run(&mut f, "planner local-planner").await.unwrap();
        assert_eq!(targets(&f), [target("local-planner"), target("cloud/")]);
        // A bare model is one on the profile the roles belong to.
        assert_eq!(row(&f, "planner").resolved.unwrap().profile, "local");
        run(&mut f, "reviewer unset").await.unwrap();
        assert_eq!(targets(&f), [target("local-planner"), None]);
        // Reset is back to what config.toml says for that profile.
        run(&mut f, "reset").await.unwrap();
        assert_eq!(targets(&f), [target("cloud/big"), target("cloud/")]);
    }

    #[tokio::test]
    async fn a_session_override_is_marked_on_an_unset_role_too() {
        let mut f = fixture();
        run(&mut f, "planner unset").await.unwrap();
        let session: Vec<String> = f.state.overrides().iter().map(|(key, _)| key).collect();
        assert_eq!(session, ["routing.planner"]);
        let line = row_line(&row(&f, "planner"), " [session]");
        assert!(line.ends_with("(unset) [session]"), "{line}");
    }

    #[tokio::test]
    async fn the_menu_credits_the_session_profile_whichever_profile_the_agent_is_on() {
        let mut f = routed_to_cloud().await;
        set(&mut f, "temperature=0.3").await;
        let home = f.state.home_profile().unwrap();
        assert_eq!(home.model, "local-model");
        assert_eq!(home.base_url, f.state.stack.base().base_url);
        assert_eq!(home.completion.temperature, Some(0.3));
        assert_eq!(f.state.session_model(), "local-model");
        assert_eq!(f.agent.profile.model, "cloud-model");
    }

    #[tokio::test]
    async fn save_removes_an_unset_role_from_config_toml_and_keeps_later_edits() {
        let mut f = fixture();
        run(&mut f, "planner cloud/").await.unwrap();
        run(&mut f, "save").await.unwrap();
        assert!(
            Config::load(f.home.path()).unwrap().profiles["local"]
                .routing
                .planner
                .is_some()
        );
        run(&mut f, "planner unset").await.unwrap();
        run(&mut f, "reviewer cloud/").await.unwrap();
        // config.toml is edited after the session started.
        let mut config = Config::load(f.home.path()).unwrap();
        config.profiles.get_mut("cloud").unwrap().model = "cloud-2".into();
        config.save(f.home.path()).unwrap();
        run(&mut f, "save").await.unwrap();
        let stored = Config::load(f.home.path()).unwrap();
        assert!(stored.profiles["local"].routing.planner.is_none());
        assert!(stored.profiles["local"].routing.reviewer.is_some());
        assert_eq!(stored.profiles["cloud"].model, "cloud-2");
    }

    /// The `/routing` help row must stay in step with the handler: every form
    /// the row documents runs through the real handler, and a role outside the
    /// handler's grammar is refused rather than silently accepted.
    #[tokio::test]
    async fn the_help_row_documents_every_form_the_handler_accepts() {
        let row = builder::presentation::command_table::COMMANDS
            .iter()
            .find(|command| command.name == "/routing")
            .expect("the /routing row is in the command table");
        let terms: Vec<&str> = row.options.iter().map(|option| option.term).collect();
        // Every role and form the handler's grammar accepts is documented in the row.
        for documented in [
            "planner <target|unset>",
            "implementer <target|unset>",
            "reviewer <target|unset>",
            "small <target|unset>",
            "stall on|off",
            "cycles N",
            "reset",
            "save",
        ] {
            assert!(
                terms.contains(&documented),
                "/routing help omits {documented:?}"
            );
        }
        let mut f = fixture();
        // Every documented form runs through the real handler.
        for args in [
            "",
            "planner cloud/",
            "planner unset",
            "stall on",
            "stall off",
            "cycles 3",
            "reset",
            "save",
        ] {
            run(&mut f, args)
                .await
                .unwrap_or_else(|error| panic!("`/routing {args}` was rejected: {error}"));
        }
        // A role outside the handler's grammar is refused.
        assert!(run(&mut f, "nonsense cloud/").await.is_err());
    }

    #[tokio::test]
    async fn plan_mode_note_reports_pending_planner_switch_while_in_plan_mode() {
        let mut f = fixture();
        assert!(plan_mode_note(&f.state).is_none());

        // Enter plan mode before routing.planner is set (stays on local-model).
        let proposal = f.state.router.propose_plan_mode(true).unwrap();
        f.state.router.commit(proposal).unwrap();
        let note = plan_mode_note(&f.state).expect("note when plan mode is ON");
        assert!(note.contains("Plan mode is ON"), "{note}");
        assert!(note.contains("local-model"), "{note}");
        assert!(note.contains("/plan off"), "{note}");
        assert!(!note.contains("next turn"), "{note}");

        // Configure routing.planner while still in plan mode on local-model:
        // the router WILL switch on the next turn.
        run(&mut f, "planner planner-model").await.unwrap();
        assert!(
            f.state
                .router
                .propose_round(builder_app::agent::RoundSignal::default())
                .unwrap()
                .transition()
                .is_some()
        );
        let note = plan_mode_note(&f.state).expect("pending switch note");
        assert!(note.contains("Plan mode is ON"), "{note}");
        assert!(note.contains("local-model"), "{note}");
        assert!(note.contains("planner-model"), "{note}");
        assert!(note.contains("next turn or `/plan on`"), "{note}");

        // Picking another model with `/model` while in plan mode stands until
        // the phase changes: the next turn does NOT switch, so only `/plan on`
        // is offered.
        f.state.router.sync_external_model("custom-model".into());
        assert!(
            f.state
                .router
                .propose_round(builder_app::agent::RoundSignal::default())
                .unwrap()
                .transition()
                .is_none()
        );
        let note = plan_mode_note(&f.state).expect("manual switch note after /model");
        assert!(note.contains("custom-model"), "{note}");
        assert!(note.contains("planner-model"), "{note}");
        assert!(!note.contains("next turn"), "{note}");
        assert!(note.contains("run `/plan on`"), "{note}");

        // Escalating while in plan mode keeps plan mode ON and stays on the
        // reviewer: the next turn does NOT switch back to the planner, so only
        // `/plan on` is offered.
        let esc = f.state.router.propose_escalation(Some("cloud")).unwrap();
        f.state.router.commit(esc).unwrap();
        assert!(f.state.router.plan_mode());
        assert!(
            f.state
                .router
                .propose_round(builder_app::agent::RoundSignal::default())
                .unwrap()
                .transition()
                .is_none()
        );
        let note = plan_mode_note(&f.state).expect("manual switch note after /escalate");
        assert!(note.contains("cloud"), "{note}");
        assert!(note.contains("planner-model"), "{note}");
        assert!(!note.contains("next turn"), "{note}");
        assert!(note.contains("run `/plan on`"), "{note}");
    }

    #[tokio::test]
    async fn saving_and_clearing_per_model_settings_persists_and_surfaces_in_routing_view() {
        let mut f = fixture();
        run(&mut f, "reviewer nemochonk-ultra").await.unwrap();

        let (profile, model) = resolve_tune_target(Some("reviewer"), &f.state).unwrap();
        assert_eq!(profile, "local");
        assert_eq!(model, "nemochonk-ultra");

        // An unset role runs on the session's own model.
        let (unset_prof, unset_model) = resolve_tune_target(Some("planner"), &f.state).unwrap();
        assert_eq!(unset_prof, "local");
        assert_eq!(unset_model, "local-model");

        let mut tuned = ModelSettings {
            reasoning_effort: Some(builder_config::ReasoningEffort::High),
            reasoning_history: Some(builder_config::ReasoningHistory::Strip),
            reasoning_budget_tokens: Some(2560),
            ..ModelSettings::default()
        };
        tuned.completion.temperature = Some(1.0);
        tuned.completion.min_p = Some(0.005);

        f.state
            .save_model_settings("local", "nemochonk-ultra", tuned.clone(), &mut f.agent)
            .await
            .unwrap();

        let view = view_of(&f.state);
        let reviewer = view.roles.iter().find(|r| r.role == "reviewer").unwrap();
        assert_eq!(reviewer.tuned_count, 5);
        let summary = reviewer.tuned.as_deref().expect("tuned summary");
        assert!(summary.contains("history=strip"), "{summary}");
        assert!(summary.contains("budget=2560"), "{summary}");
        assert!(summary.contains("min_p=0.005"), "{summary}");

        // Persisted to disk cleanly.
        let on_disk = Config::load(&f.state.config_home).unwrap();
        assert_eq!(
            on_disk.profiles["local"].models.get("nemochonk-ultra"),
            Some(&tuned)
        );

        // Clearing removes the entry from config.toml completely.
        f.state
            .save_model_settings(
                "local",
                "nemochonk-ultra",
                ModelSettings::default(),
                &mut f.agent,
            )
            .await
            .unwrap();
        let cleared = Config::load(&f.state.config_home).unwrap();
        assert!(
            !cleared.profiles["local"]
                .models
                .contains_key("nemochonk-ultra")
        );
        let after = view_of(&f.state);
        let reviewer_after = after.roles.iter().find(|r| r.role == "reviewer").unwrap();
        assert_eq!(reviewer_after.tuned_count, 0);
        assert!(reviewer_after.tuned.is_none());
    }

    fn temperature(value: f64) -> ModelSettings {
        let mut settings = ModelSettings::default();
        settings.completion.temperature = Some(value);
        settings
    }

    async fn tune(f: &mut Fixture, target: (&str, &str), settings: ModelSettings) -> Result<()> {
        let (profile, model) = target;
        f.state
            .save_model_settings(profile, model, settings, &mut f.agent)
            .await
            .map(|_| ())
    }

    fn stored(f: &Fixture, (profile, model): (&str, &str)) -> Option<ModelSettings> {
        let config = Config::load(f.home.path()).unwrap();
        config.profiles[profile].models.get(model).cloned()
    }

    #[tokio::test]
    async fn a_role_is_tuned_by_any_spelling_of_its_name_and_only_where_something_runs() {
        let mut f = fixture();
        let unset = resolve_tune_target(Some("reviewer"), &f.state).unwrap_err();
        assert!(format!("{unset:#}").contains("Reviewer is unset"));
        run(&mut f, "reviewer cloud/").await.unwrap();
        let cloud = ("cloud".to_owned(), "cloud-model".to_owned());
        for name in ["reviewer", "Reviewer", "REVIEWER"] {
            assert_eq!(resolve_tune_target(Some(name), &f.state).unwrap(), cloud);
        }
        run(&mut f, "reviewer ghost/").await.unwrap();
        let ghost = resolve_tune_target(Some("reviewer"), &f.state).unwrap_err();
        assert!(format!("{ghost:#}").contains("does not resolve"));
    }

    #[tokio::test]
    async fn an_unset_role_shows_the_settings_of_the_model_it_runs_on() {
        let mut f = fixture();
        tune(&mut f, ("local", "local-model"), temperature(0.2))
            .await
            .unwrap();
        let tuned = view_of(&f.state).roles.into_iter().map(|r| r.tuned_count);
        // planner, implementer, reviewer (nothing runs on an unset one), small.
        assert_eq!(tuned.collect::<Vec<_>>(), [1, 1, 0, 1]);
    }

    #[tokio::test]
    async fn settings_the_session_could_not_run_on_are_not_written() {
        let mut f = fixture();
        let local = ("local", "local-model");
        set(&mut f, "context_tokens=60000").await;
        // They fit together, but not with the window the session set.
        let settings = ModelSettings {
            context_tokens: Some(200_000),
            max_output_tokens: Some(100_000),
            ..ModelSettings::default()
        };
        let error = tune(&mut f, local, settings).await.unwrap_err();
        assert!(format!("{error:#}").starts_with("Nothing was saved"));
        assert_eq!(stored(&f, local), None);
        // The session goes on as it was.
        set(&mut f, "temperature=0.3").await;
        assert_eq!(f.agent.profile.completion.temperature, Some(0.3));
    }

    #[tokio::test]
    async fn tuning_the_reviewer_after_escalating_applies_to_it_and_leaves_the_routing() {
        let mut f = escalated_to_cloud().await;
        let (roles, home) = (targets(&f), way_home(&f));
        assert_eq!(
            resolve_tune_target(None, &f.state).unwrap(),
            ("cloud".to_owned(), "cloud-model".to_owned())
        );
        tune(&mut f, ("cloud", "cloud-model"), temperature(0.2))
            .await
            .unwrap();
        assert_eq!(f.agent.profile.model, "cloud-model");
        assert_eq!(f.agent.profile.completion.temperature, Some(0.2));
        assert_eq!((targets(&f), way_home(&f)), (roles.clone(), home.clone()));

        // The implementer is unset, so it is the model the session returns to,
        // which takes its settings along.
        let (profile, model) = resolve_tune_target(Some("implementer"), &f.state).unwrap();
        assert_eq!((&*profile, &*model), ("local", "local-model"));
        tune(&mut f, (&profile, &model), temperature(0.4))
            .await
            .unwrap();
        assert_eq!((targets(&f), way_home(&f)), (roles, home));
        assert_eq!(returning_home(&f), ("local-model".to_owned(), Some(0.4)));
        assert_eq!(f.agent.profile.completion.temperature, Some(0.2));
    }

    #[tokio::test]
    async fn tuning_a_model_on_another_profile_reaches_the_utility_calls_on_it() {
        let mut f = fixture();
        run(&mut f, "small cloud/").await.unwrap();
        tune(&mut f, ("cloud", "cloud-model"), temperature(0.2))
            .await
            .unwrap();
        let small = f.agent.utility.as_ref().unwrap();
        assert_eq!(small.profile.model, "cloud-model");
        assert_eq!(small.profile.completion.temperature, Some(0.2));
        assert_eq!(f.agent.profile.model, "local-model");
    }

    #[tokio::test]
    async fn an_entry_changed_elsewhere_is_replaced_only_on_a_second_save() {
        let mut f = fixture();
        let cloud = ("cloud", "cloud-model");
        let mut other = Config::load(f.home.path()).unwrap();
        let profile = other.profiles.get_mut("cloud").unwrap();
        profile
            .models
            .insert("cloud-model".into(), temperature(0.9));
        other.save(f.home.path()).unwrap();

        let error = tune(&mut f, cloud, temperature(0.2)).await.unwrap_err();
        assert!(format!("{error:#}").contains("changed in config.toml"));
        assert_eq!(stored(&f, cloud), Some(temperature(0.9)));
        tune(&mut f, cloud, temperature(0.2)).await.unwrap();
        assert_eq!(stored(&f, cloud), Some(temperature(0.2)));
    }

    #[tokio::test]
    async fn the_report_names_what_the_session_sets_over_the_saved_settings() {
        let mut f = fixture();
        set(&mut f, "temperature=0.7").await;
        let settings = temperature(0.2);
        tune(&mut f, ("local", "local-model"), settings.clone())
            .await
            .unwrap();
        assert_eq!(f.agent.profile.completion.temperature, Some(0.7));
        let (note, alert) = tuned("local", "local-model", &settings, None, &f.state);
        assert!(
            alert && note.contains("sets completion.temperature itself"),
            "{note}"
        );
        let (note, alert) = tuned("cloud", "cloud-model", &settings, None, &f.state);
        assert!(!alert && note.ends_with("temp=0.2."), "{note}");
    }

    #[tokio::test]
    async fn a_model_routing_put_the_session_on_keeps_its_own_settings() {
        let mut f = fixture();
        tune(&mut f, ("local", "big"), temperature(0.2))
            .await
            .unwrap();
        run(&mut f, "reviewer big").await.unwrap();
        escalate(&mut f).await;
        // Another setting rebuilds the agent's profile from the session's.
        set(&mut f, "top_p=0.5").await;
        assert_eq!(f.agent.profile.model, "big");
        assert_eq!(f.agent.profile.completion.temperature, Some(0.2));
        assert_eq!(f.agent.profile.completion.top_p, Some(0.5));
    }

    #[tokio::test]
    async fn after_escalating_settings_are_checked_for_the_reviewers_model_only() {
        let mut f = escalated_to_cloud().await;
        let cloud = ("cloud", "cloud-model");
        let wide = ModelSettings {
            context_tokens: Some(400_000),
            ..ModelSettings::default()
        };
        tune(&mut f, cloud, wide.clone()).await.unwrap();
        // Fits the window of the reviewer's model, and not its profile's own.
        set(&mut f, "max_output_tokens=300000").await;
        let mut warmer = wide;
        warmer.completion.temperature = Some(0.2);
        tune(&mut f, cloud, warmer.clone()).await.unwrap();
        assert_eq!(stored(&f, cloud), Some(warmer));
        assert_eq!(f.agent.profile.max_output_tokens, 300_000);
        assert_eq!(f.agent.profile.completion.temperature, Some(0.2));
    }
}
