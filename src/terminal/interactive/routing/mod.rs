//! Interactive `/routing`: which model or profile each role runs on. A view
//! and a front end to the `routing.*` settings; every change goes through the
//! same override set and unset `/set routing.*` uses, so there is no second
//! write path, and the refusals shown are the router's own admission.
//!
//! With no arguments in a terminal it opens one screen over every role
//! ([`builder::terminal::input::routing`]) that stays open while the user
//! changes them; each change is applied as it is made and the screen is drawn
//! again from the router's table.
mod mutate;
mod screen;
#[cfg(test)]
mod tests;
mod tune;
mod view;

use self::{
    mutate::{Saved, apply, reset, save},
    screen::{choose_panel_standalone, edit},
    tune::tune_standalone,
    view::print_table,
};
use super::{TerminalSession, overrides::split_args, review::select};
use anyhow::{Result, bail, ensure};
use builder::terminal::{input::review_panel::PanelMember, ui};
use builder_app::{agent::Agent, session};
use builder_config::ROUTING_ROLES;
use builder_provider::Endpoint;
use builder_store::Store;
use std::io::{self, IsTerminal};

const USAGE: &str = "Usage: /routing [<role> <target>|<role> unset|panel [m1,m2,...|unset]|tune [role]|stall on|off|cycles <1-10>|reset|save] (roles: planner, implementer, reviewer, small)";

pub(super) fn key_of(role: &str) -> Result<String> {
    let role = role.to_ascii_lowercase();
    ensure!(
        ROUTING_ROLES.contains(&role.as_str()),
        "Unknown role '{role}' (roles: {})",
        ROUTING_ROLES.join(", ")
    );
    Ok(format!("routing.{role}"))
}

pub(in crate::interactive) async fn handle_routing_command(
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
                tui_println!("No routing overrides to reset.");
                return Ok(());
            }
            tui_println!("Reset the routing overrides to config.toml.");
            print_table(state);
            Ok(())
        }
        ["save"] => {
            match save(agent, store, state).await? {
                Saved::Nothing => tui_println!("No routing overrides to save."),
                Saved::Written(warning) => {
                    crate::commands::config::report_unflushed(warning);
                    tui_println!(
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
        ["panel" | "reviewers"] => {
            if !plain && io::stdin().is_terminal() && io::stdout().is_terminal() {
                choose_panel_standalone(agent, state).await?;
            }
            print_table(state);
            Ok(())
        }
        ["panel" | "reviewers", "unset" | "clear"] => {
            let warning = state.save_review_panel(Vec::new())?;
            crate::commands::config::report_unflushed(warning);
            tui_println!("Cleared review_panel in config.toml.");
            print_table(state);
            Ok(())
        }
        ["panel" | "reviewers", rest @ ..] if !rest.is_empty() => {
            let mut specs = Vec::new();
            for token in rest {
                for part in token.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        specs.push(trimmed.to_owned());
                    }
                }
            }
            let members = select::parse_member_specs(&specs, state)?;
            let _ = select::resolve_members(&members, state)?;
            let keys: Vec<String> = members.iter().map(PanelMember::key).collect();
            let warning = state.save_review_panel(keys)?;
            crate::commands::config::report_unflushed(warning);
            tui_println!(
                "Saved review_panel ({}) to config.toml.",
                ui::safe(&state.config.review_panel.join(" → "))
            );
            print_table(state);
            Ok(())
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
