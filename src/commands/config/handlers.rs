//! Individual `builder config` subcommand handlers.
use super::{
    connect_report, report_unflushed,
    secret::read_secret,
    selection::{open_selected_stack, print_effective},
    update_profile,
};
use crate::cli::{Cli, ImportFormat};
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_config::{self as config, Config, ConfigBaseline, Gate, Profile, ProfileOverrides};
use std::path::Path;

pub(super) struct AddProfileArgs<'a> {
    pub(super) name: &'a str,
    pub(super) api: config::Api,
    pub(super) base_url: Option<&'a str>,
    pub(super) model: &'a str,
    pub(super) api_key_env: Option<&'a str>,
    pub(super) stream: bool,
    pub(super) tools: bool,
    pub(super) context_tokens: Option<usize>,
    pub(super) max_output_tokens: usize,
}

pub(super) fn init(
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    // Creates the file when there is none and leaves an existing one as it is.
    let ((), warning) = config.update(config_home, Some(baseline), |_| Ok(()))?;
    report_unflushed(warning);
    println!("{}", config_home.join("config.toml").display());
    Ok(())
}

pub(super) fn show(effective: bool, cli: &Cli, config: &Config) -> Result<()> {
    if !effective {
        println!("{}", ui::safe(&toml::to_string_pretty(&config.redacted())?));
        return Ok(());
    }
    let gate = Gate::read(&cli.workspace, &config.trusted_workspaces)?;
    let (stack, notice, flags) = open_selected_stack(config, &gate, cli, None, &[])?;
    if let Some(notice) = notice {
        eprintln!("{}", ui::safe(&notice));
    }
    let resolved = stack.resolve(ProfileOverrides::default(), &flags)?;
    print_effective(&stack, &resolved)
}

pub(super) fn set(
    assignments: &[String],
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    let mut overrides = ProfileOverrides::default();
    overrides.apply_assignments(assignments)?;
    let (name, ()) = update_profile(
        config_home,
        baseline,
        config,
        cli.profile.as_deref(),
        |profile| {
            *profile = overrides.apply_to_stored(profile)?;
            Ok(())
        },
    )?;
    println!(
        "Updated profile {} ({} setting(s))",
        ui::safe(&name),
        overrides.len()
    );
    Ok(())
}

pub(super) fn remove(
    name: &str,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    let ((), warning) = config.update(config_home, Some(baseline), |latest| {
        ensure!(
            latest.profiles.contains_key(name),
            "Unknown profile '{name}'"
        );
        latest.profiles.remove(name);
        let dangling = latest.references_to(name);
        ensure!(
            dangling.is_empty(),
            "Profile '{name}' is still used by {}; change those first",
            dangling.join(", ")
        );
        Ok(())
    })?;
    report_unflushed(warning);
    println!("Removed profile {}", ui::safe(name));
    Ok(())
}

pub(super) fn import(
    path: &Path,
    format: ImportFormat,
    replace: bool,
    activate: bool,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    let imported = config::import::read(path, format.into())?;
    let names: Vec<_> = imported.config.profiles.keys().cloned().collect();
    let (warnings, unflushed) = config.update(config_home, Some(baseline), |latest| {
        imported.merge(latest, replace, activate)
    })?;
    report_unflushed(unflushed);
    for name in names {
        println!("Imported profile: {}", ui::safe(&name));
    }
    for warning in warnings {
        eprintln!("{}", ui::safe(&warning));
    }
    println!("Default profile: {}", ui::safe(&config.default_profile));
    Ok(())
}

pub(super) fn model(
    model: &str,
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    let (name, ()) = update_profile(
        config_home,
        baseline,
        config,
        cli.profile.as_deref(),
        |profile| {
            profile.model = model.to_owned();
            Ok(())
        },
    )?;
    println!("Updated {} model: {}", ui::safe(&name), ui::safe(model));
    Ok(())
}

pub(super) fn connect(
    preset: &str,
    name: Option<&str>,
    default: bool,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    let ((preset, name), warning) = config.update(config_home, Some(baseline), |latest| {
        latest.connect_preset(preset, name, default)
    })?;
    report_unflushed(warning);
    let mut report = connect_report(preset, &name);
    if !default {
        report.push_str(&format!(
            "\n  Activate it with `buildog config use {}` (or re-run with `--default`).",
            ui::safe(&name)
        ));
    }
    println!("{report}");
    Ok(())
}

pub(super) fn use_profile(
    name: &str,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    let ((), warning) = config.update(config_home, Some(baseline), |latest| {
        latest.profile(Some(name))?;
        latest.default_profile = name.to_owned();
        Ok(())
    })?;
    report_unflushed(warning);
    println!("Default profile: {}", ui::safe(name));
    Ok(())
}

pub(super) fn token(
    clear: bool,
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    // Verify profile exists before prompting for a hidden token on stdin.
    let _ = config.profile(cli.profile.as_deref())?;
    let token = if clear {
        None
    } else {
        let value = read_secret("Paste token (input hidden), then Enter: ")?;
        ensure!(!value.is_empty(), "No token provided; profile unchanged");
        builder_provider::refuse_subscription_token(&value)?;
        Some(value)
    };
    let (name, ()) = update_profile(
        config_home,
        baseline,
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
    if clear {
        println!("Cleared stored credential for {}", ui::safe(&name));
    } else {
        println!("Saved credential override for {}", ui::safe(&name));
    }
    Ok(())
}

pub(super) fn add(
    args: AddProfileArgs<'_>,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    let base_url = match (args.base_url, args.api.default_base_url()) {
        (Some(url), _) => url.to_owned(),
        (None, Some(url)) => url.into(),
        (None, None) => anyhow::bail!("--base-url is required for api {}", args.api),
    };
    let profile = Profile {
        api: args.api,
        base_url,
        model: args.model.to_owned(),
        api_key_env: args.api_key_env.map(str::to_owned),
        stream: args.stream,
        tools: args.tools,
        context_tokens: args.context_tokens,
        max_output_tokens: args.max_output_tokens,
        ..Profile::default()
    };
    let (name, warning) = config.update(config_home, Some(baseline), |latest| {
        latest.add_profile(args.name, profile, false)
    })?;
    report_unflushed(warning);
    println!("Saved profile {}", ui::safe(&name));
    Ok(())
}
