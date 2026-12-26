use super::{
    RemoteOptions, Shared,
    auth::{failure, problem},
    ceiling::{Admission, Mutation, admit},
    error::ApiError,
    session::{self, Admitted, ChatProfile, OverrideEdit},
};
use crate::remote::locked;
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use builder_app::agent::undo::UndoManager;
use builder_app::session::{NotEscalated, NotSwitched};
use builder_config::{Config, ProfileOverrides};
use builder_core::domain::session::{
    ChatListRepository, JournalRepository, SessionLocks, SessionRepository, SessionStateRepository,
    TurnRepository,
};
use builder_provider::Endpoint;
use builder_store::Store;
use builder_tools::Workspace;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::{Path as FilePath, PathBuf},
    sync::{Arc, atomic::Ordering},
};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionQuery {
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    search: String,
}
pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/sessions", get(sessions))
        .route("/api/sessions/{id}/messages", get(history))
        .route("/api/sessions/{id}", get(chat_info).post(manage_chat))
        .route("/api/sessions/{id}/routing", get(routing))
        .route("/api/profiles", get(profiles))
        .route("/api/models", get(models))
        .route("/api/folders", get(folders))
}

async fn sessions(
    State(shared): State<Arc<Shared>>,
    Query(query): Query<SessionQuery>,
) -> Response {
    read(shared, move |store, options| {
        let sessions = store.chat_sessions_within(
            &options.workspace,
            query.offset,
            query.archived,
            &query.search,
        )?;
        let next = (sessions.len() == 50).then_some(query.offset.saturating_add(50));
        let sessions: Vec<Value> = sessions
            .iter()
            .filter(|chat| lies_within(&chat.session.workspace, &options.workspace))
            .map(|chat| {
                let mut value = serde_json::to_value(chat).unwrap();
                value["folder"] = json!(folder_name(options, &chat.session.workspace));
                value
            })
            .collect();
        Ok(json!({"sessions":sessions,"next_offset":next}))
    })
    .await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryQuery {
    before: Option<i64>,
    #[serde(default)]
    include_archived: bool,
}
async fn history(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    read(shared, move |store, options| {
        scoped_session(store, options, &id)?;
        Ok(serde_json::to_value(store.history_page(
            &id,
            query.before.unwrap_or(i64::MAX),
            query.include_archived,
        )?)?)
    })
    .await
}
async fn read(
    shared: Arc<Shared>,
    f: impl FnOnce(&Store, &RemoteOptions) -> Result<Value, ApiError> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(move || {
        f(&Store::open(&shared.options.home)?, &shared.options)
    })
    .await
    {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Storage worker failed"),
    }
}
/// Whether `path` is `folder` or lies below it once symlinks are followed. A
/// path that is gone counts where it was: the chats and schedules of a removed
/// worktree stay listed. A link that leads nowhere counts as outside.
pub(super) fn lies_within(path: &FilePath, folder: &FilePath) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let folder = dunce::canonicalize(folder).unwrap_or_else(|_| folder.to_owned());
    for existing in path.ancestors() {
        match dunce::canonicalize(existing) {
            Ok(canonical) => {
                let gone = path.strip_prefix(existing).unwrap_or(FilePath::new(""));
                return canonical.join(gone).starts_with(&folder)
                    && gone
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_)));
            }
            Err(error)
                if matches!(error.kind(), NotFound | NotADirectory)
                    && std::fs::symlink_metadata(existing).is_err() => {}
            Err(_) => return false,
        }
    }
    false
}

/// The chat `id`, which exists and lies inside the exposed folder. Anything
/// else (a malformed id, an unknown one, a chat outside the root) is the same
/// 404 on every route, so the answer does not say which.
pub(super) fn scoped_session(
    store: &Store,
    options: &RemoteOptions,
    id: &str,
) -> Result<builder_store::Session, ApiError> {
    let missing = || ApiError::not_found("No such chat");
    let session = store.session(id).map_err(|_| missing())?;
    // A chat may live in any folder at or below the host root, so the boundary
    // is a prefix check rather than an exact match (see `chat_sessions_within`).
    if !lies_within(&session.workspace, &options.workspace) {
        return Err(missing());
    }
    Ok(session)
}

/// Path of a chat folder relative to the host root; empty for the root itself.
pub(super) fn folder_name(options: &RemoteOptions, workspace: &FilePath) -> String {
    // Always `/`-separated: the browser sends these names back as folder
    // paths, and `Path` accepts that form on every platform.
    workspace
        .strip_prefix(&options.workspace)
        .map(|relative| {
            relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        })
        .unwrap_or_default()
}

/// Why a requested chat folder was rejected.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FolderError {
    Invalid(String),
    Forbidden(String),
}

impl std::fmt::Display for FolderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Forbidden(message) => f.write_str(message),
        }
    }
}

fn has_hidden_part(path: &FilePath) -> bool {
    path.components()
        .any(|part| part.as_os_str().to_string_lossy().starts_with('.'))
}

/// Whether the hidden folders on the way from `host_root` to `folder` lead to a
/// saved chat's own folder (a worktree under `.worktrees`, say) that is `folder`
/// or holds it with nothing hidden in between. Only the terminal starts a
/// chat in a hidden folder first, so a browser cannot open one by naming it.
fn opened_by_a_chat(store: &Store, host_root: &FilePath, folder: &FilePath) -> bool {
    for folder in folder.ancestors().take_while(|folder| *folder != host_root) {
        let has_chat = [false, true].into_iter().any(|archived| {
            store
                .chat_sessions_page(folder, 0, archived, "")
                .is_ok_and(|chats| !chats.is_empty())
        });
        if has_chat {
            return true;
        }
        if folder
            .file_name()
            .is_some_and(|name| has_hidden_part(FilePath::new(name)))
        {
            return false;
        }
    }
    false
}

/// Resolve a browser-supplied folder to an existing directory inside the host
/// root, distinguishing malformed paths from forbidden targets. A hidden one
/// is forbidden unless a saved chat works there ([`opened_by_a_chat`]).
pub(super) fn resolve_chat_folder(
    store: &Store,
    options: &RemoteOptions,
    folder: Option<&str>,
) -> std::result::Result<PathBuf, FolderError> {
    let folder = folder.unwrap_or("").trim();
    if folder.contains('\0') {
        return Err(FolderError::Invalid(
            "Folder path cannot contain a NUL byte".into(),
        ));
    }
    if folder.len() > 4096 {
        return Err(FolderError::Invalid("Folder path is too long".into()));
    }
    let mut clean = PathBuf::new();
    for component in FilePath::new(folder).components() {
        match component {
            std::path::Component::Normal(name) => clean.push(name),
            std::path::Component::CurDir => {}
            _ => {
                return Err(FolderError::Invalid(
                    "Use a folder path inside the workspace, without `..` or a leading `/`".into(),
                ));
            }
        }
    }
    let hidden = || FolderError::Forbidden("Hidden folders cannot be selected remotely".into());
    let host_root = dunce::canonicalize(&options.workspace)
        .map_err(|error| FolderError::Invalid(format!("{error}")))?;
    let joined = host_root.join(&clean);
    let resolved = dunce::canonicalize(&joined).map_err(|error| {
        if has_hidden_part(&clean) {
            // The answer does not say whether it exists.
            hidden()
        } else if error.kind() == std::io::ErrorKind::NotFound {
            FolderError::Invalid(
                "Chat folder must be an existing directory inside the workspace".into(),
            )
        } else {
            FolderError::Invalid(format!("{error}"))
        }
    })?;
    let Ok(relative) = resolved.strip_prefix(&host_root) else {
        return Err(FolderError::Forbidden(
            "Chat folder resolves outside the workspace".into(),
        ));
    };
    if (has_hidden_part(&clean) || has_hidden_part(relative))
        && !opened_by_a_chat(store, &host_root, &resolved)
    {
        return Err(hidden());
    }
    if !resolved.is_dir() {
        return Err(FolderError::Invalid(
            "Chat folder must be an existing directory inside the workspace".into(),
        ));
    }
    if builder_tools::is_sensitive_path(relative)
        || builder_config::trust::is_gated_path(relative)
        || relative
            .components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"))
    {
        return Err(FolderError::Forbidden(
            "Protected folders cannot be selected remotely".into(),
        ));
    }
    for excluded in [&options.config_home, &options.home] {
        if let Ok(excluded) = dunce::canonicalize(excluded)
            && excluded != host_root
            && !host_root.starts_with(&excluded)
            && resolved.starts_with(&excluded)
        {
            return Err(FolderError::Forbidden(
                "Folders inside Builder's configuration or data directory cannot be selected remotely"
                    .into(),
            ));
        }
    }
    // Confirm the tool workspace boundary agrees.
    let root = Workspace::read_only(&host_root)
        .map_err(|error| FolderError::Invalid(format!("{error:#}")))?;
    let checked = root
        .resolve(&relative.to_string_lossy())
        .map_err(|error| FolderError::Forbidden(format!("{error:#}")))?;
    Ok(checked)
}

/// Resolve a browser-supplied folder to an existing directory inside the root.
/// Reuses the tool workspace boundary, so `..`, symlink escapes, hidden
/// directories no saved chat works in, config/data directories, and `.git`
/// internals are rejected.
pub(super) fn chat_folder(
    store: &Store,
    options: &RemoteOptions,
    folder: Option<&str>,
) -> Result<PathBuf> {
    resolve_chat_folder(store, options, folder).map_err(anyhow::Error::msg)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderQuery {
    #[serde(default)]
    path: String,
}
/// Subdirectories the browser may pick as a chat folder.
async fn folders(State(shared): State<Arc<Shared>>, Query(query): Query<FolderQuery>) -> Response {
    read(shared, move |store, options| {
        let directory = chat_folder(store, options, Some(&query.path))?;
        let path = folder_name(options, &directory);
        // The nearest folder above that can be opened: a worktree's own parent
        // is hidden.
        let parent = directory
            .ancestors()
            .skip(1)
            .take_while(|above| above.starts_with(&options.workspace))
            .map(|above| folder_name(options, above))
            .find(|name| chat_folder(store, options, Some(name)).is_ok());
        let mut names: Vec<String> = std::fs::read_dir(&directory)?
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                !name.starts_with('.')
                    && !matches!(name.as_str(), "node_modules" | "target" | "__pycache__")
            })
            .collect();
        names.sort_unstable_by_key(|name| name.to_lowercase());
        let limited = names.len() > 500;
        names.truncate(500);
        Ok(json!({"path":path,"parent":parent,"folders":names,"limited":limited}))
    })
    .await
}

async fn chat_info(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    read(shared, move |store, options| {
        let session = scoped_session(store, options, &id)?;
        let draft = store.composer_draft(&id)?;
        let draft_too_large = draft.as_ref().is_some_and(|value| value.len() > 65536);
        let folder = folder_name(options, &session.workspace);
        let config = Config::load(&options.config_home)?;
        let mut info = session::view(options, &config, store, &session)?;
        info["session"] = json!(session);
        info["folder"] = json!(folder);
        info["pending"] = json!(store.chat_pending(&id)?);
        info["draft"] = json!(if draft_too_large { None } else { draft });
        info["draft_too_large"] = json!(draft_too_large);
        Ok(info)
    })
    .await
}

/// The chat's role routing: what each role resolves to and the targets a
/// client may offer ([`session::routing_view`]).
async fn routing(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    read(shared, move |store, options| {
        let session = scoped_session(store, options, &id)?;
        let admitted = Admitted::open(options, Some((store, &id)), &session.workspace, |_| {
            Some(options.chat_profile(&session).to_owned())
        })?;
        session::routing_view(
            options,
            &admitted.config,
            &admitted.chat.stack,
            &admitted.chat.overrides,
        )
    })
    .await
}

async fn profiles(State(shared): State<Arc<Shared>>) -> Response {
    read(shared, move |_store, options| {
        let config = Config::load(&options.config_home)?;
        // One read of the workspace's gated files for the whole listing.
        let gate = builder_config::Gate::read(&options.workspace, &config.trusted_workspaces);
        let profiles: Vec<_> = config
            .profiles
            .iter()
            .filter(|(name, p)| p.supports_chat() && !options.fixes_another_than(name))
            .map(|(name, p)| {
                let model = gate
                    .as_ref()
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
                    .and_then(|gate| {
                        builder_app::bootstrap::startup::open_stack(&config, gate, Some(name))
                    })
                    .and_then(|(stack, _)| {
                        stack.resolve(
                            ProfileOverrides::default(),
                            &options.flags_for(&config, name)?,
                        )
                    })
                    .map(|resolved| resolved.profile.model)
                    .unwrap_or_else(|_| p.model.clone());
                json!({"name": name, "model": model})
            })
            .collect();
        Ok(json!({
            "profiles": profiles,
            "default_profile": options.profile.as_ref().unwrap_or(&config.default_profile)
        }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelsQuery {
    session: Option<String>,
    profile: Option<String>,
}
/// The model catalog of one profile's server: the chat's, an explicit profile's,
/// or the host's starting profile. No other server is asked.
async fn models(State(shared): State<Arc<Shared>>, Query(query): Query<ModelsQuery>) -> Response {
    let prepared = tokio::task::spawn_blocking({
        let shared = shared.clone();
        move || -> Result<(String, builder_config::Profile), ApiError> {
            let options = &shared.options;
            let store = Store::open(&options.home)?;
            let chosen = match &query.session {
                Some(id) => Some(scoped_session(&store, options, id)?),
                None => None,
            };
            let (saved, workspace) = match (&query.session, &chosen) {
                (Some(id), Some(session)) => (Some((&store, id.as_str())), &session.workspace),
                _ => (None, &options.workspace),
            };
            let admitted = Admitted::open(options, saved, workspace, |config| {
                Some(match &chosen {
                    Some(session) => options.chat_profile(session).to_owned(),
                    None => options
                        .profile
                        .clone()
                        .or_else(|| query.profile.clone().filter(|p| !p.trim().is_empty()))
                        .unwrap_or_else(|| config.default_profile.clone()),
                })
            })?;
            Ok((admitted.chat.name().to_owned(), admitted.chat.effective))
        }
    })
    .await;
    let (name, profile) = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return problem(StatusCode::INTERNAL_SERVER_ERROR, "Storage worker failed"),
    };
    let catalog = match Endpoint::new(profile) {
        Ok(endpoint) => endpoint.discover_models().await,
        Err(error) => Err(error),
    };
    match catalog {
        Ok(catalog) => Json(json!({
            "profile": name,
            "models": catalog.models.iter().map(|entry| json!({
                "id": entry.id,
                "context_window": entry.context_tokens,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(error) => failure(error),
    }
}

fn one() -> usize {
    1
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum ChatChange {
    Rename {
        title: String,
    },
    Archive {
        archived: bool,
    },
    Cancel {
        expected_tip: i64,
    },
    /// `/rewind`: the last turn taken back and its prompt returned as the
    /// chat's draft, with its files restored when `restore_files` (as
    /// [`ChatChange::Undo`]'s are).
    Rewind {
        expected_tip: i64,
        #[serde(default)]
        restore_files: bool,
        confirm: Option<bool>,
    },
    /// `/clear`: the conversation archived and a fresh one started in the
    /// same chat ([`Session::clear`]).
    ///
    /// [`Session::clear`]: builder_app::session::Session::clear
    Clear {
        expected_tip: i64,
    },
    SetOverrides {
        model: Option<String>,
        #[serde(default)]
        set: Vec<String>,
        #[serde(default)]
        unset: Vec<String>,
        #[serde(default)]
        clear: bool,
    },
    SwitchProfile {
        profile: String,
        model: Option<String>,
    },
    Escalate,
    Undo {
        expected_tip: i64,
        #[serde(default = "one")]
        turns: usize,
        #[serde(default)]
        restore_files: bool,
        confirm: Option<bool>,
    },
}

/// The most turns one undo may take back.
const MAX_UNDO_TURNS: usize = 100;

async fn manage_chat(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    Json(change): Json<ChatChange>,
) -> Response {
    let current = locked(&shared.registry).runs.get(&id).cloned();
    if current
        .as_ref()
        .is_some_and(|run| !run.done.load(Ordering::Acquire))
    {
        return problem(
            StatusCode::CONFLICT,
            "Pause this chat and wait for it to stop before changing it",
        );
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let mut store = Store::open(&shared.options.home)?;
        scoped_session(&store, &shared.options, &id)?;
        // Everything a change reads of the chat and writes back happens under
        // its lock, so no run starts between the two.
        let _guard = store.lock(&id)?;
        let rewrites = matches!(
            change,
            ChatChange::Cancel { .. }
                | ChatChange::Rewind { .. }
                | ChatChange::Undo { .. }
                | ChatChange::Clear { .. }
        );
        let value = apply(&shared, &mut store, &id, change)?;
        // A change to the saved transcript makes the finished run's status
        // stale. A rename or a profile change does not: the run's outcome, and
        // the error of a failed one, stay visible.
        if rewrites {
            let mut registry = locked(&shared.registry);
            registry.runs.remove(&id);
            registry.order.retain(|entry| entry != &id);
        }
        Ok(value)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Chat update failed; inspect saved history",
        ),
    }
}

fn check_tip(store: &Store, id: &str, expected: i64, action: &str) -> Result<(), ApiError> {
    if store.chat_tip(id)? != expected {
        return Err(ApiError::conflict(format!(
            "This chat changed; refresh before {action}"
        )));
    }
    Ok(())
}

fn apply(
    shared: &Shared,
    store: &mut Store,
    id: &str,
    change: ChatChange,
) -> Result<Value, ApiError> {
    let options = &shared.options;
    Ok(match change {
        ChatChange::Rename { title } => {
            store
                .rename_chat(id, &title)
                .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
            json!({"renamed":true})
        }
        ChatChange::Archive { archived } => {
            store.archive_chat(id, archived)?;
            if archived {
                shared.forget_grants(id);
            }
            json!({"archived":archived})
        }
        ChatChange::Cancel { expected_tip } => {
            check_tip(store, id, expected_tip, "cancelling its saved turn")?;
            let uncertain = store.interrupt_turn(id, None)?;
            builder_app::session::end_stored_workflow(store, id)?;
            json!({"cancelled":true,"uncertain":uncertain})
        }
        ChatChange::Rewind {
            expected_tip,
            restore_files,
            confirm,
        } => {
            check_tip(store, id, expected_tip, "rewinding")?;
            let rewound = undo(
                shared,
                store,
                id,
                TakeBack::Rewind,
                restore_files,
                confirm == Some(true),
            )?;
            // The turn an automated workflow drove was taken back.
            builder_app::session::end_stored_workflow(store, id)?;
            rewound
        }
        ChatChange::Clear { expected_tip } => {
            check_tip(store, id, expected_tip, "clearing")?;
            let stored = store.session(id)?;
            let Admitted { config, chat, .. } =
                Admitted::open(options, Some((&*store, id)), &stored.workspace, |_| {
                    Some(options.chat_profile(&stored).to_owned())
                })?;
            let cleared = chat
                .session(options, &config, store, id)?
                .clear(store, id)?;
            // Approvals end with the conversation, as in the terminal.
            shared.end_grants(id);
            json!({"cleared":true,"archived":cleared.archived,"uncertain":cleared.uncertain})
        }
        ChatChange::SetOverrides {
            model,
            set,
            unset,
            clear,
        } => {
            let edit = OverrideEdit {
                clear,
                unset: &unset,
                set: &set,
                model: model.as_deref(),
            };
            session::check_edit(&edit)?;
            let stored = store.session(id)?;
            let Admitted {
                config, mut chat, ..
            } = Admitted::open(options, Some((&*store, id)), &stored.workspace, |_| {
                Some(options.chat_profile(&stored).to_owned())
            })?;
            session::edit_overrides(options, &config, &chat.stack, &mut chat.overrides, &edit)?;
            builder_app::session::save_record(
                store,
                id,
                chat.name(),
                chat.stack.base(),
                &chat.overrides,
            )?;
            session::view(options, &config, store, &store.session(id)?)?
        }
        ChatChange::SwitchProfile { profile, model } => switch(shared, store, id, &profile, model)?,
        ChatChange::Escalate => escalate(shared, store, id)?,
        ChatChange::Undo {
            expected_tip,
            turns,
            restore_files,
            confirm,
        } => {
            if !(1..=MAX_UNDO_TURNS).contains(&turns) {
                return Err(ApiError::bad_request(format!(
                    "turns must be between 1 and {MAX_UNDO_TURNS}"
                )));
            }
            check_tip(store, id, expected_tip, "undoing")?;
            let undone = undo(
                shared,
                store,
                id,
                TakeBack::Undo(turns),
                restore_files,
                confirm == Some(true),
            )?;
            // The turn an automated workflow drove was undone.
            builder_app::session::end_stored_workflow(store, id)?;
            undone
        }
    })
}

/// `/profile` for a chat ([`Session::switch_stored`]): the terminal's rules,
/// so naming the chat's own profile on the server it was on reloads it and
/// keeps its overrides and approvals, and a profile whose utility target
/// cannot be resolved is refused. A chat whose own profile no longer loads
/// (it was removed from the config, say) is taken whole to `profile`.
///
/// [`Session::switch_stored`]: builder_app::session::Session::switch_stored
fn switch(
    shared: &Shared,
    store: &mut Store,
    id: &str,
    profile: &str,
    model: Option<String>,
) -> Result<Value, ApiError> {
    let options = &shared.options;
    let config = Config::load(&options.config_home)?;
    let Some(base) = config.profiles.get(profile) else {
        return Err(ApiError::not_found(format!("Unknown profile '{profile}'")));
    };
    if !base.supports_chat() {
        return Err(ApiError::bad_request(format!(
            "Profile '{profile}' is not a chat profile"
        )));
    }
    if options.fixes_another_than(profile) {
        return Err(ApiError::forbidden("The host fixes the endpoint profile"));
    }
    let stored = store.session(id)?;
    let gate = builder_config::Gate::read(&stored.workspace, &config.trusted_workspaces)?;
    let model = match model {
        Some(text) => {
            let stack = ChatProfile::open(&config, &gate, Some(profile))
                .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
            Some(session::model_on(&stack, profile, &text)?)
        }
        None => None,
    };
    let current = ChatProfile::resolve(
        options,
        &config,
        Some((&*store, id)),
        &gate,
        Some(options.chat_profile(&stored)),
    );
    let (chat, lost) = match current {
        Ok(chat) => (chat, false),
        Err(_) => (
            ChatProfile::resolve(options, &config, None, &gate, Some(profile))
                .map_err(|error| ApiError::bad_request(format!("{error:#}")))?,
            true,
        ),
    };
    let mut state = chat.session(options, &config, store, id)?;
    match state.switch_stored(store, id, profile, model.as_deref()) {
        Ok(ends_grants) => {
            if ends_grants || lost {
                shared.end_grants(id);
            }
        }
        Err(NotSwitched::Refused(error)) => {
            return Err(ApiError::bad_request(format!("{error:#}")));
        }
        Err(NotSwitched::Store(error)) => return Err(error.into()),
    }
    Ok(session::view(options, &config, store, &store.session(id)?)?)
}

/// `/escalate` for a chat ([`Session::escalate_stored`]), routed as every run
/// of the chat is. A host that fixes its profile answers a move to another one
/// with 403; every other refusal is a conflict.
///
/// [`Session::escalate_stored`]: builder_app::session::Session::escalate_stored
fn escalate(shared: &Shared, store: &mut Store, id: &str) -> Result<Value, ApiError> {
    let options = &shared.options;
    let stored = store.session(id)?;
    let Admitted { config, chat, .. } =
        Admitted::open(options, Some((&*store, id)), &stored.workspace, |_| {
            Some(options.chat_profile(&stored).to_owned())
        })?;
    let mut state = chat.session(options, &config, store, id)?;
    match state.escalate_stored(store, id) {
        Ok(escalated) => {
            if escalated.crossed {
                shared.end_grants(id);
            }
            Ok(json!({
                "profile": escalated.profile,
                "model": escalated.model,
                "overrides_cleared": escalated.crossed,
            }))
        }
        Err(NotEscalated::Refused(error)) => Err(ApiError::conflict(format!("{error:#}"))),
        Err(NotEscalated::AlreadyThere { profile, model }) => Err(ApiError::conflict(format!(
            "Already on the reviewer: {profile} · {model}"
        ))),
        Err(NotEscalated::Pinned) => {
            Err(ApiError::forbidden("The host fixes the endpoint profile"))
        }
        Err(NotEscalated::Store(error)) => Err(error.into()),
    }
}

/// What [`undo`] takes back.
#[derive(Clone, Copy)]
enum TakeBack {
    /// The last `n` turns.
    Undo(usize),
    /// The last turn, its prompt kept as the chat's draft.
    Rewind,
}

impl TakeBack {
    fn turns(self) -> usize {
        match self {
            Self::Undo(turns) => turns,
            Self::Rewind => 1,
        }
    }
}

/// `undo` and `rewind` over `UndoManager::undo_turns`, as the terminal's are.
/// Restoring files is a mutation the host's ceiling governs: refused under
/// `read-only`, put to the user as a confirmation naming the files under
/// `ask`.
fn undo(
    shared: &Shared,
    store: &mut Store,
    id: &str,
    take: TakeBack,
    restore_files: bool,
    confirmed: bool,
) -> Result<Value, ApiError> {
    let turns = take.turns();
    let options = &shared.options;
    let admission = if restore_files {
        // A chat started read-only (in the terminal) stays read-only here, as
        // its runs do: its files are not restored from a browser either.
        if SessionStateRepository::approval(store, id)?.is_some_and(|saved| saved.locked) {
            return Err(ApiError::forbidden(
                "This chat was started read-only, so restoring files is not allowed remotely",
            ));
        }
        admit(options.approval, Mutation::RestoreFiles)?
    } else {
        Admission::Allowed
    };
    let config = Config::load(&options.config_home)?;
    let session = store.session(id)?;
    let gate = builder_config::Gate::read(&session.workspace, &config.trusted_workspaces)?;
    let workspace = Workspace::open(
        &session.workspace,
        &gate,
        &options.config_home,
        builder_tools::WorkspacePolicy::of(&config),
    )?;
    if admission == Admission::NeedsApproval && !confirmed {
        // Only what a restore would really change is worth a confirmation.
        let files = UndoManager::new(&workspace)
            .files_to_restore(store, id, turns)
            .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
        if !files.is_empty() {
            let verb = match take {
                TakeBack::Undo(_) => "Undo",
                TakeBack::Rewind => "Rewinding",
            };
            return Err(ApiError::conflict(format!(
                "{verb} would restore or delete these files; repeat the request with confirm: true to continue",
            ))
            .with_body(json!({"needs_confirmation": true, "files": files})));
        }
    }
    let rewind = matches!(take, TakeBack::Rewind);
    let outcome = UndoManager::new(&workspace)
        .undo_turns(store, id, turns, restore_files, rewind)
        .map_err(|error| ApiError::conflict(format!("{error:#}")))?;
    let mut restored = outcome.files.restored;
    restored.extend(outcome.files.deleted);
    let tip = store.chat_tip(id)?;
    Ok(if rewind {
        // The browser takes back a draft of up to 64 KiB; a longer one stays
        // saved for the host's CLI.
        let draft = (outcome.prompt.len() <= 65536).then_some(outcome.prompt);
        json!({
            "rewound": true,
            "draft": draft,
            "uncertain": outcome.uncertain,
            "restored": restored,
            "tip": tip,
        })
    } else {
        json!({
            "undone": outcome.turns_undone,
            "restored": restored,
            "tip": tip,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{RemoteControl, RemoteOptions};
    use builder_app::agent::{
        ApprovalMode,
        permissions::{ApprovalChoice, PolicyDecision},
    };
    use builder_config::RoleTarget;
    use builder_config::SessionProfileRepository;
    use builder_tools::Action;

    struct Fixture {
        _home: tempfile::TempDir,
        _workspace: tempfile::TempDir,
        control: RemoteControl,
        store: Store,
        id: String,
    }

    /// `local` has a reviewer: the profile `cloud` (another endpoint) or, when
    /// `same_endpoint`, a bigger model on `local` itself.
    fn fixture(same_endpoint: bool) -> Fixture {
        fixture_on(same_endpoint, None)
    }

    /// [`fixture`] on a host that fixes the profile `fixed`, if any.
    fn fixture_on(same_endpoint: bool, fixed: Option<&str>) -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let mut cloud = config.profiles["local"].clone();
        cloud.base_url = "https://api.example.com/v1".into();
        cloud.model = "cloud-model".into();
        config.profiles.insert("cloud".into(), cloud);
        config.profiles.get_mut("local").unwrap().routing.reviewer = Some(if same_endpoint {
            RoleTarget {
                profile: None,
                model: Some("big".into()),
            }
        } else {
            RoleTarget {
                profile: Some("cloud".into()),
                model: None,
            }
        });
        config.save(home.path()).unwrap();
        let control = RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            profile: fixed.map(str::to_owned),
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:1".into(),
        })
        .unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let id = store
            .create("hi", "local", control.workspace(), "system")
            .unwrap();
        Fixture {
            _home: home,
            _workspace: workspace,
            control,
            store,
            id,
        }
    }

    fn echo() -> Action {
        Action::Shell {
            command: "echo hi".into(),
            timeout_secs: None,
        }
    }

    /// Record a prefix grant for `echo` in the chat's policy.
    fn grant(f: &Fixture) {
        let policy = f.control.shared.policy(&f.id, &Default::default());
        policy
            .lock()
            .unwrap()
            .ask_with(&echo(), |_, _| ApprovalChoice::Prefix);
    }
    fn granted(f: &Fixture) -> bool {
        let policy = f.control.shared.policy(&f.id, &Default::default());
        let decision = policy.lock().unwrap().evaluate(ApprovalMode::Ask, &echo());
        decision == PolicyDecision::Allow
    }

    #[test]
    fn a_chats_allow_lists_follow_the_config_while_its_grants_stay() {
        let f = fixture(false);
        let allowing = |prefix: &str| builder_config::PermissionsConfig {
            allow_shell_prefixes: vec![prefix.to_owned()],
            ..Default::default()
        };
        let shell = |command: &str| Action::Shell {
            command: command.into(),
            timeout_secs: None,
        };
        let decision = |permissions: &builder_config::PermissionsConfig, command: &str| {
            let policy = f.control.shared.policy(&f.id, permissions);
            let policy = policy.lock().unwrap();
            policy.evaluate(ApprovalMode::Ask, &shell(command))
        };
        assert_eq!(
            decision(&allowing("echo"), "echo hi"),
            PolicyDecision::Allow
        );
        grant(&f);
        // The entry is gone from the config the next run reads, the chat's own
        // grant is not.
        let none = Default::default();
        assert_eq!(decision(&none, "echo hi"), PolicyDecision::Allow);
        assert_eq!(decision(&allowing("ls"), "ls -l"), PolicyDecision::Allow);
        assert_ne!(decision(&none, "ls -l"), PolicyDecision::Allow);
        f.control.shared.forget_grants(&f.id);
        assert_ne!(decision(&none, "echo hi"), PolicyDecision::Allow);
    }

    #[test]
    fn escalation_goes_through_the_admission_every_other_run_uses() {
        let mut f = fixture(false);
        // `cloud` routes its planner to a profile that does not exist: the
        // session could not start on it, so the router must not propose it.
        let home = f._home.path().to_owned();
        let mut config = Config::load(&home).unwrap();
        config.profiles.get_mut("cloud").unwrap().routing.planner = Some(RoleTarget {
            profile: Some("clod".into()),
            model: None,
        });
        config.save(&home).unwrap();
        let error = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
        assert_eq!(f.store.session(&f.id).unwrap().profile, "local");
        drop(error);
    }

    #[test]
    fn a_host_that_fixes_its_profile_refuses_a_reviewer_on_another_with_403() {
        let mut f = fixture_on(false, Some("local"));
        grant(&f);
        let error = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
        assert_eq!(error.status, StatusCode::FORBIDDEN);
        assert_eq!(f.store.session(&f.id).unwrap().profile, "local");
        assert!(granted(&f));
    }

    #[test]
    fn a_chat_saved_on_another_profile_escalates_from_the_one_the_host_fixes() {
        let mut f = fixture_on(true, Some("local"));
        let cloud = Config::load(f._home.path()).unwrap().profiles["cloud"].clone();
        let mut saved = ProfileOverrides::default();
        saved.apply_assignments(&["stream=false".into()]).unwrap();
        f.store
            .save_session_profile(&f.id, "cloud", &cloud.endpoint_key(), &saved)
            .unwrap();
        // `local`'s reviewer, a bigger model there: `cloud` has none.
        let value = escalate(&f.control.shared, &mut f.store, &f.id).unwrap();
        assert_eq!(value["profile"], "local");
        assert_eq!(value["model"], "big");
        assert_eq!(f.store.session(&f.id).unwrap().profile, "local");
        let (kept, _) = f
            .store
            .session_overrides(&f.id, &Config::default().profiles["local"])
            .unwrap();
        assert!(
            kept.get("stream").is_none(),
            "cloud's override stays behind"
        );
    }

    #[test]
    fn escalating_to_another_endpoint_takes_the_profile_whole_and_ends_grants() {
        let mut f = fixture(false);
        f.store
            .save_session_profile(&f.id, "local", "", &{
                let mut overrides = ProfileOverrides::default();
                overrides
                    .apply_assignments(&["stream=false".into()])
                    .unwrap();
                overrides
            })
            .unwrap();
        grant(&f);
        assert!(granted(&f));
        let value = escalate(&f.control.shared, &mut f.store, &f.id).unwrap();
        assert_eq!(value["profile"], "cloud");
        assert_eq!(value["model"], "cloud-model");
        assert_eq!(value["overrides_cleared"], true);
        assert_eq!(f.store.session(&f.id).unwrap().profile, "cloud");
        assert!(
            f.store
                .session_overrides(&f.id, &Config::default().profiles["local"])
                .unwrap()
                .0
                .is_empty()
        );
        assert!(!granted(&f), "a trust boundary ends grants");
    }

    #[test]
    fn escalating_to_a_bigger_model_keeps_overrides_and_grants() {
        let mut f = fixture(true);
        f.store
            .save_session_profile(&f.id, "local", "", &{
                let mut overrides = ProfileOverrides::default();
                overrides
                    .apply_assignments(&["stream=false".into()])
                    .unwrap();
                overrides
            })
            .unwrap();
        grant(&f);
        let value = escalate(&f.control.shared, &mut f.store, &f.id).unwrap();
        assert_eq!(value["profile"], "local");
        assert_eq!(value["model"], "big");
        assert_eq!(value["overrides_cleared"], false);
        let (overrides, _) = f
            .store
            .session_overrides(&f.id, &Config::default().profiles["local"])
            .unwrap();
        assert!(
            overrides.get("stream").is_some(),
            "the user's setting stays"
        );
        // The reviewer's model is the routing's, as a terminal escalation's
        // is: the chat's next run takes the review up on it.
        assert!(
            overrides.get("model").is_none(),
            "never the user's override"
        );
        let routing = builder_core::domain::routing::RoutingRepository::routing(&f.store, &f.id)
            .unwrap()
            .unwrap();
        assert!(routing.escalated && routing.reviewing);
        assert!(granted(&f), "a model swap keeps approvals");
        // The next escalation has nothing further to do.
        let again = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
        assert_eq!(again.status, StatusCode::CONFLICT);
    }

    #[test]
    fn switching_or_archiving_ends_grants() {
        let mut f = fixture(false);
        grant(&f);
        apply(
            &f.control.shared,
            &mut f.store,
            &f.id,
            ChatChange::SwitchProfile {
                profile: "cloud".into(),
                model: None,
            },
        )
        .unwrap();
        assert!(!granted(&f));
        grant(&f);
        assert!(granted(&f));
        apply(
            &f.control.shared,
            &mut f.store,
            &f.id,
            ChatChange::Archive { archived: true },
        )
        .unwrap();
        assert!(f.control.shared.policies.lock().unwrap().is_empty());
    }

    #[test]
    fn no_reviewer_is_a_conflict_with_the_routers_message() {
        let mut f = fixture(false);
        let mut config = Config::load(&f.control.shared.options.config_home).unwrap();
        config.profiles.get_mut("local").unwrap().routing.reviewer = None;
        config.save(&f.control.shared.options.config_home).unwrap();
        let error = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(error.message.contains("No reviewer role"), "{error:?}");
    }
}
