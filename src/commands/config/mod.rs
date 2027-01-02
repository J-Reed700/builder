//! `builder config` subcommands, profile selection, and secret input helpers.
mod handlers;
mod pipeline;
mod secret;
mod selection;
#[cfg(test)]
mod tests;
mod validate;

pub(crate) use selection::{
    open_selected_stack, open_selected_stack_ignoring_project, print_effective, served_for_start,
    validate_transient_override_scope,
};

use crate::cli::{Cli, ConfigCommand};
use anyhow::{Context, Result};
use builder::terminal::{tui, ui};
use builder_config::{self as config, Config, ConfigBaseline, Profile};
use std::path::Path;

/// Mutate, validate and save one named profile (defaulting to
/// `config.default_profile`) through [`Config::update`].
pub(crate) fn update_profile<T, F>(
    config_home: &Path,
    baseline: &mut ConfigBaseline,
    config: &mut Config,
    requested_profile: Option<&str>,
    mutate: F,
) -> Result<(String, T)>
where
    F: FnOnce(&mut Profile) -> Result<T>,
{
    let (saved, warning) = config.update(config_home, Some(baseline), |latest| {
        let name = requested_profile
            .unwrap_or(&latest.default_profile)
            .to_owned();
        let mut profile = latest
            .profiles
            .get(&name)
            .cloned()
            .with_context(|| format!("Unknown profile '{name}'. Use buildog config add."))?;
        let output = mutate(&mut profile)?;
        profile.validate()?;
        latest.profiles.insert(name.clone(), profile);
        Ok((name, output))
    })?;
    report_unflushed(warning);
    Ok(saved)
}

pub(crate) fn run(
    command: &ConfigCommand,
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    match command {
        ConfigCommand::Pipeline { command } => {
            pipeline::run(command, cli, config, baseline, config_home)
        }
        ConfigCommand::Init => handlers::init(config, baseline, config_home),
        ConfigCommand::Show { effective } => handlers::show(*effective, cli, config),
        ConfigCommand::Validate => validate::run(cli, config),
        ConfigCommand::Set { assignments } => {
            handlers::set(assignments, cli, config, baseline, config_home)
        }
        ConfigCommand::Remove { name } => handlers::remove(name, config, baseline, config_home),
        ConfigCommand::Import {
            path,
            format,
            replace,
            activate,
        } => handlers::import(
            path,
            *format,
            *replace,
            *activate,
            config,
            baseline,
            config_home,
        ),
        ConfigCommand::Model { model } => {
            handlers::model(model, cli, config, baseline, config_home)
        }
        ConfigCommand::Presets => {
            print_presets("buildog config connect <preset> [--name <name>] [--default]");
            Ok(())
        }
        ConfigCommand::Connect {
            preset,
            name,
            default,
        } => handlers::connect(
            preset,
            name.as_deref(),
            *default,
            config,
            baseline,
            config_home,
        ),
        ConfigCommand::Use { name } => handlers::use_profile(name, config, baseline, config_home),
        ConfigCommand::Token { clear } => {
            handlers::token(*clear, cli, config, baseline, config_home)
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
        } => handlers::add(
            handlers::AddProfileArgs {
                name,
                api: (*api).into(),
                base_url: base_url.as_deref(),
                model,
                api_key_env: api_key_env.as_deref(),
                stream: !no_stream,
                tools: !no_tools,
                context_tokens: *context_tokens,
                max_output_tokens: *max_output_tokens,
            },
            config,
            baseline,
            config_home,
        ),
    }
}

/// The built-in provider presets `connect` takes, one per line.
///
/// `usage` is the whole command line, because the two front ends name the
/// profile differently: `/connect` positionally, the CLI with `--name`.
pub(crate) fn print_presets(usage: &str) {
    let mut lines = Vec::new();
    for preset in config::all_presets() {
        lines.push(format!(
            "  {:<16} {} · {} · {}",
            ui::safe(preset.id),
            preset.api,
            if preset.is_local() { "local" } else { "hosted" },
            ui::safe(preset.model)
        ));
        lines.push(format!("  {:<16} {}", "", ui::safe(preset.description)));
    }
    lines.push(String::new());
    lines.push(format!("  Usage: {usage}"));
    let body = lines.join("\n");
    if tui::is_active() {
        tui::out::card("Provider presets", tui::state::SystemTone::Accent, &body);
    } else {
        tui::out::println(format!("\n{body}\n"));
    }
}

/// Tell the user that a config save went through but its directory could not
/// be flushed to disk, the warning [`Config::update`] returns.
pub(crate) fn report_unflushed(warning: Option<String>) {
    if let Some(warning) = warning {
        tui::out::eprintln(ui::safe(&warning));
    }
}

/// What to tell the user after a preset was added as profile `name`: what it
/// is, and the credential variable it will read when that is not set here.
pub(crate) fn connect_report(preset: &config::ProviderPreset, name: &str) -> String {
    let mut report = format!(
        "Added profile '{}' ({} · {} · {}).",
        ui::safe(name),
        preset.display_name,
        preset.api,
        ui::safe(preset.model)
    );
    let envs = preset.credential_envs();
    if !envs.is_empty()
        && !envs
            .iter()
            .any(|var| std::env::var(var).is_ok_and(|value| !value.trim().is_empty()))
    {
        let unset = match envs {
            [one] => format!("{one}, which is not set; export it"),
            many => format!("{}, none of which is set; export one", many.join(" or ")),
        };
        report.push_str(&format!(
            "\n  It reads its key from {unset}, or store a key with `buildog config token -p {}`.",
            ui::safe(name)
        ));
    }
    report
}
