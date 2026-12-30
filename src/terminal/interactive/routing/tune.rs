//! Per-model settings tuning (`/routing tune [role]` and in-screen tuning).
use super::{
    screen::{Report, said},
    view::{model_settings_for, print_table, runs_on},
};
use anyhow::{Context, Result};
use builder::terminal::{
    input::{
        menu::Screen,
        model_settings::{self, EditOutcome, ModelSettingsMenu},
        routing::role_label,
    },
    ui,
};
use builder_app::{agent::Agent, session};
use builder_config::ModelSettings;
use builder_provider::Endpoint;
use std::io::{self, IsTerminal};

/// The profile and model whose settings `/routing tune [role]` edits: the ones
/// the role runs on ([`runs_on`]), or without a role the session's own.
pub(super) fn resolve_tune_target(
    role: Option<&str>,
    state: &session::Session,
) -> Result<(String, String)> {
    let Some(role) = role else {
        return Ok((state.profile_name.clone(), state.session_model().to_owned()));
    };
    let table = state.router.role_table();
    let row = table
        .rows
        .iter()
        .find(|row| row.role.eq_ignore_ascii_case(role))
        .with_context(|| format!("Unknown role '{role}'"))?;
    runs_on(row, state).with_context(|| match &row.target {
        Some(target) => format!(
            "{}'s target '{target}' does not resolve; choose a model first.",
            role_label(row.role)
        ),
        None => format!("{} is unset; choose a model first.", role_label(row.role)),
    })
}

/// Open the interactive per-model settings editor from inside `/routing` and
/// persist any saved change to `config.toml` immediately.
pub(super) async fn tune_role(
    role: &str,
    agent: &mut Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<Report> {
    let (profile_name, model) = resolve_tune_target(Some(role), state)?;
    run_tune_editor(&profile_name, &model, agent, state).await
}

/// Handle `/routing tune [role]` directly from chat.
pub(super) async fn tune_standalone(
    role: Option<&str>,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<()> {
    let (profile_name, model) = resolve_tune_target(role, state)?;
    if plain || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        let current = model_settings_for(state, &profile_name, &model).unwrap_or_default();
        match model_settings::summarize(&current) {
            Some(summary) => tui_println!(
                "\n  Model settings for '{}' on '{}': {}\n",
                ui::safe(&model),
                ui::safe(&profile_name),
                ui::safe(&summary)
            ),
            None => tui_println!(
                "\n  Model '{}' on '{}' inherits all profile defaults (open `/routing` in an interactive terminal to tune).\n",
                ui::safe(&model),
                ui::safe(&profile_name)
            ),
        }
        return Ok(());
    }
    let (note, alert) = run_tune_editor(&profile_name, &model, agent, state).await?;
    if alert {
        tui_println!("\n  Warning: {}\n", ui::safe(&note));
    } else {
        tui_println!("\n  {}\n", ui::safe(&note));
    }
    print_table(state);
    Ok(())
}

/// Edit the settings of `model` on `profile_name` until they are saved or the
/// edit is cancelled. A save that is refused says why in the editor, with the
/// edit still there.
async fn run_tune_editor(
    profile_name: &str,
    model: &str,
    agent: &mut Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<Report> {
    state.reload_config()?;
    let base = if profile_name == state.profile_name {
        state.stack.base().clone()
    } else {
        let profile = state.config.profiles.get(profile_name).cloned();
        profile.with_context(|| format!("Profile '{profile_name}' not found in config.toml"))?
    };
    let current = base.models.get(model).cloned().unwrap_or_default();
    let mut editor = ModelSettingsMenu::new(profile_name, model, &base, current);
    let _screen = Screen::enter()?;
    loop {
        let EditOutcome::Save(next) = editor.run()? else {
            return Ok(said(format!("Settings for '{model}' unchanged.")));
        };
        match state
            .save_model_settings(profile_name, model, next.clone(), agent)
            .await
        {
            Ok(warning) => return Ok(tuned(profile_name, model, &next, warning, state)),
            Err(error) => editor.refuse(format!("{error:#}")),
        }
    }
}

/// The report for settings saved for `model` on `profile_name`. It alerts when
/// config.toml may not have reached the disk, and when the session sets some
/// of them itself, which then still win.
pub(super) fn tuned(
    profile_name: &str,
    model: &str,
    saved: &ModelSettings,
    warning: Option<String>,
    state: &session::Session,
) -> Report {
    let mut note = match model_settings::summarize(saved) {
        Some(summary) => format!("Saved settings for '{model}' on '{profile_name}': {summary}."),
        None => format!(
            "Cleared tuned settings for '{model}' on '{profile_name}' (now inherits profile)."
        ),
    };
    let mut kept = saved.set_keys();
    kept.retain(|key| profile_name == state.profile_name && state.overrides().get(key).is_some());
    if !kept.is_empty() {
        note.push_str(&format!(
            " This session sets {} itself, and that still wins here.",
            kept.join(", ")
        ));
    }
    let alert = warning.is_some() || !kept.is_empty();
    if let Some(warning) = warning {
        note = format!("{note} {warning}");
    }
    (note, alert)
}
