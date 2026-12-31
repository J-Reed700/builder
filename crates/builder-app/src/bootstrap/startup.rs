//! The config stack where an agent starts. Every start (the CLI, a scheduled
//! run, a remote chat) opens the stack here and checks what it resolves with
//! [`Config::check_run`], so none of them can run on a profile that skips a
//! project's settings or the checks a start owes: [`open_stack`] and
//! [`start_profile`].
use crate::{agent::SYSTEM, agent::instructions::InstructionLoader};
use anyhow::Result;
use builder_config::{
    Config, Gate, ProfileOverrides, Resolved, SessionProfileRepository, Stack, load_project,
};
use builder_core::domain::image::ImageRepository;
use builder_core::domain::session::SessionRepository;
use std::path::Path;

/// The config stack for a session in the workspace `gate` was read for: the
/// user's `config` plus, when the gate found the workspace trusted, its
/// project settings. `requested` is an explicit profile choice (`--profile`,
/// or the profile a saved session used).
///
/// Trust is the one check hooks and MCP servers use (`config::trust::Gate`),
/// and the project settings are parsed from the bytes the gate read, the same
/// ones the workspace's hooks and MCP servers load from. The second value is
/// the notice for project files an untrusted workspace has, which
/// `Workspace::notices` also reports, so a caller that opens the workspace
/// afterwards can drop it.
pub fn open_stack(
    config: &Config,
    gate: &Gate,
    requested: Option<&str>,
) -> Result<(Stack, Option<String>)> {
    let project = load_project(gate)?;
    let stack = Stack::open(config, &project, requested)?;
    let notice = gate
        .notice()
        .into_iter()
        .chain(stack.notices().iter().cloned())
        .collect::<Vec<_>>();
    Ok((stack, (!notice.is_empty()).then(|| notice.join("\n"))))
}

/// [`open_stack`], [`Stack::resolve`] and [`Config::check_run`] in one: the
/// profile a run for the gate's workspace starts on, for starts with no session
/// overrides of their own to restore.
pub fn start_profile(
    config: &Config,
    gate: &Gate,
    requested: Option<&str>,
    flags: &ProfileOverrides,
) -> Result<(Stack, Resolved)> {
    let (stack, _) = open_stack(config, gate, requested)?;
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
    for warning in
        InstructionLoader::new(workspace, Some(config_home)).append_static_instructions(&mut prompt)
    {
        eprintln!("warning: {warning}");
    }
    prompt
}

/// The overrides a session saved, for the profile `stack` selects, read
/// without writing, and what to tell the user about them. A session saved on
/// another profile has none there: its overrides were made for that profile,
/// so it starts on this one from the profile alone, as after a `/profile`
/// move. Of the rest, one that no longer validates is dropped, and so are the
/// endpoint-bound ones when `config.toml` has pointed the profile at another
/// server since they were saved. They were typed for the old server; applied
/// to the new one they would reach it with its own credentials, as on any
/// other move to another endpoint ([`ProfileOverrides::retain_portable`]). A
/// remote chat reads its overrides here for every request.
///
/// # Errors
/// The session record cannot be read.
pub fn saved_overrides(
    store: &(impl SessionRepository + SessionProfileRepository),
    session: &str,
    stack: &Stack,
) -> Result<(ProfileOverrides, Vec<String>)> {
    if store.session(session)?.profile != stack.name() {
        return Ok((ProfileOverrides::default(), Vec::new()));
    }
    // Read before anything is rewritten, which would record the new server.
    let saved_endpoint = store.session_endpoint(session)?;
    let (mut restored, dropped) = store.session_overrides(session, stack.base())?;
    let mut warnings: Vec<String> = dropped
        .into_iter()
        .map(|message| format!("Warning: dropped saved override {message}; resuming without it."))
        .collect();
    if !saved_endpoint.is_empty() && !stack.base().is_saved_endpoint(&saved_endpoint) {
        let dropped = restored.retain_portable()?;
        if !dropped.is_empty() {
            warnings.push(format!(
                "Overrides saved for another endpoint no longer apply on '{}': {}",
                stack.name(),
                dropped.join(", ")
            ));
        }
    }
    Ok((restored, warnings))
}

/// [`saved_overrides`] for a session that resumes: when anything was dropped,
/// the record is written again without it, so the session goes on from what
/// it runs.
///
/// # Errors
/// The session record cannot be read or rewritten.
pub fn resumed_overrides(
    store: &mut (impl SessionRepository + SessionProfileRepository),
    session: &str,
    stack: &Stack,
) -> Result<(ProfileOverrides, Vec<String>)> {
    let (restored, warnings) = saved_overrides(store, session, stack)?;
    if !warnings.is_empty() {
        crate::session::save_record(store, session, stack.name(), stack.base(), &restored)?;
    }
    Ok((restored, warnings))
}

/// Housekeeping every process that holds sessions does once as it starts:
/// delete the pictures unused for `config.image_retention_days` days and give
/// their space back. It runs on a store the caller has open; a failure is
/// reported and never stops the start, since the next start tries again.
pub fn expire_images(store: &mut dyn ImageRepository, config: &Config) {
    if let Err(error) = store.expire_images(config.image_retention_days) {
        eprintln!("Could not remove unused images: {error:#}");
    }
}
