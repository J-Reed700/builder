//! The config stack where an agent starts. Every start (the CLI, a scheduled
//! run, a remote chat) opens the stack here and checks what it resolves with
//! [`Config::check_run`], so none of them can run on a profile that skips a
//! project's settings or the checks a start owes: [`open_stack`] and
//! [`start_profile`].
use crate::{agent::SYSTEM, instructions::InstructionLoader};
use anyhow::{Context, Result};
use builder_core::config::{Config, ProfileOverrides, Resolved, Stack, load_project, trust};
use std::path::Path;

/// The config stack for a session in `workspace`: the user's `config` plus,
/// when the workspace is trusted, its project settings. `requested` is an
/// explicit profile choice (`--profile`, or the profile a saved session used).
///
/// Trust is the one check hooks and MCP servers use (`config::trust`),
/// decided from the user's config alone. The second value is the notice for
/// project files an untrusted workspace has, which `Workspace::notices` also
/// reports, so a caller that opens the workspace afterwards can drop it.
pub fn open_stack(
    config: &Config,
    workspace: &Path,
    requested: Option<&str>,
) -> Result<(Stack, Option<String>)> {
    let root = workspace
        .canonicalize()
        .context("Workspace does not exist")?;
    let state = trust::trust_state(&root, &config.trusted_workspaces);
    if state.is_trusted() {
        let project = load_project(&root)?;
        Ok((Stack::open(config, &project, requested)?, None))
    } else {
        let notice = trust::untrusted_notice(&root, state);
        Ok((Stack::open(config, &[], requested)?, notice))
    }
}

/// [`open_stack`], [`Stack::resolve`] and [`Config::check_run`] in one: the
/// profile a run for `workspace` starts on, for starts with no session
/// overrides of their own to restore.
pub fn start_profile(
    config: &Config,
    workspace: &Path,
    requested: Option<&str>,
    flags: &ProfileOverrides,
) -> Result<(Stack, Resolved)> {
    let (stack, _) = open_stack(config, workspace, requested)?;
    let resolved = stack.resolve(ProfileOverrides::default(), flags)?;
    stack.config().check_run(stack.name(), &resolved.profile)?;
    Ok((stack, resolved))
}

/// The system prompt a new session starts with, built here and nowhere else:
/// the agent's own, the workspace, what a trusted project's `system_prompt`
/// adds, `unattended` for a run nobody watches, and the workspace's static
/// instructions. The session keeps it, so a resumed session does not see a
/// later change to the project's text. Subagents have prompts of their own and
/// do not carry it.
pub fn system_prompt(
    stack: &Stack,
    workspace: &Path,
    config_home: &Path,
    unattended: Option<&str>,
) -> String {
    let mut prompt = format!("{SYSTEM}\n\nWorkspace: {}", workspace.display());
    if let Some(text) = stack.system_prompt() {
        prompt.push_str("\n\nProject instructions from its settings:\n");
        prompt.push_str(text);
    }
    if let Some(text) = unattended {
        prompt.push_str("\n\n");
        prompt.push_str(text);
    }
    InstructionLoader::new(workspace, Some(config_home)).append_static_instructions(&mut prompt);
    prompt
}
