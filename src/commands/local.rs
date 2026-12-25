//! `builder local` — manage Builder's shared local `llama-server` daemon and
//! local `.gguf` profile setup.

use crate::cli::{Cli, LocalCommand, LocalSetupArgs};
use anyhow::{Context, Result, bail, ensure};
use builder::terminal::ui;
use builder_config::{Api, Config, ConfigBaseline, LocalServerConfig, Profile};
use builder_provider::local_server::{
    DaemonStatus, DiscoveredModel, LaunchSpec, LocalServerManager, StopOutcome,
    default_model_search_dirs, discover_gguf_models, expand_tilde, resolve_binary,
};
use console::style;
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
        Some(LocalCommand::Setup(args)) => setup(args, config, baseline, config_home, home),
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
                "{} stale local llama-server state (pid {pid} is no longer responding)",
                style("!").yellow()
            );
            println!("  last model: {}", ui::safe(&model_alias));
            println!(
                "  last gguf:  {}",
                ui::safe(&model_path.display().to_string())
            );
            println!(
                "  Run `builder local stop` to clear state or `builder local start` to restart."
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

async fn start(cli: &Cli, config: &Config, home: &Path) -> Result<()> {
    let (profile_name, profile, local) = select_managed_profile(cli.profile.as_deref(), config)?;
    let manager = LocalServerManager::new(home.to_path_buf());
    let spec = LaunchSpec::from_profile(profile, local, Some(home))?;

    if manager.running_for_spec(&spec).await.is_none() {
        eprintln!(
            "Starting local llama-server for '{}' ({})…",
            ui::safe(profile_name),
            ui::safe(&profile.model)
        );
    }
    let running = manager.ensure_running(&spec).await?;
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
        StopOutcome::Stopped { pid } => {
            println!(
                "{} Stopped local llama-server (pid {pid}).",
                style("✓").green()
            );
        }
        StopOutcome::CleanedStale { pid } => {
            println!("Cleaned stale local llama-server state (pid {pid}).");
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

fn setup(
    args: &LocalSetupArgs,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
    home: &Path,
) -> Result<()> {
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    let (raw_model, auto_mmproj) = match &args.model {
        Some(path) => (path.clone(), None),
        None => {
            ensure!(
                interactive,
                "Pass a .gguf model path: `builder local setup /path/to/model.gguf`"
            );
            prompt_for_model(home)?
        }
    };

    let model_path = expand_tilde(&raw_model);
    let meta = std::fs::metadata(&model_path)
        .with_context(|| format!("Model file not found: {}", model_path.display()))?;
    ensure!(
        meta.is_file(),
        "Model path must be a regular .gguf file: {}",
        model_path.display()
    );
    let canonical_model = dunce::canonicalize(&model_path).unwrap_or(model_path);

    let chosen_mmproj = args
        .mmproj
        .clone()
        .or(auto_mmproj)
        .or_else(|| find_sibling_mmproj(&canonical_model));
    let canonical_mmproj = chosen_mmproj
        .as_deref()
        .map(|raw| {
            let expanded = expand_tilde(raw);
            let meta = std::fs::metadata(&expanded)
                .with_context(|| format!("mmproj file not found: {}", expanded.display()))?;
            ensure!(
                meta.is_file(),
                "mmproj path must be a regular file: {}",
                expanded.display()
            );
            Ok::<_, anyhow::Error>(dunce::canonicalize(&expanded).unwrap_or(expanded))
        })
        .transpose()?;

    let mut explicit_binary = args
        .binary
        .as_deref()
        .map(|raw| resolve_binary(Some(raw), Some(home)))
        .transpose()?;
    let mut discovered_binary = match &explicit_binary {
        Some(bin) => Ok(bin.clone()),
        None => resolve_binary(None, Some(home)),
    };
    if explicit_binary.is_none()
        && discovered_binary.is_err()
        && interactive
        && let Some(entered) = prompt_for_binary()?
    {
        let resolved = resolve_binary(Some(&entered), Some(home))?;
        discovered_binary = Ok(resolved.clone());
        explicit_binary = Some(resolved);
    }

    let model_alias = args
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            canonical_model
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("local-model")
                .to_owned()
        });
    let profile_name = args.profile.trim().to_owned();
    ensure!(!profile_name.is_empty(), "Profile name cannot be empty");

    let local_cfg = LocalServerConfig {
        model_path: canonical_model.clone(),
        mmproj_path: canonical_mmproj.clone(),
        binary: explicit_binary,
        port: args.port,
        ctx_size: args.ctx_size,
        gpu_layers: args.gpu_layers,
        parallel_slots: args.slots,
        kv_cache_quant: !args.no_kv_quant,
        flash_attention: None,
        startup_timeout_secs: builder_config::DEFAULT_STARTUP_TIMEOUT_SECS,
        extra_args: Vec::new(),
    };
    local_cfg.validate()?;

    let ((), warning) = config.update(config_home, Some(baseline), |cfg| {
        let entry = cfg.profiles.entry(profile_name.clone()).or_default();
        entry.api = Api::OpenAi;
        entry.model = model_alias.clone();
        entry.context_tokens = args.ctx_size;
        entry.local_server = Some(local_cfg.clone());
        entry.validate()?;
        if args.default {
            cfg.default_profile = profile_name.clone();
        }
        Ok(())
    })?;
    if let Some(warning) = warning {
        eprintln!("{} {}", style("!").yellow(), ui::safe(&warning));
    }

    println!(
        "{} Configured managed local profile '{}' (model: '{}')",
        style("✓").green(),
        ui::safe(&profile_name),
        ui::safe(&model_alias)
    );
    println!(
        "  gguf:   {}",
        ui::safe(&canonical_model.display().to_string())
    );
    if let Some(mmproj) = &canonical_mmproj {
        println!("  vision: {}", ui::safe(&mmproj.display().to_string()));
    }
    match discovered_binary {
        Ok(binary) => println!("  binary: {}", ui::safe(&binary.display().to_string())),
        Err(error) => println!(
            "  {} {}",
            style("!").yellow(),
            ui::safe(&format!("{error:#}"))
        ),
    }
    println!(
        "Run `builder --profile {}` (starts automatically) or `builder local start`.",
        ui::safe(&profile_name)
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
) -> Result<(&'a str, &'a Profile, &'a LocalServerConfig)> {
    if let Some(name) = explicit {
        let (key, profile) = config
            .profiles
            .get_key_value(name)
            .with_context(|| format!("Unknown profile '{name}'"))?;
        let local = profile.local_server.as_ref().with_context(|| {
            format!(
                "Profile '{name}' does not have [profiles.{name}.local_server] configured. \
                 Run `builder local setup --profile {name}`."
            )
        })?;
        return Ok((key.as_str(), profile, local));
    }
    if let Some((name, profile)) = config.profiles.get_key_value(&config.default_profile)
        && let Some(local) = &profile.local_server
    {
        return Ok((name.as_str(), profile, local));
    }
    if let Some((name, profile)) = config
        .profiles
        .iter()
        .find(|(_, profile)| profile.local_server.is_some())
        && let Some(local) = &profile.local_server
    {
        return Ok((name.as_str(), profile, local));
    }
    bail!(
        "No profile has [profiles.<name>.local_server] configured. \
         Run `builder local setup` first."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let (name, _, _) = select_managed_profile(None, &config).unwrap();
        assert_eq!(name, "local-gguf");

        let (name, _, _) = select_managed_profile(Some("local-gguf"), &config).unwrap();
        assert_eq!(name, "local-gguf");

        assert!(select_managed_profile(Some("local"), &config).is_err());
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
