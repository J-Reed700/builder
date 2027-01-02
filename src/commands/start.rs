//! Starting a session: `builder`, `chat`, `resume` and `run`, and `models` and
//! `doctor`, which open the same profile to report on it. One pass, a step to
//! each function: the session to resume, the profile it starts on, the
//! session itself, then its agent.

use super::{config, diagnostics, local, sessions, trust};
use crate::cli::{Cli, Command, InputFormat};
use crate::interactive;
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
use builder_app::agent::Agent;
use builder_config::{
    Config, ConfigBaseline, Gate, Profile, ProfileOverrides, Resolved, SessionInputs, Stack,
    TypedFlags,
};
use builder_core::domain::session::{
    Session, SessionLocks, SessionRepository, SessionStateRepository,
};
use builder_provider::{
    Endpoint,
    local_server::{LaunchSpec, LocalServerManager},
};
use builder_store::Store;
use builder_tools::{Workspace, WorkspacePolicy};
use console::style;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};

type StoreLockGuard = <Store as SessionLocks>::Guard;

/// Start the session `cli` asks for, or report on its profile.
pub(crate) async fn run(
    cli: &Cli,
    home: PathBuf,
    config_home: PathBuf,
    mut config: Config,
    mut baseline: ConfigBaseline,
    mut store: Store,
) -> Result<()> {
    let Some(resume) = resumed(cli, &mut store)? else {
        return Ok(());
    };
    let workspace_dir = resume
        .as_ref()
        .map_or_else(|| cli.workspace.clone(), |saved| saved.workspace.clone());
    let interactive = cli.is_interactive();
    let gate = read_workspace_gate(
        &workspace_dir,
        interactive,
        &mut config,
        &mut baseline,
        &config_home,
    )?;
    let diagnosing = matches!(cli.command, Some(Command::Models { .. } | Command::Doctor));
    let selected =
        resolve_selection(cli, &config, &gate, resume.as_ref(), diagnosing, &mut store).await?;

    if diagnosing {
        return run_diagnostics(cli, selected, &home, &config_home, &gate, &mut store).await;
    }

    let launch_dirs = LaunchDirs {
        home,
        config_home,
        workspace_dir,
    };
    let Some(prepared) = open_workspace_and_session(
        cli,
        &launch_dirs,
        &config,
        &gate,
        resume,
        selected,
        &mut store,
    )
    .await?
    else {
        return Ok(());
    };

    launch_agent(
        interactive,
        prepared,
        launch_dirs,
        config,
        cli.plain,
        &mut store,
    )
    .await
}

/// The tools `--allowed-tools` and `--disallowed-tools` leave a run. A name no
/// tool has is an error: `--disallowed-tools Shell` would restrict nothing.
fn tool_filter(
    allowed: &[String],
    disallowed: &[String],
) -> Result<Option<builder_app::agent::ToolFilter>> {
    let filter = builder_app::agent::ToolFilter::from_lists(allowed, disallowed);
    let unknown = filter.iter().flat_map(|filter| filter.unknown_names());
    let problems: Vec<String> = unknown
        .map(|(name, meant)| match meant {
            Some(meant) => format!("'{name}' (did you mean '{meant}'?)"),
            None => format!("'{name}'"),
        })
        .collect();
    ensure!(
        problems.is_empty(),
        "--allowed-tools/--disallowed-tools: no tool is named {}. The tools are {}; an MCP tool is mcp__SERVER__TOOL",
        problems.join(", "),
        builder_tools::TOOL_NAMES.join(", ")
    );
    Ok(filter)
}

struct LaunchDirs {
    home: PathBuf,
    config_home: PathBuf,
    workspace_dir: PathBuf,
}

/// The one read of the workspace's gated files for this start: the trust
/// prompt, the project settings, the hooks and the MCP servers all use it.
fn read_workspace_gate(
    workspace_dir: &Path,
    interactive: bool,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<Gate> {
    let mut gate = Gate::read(workspace_dir, &config.trusted_workspaces)?;
    if interactive && trust::may_prompt(io::stdin().is_terminal(), io::stderr().is_terminal()) {
        // The one place Builder asks about trust at start; everything else
        // only reports. The review goes to stderr, so both ends must be a
        // terminal or the user would answer a prompt they cannot see.
        trust::offer(config, baseline, config_home, &mut gate)?;
    }
    Ok(gate)
}

/// Phase 1 output: selected profile stack, endpoint (except `models --all`),
/// canonicalized model, and portable typed flags.
struct SelectedProfile {
    selection: Selection,
    references: Option<anyhow::Error>,
    provider: Option<Endpoint>,
    typed: TypedFlags,
}

async fn resolve_selection(
    cli: &Cli,
    config: &Config,
    gate: &Gate,
    resume: Option<&Session>,
    diagnosing: bool,
    store: &mut Store,
) -> Result<SelectedProfile> {
    let mut selection = Selection::open(cli, config, gate, resume, diagnosing, store).await?;
    // Diagnostics report what the profile would trip over; every other command
    // refuses to start on it, before asking the server anything.
    let references = match selection
        .stack
        .config()
        .check_run(selection.name(), selection.profile())
    {
        Err(error) if diagnosing => Some(error),
        checked => checked.map(|()| None)?,
    };
    // Each profile's failure to build an endpoint is a warning of its own, so
    // an active profile that cannot build one does not stop `models --all`.
    let provider = if matches!(cli.command, Some(Command::Models { all: true })) {
        None
    } else {
        let mut endpoint = Endpoint::new(selection.profile().clone())?;
        selection.canonical_model(cli, &mut endpoint).await?;
        Some(endpoint)
    };
    // What was typed, and the endpoint it was typed for: a session that moves
    // to another profile keeps only the portable part, and gets all of it
    // back on returning here.
    let typed = TypedFlags::for_stack(selection.flags.clone(), &selection.stack);
    Ok(SelectedProfile {
        selection,
        references,
        provider,
        typed,
    })
}

/// Phase 2: run `builder models` or `builder doctor` against the resolved
/// selection without opening a workspace or session.
async fn run_diagnostics(
    cli: &Cli,
    selected: SelectedProfile,
    home: &Path,
    config_home: &Path,
    gate: &Gate,
    store: &mut Store,
) -> Result<()> {
    if matches!(cli.command, Some(Command::Models { all: true })) {
        return diagnostics::list_all(&selected.selection.stack, &selected.selection.resolved)
            .await;
    }
    let provider = selected
        .provider
        .as_ref()
        .context("Missing endpoint for diagnostics")?;
    let doctor = matches!(cli.command, Some(Command::Doctor));
    let diagnosis = diagnostics::Diagnosis {
        doctor,
        references: selected.references.as_ref(),
        home,
        config_home,
        gate,
        stack: &selected.selection.stack,
        resolved: &selected.selection.resolved,
    };
    diagnostics::run(diagnosis, provider, store).await?;
    // `doctor` prints each failure it finds; it must also say so in its
    // exit status, so a script can tell.
    ensure!(
        !doctor || (selected.references.is_none() && !selected.selection.project_problem),
        "doctor found a problem; see the lines marked ✗ above"
    );
    Ok(())
}

/// Phase 3 output: locked session, equipped agent, initial prompt/images, and
/// any managed local-server interrupt guard.
struct PreparedSession {
    agent: Agent<Endpoint>,
    stack: Stack,
    typed: TypedFlags,
    overrides: ProfileOverrides,
    approval_locked: bool,
    initial_prompt: Option<String>,
    initial_images: Vec<String>,
    sdk: interactive::RunSdkOptions,
    interrupt: Option<local::ExitOnInterrupt>,
    _lock_guard: StoreLockGuard,
}

/// Phase 3: validate interactive chat requirements, open the workspace and
/// session lock, persist initial session metadata, and equip the agent.
async fn open_workspace_and_session(
    cli: &Cli,
    dirs: &LaunchDirs,
    config: &Config,
    gate: &Gate,
    resume: Option<Session>,
    selected: SelectedProfile,
    store: &mut Store,
) -> Result<Option<PreparedSession>> {
    let SelectedProfile {
        mut selection,
        provider,
        typed,
        ..
    } = selected;
    ensure!(
        selection.profile().supports_chat(),
        "This profile is for embedding/autocomplete/reranking; select a chat model with --profile"
    );
    let mut provider = provider.context("Missing endpoint for session start")?;
    if cli.pick_model
        && !selection
            .pick_model(cli, config, &typed, &mut provider)
            .await?
    {
        return Ok(None);
    }
    if cli.is_interactive() {
        ensure!(
            io::stdin().is_terminal(),
            "Interactive mode requires a terminal. Use buildog run - for piped input."
        );
    }
    // Once the model is settled, and before the session that needs it.
    let interrupt = start_local_server(&selection, &provider, &dirs.home).await?;
    let workspace = Workspace::open(
        &dirs.workspace_dir,
        gate,
        &dirs.config_home,
        WorkspacePolicy::of(selection.stack.config()),
    )?;
    for notice in workspace.notices() {
        eprintln!("  {} {}", style("!").yellow(), ui::safe(&notice));
    }
    let (initial_prompt, initial_images) = initial_input(cli)?;
    let (sdk, tool_filter, append_system_prompt) = match &cli.command {
        Some(Command::Run {
            output_format,
            input_format,
            json_schema,
            allowed_tools,
            disallowed_tools,
            append_system_prompt,
            max_budget_usd,
            ..
        }) => (
            interactive::RunSdkOptions {
                output_format: *output_format,
                input_format: *input_format,
                json_schema: json_schema.clone(),
                max_budget_usd: *max_budget_usd,
                append_system_prompt: resume
                    .as_ref()
                    .and_then(|_| append_system_prompt.clone())
                    .filter(|s| !s.trim().is_empty()),
            },
            tool_filter(allowed_tools, disallowed_tools)?,
            append_system_prompt.as_deref(),
        ),
        _ => (interactive::RunSdkOptions::default(), None, None),
    };
    // `--profile`, `--model p/m` or `--pick-model` took a resumed session to
    // another profile: its routing was the old profile's, and ends.
    let moved = resume
        .as_ref()
        .is_some_and(|saved| saved.profile != selection.name());
    let session = match resume {
        Some(saved) => saved.id,
        None => create(
            store,
            &selection,
            &workspace,
            &dirs.config_home,
            initial_prompt.as_deref(),
            append_system_prompt,
        )?,
    };
    let lock_guard = store.lock(&session)?;
    let approval = save_start(cli, store, &session, &selection, moved)?;
    let Selection {
        stack,
        overrides,
        resolved,
        ..
    } = selection;
    let agent = equip_endpoint_agent(
        Agent::new(
            provider,
            resolved.profile.clone(),
            workspace,
            session,
            approval.mode,
            cli.max_rounds.map(usize::from),
        )
        .with_tool_filter(tool_filter),
        config,
        &dirs.config_home,
        &stack,
        &resolved.profile,
        overrides,
        typed.clone(),
    )
    .await?;
    Ok(Some(PreparedSession {
        agent,
        stack,
        typed,
        overrides: resolved.overrides,
        approval_locked: approval.locked,
        initial_prompt,
        initial_images,
        sdk,
        interrupt,
        _lock_guard: lock_guard,
    }))
}

/// Equip an [`Endpoint`]-backed agent with memory, `routing.small` utility
/// routing, trust-gated extensions, and a server `context_fit()` check.
/// Shared between interactive/one-shot sessions (`start.rs`) and `builder acp`
/// (`acp.rs`).
pub(crate) async fn equip_endpoint_agent(
    agent: Agent<Endpoint>,
    config: &Config,
    config_home: &Path,
    stack: &Stack,
    resolved_profile: &Profile,
    overrides: ProfileOverrides,
    typed: TypedFlags,
) -> Result<Agent<Endpoint>> {
    let small = stack.utility_target(
        config,
        resolved_profile,
        &SessionInputs {
            overrides,
            flags: typed,
        },
    )?;
    let (agent, extensions_failed) = agent.equip(config, config_home, small)?;
    if let Some(error) = extensions_failed {
        eprintln!(
            "  {} extensions unavailable: {}",
            style("!").yellow(),
            ui::safe(&format!("{error:#}"))
        );
    }
    if let Some(fit) = agent.context_fit().await {
        eprintln!("{}", fit.notice());
    }
    Ok(agent)
}

/// Phase 4: hand control to the one-shot or interactive session loop and shut
/// down extensions cleanly when an interactive session exits.
async fn launch_agent(
    interactive: bool,
    mut prepared: PreparedSession,
    dirs: LaunchDirs,
    config: Config,
    plain_requested: bool,
    store: &mut Store,
) -> Result<()> {
    let options = interactive::SessionOptions {
        home: dirs.home,
        config_home: dirs.config_home,
        config,
        stack: prepared.stack,
        typed: prepared.typed,
        overrides: prepared.overrides,
        plain_requested,
        approval_locked: prepared.approval_locked,
    };
    // From here on the session answers Ctrl+C.
    drop(prepared.interrupt);
    if !interactive {
        let prompt = prepared.initial_prompt.context("Missing prompt")?;
        return interactive::run_once(
            &mut prepared.agent,
            store,
            &prompt,
            &prepared.initial_images,
            options,
            prepared.sdk,
        )
        .await;
    }
    let result = interactive::run(
        &mut prepared.agent,
        store,
        prepared.initial_prompt,
        prepared.initial_images,
        options,
    )
    .await;
    if let Some(extensions) = &prepared.agent.extensions {
        extensions.shutdown().await;
    }
    result
}

/// Start the managed local server the session runs on, if it has one that is
/// not already up. The guard handles Ctrl+C from then on.
async fn start_local_server(
    selection: &Selection,
    provider: &Endpoint,
    home: &Path,
) -> Result<Option<local::ExitOnInterrupt>> {
    let profile = selection.profile();
    if profile.local_server.is_none() {
        return Ok(None);
    }
    let spec = LaunchSpec::from_profile(profile, Some(home))?;
    let up = LocalServerManager::new(home.to_owned()).attach(&spec).await;
    if up.is_some() {
        provider.ensure_local_ready().await?;
        return Ok(None);
    }
    let (started, interrupt) = local::announce_start(
        selection.name(),
        &profile.model,
        provider.ensure_local_ready(),
    )
    .await?;
    if let Some(running) = started {
        local::report_replaced(&running);
        eprintln!(
            "Local llama-server ready (pid {}, {}).",
            running.pid,
            ui::safe(&running.endpoint)
        );
    }
    Ok(Some(interrupt))
}

/// The session `resume` or `run --session` names, `Some(None)` for a new one,
/// and `None` when the person left the session picker without choosing.
/// When `resume --fork` is passed, clones the chosen session into a new ID.
fn resumed(cli: &Cli, store: &mut Store) -> Result<Option<Option<Session>>> {
    let (target, fork) = match &cli.command {
        Some(Command::Resume {
            session: Some(id),
            fork,
        }) => (Some(store.resolve(id)?), *fork),
        Some(Command::Run {
            session: Some(id), ..
        }) => (Some(store.resolve(id)?), false),
        Some(Command::Resume {
            session: None,
            fork,
        }) => match sessions::pick(store, cli.plain)? {
            Some(session) => (Some(session), *fork),
            None => return Ok(None),
        },
        _ => (None, false),
    };
    if fork && let Some(parent) = target {
        let child_id = store.fork_session(&parent.id, None)?;
        let child = store.session(&child_id)?;
        builder_app::agent::undo::copy_to_fork(store, &child.workspace, &parent.id, &child_id)?;
        eprintln!(
            "  {} {} → {}",
            style("Forked session").dim(),
            ui::short_id(&parent.id),
            ui::short_id(&child.id)
        );
        return Ok(Some(Some(child)));
    }
    Ok(Some(target))
}

/// The first message, from the command line or, for `-`, from stdin, and the
/// pictures `--image` attaches to it. Pictures are attached only where the
/// user named them: `--image`, `/image`, or a path typed or dropped into the
/// composer; never from text a script or a pipe supplied.
fn initial_input(cli: &Cli) -> Result<(Option<String>, Vec<String>)> {
    let images = match &cli.command {
        Some(Command::Run { images, .. } | Command::Chat { images, .. }) => images.clone(),
        _ => Vec::new(),
    };
    let prompt = match &cli.command {
        Some(Command::Run { prompt, .. })
        | Some(Command::Chat {
            prompt: Some(prompt),
            ..
        }) => Some(if prompt == "-" {
            let mut text = String::new();
            io::stdin().read_to_string(&mut text)?;
            text
        } else {
            prompt.clone()
        }),
        _ => None,
    };
    // Checked before a session is made for it.
    if let Some(prompt) = &prompt {
        ensure!(!prompt.trim().is_empty(), "Prompt is empty");
        if matches!(
            cli.command,
            Some(Command::Run {
                input_format: InputFormat::StreamJson,
                ..
            })
        ) {
            interactive::parse_stream_json_prompts(prompt)?;
        }
    }
    Ok((prompt, images))
}

/// A new session on the selected profile, titled by its first message.
fn create(
    store: &mut Store,
    selection: &Selection,
    workspace: &Workspace,
    config_home: &Path,
    prompt: Option<&str>,
    append_system_prompt: Option<&str>,
) -> Result<String> {
    let mut system = builder_app::bootstrap::startup::system_prompt(
        &selection.stack,
        workspace.root(),
        config_home,
        None,
    );
    if let Some(extra) = append_system_prompt
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        system.push_str("\n\n");
        system.push_str(extra);
    }
    store.create(
        prompt.unwrap_or(builder_core::domain::session::UNTITLED),
        selection.name(),
        workspace.root(),
        &system,
    )
}

/// What this start decides about `session`, saved before it runs: its
/// approval mode, and its record, which moves it to the selected profile when
/// it was `moved` there, ending the old profile's routing.
fn save_start(
    cli: &Cli,
    store: &mut Store,
    session: &str,
    selection: &Selection,
    moved: bool,
) -> Result<builder_core::domain::session::SessionApproval> {
    // The mode typed, else the one the session was left in; saved at once,
    // so a session started read-only stays so however this process ends.
    let approval =
        builder_app::session::starting_approval(cli.typed_approval(), store.approval(session)?);
    if let Some(notice) = &approval.notice {
        eprintln!("  {}", ui::safe(notice));
    }
    let approval = approval.approval;
    store.save_approval(session, &approval)?;
    // The record is what `builder resume` reads: the profile that runs, the
    // server it points at and its own overrides, together.
    builder_app::session::save_record(
        store,
        session,
        selection.name(),
        selection.stack.base(),
        &selection.overrides,
    )?;
    if moved {
        builder_core::domain::routing::RoutingRepository::forget_routing(store, session)?;
    }
    Ok(approval)
}

/// The profile a session starts on: the stack the flags and the project
/// select, the session's own overrides on it, and what they resolve to.
struct Selection {
    stack: Stack,
    /// This start's flags, for the stack's endpoint.
    flags: ProfileOverrides,
    /// The session's own overrides: only these are saved; the project's
    /// values and the flags are layered over them by [`Stack::resolve`].
    overrides: ProfileOverrides,
    resolved: Resolved,
    /// The project's settings could not be read, and a diagnosis goes on
    /// without them.
    project_problem: bool,
}

impl Selection {
    /// The profile the flags select, or the one a resumed session was on,
    /// with the overrides it saved.
    async fn open(
        cli: &Cli,
        user: &Config,
        gate: &Gate,
        resume: Option<&Session>,
        diagnosing: bool,
        store: &mut Store,
    ) -> Result<Self> {
        let resumed_profile = resume.map(|saved| saved.profile.as_str());
        // The one place the active server is asked what it serves, and only
        // for a project's alias that would move `--model` to another profile.
        let (served, served_notice) =
            config::served_for_start(user, gate, cli, resumed_profile).await;
        if let Some(said) = served_notice {
            eprintln!("{said}");
        }
        let mut project_problem = false;
        let (stack, _, flags) =
            match config::open_selected_stack(user, gate, cli, resumed_profile, &served) {
                Ok(opened) => opened,
                // A broken project file must not take `doctor` and `models`
                // down with it: they run without the project's settings and
                // say so. Only when the same start works without the
                // project's layer is the project at fault; any other error is
                // the user's own and stops here.
                Err(error) if diagnosing => {
                    let opened = config::open_selected_stack_ignoring_project(
                        user,
                        gate,
                        cli,
                        resumed_profile,
                        &served,
                    )
                    .map_err(|own| own.context("Could not open the selected profile"))?;
                    project_problem = true;
                    let problem = format!("project settings: {error:#}");
                    if matches!(cli.command, Some(Command::Doctor)) {
                        println!("✗ {}", ui::safe(&problem));
                    } else {
                        eprintln!("! {}", ui::safe(&problem));
                    }
                    opened
                }
                Err(error) => return Err(error),
            };
        let overrides = match resume {
            Some(saved) => {
                let (restored, warnings) =
                    builder_app::bootstrap::startup::resumed_overrides(store, &saved.id, &stack)?;
                for warning in warnings {
                    eprintln!("{}", ui::safe(&warning));
                }
                restored
            }
            None => ProfileOverrides::default(),
        };
        let resolved = stack.resolve(overrides.clone(), &flags)?;
        Ok(Self {
            stack,
            flags,
            overrides,
            resolved,
            project_problem,
        })
    }

    fn name(&self) -> &str {
        self.stack.name()
    }

    fn profile(&self) -> &Profile {
        &self.resolved.profile
    }

    /// Resolve the profile again after a change to the stack, the flags or
    /// the overrides.
    fn resolve(&mut self) -> Result<()> {
        self.resolved = self.stack.resolve(self.overrides.clone(), &self.flags)?;
        Ok(())
    }

    /// `--model` as the server names it, where it knows the model by another
    /// name.
    async fn canonical_model(&mut self, cli: &Cli, provider: &mut Endpoint) -> Result<()> {
        if cli.model.is_some()
            && !cli.pick_model
            && let Some(canonical) = provider.resolve_model(&self.profile().model).await
            && canonical != self.profile().model
        {
            self.flags.set_model(&canonical)?;
            self.resolve()?;
            provider.reconfigure_in_place(self.profile()).await?;
        }
        Ok(())
    }

    /// `--pick-model`: the model, and with it maybe another profile, the
    /// person picks from what the servers serve. `false` when they cancelled.
    async fn pick_model(
        &mut self,
        cli: &Cli,
        user: &Config,
        typed: &TypedFlags,
        provider: &mut Endpoint,
    ) -> Result<bool> {
        let catalog = provider.discover_models().await?;
        if is_plain_terminal(cli.plain) {
            if let Some(gate) = &catalog.gate {
                eprintln!("{}", ui::safe(&format_gate_status_line(gate)));
            }
            for entry in &catalog.models {
                println!(
                    "{}",
                    ui::safe(&format_model_entry_line(entry, &self.profile().model))
                );
            }
            bail!("Interactive terminal required for --pick-model; pass --model <ID> instead");
        }
        let config_model = self
            .resolved
            .overrides
            .get("model")
            .map(|_| self.stack.base().model.as_str());
        let current = Current {
            profile: self.name(),
            model: &self.profile().model,
        };
        let picked = interactive::pick_model(
            self.stack.config(),
            self.name(),
            &catalog,
            current,
            config_model,
        )
        .await?;
        match picked {
            ModelPick::Selected {
                profile: chosen_profile,
                model: chosen,
            } => {
                let same_profile = chosen_profile == self.name();
                if !same_profile {
                    // Another profile is a different endpoint: the session
                    // starts on it whole, with only the chosen model, the
                    // project's values worked out for it and the flags that
                    // are not about the endpoint the user was looking at.
                    let switched = self.stack.switched_to(
                        user,
                        &chosen_profile,
                        Some(&chosen),
                        typed,
                        None,
                    )?;
                    if let Some(said) = switched.dropped_notice(&chosen_profile) {
                        eprintln!("{}", ui::safe(&said));
                    }
                    self.flags = switched.flags;
                    self.stack = switched.stack;
                    self.overrides = ProfileOverrides::default();
                }
                self.overrides.set_model(&chosen)?;
                self.resolve()?;
                if same_profile {
                    provider.reconfigure_in_place(self.profile()).await?;
                    interactive::prewarm_gate_if_needed(provider, catalog.gate.as_ref(), &chosen)
                        .await?;
                } else {
                    self.stack.config().check_run(self.name(), self.profile())?;
                    ensure!(
                        self.profile().supports_chat(),
                        "Profile '{}' is for embedding/autocomplete/reranking",
                        self.name()
                    );
                    *provider = Endpoint::new(self.profile().clone())?;
                }
            }
            ModelPick::ResetToConfig => {
                let _ = self.overrides.reset_key("model");
                self.resolve()?;
                provider.reconfigure_in_place(self.profile()).await?;
            }
            ModelPick::Cancelled => return Ok(false),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_list_with_a_name_no_tool_has_is_refused() {
        let list = |names: &[&str]| names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(tool_filter(&[], &[]).unwrap().is_none());
        let filter = tool_filter(&list(&["read_file", "mcp__docs__find"]), &[]);
        assert!(filter.unwrap().unwrap().permits("read_file"));
        let error = tool_filter(&[], &list(&["Shell", "bash"])).unwrap_err();
        let error = error.to_string();
        assert!(
            error.contains("'Shell' (did you mean 'shell'?), 'bash'"),
            "{error}"
        );
    }
}
