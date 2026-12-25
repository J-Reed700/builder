//! `builder local` — manage Builder's shared local `llama-server` daemon and
//! local `.gguf` profile setup.

use crate::cli::{Cli, LocalCommand, LocalSetupArgs};
use anyhow::{Context, Result, bail, ensure};
use builder::terminal::ui;
use builder_config::{Config, ConfigBaseline, Profile};
use builder_provider::local_server::{
    DaemonStatus, DiscoveredModel, LaunchSpec, LocalServerManager, RunningServer, StopOutcome,
    default_model_search_dirs, discover_gguf_models, expand_tilde, resolve_binary,
};
use console::style;
use std::future::Future;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

pub(crate) async fn run(
    command: Option<&LocalCommand>,
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
    home: &Path,
) -> Result<()> {
    match command {
        None | Some(LocalCommand::Status) => status(config, home).await,
        Some(LocalCommand::Start) => start(cli, config, home).await,
        Some(LocalCommand::Stop) => stop(home).await,
        Some(LocalCommand::Logs { lines }) => logs(home, *lines),
        Some(LocalCommand::Models) => list_models(home),
        Some(LocalCommand::Setup(args)) => {
            let profile = cli.profile.as_deref().unwrap_or(DEFAULT_PROFILE);
            setup(profile, args, config, baseline, config_home, home)
        }
    }
}

/// The profile `builder local setup` writes when `--profile` names none.
const DEFAULT_PROFILE: &str = "local";

/// Exits the process on Ctrl+C until dropped, as the terminal would. Once a
/// process has asked for the signal, the system no longer does this itself.
pub(crate) struct ExitOnInterrupt(tokio::task::JoinHandle<()>);

impl Drop for ExitOnInterrupt {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run `start`, which starts the local server for `profile`, saying so, and
/// what became of it. Ctrl+C gives up and stops a server that is still
/// loading; keep the returned guard until something else handles Ctrl+C.
pub(crate) async fn announce_start<T>(
    profile_name: &str,
    model: &str,
    start: impl Future<Output = Result<T>>,
) -> Result<(T, ExitOnInterrupt)> {
    eprintln!(
        "Starting local llama-server for '{}' ({})… ctrl+c cancels",
        ui::safe(profile_name),
        ui::safe(model)
    );
    let started = tokio::select! {
        // In this order, so Ctrl+C is listened for before the server exists:
        // until then it ends Builder at once and would leave the server behind.
        biased;
        _ = tokio::signal::ctrl_c() => bail!("Cancelled; the local llama-server was not started"),
        started = start => started?,
    };
    let guard = ExitOnInterrupt(tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            std::process::exit(130);
        }
    }));
    Ok((started, guard))
}

/// Say which model was stopped to make room for `running`.
pub(crate) fn report_replaced(running: &RunningServer) {
    if let Some(replaced) = &running.replaced {
        eprintln!(
            "Stopped the local llama-server that ran '{}'; no session was using it.",
            ui::safe(replaced)
        );
    }
}

async fn status(config: &Config, home: &Path) -> Result<()> {
    let manager = LocalServerManager::new(home.to_path_buf());
    match manager.status().await? {
        DaemonStatus::Running {
            pid,
            port,
            endpoint,
            model_alias,
            model_path,
            binary_path,
            context_tokens,
            total_slots,
            in_use,
            ..
        } => {
            println!(
                "{} local llama-server running (pid {pid}, port {port})",
                style("✓").green()
            );
            println!("  model:    {}", ui::safe(&model_alias));
            println!("  endpoint: {}", ui::safe(&endpoint));
            println!(
                "  gguf:     {}",
                ui::safe(&model_path.display().to_string())
            );
            println!(
                "  binary:   {}",
                ui::safe(&binary_path.display().to_string())
            );
            if let Some(ctx) = context_tokens {
                let slots = total_slots
                    .map(|s| format!(" · {s} slot{}", if s == 1 { "" } else { "s" }))
                    .unwrap_or_default();
                println!("  context:  {ctx} tokens{slots}");
            }
            println!(
                "  in use:   {}",
                if in_use {
                    "by a Builder session"
                } else {
                    "by no session"
                }
            );
            println!(
                "  log:      {}",
                ui::safe(&manager.log_path().display().to_string())
            );
        }
        DaemonStatus::Stale {
            pid,
            model_alias,
            model_path,
        } => {
            println!(
                "{} the local llama-server is gone (pid {pid}): it crashed, or this computer restarted",
                style("!").yellow()
            );
            print_model(&model_alias, &model_path);
            println!(
                "  `builder local logs` shows its last output; `builder local start` restarts it."
            );
        }
        DaemonStatus::Starting {
            pid,
            model_alias,
            model_path,
        } => {
            println!("… local llama-server is loading its model (pid {pid})");
            print_model(&model_alias, &model_path);
        }
        DaemonStatus::Unresponsive {
            pid,
            model_alias,
            model_path,
        } => {
            println!(
                "{} the local llama-server is running but does not answer (pid {pid})",
                style("!").yellow()
            );
            print_model(&model_alias, &model_path);
            println!(
                "  `builder local stop` stops it; `builder local logs` shows its last output."
            );
        }
        DaemonStatus::Stopped => {
            println!("Local llama-server is stopped.");
            let configured: Vec<&str> = config
                .profiles
                .iter()
                .filter(|(_, p)| p.local_server.is_some())
                .map(|(name, _)| name.as_str())
                .collect();
            if configured.is_empty() {
                println!(
                    "No profile has [profiles.<name>.local_server] configured yet. Run `builder local setup`."
                );
            } else {
                println!(
                    "Configured managed profile(s): {}. Run `builder local start` or `builder --profile {}`.",
                    configured.join(", "),
                    configured[0]
                );
            }
        }
    }
    Ok(())
}

fn print_model(alias: &str, path: &Path) {
    println!("  model:    {}", ui::safe(alias));
    println!("  gguf:     {}", ui::safe(&path.display().to_string()));
}

async fn start(cli: &Cli, config: &Config, home: &Path) -> Result<()> {
    let (profile_name, profile) = select_managed_profile(cli.profile.as_deref(), config)?;
    let manager = LocalServerManager::new(home.to_path_buf());
    let spec = LaunchSpec::from_profile(profile, Some(home))?;
    let running = match manager.attach(&spec).await {
        Some(running) => running,
        None => {
            announce_start(profile_name, &profile.model, manager.ensure_running(&spec))
                .await?
                .0
        }
    };
    report_replaced(&running);
    let verb = if running.reused { "Reused" } else { "Started" };
    println!(
        "{} {verb} local llama-server for '{}' (pid {}, {})",
        style("✓").green(),
        ui::safe(&running.model_alias),
        running.pid,
        ui::safe(&running.endpoint)
    );
    println!(
        "  gguf:   {}",
        ui::safe(&running.model_path.display().to_string())
    );
    println!(
        "  binary: {}",
        ui::safe(&running.binary_path.display().to_string())
    );
    Ok(())
}

async fn stop(home: &Path) -> Result<()> {
    let manager = LocalServerManager::new(home.to_path_buf());
    match manager.stop().await? {
        StopOutcome::Stopped { pid, in_use } => {
            println!(
                "{} Stopped local llama-server (pid {pid}).",
                style("✓").green()
            );
            if in_use {
                println!("  A Builder session was using it; its next message starts it again.");
            }
        }
        StopOutcome::CleanedStale { pid } => {
            println!("The local llama-server had already ended (pid {pid}); cleared its record.");
        }
        StopOutcome::NotRunning => {
            println!("No managed local llama-server is running.");
        }
    }
    Ok(())
}

fn logs(home: &Path, lines: usize) -> Result<()> {
    let manager = LocalServerManager::new(home.to_path_buf());
    let tail = manager.tail_logs(lines);
    if tail.is_empty() {
        println!(
            "No local llama-server logs found at {}.",
            ui::safe(&manager.log_path().display().to_string())
        );
    } else {
        println!("{}", ui::safe(&tail));
    }
    Ok(())
}

fn list_models(home: &Path) -> Result<()> {
    match resolve_binary(None, Some(home)) {
        Ok(binary) => println!(
            "{} llama-server binary: {}",
            style("✓").green(),
            ui::safe(&binary.display().to_string())
        ),
        Err(error) => println!(
            "{} {}",
            style("!").yellow(),
            ui::safe(&format!("{error:#}"))
        ),
    }
    let dirs = default_model_search_dirs(Some(home));
    let models = discover_gguf_models(&dirs);
    if models.is_empty() {
        println!("No local .gguf models found in standard directories.");
        println!("Run `builder local setup /path/to/model.gguf` to configure one.");
        return Ok(());
    }
    println!("Discovered local .gguf models:");
    for model in models {
        let gib = model.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let mmproj = model
            .mmproj_path
            .as_ref()
            .map(|p| {
                format!(
                    "  [vision: {}]",
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
            .unwrap_or_default();
        println!(
            "  {}  ({gib:.2} GiB)  {}{}",
            ui::safe(&model.name),
            ui::safe(&model.path.display().to_string()),
            ui::safe(&mmproj)
        );
    }
    Ok(())
}

/// What `setup` may start from for the profile `name`: a profile that already
/// manages a server, or `None` for a new one. Any other profile is someone's
/// connection to a server of their own, which setup must not take over; the
/// built-in `local` counts as new while nobody has changed it.
fn existing_setup(config: &Config, name: &str) -> Result<Option<Profile>> {
    let Some(profile) = config.profiles.get(name) else {
        return Ok(None);
    };
    if profile.local_server.is_some() {
        return Ok(Some(profile.clone()));
    }
    ensure!(
        toml::to_string(profile)? == toml::to_string(&Profile::default())?,
        "Profile '{name}' already exists and connects to {}, so setup leaves it as it is. Pick another name for the local model: `builder --profile NAME local setup`",
        profile.base_url
    );
    Ok(None)
}

/// A model file to run, and its vision projector if it has one.
struct ChosenModel {
    gguf: PathBuf,
    mmproj: Option<PathBuf>,
}

/// Whether `args` change anything besides the model file.
fn changes_settings(args: &LocalSetupArgs) -> bool {
    args.name.is_some()
        || args.binary.is_some()
        || args.mmproj.is_some()
        || args.ctx_size.is_some()
        || args.gpu_layers.is_some()
        || args.slots.is_some()
        || args.no_kv_quant
        || args.port.is_some()
        || args.default
}

/// `profile` with what the command line gives, and nothing else, changed.
fn configure(
    mut profile: Profile,
    args: &LocalSetupArgs,
    chosen: Option<&ChosenModel>,
    binary: Option<&Path>,
) -> Result<Profile> {
    let mut local = profile.local_server.take().unwrap_or_default();
    let name = args
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(chosen) = chosen
        && local.model_path != chosen.gguf
    {
        local.model_path = chosen.gguf.clone();
        local.mmproj_path = chosen.mmproj.clone();
        profile.model = chosen
            .gguf
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("local-model")
            .to_owned();
    }
    if let Some(name) = name {
        profile.model = name.to_owned();
    }
    if let Some(mmproj) = &args.mmproj {
        local.mmproj_path = Some(existing_file(mmproj, "mmproj")?);
    }
    if let Some(binary) = binary {
        local.binary = Some(binary.to_owned());
    }
    if let Some(ctx_size) = args.ctx_size {
        local.ctx_size = Some(ctx_size);
        // The server reports this window; a ceiling set earlier would hide it.
        profile.context_tokens = None;
    }
    local.gpu_layers = args.gpu_layers.or(local.gpu_layers);
    local.parallel_slots = args.slots.or(local.parallel_slots);
    local.port = args.port.or(local.port);
    if args.no_kv_quant {
        local.kv_cache_quant = false;
    }
    profile.local_server = Some(local);
    profile.validate()?;
    Ok(profile)
}

/// The full path of `raw`, a file the user named as their `what`.
fn existing_file(raw: &Path, what: &str) -> Result<PathBuf> {
    let path = expand_tilde(raw);
    let meta = std::fs::metadata(&path)
        .with_context(|| format!("{what} file not found: {}", path.display()))?;
    ensure!(
        meta.is_file(),
        "The {what} path must be a regular file: {}",
        path.display()
    );
    Ok(dunce::canonicalize(&path).unwrap_or(path))
}

fn setup(
    profile_name: &str,
    args: &LocalSetupArgs,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
    home: &Path,
) -> Result<()> {
    let profile_name = profile_name.trim();
    // Before any question is asked; checked again on what is saved.
    let existing = existing_setup(config, profile_name)?;
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    let chosen = match &args.gguf {
        None if existing.is_some() && changes_settings(args) => None,
        path => {
            let (raw, mmproj) = match path {
                Some(path) => (path.clone(), None),
                None => {
                    ensure!(
                        interactive,
                        "Pass a .gguf model path: `builder local setup /path/to/model.gguf`"
                    );
                    prompt_for_model(home)?
                }
            };
            let gguf = existing_file(&raw, "model")?;
            let mmproj = mmproj
                .map(|path| existing_file(&path, "mmproj"))
                .transpose()?
                .or_else(|| find_sibling_mmproj(&gguf));
            Some(ChosenModel { gguf, mmproj })
        }
    };

    let configured = existing
        .as_ref()
        .and_then(|profile| profile.local_server.as_ref()?.binary.clone());
    let mut binary = args
        .binary
        .as_deref()
        .map(|raw| resolve_binary(Some(raw), Some(home)))
        .transpose()?;
    if binary.is_none()
        && interactive
        && resolve_binary(configured.as_deref(), Some(home)).is_err()
        && let Some(entered) = prompt_for_binary()?
    {
        binary = Some(resolve_binary(Some(&entered), Some(home))?);
    }

    let (profile, warning) = config.update(config_home, Some(baseline), |cfg| {
        let start = existing_setup(cfg, profile_name)?;
        let known = cfg.profiles.contains_key(profile_name);
        let profile = configure(
            start.unwrap_or_default(),
            args,
            chosen.as_ref(),
            binary.as_deref(),
        )?;
        if known {
            cfg.profiles
                .insert(profile_name.to_owned(), profile.clone());
        } else {
            cfg.add_profile(profile_name, profile.clone(), false)?;
        }
        if args.default {
            cfg.default_profile = profile_name.to_owned();
        }
        Ok(profile)
    })?;
    if let Some(warning) = warning {
        eprintln!("{} {}", style("!").yellow(), ui::safe(&warning));
    }

    println!(
        "{} Configured managed local profile '{}' (model: '{}')",
        style("✓").green(),
        ui::safe(profile_name),
        ui::safe(&profile.model)
    );
    if let Some(local) = &profile.local_server {
        println!(
            "  gguf:   {}",
            ui::safe(&local.model_path.display().to_string())
        );
        if let Some(mmproj) = &local.mmproj_path {
            println!("  vision: {}", ui::safe(&mmproj.display().to_string()));
        }
        match resolve_binary(local.binary.as_deref(), Some(home)) {
            Ok(binary) => println!("  binary: {}", ui::safe(&binary.display().to_string())),
            Err(error) => println!(
                "  {} {}",
                style("!").yellow(),
                ui::safe(&format!("{error:#}"))
            ),
        }
    }
    println!(
        "Run `builder --profile {}` (starts automatically) or `builder local start`.",
        ui::safe(profile_name)
    );
    Ok(())
}

fn prompt_for_model(home: &Path) -> Result<(PathBuf, Option<PathBuf>)> {
    let models = discover_gguf_models(&default_model_search_dirs(Some(home)));
    if !models.is_empty() {
        eprintln!("Local .gguf models found:");
        for (idx, model) in models.iter().enumerate() {
            let gib = model.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            eprintln!(
                "  {}. {} ({gib:.2} GiB) — {}",
                idx + 1,
                ui::safe(&model.name),
                ui::safe(&model.path.display().to_string())
            );
        }
        let raw = prompt_line("Pick a number [1] or drag/paste a .gguf path: ")?;
        return parse_model_choice(&raw, &models);
    }
    let raw = prompt_line("Path to .gguf model (you can drag the file here): ")?;
    let path = unquote_dragged_path(&raw);
    ensure!(!path.is_empty(), "Setup cancelled (no model path entered)");
    Ok((PathBuf::from(path), None))
}

fn prompt_for_binary() -> Result<Option<PathBuf>> {
    eprintln!(
        "{} `llama-server` was not found on PATH (you can install it with `brew install llama.cpp`).",
        style("!").yellow()
    );
    let raw = prompt_line("Path to existing llama-server binary (or Enter to install it later): ")?;
    let cleaned = unquote_dragged_path(&raw);
    if cleaned.is_empty() {
        Ok(None)
    } else {
        Ok(Some(PathBuf::from(cleaned)))
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    let mut err = io::stderr().lock();
    write!(err, "{prompt}")?;
    err.flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line)
}

fn parse_model_choice(raw: &str, models: &[DiscoveredModel]) -> Result<(PathBuf, Option<PathBuf>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        let first = models
            .first()
            .context("No discovered models available; pass a .gguf path")?;
        return Ok((first.path.clone(), first.mmproj_path.clone()));
    }
    if let Ok(index) = trimmed.parse::<usize>() {
        ensure!(
            (1..=models.len()).contains(&index),
            "Selection {index} is out of range (1..={})",
            models.len()
        );
        let picked = &models[index - 1];
        return Ok((picked.path.clone(), picked.mmproj_path.clone()));
    }
    let path = unquote_dragged_path(trimmed);
    ensure!(!path.is_empty(), "Model path cannot be empty");
    Ok((PathBuf::from(path), None))
}

/// Strip surrounding quotes and macOS Terminal backslash-escaped spaces from
/// paths dragged and dropped into a terminal prompt.
fn unquote_dragged_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        return trimmed[1..trimmed.len() - 1].to_owned();
    }
    #[cfg(unix)]
    {
        trimmed.replace("\\ ", " ")
    }
    #[cfg(not(unix))]
    {
        trimmed.to_owned()
    }
}

fn find_sibling_mmproj(model_path: &Path) -> Option<PathBuf> {
    let parent = model_path.parent()?;
    let mut matches = Vec::new();
    for entry in std::fs::read_dir(parent).ok()?.flatten() {
        let path = entry.path();
        if path == model_path || !path.is_file() {
            continue;
        }
        let is_gguf = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gguf"));
        let is_mmproj = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().contains("mmproj"));
        if is_gguf && is_mmproj {
            matches.push(path);
        }
    }
    (matches.len() == 1).then(|| matches.remove(0))
}

fn select_managed_profile<'a>(
    explicit: Option<&str>,
    config: &'a Config,
) -> Result<(&'a str, &'a Profile)> {
    if let Some(name) = explicit {
        let (key, profile) = config
            .profiles
            .get_key_value(name)
            .with_context(|| format!("Unknown profile '{name}'"))?;
        ensure!(
            profile.local_server.is_some(),
            "Profile '{name}' does not have [profiles.{name}.local_server] configured, so it runs no local model. \
             See the profiles that do with `builder local`, or set one up with `builder --profile NAME local setup`."
        );
        return Ok((key, profile));
    }
    let managed = |(_, profile): &(&String, &Profile)| profile.local_server.is_some();
    if let Some((name, profile)) = config
        .profiles
        .get_key_value(&config.default_profile)
        .filter(managed)
        .or_else(|| config.profiles.iter().find(managed))
    {
        return Ok((name, profile));
    }
    bail!(
        "No profile has [profiles.<name>.local_server] configured. \
         Run `builder local setup` first."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::LocalServerConfig;

    #[test]
    fn select_managed_profile_prefers_explicit_then_default_then_first_managed() {
        let mut config = Config::default();
        let managed = Profile {
            model: "qwen3-8b".into(),
            local_server: Some(LocalServerConfig {
                model_path: PathBuf::from("/tmp/qwen3.gguf"),
                ..LocalServerConfig::default()
            }),
            ..Profile::default()
        };
        config.profiles.insert("local-gguf".into(), managed);

        let (name, _) = select_managed_profile(None, &config).unwrap();
        assert_eq!(name, "local-gguf");

        let (name, _) = select_managed_profile(Some("local-gguf"), &config).unwrap();
        assert_eq!(name, "local-gguf");

        assert!(select_managed_profile(Some("local"), &config).is_err());
    }

    fn args(argv: &[&str]) -> LocalSetupArgs {
        use clap::Parser;
        let argv = ["builder", "local", "setup"].iter().chain(argv);
        match Cli::try_parse_from(argv).unwrap().command {
            Some(crate::cli::Command::Local {
                command: Some(LocalCommand::Setup(args)),
            }) => args,
            _ => panic!("not a setup"),
        }
    }

    #[test]
    fn setup_leaves_a_profile_of_another_server_alone() {
        let mut config = Config::default();
        assert!(existing_setup(&config, "new").unwrap().is_none());
        // The built-in `local` is nobody's yet.
        assert!(existing_setup(&config, "local").unwrap().is_none());

        config.profiles.get_mut("local").unwrap().context_tokens = Some(48_000);
        let error = existing_setup(&config, "local").unwrap_err().to_string();
        assert!(error.contains("already exists"), "{error}");
        assert!(error.contains("--profile NAME"), "{error}");
    }

    #[test]
    fn setup_run_again_changes_only_what_it_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let chosen = |name: &str| ChosenModel {
            gguf: dir.path().join(name),
            mmproj: Some(dir.path().join(format!("mmproj-{name}"))),
        };
        let first = configure(
            Profile::default(),
            &args(&["x.gguf", "--port", "8123", "--no-kv-quant", "--slots", "2"]),
            Some(&chosen("one.gguf")),
            None,
        )
        .unwrap();
        assert_eq!(first.model, "one");

        let mut kept = first.clone();
        kept.max_output_tokens = 5_000;
        kept.context_tokens = Some(40_000);
        let wider = configure(kept.clone(), &args(&["--gpu-layers", "0"]), None, None).unwrap();
        let local = wider.local_server.as_ref().unwrap();
        assert_eq!((local.port, local.parallel_slots), (Some(8123), Some(2)));
        assert_eq!(local.gpu_layers, Some(0));
        assert!(!local.kv_cache_quant);
        assert_eq!(
            (wider.model.as_str(), wider.context_tokens),
            ("one", Some(40_000))
        );
        assert_eq!(wider.max_output_tokens, 5_000);

        // Another model brings its own name and projector, and a new window
        // is the server's to report.
        let other = configure(
            wider,
            &args(&["x.gguf", "--ctx-size", "65536"]),
            Some(&chosen("two.gguf")),
            None,
        )
        .unwrap();
        let local = other.local_server.unwrap();
        assert_eq!((other.model.as_str(), other.context_tokens), ("two", None));
        assert_eq!(local.mmproj_path, Some(dir.path().join("mmproj-two.gguf")));
        assert_eq!((local.ctx_size, local.port), (Some(65_536), Some(8123)));
    }

    #[test]
    fn parse_model_choice_accepts_default_index_and_dragged_paths() {
        let models = vec![
            DiscoveredModel {
                path: PathBuf::from("/models/a.gguf"),
                name: "a".into(),
                size_bytes: 1024,
                mmproj_path: Some(PathBuf::from("/models/mmproj.gguf")),
            },
            DiscoveredModel {
                path: PathBuf::from("/models/b.gguf"),
                name: "b".into(),
                size_bytes: 2048,
                mmproj_path: None,
            },
        ];

        assert_eq!(
            parse_model_choice("", &models).unwrap(),
            (
                PathBuf::from("/models/a.gguf"),
                Some(PathBuf::from("/models/mmproj.gguf"))
            )
        );
        assert_eq!(
            parse_model_choice("2", &models).unwrap(),
            (PathBuf::from("/models/b.gguf"), None)
        );
        assert!(parse_model_choice("3", &models).is_err());
        assert_eq!(
            parse_model_choice("'/custom/path/my model.gguf'", &models).unwrap(),
            (PathBuf::from("/custom/path/my model.gguf"), None)
        );
    }

    #[test]
    fn unquote_dragged_path_handles_quotes_and_escaped_spaces() {
        assert_eq!(
            unquote_dragged_path("  '/Users/me/My Models/qwen.gguf'  "),
            "/Users/me/My Models/qwen.gguf"
        );
        #[cfg(unix)]
        assert_eq!(
            unquote_dragged_path("/Users/me/My\\ Models/qwen.gguf"),
            "/Users/me/My Models/qwen.gguf"
        );
    }
}
