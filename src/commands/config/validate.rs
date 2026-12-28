//! `builder config validate` diagnostics and issue reporting.
use super::selection::open_selected_stack;
use crate::cli::Cli;
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_config::{
    Config, ConfigIssue, ConfigIssueSeverity, Gate, Profile, ProfileOverrides, Stack,
};

pub(super) fn run(cli: &Cli, config: &Config) -> Result<()> {
    let gate = Gate::read(&cli.workspace, &config.trusted_workspaces)?;
    let (stack, notice, flags) = open_selected_stack(config, &gate, cli, None, &[])?;
    if let Some(notice) = notice {
        eprintln!("{}", ui::safe(&notice));
    }
    let issues = collect_issues(&stack, &flags);
    let errors = print_issues(&issues);
    ensure!(
        errors == 0,
        "Configuration validation failed with {errors} error(s)"
    );
    println!(
        "✓ configuration valid ({} warning(s))",
        issues.len() - errors
    );
    Ok(())
}

fn collect_issues(stack: &Stack, flags: &ProfileOverrides) -> Vec<ConfigIssue> {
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
    let mut notes = Vec::new();
    let mut report_error = |scope: &str, error: anyhow::Error| {
        issues.push(ConfigIssue {
            severity: ConfigIssueSeverity::Error,
            scope: scope.to_owned(),
            message: format!("{error:#}"),
        });
    };
    match stack.resolve(ProfileOverrides::default(), flags) {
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
    issues
}

fn print_issues(issues: &[ConfigIssue]) -> usize {
    let mut errors = 0;
    for issue in issues {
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
    errors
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
