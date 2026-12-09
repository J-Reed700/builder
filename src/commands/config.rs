use crate::cli::{Cli, ConfigCommand, PipelineCommand};
use anyhow::{Context, Result, ensure};
use builder::ui;
use builder_core::config::{self, Config, Profile};
use std::path::Path;

/// The exact bytes of `config.toml` a command started from, as a digest. A
/// later write that finds different bytes on disk was made by someone else.
pub(crate) struct ConfigBaseline(Option<String>);

impl ConfigBaseline {
    pub(crate) fn capture(config_home: &Path) -> Result<Self> {
        Config::source_digest(config_home).map(Self)
    }
}

/// Under an exclusive lock, verify `config.toml` is byte-for-byte what
/// `baseline` captured, apply `mutate` to a fresh load, persist atomically, and
/// replace the caller's in-memory [`Config`]. The save rewrites the file from
/// the parsed config, so comments and formatting in it are not preserved.
pub(crate) fn update_config_optimistically<T, F>(
    config_home: &Path,
    baseline: &mut ConfigBaseline,
    config: &mut Config,
    mutate: F,
) -> Result<T>
where
    F: FnOnce(&mut Config) -> Result<T>,
{
    let _lock = Config::lock(config_home)?;
    ensure!(
        Config::source_digest(config_home)? == baseline.0,
        "config.toml changed elsewhere; retry the command"
    );
    let mut latest = Config::load(config_home)?;
    let output = mutate(&mut latest)?;
    latest.save(config_home)?;
    baseline.0 = Config::source_digest(config_home)?;
    *config = latest;
    Ok(output)
}

/// Optimistically load, mutate, validate, and atomically save one named profile
/// (defaulting to `config.default_profile`).
pub(crate) fn update_profile_optimistically<T, F>(
    config_home: &Path,
    baseline: &mut ConfigBaseline,
    config: &mut Config,
    requested_profile: Option<&str>,
    mutate: F,
) -> Result<(String, T)>
where
    F: FnOnce(&mut Profile) -> Result<T>,
{
    update_config_optimistically(config_home, baseline, config, |latest| {
        let name = requested_profile
            .unwrap_or(&latest.default_profile)
            .to_owned();
        let mut profile = latest
            .profiles
            .get(&name)
            .cloned()
            .with_context(|| format!("Unknown profile '{name}'. Use builder config add."))?;
        let output = mutate(&mut profile)?;
        profile.validate()?;
        latest.profiles.insert(name.clone(), profile);
        Ok((name, output))
    })
}

pub(crate) fn validate_transient_override_scope(cli: &Cli) -> Result<()> {
    if cli.pick_model {
        ensure!(
            matches!(
                &cli.command,
                None | Some(
                    crate::cli::Command::Chat { .. }
                        | crate::cli::Command::Run { .. }
                        | crate::cli::Command::Resume { .. }
                )
            ),
            "--pick-model only applies to chat, run, or resume sessions."
        );
    }
    if !cli.set.is_empty()
        || (!matches!(
            &cli.command,
            Some(crate::cli::Command::Config {
                command: ConfigCommand::Add { .. }
            })
        ) && (cli.model.is_some() || cli.base_url.is_some()))
    {
        ensure!(
            matches!(
                &cli.command,
                None | Some(
                    crate::cli::Command::Chat { .. }
                        | crate::cli::Command::Run { .. }
                        | crate::cli::Command::Resume { .. }
                        | crate::cli::Command::Remote { .. }
                        | crate::cli::Command::Doctor
                        | crate::cli::Command::Models
                )
            ),
            "Transient --model, --base-url, and --set overrides only apply to chat/run/resume, remote, or doctor/models."
        );
    }
    if cli.pipeline.is_empty() {
        return Ok(());
    }
    ensure!(
        matches!(
            &cli.command,
            None | Some(
                crate::cli::Command::Chat { .. }
                    | crate::cli::Command::Run { .. }
                    | crate::cli::Command::Resume { .. }
                    | crate::cli::Command::Remote { .. }
                    | crate::cli::Command::Doctor
                    | crate::cli::Command::Models
                    | crate::cli::Command::Config {
                        command: ConfigCommand::Pipeline {
                            command: PipelineCommand::Show
                                | PipelineCommand::Set { .. }
                                | PipelineCommand::Reset
                        }
                    }
            )
        ),
        "Transient --pipeline overrides apply to chat/run/resume, doctor/models, or config pipeline show. Use config pipeline set to save changes."
    );
    Ok(())
}

pub(crate) fn run(
    command: &ConfigCommand,
    cli: &Cli,
    config: &mut Config,
    config_home: &Path,
) -> Result<()> {
    let mut baseline = ConfigBaseline::capture(config_home)?;
    match command {
        ConfigCommand::Pipeline { command } => match command {
            PipelineCommand::Show => {
                let (name, profile) = config.profile(cli.profile.as_deref())?;
                let effective = profile.pipeline.updated(&cli.pipeline)?;
                println!(
                    "Profile: {}\n{}",
                    ui::safe(&name),
                    toml::to_string_pretty(&effective)?
                );
                let mut available = effective.clone();
                available.enabled &= profile.tools;
                available.procedures &= config.memory.enabled;
                println!(
                    "Available research operations: {}",
                    available.operations().join(", ")
                );
                println!(
                    "Profile tools enabled: {}; memory enabled: {}",
                    profile.tools, config.memory.enabled
                );
                println!("Transient overrides: {}", !cli.pipeline.is_empty());
            }
            PipelineCommand::Set { settings } => {
                ensure!(
                    cli.pipeline.is_empty(),
                    "Use config pipeline set KEY=VALUE without transient --pipeline overrides"
                );
                let (name, ()) = update_profile_optimistically(
                    config_home,
                    &mut baseline,
                    config,
                    cli.profile.as_deref(),
                    |profile| {
                        profile.pipeline = profile.pipeline.updated(settings)?;
                        Ok(())
                    },
                )?;
                println!("Updated pipeline for {}", ui::safe(&name));
            }
            PipelineCommand::Reset => {
                ensure!(
                    cli.pipeline.is_empty(),
                    "Reset does not accept transient --pipeline overrides"
                );
                let (name, ()) = update_profile_optimistically(
                    config_home,
                    &mut baseline,
                    config,
                    cli.profile.as_deref(),
                    |profile| {
                        profile.pipeline = Default::default();
                        Ok(())
                    },
                )?;
                println!("Restored pipeline defaults for {}", ui::safe(&name));
            }
        },
        ConfigCommand::Init => {
            if !config_home.join("config.toml").exists() {
                config.save(config_home)?;
            }
            println!("{}", config_home.join("config.toml").display());
        }
        ConfigCommand::Show => println!("{}", toml::to_string_pretty(&config.redacted())?),
        ConfigCommand::Import {
            path,
            format,
            replace,
            activate,
        } => {
            let imported = config::import::read(path, (*format).into())?;
            let names: Vec<_> = imported.config.profiles.keys().cloned().collect();
            let warnings =
                update_config_optimistically(config_home, &mut baseline, config, |latest| {
                    imported.merge(latest, *replace, *activate)
                })?;
            for name in names {
                println!("Imported profile: {}", ui::safe(&name));
            }
            for warning in warnings {
                eprintln!("{}", ui::safe(&warning));
            }
            println!("Default profile: {}", ui::safe(&config.default_profile));
        }
        ConfigCommand::Model { model } => {
            let (name, ()) = update_profile_optimistically(
                config_home,
                &mut baseline,
                config,
                cli.profile.as_deref(),
                |profile| {
                    profile.model = model.clone();
                    Ok(())
                },
            )?;
            println!("Updated {} model: {}", ui::safe(&name), ui::safe(model));
        }
        ConfigCommand::Use { name } => {
            update_config_optimistically(config_home, &mut baseline, config, |latest| {
                latest.profile(Some(name))?;
                latest.default_profile = name.clone();
                Ok(())
            })?;
            println!("Default profile: {}", ui::safe(name));
        }
        ConfigCommand::Token { clear } => {
            // Verify profile exists before prompting for a hidden token on stdin.
            let _ = config.profile(cli.profile.as_deref())?;
            let token = if *clear {
                None
            } else {
                let value = read_secret("Paste token (input hidden), then Enter: ")?;
                ensure!(!value.is_empty(), "No token provided; profile unchanged");
                Some(value)
            };
            let (name, ()) = update_profile_optimistically(
                config_home,
                &mut baseline,
                config,
                cli.profile.as_deref(),
                |profile| {
                    if let Some(value) = token {
                        profile.api_key = Some(config::Secret::Literal(value));
                        // The stored token is the override; an env reference would conflict.
                        profile.api_key_env = None;
                    } else {
                        profile.api_key = None;
                    }
                    Ok(())
                },
            )?;
            if *clear {
                println!("Cleared stored credential for {}", ui::safe(&name));
            } else {
                println!("Saved credential override for {}", ui::safe(&name));
            }
        }
        ConfigCommand::Add {
            name,
            api,
            base_url,
            model,
            api_key_env,
            no_stream,
            no_tools,
            context_tokens,
            max_output_tokens,
        } => {
            ensure!(!name.trim().is_empty(), "Profile name cannot be empty");
            let api: config::Api = (*api).into();
            let base_url = match (base_url, api) {
                (Some(url), _) => url.clone(),
                (None, config::Api::Anthropic) => config::ANTHROPIC_BASE_URL.into(),
                (None, config::Api::OpenAi) => {
                    anyhow::bail!("--base-url is required for OpenAI-compatible profiles")
                }
            };
            let profile = Profile {
                api,
                base_url,
                model: model.clone(),
                api_key_env: api_key_env.clone(),
                stream: !no_stream,
                tools: !no_tools,
                context_tokens: *context_tokens,
                max_output_tokens: *max_output_tokens,
                ..Profile::default()
            };
            profile.validate()?;
            update_config_optimistically(config_home, &mut baseline, config, |latest| {
                latest.profiles.insert(name.clone(), profile);
                Ok(())
            })?;
            println!("Saved profile {}", ui::safe(name));
        }
    }
    Ok(())
}

/// Reads one line from stdin without echo when it is a terminal; piped input
/// (`pbpaste | builder config token`) is read as-is.
fn read_secret(prompt: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.is_terminal() {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
        let restore = disable_echo();
        let result = stdin.lock().read_line(&mut line);
        if restore {
            enable_echo();
        }
        eprintln!();
        result?;
    } else {
        stdin.lock().read_line(&mut line)?;
    }
    Ok(line.trim().to_owned())
}
#[cfg(unix)]
fn disable_echo() -> bool {
    std::process::Command::new("stty")
        .arg("-echo")
        .stdin(std::process::Stdio::inherit())
        .status()
        .is_ok_and(|s| s.success())
}
#[cfg(unix)]
fn enable_echo() {
    let _ = std::process::Command::new("stty")
        .arg("echo")
        .stdin(std::process::Stdio::inherit())
        .status();
}
#[cfg(not(unix))]
fn disable_echo() -> bool {
    false
}
#[cfg(not(unix))]
fn enable_echo() {}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn transient_override_scope_rejects_unsupported_subcommands() {
        for bad in [
            vec!["builder", "--model", "qwen4", "config", "show"],
            vec!["builder", "--pick-model", "remote"],
            vec!["builder", "--base-url", "http://127.0.0.1:1/v1", "sessions"],
            vec!["builder", "--pick-model", "config", "show"],
            vec!["builder", "--pick-model", "models"],
            vec!["builder", "--pick-model", "doctor"],
            vec!["builder", "--model", "qwen4", "config", "pipeline", "show"],
        ] {
            let cli = Cli::try_parse_from(bad.clone()).unwrap();
            assert!(
                validate_transient_override_scope(&cli).is_err(),
                "expected error for {bad:?}"
            );
        }

        for good in [
            vec!["builder", "--model", "qwen4", "models"],
            vec!["builder", "--set", "stream=false", "doctor"],
            vec![
                "builder",
                "--model",
                "qwen4",
                "--set",
                "stream=false",
                "remote",
            ],
            vec!["builder", "--pipeline", "subagents=false", "remote"],
            vec!["builder", "--pick-model", "chat"],
            vec![
                "builder",
                "--pipeline",
                "enabled=false",
                "config",
                "pipeline",
                "show",
            ],
        ] {
            let cli = Cli::try_parse_from(good.clone()).unwrap();
            assert!(
                validate_transient_override_scope(&cli).is_ok(),
                "expected ok for {good:?}"
            );
        }
    }

    #[test]
    fn optimistic_config_updater_persists_valid_edits_and_rejects_concurrent_changes() {
        let home = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.save(home.path()).unwrap();
        let mut baseline = ConfigBaseline::capture(home.path()).unwrap();

        let (name, ()) = update_profile_optimistically(
            home.path(),
            &mut baseline,
            &mut config,
            None,
            |profile| {
                profile.model = "qwen4-35b".into();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(name, "local");
        assert_eq!(config.profiles["local"].model, "qwen4-35b");
        assert_eq!(
            Config::load(home.path()).unwrap().profiles["local"].model,
            "qwen4-35b"
        );

        // Invalid profile updates fail validation without modifying disk.
        let invalid = update_profile_optimistically(
            home.path(),
            &mut baseline,
            &mut config,
            None,
            |profile| {
                profile.model.clear();
                Ok(())
            },
        );
        assert!(invalid.is_err());
        assert_eq!(
            Config::load(home.path()).unwrap().profiles["local"].model,
            "qwen4-35b"
        );

        // Concurrent external edit triggers optimistic-lock conflict without clobbering.
        let mut external = Config::load(home.path()).unwrap();
        external.profiles.get_mut("local").unwrap().api_key =
            Some(config::Secret::Literal("super-secret-token".into()));
        external.save(home.path()).unwrap();

        let err = update_profile_optimistically(
            home.path(),
            &mut baseline,
            &mut config,
            None,
            |profile| {
                profile.model = "stale-overwrite".into();
                Ok(())
            },
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("changed elsewhere"), "{msg}");
        assert!(!msg.contains("super-secret-token"), "must not leak secrets");
        assert_eq!(
            Config::load(home.path()).unwrap().profiles["local"].model,
            "qwen4-35b"
        );
    }

    #[test]
    fn a_comment_only_edit_is_still_a_concurrent_change() {
        // Parsed values are identical, but the bytes are not.
        let home = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.save(home.path()).unwrap();
        let mut baseline = ConfigBaseline::capture(home.path()).unwrap();
        let path = home.path().join("config.toml");
        let source = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("# edited by hand\n{source}")).unwrap();

        let err = update_config_optimistically(home.path(), &mut baseline, &mut config, |_| Ok(()))
            .unwrap_err();
        assert!(format!("{err:#}").contains("changed elsewhere"), "{err:#}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("# edited by hand")
        );
    }

    #[test]
    fn concurrent_updates_cannot_both_read_the_same_config_and_overwrite_each_other() {
        let home = tempfile::tempdir().unwrap();
        Config::default().save(home.path()).unwrap();
        let baseline = ConfigBaseline::capture(home.path()).unwrap().0;
        let (inside_tx, inside_rx) = std::sync::mpsc::channel();

        let first = {
            let path = home.path().to_owned();
            let baseline = ConfigBaseline(baseline.clone());
            std::thread::spawn(move || {
                let (mut baseline, mut config) = (baseline, Config::default());
                update_config_optimistically(&path, &mut baseline, &mut config, |latest| {
                    inside_tx.send(()).unwrap();
                    // Hold the lock long enough for the second writer to arrive.
                    std::thread::sleep(std::time::Duration::from_millis(400));
                    latest.profiles.insert("first".into(), Profile::default());
                    Ok(())
                })
            })
        };
        inside_rx.recv().unwrap();
        let mut baseline = ConfigBaseline(baseline);
        let mut config = Config::default();
        let second =
            update_config_optimistically(home.path(), &mut baseline, &mut config, |latest| {
                latest.profiles.insert("second".into(), Profile::default());
                Ok(())
            });

        first.join().unwrap().unwrap();
        let err = second.unwrap_err();
        assert!(format!("{err:#}").contains("changed elsewhere"), "{err:#}");
        let saved = Config::load(home.path()).unwrap();
        assert!(saved.profiles.contains_key("first"));
        assert!(!saved.profiles.contains_key("second"), "no lost update");
    }
}
