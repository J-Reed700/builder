//! Interactive session-control commands: `/profile`, `/plan`, `/escalate`, `/undo`,
//! `/rewind`, and `/status`.
//!
//! Extracted from `interactive::run` so session state transitions, profile
//! switching, macro-phase routing, and status rendering stay orthogonal and
//! easy to test independently of the terminal event loop.

use super::{
    maintenance::{MemoryTask, configured_index_update_mode},
    overrides::{await_gate_swap, effective_profile, split_args},
    permissions::PermissionPolicy,
};
use crate::{cli::Approval, commands};
use anyhow::{Context, Result, bail, ensure};
use builder::{
    agent::{
        Agent, ApprovalMode, MacroPhaseRouter, RouteProposal, RouteTransition,
        changes_trust_boundary, estimate_history_tokens, pending, switch_kind, undo::UndoManager,
    },
    ui,
};
use builder_core::{
    config::{Config, PermissionsConfig, PipelineSettings, Profile, ProfileOverrides},
    store::Store,
};
use builder_provider::Endpoint;
use std::path::PathBuf;

/// Mutable interactive session control state shared across commands and turns.
pub(super) struct SessionState {
    pub(super) profile_name: String,
    pub(super) home: PathBuf,
    pub(super) config_home: PathBuf,
    pub(super) config: Config,
    pub(super) base_profile: Profile,
    pub(super) overrides: ProfileOverrides,
    pub(super) router: MacroPhaseRouter,
    pub(super) permissions: PermissionPolicy,
    /// The session started `--approval read-only`, which `/approval` may not
    /// lift.
    pub(super) approval_locked: bool,
}

impl SessionState {
    /// `effective_model` is the model the session's agent started on.
    // TEMPORARY: removed when the session takes its config stack whole.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        profile_name: String,
        home: PathBuf,
        config_home: PathBuf,
        config: Config,
        permissions: &PermissionsConfig,
        base_profile: Profile,
        overrides: ProfileOverrides,
        running: &Profile,
    ) -> Self {
        // The router reads its roles from the profile the session runs (the
        // stack's project and flag values applied), so a trusted project's
        // `[routing]` reaches it.
        let router = MacroPhaseRouter::new(
            profile_name.clone(),
            running.clone(),
            config.profiles.clone(),
        )
        .starting_on_chosen_model(&overrides, &running.model);
        let permissions = PermissionPolicy::from_config(permissions);
        Self {
            profile_name,
            home,
            config_home,
            config,
            base_profile,
            overrides,
            router,
            permissions,
            approval_locked: false,
        }
    }

    pub(super) fn refresh_config_from_disk(&mut self) {
        if let Ok(latest) = Config::load(&self.config_home) {
            self.router.refresh_profiles(latest.profiles.clone());
            self.config = latest;
        }
    }

    /// Make `name` the session's profile when that moves the session to
    /// another endpoint ([`changes_trust_boundary`]), as when the user
    /// switches profiles or a command's route transition moves to one: session
    /// approvals, which were granted for the previous profile, end with it,
    /// and so do the runtime overrides that described it (see
    /// [`Self::adopt_profile_state`]).
    pub(super) fn adopt_profile(
        &mut self,
        store: &mut Store,
        session: &str,
        name: String,
        base_profile: Profile,
    ) {
        self.permissions.clear_session_grants();
        self.adopt_profile_state(store, session, name, base_profile);
    }

    /// The session's own record of a profile change: the config profile
    /// becomes the base, and runtime overrides described the previous profile
    /// and end. Approvals are not touched here. A route transition inside a
    /// run ended them when it happened (`drive_with_options`), and approvals
    /// granted since, for the new profile, must survive the run.
    ///
    /// In-memory state always moves, matching the already-reconfigured agent. A
    /// failure to persist the cleared overrides is reported as a notice.
    fn adopt_profile_state(
        &mut self,
        store: &mut Store,
        session: &str,
        name: String,
        base_profile: Profile,
    ) {
        self.profile_name = name;
        self.base_profile = base_profile;
        if !self.overrides.is_empty() {
            self.overrides.clear();
            if let Err(error) = store.save_session_overrides(session, &self.overrides) {
                super::report(&error.context("Session overrides could not be saved"));
            }
        }
    }

    /// The session's profile was reloaded from `config.toml` while it stays on
    /// the same endpoint: the base profile takes the file's contents, and the
    /// runtime overrides and session approvals, which are for this endpoint,
    /// stay.
    fn reload_profile(&mut self, base_profile: Profile) {
        self.base_profile = base_profile;
    }

    /// Make `settings` the pipeline of the session's profile after they were
    /// saved: the base profile takes them, a runtime override of the pipeline
    /// no longer applies, and the agent is rebuilt from the session's profile
    /// so its provider and its profile agree. The caller's config was
    /// refreshed by the save that preceded this.
    ///
    /// The agent is rebuilt first, from the state the session would then be
    /// in, so a profile that cannot be applied (a credential that no longer
    /// resolves) leaves the session and the agent as they were. Once the agent
    /// has moved, so does the session; failing to persist the override that
    /// ended is then reported without undoing either.
    pub(super) async fn apply_pipeline(
        &mut self,
        settings: PipelineSettings,
        agent: &mut Agent<Endpoint>,
        store: &mut Store,
    ) -> Result<()> {
        let mut base_profile = self.base_profile.clone();
        base_profile.pipeline = settings;
        let mut overrides = self.overrides.clone();
        overrides.reset_key("pipeline")?;
        let effective = effective_profile(&base_profile, &overrides, self.router.active_model())?;
        agent.switch_profile(effective).await?;
        self.base_profile = base_profile;
        self.overrides = overrides;
        store
            .save_session_overrides(&agent.session, &self.overrides)
            .context("Session overrides could not be saved")
    }

    /// Tell the router about a command that may have changed the model. Only
    /// a change of model is a choice of model, which then stands until the
    /// phase changes; any other setting leaves the phase's role to apply.
    pub(super) fn note_model_choice(&mut self, before: &str, now: &str) {
        if before != now {
            self.router.sync_external_model(now.to_owned());
        }
    }

    /// Start a new conversation in the same session: routing returns to its
    /// initial phase and approvals granted in the old conversation end.
    pub(super) fn reset_for_new_conversation(&mut self) {
        self.router.reset_for_new_conversation();
        self.permissions.clear_session_grants();
    }

    /// Bring the session and the agent into line after a run whose routing
    /// may have moved the agent between profiles. A run that ended on another
    /// endpoint (another profile, or the session's profile moved to another
    /// server) makes it the session's. A run that left the session's endpoint
    /// and came back was put on the router's copy of it, which carries none of
    /// the session's `/set` overrides: the agent is rebuilt from them again.
    pub(super) async fn sync_after_run(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut Store,
        switches_before: usize,
    ) {
        let on_session_endpoint = self
            .router
            .on_active_endpoint(&self.profile_name, &self.base_profile);
        if changes_trust_boundary(on_session_endpoint) {
            let active_name = self.router.active_profile_name().to_owned();
            let base = self
                .config
                .profiles
                .get(&active_name)
                .cloned()
                .unwrap_or_else(|| self.base_profile.clone());
            self.adopt_profile_state(store, &agent.session, active_name, base);
        } else if self.router.profile_switches() != switches_before {
            let restored = match effective_profile(
                &self.base_profile,
                &self.overrides,
                self.router.active_model(),
            ) {
                Ok(profile) => agent.switch_profile(profile).await,
                Err(error) => Err(error),
            };
            if let Err(error) = restored {
                super::report(&error.context("Session settings could not be restored"));
            }
        }
    }
}

/// Handle `/profile [name]`: list profiles or switch active profile mid-session
/// without losing conversation history, session ID, or working reads. A switch
/// to another endpoint ends the session's overrides and approvals
/// ([`changes_trust_boundary`]); naming the profile the session is on reloads
/// it from `config.toml` and keeps them.
pub(super) async fn handle_profile_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let args = split_args(arg_str)?;
    state.refresh_config_from_disk();
    if args.is_empty() {
        print_profile_list(state, agent);
        return Ok(());
    }
    ensure!(args.len() == 1, "Usage: /profile [name]");
    state
        .switch_profile_and_model(agent, store, &args[0], None)
        .await
}

impl SessionState {
    /// Move the session to profile `name`, on `model` when given and else on
    /// the profile's own model: what `/profile` and a `/model` choice of
    /// another profile both do. Another profile, or one that now names another
    /// server, is taken whole, so the session's overrides and approvals end
    /// with the old one and a chosen model is then the session's one override.
    /// `/profile` naming the current profile on the same server reloads it and
    /// keeps both. The router treats the move as the user's
    /// choice, which stands until the phase changes.
    pub(super) async fn switch_profile_and_model(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut Store,
        name: &str,
        model: Option<&str>,
    ) -> Result<()> {
        let (_, target) = self.config.profile(Some(name))?;
        ensure!(
            target.supports_chat(),
            "Profile '{name}' does not support chat (embedding/reranking only)"
        );
        // `/profile` naming the profile the session runs, on the same server,
        // reloads it from config.toml and keeps the overrides and approvals;
        // any other move takes the target whole.
        let same_endpoint = model.is_none() && self.router.on_active_endpoint(name, &target);
        let mut overrides = if same_endpoint {
            self.overrides.clone()
        } else {
            ProfileOverrides::default()
        };
        if let Some(model) = model.filter(|model| *model != target.model) {
            overrides.set_model(model)?;
        }
        let effective = overrides.apply_to(&target)?;
        self.config.check_run(name, &effective)?;

        let previous_name = self.profile_name.clone();
        // Utility calls follow the profile whose routing they are read from.
        let small = target.resolve_small(name, &self.config.profiles)?;
        agent.switch_profile(effective).await?;
        agent.route_utility_to(small)?;
        let fit = agent.context_fit().await;
        if changes_trust_boundary(same_endpoint) {
            self.adopt_profile(store, &agent.session, name.to_owned(), target);
            if !overrides.is_empty() {
                self.overrides = overrides;
                store.save_session_overrides(&agent.session, &self.overrides)?;
            }
        } else {
            self.reload_profile(target);
        }
        self.router
            .sync_external_profile_switch(self.profile_name.clone(), agent.profile.clone());

        let window = agent.effective_context().await;
        let output = agent.fitted_output(window);
        let api_label = agent.profile.api.as_str();
        let fitted_note = if fit.is_some() {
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
        if previous_name == self.profile_name {
            println!(
                "\n  Profile: {} ({summary}) · conversation preserved\n",
                ui::safe(&self.profile_name)
            );
        } else {
            println!(
                "\n  Switched profile: {} → {} ({summary}) · conversation preserved\n",
                ui::safe(&previous_name),
                ui::safe(&self.profile_name)
            );
        }
        Ok(())
    }
}

fn print_profile_list(state: &SessionState, agent: &Agent<Endpoint>) {
    println!();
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
        println!(
            "  {marker} {:<16} {} · {}{badge_text}",
            ui::safe(name),
            profile.api.as_str(),
            ui::safe(shown_model),
        );
    }
    println!("\n  Usage: /profile <name>\n");
}

/// Handle `/connect [preset [name]]`: list the built-in presets, or add one
/// as a profile through the same function `builder config connect` uses. It
/// does not switch to the new profile; `/profile` does.
pub(super) fn handle_connect_command(arg_str: &str, state: &mut SessionState) -> Result<()> {
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 2, "Usage: /connect [preset [name]]");
    let Some(preset) = args.first() else {
        commands::config::print_presets("/connect");
        return Ok(());
    };
    let (preset, name) = state.config.update(&state.config_home, None, |latest| {
        latest.connect_preset(preset, args.get(1).map(String::as_str), false)
    })?;
    state.refresh_config_from_disk();
    println!(
        "\n  {}\n  Switch to it with /profile {}\n",
        commands::config::connect_report(preset, &name),
        ui::safe(&name)
    );
    Ok(())
}

/// Handle `/approval [ask|read-only|trust]`: show or change how this session
/// treats actions that need approval. A session started with `--approval
/// read-only` stays read-only.
pub(super) fn handle_approval_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    state: &SessionState,
) -> Result<()> {
    use clap::ValueEnum;
    let modes: Vec<String> = Approval::value_variants()
        .iter()
        .filter_map(|mode| mode.to_possible_value())
        .map(|value| value.get_name().to_owned())
        .collect();
    let usage = format!("Usage: /approval [{}]", modes.join("|"));
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "{usage}");
    let Some(arg) = args.first() else {
        println!(
            "\n  Approval mode: {}{}\n  {usage}\n",
            super::approval_label(agent.approval),
            if state.approval_locked {
                " (locked: this session started read-only)"
            } else {
                ""
            }
        );
        return Ok(());
    };
    let mode: ApprovalMode = Approval::from_str(arg, true)
        .map_err(|_| anyhow::anyhow!("Unknown approval mode '{arg}'. {usage}"))?
        .into();
    ensure!(
        !state.approval_locked || mode == ApprovalMode::ReadOnly,
        "This session started with --approval read-only, which /approval cannot lift. Restart without it to change the mode."
    );
    agent.approval = mode;
    println!(
        "\n  Approval mode: {}\n",
        super::approval_label(agent.approval)
    );
    Ok(())
}

/// Handle `/plan [on|off|execute|status]`: interactive planning mode with
/// mechanical write/execute blocking and seamless macro-phase handoff.
pub(super) async fn handle_plan_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "Usage: /plan [on|off|execute|status]");
    let next_enabled = match args.first().map(|s| s.to_ascii_lowercase()).as_deref() {
        None => !state.router.plan_mode(),
        Some("on") => true,
        Some("off" | "execute") => false,
        Some("status") => {
            println!(
                "Plan mode is {} (active: {} · {}).",
                if state.router.plan_mode() {
                    "ON"
                } else {
                    "OFF"
                },
                ui::safe(&state.profile_name),
                ui::safe(&agent.profile.model),
            );
            return Ok(());
        }
        Some(other) => {
            bail!("Unknown /plan argument '{other}'. Usage: /plan [on|off|execute|status]")
        }
    };

    state.refresh_config_from_disk();
    let proposal = state.router.propose_plan_mode(next_enabled)?;
    carry_out(agent, store, state, proposal).await?;

    if state.router.plan_mode() {
        println!(
            "\n  Plan mode ON — writes and shell execution are blocked until /plan off ({} · {}).\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
    } else {
        println!(
            "\n  Plan mode OFF — implementation mode active; edits and commands enabled ({} · {}).\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
    }
    Ok(())
}

/// Handle `/escalate [profile]`: explicitly switch to `routing.reviewer` (or a
/// named profile) without touching the local model when it is another profile.
pub(super) async fn handle_escalate_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "Usage: /escalate [profile]");
    state.refresh_config_from_disk();
    let explicit_profile = args.first().map(String::as_str);
    let proposal = state.router.propose_escalation(explicit_profile)?;
    let Some(transition) = carry_out(agent, store, state, proposal).await? else {
        println!(
            "\n  Already on the reviewer: {} · {}\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
        return Ok(());
    };
    println!(
        "\n  Escalated to reviewer: {} · {} ({}) · conversation preserved\n",
        ui::safe(&state.profile_name),
        ui::safe(&agent.profile.model),
        switch_kind(transition.same_endpoint),
    );
    Ok(())
}

/// Carry out a router proposal for `/plan` or `/escalate`: apply its
/// transition through [`Agent::apply_transition`], the same applier a run
/// uses, commit it, and, when the session moved to another profile, make that
/// profile the session's (its overrides and approvals end with the old one). A
/// model swap on the same endpoint keeps both. The proposal is committed only
/// after the switch succeeded, so a refused one leaves router and session as
/// they were.
///
/// When the switch asks a `llama-gate` to load another model, the user is told
/// and may skip the wait with Ctrl+C ([`await_gate_swap`]): the command is then
/// cancelled, and the session stays as it was.
async fn carry_out(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
    proposal: RouteProposal,
) -> Result<Option<RouteTransition>> {
    let transition = proposal.transition().cloned();
    if let Some(transition) = &transition {
        apply_with_progress(agent, transition).await?;
    }
    state.router.commit(proposal)?;
    if let Some(transition) = &transition
        && changes_trust_boundary(transition.same_endpoint)
    {
        let base = state
            .config
            .profiles
            .get(&transition.to_profile)
            .cloned()
            .unwrap_or_else(|| transition.target_profile.clone());
        state.adopt_profile(store, &agent.session, transition.to_profile.clone(), base);
    }
    Ok(transition)
}

/// [`Agent::apply_transition`], with a gate's model load shown and skippable.
async fn apply_with_progress(
    agent: &mut Agent<Endpoint>,
    transition: &RouteTransition,
) -> Result<()> {
    let loads = transition.same_endpoint
        && agent
            .provider
            .gate_status()
            .await
            .is_some_and(|gate| gate.would_load(&transition.to_model));
    if !loads {
        return agent.apply_transition(transition).await;
    }
    match await_gate_swap(&transition.to_model, agent.apply_transition(transition)).await? {
        Some(applied) => applied,
        None => bail!(
            "Cancelled; staying on {}. llama-gate will load that model again before the next request",
            transition.from_model
        ),
    }
}

/// Parse `/rewind [--keep-files]`. Returns `keep_files`.
pub(super) fn parse_rewind_args(command: &str) -> Result<bool> {
    let rest = command.strip_prefix("/rewind").unwrap_or("").trim();
    match rest {
        "" => Ok(false),
        "--keep-files" => Ok(true),
        other => bail!("Unknown /rewind option {other:?}. Usage: /rewind [--keep-files]"),
    }
}

/// Parse `/undo [n]`. Defaults to 1 turn.
pub(super) fn parse_undo_args(command: &str) -> Result<usize> {
    let rest = command.strip_prefix("/undo").unwrap_or("").trim();
    if rest.is_empty() {
        return Ok(1);
    }
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 1 {
        bail!("Usage: /undo [n] (where n is a positive integer number of turns)");
    }
    let turns: usize = parts[0]
        .parse()
        .ok()
        .filter(|&n| n >= 1)
        .context("Usage: /undo [n] (where n is a positive integer number of turns)")?;
    Ok(turns)
}

/// Handle `/rewind [--keep-files]`: restores tracked workspace files by default
/// (opt out with `--keep-files`) and restores the previous prompt into the composer.
pub(super) fn handle_rewind_command(
    command: &str,
    agent: &Agent<Endpoint>,
    store: &mut Store,
    editor: &mut builder::input::Composer,
) -> Result<()> {
    let keep_files = parse_rewind_args(command)?;
    let outcome = UndoManager::new(&agent.workspace).undo_turns(
        store,
        &agent.session,
        1,
        !keep_files,
        true,
    )?;
    editor.set_draft(&outcome.prompt)?;
    if keep_files {
        println!(
            "Last turn archived; previous message restored for editing. Enter sends it. Workspace changes were kept (--keep-files). View originals with /history archived."
        );
    } else if outcome.files.is_empty() {
        println!(
            "Last turn archived; previous message restored for editing. Enter sends it. View originals with /history archived."
        );
    } else {
        println!(
            "Last turn archived; previous message restored for editing. Enter sends it. {} View originals with /history archived.",
            outcome.files.format_summary()
        );
    }
    for warning in &outcome.files.warnings {
        eprintln!("  Warning: {}", ui::safe(warning));
    }
    if outcome.uncertain > 0 {
        eprintln!(
            "An interrupted tool has an uncertain outcome. Inspect the workspace before sending the revised message."
        );
    }
    Ok(())
}

/// Handle `/undo [n]`: restores tracked workspace files from the last `n` turns
/// (default 1) and archives those conversation turns cleanly.
pub(super) fn handle_undo_command(
    command: &str,
    agent: &Agent<Endpoint>,
    store: &mut Store,
) -> Result<()> {
    let turns = parse_undo_args(command)?;
    let outcome =
        UndoManager::new(&agent.workspace).undo_turns(store, &agent.session, turns, true, false)?;
    let label = if outcome.turns_undone == 1 {
        "last turn".to_owned()
    } else {
        format!("last {} turns", outcome.turns_undone)
    };
    println!(
        "Undid {label}. {} View originals with /history archived.",
        outcome.files.format_summary()
    );
    for warning in &outcome.files.warnings {
        eprintln!("  Warning: {}", ui::safe(warning));
    }
    if outcome.uncertain > 0 {
        eprintln!(
            "An interrupted tool has an uncertain outcome. Inspect the workspace before continuing."
        );
    }
    Ok(())
}

pub(super) async fn print_status_panel(
    agent: &Agent<Endpoint>,
    store: &Store,
    state: &SessionState,
    memory_task: Option<&MemoryTask>,
) -> Result<()> {
    let messages = store.messages(&agent.session)?;
    let gate_status = agent.provider.gate_status().await;
    let index_status = builder::code_index::status(store, &agent.workspace)?;
    let coverage = builder::code_index::coverage(
        store,
        &agent.workspace,
        agent.memory.as_ref().map(|memory| memory.embeddings()),
    )?;
    let query_summary = builder::code_index::query_summary(store, &agent.workspace)?;
    let update_mode = memory_task.map_or_else(
        || configured_index_update_mode(&agent.profile),
        MemoryTask::index_update_description,
    );
    let memory_status = memory_task
        .and_then(MemoryTask::memory_status)
        .unwrap_or_else(|| {
            if agent.memory.is_some() {
                "enabled; worker idle or paused".into()
            } else {
                "disabled".into()
            }
        });
    let used = estimate_history_tokens(&messages, &agent.profile);
    let limit = agent.effective_context().await;
    let percent = used.saturating_mul(100) / limit.max(1);
    let pipeline = &agent.profile.pipeline;
    let mut rows = vec![
        ui::panel::section("Context"),
        ui::panel::field("Messages", ui::panel::count(messages.len())),
        ui::panel::field(
            "History",
            format!(
                "{} of {} tokens  {}  {percent}%",
                ui::panel::count(used),
                ui::panel::count(limit),
                ui::panel::meter(percent, 12)
            ),
        ),
        ui::panel::field(
            "Reserved",
            format!(
                "{} output tokens; tool schemas are counted separately",
                ui::panel::count(agent.fitted_output(limit))
            ),
        ),
        ui::panel::field(
            "Compaction",
            if agent.profile.auto_compact {
                format!(
                    "automatic at {}% · originals retained",
                    agent.profile.compact_at_percent
                )
            } else {
                "off · /compact summarizes on request".into()
            },
        ),
        ui::panel::field(
            "State",
            if pending(&messages) {
                "paused; send a follow-up, /retry, /cancel, or /rewind"
            } else {
                "ready"
            },
        ),
        ui::panel::section("Session"),
        ui::panel::field(
            "Profile",
            if state.overrides.get("model").is_some() {
                format!(
                    "{} · {} (override; config: {})",
                    ui::safe(&state.profile_name),
                    ui::safe(&agent.profile.model),
                    ui::safe(&state.base_profile.model),
                )
            } else {
                format!(
                    "{} · {}",
                    ui::safe(&state.profile_name),
                    ui::safe(&agent.profile.model)
                )
            },
        ),
        ui::panel::field(
            "Approval",
            match agent.approval {
                ApprovalMode::Ask => "approve changes",
                ApprovalMode::ReadOnly => "read only",
                ApprovalMode::Trust => "auto · all tools approved",
            },
        ),
        ui::panel::field(
            "Rounds per run",
            agent
                .max_rounds
                .map_or("until done".to_owned(), |rounds| rounds.to_string()),
        ),
        ui::panel::field("Workspace", ui::short_path(agent.workspace.root())),
        ui::panel::field("Storage", ui::short_path(&state.home)),
    ];
    if state.router.plan_mode() {
        rows.push(ui::panel::field(
            "Mode",
            "plan (writes & shell blocked; /plan off to execute)",
        ));
    }
    if state.router.is_configured() {
        rows.push(ui::panel::field(
            "Routing",
            format!(
                "phase: {} · {} model swap{} · {} profile switch{}",
                state.router.phase(),
                state.router.model_swaps(),
                if state.router.model_swaps() == 1 {
                    ""
                } else {
                    "s"
                },
                state.router.profile_switches(),
                if state.router.profile_switches() == 1 {
                    ""
                } else {
                    "es"
                },
            ),
        ));
    }
    if let Some(session_allows) = state.permissions.session_summary() {
        rows.push(ui::panel::field(
            "Session allows",
            ui::safe(&session_allows),
        ));
    }
    if !state.overrides.is_empty() {
        let list: Vec<String> = state
            .overrides
            .iter()
            .map(|(key, action)| builder_core::config::describe_override(&key, &action))
            .collect();
        rows.push(ui::panel::field("Overrides", ui::safe(&list.join(", "))));
    }
    if let Some(gate) = &gate_status
        && let Some(row) = builder::presentation::format_gate_status_row(gate)
    {
        rows.push(ui::panel::field("llama-gate", ui::safe(&row)));
        if !gate.switcher_models.is_empty() && agent.profile.idle_timeout_secs < 240 {
            rows.push(ui::panel::field(
                "Timeout tip",
                format!(
                    "idle_timeout_secs={}s (< 240s); /set idle_timeout_secs=300 avoids cold-swap timeouts",
                    agent.profile.idle_timeout_secs
                ),
            ));
        }
    }
    rows.push(ui::panel::section("Code index"));
    match index_status {
        None => rows.push(ui::panel::field("Build", "not built yet")),
        Some(status) => {
            rows.push(ui::panel::field(
                "Build",
                format!(
                    "generation {} · {} files · {} chunks{}",
                    status.generation,
                    ui::panel::count(status.files),
                    ui::panel::count(status.chunks),
                    coverage
                        .map(|(indexed, total)| format!(" · semantic {indexed}/{total}"))
                        .unwrap_or_default()
                ),
            ));
            rows.push(ui::panel::field(
                "State",
                format!(
                    "{} · {} skipped · refreshed {}",
                    ui::safe(&status.status),
                    status.skipped,
                    ui::safe(&status.completed_at)
                ),
            ));
            rows.push(ui::panel::field("Updates", ui::safe(&update_mode)));
            rows.push(ui::panel::field(
                "Queries",
                format!(
                    "{} · {} abstained · {} stale suppressed · {}ms average",
                    query_summary.queries,
                    query_summary.abstentions,
                    query_summary.stale_suppressions,
                    query_summary.average_elapsed_ms
                ),
            ));
        }
    }
    rows.extend([
        ui::panel::section("Memory"),
        ui::panel::field("Status", ui::safe(&memory_status)),
        ui::panel::section("Guards"),
        ui::panel::field(
            "Progress",
            format!(
                "focus after {} tool calls; tool-free conclusion at {}; full context preserved",
                pipeline.progress_check_calls,
                pipeline.max_no_progress_calls()
            ),
        ),
        ui::panel::field(
            "Failures",
            format!(
                "recovery guidance after {} consecutive failures",
                pipeline.failure_check_calls
            ),
        ),
        ui::panel::field(
            "Tool limits",
            format!(
                "{} per response; {} completed identical shell calls",
                pipeline.tool_calls_per_response, pipeline.identical_shell_calls
            ),
        ),
    ]);
    println!(
        "\n{}",
        ui::panel::render(
            "Status",
            &format!(
                "session {}",
                agent.session.chars().take(8).collect::<String>()
            ),
            &rows,
            ui::panel::width()
        )
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::overrides::handle_model_command;
    use super::super::permissions::ApprovalChoice;
    use super::*;
    use builder::agent::ApprovalMode;
    use builder_core::{
        config::{RoleRouting, RoleTarget},
        protocol::{Message, Role},
    };
    use builder_tools::Workspace;

    struct Session {
        agent: Agent<Endpoint>,
        store: Store,
        state: SessionState,
        _home: tempfile::TempDir,
    }

    /// A session on profile `local` whose planner is another model.
    fn session_with_planner() -> Session {
        let mut session = session_with_reviewer();
        let mut local = session.state.config.profiles["local"].clone();
        local.routing.planner = Some(RoleTarget {
            profile: None,
            model: Some("planner-model".into()),
        });
        session
            .state
            .config
            .profiles
            .insert("local".into(), local.clone());
        session
            .state
            .router
            .sync_external_profile_switch("local".into(), local);
        session.state.router.reset_for_new_conversation();
        session
    }

    /// A session on profile `local` whose reviewer is the profile `cloud`.
    fn session_with_reviewer() -> Session {
        let home = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(home.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("s", "local", home.path(), "system").unwrap();
        store
            .append(&session, &Message::text(Role::User, "hello"))
            .unwrap();
        let cloud = Profile {
            model: "cloud-model".into(),
            ..Profile::default()
        };
        let local = Profile {
            model: "local-model".into(),
            routing: RoleRouting {
                reviewer: Some(RoleTarget {
                    profile: Some("cloud".into()),
                    model: None,
                }),
                ..RoleRouting::default()
            },
            ..Profile::default()
        };
        let mut config = Config::default();
        config.profiles.insert("local".into(), local.clone());
        config.profiles.insert("cloud".into(), cloud);
        let state = SessionState::new(
            "local".into(),
            home.path().into(),
            home.path().into(),
            config,
            &PermissionsConfig::default(),
            local.clone(),
            ProfileOverrides::default(),
            &local,
        );
        let agent = Agent {
            extensions: None,
            provider: Endpoint::new(local.clone()).unwrap(),
            memory: None,
            profile: local,
            workspace,
            session,
            approval: ApprovalMode::Ask,
            max_rounds: None,
            utility: None,
        };
        Session {
            agent,
            store,
            state,
            _home: home,
        }
    }

    fn grant_edits(state: &mut SessionState) {
        let edit = builder_tools::Action::EditFile {
            path: "a.rs".into(),
            old: "a".into(),
            new: "b".into(),
        };
        state
            .permissions
            .authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);
        assert!(state.permissions.session_summary().is_some());
    }

    #[test]
    fn the_router_reads_its_roles_from_the_profile_the_stack_resolved() {
        let home = tempfile::tempdir().unwrap();
        let stored = Profile::default();
        // What a trusted project's `[routing]` becomes in the resolved stack.
        let mut overrides = ProfileOverrides::default();
        overrides
            .parse_and_apply("routing.reviewer=project-reviewer")
            .unwrap();
        let mut config = Config::default();
        config.profiles.insert("local".into(), stored.clone());
        let state = SessionState::new(
            "local".into(),
            home.path().into(),
            home.path().into(),
            config,
            &PermissionsConfig::default(),
            stored.clone(),
            overrides.clone(),
            &overrides.apply_to(&stored).unwrap(),
        );
        assert_eq!(
            state
                .router
                .routing()
                .reviewer
                .as_ref()
                .and_then(|t| t.model.as_deref()),
            Some("project-reviewer")
        );
    }

    /// A session on `local`, whose planner is another model, served by a
    /// scripted `llama-gate` that starts on `parent`.
    #[cfg(unix)]
    async fn session_on_gate(gate: &super::super::gate_support::ServedGate) -> Session {
        let mut session = session_with_planner();
        let mut local = session.state.config.profiles["local"].clone();
        local.base_url = gate.url.clone();
        local.model = "parent".into();
        local.stream = false;
        local.routing.planner = Some(RoleTarget {
            profile: None,
            model: Some("child".into()),
        });
        session
            .state
            .config
            .profiles
            .insert("local".into(), local.clone());
        session
            .state
            .router
            .sync_external_profile_switch("local".into(), local.clone());
        session.state.router.reset_for_new_conversation();
        session.state.base_profile = local.clone();
        session.agent.switch_profile(local).await.unwrap();
        session
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_swap_through_a_gate_loads_the_model_before_it_commits() {
        let gate = super::super::gate_support::ServedGate::start(std::time::Duration::ZERO).await;
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_on_gate(&gate).await;

        let proposal = state.router.propose_plan_mode(true).unwrap();
        carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap()
            .expect("a model swap");

        assert_eq!(agent.profile.model, "child");
        assert_eq!(state.router.active_model(), "child");
        assert!(
            gate.log().contains(&"switch:child".to_owned()),
            "{:?}",
            gate.log()
        );
    }

    /// Ctrl+C is process-wide, so a test that sends it makes sure a handler
    /// exists first: a signal nobody listens for would end the test binary.
    #[cfg(unix)]
    async fn ctrl_c_once_the_swap_has_reached_the_gate(
        gate: &super::super::gate_support::ServedGate,
    ) {
        tokio::spawn(tokio::signal::ctrl_c());
        tokio::task::yield_now().await;
        let gate = gate.gate.clone();
        tokio::spawn(async move {
            while !gate
                .log
                .lock()
                .unwrap()
                .contains(&"switch:child".to_owned())
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // The wait for the swap is polling by now.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let pid = std::process::id().to_string();
            std::process::Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap();
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ctrl_c_during_a_command_swap_cancels_the_command_and_leaves_the_session_as_it_was() {
        let gate =
            super::super::gate_support::ServedGate::start(std::time::Duration::from_secs(5)).await;
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_on_gate(&gate).await;
        ctrl_c_once_the_swap_has_reached_the_gate(&gate).await;

        let proposal = state.router.propose_plan_mode(true).unwrap();
        let error = carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("Cancelled"), "{error:#}");
        assert_eq!(agent.profile.model, "parent");
        assert_eq!(state.router.active_model(), "parent");
        assert!(!state.router.plan_mode());
    }

    #[tokio::test]
    async fn the_recovery_a_refused_save_names_reloads_the_profile_and_keeps_the_overrides() {
        use super::super::overrides::handle_set_command;
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state.config.save(&state.config_home).unwrap();
        handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        grant_edits(&mut state);
        // Another process edits the profile the session is based on.
        let config_home = state.config_home.clone();
        Config::default()
            .update(&config_home, None, |latest| {
                *latest = state.config.clone();
                latest.profiles.get_mut("local").unwrap().model = "edited-model".into();
                Ok(())
            })
            .unwrap();

        let error = handle_set_command("save", &mut agent, &mut store, &mut state)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("/profile local"), "{error:#}");
        assert!(!state.overrides.is_empty());

        // The command the message names: a reload, not a switch.
        handle_profile_command("local", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.base_profile.model, "edited-model");
        assert_eq!(agent.profile.model, "edited-model");
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
        assert!(!state.overrides.is_empty());
        assert!(state.permissions.session_summary().is_some());

        handle_set_command("save", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        let saved = Config::load(&config_home).unwrap();
        assert_eq!(saved.profiles["local"].completion.temperature, Some(0.2));
        assert!(state.overrides.is_empty());
    }

    #[tokio::test]
    async fn switching_to_another_profile_with_the_profile_command_ends_overrides_and_approvals() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state.config.save(&state.config_home).unwrap();
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        grant_edits(&mut state);

        handle_profile_command("cloud", &mut agent, &mut store, &mut state)
            .await
            .unwrap();

        assert_eq!(state.profile_name, "cloud");
        assert!(state.overrides.is_empty());
        assert_eq!(state.permissions.session_summary(), None);
        assert_eq!(agent.profile.completion.temperature, None);
    }

    #[tokio::test]
    async fn a_run_that_crosses_to_the_session_profile_moved_to_another_server_ends_the_overrides()
    {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        let proposal = state.router.propose_escalation(None).unwrap();
        carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "cloud");
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        let switches = state.router.profile_switches();
        // The profile the session is on moves to another server on disk.
        let mut profiles = state.config.profiles.clone();
        profiles.get_mut("cloud").unwrap().base_url = "http://127.0.0.1:9/v1".into();
        state.router.refresh_profiles(profiles.clone());
        state.config.profiles = profiles;

        // Inside a run: to that endpoint, under the same name.
        let proposal = state.router.propose_escalation(Some("cloud")).unwrap();
        route_like_a_run(&mut agent, &mut state, proposal).await;
        state.sync_after_run(&mut agent, &mut store, switches).await;

        assert_eq!(state.profile_name, "cloud");
        assert_eq!(state.base_profile.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(agent.profile.base_url, "http://127.0.0.1:9/v1");
        assert!(state.overrides.is_empty());
    }

    #[tokio::test]
    async fn pipeline_settings_that_cannot_be_applied_change_neither_the_session_nor_the_store() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state
            .overrides
            .apply_pipeline_assignments(&["subagents=false".into()])
            .unwrap();
        store
            .save_session_overrides(&agent.session, &state.overrides)
            .unwrap();
        // A credential that no longer resolves: the profile cannot be applied.
        state.base_profile.api_key_env = Some("BUILDER_TEST_UNSET_PIPELINE_KEY_55120".into());
        let before = (state.base_profile.clone(), state.overrides.clone());
        let agent_before = agent.profile.clone();
        let mut settings = before.0.pipeline.clone();
        settings.planning = !settings.planning;

        let error = state
            .apply_pipeline(settings, &mut agent, &mut store)
            .await
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("BUILDER_TEST_UNSET_PIPELINE_KEY_55120"),
            "{error:#}"
        );
        assert_eq!(
            serde_json::to_value(&state.base_profile).unwrap(),
            serde_json::to_value(&before.0).unwrap()
        );
        assert_eq!(state.overrides, before.1);
        assert_eq!(
            serde_json::to_value(&agent.profile).unwrap(),
            serde_json::to_value(&agent_before).unwrap()
        );
        let stored = store
            .session_overrides(&agent.session, &state.base_profile)
            .unwrap()
            .0;
        assert_eq!(stored, before.1);
    }

    #[tokio::test]
    async fn a_proposal_that_cannot_be_resolved_leaves_router_and_state_untouched() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        // The reviewer's profile was edited out of the config.
        state.config.profiles.remove("cloud");
        state.router.refresh_profiles(state.config.profiles.clone());
        let error = state.router.propose_escalation(None).unwrap_err();
        assert!(
            format!("{error:#}").contains("'cloud' does not exist"),
            "{error:#}"
        );
        assert_eq!(state.router.active_profile_name(), "local");
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "local-model");
        let _ = (&mut store, &mut agent);
    }

    #[tokio::test]
    async fn a_command_swap_on_the_same_endpoint_keeps_overrides_and_approvals() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        // The reviewer role is another model on the same endpoint.
        let mut local = state.config.profiles["local"].clone();
        local.routing.reviewer = Some(RoleTarget {
            profile: None,
            model: Some("reviewer-model".into()),
        });
        state.config.profiles.insert("local".into(), local.clone());
        state
            .router
            .sync_external_profile_switch("local".into(), local);
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        let effective = state.overrides.apply_to(&state.base_profile).unwrap();
        agent.switch_profile(effective).await.unwrap();
        grant_edits(&mut state);

        let proposal = state.router.propose_escalation(None).unwrap();
        let transition = carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap()
            .expect("a model swap");
        assert!(transition.same_endpoint);
        assert_eq!(agent.profile.model, "reviewer-model");
        // The session's own settings and approvals are for this endpoint and
        // stay with it.
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
        assert!(!state.overrides.is_empty());
        assert!(state.permissions.session_summary().is_some());
        assert_eq!(state.profile_name, "local");
        assert_eq!(state.router.active_model(), "reviewer-model");
    }

    #[tokio::test]
    async fn switching_to_a_profile_whose_references_are_dangling_changes_nothing() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        let mut broken = state.config.profiles["cloud"].clone();
        broken.routing.reviewer = Some(RoleTarget {
            profile: Some("gone".into()),
            model: None,
        });
        // On disk, where `/profile` reads it from.
        state.config.profiles.insert("broken".into(), broken);
        let config_home = state.config_home.clone();
        let staged = state.config.clone();
        state
            .config
            .update(&config_home, None, |latest| {
                *latest = staged;
                Ok(())
            })
            .unwrap();

        let error = handle_profile_command("broken", &mut agent, &mut store, &mut state)
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("'gone'"), "{error:#}");
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "local-model");
    }

    #[test]
    fn a_session_that_starts_on_a_chosen_model_is_not_routed_away_from_it() {
        let Session {
            state: planned,
            _home,
            ..
        } = session_with_planner();
        let mut overrides = ProfileOverrides::default();
        overrides.set_model("my-own-model").unwrap();
        let state = SessionState::new(
            "local".into(),
            planned.home.clone(),
            planned.config_home.clone(),
            planned.config.clone(),
            &planned.config.permissions,
            planned.base_profile.clone(),
            overrides.clone(),
            &overrides.apply_to(&planned.base_profile).unwrap(),
        );

        assert_eq!(state.router.active_model(), "my-own-model");
        let proposal = state
            .router
            .propose_round(builder::agent::RoundSignal::default())
            .unwrap();
        assert!(proposal.transition().is_none());
        // Without the choice, the planner takes the first round.
        let proposal = planned
            .router
            .propose_round(builder::agent::RoundSignal::default())
            .unwrap();
        assert_eq!(proposal.transition().unwrap().to_model, "planner-model");
    }

    /// What a run does at a phase boundary: apply the proposal's switch to the
    /// agent, then commit it.
    async fn route_like_a_run(
        agent: &mut Agent<Endpoint>,
        state: &mut SessionState,
        proposal: RouteProposal,
    ) {
        if let Some(transition) = proposal.transition() {
            agent.apply_transition(transition).await.unwrap();
        }
        state.router.commit(proposal).unwrap();
    }

    #[tokio::test]
    async fn pipeline_settings_that_cannot_be_applied_are_an_error_and_leave_the_agent_as_it_was() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        let before = agent.profile.pipeline.clone();
        let mut broken = before.clone();
        broken.progress_check_calls = 0;

        let error = state
            .apply_pipeline(broken, &mut agent, &mut store)
            .await
            .unwrap_err();

        assert!(!format!("{error:#}").is_empty());
        assert_eq!(agent.profile.pipeline, before, "profile and provider agree");
    }

    #[tokio::test]
    async fn a_run_that_leaves_the_session_profile_and_returns_keeps_the_session_overrides() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        let effective = state.overrides.apply_to(&state.base_profile).unwrap();
        agent.switch_profile(effective).await.unwrap();
        let switches = state.router.profile_switches();

        // Inside one run: to the reviewer's profile and back to the home one.
        let proposal = state.router.propose_escalation(None).unwrap();
        route_like_a_run(&mut agent, &mut state, proposal).await;
        let proposal = state.router.propose_plan_mode(true).unwrap();
        route_like_a_run(&mut agent, &mut state, proposal).await;
        let proposal = state.router.propose_plan_mode(false).unwrap();
        route_like_a_run(&mut agent, &mut state, proposal).await;
        assert_eq!(state.router.active_profile_name(), "local");

        state.sync_after_run(&mut agent, &mut store, switches).await;

        // The agent and the session agree: the session's own settings apply.
        assert_eq!(state.profile_name, "local");
        assert!(!state.overrides.is_empty());
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
    }

    #[tokio::test]
    async fn a_command_switch_to_another_profile_takes_it_whole_and_ends_overrides_and_approvals() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        grant_edits(&mut state);

        let proposal = state.router.propose_escalation(None).unwrap();
        let transition = carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap()
            .expect("a profile switch");
        assert!(!transition.same_endpoint);
        assert_eq!(agent.profile.model, "cloud-model");
        assert_eq!(agent.profile.completion.temperature, None);
        assert_eq!(state.profile_name, "cloud");
        assert_eq!(state.base_profile.model, "cloud-model");
        assert!(state.overrides.is_empty());
        assert_eq!(state.permissions.session_summary(), None);
    }

    #[tokio::test]
    async fn a_command_that_moves_a_same_named_profile_to_another_endpoint_ends_overrides_and_approvals()
     {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        let proposal = state.router.propose_escalation(None).unwrap();
        carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "cloud");
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        grant_edits(&mut state);

        // The profile the session is on was edited on disk to another server.
        let mut profiles = state.config.profiles.clone();
        profiles.get_mut("cloud").unwrap().base_url = "http://127.0.0.1:9/v1".into();
        state.router.refresh_profiles(profiles.clone());
        state.config.profiles = profiles;
        let proposal = state.router.propose_escalation(Some("cloud")).unwrap();
        let transition = carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap()
            .expect("another endpoint is a switch");

        // Same name, other endpoint: the trust boundary changed all the same.
        assert!(!transition.same_endpoint);
        assert_eq!(transition.to_profile, state.profile_name);
        assert_eq!(state.base_profile.base_url, "http://127.0.0.1:9/v1");
        assert!(state.overrides.is_empty());
        assert_eq!(state.permissions.session_summary(), None);
    }

    #[test]
    fn only_a_changed_model_is_a_model_choice_so_other_settings_leave_routing_alone() {
        use builder::agent::MacroPhase;
        let Session { mut state, .. } = session_with_planner();
        // `/set temperature 0.2` in a fresh conversation: the model is the
        // same, so the planner role still applies on the first round.
        state.note_model_choice("local-model", "local-model");
        let proposal = state
            .router
            .propose_round(builder::agent::RoundSignal::default())
            .unwrap();
        assert_eq!(proposal.transition().unwrap().to_model, "planner-model");
        // `/model other` is a choice, and the router leaves it alone.
        state.note_model_choice("local-model", "other");
        let proposal = state
            .router
            .propose_round(builder::agent::RoundSignal::default())
            .unwrap();
        assert!(proposal.transition().is_none());
        assert_eq!(state.router.phase(), MacroPhase::Plan);
        assert_eq!(state.router.active_model(), "other");
    }

    #[tokio::test]
    async fn typed_model_text_moves_to_a_named_profile_or_stays_on_this_one() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        state.config.save(&state.config_home).unwrap();
        let edit = builder_tools::Action::EditFile {
            path: "a.rs".into(),
            old: "a".into(),
            new: "b".into(),
        };
        state
            .permissions
            .authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);

        // A prefix that is no profile belongs to the id: still local, one override.
        handle_model_command(
            "meta-llama/llama-3",
            true,
            &mut agent,
            &mut store,
            &mut state,
        )
        .await
        .unwrap();
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "meta-llama/llama-3");
        assert!(state.overrides.get("model").is_some());
        assert!(state.permissions.session_summary().is_some());

        // `<profile>/<model>` moves the session whole to that profile.
        handle_model_command("cloud/special", true, &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "cloud");
        assert_eq!(state.base_profile.model, "cloud-model");
        assert_eq!(agent.profile.model, "special");
        assert_eq!(state.overrides.len(), 1, "only the chosen model");
        assert_eq!(state.permissions.session_summary(), None);
        assert_eq!(state.router.active_profile_name(), "cloud");
        let (saved, _) = store
            .session_overrides(&agent.session, &state.base_profile)
            .unwrap();
        assert_eq!(saved, state.overrides);

        // `<profile>/` is that profile's own model, with no override.
        handle_model_command("local/", true, &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "local-model");
        assert!(state.overrides.is_empty());

        // Saving is for the current profile, so it cannot ride on another's model.
        let error =
            handle_model_command("cloud/x --save", true, &mut agent, &mut store, &mut state)
                .await
                .unwrap_err();
        assert!(error.to_string().contains("--save"), "{error}");
        assert_eq!(state.profile_name, "local");
    }

    #[test]
    fn connect_adds_a_preset_as_a_profile_and_never_replaces_one() {
        let Session {
            mut state, _home, ..
        } = session_with_reviewer();
        state.config.save(&state.config_home).unwrap();
        handle_connect_command("", &mut state).unwrap();
        handle_connect_command("ollama home", &mut state).unwrap();
        assert!(state.config.profiles.contains_key("home"));
        // On disk, not only in memory.
        assert!(
            Config::load(&state.config_home)
                .unwrap()
                .profiles
                .contains_key("home")
        );
        assert_eq!(state.profile_name, "local", "connecting does not switch");

        let error = handle_connect_command("lmstudio home", &mut state).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(
            state.config.profiles["home"].base_url,
            "http://localhost:11434/v1"
        );
        assert!(handle_connect_command("nonesuch", &mut state).is_err());
        assert!(handle_connect_command("a b c", &mut state).is_err());
    }

    #[test]
    fn approval_changes_the_mode_unless_the_session_started_read_only() {
        let Session {
            mut agent,
            mut state,
            _home,
            ..
        } = session_with_reviewer();
        handle_approval_command("", &mut agent, &state).unwrap();
        for (text, mode) in [
            ("trust", ApprovalMode::Trust),
            ("READ-ONLY", ApprovalMode::ReadOnly),
            ("ask", ApprovalMode::Ask),
        ] {
            handle_approval_command(text, &mut agent, &state).unwrap();
            assert_eq!(agent.approval, mode);
        }
        let error = handle_approval_command("auto", &mut agent, &state).unwrap_err();
        assert!(
            format!("{error}").contains("ask|read-only|trust"),
            "{error}"
        );
        assert!(handle_approval_command("trust ask", &mut agent, &state).is_err());

        state.approval_locked = true;
        agent.approval = ApprovalMode::ReadOnly;
        for text in ["ask", "trust"] {
            let error = handle_approval_command(text, &mut agent, &state).unwrap_err();
            assert!(error.to_string().contains("cannot lift"), "{error}");
            assert_eq!(agent.approval, ApprovalMode::ReadOnly);
        }
        handle_approval_command("read-only", &mut agent, &state).unwrap();
    }

    #[test]
    fn adopting_a_profile_replaces_base_overrides_and_session_grants() {
        let Session {
            agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state.overrides.set_model("override-model").unwrap();
        store
            .save_session_overrides(&agent.session, &state.overrides)
            .unwrap();
        let edit = builder_tools::Action::EditFile {
            path: "a.rs".into(),
            old: "a".into(),
            new: "b".into(),
        };
        state
            .permissions
            .authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);
        assert!(state.permissions.session_summary().is_some());

        let cloud = Profile {
            model: "cloud-model".into(),
            ..Profile::default()
        };
        state.adopt_profile(&mut store, &agent.session, "cloud".into(), cloud);

        assert_eq!(state.profile_name, "cloud");
        assert_eq!(state.base_profile.model, "cloud-model");
        assert!(state.overrides.is_empty());
        assert!(
            store
                .session_overrides(&agent.session, &state.base_profile)
                .unwrap()
                .0
                .is_empty()
        );
        assert_eq!(state.permissions.session_summary(), None);
    }

    #[test]
    fn parse_rewind_and_undo_args_validate_flags_and_counts() {
        assert!(!parse_rewind_args("/rewind").unwrap());
        assert!(parse_rewind_args("/rewind --keep-files").unwrap());
        assert!(parse_rewind_args("/rewind --unknown").is_err());

        assert_eq!(parse_undo_args("/undo").unwrap(), 1);
        assert_eq!(parse_undo_args("/undo 3").unwrap(), 3);
        assert!(parse_undo_args("/undo 0").is_err());
        assert!(parse_undo_args("/undo -1").is_err());
        assert!(parse_undo_args("/undo abc").is_err());
        assert!(parse_undo_args("/undo 1 2").is_err());
    }

    #[tokio::test]
    async fn rewind_restores_files_by_default_and_keep_files_preserves_disk() {
        use builder_core::store::TurnFileCheckpointInput;
        use builder_tools::Action;

        let home = tempfile::tempdir().unwrap();
        let workspace_dir = tempfile::tempdir().unwrap();
        std::fs::write(workspace_dir.path().join("note.txt"), "original\n").unwrap();

        let workspace = Workspace::unenforced(workspace_dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("rewind-cmd", "local", workspace_dir.path(), "system")
            .unwrap();
        let profile = Profile {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "test".into(),
            ..Profile::default()
        };
        let agent = Agent {
            extensions: None,
            provider: Endpoint::new(profile.clone()).unwrap(),
            memory: None,
            profile,
            workspace: workspace.clone(),
            session: session.clone(),
            approval: ApprovalMode::Trust,
            max_rounds: None,
            utility: None,
        };

        // Turn 1: edit note.txt
        store
            .append(&session, &Message::text(Role::User, "first edit"))
            .unwrap();
        let t1 = store.latest_user_seq(&session).unwrap();
        workspace
            .inspect(&Action::ReadFile {
                path: "note.txt".into(),
                start_line: None,
                end_line: None,
            })
            .unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "note.txt".into(),
                old: "original".into(),
                new: "turn1".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: t1,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        store
            .append(&session, &Message::text(Role::Assistant, "ok 1"))
            .unwrap();

        // Turn 2: edit note.txt again
        store
            .append(&session, &Message::text(Role::User, "second edit"))
            .unwrap();
        let t2 = store.latest_user_seq(&session).unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "note.txt".into(),
                old: "turn1".into(),
                new: "turn2".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: t2,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        store
            .append(&session, &Message::text(Role::Assistant, "ok 2"))
            .unwrap();

        // `/rewind --keep-files` archives turn 2, restores draft, leaves disk at "turn2\n".
        let mut editor = builder::input::Composer::default();
        handle_rewind_command("/rewind --keep-files", &agent, &mut store, &mut editor).unwrap();
        assert_eq!(
            store.composer_draft(&session).unwrap().as_deref(),
            Some("second edit")
        );
        assert_eq!(
            std::fs::read_to_string(workspace_dir.path().join("note.txt")).unwrap(),
            "turn2\n"
        );

        // Default `/rewind` archives turn 1 and restores note.txt back to "original\n".
        handle_rewind_command("/rewind", &agent, &mut store, &mut editor).unwrap();
        assert_eq!(
            store.composer_draft(&session).unwrap().as_deref(),
            Some("first edit")
        );
        assert_eq!(
            std::fs::read_to_string(workspace_dir.path().join("note.txt")).unwrap(),
            "original\n"
        );
    }
}
