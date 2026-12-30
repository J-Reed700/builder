//! Interactive `/set` command handling and runtime settings panel rendering.

use super::args::split_args;
use crate::commands;
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_app::{agent::Agent, session};
use builder_config::{
    OverrideAction, ProfileOverrides, describe_override, describe_profile_setting, displayed_keys,
    supported_keys,
};
use builder_provider::Endpoint;
use builder_store::Store;

pub(in crate::interactive) async fn handle_set_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let args = split_args(arg_str)?;
    if args.is_empty() {
        print_effective_settings(agent, &state.profile_name, state.overrides()).await;
        return Ok(());
    }

    match args[0].to_ascii_lowercase().as_str() {
        "save" => handle_set_save(&args, agent, store, state).await,
        "reset" => handle_set_reset(&args, agent, store, state).await,
        "unset" => handle_set_unset(&args, agent, store, state).await,
        _ => handle_set_assignments(&args, agent, store, state).await,
    }
}

async fn handle_set_save(
    args: &[String],
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    ensure!(args.len() == 1, "Usage: /set save");
    let snapshot = state.overrides().clone();
    let warning = state.save_to_config(agent, store, snapshot).await?;
    commands::config::report_unflushed(warning);
    tui_println!(
        "Saved the session overrides for '{}' to config.toml and cleared them.",
        ui::safe(&state.profile_name)
    );
    Ok(())
}

async fn handle_set_reset(
    args: &[String],
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let mut candidate = state.overrides().clone();
    let summary = if args.len() == 1 {
        if candidate.is_empty() {
            tui_println!("No active runtime overrides to reset.");
            return Ok(());
        }
        candidate.clear();
        "all overrides".to_owned()
    } else {
        let mut reset_keys = Vec::new();
        for key in &args[1..] {
            if candidate.reset_key(key)? {
                reset_keys.push(key.clone());
            }
        }
        if reset_keys.is_empty() {
            tui_println!("No matching runtime overrides were active.");
            return Ok(());
        }
        reset_keys.join(", ")
    };
    state
        .apply_override_candidate(candidate, agent, store)
        .await?;
    tui_println!("Reset {summary} to config.toml defaults.");
    Ok(())
}

async fn handle_set_unset(
    args: &[String],
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    ensure!(args.len() >= 2, "Usage: /set unset <KEY> [KEY2 ...]");
    let mut candidate = state.overrides().clone();
    let mut affected = Vec::new();
    for key in &args[1..] {
        affected.extend(candidate.unset_field(key)?);
    }
    state
        .apply_override_candidate(candidate, agent, store)
        .await?;
    tui_println!(
        "Unset {} (server defaults now apply for this session).",
        ui::safe(&affected.join(", "))
    );
    Ok(())
}

async fn handle_set_assignments(
    args: &[String],
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let mut candidate = state.overrides().clone();
    candidate.apply_assignments(args)?;
    state
        .apply_override_candidate(candidate, agent, store)
        .await?;
    tui_println!(
        "\n  Updated runtime settings for '{}' ({} active override{}):",
        ui::safe(&state.profile_name),
        state.overrides().len(),
        if state.overrides().len() == 1 {
            ""
        } else {
            "s"
        }
    );
    for (key, action) in state.overrides().iter() {
        tui_println!("    {}", ui::safe(&describe_override(&key, &action)));
    }
    let window = agent.effective_context().await;
    tui_println!(
        "  Context: {} · max output: {}\n",
        ui::panel::count(window),
        ui::panel::count(agent.fitted_output(window))
    );
    Ok(())
}

fn override_tag(overrides: &ProfileOverrides, key: &str) -> &'static str {
    match overrides.get(key) {
        Some(OverrideAction::Set(_)) => " (override)",
        Some(OverrideAction::Unset) => " (unset override)",
        None => " (config.toml)",
    }
}

async fn print_effective_settings(
    agent: &Agent<Endpoint>,
    profile_name: &str,
    overrides: &ProfileOverrides,
) {
    let mut rows = vec![ui::panel::section("Profile")];
    let displayed = displayed_keys();
    let setting_rows = |keys: Vec<&str>| -> Vec<_> {
        keys.into_iter()
            .filter_map(|key| {
                let val = describe_profile_setting(&agent.profile, key)?;
                let tag = override_tag(overrides, key);
                Some(ui::panel::field(key, format!("{val}{tag}")))
            })
            .collect()
    };
    rows.extend(setting_rows(displayed.plain));
    rows.push(ui::panel::section("Routing (routing.*)"));
    rows.extend(setting_rows(displayed.routing));
    rows.push(ui::panel::section("Sampling (completion.*)"));
    rows.extend(setting_rows(displayed.sampling));
    let window = agent.effective_context().await;
    for note in agent.request_notes(window) {
        rows.push(ui::panel::field("not sent", ui::safe(&note)));
    }

    let mut extra_keys: std::collections::BTreeSet<String> =
        agent.profile.extra_body.keys().cloned().collect();
    for (key, _) in overrides.iter() {
        if let Some(sub) = key.strip_prefix("extra_body.") {
            extra_keys.insert(sub.to_owned());
        }
    }
    if !extra_keys.is_empty() {
        rows.push(ui::panel::section("Extra Body"));
        for sub in extra_keys {
            let full = format!("extra_body.{sub}");
            let val =
                describe_profile_setting(&agent.profile, &full).unwrap_or_else(|| "unset".into());
            let tag = override_tag(overrides, &full);
            rows.push(ui::panel::field(full, format!("{val}{tag}")));
        }
    }

    let pipeline_overrides: Vec<_> = overrides
        .iter()
        .filter(|(k, _)| k.starts_with("pipeline."))
        .collect();
    if !pipeline_overrides.is_empty() {
        rows.push(ui::panel::section("Pipeline Overrides"));
        for (key, _) in pipeline_overrides {
            if let Some(val) = describe_profile_setting(&agent.profile, &key) {
                rows.push(ui::panel::field(key.clone(), format!("{val} (override)")));
            }
        }
    }

    rows.push(ui::panel::section("Usage"));
    rows.push(ui::panel::note(
        "/set KEY=VALUE ... | /set unset KEY | /set reset [KEY] | /set save",
    ));
    let key_names: Vec<&str> = supported_keys().iter().map(|(k, _)| *k).collect();
    rows.push(ui::panel::note(format!("Keys: {}", key_names.join(", "))));

    tui_println!(
        "\n{}",
        ui::panel::render(
            "Runtime Settings",
            &format!("profile {}", ui::safe(profile_name)),
            &rows,
            ui::panel::width(),
        )
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::Config;
    use builder_core::domain::session::SessionRepository;

    #[test]
    fn displayed_keys_follow_the_override_catalog() {
        let builder_config::DisplayedKeys {
            plain,
            routing,
            sampling,
        } = displayed_keys();
        // Every catalog entry lands in exactly one list, in catalog order, so a
        // setting added to the catalog is shown without touching this file.
        let catalog: Vec<&str> = supported_keys().iter().map(|(key, _)| *key).collect();
        let position = |key: &str| catalog.iter().position(|k| *k == key).unwrap();
        for list in [&plain, &routing, &sampling] {
            assert!(list.windows(2).all(|w| position(w[0]) < position(w[1])));
        }
        assert_eq!(plain.first(), Some(&"model"));
        assert_eq!(plain.last(), Some(&"api_key_env"));
        assert_eq!(routing.first(), Some(&"routing.planner"));
        assert_eq!(routing.last(), Some(&"routing.max_review_cycles"));
        assert!(plain.iter().all(|key| !key.contains('.')));
        assert_eq!(sampling.first(), Some(&"completion.temperature"));
        assert_eq!(sampling.last(), Some(&"completion.stop"));
        assert_eq!(
            plain.len() + routing.len() + sampling.len() + 5,
            catalog.len(),
            "everything but the completion shortcut and the four open-ended patterns"
        );
    }

    /// The `/set` help row must stay in step with `handle_set_command`: every
    /// form the row documents runs through the real handler, and the forms it
    /// refuses name exactly what the row documents.
    #[tokio::test]
    async fn the_help_row_for_set_runs_through_the_real_handler() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("s", "local", home.path(), "system").unwrap();
        let mut state = crate::interactive::session_for_tests(
            home.path(),
            Config::default(),
            "local",
            ProfileOverrides::default(),
        );
        let base = state.stack.base().clone();
        let mut agent = Agent::new(
            Endpoint::new(base.clone()).unwrap(),
            base,
            builder_tools::Workspace::unenforced(home.path()).unwrap(),
            session,
            builder_app::agent::ApprovalMode::ReadOnly,
            None,
        );
        let row = builder::presentation::command_table::COMMANDS
            .iter()
            .find(|command| command.name == "/set")
            .expect("the /set row is in the command table");
        // The row documents each form by its leading word; `reset` and `unset`
        // carry their arguments in the term (`reset [KEY ...]`).
        let documents = |word: &str| {
            row.options
                .iter()
                .any(|option| option.term == word || option.term.starts_with(word))
        };
        for word in ["KEY=VALUE", "save", "reset", "unset"] {
            assert!(documents(word), "`/set` help omits {word:?}");
        }
        // The assignment the row documents lands as an override.
        handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
            .await
            .expect("`/set temperature=0.2` should run");
        assert!(state.overrides().get("temperature").is_some());
        // The refused forms name exactly what the row documents.
        for (bad_args, expected) in [
            ("save extra", "Usage: /set save"),
            ("unset", "Usage: /set unset <KEY> [KEY2 ...]"),
        ] {
            let error = handle_set_command(bad_args, &mut agent, &mut store, &mut state)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "`/set {bad_args}`: {error}"
            );
        }
        // `save` persists the override and clears it; a following bare `reset`
        // then finds nothing active and says so rather than failing.
        handle_set_command("save", &mut agent, &mut store, &mut state)
            .await
            .expect("`/set save` should run");
        assert!(state.overrides().get("temperature").is_none());
        handle_set_command("reset", &mut agent, &mut store, &mut state)
            .await
            .expect("`/set reset` with nothing active should run");
    }

    #[tokio::test]
    async fn set_subcommands_are_parsed_case_insensitively() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("s", "local", home.path(), "system").unwrap();
        let mut state = crate::interactive::session_for_tests(
            home.path(),
            Config::default(),
            "local",
            ProfileOverrides::default(),
        );
        let base = state.stack.base().clone();
        let mut agent = Agent::new(
            Endpoint::new(base.clone()).unwrap(),
            base,
            builder_tools::Workspace::unenforced(home.path()).unwrap(),
            session,
            builder_app::agent::ApprovalMode::ReadOnly,
            None,
        );

        handle_set_command("temperature=0.4", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(agent.profile.completion.temperature, Some(0.4));

        handle_set_command("UNSET temperature", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(agent.profile.completion.temperature, None);
        assert_eq!(
            state.overrides().get("temperature"),
            Some(OverrideAction::Unset)
        );

        handle_set_command("Reset temperature", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert!(state.overrides().is_empty());

        handle_set_command("temperature=0.3", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        handle_set_command("SAVE", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert!(state.overrides().is_empty());
        assert_eq!(state.stack.base().completion.temperature, Some(0.3));
    }
}
