//! `builder local` — manage Builder's shared local `llama-server` daemon and
//! local `.gguf` profile setup.

use crate::cli::{Cli, LocalCommand, LocalSetupArgs};
use anyhow::{Context, Result, bail, ensure};
use builder::terminal::ui;
use builder_config::{Api, Config, ConfigBaseline, LocalServerConfig, Profile};
use builder_provider::local_server::{
    DaemonStatus, LaunchSpec, LocalServerManager, StopOutcome, default_model_search_dirs,
    discover_gguf_models, expand_tilde, resolve_binary,
};
use console::style;
use std::path::Path;

pub(crate) async fn run(
    command: &LocalCommand,
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
    home: &Path,
) -> Result<()> {
    match command {
        LocalCommand::Status => status(config, home).await,
        LocalCommand::Start => start(cli, config, home).await,
        LocalCommand::Stop => stop(home).await,
        LocalCommand::Logs { lines } => logs(home, *lines),
        LocalCommand::Models => list_models(home),
        LocalCommand::Setup(args) => setup(args, config, baseline, config_home, home),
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
                    "No profile has [profiles.<name>.local_server] configured yet. Run `builder local setup --model <path.gguf>`."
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
        println!("Pass an explicit path with `builder local setup --model /path/to/model.gguf`.");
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
    let model_path = expand_tilde(&args.model);
    let meta = std::fs::metadata(&model_path)
        .with_context(|| format!("Model file not found: {}", model_path.display()))?;
    ensure!(
        meta.is_file(),
        "Model path must be a regular .gguf file: {}",
        model_path.display()
    );
    let canonical_model = dunce::canonicalize(&model_path).unwrap_or(model_path);

    let canonical_mmproj = args
        .mmproj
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

    let explicit_binary = args
        .binary
        .as_deref()
        .map(|raw| resolve_binary(Some(raw), Some(home)))
        .transpose()?;
    let discovered_binary = match &explicit_binary {
        Some(bin) => Ok(bin.clone()),
        None => resolve_binary(None, Some(home)),
    };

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
        mmproj_path: canonical_mmproj,
        binary: explicit_binary,
        port: args.port,
        ctx_size: args.ctx_size,
        gpu_layers: args.gpu_layers,
        parallel_slots: args.slots,
        kv_cache_quant: args.kv_quant,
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
    match discovered_binary {
        Ok(binary) => println!("  binary: {}", ui::safe(&binary.display().to_string())),
        Err(error) => println!(
            "  {} {}",
            style("!").yellow(),
            ui::safe(&format!("{error:#}"))
        ),
    }
    println!(
        "Run `builder --profile {}` (starts automatically) or `builder local start --profile {}`.",
        ui::safe(&profile_name),
        ui::safe(&profile_name)
    );
    Ok(())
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
                 Run `builder local setup --profile {name} --model <path.gguf>`."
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
         Run `builder local setup --model <path.gguf>` first."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
}
