//! `/profile` and `/connect`: listing profiles, switching profile or model
//! mid-session, and adding a preset as a profile.

use crate::commands;
use crate::interactive::{TerminalSession, overrides::split_args};
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_app::{agent::Agent, session};
use builder_provider::Endpoint;
use builder_store::Store;

/// Handle `/profile [name]`: list profiles or switch active profile mid-session
/// without losing conversation history, session ID, or working reads. A switch
/// to another endpoint ends the session's overrides and approvals
/// ([`builder_app::agent::changes_trust_boundary`]); naming the profile the session is on reloads
/// it from `config.toml` and keeps them.
pub(in crate::interactive) async fn handle_profile_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let args = split_args(arg_str)?;
    state.refresh_config_from_disk();
    if args.is_empty() {
        print_profile_list(state, agent);
        return Ok(());
    }
    ensure!(args.len() == 1, "Usage: /profile [name]");
    switch_profile_and_model(state, agent, store, &args[0], None).await
}

/// [`session::Session::switch_profile_and_model`], then what the terminal
/// shows of it: the flags that stopped applying, and the profile the session
/// now runs. What `/profile` and a `/model` choice of another profile both do.
pub(in crate::interactive) async fn switch_profile_and_model(
    state: &mut session::Session,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    name: &str,
    model: Option<&str>,
) -> Result<()> {
    let previous_name = state.profile_name.clone();
    let moved = state
        .switch_profile_and_model(agent, store, name, model)
        .await;
    state.tell();
    moved?;
    let fit = agent.context_fit().await;

    let window = agent.effective_context().await;
    let output = agent.fitted_output(window);
    let api_label = agent.profile.api.as_str();
    let fitted_note = if fit.is_some_and(|fit| fit.lowered()) {
        " (server-fitted)"
    } else {
        ""
    };
    let summary = format!(
        "{api_label} · {} · {} ctx{fitted_note} · {} max output",
        ui::safe(&agent.profile.model),
        ui::panel::count(window),
        ui::panel::count(output),
    );
    if previous_name == state.profile_name {
        tui_println!(
            "\n  Profile: {} ({summary}) · conversation preserved\n",
            ui::safe(&state.profile_name)
        );
    } else {
        tui_println!(
            "\n  Switched profile: {} → {} ({summary}) · conversation preserved\n",
            ui::safe(&previous_name),
            ui::safe(&state.profile_name)
        );
    }
    Ok(())
}

fn print_profile_list(state: &session::Session, agent: &Agent<Endpoint>) {
    tui_println!();
    for (name, profile) in &state.config.profiles {
        let mut badges = Vec::new();
        if name == &state.profile_name {
            badges.push("active");
        }
        if name == &state.config.default_profile {
            badges.push("default");
        }
        if !profile.supports_chat() {
            badges.push("non-chat");
        }
        let marker = if name == &state.profile_name {
            "*"
        } else {
            " "
        };
        let badge_text = if badges.is_empty() {
            String::new()
        } else {
            format!(" [{}]", badges.join(", "))
        };
        let shown_model = if name == &state.profile_name {
            agent.profile.model.as_str()
        } else {
            profile.model.as_str()
        };
        tui_println!(
            "  {marker} {:<16} {} · {}{badge_text}",
            ui::safe(name),
            profile.api.as_str(),
            ui::safe(shown_model),
        );
    }
    tui_println!("\n  Usage: /profile <name>\n");
}

/// Handle `/connect [preset [name]]`: list the built-in presets, or add one
/// as a profile through the same function `buildog config connect` uses. It
/// does not switch to the new profile; `/profile` does.
pub(in crate::interactive) fn handle_connect_command(
    arg_str: &str,
    state: &mut session::Session,
) -> Result<()> {
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 2, "Usage: /connect [preset [name]]");
    let Some(preset) = args.first() else {
        commands::config::print_presets("/connect <preset> [name]");
        return Ok(());
    };
    let ((preset, name), warning) = state.config.update(&state.config_home, None, |latest| {
        latest.connect_preset(preset, args.get(1).map(String::as_str), false)
    })?;
    commands::config::report_unflushed(warning);
    state.refresh_config_from_disk();
    tui_println!(
        "\n  {}\n  Switch to it with /profile {}\n",
        commands::config::connect_report(preset, &name),
        ui::safe(&name)
    );
    Ok(())
}
