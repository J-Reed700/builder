//! `/review`: gathers the change into an isolated checkout and runs structured
//! checklist-verified code review (see [`builder_app::review`]).
//!
//! Resolution order for plain `/review [PR|URL|BRANCH]`:
//! 1. If `config.review_panel` has models configured, runs them sequentially in
//!    order on fresh isolated contexts (automatically switching `llama-gate`
//!    models between reviewers) and prints a side-by-side consensus report.
//! 2. Else if `routing.reviewer` is configured, runs a fresh isolated review on
//!    that reviewer (switching `llama-gate` if needed) instead of the active
//!    implementer model.
//! 3. Else runs in-place on the active session model.
//!
//! Explicit overrides:
//! - `/review --panel [PR|URL|BRANCH]` (or `/review panel ...`) — opens the
//!   interactive multi-select picker to choose/reorder/save panel models
//! - `/review --models m1,m2,m3 [PR|URL|BRANCH]` — runs those exact models in
//!   order
//! - `/review --current [PR|URL|BRANCH]` (alias `--single`) — forces an
//!   in-place review on the active session model
//! - `/review lesson TEXT` — appends a rule to `.buildog/review.md`

mod panel;
mod render;
pub(super) mod select;
mod single;
#[cfg(test)]
mod tests;

use self::{
    panel::{Background, run_panel_review},
    select::{
        initial_panel_members, parse_member_specs, resolve_default_members, select_panel_members,
    },
    single::run_single_review,
};
use super::{TerminalSession, overrides::split_args};
use anyhow::{Context, Result, ensure};
use builder::terminal::ui;
use builder_app::{
    agent::{Agent, SubagentManager},
    maintenance::IdleWorker,
    review::{checklist, intake},
    session,
};
use builder_provider::Endpoint;
use builder_store::Store;
use console::style;

/// The diff the review's request carries, at most; the model reads the
/// rest from the checkout.
pub(super) const DIFF_BYTES: usize = 48 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReviewInvocation {
    Lesson(String),
    Auto {
        target: intake::Target,
    },
    Current {
        target: intake::Target,
    },
    PanelPicker {
        target: intake::Target,
    },
    PanelExplicit {
        models: Vec<String>,
        target: intake::Target,
    },
}

pub(super) async fn handle_review_command(
    arguments: &str,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    idle_work: &mut Option<IdleWorker>,
    subagents: &SubagentManager,
) -> Result<()> {
    let invocation = parse_invocation(arguments)?;
    match invocation {
        ReviewInvocation::Lesson(lesson) => {
            let path = checklist::append_lesson(agent.workspace.root(), &lesson)?;
            tui_println!(
                "{} Added to {}; every /review checks it from now on.",
                style("✓").green(),
                ui::safe(&path.display().to_string())
            );
            Ok(())
        }
        ReviewInvocation::Current { target } => {
            run_single_review(
                arguments.trim(),
                target,
                plain,
                agent,
                store,
                state,
                idle_work,
            )
            .await
        }
        ReviewInvocation::Auto { target } => {
            state.refresh_config_from_disk();
            if let Some(members) = resolve_default_members(state)? {
                let background = Background {
                    idle_work,
                    subagents,
                };
                return run_panel_review(target, members, plain, agent, store, state, background)
                    .await;
            }
            run_single_review(
                arguments.trim(),
                target,
                plain,
                agent,
                store,
                state,
                idle_work,
            )
            .await
        }
        ReviewInvocation::PanelPicker { target } => {
            state.refresh_config_from_disk();
            let members = select_panel_members(plain, agent, state).await?;
            let Some(members) = members else {
                tui_println!("Cancelled /review panel.");
                return Ok(());
            };
            let background = Background {
                idle_work,
                subagents,
            };
            run_panel_review(target, members, plain, agent, store, state, background).await
        }
        ReviewInvocation::PanelExplicit { models, target } => {
            state.refresh_config_from_disk();
            let members = parse_member_specs(&models, state)?;
            let background = Background {
                idle_work,
                subagents,
            };
            run_panel_review(target, members, plain, agent, store, state, background).await
        }
    }
}

pub(super) fn parse_invocation(arguments: &str) -> Result<ReviewInvocation> {
    let trimmed = arguments.trim();
    if let Some(text) = lesson(trimmed) {
        return Ok(ReviewInvocation::Lesson(text.to_owned()));
    }
    if trimmed.is_empty() {
        return Ok(ReviewInvocation::Auto {
            target: intake::Target::Working,
        });
    }
    let tokens = split_args(trimmed)?;
    let mut panel_picker = false;
    let mut force_current = false;
    let mut explicit_models_flag = false;
    let mut explicit_models: Vec<String> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0;

    while idx < tokens.len() {
        let token = tokens[idx].as_str();
        match token {
            "--panel" | "panel"
                if !panel_picker
                    && !force_current
                    && !explicit_models_flag
                    && positionals.is_empty() =>
            {
                panel_picker = true;
            }
            "--panel" => {
                panel_picker = true;
            }
            "--current" | "--single" => {
                force_current = true;
            }
            "--models" | "-m" => {
                explicit_models_flag = true;
                idx += 1;
                let value = tokens
                    .get(idx)
                    .context("Usage: /review --models m1,m2,... [PR|URL|BRANCH]")?;
                push_model_list(value, &mut explicit_models);
            }
            _ if let Some(value) = token.strip_prefix("--models=") => {
                explicit_models_flag = true;
                push_model_list(value, &mut explicit_models);
            }
            _ if let Some(value) = token.strip_prefix("-m=") => {
                explicit_models_flag = true;
                push_model_list(value, &mut explicit_models);
            }
            _ => positionals.push(token.to_owned()),
        }
        idx += 1;
    }

    let mode_count =
        usize::from(panel_picker) + usize::from(force_current) + usize::from(explicit_models_flag);
    ensure!(
        mode_count <= 1,
        "Use only one of --panel, --models, or --current"
    );
    if explicit_models_flag {
        ensure!(
            !explicit_models.is_empty(),
            "Usage: /review --models m1,m2,... [PR|URL|BRANCH]"
        );
    }
    ensure!(
        positionals.len() <= 1,
        "Usage: /review [--panel|--models m1,m2,...|--current] [PR|URL|BRANCH] or /review lesson <text>"
    );
    let target = match positionals.first() {
        Some(arg) => intake::Target::parse(arg)?,
        None => intake::Target::Working,
    };
    if panel_picker {
        Ok(ReviewInvocation::PanelPicker { target })
    } else if force_current {
        Ok(ReviewInvocation::Current { target })
    } else if explicit_models_flag {
        Ok(ReviewInvocation::PanelExplicit {
            models: explicit_models,
            target,
        })
    } else {
        Ok(ReviewInvocation::Auto { target })
    }
}

fn push_model_list(raw: &str, out: &mut Vec<String>) {
    for part in raw.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    }
}

/// The text of `/review lesson TEXT`, quotes around it dropped.
pub(super) fn lesson(arguments: &str) -> Option<&str> {
    let rest = arguments.strip_prefix("lesson")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let text = rest.trim();
    Some(
        text.strip_prefix('"')
            .and_then(|inner| inner.strip_suffix('"'))
            .unwrap_or(text),
    )
}

/// Saved `review_panel` members from `config.toml`, reused by `/routing`.
pub(in crate::interactive) fn saved_panel_members(
    state: &session::Session,
) -> Vec<builder::terminal::input::review_panel::PanelMember> {
    initial_panel_members(state)
}
