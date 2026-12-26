use super::http::{RunAction, RunRequest};
use crate::remote::{
    RemoteOptions, Shared,
    catalog::{chat_folder, scoped_session},
    error::ApiError,
    files::Attachments,
    session::{self, ChatProfile},
};
use anyhow::Result;
use builder_app::agent::{Agent, ApprovalMode};
use builder_config::{Config, ProfileOverrides};
use builder_core::domain::session::{
    ChatListRepository, JournalRepository, SessionLocks, SessionRepository, SessionStateRepository,
};
use builder_provider::Endpoint;
use builder_store::{SessionGuard, Store};
use builder_tools::Workspace;
use std::path::PathBuf;

pub(super) struct RunInput {
    pub(super) store: Store,
    /// Held for the whole run and released before its terminal phase is published.
    pub(super) guard: SessionGuard,
    pub(super) config: Config,
    /// The chat as the session service holds it: its profile, its overrides
    /// with the project's values and the host's flags attached (a model
    /// chosen in any of them, the host's `--model` too, stands against the
    /// router's first move, as in the terminal), and the router.
    pub(super) state: builder_app::session::Session,
    pub(super) profile: builder_config::Profile,
    /// Where the agent's utility calls go (`routing.small`).
    pub(super) small: Option<builder_config::Profile>,
    /// The profile `memory.extraction_profile` names, derived like a role target.
    pub(super) extraction: Option<builder_config::Profile>,
    pub(super) request: RunRequest,
    pub(super) workspace: PathBuf,
    /// The workspace's gated files as read when the run was prepared.
    pub(super) trust_gate: builder_config::Gate,
    pub(super) approval: ApprovalMode,
    pub(super) attachments: Attachments,
}

/// Whether `error` says another process holds the session's lock.
fn contended(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(builder_config::files::lockfile::lock_contended)
    })
}

/// Open the chat a request runs, saved or new, locked, on the profile it
/// runs, as the session service holds it: what its worker takes, and the
/// chat's id.
pub(super) fn prepare(
    shared: &Shared,
    request: RunRequest,
    approval: ApprovalMode,
    attachments: Attachments,
) -> Result<(String, RunInput), ApiError> {
    let options = &shared.options;
    let mut store = Store::open(&options.home)?;
    let config = Config::load(&options.config_home)?;
    let (existing, workspace) = admit_chat(options, &store, &request)?;
    // Read once here; the run's workspace is opened from the same bytes.
    let trust_gate = builder_config::Gate::read(&workspace, &config.trusted_workspaces)?;
    let requested = match &existing {
        Some(chat) => Some(options.chat_profile(chat)),
        None => options.profile.as_deref().or(request.profile.as_deref()),
    };
    let stack = ChatProfile::open(&config, &trust_gate, requested)?;
    let (session, guard, overrides) = match existing {
        Some(saved) => continue_chat(shared, &mut store, &config, &stack, saved, &request)?,
        None => new_chat(options, &mut store, &config, &stack, &workspace, &request)?,
    };
    let builder_config::Resolved {
        profile,
        overrides: running,
        ..
    } = ChatProfile::resolved(options, &stack, &overrides)?;
    stack.config().check_run(stack.name(), &profile)?;
    if !profile.supports_chat() {
        return Err(ApiError::conflict("Select a chat profile"));
    }
    // A session started read-only (in the terminal) stays read-only here.
    let approval_locked = store.approval(&session)?.is_some_and(|saved| saved.locked);
    // The project's tightenings are part of the config this run reads.
    let run_config = stack.config().clone();
    // The chat as the session service holds it, as a terminal session is:
    // the router proposes only moves the session could start on (the user's
    // config, with the chat's overrides and the flags as the host was given
    // them), and utility and extraction calls run under the same derivation.
    let state = session::chat_session(options, &config, stack, running, &profile)
        .locked_read_only(approval_locked);
    let small = state.utility_for(&profile)?;
    let extraction = state.extraction_target()?;
    Ok((
        session,
        RunInput {
            store,
            guard,
            config: run_config,
            state,
            profile,
            small,
            extraction,
            request,
            workspace,
            trust_gate,
            approval: if approval_locked {
                ApprovalMode::ReadOnly
            } else {
                approval
            },
            attachments,
        },
    ))
}

/// The saved chat a request continues, if it names one, and the folder the
/// run works in: a saved chat's own, or the one a new chat asks for.
fn admit_chat(
    options: &RemoteOptions,
    store: &Store,
    request: &RunRequest,
) -> Result<(Option<builder_core::domain::session::Session>, PathBuf), ApiError> {
    let existing = request
        .session
        .as_deref()
        .map(|id| scoped_session(store, options, id))
        .transpose()?;
    if let Some(session) = &existing
        && store.chat_archived(&session.id)?
    {
        return Err(ApiError::transient(
            "Restore this archived chat before continuing",
        ));
    }
    if request
        .profile
        .as_deref()
        .is_some_and(|selected| options.fixes_another_than(selected))
    {
        return Err(ApiError::conflict("The host fixes the endpoint profile"));
    }
    // A saved chat runs on its own profile, which only `switch_profile`
    // changes; a new chat takes the one it asks for.
    if let (Some(session), Some(selected)) = (&existing, &request.profile)
        && &session.profile != selected
        && options.profile.is_none()
    {
        return Err(ApiError::bad_request(
            "A saved chat keeps its profile; change it with switch_profile",
        ));
    }
    // A saved chat is pinned to the folder it was created in; a new chat
    // resolves its folder from the request (the host root when omitted).
    let workspace = match &existing {
        Some(session) => {
            if request.workspace.is_some()
                && chat_folder(store, options, request.workspace.as_deref())? != session.workspace
            {
                return Err(ApiError::conflict("A saved chat keeps its folder"));
            }
            session.workspace.clone()
        }
        None => chat_folder(store, options, request.workspace.as_deref())?,
    };
    Ok((existing, workspace))
}

/// Lock a saved chat for the run and bring its record in line with the
/// request: its id, its lock, and its own overrides.
fn continue_chat(
    shared: &Shared,
    store: &mut Store,
    config: &Config,
    stack: &builder_config::Stack,
    session: builder_core::domain::session::Session,
    request: &RunRequest,
) -> Result<(String, SessionGuard, ProfileOverrides), ApiError> {
    let name = stack.name();
    // Read the overrides under the lock, so a change made through
    // `set_overrides` meanwhile is not overwritten by this run's.
    let guard = store.lock(&session.id).map_err(|error| {
        if contended(&error) {
            ApiError::transient(format!("{error:#}"))
        } else {
            error.into()
        }
    })?;
    // Subagents a stopped host left running are interrupted, and the reports
    // the chat never received are queued for it again.
    shared.subagents.recover(store, &session.id)?;
    if !request.reports.is_empty() && builder_app::agent::pending(&store.messages(&session.id)?) {
        return Err(ApiError::transient(
            "This chat is paused on a turn; its subagent reports wait for it",
        ));
    }
    let (mut overrides, _warnings) =
        builder_app::bootstrap::startup::saved_overrides(store, &session.id, stack)?;
    let changes = request.model.is_some() || request.overrides.is_some();
    if changes {
        session::edit_overrides(
            &shared.options,
            config,
            stack,
            &mut overrides,
            &request.edit(),
        )?;
    }
    // A chat saved on another profile than the host fixes moves to it, as a
    // resumed terminal session does, so its record and the routes that read
    // it agree on what it runs.
    if changes || session.profile != name {
        builder_app::session::save_record(store, &session.id, name, stack.base(), &overrides)?;
    }
    // Its routing was the other profile's.
    if session.profile != name {
        builder_core::domain::routing::RoutingRepository::forget_routing(store, &session.id)?;
    }
    Ok((session.id, guard, overrides))
}

/// Create the chat a request's first message starts, locked for the run: its
/// id, its lock, and its own overrides. Everything is checked before the chat
/// exists: a refused override or an unrunnable profile creates nothing.
fn new_chat(
    options: &RemoteOptions,
    store: &mut Store,
    config: &Config,
    stack: &builder_config::Stack,
    workspace: &std::path::Path,
    request: &RunRequest,
) -> Result<(String, SessionGuard, ProfileOverrides), ApiError> {
    let name = stack.name();
    let mut overrides = ProfileOverrides::default();
    let changes = request.model.is_some() || request.overrides.is_some();
    if changes {
        session::edit_overrides(options, config, stack, &mut overrides, &request.edit())?;
    }
    let profile = ChatProfile::resolved(options, stack, &overrides)?.profile;
    stack.config().check_run(name, &profile)?;
    let RunAction::Message { prompt } = &request.operation else {
        return Err(ApiError::conflict("Retry requires a saved session"));
    };
    let system = builder_app::bootstrap::startup::system_prompt(
        stack,
        workspace,
        &options.config_home,
        None,
    );
    let id = store.create(prompt, name, workspace, &system)?;
    let guard = store.lock(&id)?;
    if changes {
        builder_app::session::save_record(store, &id, name, stack.base(), &overrides)?;
    }
    Ok((id, guard, overrides))
}

/// The chat's agent on `workspace`, with its memory, utility routing and
/// extensions, and what the chat is told about them: the workspace's notices,
/// and extensions that failed to load, as in the terminal.
pub(super) fn open_agent(
    shared: &Shared,
    config: &Config,
    workspace: Workspace,
    profile: builder_config::Profile,
    small: Option<builder_config::Profile>,
    session: &str,
    approval: ApprovalMode,
) -> Result<(Agent<Endpoint>, Vec<String>)> {
    let mut notices = workspace.notices();
    let (agent, extensions_failed) = Agent::new(
        Endpoint::new(profile.clone())?,
        profile,
        workspace,
        session.to_owned(),
        approval,
        shared.options.max_rounds,
    )
    .equip(config, &shared.options.config_home, small)?;
    if let Some(error) = extensions_failed {
        notices.push(format!("Extensions unavailable: {error:#}"));
    }
    Ok((agent, notices))
}
