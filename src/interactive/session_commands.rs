//! Interactive session-control commands: `/profile`, `/plan`, `/escalate`, `/undo`,
//! `/rewind`, and `/status`.
//!
//! Extracted from `interactive::run` so session state transitions, profile
//! switching, macro-phase routing, and status rendering stay orthogonal and
//! easy to test independently of the terminal event loop.

use super::{
    maintenance::{MemoryTask, configured_index_update_mode},
    overrides::{prewarm_gate_if_needed, split_args},
    permissions::PermissionPolicy,
};
use anyhow::{Context, Result, bail, ensure};
use builder::{
    agent::{
        Agent, ApprovalMode, MacroPhaseRouter, RouteTransition, estimate_history_tokens, pending,
        undo::UndoManager,
    },
    input::model::format_context_compact,
    ui,
};
use builder_core::{
    config::{Api, Config, OverrideAction, Profile, ProfileOverrides},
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
    pub(super) plan_mode: bool,
}

impl SessionState {
    pub(super) fn new(
        profile_name: String,
        home: PathBuf,
        config_home: PathBuf,
        config: Config,
        base_profile: Profile,
        overrides: ProfileOverrides,
    ) -> Self {
        let router = MacroPhaseRouter::new(
            profile_name.clone(),
            base_profile.clone(),
            config.profiles.clone(),
        );
        let permissions = PermissionPolicy::from_config(&config.permissions);
        Self {
            profile_name,
            home,
            config_home,
            config,
            base_profile,
            overrides,
            router,
            permissions,
            plan_mode: false,
        }
    }

    pub(super) fn refresh_config_from_disk(&mut self) {
        if let Ok(latest) = Config::load(&self.config_home) {
            self.router.refresh_profiles(latest.profiles.clone());
            self.config = latest;
        }
    }

    /// Make `name` the session's profile, as when the user switches profiles
    /// or a route transition moves to one: the config profile becomes the
    /// base, runtime overrides described the previous profile and end, and so
    /// do session approvals, which were granted for the previous one.
    ///
    /// In-memory state always moves, matching the already-reconfigured agent. A
    /// failure to persist the cleared overrides is reported as a notice.
    pub(super) fn adopt_profile(
        &mut self,
        store: &mut Store,
        session: &str,
        name: String,
        base_profile: Profile,
    ) {
        self.profile_name = name;
        self.base_profile = base_profile;
        self.permissions.clear_session_grants();
        if !self.overrides.is_empty() {
            self.overrides.clear();
            if let Err(error) = store.save_session_overrides(session, &self.overrides) {
                super::report(&error.context("Session overrides could not be saved"));
            }
        }
    }

    /// Start a new conversation in the same session: routing returns to its
    /// initial phase and approvals granted in the old conversation end.
    pub(super) fn reset_for_new_conversation(&mut self) {
        self.router.reset_for_new_conversation();
        self.permissions.clear_session_grants();
    }

    /// Sync profile state if an automated macro-phase transition switched the
    /// active profile during a run.
    pub(super) fn sync_after_run(&mut self, agent: &Agent<Endpoint>, store: &mut Store) {
        let active_name = self.router.active_profile_name().to_owned();
        if active_name != self.profile_name {
            let base = self
                .config
                .profiles
                .get(&active_name)
                .cloned()
                .unwrap_or_else(|| self.base_profile.clone());
            self.adopt_profile(store, &agent.session, active_name, base);
        }
    }
}

/// Handle `/profile [name]`: list profiles or switch active profile mid-session
/// without losing conversation history, session ID, or working reads.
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
    let target_name = &args[0];
    let target_profile = state
        .config
        .profiles
        .get(target_name)
        .cloned()
        .with_context(|| {
            let names: Vec<&str> = state.config.profiles.keys().map(String::as_str).collect();
            format!(
                "Unknown profile '{target_name}'. Available profiles: {}",
                names.join(", ")
            )
        })?;
    target_profile.validate()?;
    ensure!(
        target_profile.supports_chat(),
        "Profile '{target_name}' does not support chat (embedding/reranking only)"
    );

    let previous_name = state.profile_name.clone();
    let fit = agent.reconfigure_endpoint(target_profile.clone()).await?;
    state.adopt_profile(store, &agent.session, target_name.clone(), target_profile);
    state
        .router
        .sync_external_profile_switch(state.profile_name.clone(), agent.profile.clone());

    let api_label = api_name(agent.profile.api);
    let fitted_note = if fit.is_some() {
        " (server-fitted)"
    } else {
        ""
    };
    if previous_name == state.profile_name {
        println!(
            "\n  Profile: {} ({api_label} · {} · {} ctx{fitted_note} · {} max output) · conversation preserved\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
            ui::panel::count(agent.profile.context_tokens),
            ui::panel::count(agent.profile.max_output_tokens),
        );
    } else {
        println!(
            "\n  Switched profile: {} → {} ({api_label} · {} · {} ctx{fitted_note} · {} max output) · conversation preserved\n",
            ui::safe(&previous_name),
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
            ui::panel::count(agent.profile.context_tokens),
            ui::panel::count(agent.profile.max_output_tokens),
        );
    }
    Ok(())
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
            api_name(profile.api),
            ui::safe(shown_model),
        );
    }
    println!("\n  Usage: /profile <name>\n");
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
        None => !state.plan_mode,
        Some("on") => true,
        Some("off" | "execute") => false,
        Some("status") => {
            println!(
                "Plan mode is {} (active: {} · {}).",
                if state.plan_mode { "ON" } else { "OFF" },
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
    let previous = state.router.clone();
    let proposed = state.router.set_plan_mode(next_enabled);
    apply_router_change(agent, store, state, previous, proposed).await?;
    state.plan_mode = next_enabled;

    if state.plan_mode {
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
/// named profile) with zero local VRAM swaps when crossing profiles.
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
    let previous = state.router.clone();
    let proposed = state.router.escalate(explicit_profile).map(Some);
    let transition = apply_router_change(agent, store, state, previous, proposed)
        .await?
        .context("Escalation proposed no route transition")?;
    let swap_note = if transition.local_vram_swap {
        "1 local VRAM swap"
    } else {
        "0 local VRAM swaps"
    };
    println!(
        "\n  Escalated to reviewer: {} · {} ({swap_note}) · conversation preserved\n",
        ui::safe(&state.profile_name),
        ui::safe(&agent.profile.model),
    );
    Ok(())
}

/// Apply the route transition a router operation proposed. The router has
/// already advanced by the time it proposes, so if the transition cannot be
/// applied the router is put back to `previous`; otherwise it would believe in
/// a swap that never happened and never propose it again. (A peek/commit
/// router API would make the restore unnecessary.)
async fn apply_router_change(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
    previous: MacroPhaseRouter,
    proposed: Result<Option<RouteTransition>>,
) -> Result<Option<RouteTransition>> {
    let applied = match proposed {
        Ok(Some(transition)) => apply_interactive_transition(agent, store, state, &transition)
            .await
            .map(|()| Some(transition)),
        other => other,
    };
    if applied.is_err() {
        state.router = previous;
    }
    applied
}

async fn apply_interactive_transition(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
    transition: &RouteTransition,
) -> Result<()> {
    if transition.local_vram_swap {
        let gate = agent.provider.gate_status().await;
        prewarm_gate_if_needed(&agent.provider, gate.as_ref(), &transition.to_model).await?;
    }
    agent
        .reconfigure_endpoint(transition.target_profile.clone())
        .await?;
    let base = state
        .config
        .profiles
        .get(&transition.to_profile)
        .cloned()
        .unwrap_or_else(|| transition.target_profile.clone());
    state.adopt_profile(store, &agent.session, transition.to_profile.clone(), base);
    Ok(())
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
    let limit = agent.profile.context_tokens;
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
                ui::panel::count(agent.profile.max_output_tokens)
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
    if state.plan_mode {
        rows.push(ui::panel::field(
            "Mode",
            "plan (writes & shell blocked; /plan off to execute)",
        ));
    }
    if state.router.is_configured() {
        rows.push(ui::panel::field(
            "Routing",
            format!(
                "phase: {} · {} local swap{} · {} cloud switch{}",
                state.router.phase(),
                state.router.local_swaps(),
                if state.router.local_swaps() == 1 {
                    ""
                } else {
                    "s"
                },
                state.router.cloud_switches(),
                if state.router.cloud_switches() == 1 {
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
            .map(|(k, action)| match action {
                OverrideAction::Set(v) => format!("{k}={v}"),
                OverrideAction::Unset => format!("{k}=unset"),
            })
            .collect();
        rows.push(ui::panel::field("Overrides", ui::safe(&list.join(", "))));
    }
    if let Some(gate) = &gate_status
        && (!gate.switcher_models.is_empty() || gate.active_model.is_some())
    {
        let mut parts = Vec::new();
        if let Some(active) = &gate.active_model {
            parts.push(format!("active: {}", ui::safe(active)));
        }
        if let Some(target) = &gate.switching_to {
            parts.push(format!("switching -> {}", ui::safe(target)));
        }
        if !gate.switcher_models.is_empty() {
            parts.push(format!("{} switchable", gate.switcher_models.len()));
        }
        if let Some(slots) = gate.total_slots {
            parts.push(format!("{slots} slot{}", if slots == 1 { "" } else { "s" }));
        }
        if let Some(ctx) = gate.per_slot_context {
            parts.push(format_context_compact(ctx));
        }
        rows.push(ui::panel::field("llama-gate", parts.join(" · ")));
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

fn api_name(api: Api) -> &'static str {
    match api {
        Api::OpenAi => "openai",
        Api::Anthropic => "anthropic",
    }
}

#[cfg(test)]
mod tests {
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

    /// A session on profile `local` whose reviewer is the profile `cloud`.
    fn session_with_reviewer() -> Session {
        let home = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(home.path()).unwrap();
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
            local.clone(),
            ProfileOverrides::default(),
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
        };
        Session {
            agent,
            store,
            state,
            _home: home,
        }
    }

    #[tokio::test]
    async fn a_transition_that_cannot_be_applied_leaves_router_and_state_untouched() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();

        let previous = state.router.clone();
        let mut transition = state.router.escalate(None).unwrap();
        assert!(state.router.escalated(), "the router advances on proposal");
        // The endpoint refuses the target (a profile edited since it was resolved).
        transition.target_profile.context_tokens = 0;
        let proposed = Ok(Some(transition));
        let error = apply_router_change(&mut agent, &mut store, &mut state, previous, proposed)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("Context budget"), "{error:#}");
        // The router must not believe the swap happened: it would never retry it.
        assert!(!state.router.escalated());
        assert_eq!(state.router.active_profile_name(), "local");
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "local-model");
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

        let workspace = Workspace::new(workspace_dir.path()).unwrap();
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
