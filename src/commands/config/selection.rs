//! CLI profile/stack selection, effective-profile printing, and transient
//! override scope validation.
use crate::cli::{Cli, ConfigCommand, PipelineCommand};
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_app::bootstrap::startup::open_stack;
use builder_config::{
    Config, Gate, ModelResolution, ProfileOverrides, Resolved, Stack, dropped_flags_notice,
};
use builder_provider::Endpoint;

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
    if resolved.sources.is_empty() {
        println!("Every setting is from your own profile.");
    } else {
        println!("Settings not from your own profile:");
        for (key, source) in resolved.sources.iter() {
            println!("  {}: {}", ui::safe(key), ui::safe(&source.to_string()));
        }
    }
    Ok(())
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
                        | crate::cli::Command::Acp
                        | crate::cli::Command::Remote { .. }
                        | crate::cli::Command::Doctor
                        | crate::cli::Command::Models { .. }
                        | crate::cli::Command::Config {
                            command: ConfigCommand::Show { effective: true }
                                | ConfigCommand::Validate
                        }
                )
            ),
            "Transient --model, --base-url, --effort, and --set overrides only apply to chat/run/resume, acp, remote, doctor/models, or config show --effective and validate."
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
                    | crate::cli::Command::Acp
                    | crate::cli::Command::Remote { .. }
                    | crate::cli::Command::Doctor
                    | crate::cli::Command::Models { .. }
                    | crate::cli::Command::Config {
                        command: ConfigCommand::Show { effective: true }
                            | ConfigCommand::Validate
                            | ConfigCommand::Pipeline {
                                command: PipelineCommand::Show
                                    | PipelineCommand::Set { .. }
                                    | PipelineCommand::Reset
                            }
                    }
            )
        ),
        "Transient --pipeline overrides apply to chat/run/resume, acp, remote, doctor/models, config show --effective, config validate, or config pipeline show. Use config pipeline set to save changes."
    );
    Ok(())
}
