//! Workspace files over the remote API: `GET /api/files`, `GET /api/file`, and
//! the files a run is sent with (`attachments`).
//!
//! One policy decides all three. A path is visible when none of its
//! components inside the chat's folder is a dotfile or directory (which also
//! hides `.git` and `.builder`), it is not a sensitive path, it is not ignored
//! by the `.gitignore`, `.ignore` or `.git/info/exclude` of its repository or
//! by the user's global excludes, and, once symlinks are followed, it still
//! lies inside the chat's folder and passes the same tests. A file is opened
//! by one helper
//! ([`builder_config::files::regular_file::open`]) that never blocks on a pipe or
//! follows a link, and the opened handle is checked: it is a regular file
//! with a single hard link, so a name linked to a file elsewhere cannot lead
//! outside. This is a blocklist and an ignore list, not a secret scanner.

use super::catalog::{FolderError, resolve_chat_folder, scoped_session};
use super::error::ApiError;
use super::{RemoteOptions, Shared};
use crate::remote::locked;
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use builder_config::files::regular_file;
use builder_core::domain::image::ImageRef;
use builder_store::Store;
use builder_tools::{is_sensitive_path, security::redact::redact_secrets};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    io::{Cursor, Read},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

/// What `GET /api/file` returns of a larger file by default.
const READ_LIMIT: usize = 64 * 1024;
/// What `GET /api/file?full=true` returns when the user expands a large file.
const FULL_READ_LIMIT: usize = 512 * 1024;
/// All attachments of one message together.
pub(super) const ATTACHMENT_LIMIT: usize = 256 * 1024;
const ATTACHMENT_COUNT: usize = 16;
const LIST_LIMIT: usize = 2000;
const PATH_LIMIT: usize = 4096;
/// As many entries as the terminal's `@` picker indexes. Entries the file policy
/// hides are not counted.
const SEARCH_WALK_LIMIT: usize = 20_000;
const SEARCH_MAX_DEPTH: usize = 10;
const SEARCH_DEFAULT_LIMIT: usize = 25;
const SEARCH_MAX_LIMIT: usize = 100;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/files", get(list))
        .route("/api/files/search", get(search))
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

impl From<FileError> for ApiError {
    fn from(error: FileError) -> Self {
        let message = error.message().to_owned();
        match error {
            FileError::Invalid(_) => Self::bad_request(message),
            FileError::Forbidden(_) => Self::forbidden(message),
            FileError::Missing(_) => Self::not_found(message),
            FileError::TooLarge(_) => Self::too_large(message),
            FileError::Io(_) => Self::internal(message),
        }
    }
}

impl IntoResponse for FileError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

impl From<std::io::Error> for FileError {
    fn from(error: std::io::Error) -> Self {
        use std::io::ErrorKind::{InvalidFilename, InvalidInput, NotFound};
        match error.kind() {
            NotFound => Self::Missing("No such file or folder".into()),
            // A path the system cannot name (a NUL byte) or a thing that is
            // not a regular file: the request is wrong, not the disk.
            InvalidInput | InvalidFilename => {
                Self::Invalid("That is not a readable regular file".into())
            }
            _ => Self::Io("Could not read the file".into()),
        }
    }
}

/// The folder the policy guards and the places it must never serve.
pub(super) struct Policy {
    /// The host's top-level exposed workspace (`options.workspace`).
    /// Sensitive paths are always evaluated relative to `host_root`, even when
    /// `root` is a subfolder.
    host_root: PathBuf,
    /// The chat's folder. It may lie in a hidden folder, which
    /// [`resolve_chat_folder`] admits only for a saved chat.
    root: PathBuf,
    /// Where ignore rules start: the repository `root` is in, or `host_root`
    /// when it is in none below it. As in git, a nested repository or worktree
    /// is not subject to the rules of the one around it, which usually ignores
    /// it whole.
    ignore_root: PathBuf,
    /// Builder's own configuration and data directories, which can sit inside
    /// the folder (the data directory holds the remote token).
    excluded: Vec<PathBuf>,
    /// The user's global excludes (`core.excludesFile`).
    global: Gitignore,
    /// The `.gitignore` and `.ignore` rules of each folder read so far.
    rules: Mutex<HashMap<PathBuf, Arc<Gitignore>>>,
}

/// What reading a file returned.
pub(super) struct Contents {
    /// Its path inside the folder.
    pub(super) path: String,
    /// Its text, redacted: the last line after the blocklist.
    pub(super) text: String,
    /// Total file byte length on disk from its metadata.
    pub(super) size: u64,
    /// The bytes read from the disk, before redaction.
    pub(super) raw_len: usize,
    /// Whether the file was longer than the limit.
    pub(super) truncated: bool,
}

impl Policy {
    pub(super) fn new(options: &RemoteOptions, folder: &Path) -> Result<Self, FileError> {
        let host_root = dunce::canonicalize(&options.workspace)?;
        let root = dunce::canonicalize(folder)?;
        if !root.starts_with(&host_root) {
            return Err(FileError::Forbidden(
                "Folder resolves outside the host workspace".into(),
            ));
        }
        Ok(Self::within(options, host_root, root))
    }

    /// The policy of a subagent's checkout, which Builder makes at the top of
    /// the repository: outside the host's folder when that is a part of it.
    pub(super) fn for_checkout(
        options: &RemoteOptions,
        checkout: &Path,
    ) -> Result<Self, FileError> {
        let root = dunce::canonicalize(checkout)?;
        Ok(Self::within(options, root.clone(), root))
    }

    fn within(options: &RemoteOptions, host_root: PathBuf, root: PathBuf) -> Self {
        let ignore_root = root
            .ancestors()
            .take_while(|folder| folder.starts_with(&host_root))
            // A worktree's `.git` is a file.
            .find(|folder| std::fs::symlink_metadata(folder.join(".git")).is_ok())
            .unwrap_or(&host_root)
            .to_owned();
        Self {
            host_root,
            root,
            ignore_root,
            excluded: [&options.config_home, &options.home]
                .into_iter()
                .filter_map(|path| dunce::canonicalize(path).ok())
                .collect(),
            global: Gitignore::global().0,
            rules: Mutex::new(HashMap::new()),
        }
    }

    /// The canonical chat folder root guarded by this policy.
    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// Whether `relative` is permitted under this policy without requiring it
    /// to still exist on disk (so deleted tracked files in git diffs can be
    /// checked cleanly against dotfiles, sensitive names, and ignore rules).
    pub(super) fn allows_relative_path(&self, relative: &str) -> bool {
        if relative.contains('\0') || relative.trim().len() > PATH_LIMIT {
            return false;
        }
        let mut shown = PathBuf::new();
        for component in Path::new(relative.trim()).components() {
            match component {
                Component::Normal(name) => shown.push(name),
                Component::CurDir => {}
                _ => return false,
            }
        }
        if shown.as_os_str().is_empty() || refuse_hidden(&shown).is_err() {
            return false;
        }
        let joined = self.root.join(&shown);
        if joined.exists() {
            return self.resolve(relative).is_ok();
        }
        let Some(from_host) = joined.strip_prefix(&self.host_root).ok() else {
            return false;
        };
        if refuse_sensitive(from_host).is_err() {
            return false;
        }
        if self.refuse_ignored(&joined, &shown).is_err() {
            return false;
        }
        !self
            .excluded
            .iter()
            .any(|excluded| joined.starts_with(excluded))
    }

    /// Recursively search visible files under the policy root using
    /// case-insensitive substring and fuzzy subsequence matching.
    pub(super) fn search(&self, query: &str, limit: usize) -> (Vec<(String, u64)>, bool) {
        let needle = query.trim().to_lowercase();
        let mut stack: Vec<(PathBuf, usize)> = vec![(self.root.clone(), 0)];
        let mut matches: Vec<(u32, String, u64)> = Vec::new();
        let mut visited = 0usize;
        let mut truncated = false;

        while let Some((dir, depth)) = stack.pop() {
            let Ok(read_dir) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<String> = read_dir
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect();
            entries.sort();
            for name in entries {
                let Some((kind, size)) = self.entry(&dir, &name) else {
                    continue;
                };
                visited += 1;
                if visited > SEARCH_WALK_LIMIT {
                    truncated = true;
                    break;
                }
                let Ok(rel) = dir.strip_prefix(&self.root) else {
                    continue;
                };
                let rel_path = rel.join(&name);
                match kind {
                    EntryKind::Dir => {
                        if depth < SEARCH_MAX_DEPTH {
                            stack.push((dir.join(&name), depth + 1));
                        }
                    }
                    EntryKind::File => {
                        let shown = show(&rel_path);
                        if let Some(score) = score_path(&shown, &needle) {
                            matches.push((score, shown, size.unwrap_or(0)));
                        }
                    }
                }
            }
            if truncated {
                break;
            }
        }
        matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.len().cmp(&b.1.len()))
                .then_with(|| a.1.cmp(&b.1))
        });
        if matches.len() > limit {
            truncated = true;
            matches.truncate(limit);
        }
        let files = matches
            .into_iter()
            .map(|(_, path, size)| (path, size))
            .collect();
        (files, truncated)
    }

    /// The canonical path of `relative`, which names something visible.
    fn resolve(&self, relative: &str) -> Result<(PathBuf, PathBuf), FileError> {
        if relative.contains('\0') {
            return Err(FileError::Invalid(
                "A path cannot contain a NUL byte".into(),
            ));
        }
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
        let resolved = dunce::canonicalize(&joined)?;
        let inside = resolved.strip_prefix(&self.root).map_err(|_| {
            FileError::Forbidden(format!("'{}' resolves outside the folder", shown.display()))
        })?;
        let from_host = resolved.strip_prefix(&self.host_root).map_err(|_| {
            FileError::Forbidden(format!(
                "'{}' resolves outside the workspace",
                shown.display()
            ))
        })?;
        // Sensitive names are checked relative to the host root as well, so a
        // subfolder cannot split a pair (e.g. `.aws` + `credentials`), and
        // ignore rules from the repository's root, so it cannot bypass those.
        refuse_hidden(inside)?;
        refuse_sensitive(from_host)?;
        self.refuse_ignored(&resolved, inside)?;
        if self
            .excluded
            .iter()
            .any(|excluded| resolved.starts_with(excluded))
        {
            return Err(FileError::Forbidden(
                "That is inside Buildog's configuration or data directory".into(),
            ));
        }
        let inside = inside.to_owned();
        Ok((resolved, inside))
    }

    /// The ignore rules of the folder `directory` (inside `ignore_root`), cached.
    fn rules_of(&self, directory: &Path) -> Arc<Gitignore> {
        let mut cache = locked(&self.rules);
        cache
            .entry(directory.to_owned())
            .or_insert_with(|| {
                let mut builder = GitignoreBuilder::new(directory);
                for file in [
                    directory.join(".gitignore"),
                    directory.join(".ignore"),
                    git_exclude(directory),
                ] {
                    // A file that cannot be read or parsed hides nothing.
                    let _ = builder.add(file);
                }
                Arc::new(builder.build().unwrap_or_else(|_| Gitignore::empty()))
            })
            .clone()
    }

    /// Whether the ignore rules hide `relative`, or one of the folders on the
    /// way to it starting at `ignore_root`. The rules of the deepest folder decide
    /// first, as git does, and the user's global excludes come last.
    fn ignored(&self, relative: &Path, is_dir: bool) -> bool {
        let mut prefix = PathBuf::new();
        let parts: Vec<_> = relative.components().collect();
        for (index, part) in parts.iter().enumerate() {
            prefix.push(part);
            let last = index + 1 == parts.len();
            let absolute = self.ignore_root.join(&prefix);
            let directory = !last || is_dir;
            let mut folders = vec![self.ignore_root.clone()];
            let mut walked = self.ignore_root.clone();
            for earlier in &parts[..index] {
                walked.push(earlier);
                folders.push(walked.clone());
            }
            let verdict = folders
                .iter()
                .rev()
                .map(|folder| decide(&self.rules_of(folder).matched(&absolute, directory)))
                .chain(std::iter::once(decide(
                    &self.global.matched(&absolute, directory),
                )))
                .find(Option::is_some)
                .flatten();
            if verdict == Some(true) {
                return true;
            }
        }
        false
    }

    /// `resolved` lies inside the folder, so inside `ignore_root`.
    fn refuse_ignored(&self, resolved: &Path, display: &Path) -> Result<(), FileError> {
        let relative = resolved.strip_prefix(&self.ignore_root).unwrap_or(resolved);
        if self.ignored(relative, resolved.is_dir()) {
            let shown = if display.as_os_str().is_empty() {
                show(relative)
            } else {
                show(display)
            };
            return Err(FileError::Forbidden(format!(
                "'{shown}' is ignored by the folder's ignore rules and is not served remotely"
            )));
        }
        Ok(())
    }

    /// Whether the directory entry `name` of `directory` (canonical, visible)
    /// is listed, and what it is.
    fn entry(&self, directory: &Path, name: &str) -> Option<(EntryKind, Option<u64>)> {
        if name.starts_with('.') {
            return None;
        }
        let relative = directory.strip_prefix(&self.root).ok()?.join(name);
        let (resolved, _) = self.resolve(&relative.to_string_lossy()).ok()?;
        // `metadata` does not open the file, so a pipe is only skipped here.
        let metadata = std::fs::metadata(&resolved).ok()?;
        if metadata.is_dir() {
            Some((EntryKind::Dir, None))
        } else if metadata.is_file()
            && !has_other_links(&metadata, || std::fs::File::open(&resolved))
        {
            Some((EntryKind::File, Some(metadata.len())))
        } else {
            None
        }
    }

    /// Open the visible regular file `relative`, checked against links
    /// and swaps. The one place a file is opened.
    pub(super) fn open(&self, relative: &str) -> Result<(std::fs::File, PathBuf, u64), FileError> {
        let (resolved, inside) = self.resolve(relative)?;
        // Never a pipe, never a link.
        let (file, metadata) = regular_file::open(&resolved)?;
        if has_other_links(&metadata, || file.try_clone()) {
            return Err(FileError::Forbidden(format!(
                "'{}' has more than one hard link, so it may be a file from elsewhere",
                show(&inside)
            )));
        }
        // Between `resolve` and `open` the path may have been replaced by a
        // link. The handle is what gets read, so check it is the file that
        // `resolved` names now and that it still lies inside the folder.
        self.verify(&metadata, &resolved)?;
        Ok((file, inside, metadata.len()))
    }

    /// Open the visible file `relative` and read at most `limit` bytes of it
    /// (never more than `limit + 1` bytes leave the disk).
    pub(super) fn read(&self, relative: &str, limit: usize) -> Result<Contents, FileError> {
        let (file, inside, size) = self.open(relative)?;
        Self::read_open(file, &inside, size, &[], limit)
    }

    /// [`Self::read`] of a file already open, with the `prefix` already read
    /// from it put back in front.
    fn read_open(
        mut file: std::fs::File,
        inside: &Path,
        size: u64,
        prefix: &[u8],
        limit: usize,
    ) -> Result<Contents, FileError> {
        let mut bytes = prefix.to_vec();
        (&mut file)
            .take((limit as u64 + 1).saturating_sub(bytes.len() as u64))
            .read_to_end(&mut bytes)?;
        let raw_len = bytes.len();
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
                        show(inside)
                    )));
                }
                String::from_utf8_lossy(&error.as_bytes()[..valid]).into_owned()
            }
        };
        if text.contains('\0') {
            return Err(FileError::TooLarge(format!(
                "'{}' is not a text file",
                show(inside)
            )));
        }
        Ok(Contents {
            path: show(inside),
            text: redact_secrets(&text).into_owned(),
            size,
            raw_len,
            truncated,
        })
    }

    /// `metadata` (of the opened handle) describes the file `resolved` names
    /// now, which is still inside the folder. Where the platform has no inode
    /// to compare (not unix), only the path is checked.
    fn verify(&self, opened: &std::fs::Metadata, resolved: &Path) -> Result<(), FileError> {
        let now = dunce::canonicalize(resolved)?;
        if now != resolved || !now.starts_with(&self.root) || !now.starts_with(&self.host_root) {
            return Err(FileError::Forbidden(
                "The path changed while it was being opened".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let named = std::fs::metadata(&now)?;
            if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
                return Err(FileError::Forbidden(
                    "The path changed while it was being opened".into(),
                ));
            }
        }
        #[cfg(not(unix))]
        let _ = opened;
        Ok(())
    }

    /// The files the run is sent with, read under this policy. Nothing is
    /// truncated: a message that would carry more than [`ATTACHMENT_LIMIT`]
    /// bytes in all is refused whole. The cap counts the bytes read from the
    /// disk, before redaction, and the redacted text sent to the model is held
    /// to it as well, because redaction can make text longer.
    pub(super) fn attach(&self, paths: &[String]) -> Result<Attachments, FileError> {
        if paths.len() > ATTACHMENT_COUNT {
            return Err(FileError::Invalid(format!(
                "At most {ATTACHMENT_COUNT} files may be attached to a message"
            )));
        }
        let mut files: Vec<(String, String)> = Vec::new();
        let mut images: Vec<(String, Vec<u8>)> = Vec::new();
        let (mut raw, mut sent) = (0usize, 0usize);
        for path in paths {
            // A file named twice is attached, and counted, once.
            let (_, inside) = self.resolve(path)?;
            let name = show(&inside);
            if files.iter().any(|(seen, _)| *seen == name)
                || images.iter().any(|(seen, _)| *seen == name)
            {
                continue;
            }
            // The file is opened once: its first bytes say whether it is a
            // picture (by content, not name), and a text file goes on from
            // there.
            let (mut file, inside, size) = self.open(path)?;
            let head = builder_core::domain::image::sniff(&mut file)?;
            if builder_core::domain::image::media_type(&head).is_some() {
                // A picture goes to the model as a picture, under its own caps.
                builder_core::domain::image::check_size(&name, size)
                    .map_err(FileError::TooLarge)?;
                let bytes = builder_core::domain::image::read_image(&name, &head, file)
                    .map_err(FileError::Invalid)?;
                images.push((name, bytes));
                builder_core::domain::image::check_total(
                    images.iter().map(|(_, b)| b.len() as u64),
                )
                .map_err(FileError::TooLarge)?;
                continue;
            }
            // `read` stops one byte past what is left of the allowance, so a
            // file that does not fit reports itself truncated.
            let left = ATTACHMENT_LIMIT
                .checked_sub(raw)
                .filter(|left| *left > 0)
                .ok_or_else(too_many_bytes)?;
            let read = Self::read_open(file, &inside, size, &head, left)?;
            if read.truncated {
                return Err(too_many_bytes());
            }
            raw = raw.checked_add(read.raw_len).ok_or_else(too_many_bytes)?;
            sent = sent
                .checked_add(read.text.len())
                .ok_or_else(too_many_bytes)?;
            if raw > ATTACHMENT_LIMIT || sent > ATTACHMENT_LIMIT {
                return Err(too_many_bytes());
            }
            files.push((read.path, read.text));
        }
        Ok(Attachments { files, images })
    }
}

/// `Some(true)` for a rule that ignores, `Some(false)` for a `!` rule that
/// re-includes, `None` when no rule matched.
fn decide<T>(matched: &ignore::Match<T>) -> Option<bool> {
    if matched.is_ignore() {
        Some(true)
    } else if matched.is_whitelist() {
        Some(false)
    } else {
        None
    }
}

/// Whether the file has other names: a hard link can bring in a file from
/// outside the folder that `canonicalize` cannot see through. Unix counts the
/// names in `metadata`, so a listed file, which may be a pipe, is not opened.
/// Windows keeps the count with an open handle, which `file` gives; it has no
/// pipes among files.
fn has_other_links(
    metadata: &std::fs::Metadata,
    file: impl FnOnce() -> std::io::Result<std::fs::File>,
) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = file;
        metadata.nlink() > 1
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        match file().and_then(|file| winapi_util::file::information(&file)) {
            Ok(info) => info.number_of_links() > 1,
            // A count that cannot be read may hide another name.
            Err(_) => true,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (metadata, file);
        false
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

/// Names the remote browser never serves beyond what the tools' own policy
/// ([`is_sensitive_path`]) holds back: files that carry credentials or
/// certificates for other systems.
const REMOTE_HIDDEN_NAMES: &[&str] = &["kubeconfig", "wp-config.php"];
const REMOTE_HIDDEN_EXTENSIONS: &[&str] = &["crt", "cer", "jks", "keystore", "kdbx"];

fn remote_hidden(relative: &Path) -> bool {
    relative.components().any(|component| {
        let name = component.as_os_str().to_string_lossy().to_lowercase();
        REMOTE_HIDDEN_NAMES.contains(&name.as_str())
            || name
                .rsplit_once('.')
                .is_some_and(|(_, extension)| REMOTE_HIDDEN_EXTENSIONS.contains(&extension))
    })
}

/// The `info/exclude` file of the repository at `directory`. The `.git` of a
/// worktree or submodule is a file that names its git directory, and a
/// worktree's shares the rules of the repository it belongs to (`commondir`).
fn git_exclude(directory: &Path) -> PathBuf {
    let git = directory.join(".git");
    let named = git
        .is_file()
        .then(|| std::fs::read_to_string(&git).ok())
        .flatten()
        .and_then(|text| Some(directory.join(text.strip_prefix("gitdir:")?.trim())));
    let shared = match named {
        Some(own) => match std::fs::read_to_string(own.join("commondir")) {
            Ok(common) => own.join(common.trim()),
            Err(_) => own,
        },
        None => git,
    };
    shared.join("info/exclude")
}

fn not_served(relative: &Path) -> FileError {
    FileError::Forbidden(format!(
        "'{}' is hidden or sensitive and is not served remotely",
        show(relative)
    ))
}

/// Refuse a path with a sensitive name.
fn refuse_sensitive(relative: &Path) -> Result<(), FileError> {
    if is_sensitive_path(relative) || remote_hidden(relative) {
        return Err(not_served(relative));
    }
    Ok(())
}

/// Refuse a path with a dot component or a sensitive name.
fn refuse_hidden(relative: &Path) -> Result<(), FileError> {
    if relative
        .components()
        .any(|component| component.as_os_str().to_string_lossy().starts_with('.'))
    {
        return Err(not_served(relative));
    }
    refuse_sensitive(relative)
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
    /// Workspace files that are pictures: name and bytes.
    images: Vec<(String, Vec<u8>)>,
}

impl Attachments {
    /// Attach each picture and return its reference, for the user message.
    pub(super) fn attach_images(&self) -> anyhow::Result<Vec<ImageRef>> {
        self.images
            .iter()
            .map(|(name, bytes)| ImageRef::attach(name, bytes).map_err(anyhow::Error::msg))
            .collect()
    }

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

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InlineImage {
    pub(crate) name: String,
    pub(crate) data: String,
}

fn decode_inline_image(image: &InlineImage) -> Result<(String, Vec<u8>), ApiError> {
    let trimmed_name = image.name.trim();
    if trimmed_name.len() > 256 {
        return Err(ApiError::bad_request(
            "Inline image name may have at most 256 bytes",
        ));
    }
    let name = if trimmed_name.is_empty() {
        "image.png".to_owned()
    } else {
        trimmed_name.to_owned()
    };
    let raw = image.data.trim();
    if raw.is_empty() {
        return Err(ApiError::bad_request("Inline image data cannot be empty"));
    }
    let b64 = match raw.split_once(',') {
        Some((header, payload))
            if header
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("data:") =>
        {
            if !header.to_ascii_lowercase().contains(";base64") {
                return Err(ApiError::bad_request(
                    "Inline image data URL must be base64-encoded",
                ));
            }
            payload.trim()
        }
        _ => raw,
    };
    let clean: std::borrow::Cow<'_, str> = if b64.bytes().any(|b| b.is_ascii_whitespace()) {
        std::borrow::Cow::Owned(b64.chars().filter(|c| !c.is_ascii_whitespace()).collect())
    } else {
        std::borrow::Cow::Borrowed(b64)
    };
    let decoded = STANDARD
        .decode(clean.as_bytes())
        .or_else(|_| STANDARD_NO_PAD.decode(clean.as_bytes()))
        .map_err(|_| ApiError::bad_request(format!("'{name}' is not valid base64 data")))?;
    let total_len = decoded.len() as u64;
    let mut cursor = Cursor::new(decoded.as_slice());
    let head = builder_core::domain::image::sniff(&mut cursor)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    if builder_core::domain::image::media_type(&head).is_none() {
        return Err(ApiError::bad_request(format!(
            "{name} is not a PNG, JPEG, GIF or WebP image (judged by its content)"
        )));
    }
    builder_core::domain::image::check_size(&name, total_len).map_err(ApiError::too_large)?;
    let bytes = builder_core::domain::image::read_image(&name, &head, cursor)
        .map_err(ApiError::bad_request)?;
    Ok((name, bytes))
}

/// Read the files and inline images a run request attaches. Workspace files
/// belong to the chat's folder: the saved chat's own, or the requested folder
/// for a new one.
pub(super) async fn load_attachments(
    shared: &Arc<Shared>,
    is_message: bool,
    session: Option<&str>,
    workspace: Option<&str>,
    paths: &[String],
    inline_images: &[InlineImage],
) -> Result<Attachments, ApiError> {
    if paths.is_empty() && inline_images.is_empty() {
        return Ok(Attachments::default());
    }
    if !is_message {
        return Err(ApiError::bad_request(
            "Only a message can carry attachments",
        ));
    }
    let (shared, session, workspace, paths, inline_images) = (
        shared.clone(),
        session.map(str::to_owned),
        workspace.map(str::to_owned),
        paths.to_vec(),
        inline_images.to_vec(),
    );
    let result = tokio::task::spawn_blocking(move || -> Result<Attachments, ApiError> {
        let mut attachments = if paths.is_empty() {
            Attachments::default()
        } else {
            let options = &shared.options;
            let store = Store::open(&options.home)?;
            let folder =
                match &session {
                    Some(id) => scoped_session(&store, options, id)?.workspace,
                    None => resolve_chat_folder(&store, options, workspace.as_deref()).map_err(
                        |error| match error {
                            FolderError::Invalid(message) => ApiError::bad_request(message),
                            FolderError::Forbidden(message) => ApiError::forbidden(message),
                        },
                    )?,
                };
            Policy::new(options, &folder)?.attach(&paths)?
        };
        for inline in &inline_images {
            let (name, bytes) = decode_inline_image(inline)?;
            // Validate decoding/fitting immediately so corrupt or bomb images
            // fail before a session is created or locked.
            ImageRef::attach(&name, &bytes).map_err(ApiError::bad_request)?;
            attachments.images.push((name, bytes));
            builder_core::domain::image::check_total(
                attachments.images.iter().map(|(_, b)| b.len() as u64),
            )
            .map_err(ApiError::too_large)?;
        }
        Ok(attachments)
    })
    .await;
    result.unwrap_or_else(|_| Err(ApiError::internal("Attachment read failed")))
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
    full: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchQuery {
    workspace: Option<String>,
    #[serde(default)]
    q: String,
    limit: Option<usize>,
}

/// Lower scores sort first: exact filename match, filename prefix, filename
/// substring, path substring, fuzzy subsequence. Returns `None` on no match.
fn score_path(path: &str, needle: &str) -> Option<u32> {
    if needle.is_empty() {
        return Some(100);
    }
    let lower = path.to_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base == needle {
        return Some(0);
    }
    if base.starts_with(needle) {
        return Some(1);
    }
    if base.contains(needle) {
        return Some(2);
    }
    if lower.contains(needle) {
        return Some(3);
    }
    // Case-insensitive subsequence match with boundary bonus.
    let mut chars = needle.chars().peekable();
    let mut gaps = 0u32;
    let mut matched_any = false;
    for ch in lower.chars() {
        if chars.peek().is_some_and(|&want| want == ch) {
            chars.next();
            matched_any = true;
        } else if matched_any && chars.peek().is_some() {
            gaps = gaps.saturating_add(1);
        }
    }
    chars.peek().is_none().then_some(10u32.saturating_add(gaps))
}

/// Run `work` on the blocking pool against the policy of the folder `workspace`.
pub(super) async fn with_policy<T: Send + 'static>(
    shared: Arc<Shared>,
    workspace: Option<String>,
    work: impl FnOnce(&Policy) -> Result<T, FileError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(move || {
        let options = &shared.options;
        let store = Store::open(&options.home)
            .map_err(|_| FileError::Io("Could not open Buildog's data".into()))?;
        let folder = resolve_chat_folder(&store, options, workspace.as_deref()).map_err(
            |error| match error {
                FolderError::Invalid(message) => FileError::Invalid(message),
                FolderError::Forbidden(message) => FileError::Forbidden(message),
            },
        )?;
        work(&Policy::new(options, &folder)?)
    })
    .await
    .unwrap_or_else(|_| Err(FileError::Io("File worker failed".into())))
    .map_err(ApiError::from)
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
        Err(error) => error.into_response(),
    }
}

async fn search(State(shared): State<Arc<Shared>>, Query(query): Query<SearchQuery>) -> Response {
    let q = query.q;
    let limit = query
        .limit
        .unwrap_or(SEARCH_DEFAULT_LIMIT)
        .clamp(1, SEARCH_MAX_LIMIT);
    let q_clone = q.clone();
    let found = with_policy(shared, query.workspace, move |policy| {
        let (files, truncated) = policy.search(&q_clone, limit);
        let entries: Vec<_> = files
            .into_iter()
            .map(|(path, size)| json!({ "path": path, "size": size }))
            .collect();
        Ok(json!({ "query": q_clone, "files": entries, "truncated": truncated }))
    })
    .await;
    match found {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn read(State(shared): State<Arc<Shared>>, Query(query): Query<FileQuery>) -> Response {
    let path = query.path;
    let limit = if query.full == Some(true) {
        FULL_READ_LIMIT
    } else {
        READ_LIMIT
    };
    let read = with_policy(shared, query.workspace, move |policy| {
        policy.read(&path, limit)
    })
    .await;
    match read {
        Ok(read) => Json(json!({
            "path": read.path,
            "content": read.text,
            "size": read.size,
            "truncated": read.truncated,
        }))
        .into_response(),
        Err(error) => error.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(dir: &Path) -> Policy {
        let root = dunce::canonicalize(dir).unwrap();
        Policy {
            host_root: root.clone(),
            ignore_root: root.clone(),
            root,
            excluded: Vec::new(),
            global: Gitignore::empty(),
            rules: Mutex::new(HashMap::new()),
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
                ..Attachments::default()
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
        let read = policy(dir.path()).read("wide.txt", 5).unwrap();
        assert!(read.truncated);
        assert_eq!(read.text, "éé");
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

    #[test]
    fn a_subfolder_cannot_bypass_sensitive_paths_dotdirs_excluded_or_ancestor_ignores() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let cfg = ws.join("builder-cfg");
        let data = ws.join("builder-data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(cfg.join("config.toml"), "secret = 1\n").unwrap();
        std::fs::write(data.join("remote-token"), "tok\n").unwrap();

        for (sub, file) in [
            (".aws", "credentials"),
            (".kube", "config"),
            (".docker", "config.json"),
            (".cargo", "credentials.toml"),
            (".config/gh", "hosts.yml"),
            ("gh", "hosts.yml"),
        ] {
            let folder = ws.join(sub);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(file), "SECRET\n").unwrap();
        }
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(ws.join(".git/info")).unwrap();
        std::fs::write(ws.join(".gitignore"), "ignored-by-git.txt\n").unwrap();
        std::fs::write(ws.join(".ignore"), "ignored-by-dotignore.txt\n").unwrap();
        std::fs::write(ws.join(".git/info/exclude"), "ignored-by-exclude.txt\n").unwrap();
        std::fs::write(ws.join("sub/ignored-by-git.txt"), "nope\n").unwrap();
        std::fs::write(ws.join("sub/ignored-by-dotignore.txt"), "nope\n").unwrap();
        std::fs::write(ws.join("sub/ignored-by-exclude.txt"), "nope\n").unwrap();
        std::fs::write(ws.join("sub/ok.txt"), "visible\n").unwrap();

        let options = RemoteOptions {
            home: data.clone(),
            config_home: cfg.clone(),
            workspace: ws.to_path_buf(),
            profile: None,
            flags: Default::default(),
            approval: builder_app::agent::ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        };

        for (sub, file) in [
            (".aws", "credentials"),
            (".kube", "config"),
            (".docker", "config.json"),
            (".cargo", "credentials.toml"),
            (".config/gh", "hosts.yml"),
            ("gh", "hosts.yml"),
            ("builder-cfg", "config.toml"),
            ("builder-data", "remote-token"),
            ("sub", "ignored-by-git.txt"),
            ("sub", "ignored-by-dotignore.txt"),
            ("sub", "ignored-by-exclude.txt"),
        ] {
            let policy = Policy::new(&options, &ws.join(sub)).unwrap();
            assert!(
                matches!(policy.read(file, 1024), Err(FileError::Forbidden(_))),
                "expected {sub}/{file} to be forbidden"
            );
        }

        let sub_policy = Policy::new(&options, &ws.join("sub")).unwrap();
        assert_eq!(sub_policy.read("ok.txt", 1024).unwrap().text, "visible\n");

        // A worktree has its own rules and the repository's `info/exclude`;
        // the `.gitignore` around it, which ignores it whole, does not reach in.
        let tree = ws.join(".worktrees/one");
        let git = ws.join(".git/worktrees/one");
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("commondir"), "../..\n").unwrap();
        std::fs::write(ws.join(".gitignore"), ".worktrees/\nignored-by-git.txt\n").unwrap();
        std::fs::write(tree.join(".git"), format!("gitdir: {}\n", git.display())).unwrap();
        std::fs::write(tree.join(".gitignore"), "own.txt\n").unwrap();
        for file in [
            "src/own.txt",
            "src/ignored-by-exclude.txt",
            "src/ok.txt",
            ".env",
        ] {
            std::fs::write(tree.join(file), "visible\n").unwrap();
        }
        for folder in ["", "src"] {
            let policy = Policy::new(&options, &tree.join(folder)).unwrap();
            let inside = if folder.is_empty() { "src/" } else { "" };
            let read = |name: &str| policy.read(&format!("{inside}{name}"), 1024);
            assert_eq!(read("ok.txt").unwrap().text, "visible\n");
            for hidden in ["own.txt", "ignored-by-exclude.txt"] {
                assert!(matches!(read(hidden), Err(FileError::Forbidden(_))));
            }
        }
        let policy = Policy::new(&options, &tree).unwrap();
        assert!(matches!(
            policy.read(".env", 1024),
            Err(FileError::Forbidden(_))
        ));
    }

    #[test]
    fn file_search_ranks_fuzzy_matches_and_hides_dotfiles_and_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::create_dir_all(ws.join("src/remote")).unwrap();
        std::fs::write(ws.join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(ws.join("src/remote/http.rs"), "fn http() {}\n").unwrap();
        std::fs::write(ws.join("ignored.rs"), "hidden\n").unwrap();
        std::fs::write(ws.join(".env"), "SECRET=1\n").unwrap();

        let p = policy(ws);
        let (all, truncated) = p.search("", 20);
        assert!(!truncated);
        let paths: Vec<&str> = all.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, vec!["src/main.rs", "src/remote/http.rs"]);

        let (fuzzy, _) = p.search("srh", 10);
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].0, "src/remote/http.rs");

        let (exact, _) = p.search("http.rs", 10);
        assert_eq!(exact[0].0, "src/remote/http.rs");
    }
}
