//! Interactive `/model` command handling, catalog listing, and model switching.

use super::args::split_args;
use super::gate::{cancelled_by_key, prewarm_gate_if_needed};
use crate::commands;
use crate::interactive::{TerminalSession, model_menu, session_commands};
use anyhow::{Context, Result, bail, ensure};
use builder::{
    presentation::{format_gate_status_line, format_model_entry_line},
    terminal::{
        input::{
            is_plain_terminal,
            model::{Current, ModelPick},
        },
        ui,
    },
};
use builder_app::{agent::Agent, session};
use builder_config::{ModelChoice, Profile};
use builder_provider::{Endpoint, GateStatus, ModelCatalog};
use builder_store::Store;
use console::style;
use std::io::{self, Write};

pub(crate) fn print_model_catalog(catalog: &ModelCatalog, current_model: &str) {
    // A closed stdout has nobody to show the catalog to.
    let _ = write_model_catalog(&mut io::stdout().lock(), catalog, current_model);
}

/// The `/model` listing: the `llama-gate` status line and one line per model,
/// both from the shared presenters, then the usage hint.
fn write_model_catalog(
    out: &mut impl Write,
    catalog: &ModelCatalog,
    current_model: &str,
) -> io::Result<()> {
    if let Some(gate) = &catalog.gate {
        writeln!(out, "\n  {}", ui::safe(&format_gate_status_line(gate)))?;
    }
    if catalog.models.is_empty() {
        writeln!(out, "\n  No models advertised by server.")?;
    } else {
        writeln!(out)?;
        for entry in &catalog.models {
            writeln!(
                out,
                "  {}",
                ui::safe(&format_model_entry_line(entry, current_model))
            )?;
        }
    }
    writeln!(
        out,
        "\n  Usage: /model <id-or-alias> [--no-switch|--lazy] [--save] | /model reset | /model save\n"
    )
}

struct ModelQueryArgs {
    query: String,
    no_switch: bool,
    save: bool,
}

fn parse_model_query(args: Vec<String>) -> Result<ModelQueryArgs> {
    let mut query: Option<String> = None;
    let mut no_switch = false;
    let mut save = false;
    for arg in args {
        match arg.as_str() {
            "--no-switch" | "--lazy" => no_switch = true,
            "--save" => save = true,
            other if other.starts_with('-') => {
                bail!("Unknown flag '{other}' for /model (supported: --no-switch, --lazy, --save)");
            }
            _ => {
                ensure!(
                    query.is_none(),
                    "Expected a single model ID or alias (plus optional --no-switch / --save)"
                );
                query = Some(arg);
            }
        }
    }
    let query = query.context("Usage: /model <id-or-alias> [--no-switch|--lazy] [--save]")?;
    Ok(ModelQueryArgs {
        query,
        no_switch,
        save,
    })
}

pub(crate) async fn handle_model_command(
    arg_str: &str,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let args = split_args(arg_str)?;
    state.refresh_config_from_disk();
    if args.is_empty() {
        return show_or_pick_model(plain, agent, store, state).await;
    }

    if args[0].eq_ignore_ascii_case("reset") {
        ensure!(args.len() == 1, "Usage: /model reset");
        return reset_model_override(agent, store, state).await;
    }
    if args[0].eq_ignore_ascii_case("save") {
        ensure!(args.len() == 1, "Usage: /model save");
        return save_current_model(agent, store, state);
    }

    let parsed = parse_model_query(args)?;
    let catalog = agent.provider.discover_models().await.ok();
    let (choice, notice) =
        resolve_typed_model(agent, state, catalog.as_ref(), &parsed.query).await?;
    select_model(
        choice,
        catalog.as_ref(),
        parsed.no_switch,
        parsed.save,
        agent,
        store,
        state,
    )
    .await?;
    // Said once the session is there: a refused switch is not announced.
    if let Some(notice) = notice {
        tui_eprintln!("  {}", ui::safe(&notice));
    }
    Ok(())
}

async fn show_or_pick_model(
    plain: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let catalog = {
        let _busy = builder::terminal::tui::start_working_task("Loading models…");
        tokio::select! {
            found = agent.provider.discover_models() => found?,
            () = cancelled_by_key() => {
                tui_println!("Model unchanged ({}).", ui::safe(&agent.profile.model));
                return Ok(());
            }
        }
    };
    let config_model = state
        .overrides()
        .get("model")
        .is_some()
        .then_some(state.stack.base().model.as_str());
    if !is_plain_terminal(plain) {
        let current = Current {
            profile: &state.profile_name,
            model: &agent.profile.model,
        };
        match model_menu::pick(
            state.stack.config(),
            &state.profile_name,
            &catalog,
            current,
            config_model,
        )
        .await?
        {
            ModelPick::Selected { profile, model } => {
                let _busy = builder::terminal::tui::start_working_task(format!(
                    "Switching to {}…",
                    ui::safe(&model)
                ));
                select_model(
                    ModelChoice { profile, model },
                    Some(&catalog),
                    false,
                    false,
                    agent,
                    store,
                    state,
                )
                .await?;
            }
            ModelPick::ResetToConfig => {
                let _busy =
                    builder::terminal::tui::start_working_task("Restoring model from config…");
                reset_model_override(agent, store, state).await?;
            }
            ModelPick::Cancelled => {
                tui_println!("Model unchanged ({}).", ui::safe(&agent.profile.model));
            }
        }
    } else {
        print_model_catalog(&catalog, &agent.profile.model);
        print_other_profile_models(state);
    }
    Ok(())
}

fn save_current_model(
    agent: &Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let target_model = agent.profile.model.clone();
    commands::config::report_unflushed(state.save_model_to_config(&target_model)?);
    let _ = state.overrides_mut().reset_key("model");
    state.save_record(store, &agent.session)?;
    tui_println!(
        "Saved model '{}' for profile '{}' to config.toml.",
        ui::safe(&state.stack.base().model),
        ui::safe(&state.profile_name)
    );
    Ok(())
}

/// What typed `/model` text names: the one grammar
/// ([`Stack::resolve_model`], with the user's and the trusted project's
/// aliases, as `--model` uses them) over what the active server listed, then
/// the server's own spelling for a model of the current profile. Text that
/// moves the session to another profile or went through an alias comes with
/// the notice that says where it ended, for the caller to print once the
/// switch has succeeded.
async fn resolve_typed_model(
    agent: &Agent<Endpoint>,
    state: &session::Session,
    catalog: Option<&ModelCatalog>,
    query: &str,
) -> Result<(ModelChoice, Option<String>)> {
    let discovered = catalog.map(served_ids).unwrap_or_default();
    let mut resolution = state
        .stack
        .resolve_model(&state.profile_name, &discovered, query)?;
    if resolution.choice.profile == state.profile_name
        && let Some(canonical) = agent.provider.resolve_model(&resolution.choice.model).await
    {
        resolution.choice.model = canonical;
    }
    let notice = resolution.notice(&state.profile_name, |alias| state.stack.alias_source(alias));
    Ok((resolution.choice, notice))
}

/// The model ids a server lists, with the ones a `llama-gate` can switch to.
pub(crate) fn served_ids(catalog: &ModelCatalog) -> Vec<String> {
    let switchable = catalog
        .gate
        .iter()
        .flat_map(|gate| gate.switcher_models.iter().cloned());
    catalog
        .models
        .iter()
        .map(|entry| entry.id.clone())
        .chain(switchable)
        .collect()
}

/// Make `choice` the session's model: an override on the current profile, or
/// a move to the profile it names.
async fn select_model(
    choice: ModelChoice,
    catalog: Option<&ModelCatalog>,
    no_switch: bool,
    save: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    if choice.profile != state.profile_name {
        ensure!(
            !save,
            "--save writes the model to the current profile; switch to '{}' with /profile first",
            choice.profile
        );
        ensure!(
            !no_switch,
            "--no-switch applies to a model of the current profile; '{}' is on profile '{}'",
            choice.model,
            choice.profile
        );
        return session_commands::switch_profile_and_model(
            state,
            agent,
            store,
            &choice.profile,
            Some(&choice.model),
        )
        .await;
    }
    apply_model_selection(&choice.model, catalog, no_switch, save, agent, store, state).await
}

/// The models of the other chat profiles that are known without asking their
/// servers, as `/model <profile>/<model>` takes them.
fn print_other_profile_models(state: &session::Session) {
    let others: Vec<String> = state
        .config
        .profiles
        .iter()
        .filter(|(name, profile)| **name != state.profile_name && profile.supports_chat())
        .flat_map(|(name, profile)| {
            profile
                .known_models()
                .into_iter()
                .map(move |model| format!("  {}/{}", ui::safe(name), ui::safe(&model)))
        })
        .collect();
    if !others.is_empty() {
        tui_println!("  Other profiles:\n{}\n", others.join("\n"));
    }
}

async fn apply_model_selection(
    chosen: &str,
    catalog: Option<&ModelCatalog>,
    no_switch: bool,
    save: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let mut candidate = state.overrides().clone();
    candidate.set_model(chosen)?;
    let effective = candidate.apply_to(state.stack.base())?;

    let gate = match catalog.and_then(|c| c.gate.as_ref()) {
        Some(g) => Some(g.clone()),
        None => agent.provider.gate_status().await,
    };
    if !no_switch {
        prewarm_gate_if_needed(&agent.provider, gate.as_ref(), chosen).await?;
    }

    state.switch_agent(agent, effective).await?;
    let fit = agent.context_fit().await;
    *state.overrides_mut() = candidate;

    let mut saved_label = if state.overrides().get("model").is_some() {
        "session override"
    } else {
        "matches config.toml"
    };
    if save {
        match state.save_model_to_config(&agent.profile.model) {
            Ok(warning) => {
                commands::config::report_unflushed(warning);
                let _ = state.overrides_mut().reset_key("model");
                saved_label = "saved to config.toml";
            }
            Err(err) => {
                tui_eprintln!(
                    "  {} Model active for session, but could not save to config.toml: {}",
                    style("!").yellow(),
                    ui::safe(&format!("{err:#}"))
                );
            }
        }
    }
    state.save_record(store, &agent.session)?;

    print_model_switch_summary(
        agent,
        saved_label,
        fit.is_some_and(|fit| fit.lowered()),
        gate.as_ref(),
    )
    .await;
    if let Some(gate) = &gate
        && !gate.switcher_models.is_empty()
        && !gate
            .switcher_models
            .iter()
            .any(|m| m.eq_ignore_ascii_case(chosen))
    {
        tui_println!(
            "  note: '{}' is not in llama-gate's switcher list; requests will run on whichever model is currently loaded\n",
            ui::safe(chosen)
        );
    }
    Ok(())
}

async fn reset_model_override(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let mut candidate = state.overrides().clone();
    let changed = candidate.reset_key("model")?;
    if !changed {
        tui_println!(
            "Model is already using config.toml ({}).",
            ui::safe(&state.stack.base().model)
        );
        return Ok(());
    }
    let effective = candidate.apply_to(state.stack.base())?;
    state.switch_agent(agent, effective).await?;
    let fit = agent.context_fit().await;
    *state.overrides_mut() = candidate;
    state.save_record(store, &agent.session)?;
    let gate = agent.provider.gate_status().await;
    print_model_switch_summary(
        agent,
        "reset to config.toml",
        fit.is_some_and(|fit| fit.lowered()),
        gate.as_ref(),
    )
    .await;
    Ok(())
}

async fn print_model_switch_summary(
    agent: &Agent<Endpoint>,
    origin_label: &str,
    fitted: bool,
    gate: Option<&GateStatus>,
) {
    let fitted_note = if fitted { " (server-fitted)" } else { "" };
    let window = agent.effective_context().await;
    tui_println!(
        "\n  Model: {} ({origin_label}) · {} ctx{fitted_note} · {} max output",
        ui::safe(&agent.profile.model),
        ui::panel::count(window),
        ui::panel::count(agent.fitted_output(window)),
    );
    if has_pinned_completion(&agent.profile) {
        tui_println!("  Tip: /set completion=auto to use model server defaults");
    }
    if gate.is_some_and(|g| !g.switcher_models.is_empty()) && agent.profile.idle_timeout_secs < 240
    {
        tui_println!(
            "  {} idle_timeout_secs is {}s; llama-gate swaps can take 50–125s+. Tip: /set idle_timeout_secs=300",
            style("!").yellow(),
            agent.profile.idle_timeout_secs
        );
    }
    tui_println!();
}

fn has_pinned_completion(profile: &Profile) -> bool {
    let c = &profile.completion;
    c.temperature.is_some()
        || c.top_p.is_some()
        || c.top_k.is_some()
        || c.min_p.is_some()
        || c.presence_penalty.is_some()
        || c.frequency_penalty.is_some()
        || !c.stop.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::session::effective_profile;
    use builder_config::{Config, ProfileOverrides};
    use builder_core::domain::session::SessionRepository;

    #[tokio::test]
    async fn model_reset_and_save_reject_extra_arguments_without_changing_model() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let base_profile = Profile::default();
        let config = Config {
            memory: Default::default(),
            permissions: Default::default(),
            trusted_workspaces: Default::default(),
            default_profile: "local".into(),
            profiles: std::collections::BTreeMap::from([("local".into(), base_profile.clone())]),
            ..Default::default()
        };
        config.save(home.path()).unwrap();

        let mut overrides = ProfileOverrides::default();
        overrides.set_model("qwen4-35b-a3b-ud-q6_k_xl").unwrap();
        let effective = overrides.apply_to(&base_profile).unwrap();
        let mut state =
            crate::interactive::session_for_tests(home.path(), config, "local", overrides);
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("test", "local", workspace.path(), "sys")
            .unwrap();
        let mut agent = Agent::new(
            Endpoint::new(effective.clone()).unwrap(),
            effective,
            builder_tools::Workspace::unenforced(workspace.path()).unwrap(),
            session,
            builder_app::agent::ApprovalMode::ReadOnly,
            None,
        );

        for (bad_args, expected) in [
            ("reset --save", "Usage: /model reset"),
            ("save --lazy", "Usage: /model save"),
        ] {
            let err = handle_model_command(bad_args, true, &mut agent, &mut store, &mut state)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
            assert_eq!(agent.profile.model, "qwen4-35b-a3b-ud-q6_k_xl");
            assert_eq!(state.stack.base().model, base_profile.model);
            assert!(state.overrides().get("model").is_some());
        }
    }

    #[test]
    fn the_model_listing_uses_the_shared_presenters() {
        let entry = |id: &str, active: bool| builder_provider::ModelEntry {
            id: id.into(),
            owned_by: None,
            active,
            switching: false,
            switchable: true,
            context_tokens: Some(131_072),
            max_output_tokens: None,
        };
        let mut catalog = ModelCatalog {
            models: vec![entry("qwen-a", true), entry("qwen-b", false)],
            gate: Some(builder_provider::GateStatus {
                active_model: Some("qwen-a".into()),
                switching_to: None,
                switcher_models: vec![],
                per_slot_context: None,
                total_slots: Some(1),
                backend_aliases: vec![],
            }),
        };
        let mut out = Vec::new();
        write_model_catalog(&mut out, &catalog, "qwen-b").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("\n  llama-gate: active qwen-a · 1 slot\n"),
            "{text}"
        );
        assert!(!text.contains("1 slots"), "{text}");
        assert!(text.contains("\n  qwen-a  [loaded] 128k ctx\n"), "{text}");
        assert!(text.contains("\n  qwen-b  (current) 128k ctx\n"), "{text}");

        catalog.gate = None;
        catalog.models.clear();
        let mut out = Vec::new();
        write_model_catalog(&mut out, &catalog, "x").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("llama-gate"), "{text}");
        assert!(text.contains("No models advertised by server."), "{text}");
    }

    #[test]
    fn a_rebuilt_profile_keeps_the_routed_model_unless_the_user_chose_one() {
        let base = Profile {
            model: "base-model".into(),
            ..Profile::default()
        };
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        // Routing put the session on the implementer; `/set temperature` must
        // not send it back to the base's model.
        let profile = effective_profile(&base, &overrides, "implementer").unwrap();
        assert_eq!(profile.model, "implementer");
        assert_eq!(profile.completion.temperature, Some(0.2));
        // Before routing has moved it, the routed model is the base's.
        assert_eq!(
            effective_profile(&base, &overrides, "base-model")
                .unwrap()
                .model,
            "base-model"
        );
        // An explicit model override wins over routing.
        overrides.set_model("mine").unwrap();
        assert_eq!(
            effective_profile(&base, &overrides, "implementer")
                .unwrap()
                .model,
            "mine"
        );
    }

    #[tokio::test]
    async fn typed_text_comes_with_its_notice_for_the_caller_to_print_after_the_switch() {
        let home = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.profiles.insert("other".into(), Profile::default());
        config.aliases.insert("fast".into(), "other/quick".into());
        let state = crate::interactive::session_for_tests(
            home.path(),
            config.clone(),
            "local",
            ProfileOverrides::default(),
        );
        let local = config.profiles["local"].clone();
        let agent = Agent::new(
            Endpoint::new(local.clone()).unwrap(),
            local,
            builder_tools::Workspace::unenforced(home.path()).unwrap(),
            "s".into(),
            builder_app::agent::ApprovalMode::ReadOnly,
            None,
        );
        // Nothing is printed here: a switch that is then refused must not have
        // been announced.
        let (choice, notice) = resolve_typed_model(&agent, &state, None, "fast")
            .await
            .unwrap();
        assert_eq!(
            (choice.profile.as_str(), choice.model.as_str()),
            ("other", "quick")
        );
        assert_eq!(
            notice.as_deref(),
            Some("Using other/quick (alias 'fast' from your config)")
        );
        let (_, notice) = resolve_typed_model(&agent, &state, None, "plain-id")
            .await
            .unwrap();
        assert_eq!(notice, None);
    }

    /// The `/model` help row must document every flag and form the handler accepts.
    #[test]
    fn the_help_row_for_model_documents_every_flag_and_form() {
        let row = builder::presentation::command_table::COMMANDS
            .iter()
            .find(|command| command.name == "/model")
            .expect("the /model row is in the command table");
        let terms: Vec<&str> = row.options.iter().map(|option| option.term).collect();
        for expected in [
            "name",
            "profile/model",
            "--no-switch",
            "--lazy",
            "--save",
            "reset",
            "save",
        ] {
            assert!(
                terms.contains(&expected),
                "`/model` help omits {expected:?}"
            );
        }
    }
}
