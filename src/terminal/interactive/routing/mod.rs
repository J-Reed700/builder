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
    screen::edit,
    tune::tune_standalone,
    view::print_table,
};
use super::{TerminalSession, overrides::split_args};
use anyhow::{Result, bail, ensure};
use builder::terminal::ui;
use builder_app::{agent::Agent, session};
use builder_config::ROUTING_ROLES;
use builder_provider::Endpoint;
use builder_store::Store;
use std::io::{self, IsTerminal};

const USAGE: &str = "Usage: /routing [<role> <target>|<role> unset|tune [role]|stall on|off|cycles <1-10>|reset|save] (roles: planner, implementer, reviewer, small)";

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
