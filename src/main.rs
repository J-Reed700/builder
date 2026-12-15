mod cli;
mod commands;
#[path = "terminal/interactive/mod.rs"]
mod interactive;
use anyhow::{Context, Result, bail, ensure};
use builder::{
    presentation::{format_gate_status_line, format_model_entry_line},
    terminal::{
        input::model::{Current, ModelPick},
        ui,
    },
};
use builder_app::agent::Agent;
use builder_config::{self as config, Config, ProfileOverrides, SessionInputs, TypedFlags};
use builder_core::domain::session::{
    JournalRepository, SessionLocks, SessionRepository, SessionStateRepository,
};
use builder_core::domain::subagent::SubagentRepository;
use builder_provider::Endpoint;
use builder_store::Store;
use builder_tools::{Workspace, WorkspacePolicy};
use clap::Parser;
use cli::{Cli, Command};
use console::style;
use std::io::{self, IsTerminal, Read};

/// The stack Linux and macOS give a main thread. Windows gives it 1 MiB, which
/// the agent's deep futures overflow in a debug build.
const MAIN_STACK: usize = 8 * 1024 * 1024;

fn main() {
    let main = std::thread::Builder::new()
        .name("main".to_owned())
        .stack_size(MAIN_STACK)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("the async runtime starts")
                .block_on(run());
        })
        .expect("the main thread starts");
    if main.join().is_err() {
        // The panic was already reported; exit as a panicking main thread does.
        std::process::exit(101);
    }
}

async fn run() {
    let result = app(Cli::parse()).await;
    // The warm language-server pool is a static and is never dropped.
    builder_tools::code::semantic::shutdown_global_pool().await;
    if let Err(error) = result {
        eprintln!(
            "\n{} {}",
            style("error:").red().bold(),
            ui::safe(&format!("{error:#}"))
        );
        let rejected = error
            .downcast_ref::<builder::remote::connection::Rejected>()
            .is_some();
        std::process::exit(if rejected {
            builder::remote::connection::EXIT_REJECTED
        } else {
            1
        });
    }
}

async fn app(cli: Cli) -> Result<()> {
    let home = config::home(cli.home.clone())?;
    let config_home = config::location::directory(cli.home.as_deref())?;
    if config::location::migrate_legacy(&home, &config_home)? {
        eprintln!(
            "Configuration copied to {}. Existing data and the original config remain in {}.",
            config_home.join("config.toml").display(),
            home.display()
        );
    }
    let (mut config, mut baseline) = Config::load_with_baseline(&config_home)?;
    if let Some(Command::Remote {
        command,
        listen,
        origin,
    }) = &cli.command
    {
        return commands::remote::run(
            &cli,
            command.as_ref(),
            *listen,
            origin.as_ref(),
            home,
            config_home,
        )
        .await;
    }
    commands::config::validate_transient_override_scope(&cli)?;

    if let Some(Command::Config { command }) = &cli.command {
        commands::config::run(command, &cli, &mut config, &mut baseline, &config_home)?;
        return Ok(());
    }
    if let Some(Command::Trust { path, yes }) = &cli.command {
        let workspace = path.as_deref().unwrap_or(&cli.workspace);
        let said = commands::trust::grant(
            &mut config,
            Some(&mut baseline),
            &config_home,
            workspace,
            &mut commands::trust::Prompt {
                yes: *yes,
                can_prompt: commands::trust::may_prompt(
                    io::stdin().is_terminal(),
                    io::stderr().is_terminal(),
                ),
                input: &mut io::stdin().lock(),
                output: &mut io::stderr(),
            },
        )?;
        println!("{}", said.message());
        return Ok(());
    }
    if let Some(Command::Untrust { path }) = &cli.command {
        let workspace = path.as_deref().unwrap_or(&cli.workspace);
        let said =
            commands::trust::revoke(&mut config, Some(&mut baseline), &config_home, workspace)?;
        println!("{said}");
        return Ok(());
    }
    if let Some(Command::Daemon { once, service }) = &cli.command {
        ensure!(
            cli.typed_approval()
                .is_none_or(|mode| mode == builder_app::agent::ApprovalMode::Ask),
            "Daemon permissions are stored per schedule. Use schedule add --allow-writes to authorize tools; --auto and --approval do not apply to the runner."
        );
        if let Some(format) = service {
            print!(
                "{}",
                commands::service::render(
                    *format,
                    &std::env::current_exe()?,
                    cli.home.as_deref(),
                    &home
                )?
            );
            return Ok(());
        }
        let mut store = Store::open(&home)?;
        builder_app::bootstrap::startup::expire_images(&mut store, &config);
        return builder_app::scheduling::serve(&mut store, &home, &config_home, *once, ui::safe)
            .await;
    }
    let mut store = Store::open(&home)?;
    builder_app::bootstrap::startup::expire_images(&mut store, &config);
    if let Some(Command::Schedule(args)) = &cli.command {
        return commands::schedules::handle(
            args,
            &mut store,
            &config,
            &cli.workspace,
            cli.profile.as_deref(),
        );
    }
    match &cli.command {
        Some(Command::Sessions) => {
            commands::sessions::list(&store)?;
            return Ok(());
        }
        Some(Command::Export { session, json }) => {
            commands::sessions::export(&store, session, *json)?;
            return Ok(());
        }
        _ => {}
    }
    if let Some(Command::Memory { command, .. }) = &cli.command {
        commands::memory::run(
            command,
            &cli,
            &mut config,
            &mut baseline,
            &config_home,
            &home,
            &mut store,
        )
        .await?;
        return Ok(());
    }
    let resume = match &cli.command {
        Some(Command::Resume { session }) => Some(match session {
            Some(id) => store.resolve(id)?,
            None => match commands::sessions::pick(&store, cli.plain)? {
                Some(session) => session,
                None => return Ok(()),
            },
        }),
        Some(Command::Run {
            session: Some(id), ..
        }) => Some(store.resolve(id)?),
        _ => None,
    };
    let workspace_dir = resume
        .as_ref()
        .map(|s| s.workspace.as_path())
        .unwrap_or(&cli.workspace);
    let interactive = cli.is_interactive();
    // The one read of the workspace's gated files for this start: the trust
    // prompt, the project settings, the hooks and the MCP servers all use it.
    let mut gate = config::Gate::read(workspace_dir, &config.trusted_workspaces)?;
    if interactive
        && commands::trust::may_prompt(io::stdin().is_terminal(), io::stderr().is_terminal())
    {
        // The one place Builder asks about trust at start; everything else
        // only reports. The review goes to stderr, so both ends must be a
        // terminal or the user would answer a prompt they cannot see.
        commands::trust::offer(&mut config, &mut baseline, &config_home, &mut gate)?;
    }
    // The user's config decides whether this workspace is trusted; a trusted
    // workspace's project settings join the stack, an untrusted one's are
    // ignored (and `Workspace::notices` says so below).
    let diagnosing = matches!(cli.command, Some(Command::Models { .. } | Command::Doctor));
    let resumed_profile = resume.as_ref().map(|s| s.profile.as_str());
    let mut project_problem = false;
    // The one place the active server is asked what it serves, and only for a
    // project's alias that would move `--model` to another profile.
    let (served, served_notice) =
        commands::config::served_for_start(&config, &gate, &cli, resumed_profile).await;
    if let Some(said) = served_notice {
        eprintln!("{said}");
    }
    let (mut stack, _, flags) =
        match commands::config::open_selected_stack(&config, &gate, &cli, resumed_profile, &served)
        {
            Ok(opened) => opened,
            // A broken project file must not take `doctor` and `models` down
            // with it: they run without the project's settings and say so. Only
            // when the same start works without the project's layer is the
            // project at fault; any other error is the user's own and stops here.
            Err(error) if diagnosing => {
                let opened = commands::config::open_selected_stack_ignoring_project(
                    &config,
                    &gate,
                    &cli,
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
    let mut profile_name = stack.name().to_owned();
    // Only the session's own overrides are saved; the project's values and
    // this run's flags are layered over them by `stack.resolve`.
    let mut session_overrides = match &resume {
        Some(saved) => {
            let (restored, warnings) =
                builder_app::bootstrap::startup::resumed_overrides(&mut store, &saved.id, &stack)?;
            for warning in warnings {
                eprintln!("{}", ui::safe(&warning));
            }
            restored
        }
        _ => ProfileOverrides::default(),
    };
    let mut flags = flags;
    let mut resolved = stack.resolve(session_overrides.clone(), &flags)?;
    let mut profile = resolved.profile.clone();
    // Diagnostics report what the profile would trip over; every other command
    // refuses to start on it, before asking the server anything.
    let references = match stack.config().check_run(&profile_name, &profile) {
        Err(error) if diagnosing => Some(error),
        checked => checked.map(|()| None)?,
    };
    // Each profile's failure to build an endpoint is a warning of its own, so
    // an active profile that cannot build one does not stop the listing.
    if let Some(Command::Models { all: true }) = &cli.command {
        return commands::diagnostics::list_all(&stack, &resolved).await;
    }
    let mut provider = Endpoint::new(profile.clone())?;
    if cli.model.is_some()
        && !cli.pick_model
        && let Some(canonical) = provider.resolve_model(&profile.model).await
        && canonical != profile.model
    {
        flags.set_model(&canonical)?;
        resolved = stack.resolve(session_overrides.clone(), &flags)?;
        profile = resolved.profile.clone();
        provider.reconfigure_in_place(&profile).await?;
    }
    // What was typed, and the endpoint it was typed for: a session that moves
    // to another profile keeps only the portable part, and gets all of it
    // back on returning here.
    let typed = TypedFlags::for_stack(flags.clone(), &stack);
    if diagnosing {
        let doctor = matches!(cli.command, Some(Command::Doctor));
        let diagnosis = commands::diagnostics::Diagnosis {
            doctor,
            references: references.as_ref(),
            home: &home,
            config_home: &config_home,
            gate: &gate,
            stack: &stack,
            resolved: &resolved,
        };
        commands::diagnostics::run(diagnosis, &provider, &mut store).await?;
        // `doctor` prints each failure it finds; it must also say so in its
        // exit status, so a script can tell.
        ensure!(
            !doctor || (references.is_none() && !project_problem),
            "doctor found a problem; see the lines marked ✗ above"
        );
        return Ok(());
    }
    ensure!(
        profile.supports_chat(),
        "This profile is for embedding/autocomplete/reranking; select a chat model with --profile"
    );
    if cli.pick_model {
        let catalog = provider.discover_models().await?;
        let plain = cli.plain
            || std::env::var("TERM").is_ok_and(|term| term == "dumb")
            || !io::stdin().is_terminal()
            || !io::stdout().is_terminal();
        if plain {
            if let Some(gate) = &catalog.gate {
                eprintln!("{}", ui::safe(&format_gate_status_line(gate)));
            }
            for entry in &catalog.models {
                println!(
                    "{}",
                    ui::safe(&format_model_entry_line(entry, &profile.model))
                );
            }
            bail!("Interactive terminal required for --pick-model; pass --model <ID> instead");
        }
        let config_model = resolved
            .overrides
            .get("model")
            .map(|_| stack.base().model.as_str());
        let current = Current {
            profile: &profile_name,
            model: &profile.model,
        };
        match interactive::pick_model(
            stack.config(),
            &profile_name,
            &catalog,
            current,
            config_model,
        )
        .await?
        {
            ModelPick::Selected {
                profile: chosen_profile,
                model: chosen,
            } => {
                let same_profile = chosen_profile == profile_name;
                if !same_profile {
                    // Another profile is a different endpoint: the session
                    // starts on it whole, with only the chosen model, the
                    // project's values worked out for it and the flags that
                    // are not about the endpoint the user was looking at.
                    let switched =
                        stack.switched_to(&config, &chosen_profile, Some(&chosen), &typed, None)?;
                    if let Some(said) = switched.dropped_notice(&chosen_profile) {
                        eprintln!("{}", ui::safe(&said));
                    }
                    flags = switched.flags;
                    stack = switched.stack;
                    profile_name = stack.name().to_owned();
                    session_overrides = ProfileOverrides::default();
                }
                session_overrides.set_model(&chosen)?;
                resolved = stack.resolve(session_overrides.clone(), &flags)?;
                profile = resolved.profile.clone();
                if same_profile {
                    provider.reconfigure_in_place(&profile).await?;
                    interactive::prewarm_gate_if_needed(&provider, catalog.gate.as_ref(), &chosen)
                        .await?;
                } else {
                    stack.config().check_run(&profile_name, &profile)?;
                    ensure!(
                        profile.supports_chat(),
                        "Profile '{profile_name}' is for embedding/autocomplete/reranking"
                    );
                    provider = Endpoint::new(profile.clone())?;
                }
            }
            ModelPick::ResetToConfig => {
                let _ = session_overrides.reset_key("model");
                resolved = stack.resolve(session_overrides.clone(), &flags)?;
                profile = resolved.profile.clone();
                provider.reconfigure_in_place(&profile).await?;
            }
            ModelPick::Cancelled => return Ok(()),
        }
    }
    if interactive {
        ensure!(
            io::stdin().is_terminal(),
            "Interactive mode requires a terminal. Use builder run - for piped input."
        );
    }
    let workspace = Workspace::open(
        workspace_dir,
        &gate,
        &config_home,
        WorkspacePolicy::of(stack.config()),
    )?;
    for notice in workspace.notices() {
        eprintln!("  {} {}", style("!").yellow(), ui::safe(&notice));
    }
    // Pictures are attached only where the user named them: `--image`, `/image`,
    // or a path typed or dropped into the composer. Never from text a script
    // or a pipe supplied.
    let initial_images = match &cli.command {
        Some(Command::Run { images, .. } | Command::Chat { images, .. }) => images.clone(),
        _ => Vec::new(),
    };
    let initial_prompt = match &cli.command {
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
    // `--profile`, `--model p/m` or `--pick-model` took a resumed session to
    // another profile: its routing was the old profile's, and ends.
    let moved = resume
        .as_ref()
        .is_some_and(|session| session.profile != profile_name);
    let session = if let Some(session) = resume {
        session.id
    } else {
        let system = builder_app::bootstrap::startup::system_prompt(
            &stack,
            workspace.root(),
            &config_home,
            None,
        );
        store.create(
            initial_prompt.as_deref().unwrap_or("Interactive session"),
            &profile_name,
            workspace.root(),
            &system,
        )?
    };
    let _guard = store.lock(&session)?;
    // The mode typed, else the one the session was left in; saved at once,
    // so a session started read-only stays so however this process ends.
    let approval =
        builder_app::session::starting_approval(cli.typed_approval(), store.approval(&session)?);
    if let Some(notice) = &approval.notice {
        eprintln!("  {}", ui::safe(notice));
    }
    let approval = approval.approval;
    store.save_approval(&session, &approval)?;
    // The record is what `builder resume` reads: the profile that runs, the
    // server it points at and its own overrides, together. That also moves a
    // resumed session that `--profile`, `--model p/m` or `--pick-model` took
    // to another profile.
    builder_app::session::save_record(
        &mut store,
        &session,
        &profile_name,
        stack.base(),
        &session_overrides,
    )?;
    if moved {
        builder_core::domain::routing::RoutingRepository::forget_routing(&mut store, &session)?;
    }
    let max_rounds = cli.max_rounds.map(usize::from);
    let extensions = match builder_app::agent::mcp_bridge::ExtensionRuntime::load(
        Some(&config_home),
        workspace.root(),
        workspace.honored_mcp(),
    ) {
        Ok(ext) => Some(ext),
        Err(error) => {
            eprintln!(
                "  {} extensions unavailable: {}",
                style("!").yellow(),
                ui::safe(&format!("{error:#}"))
            );
            None
        }
    };
    let mut agent = Agent::new(
        provider,
        profile,
        workspace,
        session,
        approval.mode,
        max_rounds,
    )
    .with_memory(builder_app::memory::MemoryRuntime::from_config(&config)?);
    if let Some(ext) = extensions {
        agent = agent.with_extensions(ext);
    }
    let inputs = SessionInputs::shared(&session_overrides, typed.clone());
    agent.route_utility_to(stack.utility_target(
        &config,
        &agent.profile,
        &SessionInputs::read(&inputs),
    )?)?;
    if let Some(fit) = agent.context_fit().await {
        eprintln!("{}", fit.notice());
    }
    if !interactive {
        // A path written in the prompt is just text; `--image` attaches, and
        // one that cannot be used fails the run before anything is sent.
        let prepared = interactive::prepare_images(
            &agent,
            initial_prompt.as_deref().context("Missing prompt")?,
            interactive::Attach::Flags(&initial_images),
        )?;
        let mut router = builder_app::session::router_for(
            &profile_name,
            &agent.profile,
            &config,
            &resolved.overrides,
            builder_app::session::targets::admission(&stack, &config, inputs, None),
        );
        // Where the session's routing stood and which files its model had
        // seen; subagents a stopped process left running are interrupted.
        // Their reports wait for the next interactive resume to deliver them.
        let mut saved = builder_app::session::SavedState::restore(
            &store,
            &agent.session,
            &mut router,
            &agent.workspace,
        )?;
        store.interrupt_subagents(&agent.session, &[])?;
        // The prompt is a new instruction: a paused automated workflow ends
        // once it is saved. Plan mode and a review stand.
        let sent = interactive::submit_prepared(&agent, &mut store, prepared);
        if interactive::in_journal(&sent) {
            router.end_workflow();
        }
        let run_result = match sent {
            Ok(()) => {
                interactive::drive(
                    &mut agent,
                    &mut store,
                    false,
                    &stack.config().permissions,
                    Some(&mut router),
                )
                .await
            }
            Err(error) => Err(error),
        };
        let saved_state = saved.save(
            &mut store,
            &agent.session,
            &router,
            &agent.workspace,
            Some(approval),
        );
        if let Some(ext) = &agent.extensions {
            ext.shutdown().await;
        }
        run_result?;
        saved_state?;
        if let Some(message) = store.messages(&agent.session)?.last() {
            println!("{}", ui::safe(message.content.as_deref().unwrap_or("")));
        }
        eprintln!("Session saved: {}", &agent.session[..8]);
        return Ok(());
    }
    let interactive_result = interactive::run(
        &mut agent,
        &mut store,
        initial_prompt,
        initial_images,
        interactive::SessionOptions {
            home,
            config_home,
            config,
            stack,
            typed,
            overrides: resolved.overrides,
            plain_requested: cli.plain,
            approval_locked: approval.locked,
        },
    )
    .await;
    if let Some(ext) = &agent.extensions {
        ext.shutdown().await;
    }
    interactive_result
}
