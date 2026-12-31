//! Workspace file access policy: path canonicalization, dotfile/sensitive
//! blocklists, gitignore evaluation, symlink/hardlink checks, and bounded reads.

use crate::remote::{RemoteOptions, error::ApiError, locked};
use axum::response::{IntoResponse, Response};
use builder_config::files::regular_file;
use builder_tools::{is_sensitive_path, security::redact::redact_secrets};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::{
    collections::HashMap,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

pub(super) const PATH_LIMIT: usize = 4096;

/// Why the file policy refused a request. Each variant has one status code.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FileError {
    /// The path is empty, too long, absolute, climbs out with `..`, or is not
    /// the kind of thing the request wanted. 400.
    Invalid(String),
    /// A dotfile, `.git`, a sensitive path, or a link that leaves the folder. 403.
    Forbidden(String),
    /// Nothing is there. 404.
    Missing(String),
    /// More attachment bytes than a message may carry. 413.
    TooLarge(String),
    /// Binary or non-UTF-8 content where text was required. 415.
    UnsupportedMedia(String),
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
            | Self::UnsupportedMedia(message)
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
            FileError::UnsupportedMedia(_) => Self::unsupported_media(message),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryKind {
    Dir,
    File,
}

/// The folder the policy guards and the places it must never serve.
pub(crate) struct Policy {
    /// The host's top-level exposed workspace (`options.workspace`).
    /// Sensitive paths are always evaluated relative to `host_root`, even when
    /// `root` is a subfolder.
    host_root: PathBuf,
    /// The chat's folder. It may lie in a hidden folder, which
    /// `resolve_chat_folder` admits only for a saved chat.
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
pub(crate) struct Contents {
    /// Its path inside the folder.
    pub(crate) path: String,
    /// Its text, redacted: the last line after the blocklist.
    pub(crate) text: String,
    /// Total file byte length on disk from its metadata.
    pub(crate) size: u64,
    /// The bytes read from the disk, before redaction.
    pub(crate) raw_len: usize,
    /// Whether the file was longer than the limit.
    pub(crate) truncated: bool,
}

impl Policy {
    #[cfg(test)]
    pub(super) fn for_test(root: PathBuf, global: Gitignore) -> Self {
        Self {
            host_root: root.clone(),
            ignore_root: root.clone(),
            root,
            excluded: Vec::new(),
            global,
            rules: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn new(options: &RemoteOptions, folder: &Path) -> Result<Self, FileError> {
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
    pub(crate) fn for_checkout(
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
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Whether `relative` is permitted under this policy without requiring it
    /// to still exist on disk (so deleted tracked files in git diffs can be
    /// checked cleanly against dotfiles, sensitive names, and ignore rules).
    /// Dangling symlinks and non-existent paths under symlinks escaping the
    /// workspace are always rejected.
    pub(crate) fn allows_relative_path(&self, relative: &str) -> bool {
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
        // Use `symlink_metadata` so dangling symlinks are detected and sent
        // through `resolve` (which rejects them) rather than treated as deleted files.
        if std::fs::symlink_metadata(&joined).is_ok() {
            return self.resolve(relative).is_ok();
        }
        // Walk existing parent ancestors and canonicalize the deepest one so an
        // escaping or dangling intermediate symlink cannot masquerade as inside `root`.
        let mut ancestor = joined.parent();
        let canonical_ancestor = loop {
            let Some(dir) = ancestor else {
                return false;
            };
            if std::fs::symlink_metadata(dir).is_ok() {
                let Ok(canonical) = dunce::canonicalize(dir) else {
                    return false;
                };
                break (dir, canonical);
            }
            if dir == self.root {
                return false;
            }
            ancestor = dir.parent();
        };
        let (raw_ancestor, canonical_dir) = canonical_ancestor;
        if !canonical_dir.starts_with(&self.root) || !canonical_dir.starts_with(&self.host_root) {
            return false;
        }
        let Ok(tail) = joined.strip_prefix(raw_ancestor) else {
            return false;
        };
        let effective = canonical_dir.join(tail);
        let Ok(inside) = effective.strip_prefix(&self.root) else {
            return false;
        };
        let Ok(from_host) = effective.strip_prefix(&self.host_root) else {
            return false;
        };
        if refuse_hidden(inside).is_err() || refuse_sensitive(from_host).is_err() {
            return false;
        }
        if self.refuse_ignored(&effective, inside).is_err() {
            return false;
        }
        !self
            .excluded
            .iter()
            .any(|excluded| effective.starts_with(excluded))
    }

    /// The canonical path of `relative`, which names something visible.
    pub(super) fn resolve(&self, relative: &str) -> Result<(PathBuf, PathBuf), FileError> {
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
    pub(super) fn entry(&self, directory: &Path, name: &str) -> Option<(EntryKind, Option<u64>)> {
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

    /// Open a pre-resolved visible regular file, checked against hard links
    /// and path swaps. Avoids double resolution when callers already resolved.
    pub(super) fn open_resolved(
        &self,
        resolved: &Path,
        inside: PathBuf,
    ) -> Result<(std::fs::File, PathBuf, u64), FileError> {
        // Never a pipe, never a link.
        let (file, metadata) = regular_file::open(resolved)?;
        if has_other_links(&metadata, || file.try_clone()) {
            return Err(FileError::Forbidden(format!(
                "'{}' has more than one hard link, so it may be a file from elsewhere",
                show(&inside)
            )));
        }
        // Between `resolve` and `open` the path may have been replaced by a
        // link. The handle is what gets read, so check it is the file that
        // `resolved` names now and that it still lies inside the folder.
        self.verify(&metadata, resolved)?;
        Ok((file, inside, metadata.len()))
    }

    /// Open the visible regular file `relative`, checked against links
    /// and swaps. The one place a file is opened.
    pub(crate) fn open(&self, relative: &str) -> Result<(std::fs::File, PathBuf, u64), FileError> {
        let (resolved, inside) = self.resolve(relative)?;
        self.open_resolved(&resolved, inside)
    }

    /// Open the visible file `relative` and read at most `limit` bytes of it
    /// (never more than `limit + 1` bytes leave the disk).
    pub(crate) fn read(&self, relative: &str, limit: usize) -> Result<Contents, FileError> {
        let (file, inside, size) = self.open(relative)?;
        Self::read_open(file, &inside, size, &[], limit)
    }

    /// [`Self::read`] of a file already open, with the `prefix` already read
    /// from it put back in front.
    pub(super) fn read_open(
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
                    return Err(FileError::UnsupportedMedia(format!(
                        "'{}' is not a text file",
                        show(inside)
                    )));
                }
                String::from_utf8_lossy(&error.as_bytes()[..valid]).into_owned()
            }
        };
        if text.contains('\0') {
            return Err(FileError::UnsupportedMedia(format!(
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

pub(super) fn show(path: &Path) -> String {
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
