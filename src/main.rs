mod cli;
mod commands;
#[path = "terminal/interactive/mod.rs"]
mod interactive;
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_config::{self as config, Config};
use builder_store::Store;
use clap::Parser;
use cli::{Cli, Command};
use console::style;
use std::io::{self, IsTerminal};

/// The stack Linux and macOS give a main thread. Windows gives it 1 MiB, which
/// the agent's deep futures overflow in a debug build.
const MAIN_STACK: usize = 8 * 1024 * 1024;

/// End quietly when what reads the output has closed it, as in
/// `buildog sessions | head -1`. The standard library panics on that write.
fn exit_on_closed_pipe() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let closed = panic
            .payload()
            .downcast_ref::<String>()
            .is_some_and(|said| {
                said.starts_with("failed printing to std")
                    && (said.contains("Broken pipe") || said.contains("pipe is being closed"))
            });
        if closed {
            // What a shell shows for a program that SIGPIPE ended.
            std::process::exit(141);
        }
        report(panic);
    }));
}

fn main() {
    exit_on_closed_pipe();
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
    let cli = Cli::parse();
    let (format, started) = (cli.output_format(), std::time::Instant::now());
    let result = app(cli).await;
    // The warm language-server pool is a static and is never dropped.
    builder_tools::code::semantic::shutdown_global_pool().await;
    if let Err(error) = result {
        // A run that never got to its first message still owes its reader a
        // result on stdout.
        if !error.is::<interactive::Reported>() {
            interactive::Failure {
                error: &error,
                session: None,
                text: "",
                duration_ms: started.elapsed().as_millis() as u64,
            }
            .print(format);
        }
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
    builder_provider::local_server::set_default_home(home.clone());
    let config_home = config::location::directory(cli.home.as_deref())?;
    if let Some(Command::Migrate(args)) = &cli.command {
        return commands::migrate::run(args, &cli.workspace, &home, &config_home);
    }
    commands::migrate::notice(cli.home.is_some(), &home, &config_home);
    if config::location::migrate_legacy(&home, &config_home)? {
        eprintln!(
            "Configuration copied to {}. Existing data and the original config remain in {}.",
            config_home.join("config.toml").display(),
            home.display()
        );
    }
    let (mut config, mut baseline) = Config::load_with_baseline(&config_home)?;
    ui::theme::start_with_saved(config.theme.as_deref());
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
    // Commands about the configuration, which need no store.
    match &cli.command {
        Some(Command::Config { command }) => {
            return commands::config::run(command, &cli, &mut config, &mut baseline, &config_home);
        }
        Some(Command::Trust { path, yes }) => {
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
        Some(Command::Untrust { path }) => {
            let workspace = path.as_deref().unwrap_or(&cli.workspace);
            let said =
                commands::trust::revoke(&mut config, Some(&mut baseline), &config_home, workspace)?;
            println!("{said}");
            return Ok(());
        }
        Some(Command::Acp) => {
            return commands::acp::run(&cli, home, config_home, config).await;
        }
        Some(Command::Daemon { once, service }) => {
            return daemon(&cli, *once, service.as_ref(), &home, &config_home, &config).await;
        }
        Some(Command::Local { command }) => {
            return commands::local::run(
                command.as_ref(),
                &cli,
                &mut config,
                &mut baseline,
                &config_home,
                &home,
            )
            .await;
        }
        _ => {}
    }
    let mut store = Store::open(&home)?;
    builder_app::bootstrap::startup::expire_images(&mut store, &config);
    // Commands about what the store holds, which start no session.
    match &cli.command {
        Some(Command::Schedule(args)) => commands::schedules::handle(
            args,
            &mut store,
            &config,
            &cli.workspace,
            cli.profile.as_deref(),
        ),
        Some(Command::Sessions) => commands::sessions::list(&store),
        Some(Command::Export { session, json }) => {
            commands::sessions::export(&store, session, *json)
        }
        Some(Command::Memory { command, .. }) => {
            commands::memory::run(
                command,
                &cli,
                &mut config,
                &mut baseline,
                &config_home,
                &home,
                &mut store,
            )
            .await
        }
        _ => commands::start::run(&cli, home, config_home, config, baseline, store).await,
    }
}

/// `builder daemon`: run the scheduled jobs, or print a service definition
/// that runs them.
async fn daemon(
    cli: &Cli,
    once: bool,
    service: Option<&commands::service::ServiceFormat>,
    home: &std::path::Path,
    config_home: &std::path::Path,
    config: &Config,
) -> Result<()> {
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
                home
            )?
        );
        return Ok(());
    }
    let mut store = Store::open(home)?;
    builder_app::bootstrap::startup::expire_images(&mut store, config);
    builder_app::scheduling::serve(&mut store, home, config_home, once, ui::safe).await
}
