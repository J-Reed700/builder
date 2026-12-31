use crate::remote::{RemoteOptions, Shared, error::ApiError};
use anyhow::Result;
use axum::{
    Json,
    extract::{Query, State},
    response::{IntoResponse, Response},
};
use builder_core::domain::session::{ChatListRepository, SessionRepository};
use builder_store::Store;
use builder_tools::Workspace;
use serde::Deserialize;
use serde_json::json;
use std::{
    path::{Path as FilePath, PathBuf},
    sync::Arc,
};

/// Whether `path` is `folder` or lies below it once symlinks are followed. A
/// path that is gone counts where it was: the chats and schedules of a removed
/// worktree stay listed. A link that leads nowhere counts as outside.
pub(crate) fn lies_within(path: &FilePath, folder: &FilePath) -> bool {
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
pub(crate) fn scoped_session(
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
pub(crate) fn folder_name(options: &RemoteOptions, workspace: &FilePath) -> String {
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
pub(crate) enum FolderError {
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
pub(crate) fn resolve_chat_folder(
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
                "Folders inside Buildog's configuration or data directory cannot be selected remotely"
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
/// internals are rejected with a typed [`FolderError`].
pub(crate) fn chat_folder(
    store: &Store,
    options: &RemoteOptions,
    folder: Option<&str>,
) -> std::result::Result<PathBuf, FolderError> {
    resolve_chat_folder(store, options, folder)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FolderQuery {
    #[serde(default)]
    path: String,
}

/// Subdirectories the browser may pick as a chat folder.
/// Uses the exact same visibility predicate as [`resolve_chat_folder`] so
/// forbidden, sensitive, symlink-escaping, or excluded folders are never listed.
pub(super) async fn folders(
    State(shared): State<Arc<Shared>>,
    Query(query): Query<FolderQuery>,
) -> Response {
    match shared
        .with_store(move |shared, store| {
            let options = &shared.options;
            let directory = resolve_chat_folder(store, options, Some(&query.path))?;
            let path = folder_name(options, &directory);
            // The nearest folder above that can be opened: a worktree's own parent
            // is hidden.
            let parent = directory
                .ancestors()
                .skip(1)
                .take_while(|above| above.starts_with(&options.workspace))
                .map(|above| folder_name(options, above))
                .find(|name| resolve_chat_folder(store, options, Some(name)).is_ok());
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
            // Each check reads the disk, so stop at the first folder past the limit.
            let mut names: Vec<String> = names
                .into_iter()
                .filter(|name| {
                    let child = if path.is_empty() {
                        name.clone()
                    } else {
                        format!("{path}/{name}")
                    };
                    resolve_chat_folder(store, options, Some(&child)).is_ok()
                })
                .take(501)
                .collect();
            let limited = names.len() > 500;
            names.truncate(500);
            Ok(json!({"path":path,"parent":parent,"folders":names,"limited":limited}))
        })
        .await
    {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}
