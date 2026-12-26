//! `builder config pipeline` subcommands (`show`, `set`, `reset`).
use super::update_profile;
use crate::cli::{Cli, PipelineCommand};
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_config::{Config, ConfigBaseline};
use std::path::Path;

pub(super) fn run(
    command: &PipelineCommand,
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    match command {
        PipelineCommand::Show => show(cli, config),
        PipelineCommand::Set { settings } => set(settings, cli, config, baseline, config_home),
        PipelineCommand::Reset => reset(cli, config, baseline, config_home),
    }
}

fn show(cli: &Cli, config: &Config) -> Result<()> {
    let (name, profile) = config.profile(cli.profile.as_deref())?;
    let effective = profile.pipeline.updated(&cli.pipeline)?;
    println!(
        "Profile: {}\n{}",
        ui::safe(&name),
        ui::safe(&toml::to_string_pretty(&effective)?)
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
    Ok(())
}

fn set(
    settings: &[String],
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    ensure!(
        cli.pipeline.is_empty(),
        "Use config pipeline set KEY=VALUE without transient --pipeline overrides"
    );
    let (name, ()) = update_profile(
        config_home,
        baseline,
        config,
        cli.profile.as_deref(),
        |profile| {
            profile.pipeline = profile.pipeline.updated(settings)?;
            Ok(())
        },
    )?;
    println!("Updated pipeline for {}", ui::safe(&name));
    Ok(())
}

fn reset(
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    ensure!(
        cli.pipeline.is_empty(),
        "Reset does not accept transient --pipeline overrides"
    );
    let (name, ()) = update_profile(
        config_home,
        baseline,
        config,
        cli.profile.as_deref(),
        |profile| {
            profile.pipeline = Default::default();
            Ok(())
        },
    )?;
    println!("Restored pipeline defaults for {}", ui::safe(&name));
    Ok(())
}
