//! Workspace files over the remote API: `GET /api/files`, `GET /api/file`, and
//! the files a run is sent with (`attachments`).
//!
//! One policy decides all three. A path is visible when none of its
//! components is a dotfile or directory (which also hides `.git` and
//! `.builder`), it is not a sensitive path, and, once symlinks are followed,
//! it still lies inside the chat's folder and passes the same two tests. The
//! file handle is verified after it is opened, so a link swapped in between
//! the check and the open cannot lead outside.

// A finished HTTP response is the error of a handler's helpers: the caller
// returns it as is, so boxing it would only add a layer.
#![allow(clippy::result_large_err)]

use super::auth::problem;
use super::catalog::{chat_folder, scoped_session};
use super::{RemoteOptions, Shared};
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use builder_core::store::Store;
use builder_tools::{is_sensitive_path, redact::redact_secrets};
use serde::Deserialize;
use serde_json::json;
use std::{
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

/// What `GET /api/file` returns of a larger file.
const READ_LIMIT: usize = 64 * 1024;
/// All attachments of one message together.
pub(super) const ATTACHMENT_LIMIT: usize = 256 * 1024;
const ATTACHMENT_COUNT: usize = 16;
const LIST_LIMIT: usize = 2000;
const PATH_LIMIT: usize = 4096;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/files", get(list))
        .route("/api/file", get(read))
}

/// Why the file policy refused a request. Each variant has one status code.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FileError {
    /// The path is empty, too long, absolute, climbs out with `..`, or is not
    /// the kind of thing the request wanted. 400.
    Invalid(String),
    /// A dotfile, `.git`, a sensitive path, or a link that leaves the folder. 403.
    Forbidden(String),
    /// Nothing is there. 404.
    Missing(String),
    /// Binary content, or more attachment bytes than a message may carry. 413.
    TooLarge(String),
    /// The disk failed. 500.
    Io(String),
}

impl FileError {
    fn status(&self) -> StatusCode {
        match self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::Missing(_) => StatusCode::NOT_FOUND,
            Self::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
    fn message(&self) -> &str {
        match self {
            Self::Invalid(message)
            | Self::Forbidden(message)
            | Self::Missing(message)
            | Self::TooLarge(message)
            | Self::Io(message) => message,
        }
    }
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl IntoResponse for FileError {
    fn into_response(self) -> Response {
        problem(self.status(), self.message())
    }
}

impl From<std::io::Error> for FileError {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::NotFound => Self::Missing("No such file or folder".into()),
            _ => Self::Io(format!("Could not read the file: {error}")),
        }
    }
}

/// The folder the policy guards and the places it must never serve.
pub(super) struct Policy {
    root: PathBuf,
    /// Builder's own configuration directory, which can sit inside the folder.
    config_dir: Option<PathBuf>,
}

impl Policy {
    pub(super) fn new(options: &RemoteOptions, folder: &Path) -> Result<Self, FileError> {
        Ok(Self {
            root: folder.canonicalize()?,
            config_dir: options.config_home.canonicalize().ok(),
        })
    }

    /// The canonical path of `relative`, which names something visible.
    fn resolve(&self, relative: &str) -> Result<(PathBuf, PathBuf), FileError> {
        let relative = relative.trim();
        if relative.len() > PATH_LIMIT {
            return Err(FileError::Invalid("Path is too long".into()));
        }
        let mut shown = PathBuf::new();
        for component in Path::new(relative).components() {
            match component {
                Component::Normal(name) => shown.push(name),
                Component::CurDir => {}
                _ => {
                    return Err(FileError::Invalid(
                        "Use a path inside the folder, without `..` or a leading `/`".into(),
                    ));
                }
            }
        }
        refuse_hidden(&shown)?;
        let joined = self.root.join(&shown);
        let resolved = joined.canonicalize()?;
        let inside = resolved.strip_prefix(&self.root).map_err(|_| {
            FileError::Forbidden(format!("'{}' resolves outside the folder", shown.display()))
        })?;
        // A link inside the folder may point at something the policy hides.
        refuse_hidden(inside)?;
        if self
            .config_dir
            .as_ref()
            .is_some_and(|config| resolved.starts_with(config))
        {
            return Err(FileError::Forbidden(
                "That is inside Builder's configuration directory".into(),
            ));
        }
        let inside = inside.to_owned();
        Ok((resolved, inside))
    }

    /// Whether the directory entry `name` of `directory` (canonical, visible)
    /// is listed, and what it is.
    fn entry(&self, directory: &Path, name: &str) -> Option<(EntryKind, Option<u64>)> {
        if name.starts_with('.') {
            return None;
        }
        let relative = directory.strip_prefix(&self.root).ok()?.join(name);
        let (resolved, _) = self.resolve(&relative.to_string_lossy()).ok()?;
        let metadata = std::fs::metadata(&resolved).ok()?;
        if metadata.is_dir() {
            Some((EntryKind::Dir, None))
        } else if metadata.is_file() {
            Some((EntryKind::File, Some(metadata.len())))
        } else {
            None
        }
    }

    /// Open the visible file `relative` and read at most `limit` bytes of it.
    /// Returns its path inside the folder, its text, and whether it was longer.
    /// The text is redacted: this is the last line after the blocklist.
    pub(super) fn read(
        &self,
        relative: &str,
        limit: usize,
    ) -> Result<(String, String, bool), FileError> {
        let (resolved, inside) = self.resolve(relative)?;
        let mut file = File::open(&resolved)?;
        // Between `resolve` and `open` the path may have been replaced by a
        // link. The handle is what gets read, so check it is the file that
        // `resolved` names now and that it still lies inside the folder.
        self.verify(&file, &resolved)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(FileError::Invalid(format!(
                "'{}' is not a regular file",
                show(&inside)
            )));
        }
        let mut bytes = Vec::new();
        (&mut file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
        let truncated = bytes.len() > limit;
        bytes.truncate(limit);
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => {
                // A multi-byte character cut by the limit is not a binary file.
                let valid = error.utf8_error().valid_up_to();
                if !(truncated && error.utf8_error().error_len().is_none()) {
                    return Err(FileError::TooLarge(format!(
                        "'{}' is not a text file",
                        show(&inside)
                    )));
                }
                String::from_utf8_lossy(&error.as_bytes()[..valid]).into_owned()
            }
        };
        if text.contains('\0') {
            return Err(FileError::TooLarge(format!(
                "'{}' is not a text file",
                show(&inside)
            )));
        }
        Ok((show(&inside), redact_secrets(&text).into_owned(), truncated))
    }

    fn verify(&self, file: &File, resolved: &Path) -> Result<(), FileError> {
        let now = resolved.canonicalize()?;
        if now != resolved || !now.starts_with(&self.root) {
            return Err(FileError::Forbidden(
                "The path changed while it was being opened".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let (opened, named) = (file.metadata()?, std::fs::metadata(&now)?);
            if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
                return Err(FileError::Forbidden(
                    "The path changed while it was being opened".into(),
                ));
            }
        }
        #[cfg(not(unix))]
        let _ = file;
        Ok(())
    }

    /// The files the run is sent with, read under this policy. Nothing is
    /// truncated: a message that would carry more than [`ATTACHMENT_LIMIT`]
    /// bytes in all is refused whole.
    pub(super) fn attach(&self, paths: &[String]) -> Result<Attachments, FileError> {
        if paths.len() > ATTACHMENT_COUNT {
            return Err(FileError::Invalid(format!(
                "At most {ATTACHMENT_COUNT} files may be attached to a message"
            )));
        }
        let mut files: Vec<(String, String)> = Vec::new();
        let mut total = 0usize;
        for path in paths {
            // A file named twice is attached, and counted, once.
            let (_, inside) = self.resolve(path)?;
            if files.iter().any(|(seen, _)| *seen == show(&inside)) {
                continue;
            }
            // `read` stops one byte past what is left of the allowance, so a
            // file that does not fit reports itself truncated.
            let (shown, text, truncated) = self.read(path, ATTACHMENT_LIMIT - total)?;
            if truncated {
                return Err(too_many_bytes());
            }
            total += text.len();
            files.push((shown, text));
        }
        Ok(Attachments { files })
    }
}

fn too_many_bytes() -> FileError {
    FileError::TooLarge(format!(
        "Attachments may total at most {} KiB",
        ATTACHMENT_LIMIT / 1024
    ))
}

fn show(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Refuse a path with a dot component or a sensitive name.
fn refuse_hidden(relative: &Path) -> Result<(), FileError> {
    if relative
        .components()
        .any(|component| component.as_os_str().to_string_lossy().starts_with('.'))
        || is_sensitive_path(relative)
    {
        return Err(FileError::Forbidden(format!(
            "'{}' is hidden or sensitive and is not served remotely",
            show(relative)
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File,
}

/// Files a user attached to one message, as read under the policy.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Attachments {
    files: Vec<(String, String)>,
}

impl Attachments {
    /// The text the model is sent with the turn, never stored as the prompt:
    /// every file under its path, in a code fence longer than any run of
    /// backticks inside it, so the content cannot close its own fence.
    pub(super) fn context(&self) -> Option<String> {
        if self.files.is_empty() {
            return None;
        }
        let mut blocks = vec!["Files the user attached to their latest message:".to_owned()];
        for (path, content) in &self.files {
            let fence = "`".repeat(longest_backtick_run(content).max(2) + 1);
            blocks.push(format!(
                "[Attached file: {path}]\n{fence}\n{content}\n{fence}"
            ));
        }
        Some(blocks.join("\n\n"))
    }
}

fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// Read the files a run request attaches. They belong to the chat's folder:
/// the saved chat's own, or the requested folder for a new one.
pub(super) async fn load_attachments(
    shared: &Arc<Shared>,
    is_message: bool,
    session: Option<&str>,
    workspace: Option<&str>,
    paths: &[String],
) -> Result<Attachments, Response> {
    if paths.is_empty() {
        return Ok(Attachments::default());
    }
    if !is_message {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "Only a message can carry attachments",
        ));
    }
    let (shared, session, workspace, paths) = (
        shared.clone(),
        session.map(str::to_owned),
        workspace.map(str::to_owned),
        paths.to_vec(),
    );
    let result = tokio::task::spawn_blocking(move || -> Result<Attachments, Response> {
        let options = &shared.options;
        let folder = match &session {
            Some(id) => {
                let store = Store::open(&options.home).map_err(super::auth::failure)?;
                scoped_session(&store, options, id)
                    .map_err(super::auth::failure)?
                    .workspace
            }
            None => chat_folder(options, workspace.as_deref())
                .map_err(|error| problem(StatusCode::BAD_REQUEST, &format!("{error:#}")))?,
        };
        Policy::new(options, &folder)
            .and_then(|policy| policy.attach(&paths))
            .map_err(IntoResponse::into_response)
    })
    .await;
    result.unwrap_or_else(|_| {
        Err(problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Attachment read failed",
        ))
    })
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilesQuery {
    workspace: Option<String>,
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileQuery {
    workspace: Option<String>,
    path: String,
}

/// Run `work` on the blocking pool against the policy of the folder `workspace`.
async fn with_policy<T: Send + 'static>(
    shared: Arc<Shared>,
    workspace: Option<String>,
    work: impl FnOnce(&Policy) -> Result<T, FileError> + Send + 'static,
) -> Result<T, Response> {
    tokio::task::spawn_blocking(move || {
        let options = &shared.options;
        let folder = chat_folder(options, workspace.as_deref())
            .map_err(|error| FileError::Invalid(format!("{error:#}")))?;
        work(&Policy::new(options, &folder)?)
    })
    .await
    .unwrap_or_else(|_| Err(FileError::Io("File worker failed".into())))
    .map_err(IntoResponse::into_response)
}

async fn list(State(shared): State<Arc<Shared>>, Query(query): Query<FilesQuery>) -> Response {
    let path = query.path;
    let listed = with_policy(shared, query.workspace, move |policy| {
        let (directory, inside) = policy.resolve(&path)?;
        if !directory.is_dir() {
            return Err(FileError::Invalid(format!(
                "'{}' is not a folder",
                show(&inside)
            )));
        }
        let mut entries = Vec::new();
        let mut truncated = false;
        for entry in std::fs::read_dir(&directory)? {
            let Ok(name) = entry?.file_name().into_string() else {
                continue;
            };
            let Some((kind, size)) = policy.entry(&directory, &name) else {
                continue;
            };
            if entries.len() == LIST_LIMIT {
                truncated = true;
                break;
            }
            entries.push((kind, name, size));
        }
        entries
            .sort_by_cached_key(|(kind, name, _)| (*kind == EntryKind::File, name.to_lowercase()));
        let entries: Vec<_> = entries
            .into_iter()
            .map(|(kind, name, size)| {
                json!({
                    "name": name,
                    "kind": if kind == EntryKind::Dir { "dir" } else { "file" },
                    "size": size,
                })
            })
            .collect();
        Ok(json!({"path": show(&inside), "entries": entries, "truncated": truncated}))
    })
    .await;
    match listed {
        Ok(body) => Json(body).into_response(),
        Err(response) => response,
    }
}

async fn read(State(shared): State<Arc<Shared>>, Query(query): Query<FileQuery>) -> Response {
    let path = query.path;
    let read = with_policy(shared, query.workspace, move |policy| {
        policy.read(&path, READ_LIMIT)
    })
    .await;
    match read {
        Ok((path, content, truncated)) => {
            Json(json!({"path": path, "content": content, "truncated": truncated})).into_response()
        }
        Err(response) => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(dir: &Path) -> Policy {
        Policy {
            root: dir.canonicalize().unwrap(),
            config_dir: None,
        }
    }

    #[test]
    fn a_fence_is_longer_than_any_backtick_run_in_the_content() {
        for (content, fence) in [
            ("plain", "```"),
            ("one ` tick", "```"),
            ("```rust\nfn main() {}\n```", "````"),
            ("a ````` b", "``````"),
        ] {
            let attached = Attachments {
                files: vec![("notes.md".into(), content.into())],
            };
            let context = attached.context().unwrap();
            assert!(
                context.contains(&format!(
                    "[Attached file: notes.md]\n{fence}\n{content}\n{fence}"
                )),
                "{context}"
            );
        }
        assert_eq!(Attachments::default().context(), None);
    }

    #[test]
    fn a_text_file_over_the_limit_is_cut_on_a_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("wide.txt"), "é".repeat(10)).unwrap();
        let (_, text, truncated) = policy(dir.path()).read("wide.txt", 5).unwrap();
        assert!(truncated);
        assert_eq!(text, "éé");
    }

    #[test]
    fn a_nul_byte_or_invalid_utf8_is_a_binary_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), [0u8, 1, 2]).unwrap();
        std::fs::write(dir.path().join("b.bin"), [0xffu8, 0xfe, 0x41]).unwrap();
        for name in ["a.bin", "b.bin"] {
            assert!(matches!(
                policy(dir.path()).read(name, 1024),
                Err(FileError::TooLarge(_))
            ));
        }
    }
}
