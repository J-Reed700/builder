//! Interactive `/model` and `/set` runtime handlers and `llama-gate` pre-warm helpers.
use super::{model_menu, session_commands::SessionState};
use crate::commands;
use anyhow::{Context, Result, bail, ensure};
use builder::{
    agent::Agent,
    input::model::{Current, ModelPick},
    presentation::{format_gate_status_line, format_model_entry_line},
    ui,
};
use builder_core::{
    config::{
        Config, ModelChoice, OverrideAction, Profile, ProfileOverrides, ReasoningEffort,
        describe_override, describe_profile_setting, displayed_keys, supported_keys,
    },
    store::Store,
};
use builder_provider::{
    Endpoint, ModelCatalog, Provider, describe_effort,
    gate::{GateStatus, GateSwitchError},
};
use console::style;
use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::time::Instant;

/// Split a slash-command argument tail into tokens, respecting single/double
/// quotes, backslash escapes, and unquoted JSON `{...}` / `[...]` values.
pub(crate) fn split_args(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() => {
                if in_token {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            '{' | '[' => {
                in_token = true;
                current.push(ch);
                let mut depth = 1usize;
                let mut in_json_str = false;
                let mut escaped = false;
                for inner in chars.by_ref() {
                    current.push(inner);
                    if in_json_str {
                        if escaped {
                            escaped = false;
                        } else if inner == '\\' {
                            escaped = true;
                        } else if inner == '"' {
                            in_json_str = false;
                        }
                        continue;
                    }
                    match inner {
                        '"' => in_json_str = true,
                        '{' | '[' => depth += 1,
                        '}' | ']' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                ensure!(
                    !in_json_str && depth == 0,
                    "Unclosed JSON value in command arguments"
                );
            }
            '\'' => {
                in_token = true;
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(inner);
                }
                ensure!(closed, "Unclosed single quote in command arguments");
            }
            '"' => {
                in_token = true;
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    if inner == '"' {
                        closed = true;
                        break;
                    }
                    if inner == '\\'
                        && let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\')
                        && let Some(consumed) = chars.next()
                    {
                        current.push(consumed);
                    } else {
                        current.push(inner);
                    }
                }
                ensure!(closed, "Unclosed double quote in command arguments");
            }
            '\\' => {
                in_token = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                } else {
                    current.push('\\');
                }
            }
            other => {
                in_token = true;
                current.push(other);
            }
        }
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

/// Await `swap`, the load of `model` on a `llama-gate`, telling the user it is
/// under way. Ctrl+C abandons the wait: `None`, with the swap dropped. That is
/// safe, because the endpoint does not know which model the host serves after
/// a swap that did not finish and checks before its next request.
pub(crate) async fn await_gate_swap<T>(
    model: &str,
    swap: impl Future<Output = T>,
) -> Result<Option<T>> {
    eprintln!(
        "  Switching llama-gate to {} (this can take ~1-2 min; Ctrl+C to skip)...",
        ui::safe(model)
    );
    tokio::select! {
        result = swap => Ok(Some(result)),
        signal = tokio::signal::ctrl_c() => {
            signal?;
            Ok(None)
        }
    }
}

/// Pre-warm `llama-gate` for `chosen` when `gate` says a swap would load it.
/// Ctrl+C cancels waiting and leaves the session override intact for lazy
/// switching on the next request.
pub(crate) async fn prewarm_gate_if_needed(
    endpoint: &Endpoint,
    gate: Option<&GateStatus>,
    chosen: &str,
) -> Result<()> {
    if !gate.is_some_and(|gate| gate.would_load(chosen)) {
        return Ok(());
    }
    let started = Instant::now();
    match await_gate_swap(chosen, endpoint.switch_model(chosen)).await? {
        Some(Ok(true)) => {
            println!(
                "  Switched llama-gate to '{}' in {:.1}s.",
                ui::safe(chosen),
                started.elapsed().as_secs_f64()
            );
            Ok(())
        }
        Some(Ok(false)) => {
            println!("  Model '{}' is already loaded.", ui::safe(chosen));
            Ok(())
        }
        Some(Err(err)) => {
            if matches!(
                err.downcast_ref::<GateSwitchError>(),
                Some(GateSwitchError::InvalidModel { .. })
            ) {
                Err(err)
            } else {
                eprintln!(
                    "  {} llama-gate switch failed: {} (continuing with session selection)",
                    style("!").yellow(),
                    ui::safe(&format!("{err:#}"))
                );
                Ok(())
            }
        }
        None => {
            println!(
                "  Pre-warm cancelled; {} is selected for this session (llama-gate will switch on next request).",
                ui::safe(chosen)
            );
            Ok(())
        }
    }
}

/// What `/effort` was asked: nothing (show it), a level, or `unset`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EffortRequest {
    Show,
    Set(ReasoningEffort),
    Unset,
}

pub(crate) fn parse_effort(arg_str: &str) -> Result<EffortRequest> {
    let args = split_args(arg_str)?;
    ensure!(
        args.len() <= 1,
        "Usage: /effort [{}|unset]",
        effort_levels()
    );
    let Some(arg) = args.first() else {
        return Ok(EffortRequest::Show);
    };
    if matches!(arg.to_ascii_lowercase().as_str(), "unset" | "auto") {
        return Ok(EffortRequest::Unset);
    }
    Ok(EffortRequest::Set(arg.parse()?))
}

/// `/effort [level|unset]`: the session's reasoning effort as an override of
/// its profile, then what the level sends.
pub(crate) async fn handle_effort_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let mut candidate = state.overrides().clone();
    match parse_effort(arg_str)? {
        EffortRequest::Show => {
            print_effort(agent).await;
            return Ok(());
        }
        EffortRequest::Set(level) => candidate.set_reasoning_effort(level),
        EffortRequest::Unset => {
            candidate.unset_field("reasoning_effort")?;
        }
    }
    state
        .apply_override_candidate(candidate, agent, store)
        .await?;
    print_effort(agent).await;
    Ok(())
}

fn effort_levels() -> String {
    let names: Vec<&str> = ReasoningEffort::ALL.iter().map(|e| e.as_str()).collect();
    names.join("|")
}

/// What the session's reasoning effort sends, in the words of the table the
/// encoders use.
async fn print_effort(agent: &Agent<Endpoint>) {
    let profile = &agent.profile;
    // The window requests are sized to: the server's when it reports less. A
    // run's allowance can grow after an output-limit cut-off.
    let allowance = agent.fitted_output(agent.effective_context().await);
    let effect = match profile.reasoning_effort {
        Some(level) => format!(
            "{level}: {}",
            describe_effort(
                profile.api,
                &profile.model,
                level,
                allowance,
                &profile.extra_body
            )
        ),
        None => "unset: the model's own default applies".into(),
    };
    let notes: String = builder_provider::request_notes(
        profile.api,
        &profile.model,
        profile.reasoning_effort,
        allowance,
        &profile.completion,
        &profile.extra_body,
    )
    .iter()
    .map(|note| format!("  Not sent: {}\n", ui::safe(note)))
    .collect();
    println!(
        "\n  Reasoning effort on {} · {}: {}\n{notes}  Usage: /effort [{}|unset]\n",
        agent.profile.api.as_str(),
        ui::safe(&agent.profile.model),
        ui::safe(&effect),
        effort_levels()
    );
}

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

pub(crate) async fn handle_model_command(
    arg_str: &str,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let args = split_args(arg_str)?;
    state.refresh_config_from_disk();
    if args.is_empty() {
        let catalog = agent.provider.discover_models().await?;
        let config_model = state
            .overrides()
            .get("model")
            .is_some()
            .then_some(state.stack.base().model.as_str());
        if !plain && io::stdin().is_terminal() && io::stdout().is_terminal() {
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
                    reset_model_override(agent, store, state).await?;
                }
                ModelPick::Cancelled => {
                    println!("Model unchanged ({}).", ui::safe(&agent.profile.model));
                }
            }
        } else {
            print_model_catalog(&catalog, &agent.profile.model);
            print_other_profile_models(state);
        }
        return Ok(());
    }

    if args[0].eq_ignore_ascii_case("reset") {
        ensure!(args.len() == 1, "Usage: /model reset");
        reset_model_override(agent, store, state).await?;
        return Ok(());
    }
    if args[0].eq_ignore_ascii_case("save") {
        ensure!(args.len() == 1, "Usage: /model save");
        let target_model = agent.profile.model.clone();
        persist_model(&target_model, state)?;
        let _ = state.overrides_mut().reset_key("model");
        state.save_record(store, &agent.session)?;
        println!(
            "Saved model '{}' for profile '{}' to config.toml.",
            ui::safe(&state.stack.base().model),
            ui::safe(&state.profile_name)
        );
        return Ok(());
    }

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
    let catalog = agent.provider.discover_models().await.ok();
    let (choice, notice) = resolve_typed_model(agent, state, catalog.as_ref(), &query).await?;
    select_model(
        choice,
        catalog.as_ref(),
        no_switch,
        save,
        agent,
        store,
        state,
    )
    .await?;
    // Said once the session is there: a refused switch is not announced.
    if let Some(notice) = notice {
        eprintln!("  {}", ui::safe(&notice));
    }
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
    state: &SessionState,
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
    state: &mut SessionState,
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
        return state
            .switch_profile_and_model(agent, store, &choice.profile, Some(&choice.model))
            .await;
    }
    apply_model_selection(&choice.model, catalog, no_switch, save, agent, store, state).await
}

/// The models of the other chat profiles that are known without asking their
/// servers, as `/model <profile>/<model>` takes them.
fn print_other_profile_models(state: &SessionState) {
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
        println!("  Other profiles:\n{}\n", others.join("\n"));
    }
}

async fn apply_model_selection(
    chosen: &str,
    catalog: Option<&ModelCatalog>,
    no_switch: bool,
    save: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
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
        match persist_model(&agent.profile.model, state) {
            Ok(()) => {
                let _ = state.overrides_mut().reset_key("model");
                saved_label = "saved to config.toml";
            }
            Err(err) => {
                eprintln!(
                    "  {} Model active for session, but could not save to config.toml: {}",
                    style("!").yellow(),
                    ui::safe(&format!("{err:#}"))
                );
            }
        }
    }
    state.save_record(store, &agent.session)?;

    print_model_switch_summary(agent, saved_label, fit.is_some(), gate.as_ref()).await;
    if let Some(gate) = &gate
        && !gate.switcher_models.is_empty()
        && !gate
            .switcher_models
            .iter()
            .any(|m| m.eq_ignore_ascii_case(chosen))
    {
        println!(
            "  note: '{}' is not in llama-gate's switcher list; requests will run on whichever model is currently loaded\n",
            ui::safe(chosen)
        );
    }
    Ok(())
}

async fn reset_model_override(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let mut candidate = state.overrides().clone();
    let changed = candidate.reset_key("model")?;
    if !changed {
        println!(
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
    print_model_switch_summary(agent, "reset to config.toml", fit.is_some(), gate.as_ref()).await;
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
    println!(
        "\n  Model: {} ({origin_label}) · {} ctx{fitted_note} · {} max output",
        ui::safe(&agent.profile.model),
        ui::panel::count(window),
        ui::panel::count(agent.fitted_output(window)),
    );
    if has_pinned_completion(&agent.profile) {
        println!("  Tip: /set completion=auto to use model server defaults");
    }
    if gate.is_some_and(|g| !g.switcher_models.is_empty()) && agent.profile.idle_timeout_secs < 240
    {
        println!(
            "  {} idle_timeout_secs is {}s; llama-gate swaps can take 50–125s+. Tip: /set idle_timeout_secs=300",
            style("!").yellow(),
            agent.profile.idle_timeout_secs
        );
    }
    println!();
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

pub(super) async fn handle_set_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let args = split_args(arg_str)?;
    if args.is_empty() {
        print_effective_settings(agent, &state.profile_name, state.overrides()).await;
        return Ok(());
    }

    match args[0].as_str() {
        "save" => {
            ensure!(args.len() == 1, "Usage: /set save");
            let snapshot = state.overrides().clone();
            state.save_to_config(agent, store, snapshot).await?;
            println!(
                "Saved the session overrides for '{}' to config.toml and cleared them.",
                ui::safe(&state.profile_name)
            );
            return Ok(());
        }
        "reset" => {
            let mut candidate = state.overrides().clone();
            let summary = if args.len() == 1 {
                if candidate.is_empty() {
                    println!("No active runtime overrides to reset.");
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
                    println!("No matching runtime overrides were active.");
                    return Ok(());
                }
                reset_keys.join(", ")
            };
            state
                .apply_override_candidate(candidate, agent, store)
                .await?;
            println!("Reset {summary} to config.toml defaults.");
            return Ok(());
        }
        "unset" => {
            ensure!(args.len() >= 2, "Usage: /set unset <KEY> [KEY2 ...]");
            let mut candidate = state.overrides().clone();
            let mut affected = Vec::new();
            for key in &args[1..] {
                affected.extend(candidate.unset_field(key)?);
            }
            state
                .apply_override_candidate(candidate, agent, store)
                .await?;
            println!(
                "Unset {} (server defaults now apply for this session).",
                ui::safe(&affected.join(", "))
            );
            return Ok(());
        }
        _ => {}
    }

    let mut candidate = state.overrides().clone();
    candidate.apply_assignments(&args)?;
    // Session overrides are stored in plain text: a header takes a reference
    // to the environment, not the credential itself.
    candidate.ensure_storable()?;
    state
        .apply_override_candidate(candidate, agent, store)
        .await?;
    println!(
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
        println!("    {}", ui::safe(&describe_override(&key, &action)));
    }
    let window = agent.effective_context().await;
    println!(
        "  Context: {} · max output: {}\n",
        ui::panel::count(window),
        ui::panel::count(agent.fitted_output(window))
    );
    Ok(())
}

/// The profile the session runs for `overrides` over `base`. One rule decides
/// its model: the user's explicit model override if there is one, else the
/// model routing has put the session on, `routed_model` (an automatic swap is
/// never stored as an override, and rebuilding the profile for another setting
/// must not undo it), which is the base's until routing moves it.
pub(crate) fn effective_profile(
    base: &Profile,
    overrides: &ProfileOverrides,
    routed_model: &str,
) -> Result<Profile> {
    let mut profile = overrides.apply_to(base)?;
    if overrides.get("model").is_none() {
        profile.model = routed_model.to_owned();
    }
    Ok(profile)
}

impl SessionState {
    /// Run the agent on `candidate` as the session's overrides, then keep them
    /// and save the record. The agent is rebuilt first, so a candidate that
    /// cannot be applied changes nothing, and the router is told which server
    /// the agent is on, since an override may have moved it.
    pub(super) async fn apply_override_candidate(
        &mut self,
        candidate: ProfileOverrides,
        agent: &mut Agent<Endpoint>,
        store: &mut Store,
    ) -> Result<()> {
        // Removing the model override returns the session to the base's model,
        // not to the one that override had chosen.
        let routed_model =
            if self.overrides().get("model").is_some() && candidate.get("model").is_none() {
                self.stack.base().model.clone()
            } else {
                self.session_model().to_owned()
            };
        let effective = effective_profile(self.stack.base(), &candidate, &routed_model)?;
        self.refresh_agent(agent, effective).await?;
        *self.overrides_mut() = candidate;
        self.save_record(store, &agent.session)
    }
}

impl SessionState {
    /// Write `snapshot`, some or all of the session's own overrides, to the
    /// session profile in config.toml and end them in the session: the stored
    /// profile takes them, the agent is rebuilt without them as one that
    /// `/set` changed ([`Self::refresh_agent`]), and the session's record is
    /// written. The one transaction `/set save` and `/routing save` share.
    pub(super) async fn save_to_config(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut Store,
        snapshot: ProfileOverrides,
    ) -> Result<()> {
        let mut base = self.stack.base().clone();
        // The session's own overrides only: not a model's entry, the
        // project's values or this run's flags, none of which belong in the
        // stored profile.
        persist_profile_update(
            &self.config_home,
            &self.profile_name,
            &mut self.config,
            &mut base,
            |profile| {
                *profile = snapshot.apply_to_stored(profile)?;
                Ok(())
            },
        )?;
        self.stack = self.stack.clone().with_base(base);
        for (key, _) in snapshot.iter() {
            self.overrides_mut().reset_key(&key)?;
        }
        let effective = self.home_profile()?;
        self.refresh_agent(agent, effective).await?;
        self.save_record(store, &agent.session)
    }

    /// The model the session's own profile runs: the one routing has put the
    /// agent on, or while a role has the agent on another profile, the model
    /// of the profile it left.
    pub(super) fn session_model(&self) -> &str {
        if self.router.is_away_from_home() {
            self.router.home_model()
        } else {
            self.router.active_model()
        }
    }

    /// The session's own profile as it runs, or would run on returning to it
    /// while a role has the agent on another profile.
    pub(super) fn home_profile(&self) -> Result<Profile> {
        effective_profile(self.stack.base(), self.overrides(), self.session_model())
    }

    /// [`Self::switch_agent`] for a change of the session's settings (`/set`,
    /// `/routing`). While a role's target has the agent on another profile, the
    /// agent stays on the profile it is on: rebuilding it from the session's
    /// own base would put that profile's model name on this profile's server.
    /// The router takes the settings for the session's own profile, and the
    /// agent takes them where it returns to it.
    pub(super) async fn refresh_agent(
        &mut self,
        agent: &mut Agent<Endpoint>,
        profile: Profile,
    ) -> Result<()> {
        if !self.router.is_away_from_home() {
            return self.switch_agent(agent, profile).await;
        }
        profile.validate()?;
        self.route_utility_for(agent, &profile)?;
        self.router.sync_external_home(&profile);
        Ok(())
    }

    /// Switch the agent to `profile`, built from the session's own base and
    /// overrides, and tell the router which endpoint it is on now. Every
    /// rebuild of the agent from the session's settings goes through here or
    /// [`Self::refresh_agent`], so a setting that moves the endpoint (`/set
    /// base_url=`, `/set api=`, or one added later) is seen by the router,
    /// which compares targets with it, and utility calls follow the
    /// `routing.small` the profile now has.
    pub(super) async fn switch_agent(
        &mut self,
        agent: &mut Agent<Endpoint>,
        profile: Profile,
    ) -> Result<()> {
        let previous = agent
            .utility
            .as_ref()
            .map(|utility| utility.profile.clone());
        self.route_utility_for(agent, &profile)?;
        if let Err(error) = agent.switch_profile(profile).await {
            let _ = agent.route_utility_to(previous);
            return Err(error);
        }
        self.router
            .sync_external_endpoint(&agent.profile.base_url, agent.profile.api);
        self.router.sync_external_routing(&agent.profile.routing);
        Ok(())
    }

    /// Point the agent's utility calls where `profile`, the session's own as
    /// it will run, routes `routing.small`. Nothing changes when the target
    /// cannot be derived or built.
    fn route_utility_for(&self, agent: &mut Agent<Endpoint>, profile: &Profile) -> Result<()> {
        agent.route_utility_to(self.utility_for(profile)?)
    }
}

/// Write the session's record: its profile, the server that profile points at
/// (`base`'s) and its own overrides, together.
pub(super) fn save_session_record(
    store: &mut Store,
    session: &str,
    profile_name: &str,
    base: &Profile,
    overrides: &ProfileOverrides,
) -> Result<()> {
    store.save_session_profile(session, profile_name, &base.endpoint_key(), overrides)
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
                let tag = match overrides.get(key) {
                    Some(OverrideAction::Set(_)) => " (override)",
                    Some(OverrideAction::Unset) => " (unset override)",
                    None => " (config.toml)",
                };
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
            let tag = match overrides.get(&full) {
                Some(OverrideAction::Set(_)) => " (override)",
                Some(OverrideAction::Unset) => " (unset override)",
                None => " (config.toml)",
            };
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

    println!(
        "\n{}",
        ui::panel::render(
            "Runtime Settings",
            &format!("profile {}", ui::safe(profile_name)),
            &rows,
            ui::panel::width(),
        )
    );
}

/// Save `model` as the session profile's model in `config.toml`.
fn persist_model(model: &str, state: &mut SessionState) -> Result<()> {
    let mut base = state.stack.base().clone();
    persist_profile_update(
        &state.config_home,
        &state.profile_name,
        &mut state.config,
        &mut base,
        |profile| {
            profile.model = model.to_owned();
            Ok(())
        },
    )?;
    state.stack = state.stack.clone().with_base(base);
    Ok(())
}

pub(super) fn persist_profile_update<F>(
    config_home: &Path,
    profile_name: &str,
    config: &mut Config,
    base_profile: &mut Profile,
    mut update: F,
) -> Result<()>
where
    F: FnMut(&mut Profile) -> Result<()>,
{
    let expected = serde_json::to_value(&*base_profile)?;
    let mut updated = None;
    let ((), warning) = config.update(config_home, None, |latest| {
        let profile = latest
            .profiles
            .get_mut(profile_name)
            .context("Session profile no longer exists")?;
        ensure!(
            serde_json::to_value(&*profile)? == expected,
            "Profile '{profile_name}' in config.toml changed elsewhere; /profile {profile_name} reloads it and keeps your overrides, then save again"
        );
        update(profile)?;
        profile.validate()?;
        updated = Some(profile.clone());
        Ok(())
    })?;
    commands::config::report_unflushed(warning);
    *base_profile = updated.expect("the update ran");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn effort_requests_parse_to_a_level_unset_or_a_look() {
        assert_eq!(parse_effort("").unwrap(), EffortRequest::Show);
        assert_eq!(
            parse_effort("HIGH").unwrap(),
            EffortRequest::Set(ReasoningEffort::High)
        );
        for clear in ["unset", "auto"] {
            assert_eq!(parse_effort(clear).unwrap(), EffortRequest::Unset);
        }
        assert!(parse_effort("high low").is_err());
        let error = format!("{:#}", parse_effort("turbo").unwrap_err());
        assert!(error.contains("xhigh"), "{error}");
    }

    #[test]
    fn displayed_keys_follow_the_override_catalog() {
        let builder_core::config::DisplayedKeys {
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
        assert_eq!(routing.last(), Some(&"routing.escalate_on_stall"));
        assert!(plain.iter().all(|key| !key.contains('.')));
        assert_eq!(sampling.first(), Some(&"completion.temperature"));
        assert_eq!(sampling.last(), Some(&"completion.stop"));
        assert_eq!(
            plain.len() + routing.len() + sampling.len() + 5,
            catalog.len(),
            "everything but the completion shortcut and the four open-ended patterns"
        );
    }

    use super::*;

    #[test]
    fn split_args_handles_quotes_escapes_and_json_values() {
        assert_eq!(
            split_args(r#"model=qwen4 reasoning_effort=none extra_body.chat_template_kwargs={"enable_thinking":false} stop="END, STOP" single='a b'"#).unwrap(),
            vec![
                "model=qwen4",
                "reasoning_effort=none",
                r#"extra_body.chat_template_kwargs={"enable_thinking":false}"#,
                "stop=END, STOP",
                "single=a b",
            ]
        );
        assert_eq!(
            split_args(r#"extra_body.chat_template_kwargs='{"enable_thinking": false}'"#).unwrap(),
            vec![r#"extra_body.chat_template_kwargs={"enable_thinking": false}"#]
        );
        assert_eq!(
            split_args(r#"completion.stop=["<|im_end|>", "END"] extra_body.chat_template_kwargs={"enable_thinking": false}"#).unwrap(),
            vec![
                r#"completion.stop=["<|im_end|>", "END"]"#,
                r#"extra_body.chat_template_kwargs={"enable_thinking": false}"#,
            ]
        );
        assert!(split_args("stop=\"unclosed").is_err());
        assert!(split_args("stop='unclosed").is_err());
        assert!(split_args("extra_body.x={\"a\":1").is_err());
    }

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
        let mut state = SessionState::for_tests(home.path(), config, "local", overrides);
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("test", "local", workspace.path(), "sys")
            .unwrap();
        let mut agent = Agent::new(
            Endpoint::new(effective.clone()).unwrap(),
            effective,
            builder_tools::Workspace::unenforced(workspace.path()).unwrap(),
            session,
            builder::agent::ApprovalMode::ReadOnly,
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
        let state = SessionState::for_tests(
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
            builder::agent::ApprovalMode::ReadOnly,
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
}
