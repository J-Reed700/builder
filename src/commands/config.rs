use crate::cli::{Cli, ConfigCommand, PipelineCommand};
use anyhow::{Context, Result, ensure};
use builder::terminal::ui;
use builder_app::bootstrap::startup::open_stack;
use builder_config::{
    self as config, Config, ConfigBaseline, ConfigIssue, ConfigIssueSeverity, Gate,
    ModelResolution, Profile, ProfileOverrides, Resolved, Stack, dropped_flags_notice,
};
use builder_provider::Endpoint;
use std::path::Path;

/// [`open_stack`] for the command line: the profile `--profile` names (or
/// `fallback_profile`, such as a resumed session's), moved to the profile
/// `--model` names when its text is `<profile>/<model>` or an alias to one,
/// and the flags as overrides with `--model` resolved by the one grammar
/// ([`Stack::resolve_model`], with the project's aliases in force, yielding to
/// an exact model id of the profile). Text that moves the session to another
/// profile, or went through an alias, is reported on stderr.
///
/// A move made by an alias keeps only the portable flags, like every other
/// move to another endpoint ([`Stack::switched_to`]'s rule); naming
/// `<profile>/<model>` yourself keeps them, since you named both.
///
/// `served` is the model ids the active profile's server serves, so an id it
/// serves is not redirected by a project's alias ([`served_for_start`] asks
/// for it, on the session start path only). This function never touches the
/// network: `config show --effective` and `config validate` pass none.
pub(crate) fn open_selected_stack(
    config: &Config,
    gate: &Gate,
    cli: &Cli,
    fallback_profile: Option<&str>,
    served: &[String],
) -> Result<(Stack, Option<String>, ProfileOverrides)> {
    open_selected_stack_with(config, cli, fallback_profile, served, |profile| {
        open_stack(config, gate, profile)
    })
}

/// [`open_selected_stack`] for `doctor` and `models`, which must still work
/// when a trusted project's file is broken (a forbidden key after a `git
/// pull`): the stack opens through a gate that read nothing and honors
/// nothing ([`Gate::unread`]), so no project file is read at all. An error
/// from this is not the project's.
pub(crate) fn open_selected_stack_ignoring_project(
    config: &Config,
    gate: &Gate,
    cli: &Cli,
    fallback_profile: Option<&str>,
    served: &[String],
) -> Result<(Stack, Option<String>, ProfileOverrides)> {
    let unread = Gate::unread(gate.root())?;
    open_selected_stack_with(config, cli, fallback_profile, served, |profile| {
        open_stack(config, &unread, profile)
    })
}

/// Whether a project's alias moved `resolution` to another profile than the
/// stack's own.
fn moved_by_project_alias(stack: &Stack, resolution: &ModelResolution) -> bool {
    resolution.choice.profile != stack.name()
        && resolution
            .alias
            .as_deref()
            .is_some_and(|alias| stack.is_project_alias(alias))
}

fn open_selected_stack_with(
    user: &Config,
    cli: &Cli,
    fallback_profile: Option<&str>,
    served: &[String],
    open: impl Fn(Option<&str>) -> Result<(Stack, Option<String>)>,
) -> Result<(Stack, Option<String>, ProfileOverrides)> {
    let (mut stack, notice) = open(cli.profile.as_deref().or(fallback_profile))?;
    let mut flags = cli.profile_overrides()?;
    if let Some(text) = &cli.model {
        let resolution = stack.resolve_model(stack.name(), served, text)?;
        if let Some(said) = resolution.notice(stack.name(), |alias| stack.alias_source(alias)) {
            eprintln!("{}", ui::safe(&said));
        }
        let alias_moved = resolution.alias.is_some();
        let choice = resolution.choice;
        if choice.profile != stack.name() {
            stack = stack.moved_to(user, &choice.profile)?;
            if alias_moved {
                let dropped = flags.retain_portable()?;
                if let Some(said) = dropped_flags_notice(stack.name(), &dropped) {
                    eprintln!("{}", ui::safe(&said));
                }
            }
        }
        flags.set_model(&choice.model)?;
    }
    Ok((stack, notice, flags))
}

/// How long the session start waits for the active server to list its models.
const SERVED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// The model ids the active profile's server serves, for `--model` text that a
/// project's alias would move to another profile: an id the server serves is
/// not redirected. Asked once, on the session start path and nowhere else, and
/// only when the answer matters. A server that does not answer within a few
/// seconds leaves the alias in force; the second value says so.
pub(crate) async fn served_for_start(
    config: &Config,
    gate: &Gate,
    cli: &Cli,
    fallback_profile: Option<&str>,
) -> (Vec<String>, Option<String>) {
    let Some(text) = &cli.model else {
        return (Vec::new(), None);
    };
    let Ok((stack, _)) = open_stack(config, gate, cli.profile.as_deref().or(fallback_profile))
    else {
        return (Vec::new(), None);
    };
    let Ok(resolution) = stack.resolve_model(stack.name(), &[], text) else {
        return (Vec::new(), None);
    };
    if !moved_by_project_alias(&stack, &resolution) {
        return (Vec::new(), None);
    }
    let asked = async {
        let flags = cli.profile_overrides()?;
        let resolved = stack.resolve(ProfileOverrides::default(), &flags)?;
        let catalog = Endpoint::new(resolved.profile)?.discover_models().await?;
        anyhow::Ok(crate::interactive::served_ids(&catalog))
    };
    match tokio::time::timeout(SERVED_TIMEOUT, asked).await {
        Ok(Ok(ids)) => (ids, None),
        Ok(Err(_)) | Err(_) => (
            Vec::new(),
            Some(format!(
                "The server of '{}' did not answer in {} seconds, so alias '{text}' applies.",
                ui::safe(stack.name()),
                SERVED_TIMEOUT.as_secs()
            )),
        ),
    }
}

/// Print the profile a session would run, with credentials hidden, and which
/// settings did not come from the user's own profile and from where. `config
/// show --effective` and `doctor` print it, so they cannot disagree.
pub(crate) fn print_effective(stack: &Stack, resolved: &Resolved) -> Result<()> {
    println!(
        "Effective profile '{}':\n{}",
        ui::safe(stack.name()),
        ui::safe(&toml::to_string_pretty(&resolved.profile.redacted())?)
    );
    if stack.project_files().is_empty() {
        println!("Project settings: none in effect");
    } else {
        println!("Project settings:");
        for path in stack.project_files() {
            println!("  {}", ui::safe(&path.display().to_string()));
        }
    }
    if resolved.provenance.is_empty() {
        println!("Every setting is from your own profile.");
    } else {
        println!("Settings not from your own profile:");
        for (key, source) in resolved.provenance.iter() {
            println!("  {}: {}", ui::safe(key), ui::safe(&source.to_string()));
        }
    }
    Ok(())
}

/// The settings of `profile` that will not reach the model, as warnings: the
/// sampling fields its API rejects and a reasoning effort its model ignores.
fn sampling_issues(scope: &str, profile: &Profile) -> Vec<ConfigIssue> {
    builder_app::agent::request_notes::notes_for(profile, profile.context_window(None))
        .into_iter()
        .map(|message| ConfigIssue {
            severity: ConfigIssueSeverity::Warning,
            scope: scope.to_owned(),
            message,
        })
        .collect()
}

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
            .with_context(|| format!("Unknown profile '{name}'. Use builder config add."))?;
        let output = mutate(&mut profile)?;
        profile.validate()?;
        latest.profiles.insert(name.clone(), profile);
        Ok((name, output))
    })?;
    report_unflushed(warning);
    Ok(saved)
}

pub(crate) fn validate_transient_override_scope(cli: &Cli) -> Result<()> {
    ensure!(
        !(cli.pick_model && cli.model.is_some()),
        "--model and --pick-model cannot be used together: --model names the model, --pick-model asks for one"
    );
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
        ) && (cli.model.is_some() || cli.base_url.is_some() || cli.effort.is_some()))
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
                        | crate::cli::Command::Models { .. }
                        | crate::cli::Command::Config {
                            command: ConfigCommand::Show { effective: true }
                                | ConfigCommand::Validate
                        }
                )
            ),
            "Transient --model, --base-url, --effort, and --set overrides only apply to chat/run/resume, remote, doctor/models, or config show --effective and validate."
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
                    | crate::cli::Command::Models { .. }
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
    baseline: &mut ConfigBaseline,
    config_home: &Path,
) -> Result<()> {
    match command {
        ConfigCommand::Pipeline { command } => match command {
            PipelineCommand::Show => {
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
            }
            PipelineCommand::Set { settings } => {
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
            }
            PipelineCommand::Reset => {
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
            }
        },
        ConfigCommand::Init => {
            // Creates the file when there is none and leaves an existing one as it is.
            let ((), warning) = config.update(config_home, Some(baseline), |_| Ok(()))?;
            report_unflushed(warning);
            println!("{}", config_home.join("config.toml").display());
        }
        ConfigCommand::Show { effective: false } => {
            println!("{}", ui::safe(&toml::to_string_pretty(&config.redacted())?))
        }
        ConfigCommand::Show { effective: true } => {
            let gate = Gate::read(&cli.workspace, &config.trusted_workspaces)?;
            let (stack, notice, flags) = open_selected_stack(config, &gate, cli, None, &[])?;
            notice
                .iter()
                .for_each(|notice| eprintln!("{}", ui::safe(notice)));
            let resolved = stack.resolve(ProfileOverrides::default(), &flags)?;
            print_effective(&stack, &resolved)?;
        }
        ConfigCommand::Validate => {
            let gate = Gate::read(&cli.workspace, &config.trusted_workspaces)?;
            let (stack, notice, flags) = open_selected_stack(config, &gate, cli, None, &[])?;
            notice
                .iter()
                .for_each(|notice| eprintln!("{}", ui::safe(notice)));
            let mut issues = stack.config().validate_all();
            issues.extend(
                builder_tools::security::permission_warnings::permission_warnings(
                    &stack.config().permissions,
                )
                .into_iter()
                .map(|message| ConfigIssue {
                    severity: ConfigIssueSeverity::Warning,
                    scope: "permissions".to_owned(),
                    message,
                }),
            );
            let mut notes: Vec<ConfigIssue> = Vec::new();
            let mut report_error = |scope: &str, error: anyhow::Error| {
                issues.push(ConfigIssue {
                    severity: ConfigIssueSeverity::Error,
                    scope: scope.to_owned(),
                    message: format!("{error:#}"),
                });
            };
            match stack.resolve(ProfileOverrides::default(), &flags) {
                Err(error) => report_error("effective profile", error),
                Ok(resolved) => {
                    if let Err(error) = stack.config().check_run(stack.name(), &resolved.profile) {
                        report_error("effective profile", error);
                    }
                    // What the profile asks that will not reach the model.
                    notes.extend(sampling_issues("effective profile", &resolved.profile));
                }
            }
            for (name, profile) in &stack.config().profiles {
                notes.extend(sampling_issues(&format!("profiles.{name}"), profile));
            }
            issues.extend(notes);
            let mut errors = 0;
            for issue in &issues {
                let label = match issue.severity {
                    ConfigIssueSeverity::Warning => "warning",
                    ConfigIssueSeverity::Error => {
                        errors += 1;
                        "error"
                    }
                };
                println!(
                    "  [{label}] {}: {}",
                    ui::safe(&issue.scope),
                    ui::safe(&issue.message)
                );
            }
            ensure!(
                errors == 0,
                "Configuration validation failed with {errors} error(s)"
            );
            println!(
                "✓ configuration valid ({} warning(s))",
                issues.len() - errors
            );
        }
        ConfigCommand::Set { assignments } => {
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
        }
        ConfigCommand::Remove { name } => {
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
        }
        ConfigCommand::Import {
            path,
            format,
            replace,
            activate,
        } => {
            let imported = config::import::read(path, (*format).into())?;
            let names: Vec<_> = imported.config.profiles.keys().cloned().collect();
            let (warnings, unflushed) = config.update(config_home, Some(baseline), |latest| {
                imported.merge(latest, *replace, *activate)
            })?;
            report_unflushed(unflushed);
            for name in names {
                println!("Imported profile: {}", ui::safe(&name));
            }
            for warning in warnings {
                eprintln!("{}", ui::safe(&warning));
            }
            println!("Default profile: {}", ui::safe(&config.default_profile));
        }
        ConfigCommand::Model { model } => {
            let (name, ()) = update_profile(
                config_home,
                baseline,
                config,
                cli.profile.as_deref(),
                |profile| {
                    profile.model = model.clone();
                    Ok(())
                },
            )?;
            println!("Updated {} model: {}", ui::safe(&name), ui::safe(model));
        }
        ConfigCommand::Presets => print_presets("builder config connect"),
        ConfigCommand::Connect {
            preset,
            name,
            default,
        } => {
            let ((preset, name), warning) =
                config.update(config_home, Some(baseline), |latest| {
                    latest.connect_preset(preset, name.as_deref(), *default)
                })?;
            report_unflushed(warning);
            println!("{}", connect_report(preset, &name));
        }
        ConfigCommand::Use { name } => {
            let ((), warning) = config.update(config_home, Some(baseline), |latest| {
                latest.profile(Some(name))?;
                latest.default_profile = name.clone();
                Ok(())
            })?;
            report_unflushed(warning);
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
            let api: config::Api = (*api).into();
            let base_url = match (base_url, api.default_base_url()) {
                (Some(url), _) => url.clone(),
                (None, Some(url)) => url.into(),
                (None, None) => anyhow::bail!("--base-url is required for api {api}"),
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
            let (name, warning) = config.update(config_home, Some(baseline), |latest| {
                latest.add_profile(name, profile, false)
            })?;
            report_unflushed(warning);
            println!("Saved profile {}", ui::safe(&name));
        }
    }
    Ok(())
}

/// The built-in provider presets `connect` takes, one per line.
pub(crate) fn print_presets(usage: &str) {
    println!();
    for preset in config::all_presets() {
        println!(
            "  {:<16} {} · {} · {}",
            ui::safe(preset.id),
            preset.api,
            if preset.is_local() { "local" } else { "hosted" },
            ui::safe(preset.model)
        );
        println!("  {:<16} {}", "", ui::safe(preset.description));
    }
    println!("\n  Usage: {usage} <preset> [name]\n");
}

/// Tell the user that a config save went through but its directory could not
/// be flushed to disk, the warning [`Config::update`] returns.
pub(crate) fn report_unflushed(warning: Option<String>) {
    if let Some(warning) = warning {
        eprintln!("{}", ui::safe(&warning));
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
            "\n  It reads its key from {unset}, or store a key with `builder config token -p {}`.",
            ui::safe(name)
        ));
    }
    report
}

/// RAII guard that restores terminal raw mode on every exit path, including
/// `Ctrl+C`, I/O errors, or panics, so local echo is never leaked off.
struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Apply one terminal event while reading a hidden secret line.
fn apply_secret_event(
    line: &mut String,
    event: crossterm::event::Event,
) -> Result<std::ops::ControlFlow<()>> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
    use std::ops::ControlFlow;

    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            match key.code {
                KeyCode::Enter => return Ok(ControlFlow::Break(())),
                KeyCode::Char('c' | 'C') if ctrl && !alt => anyhow::bail!("Cancelled"),
                KeyCode::Char('d' | 'D') if ctrl && !alt => return Ok(ControlFlow::Break(())),
                KeyCode::Char('u' | 'U') if ctrl && !alt => line.clear(),
                KeyCode::Backspace => {
                    line.pop();
                }
                KeyCode::Char(c) if !ctrl || alt => {
                    line.push(c);
                }
                _ => {}
            }
        }
        Event::Paste(text) => {
            line.push_str(text.trim_end_matches(['\r', '\n']));
        }
        _ => {}
    }
    Ok(ControlFlow::Continue(()))
}

/// Reads one line from stdin without echo when it is a terminal (on all
/// platforms, using raw key reading with an RAII restore guard); piped input
/// (`pbpaste | builder config token`) is read as-is.
fn read_secret(prompt: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.is_terminal() {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
        let result = (|| -> Result<()> {
            let _guard = RawModeGuard::enter()?;
            loop {
                let event = crossterm::event::read()?;
                if apply_secret_event(&mut line, event)?.is_break() {
                    return Ok(());
                }
            }
        })();
        eprintln!();
        result?;
    } else {
        stdin.lock().read_line(&mut line)?;
    }
    Ok(line.trim().to_owned())
}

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
            vec![
                "builder",
                "--model",
                "qwen4",
                "config",
                "show",
                "--effective",
            ],
            vec!["builder", "--set", "stream=false", "config", "validate"],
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
    fn profile_updates_persist_valid_edits_and_reject_concurrent_changes() {
        let home = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.save(home.path()).unwrap();
        let (_, mut baseline) = Config::load_with_baseline(home.path()).unwrap();

        let (name, ()) = update_profile(home.path(), &mut baseline, &mut config, None, |profile| {
            profile.model = "qwen4-35b".into();
            Ok(())
        })
        .unwrap();
        assert_eq!(name, "local");
        assert_eq!(config.profiles["local"].model, "qwen4-35b");
        assert_eq!(
            Config::load(home.path()).unwrap().profiles["local"].model,
            "qwen4-35b"
        );

        // Invalid profile updates fail validation without modifying disk.
        let invalid = update_profile(home.path(), &mut baseline, &mut config, None, |profile| {
            profile.model.clear();
            Ok(())
        });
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

        let err = update_profile(home.path(), &mut baseline, &mut config, None, |profile| {
            profile.model = "stale-overwrite".into();
            Ok(())
        })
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
    fn hidden_secret_input_handles_typing_backspace_release_and_ctrl_c() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
        let mut buf = String::new();
        let press = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));

        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Char('s'), KeyModifiers::NONE))
                .unwrap()
                .is_continue()
        );
        // Release events (emitted on Windows) must be ignored.
        let mut release = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert!(
            apply_secret_event(&mut buf, Event::Key(release))
                .unwrap()
                .is_continue()
        );
        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Char('x'), KeyModifiers::NONE))
                .unwrap()
                .is_continue()
        );
        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Backspace, KeyModifiers::NONE))
                .unwrap()
                .is_continue()
        );
        assert!(
            apply_secret_event(&mut buf, Event::Paste("k-123\n".into()))
                .unwrap()
                .is_continue()
        );
        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap()
                .is_break()
        );
        assert_eq!(buf, "sk-123");

        // Windows AltGr (CONTROL | ALT) characters like '@' and '\\' must be kept.
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Char('@'), altgr))
                .unwrap()
                .is_continue()
        );
        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Char('\\'), altgr))
                .unwrap()
                .is_continue()
        );
        assert_eq!(buf, "sk-123@\\");

        // Caps Lock Ctrl+U clears the buffer; Caps Lock Ctrl+D ends input.
        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Char('U'), KeyModifiers::CONTROL))
                .unwrap()
                .is_continue()
        );
        assert!(buf.is_empty());
        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Char('D'), KeyModifiers::CONTROL))
                .unwrap()
                .is_break()
        );

        // Ctrl+C (with or without Caps Lock) cancels with an error.
        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Char('c'), KeyModifiers::CONTROL)).is_err()
        );
        assert!(
            apply_secret_event(&mut buf, press(KeyCode::Char('C'), KeyModifiers::CONTROL)).is_err()
        );
    }
}
