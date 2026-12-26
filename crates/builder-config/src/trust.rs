//! Workspace trust for workspace-local configuration.
//!
//! The files in [`gated_files`] make Builder run commands (`.builder/hooks.toml`,
//! `.builder/mcp.json`) or choose which of the user's profiles a session talks
//! to ([`PROJECT_FILES`]), so a cloned repository's copies must not take effect
//! on their own. They are honored only for a workspace the user listed in
//! `trusted_workspaces` in the user-global `config.toml`; a workspace cannot
//! grant itself trust because that file lives outside it.
//!
//! A [`Gate`] is the one check, and the one read. It reads every gated file
//! once when a start begins (bounded, and never through a symbolic link), and
//! everything afterwards works from those bytes: the fingerprint, the review
//! the user is shown, the project settings, the hooks and the MCP servers.
//! A file that changes after the read changes nothing in this start; a later
//! start reads it again. [`Config::change_trust`] is the one writer behind
//! `builder trust`, `builder untrust`, `/trust` and the prompt at start, and a
//! grant pins the fingerprint of the bytes its [`Gate`] holds, which are the
//! bytes that were shown.
//!
//! An entry is either a plain path (trust by path: whatever the workspace's
//! files say later is honored) or a path with the [`Gate::fingerprint`] of the
//! gated files at the time it was granted (trust by content: any change to
//! them is untrusted until the user grants it again). User-global hooks, MCP
//! servers and settings are unaffected.
//!
//! What the gate does not cover: workspace skills (`.agents/skills`,
//! `.builder/skills`) are instructions for the model, not commands Builder
//! runs, load without trust and are not fingerprinted. A gated file that does
//! not exist cannot be protected from a sandboxed command creating it; the
//! sandbox binds the ones that do exist and the directory `.builder`.

use super::{Config, ConfigBaseline, PROJECT_FILES};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

/// The workspace's own hooks file.
pub const HOOKS_FILE: &str = ".builder/hooks.toml";

/// The workspace's own MCP server list.
pub const MCP_FILE: &str = ".builder/mcp.json";

/// Workspace-relative files that need trust before they take effect. This is
/// the one list: the gate, the fingerprint, the notice, the review and the
/// sandbox's protected paths all use it.
pub fn gated_files() -> impl Iterator<Item = &'static str> {
    [HOOKS_FILE, MCP_FILE].into_iter().chain(PROJECT_FILES)
}

/// The top-level workspace entries that hold gated files, as
/// `(name, is_directory)`: `.builder` (a directory) and `.builder.toml`. The
/// one derivation the sandbox, the file tools and worktree apply protect.
pub fn gated_top_level() -> std::collections::BTreeSet<(&'static str, bool)> {
    gated_files()
        .map(|file| match file.split_once('/') {
            Some((top, _)) => (top, true),
            None => (file, false),
        })
        .collect()
}

/// Lexical normalization of a workspace-relative path so `..` segments cannot
/// mask a gated or protected prefix (`foo/../.builder/hooks.toml`).
enum Normalized<'a> {
    Relative(Vec<&'a std::ffi::OsStr>),
    Escapes,
}

fn normalize_relative(relative: &Path) -> Normalized<'_> {
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(name) => parts.push(name),
            std::path::Component::ParentDir => {
                if parts.pop().is_none() {
                    return Normalized::Escapes;
                }
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Normalized::Escapes;
            }
        }
    }
    Normalized::Relative(parts)
}

/// Whether the workspace-relative `relative` is a gated file, or inside a
/// directory that holds some, so that Builder's own file tools refuse to
/// change what the trust gate reads.
pub fn is_gated_path(relative: &Path) -> bool {
    let parts = match normalize_relative(relative) {
        Normalized::Relative(parts) => parts,
        Normalized::Escapes => return true,
    };
    let Some(first) = parts.first().and_then(|name| name.to_str()) else {
        return false;
    };
    let has_rest = parts.len() > 1;
    // Case is folded on every platform: a volume that ignores case opens
    // `.BUILDER/hooks.toml` as `.builder/hooks.toml`, including a file that
    // does not exist yet, so an exact comparison would let a tool create it.
    gated_top_level()
        .iter()
        .any(|&(name, is_dir)| name.eq_ignore_ascii_case(first) && (is_dir || !has_rest))
}

/// Git paths whose contents git later runs or acts on outside Builder (a hook,
/// `core.fsmonitor` in the config, a filter named by `attributes`). The file
/// tools refuse them ([`is_protected_git_path`]) and the sandbox keeps them
/// read-only. With the sandbox off, a shell command can still edit them.
pub const PROTECTED_GIT_PATHS: &[&str] = &[".git/config", ".git/hooks", ".git/info/attributes"];

/// Whether the workspace-relative `relative` is one of [`PROTECTED_GIT_PATHS`]
/// or inside one, comparing names with ASCII case folded.
pub fn is_protected_git_path(relative: &Path) -> bool {
    let parts = match normalize_relative(relative) {
        Normalized::Relative(parts) => parts,
        Normalized::Escapes => return true,
    };
    PROTECTED_GIT_PATHS.iter().any(|protected| {
        let wanted: Vec<&str> = protected.split('/').collect();
        parts.len() >= wanted.len()
            && wanted.iter().zip(&parts).all(|(part, name)| {
                name.to_str()
                    .is_some_and(|name| part.eq_ignore_ascii_case(name))
            })
    })
}

/// One `trusted_workspaces` entry. Written as a plain string for a path and as
/// `{ path, fingerprint }` for a pinned one; both are read either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum TrustedWorkspace {
    /// Trust by path: the workspace's files are honored whatever they say.
    Path(PathBuf),
    /// Trust by content: honored only while [`fingerprint`] still matches.
    /// `files` has a digest per gated file that was there when it was pinned,
    /// so a later review can say which files changed; a pin written before
    /// that has none (it still verifies, by `fingerprint`, and says only that
    /// something changed).
    Pinned {
        path: PathBuf,
        fingerprint: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        files: BTreeMap<String, String>,
    },
}

/// Read by hand rather than as an untagged enum, so a mistyped entry is an
/// error that says which entry and what it lacks instead of "data did not
/// match any variant".
impl<'de> Deserialize<'de> for TrustedWorkspace {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, Visitor};

        struct Entry;
        impl<'de> Visitor<'de> for Entry {
            type Value = TrustedWorkspace;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a path string or { path, fingerprint, files }")
            }

            fn visit_str<E: Error>(self, path: &str) -> Result<Self::Value, E> {
                Ok(TrustedWorkspace::Path(path.into()))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let (mut path, mut fingerprint) = (None::<PathBuf>, None::<String>);
                let mut files = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "path" => path = Some(map.next_value()?),
                        "fingerprint" => fingerprint = Some(map.next_value()?),
                        "files" => files = map.next_value()?,
                        other => {
                            return Err(A::Error::custom(format!(
                                "a trusted_workspaces entry has the unknown key `{other}`; \
                                 it takes `path`, `fingerprint` and `files`"
                            )));
                        }
                    }
                }
                let Some(path) = path else {
                    return Err(A::Error::custom(
                        "a trusted_workspaces entry in table form needs a `path`",
                    ));
                };
                let Some(fingerprint) = fingerprint else {
                    return Err(A::Error::custom(format!(
                        "the trusted_workspaces entry for {} is missing `fingerprint`; \
                         write the path alone to trust it by path, or run `builder trust` \
                         to pin it",
                        path.display()
                    )));
                };
                Ok(TrustedWorkspace::Pinned {
                    path,
                    fingerprint,
                    files,
                })
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

impl TrustedWorkspace {
    pub fn path(&self) -> &Path {
        match self {
            Self::Path(path) | Self::Pinned { path, .. } => path,
        }
    }

    /// Whether this entry names `root`, a canonical workspace root. The entry
    /// is canonicalized first so symlinks and `..` cannot alias a path; an
    /// entry that does not exist names nothing.
    pub(super) fn names(&self, root: &Path) -> bool {
        dunce::canonicalize(self.path()).is_ok_and(|path| path == root)
    }
}

/// What the user's config says about a workspace's gated files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustState {
    /// Listed by path, or listed with the fingerprint the files still have.
    Trusted,
    /// Listed with a fingerprint the files no longer have.
    Changed,
    /// Not listed.
    Untrusted,
}

impl TrustState {
    pub fn is_trusted(self) -> bool {
        self == Self::Trusted
    }
}

/// The most of one gated file that is read. A larger file is refused, not
/// truncated: the part that was not read could say anything.
pub(crate) const MAX_GATED_BYTES: u64 = 1024 * 1024;

/// Why a gated path that exists was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// A symbolic link, or a path with one in it.
    Symlink,
    /// Not a regular file (a directory, a FIFO, a device).
    NotAFile,
    /// A parent that should be a directory is not one.
    ParentNotADirectory,
    /// Over [`MAX_GATED_BYTES`].
    TooLarge,
    /// The OS refused to inspect or read it.
    Unreadable(ErrorKind),
    /// It was swapped for another file while it was being read.
    Changed,
}

impl Refusal {
    /// What the fingerprint records: a fixed code per kind, never the
    /// wording of the message, so rewording one never stales a pin.
    fn code(self) -> u8 {
        match self {
            Self::Symlink => 1,
            Self::NotAFile => 2,
            Self::ParentNotADirectory => 3,
            Self::TooLarge => 4,
            Self::Unreadable(_) => 5,
            Self::Changed => 6,
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Symlink => f.write_str("is a symbolic link, which is not followed"),
            Self::NotAFile => f.write_str("is not a regular file"),
            Self::ParentNotADirectory => f.write_str("is under a path that is not a directory"),
            Self::TooLarge => f.write_str("is larger than 1 MiB"),
            Self::Unreadable(kind) => write!(f, "cannot be read ({kind:?})"),
            Self::Changed => f.write_str("changed while it was being read"),
        }
    }
}

/// What the gate found at one gated path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gated {
    /// There is nothing at the path.
    Absent,
    /// The file's bytes, read once.
    Bytes(Vec<u8>),
    /// There is something at the path that is not read (see [`Refusal`]). It
    /// counts as present for the fingerprint and the notice, and no loader
    /// honors it.
    Refused(Refusal),
}

impl Gated {
    fn is_present(&self) -> bool {
        *self != Self::Absent
    }

    /// The file as text for a loader: `None` when absent, an error naming
    /// `file` when it was refused or is not UTF-8.
    pub fn text(&self, file: impl std::fmt::Display) -> Result<Option<&str>> {
        match self {
            Self::Absent => Ok(None),
            Self::Refused(why) => anyhow::bail!("{file} {why}"),
            Self::Bytes(bytes) => std::str::from_utf8(bytes)
                .map(Some)
                .map_err(|_| anyhow::anyhow!("{file} is not valid UTF-8")),
        }
    }
}

/// Read the gated file `relative` under the canonical `root` once, as a
/// regular file of at most [`MAX_GATED_BYTES`], never through a symbolic link.
///
/// On unix every component is opened with `openat` from a directory fd, with
/// `O_NOFOLLOW` (and `O_DIRECTORY` for a parent), so a component swapped for a
/// link while this runs is refused instead of followed, and the file is read
/// only through the fd it was checked on: no path is looked up twice. Elsewhere
/// the path is checked, opened and read, and then required to canonicalize to
/// itself, which narrows the race but does not close it.
#[cfg(unix)]
fn read_gated(root: &Path, relative: &str) -> Gated {
    use nix::{
        errno::Errno,
        fcntl::{OFlag, open, openat},
        sys::stat::{Mode, SFlag, fstatat},
    };
    use std::os::fd::OwnedFd;

    /// What is at `name` in `dir`, without following it, for naming the
    /// refusal after an open failed.
    fn kind_at(dir: &OwnedFd, name: &str) -> Option<SFlag> {
        let stat = fstatat(dir, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW).ok()?;
        Some(SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT)
    }
    let unreadable = |errno: Errno| Refusal::Unreadable(std::io::Error::from(errno).kind());

    let mut dir = match open(
        root,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(dir) => dir,
        Err(errno) => return Gated::Refused(unreadable(errno)),
    };
    let parts: Vec<&str> = relative.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        if index + 1 < parts.len() {
            let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
            match openat(&dir, *part, flags, Mode::empty()) {
                Ok(next) => dir = next,
                Err(Errno::ENOENT) => return Gated::Absent,
                Err(errno) => {
                    return Gated::Refused(match kind_at(&dir, part) {
                        Some(SFlag::S_IFLNK) => Refusal::Symlink,
                        Some(SFlag::S_IFDIR) | None => unreadable(errno),
                        Some(_) => Refusal::ParentNotADirectory,
                    });
                }
            }
            continue;
        }
        // The shared opener: never a link, never blocks on a FIFO.
        let file = match crate::files::regular_file::open_in(&dir, *part) {
            Ok(file) => file,
            Err(Errno::ENOENT) => return Gated::Absent,
            Err(errno) => {
                return Gated::Refused(match kind_at(&dir, part) {
                    Some(SFlag::S_IFLNK) => Refusal::Symlink,
                    Some(SFlag::S_IFREG) | None => unreadable(errno),
                    Some(_) => Refusal::NotAFile,
                });
            }
        };
        let Ok((file, _)) = crate::files::regular_file::confirm(file, Path::new(part)) else {
            return Gated::Refused(Refusal::NotAFile);
        };
        let mut bytes = Vec::new();
        return match (&file).take(MAX_GATED_BYTES + 1).read_to_end(&mut bytes) {
            Err(error) => Gated::Refused(Refusal::Unreadable(error.kind())),
            Ok(_) if bytes.len() as u64 > MAX_GATED_BYTES => Gated::Refused(Refusal::TooLarge),
            Ok(_) => Gated::Bytes(bytes),
        };
    }
    Gated::Absent
}

#[cfg(not(unix))]
fn read_gated(root: &Path, relative: &str) -> Gated {
    let mut path = root.to_owned();
    let parts: Vec<&str> = relative.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        path.push(part);
        let last = index + 1 == parts.len();
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Gated::Absent,
            Err(error) => return Gated::Refused(Refusal::Unreadable(error.kind())),
            Ok(meta) if meta.file_type().is_symlink() => return Gated::Refused(Refusal::Symlink),
            Ok(meta) if last && !meta.is_file() => return Gated::Refused(Refusal::NotAFile),
            Ok(meta) if !last && !meta.is_dir() => {
                return Gated::Refused(Refusal::ParentNotADirectory);
            }
            Ok(_) => {}
        }
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(&path)
        .and_then(|file| file.take(MAX_GATED_BYTES + 1).read_to_end(&mut bytes));
    match read {
        Err(error) if error.kind() == ErrorKind::NotFound => Gated::Absent,
        Err(error) => Gated::Refused(Refusal::Unreadable(error.kind())),
        Ok(_) if bytes.len() as u64 > MAX_GATED_BYTES => Gated::Refused(Refusal::TooLarge),
        // Best effort: a link swapped in along the way makes the path resolve
        // somewhere other than where it names.
        Ok(_) if dunce::canonicalize(&path).ok().as_deref() != Some(path.as_path()) => {
            Gated::Refused(Refusal::Changed)
        }
        Ok(_) => Gated::Bytes(bytes),
    }
}

/// A name that is not a gated file is a bug in the caller, not an absent file:
/// it would silently honor nothing.
fn assert_gated(relative: &str) {
    assert!(
        gated_files().any(|file| file == relative),
        "{relative} is not a gated file"
    );
}

/// Where a workspace keeps skills. A skill is instructions for the model, not
/// something Builder runs, so it is no gated file and a pin does not cover its
/// text; but the model follows it, so only a trusted workspace's skills load.
pub const SKILL_DIRS: [&str; 2] = [".agents/skills", ".builder/skills"];

/// Whether `dir` has a directory with a `SKILL.md` in it.
fn holds_a_skill(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().join("SKILL.md").is_file())
    })
}

/// The gated files of one workspace, read once, and what the user's config
/// says about them. See the module doc.
#[derive(Debug, Clone)]
pub struct Gate {
    root: PathBuf,
    /// In [`gated_files`] order; empty for [`Self::unread`].
    files: Vec<(&'static str, Gated)>,
    /// The [`SKILL_DIRS`] that hold a skill.
    skill_dirs: Vec<&'static str>,
    fingerprint: String,
    /// A digest per gated file that is there, as a pin records them.
    digests: BTreeMap<String, String>,
    state: TrustState,
    /// When the state is [`TrustState::Changed`] and the pin recorded its
    /// files: how each differing file changed.
    changes: Option<Vec<String>>,
    /// False for [`Gate::unread`], which can never be trusted or granted.
    read: bool,
}

impl Gate {
    /// Read `root`'s gated files and decide, against `trusted`, whether they
    /// may be honored. `root` is canonicalized.
    pub fn read(root: &Path, trusted: &[TrustedWorkspace]) -> Result<Self> {
        let root = dunce::canonicalize(root).context("Workspace does not exist")?;
        ensure!(root.is_dir(), "Workspace must be a directory");
        let files: Vec<_> = gated_files()
            .map(|relative| (relative, read_gated(&root, relative)))
            .collect();
        let fingerprint = fingerprint_of(&files);
        let digests = digests_of(&files);
        let skill_dirs = SKILL_DIRS
            .into_iter()
            .filter(|dir| holds_a_skill(&root.join(dir)))
            .collect();
        let mut gate = Self {
            root,
            files,
            skill_dirs,
            fingerprint,
            digests,
            state: TrustState::Untrusted,
            changes: None,
            read: true,
        };
        gate.retrust(trusted);
        Ok(gate)
    }

    /// A gate that read nothing and honors nothing, for a workspace whose own
    /// `.builder` configuration is never wanted, such as a subagent's worktree.
    /// It has no fingerprint and cannot be granted.
    pub fn unread(root: &Path) -> Result<Self> {
        let root = dunce::canonicalize(root).context("Workspace does not exist")?;
        ensure!(root.is_dir(), "Workspace must be a directory");
        Ok(Self {
            root,
            files: Vec::new(),
            skill_dirs: Vec::new(),
            fingerprint: String::new(),
            digests: BTreeMap::new(),
            state: TrustState::Untrusted,
            changes: None,
            read: false,
        })
    }

    /// The canonical workspace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state(&self) -> TrustState {
        self.state
    }

    /// Whether the gated files may be honored.
    pub fn is_trusted(&self) -> bool {
        self.state.is_trusted()
    }

    /// Decide the state again from the same bytes, against a changed list,
    /// as after a grant. Nothing is read.
    pub fn retrust(&mut self, trusted: &[TrustedWorkspace]) {
        let mut listed = None::<&BTreeMap<String, String>>;
        self.state = TrustState::Untrusted;
        self.changes = None;
        if !self.read {
            return;
        }
        for entry in trusted.iter().filter(|entry| entry.names(&self.root)) {
            match entry {
                TrustedWorkspace::Path(_) => {
                    self.state = TrustState::Trusted;
                    return;
                }
                TrustedWorkspace::Pinned {
                    fingerprint, files, ..
                } => {
                    if *fingerprint == self.fingerprint {
                        self.state = TrustState::Trusted;
                        return;
                    }
                    listed.get_or_insert(files);
                }
            }
        }
        if let Some(files) = listed {
            self.state = TrustState::Changed;
            // A pin from before digests were recorded cannot say which.
            self.changes = (!files.is_empty()).then(|| {
                gated_files()
                    .filter_map(|file| {
                        let how = match (files.get(file), self.digests.get(file)) {
                            (None, Some(_)) => "added",
                            (Some(_), None) => "removed",
                            (Some(old), Some(new)) if old != new => "edited",
                            _ => return None,
                        };
                        Some(format!("{file} ({how})"))
                    })
                    .collect()
            });
        }
    }

    /// The files that differ from the pin this workspace is `Changed` against,
    /// each with how (`added`, `removed` or `edited`); `None` when the state is
    /// not `Changed` or the pin predates per-file digests and cannot say.
    pub fn changes(&self) -> Option<&[String]> {
        self.changes.as_deref()
    }

    /// The entry `builder trust` records for this gate: the workspace pinned to
    /// the fingerprint and per-file digests of the bytes held.
    pub fn pin(&self) -> TrustedWorkspace {
        TrustedWorkspace::Pinned {
            path: self.root.clone(),
            fingerprint: self.fingerprint.clone(),
            files: self.digests.clone(),
        }
    }

    /// SHA-256 over the sorted (relative path, content or absence) pairs of
    /// the gated files as they were read. A file that is added, removed or
    /// edited changes it; an absent file and an empty one differ. Computed
    /// once, from the same bytes the review and the loaders use.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// What was found at gated path `relative`, whether or not it is trusted:
    /// for the review, which shows what trusting would honor.
    pub fn file(&self, relative: &str) -> &Gated {
        assert_gated(relative);
        const ABSENT: &Gated = &Gated::Absent;
        self.files
            .iter()
            .find(|(file, _)| *file == relative)
            .map_or(ABSENT, |(_, found)| found)
    }

    /// `relative` for a loader: what [`Self::file`] found when the workspace
    /// is trusted, and nothing when it is not.
    pub fn honored(&self, relative: &str) -> &Gated {
        assert_gated(relative);
        const ABSENT: &Gated = &Gated::Absent;
        if self.is_trusted() {
            self.file(relative)
        } else {
            ABSENT
        }
    }

    /// The gated files that are there, in [`gated_files`] order.
    pub fn present(&self) -> Vec<&'static str> {
        self.files
            .iter()
            .filter(|(_, found)| found.is_present())
            .map(|(file, _)| *file)
            .collect()
    }

    /// The [`SKILL_DIRS`] that hold a skill, whether or not they are trusted.
    pub fn skill_dirs(&self) -> &[&'static str] {
        &self.skill_dirs
    }

    /// One-line notice naming what is being ignored in a workspace that is not
    /// trusted, its gated files and its skills, and how to trust it; `None`
    /// when it has neither.
    pub fn notice(&self) -> Option<String> {
        let mut ignored = self.present();
        ignored.extend(&self.skill_dirs);
        (!ignored.is_empty() && !self.is_trusted()).then(|| {
            let why = if self.state == TrustState::Changed {
                "changed since you trusted it"
            } else {
                "untrusted"
            };
            let command = match shell_quote(&self.root) {
                Some(path) => format!("run `builder trust {path}`"),
                // A path that cannot be quoted faithfully is not printed as a command.
                None => "run `builder trust` from inside that directory".to_owned(),
            };
            format!(
                "Ignoring {} in this {why} workspace; {command} to honor it.",
                ignored.join(" and "),
            )
        })
    }
}

/// `path` as one shell word in single quotes, so a copied command cannot
/// run anything the path contains. `None` unless every character is plain
/// printable ASCII: a path with anything else cannot be shown and quoted
/// faithfully at once.
fn shell_quote(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    text.chars()
        .all(|c| c.is_ascii_graphic() || c == ' ')
        .then(|| format!("'{}'", text.replace('\'', "'\\''")))
}

/// Untrusted text for a terminal, injectively: printable ASCII passes, a
/// backslash is doubled, and every other character (controls, format and
/// bidi characters, combining marks, look-alike spaces, private-use and
/// unassigned characters, and every other non-ASCII character, letters
/// included) is written as `\u{..}`. Nothing in the result can hide, reorder,
/// overlay or erase anything, and the escapes cannot be forged: a real
/// backslash is always doubled.
pub fn escape_untrusted(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            c if c.is_ascii_graphic() || c == ' ' => out.push(c),
            c => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
            }
        }
    }
    out
}

/// One digest per gated file that is there: the content's SHA-256, or the
/// refusal's fixed code. Not the fingerprint's own stream, so the fingerprint
/// is unchanged.
fn digests_of(files: &[(&'static str, Gated)]) -> BTreeMap<String, String> {
    files
        .iter()
        .filter_map(|(relative, found)| {
            let digest = match found {
                Gated::Absent => return None,
                Gated::Bytes(bytes) => format!("{:x}", Sha256::digest(bytes)),
                Gated::Refused(why) => format!("refused-{}", why.code()),
            };
            Some(((*relative).to_owned(), digest))
        })
        .collect()
}

fn fingerprint_of(files: &[(&'static str, Gated)]) -> String {
    let mut sorted: Vec<&(&str, Gated)> = files.iter().collect();
    sorted.sort_unstable_by_key(|(relative, _)| *relative);
    let mut hasher = Sha256::new();
    for (relative, found) in sorted {
        hasher.update((relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        match found {
            Gated::Absent => hasher.update([0]),
            Gated::Bytes(bytes) => {
                hasher.update([1]);
                hasher.update(Sha256::digest(bytes));
            }
            // Its own tag, so no file content can collide with it, and a fixed
            // code, so rewording a message cannot stale a pin.
            Gated::Refused(why) => hasher.update([2, why.code()]),
        }
    }
    format!("{:x}", hasher.finalize())
}

/// `path` made absolute, with the part that exists resolved through links and
/// the part that does not (a deleted workspace) kept as written, so it can be
/// compared with the canonical path an entry was recorded under.
fn absolute_through_existing(path: &Path) -> Option<PathBuf> {
    let path = std::path::absolute(path).ok()?;
    let mut missing = Vec::new();
    let mut existing = path.as_path();
    loop {
        if let Ok(resolved) = dunce::canonicalize(existing) {
            return Some(
                missing
                    .iter()
                    .rev()
                    .fold(resolved, |acc, part| acc.join(part)),
            );
        }
        missing.push(existing.file_name()?);
        existing = existing.parent()?;
    }
}

/// What [`Config::change_trust`] does.
#[derive(Debug, Clone, Copy)]
pub enum TrustChange<'a> {
    /// Record the gate's workspace pinned to the fingerprint of the bytes the
    /// gate holds: the bytes that were shown and are being loaded, so trust
    /// never covers contents that were not reviewed. Files that changed since
    /// the gate read them are untrusted at the next start, not trusted now.
    Grant(&'a Gate),
    /// Remove the workspace's entry, whatever kind it is. The directory need
    /// not exist, so an entry for a deleted workspace can be removed.
    Revoke(&'a Path),
}

impl Config {
    /// Grant or revoke trust: the one writer of `trusted_workspaces`. A grant
    /// replaces any entry that names the same workspace. Returns whether the
    /// workspace already had an entry, and the flush warning
    /// [`Config::update`] returns.
    pub fn change_trust(
        &mut self,
        home: &Path,
        baseline: Option<&mut ConfigBaseline>,
        change: TrustChange<'_>,
    ) -> Result<(bool, Option<String>)> {
        let (root, literal) = match change {
            TrustChange::Grant(gate) => {
                ensure!(
                    gate.read,
                    "That workspace's files were not read, so there is nothing to trust"
                );
                (Some(gate.root.clone()), None)
            }
            TrustChange::Revoke(workspace) => (
                dunce::canonicalize(workspace).ok(),
                absolute_through_existing(workspace),
            ),
        };
        self.update(home, baseline, |latest| {
            let before = latest.trusted_workspaces.len();
            latest.trusted_workspaces.retain(|entry| {
                let by_root = root.as_deref().is_some_and(|root| entry.names(root));
                let by_text =
                    literal.is_some() && absolute_through_existing(entry.path()) == literal;
                !(by_root || by_text)
            });
            let had_entry = latest.trusted_workspaces.len() != before;
            if let TrustChange::Grant(gate) = change {
                latest.trusted_workspaces.push(gate.pin());
            }
            Ok(had_entry)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (relative, content) in files {
            let path = dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        dir
    }

    fn gate(root: &Path, trusted: &[TrustedWorkspace]) -> Gate {
        Gate::read(root, trusted).unwrap()
    }

    fn fingerprint(root: &Path) -> String {
        gate(root, &[]).fingerprint().to_owned()
    }

    fn state(root: &Path, trusted: &[TrustedWorkspace]) -> TrustState {
        gate(root, trusted).state()
    }

    fn pinned(root: &Path) -> Vec<TrustedWorkspace> {
        vec![gate(root, &[]).pin()]
    }

    #[test]
    fn the_fingerprint_is_stable_and_follows_every_gated_file_being_added_or_removed() {
        let dir = workspace_with(&[]);
        let empty = fingerprint(dir.path());
        assert_eq!(empty, fingerprint(dir.path()));
        for file in gated_files() {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x").unwrap();
            assert_ne!(empty, fingerprint(dir.path()), "adding {file}");
            std::fs::remove_file(&path).unwrap();
            assert_eq!(empty, fingerprint(dir.path()), "removing {file}");
        }
    }

    #[test]
    fn the_fingerprint_algorithm_is_the_one_existing_pins_were_made_with() {
        // Reference values computed outside this code, from the definition:
        // sha256 over (len, name, 0 | 1 + sha256(content)) of the sorted files.
        // A pin written before the gate existed must keep matching; change
        // these only if every existing pin is meant to go stale.
        assert_eq!(
            fingerprint(workspace_with(&[]).path()),
            "6ffce58e7a4dbe7d4b52cde164fe3734eaebcbb1413ee95b08c9faa279f4023d"
        );
        assert_eq!(
            fingerprint(workspace_with(&[(MCP_FILE, "{}")]).path()),
            "9cde729d487d1cd6ef2dbb2c05d348100de0ccfc0681420501a84926f70fd5dc"
        );
    }

    #[test]
    fn an_edit_an_empty_file_and_a_removal_all_differ() {
        let dir = workspace_with(&[(MCP_FILE, "{}")]);
        let original = fingerprint(dir.path());
        std::fs::write(dir.path().join(MCP_FILE), "{ }").unwrap();
        let edited = fingerprint(dir.path());
        std::fs::write(dir.path().join(MCP_FILE), "").unwrap();
        let empty = fingerprint(dir.path());
        std::fs::remove_file(dir.path().join(MCP_FILE)).unwrap();
        let absent = fingerprint(dir.path());
        let all = [original, edited, empty, absent];
        for (index, digest) in all.iter().enumerate() {
            assert!(
                !all[..index].contains(digest),
                "{index} repeats an earlier state"
            );
        }
    }

    #[test]
    fn the_same_content_in_a_different_file_is_a_different_fingerprint() {
        let hooks = workspace_with(&[(HOOKS_FILE, "x")]);
        let mcp = workspace_with(&[(MCP_FILE, "x")]);
        assert_ne!(fingerprint(hooks.path()), fingerprint(mcp.path()));
    }

    #[test]
    fn files_outside_the_gate_do_not_change_the_fingerprint() {
        let dir = workspace_with(&[(HOOKS_FILE, "a")]);
        let before = fingerprint(dir.path());
        std::fs::write(dir.path().join("README.md"), "hello").unwrap();
        std::fs::write(dir.path().join(".builder/notes.txt"), "hello").unwrap();
        assert_eq!(before, fingerprint(dir.path()));
    }

    #[test]
    fn a_gate_holds_the_bytes_it_read_whatever_the_files_say_later() {
        let dir = workspace_with(&[(HOOKS_FILE, "benign")]);
        let root = dunce::canonicalize(dir.path()).unwrap();
        let read = gate(&root, &[TrustedWorkspace::Path(root.clone())]);
        let before = read.fingerprint().to_owned();
        std::fs::write(root.join(HOOKS_FILE), "swapped").unwrap();
        std::fs::write(root.join(MCP_FILE), "{}").unwrap();
        assert_eq!(read.honored(HOOKS_FILE), &Gated::Bytes(b"benign".to_vec()));
        assert_eq!(read.honored(MCP_FILE), &Gated::Absent);
        assert_eq!(read.fingerprint(), before);
        assert_eq!(read.present(), [HOOKS_FILE]);
    }

    #[test]
    fn an_untrusted_gate_honors_nothing_but_still_shows_what_it_found() {
        let dir = workspace_with(&[(HOOKS_FILE, "a")]);
        let read = gate(dir.path(), &[]);
        assert_eq!(read.honored(HOOKS_FILE), &Gated::Absent);
        assert_eq!(read.file(HOOKS_FILE), &Gated::Bytes(b"a".to_vec()));
    }

    /// A thread swaps `.builder` between a real directory and a link to a
    /// directory outside the workspace while this one reads the gate. A read
    /// may find the file or not, but it must never return the outside bytes.
    /// Before the path was opened component by component this accepted them
    /// about once a second.
    #[cfg(unix)]
    #[test]
    fn a_directory_swapped_for_a_link_while_reading_is_never_followed() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let outside = workspace_with(&[("hooks.toml", "OUTSIDE")]);
        let dir = workspace_with(&[(HOOKS_FILE, "INSIDE")]);
        let root = dunce::canonicalize(dir.path()).unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let swapper = {
            let (root, outside, stop) = (root.clone(), outside.path().to_owned(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = std::fs::rename(root.join(".builder"), root.join(".real"));
                    let _ = std::os::unix::fs::symlink(&outside, root.join(".builder"));
                    let _ = std::fs::remove_file(root.join(".builder"));
                    let _ = std::fs::rename(root.join(".real"), root.join(".builder"));
                }
            })
        };
        let started = std::time::Instant::now();
        let (mut reads, mut escaped) = (0, 0);
        while started.elapsed() < std::time::Duration::from_millis(1500) {
            if let Gated::Bytes(bytes) = Gate::read(&root, &[]).unwrap().file(HOOKS_FILE)
                && bytes != b"INSIDE"
            {
                escaped += 1;
            }
            reads += 1;
        }
        stop.store(true, Ordering::Relaxed);
        swapper.join().unwrap();
        assert_eq!(
            escaped, 0,
            "{escaped} of {reads} reads followed the swapped link"
        );
    }

    #[cfg(unix)]
    #[test]
    fn gated_paths_are_never_followed_through_links_nor_read_unbounded() {
        use std::os::unix::fs::symlink;
        let outside = workspace_with(&[("secret", "outside the workspace")]);
        let dir = workspace_with(&[]);
        std::fs::create_dir(dir.path().join(".builder")).unwrap();
        symlink(
            outside.path().join("secret"),
            dir.path().join(".builder/hooks.toml"),
        )
        .unwrap();
        symlink("/dev/zero", dir.path().join(".builder.toml")).unwrap();
        let read = gate(dir.path(), &[]);
        for file in [HOOKS_FILE, ".builder.toml"] {
            let Gated::Refused(why) = read.file(file) else {
                panic!("{file} was read: {:?}", read.file(file));
            };
            assert_eq!(*why, Refusal::Symlink);
        }
        assert!(
            read.present().contains(&HOOKS_FILE),
            "a refused file is present"
        );

        // A linked directory is not followed either.
        let linked = workspace_with(&[]);
        symlink(outside.path(), linked.path().join(".builder")).unwrap();
        std::fs::write(outside.path().join("hooks.toml"), "x").unwrap();
        assert!(matches!(
            gate(linked.path(), &[]).file(HOOKS_FILE),
            Gated::Refused(_)
        ));

        // A directory where a file belongs and a file over the limit are refused.
        let heavy = workspace_with(&[]);
        std::fs::create_dir(heavy.path().join(".builder.toml")).unwrap();
        std::fs::create_dir(heavy.path().join(".builder")).unwrap();
        std::fs::write(
            heavy.path().join(MCP_FILE),
            vec![b' '; MAX_GATED_BYTES as usize + 1],
        )
        .unwrap();
        let read = gate(heavy.path(), &[]);
        assert!(matches!(read.file(".builder.toml"), Gated::Refused(_)));
        assert_eq!(read.file(MCP_FILE), &Gated::Refused(Refusal::TooLarge));
        // A file at exactly the limit is read.
        std::fs::write(
            heavy.path().join(MCP_FILE),
            vec![b' '; MAX_GATED_BYTES as usize],
        )
        .unwrap();
        assert!(matches!(
            gate(heavy.path(), &[]).file(MCP_FILE),
            Gated::Bytes(bytes) if bytes.len() as u64 == MAX_GATED_BYTES
        ));
    }

    #[test]
    fn a_refused_file_changes_the_fingerprint_and_is_never_text_for_a_loader() {
        let dir = workspace_with(&[]);
        let empty = fingerprint(dir.path());
        std::fs::create_dir(dir.path().join(".builder.toml")).unwrap();
        let read = gate(dir.path(), &[]);
        assert_ne!(read.fingerprint(), empty);
        let error = read
            .file(".builder.toml")
            .text(".builder.toml")
            .unwrap_err();
        assert!(format!("{error}").contains("not a regular file"), "{error}");
        assert!(Gated::Bytes(vec![0xff]).text("x").is_err());
        assert_eq!(Gated::Absent.text("x").unwrap(), None);
    }

    #[test]
    fn a_refusal_hashes_a_fixed_code_that_no_file_content_can_collide_with() {
        // A regular file whose bytes spell out the old prose hashed the same
        // as a refused one; now a refusal has its own tag.
        let linked = workspace_with(&[]);
        std::fs::create_dir(linked.path().join(".builder")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/dev/null", linked.path().join(MCP_FILE)).unwrap();
        #[cfg(unix)]
        {
            let lookalike = workspace_with(&[(
                MCP_FILE,
                "refused: is a symbolic link, which is not followed",
            )]);
            assert_ne!(fingerprint(linked.path()), fingerprint(lookalike.path()));
        }
        // The fingerprint depends on the kind, not the wording: two files
        // refused for the same reason in different places hash alike.
        let fp = |gated: Gated| fingerprint_of(&[(MCP_FILE, gated)]);
        assert_eq!(
            fp(Gated::Refused(Refusal::Unreadable(
                ErrorKind::PermissionDenied
            ))),
            fp(Gated::Refused(Refusal::Unreadable(ErrorKind::TimedOut)))
        );
        let kinds = [
            Refusal::Symlink,
            Refusal::NotAFile,
            Refusal::ParentNotADirectory,
            Refusal::TooLarge,
            Refusal::Unreadable(ErrorKind::Other),
            Refusal::Changed,
        ];
        for (i, a) in kinds.iter().enumerate() {
            for b in &kinds[..i] {
                assert_ne!(fp(Gated::Refused(*a)), fp(Gated::Refused(*b)));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_pin_made_before_a_gated_file_became_a_link_goes_stale() {
        let dir = workspace_with(&[(HOOKS_FILE, "a")]);
        let root = dunce::canonicalize(dir.path()).unwrap();
        let entries = pinned(&root);
        std::fs::remove_file(root.join(HOOKS_FILE)).unwrap();
        std::fs::write(root.join("elsewhere"), "a").unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join(HOOKS_FILE)).unwrap();
        assert_eq!(state(&root, &entries), TrustState::Changed);
    }

    #[test]
    fn a_parent_that_is_not_a_directory_is_refused_not_absent() {
        let dir = workspace_with(&[]);
        std::fs::write(dir.path().join(".builder"), "a file").unwrap();
        let read = gate(dir.path(), &[]);
        assert_eq!(
            read.file(HOOKS_FILE),
            &Gated::Refused(Refusal::ParentNotADirectory)
        );
        assert!(read.notice().is_some());
    }

    #[test]
    fn escaping_is_injective_and_leaves_only_printable_ascii() {
        // A real escape and text that looks like one stay apart.
        assert_eq!(escape_untrusted("a\u{1b}b"), r"a\u{1b}b");
        assert_eq!(escape_untrusted(r"a\u{1b}b"), r"a\\u{1b}b");
        assert_eq!(escape_untrusted(r"C:\users"), r"C:\\users");
        assert_ne!(
            escape_untrusted("\\\u{202e}"),
            escape_untrusted(r"\\u{202e}")
        );
        assert_ne!(escape_untrusted("\u{202e}"), escape_untrusted(r"\u{202e}"));
        // Every scalar value: combining marks, format, bidi, spaces, private
        // use, unassigned, letters and all.
        for code in 0..=0x10FFFFu32 {
            let Some(c) = char::from_u32(code) else {
                continue;
            };
            let shown = escape_untrusted(&c.to_string());
            assert!(
                shown.chars().all(|c| c.is_ascii_graphic() || c == ' '),
                "U+{code:04X} leaves {shown:?}"
            );
        }
        for code in [
            0x338u32, 0x1D173, 0x13430, 0x1BCA0, 0xFFFC, 0x202E, 0x200B, 0xE000,
        ] {
            let c = char::from_u32(code).unwrap().to_string();
            assert_eq!(escape_untrusted(&c), format!("\\u{{{code:x}}}"));
        }
    }

    #[test]
    fn every_gated_file_is_a_protected_path_and_other_files_are_not() {
        for file in gated_files() {
            assert!(is_gated_path(Path::new(file)), "{file}");
            assert!(is_gated_path(Path::new(&format!("./{file}"))), "./{file}");
        }
        assert!(is_gated_path(Path::new(".builder/backups/x")));
        assert!(!is_gated_path(Path::new("src/.builder.toml")));
        assert!(!is_gated_path(Path::new(".builder.toml.bak")));
        assert!(!is_gated_path(Path::new("README.md")));
        for file in [
            ".BUILDER/hooks.toml",
            ".Builder.toml",
            ".builder.TOML",
            ".Builder/x",
        ] {
            assert!(is_gated_path(Path::new(file)), "{file}");
        }
        for path in [
            ".git/config",
            ".GIT/Config",
            ".git/hooks/pre-commit",
            ".Git/HOOKS",
            ".git/info/attributes",
            ".git/INFO/Attributes",
        ] {
            assert!(is_protected_git_path(Path::new(path)), "{path}");
        }
        for path in [".git/info/exclude", ".git/HEAD", "src/.git/config", ".git"] {
            assert!(!is_protected_git_path(Path::new(path)), "{path}");
        }
        assert!(!is_gated_path(Path::new("")));

        // ParentDir segments must be normalized, and escaping traversals rejected.
        assert!(is_gated_path(Path::new("foo/../.builder/hooks.toml")));
        assert!(is_gated_path(Path::new("a/b/../../.builder.toml")));
        assert!(is_gated_path(Path::new("../.builder/hooks.toml")));
        assert!(!is_gated_path(Path::new("src/foo/../bar.rs")));
        assert!(is_protected_git_path(Path::new("foo/../.git/config")));
        assert!(is_protected_git_path(Path::new(
            "foo/../.git/hooks/pre-commit"
        )));
        assert!(is_protected_git_path(Path::new("../.git/config")));
        assert!(!is_protected_git_path(Path::new("src/foo/../bar.rs")));
    }

    #[test]
    fn a_plain_path_trusts_by_path_whatever_the_files_say() {
        let dir = workspace_with(&[(HOOKS_FILE, "a")]);
        let root = dunce::canonicalize(dir.path()).unwrap();
        let by_path = vec![TrustedWorkspace::Path(root.clone())];
        assert_eq!(state(&root, &by_path), TrustState::Trusted);
        std::fs::write(root.join(HOOKS_FILE), "rewritten").unwrap();
        assert_eq!(state(&root, &by_path), TrustState::Trusted);
    }

    #[test]
    fn a_pinned_entry_is_untrusted_once_the_files_change_and_trusted_again_on_revert() {
        let dir = workspace_with(&[(HOOKS_FILE, "a")]);
        let root = dunce::canonicalize(dir.path()).unwrap();
        let entries = pinned(&root);
        assert_eq!(state(&root, &entries), TrustState::Trusted);
        std::fs::write(root.join(HOOKS_FILE), "b").unwrap();
        assert_eq!(state(&root, &entries), TrustState::Changed);
        std::fs::write(root.join(HOOKS_FILE), "a").unwrap();
        assert_eq!(state(&root, &entries), TrustState::Trusted);
        std::fs::write(root.join(".builder.toml"), "").unwrap();
        assert_eq!(state(&root, &entries), TrustState::Changed);
    }

    #[test]
    fn a_workspace_that_is_not_listed_is_untrusted_and_entries_compare_canonically() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("repo")).unwrap();
        let root = dunce::canonicalize(base.path().join("repo")).unwrap();
        let aliased = TrustedWorkspace::Path(base.path().join("repo/../repo"));
        assert_eq!(state(&root, &[aliased]), TrustState::Trusted);
        let elsewhere = TrustedWorkspace::Path(base.path().join("other"));
        assert_eq!(state(&root, &[elsewhere]), TrustState::Untrusted);
        assert_eq!(state(&root, &[]), TrustState::Untrusted);
    }

    #[test]
    fn plain_and_pinned_entries_read_and_write_in_one_list() {
        let source = "trusted_workspaces = [\"/work/a\", { path = \"/work/b\", fingerprint = \"abc\" }]\ndefault_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n";
        let config: Config = toml::from_str(source).unwrap();
        assert_eq!(
            config.trusted_workspaces,
            [
                TrustedWorkspace::Path("/work/a".into()),
                TrustedWorkspace::Pinned {
                    path: "/work/b".into(),
                    fingerprint: "abc".into(),
                    files: BTreeMap::new(),
                },
            ]
        );
        let written = toml::to_string_pretty(&config).unwrap();
        let again: Config = toml::from_str(&written).unwrap();
        assert_eq!(again.trusted_workspaces, config.trusted_workspaces);
        assert!(written.contains("\"/work/a\""), "{written}");
    }

    #[test]
    fn a_malformed_entry_is_named_instead_of_matching_no_variant() {
        let base = "default_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n";
        for (entry, expected) in [
            ("{ path = \"/work/b\" }", "/work/b is missing `fingerprint`"),
            ("{ fingerprint = \"abc\" }", "needs a `path`"),
            (
                "{ path = \"/a\", fingerprint = \"x\", extra = 1 }",
                "unknown key `extra`",
            ),
        ] {
            let source = format!("trusted_workspaces = [{entry}]\n{base}");
            let error = toml::from_str::<Config>(&source).unwrap_err().to_string();
            assert!(error.contains(expected), "{expected} missing from: {error}");
            assert!(!error.contains("any variant"), "{error}");
        }
        let error = toml::from_str::<Config>(&format!("trusted_workspaces = [5]\n{base}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("path string"), "{error}");
    }

    #[test]
    fn granting_and_revoking_round_trip_through_the_config_file() {
        let home = tempfile::tempdir().unwrap();
        let workspace = workspace_with(&[(HOOKS_FILE, "a")]);
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let mut config = Config::default();
        config.save(home.path()).unwrap();
        let (_, mut baseline) = Config::load_with_baseline(home.path()).unwrap();

        let had = config
            .change_trust(
                home.path(),
                Some(&mut baseline),
                TrustChange::Grant(&gate(&root, &[])),
            )
            .unwrap()
            .0;
        assert!(!had);
        let saved = Config::load(home.path()).unwrap();
        assert_eq!(saved.trusted_workspaces, pinned(&root));
        assert_eq!(config.trusted_workspaces, pinned(&root));

        // Granting again replaces the entry, and a plain path for the same
        // workspace is replaced by the pinned one.
        std::fs::write(root.join(HOOKS_FILE), "b").unwrap();
        config
            .update(home.path(), Some(&mut baseline), |latest| {
                latest
                    .trusted_workspaces
                    .push(TrustedWorkspace::Path(root.clone()));
                Ok(())
            })
            .unwrap();
        assert!(
            config
                .change_trust(
                    home.path(),
                    Some(&mut baseline),
                    TrustChange::Grant(&gate(&root, &[]))
                )
                .unwrap()
                .0
        );
        let saved = Config::load(home.path()).unwrap();
        assert_eq!(saved.trusted_workspaces, pinned(&root));
        assert_eq!(state(&root, &saved.trusted_workspaces), TrustState::Trusted);

        assert!(
            config
                .change_trust(home.path(), Some(&mut baseline), TrustChange::Revoke(&root))
                .unwrap()
                .0
        );
        assert!(
            Config::load(home.path())
                .unwrap()
                .trusted_workspaces
                .is_empty()
        );
        assert!(
            !config
                .change_trust(home.path(), Some(&mut baseline), TrustChange::Revoke(&root))
                .unwrap()
                .0
        );
    }

    #[test]
    fn a_grant_pins_the_bytes_that_were_read_and_a_later_edit_is_untrusted_not_trusted() {
        let home = tempfile::tempdir().unwrap();
        let workspace = workspace_with(&[(HOOKS_FILE, "benign")]);
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let mut config = Config::default();
        let mut read = gate(&root, &[]);
        // The file is swapped after it was read and shown, before the grant.
        std::fs::write(root.join(HOOKS_FILE), "swapped").unwrap();
        config
            .change_trust(home.path(), None, TrustChange::Grant(&read))
            .unwrap();
        // This start keeps working from what was shown and trusted ...
        read.retrust(&config.trusted_workspaces);
        assert_eq!(read.state(), TrustState::Trusted);
        assert_eq!(read.honored(HOOKS_FILE), &Gated::Bytes(b"benign".to_vec()));
        // ... and the next start sees the swapped file as a change.
        assert_eq!(
            state(&root, &config.trusted_workspaces),
            TrustState::Changed
        );
    }

    #[test]
    fn a_gate_that_read_nothing_cannot_be_granted() {
        let home = tempfile::tempdir().unwrap();
        let workspace = workspace_with(&[(HOOKS_FILE, "a")]);
        let mut config = Config::default();
        let unread = Gate::unread(workspace.path()).unwrap();
        let error = config
            .change_trust(home.path(), None, TrustChange::Grant(&unread))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("nothing to trust"),
            "{error:#}"
        );
        assert!(config.trusted_workspaces.is_empty());
        assert!(unread.present().is_empty() && !unread.is_trusted());
        // Not even a plain path entry makes a gate that read nothing trusted.
        let mut unread = unread;
        unread.retrust(&[TrustedWorkspace::Path(unread.root().to_owned())]);
        assert!(!unread.is_trusted());
    }

    #[test]
    fn a_workspace_that_does_not_exist_has_no_gate() {
        let home = tempfile::tempdir().unwrap();
        let error = Gate::read(&home.path().join("missing"), &[]).unwrap_err();
        assert!(format!("{error:#}").contains("does not exist"), "{error:#}");
    }

    #[test]
    fn trust_for_a_deleted_workspace_can_be_removed() {
        let home = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let workspace = parent.path().join("repo");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join(".builder.toml"), "").unwrap();
        let root = dunce::canonicalize(&workspace).unwrap();
        let mut config = Config::default();
        config
            .change_trust(home.path(), None, TrustChange::Grant(&gate(&root, &[])))
            .unwrap();
        config
            .update(home.path(), None, |latest| {
                latest
                    .trusted_workspaces
                    .push(TrustedWorkspace::Path(workspace.clone()));
                Ok(())
            })
            .unwrap();
        std::fs::remove_dir_all(&workspace).unwrap();
        let had = config
            .change_trust(home.path(), None, TrustChange::Revoke(&workspace))
            .unwrap()
            .0;
        assert!(had);
        assert!(
            Config::load(home.path())
                .unwrap()
                .trusted_workspaces
                .is_empty()
        );
        // Re-creating the directory does not bring the trust back.
        std::fs::create_dir(&workspace).unwrap();
        assert_eq!(
            state(
                &dunce::canonicalize(&workspace).unwrap(),
                &config.trusted_workspaces
            ),
            TrustState::Untrusted
        );
    }

    #[test]
    fn the_notice_names_the_present_files_the_cause_and_builder_trust() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(gate(dir.path(), &[]).notice(), None);
        let dir = workspace_with(&[(MCP_FILE, "{}")]);
        let root = dunce::canonicalize(dir.path()).unwrap();
        let notice = gate(&root, &[]).notice().unwrap();
        assert!(
            notice.contains(MCP_FILE) && !notice.contains("hooks.toml"),
            "{notice}"
        );
        assert!(notice.contains("builder trust"), "{notice}");
        assert!(notice.contains("untrusted workspace"), "{notice}");
        assert!(!notice.contains('\n'));
        let stale = vec![TrustedWorkspace::Pinned {
            path: root.clone(),
            fingerprint: "old".into(),
            files: BTreeMap::new(),
        }];
        let changed = gate(&root, &stale).notice().unwrap();
        assert!(
            changed.contains("changed since you trusted it"),
            "{changed}"
        );
        let by_path = [TrustedWorkspace::Path(root.clone())];
        assert_eq!(gate(&root, &by_path).notice(), None);
    }

    #[test]
    fn the_notice_names_ignored_skills_even_without_a_gated_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        // A skills directory with nothing to load is not worth a notice.
        std::fs::create_dir_all(root.join(".agents/skills/empty")).unwrap();
        assert_eq!(gate(&root, &[]).notice(), None);

        let skill = root.join(".builder/skills/deploy");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: deploy\n---\n").unwrap();
        let untrusted = gate(&root, &[]);
        assert_eq!(untrusted.skill_dirs(), [".builder/skills"]);
        let notice = untrusted.notice().unwrap();
        assert!(
            notice.contains("Ignoring .builder/skills in this untrusted workspace")
                && notice.contains("builder trust")
                && !notice.contains(".agents"),
            "{notice}"
        );
        // The pin covers the gated files only, so it holds with a skill there.
        assert_eq!(gate(&root, &[untrusted.pin()]).notice(), None);
    }

    #[test]
    fn the_notices_command_quotes_the_path_so_a_copy_cannot_run_it() {
        let base = tempfile::tempdir().unwrap();
        for name in ["x$(touch pwned)", "it's `here` $HOME; rm -rf x", "a b"] {
            let dir = base.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join(".builder.toml"), "").unwrap();
            let root = dunce::canonicalize(&dir).unwrap();
            let notice = gate(&root, &[]).notice().unwrap();
            let quoted = format!("'{}'", root.display().to_string().replace('\'', "'\\''"));
            assert!(
                notice.contains(&format!("`builder trust {quoted}`")),
                "{notice}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_with_a_line_break_is_not_offered_as_a_command() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("a\nb");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(".builder.toml"), "").unwrap();
        let notice = gate(&dir, &[]).notice().unwrap();
        assert!(
            !notice.contains('\n') && !notice.contains("a\nb"),
            "{notice}"
        );
        assert!(notice.contains("from inside that directory"), "{notice}");
    }

    #[test]
    fn the_notice_covers_the_project_settings_files_too() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".builder")).unwrap();
        for file in PROJECT_FILES {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        let notice = gate(dir.path(), &[]).notice().unwrap();
        for file in PROJECT_FILES {
            assert!(notice.contains(file), "{file} missing from: {notice}");
        }
        assert!(
            !notice.contains("mcp.json") && !notice.contains("hooks.toml"),
            "{notice}"
        );
    }
    #[test]
    fn a_pin_in_the_old_format_still_verifies_and_says_only_that_something_changed() {
        let dir = workspace_with(&[(".builder.toml", "system_prompt = \"first\"\n")]);
        let root = dunce::canonicalize(dir.path()).unwrap();
        // `{ path, fingerprint }` as written before per-file digests existed.
        let source = format!(
            "trusted_workspaces = [{{ path = {:?}, fingerprint = {:?} }}]\ndefault_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n",
            root.display().to_string(),
            fingerprint(&root)
        );
        let config: Config = toml::from_str(&source).unwrap();
        assert_eq!(
            state(&root, &config.trusted_workspaces),
            TrustState::Trusted
        );
        std::fs::write(root.join(".builder.toml"), "system_prompt = \"second\"\n").unwrap();
        let changed = gate(&root, &config.trusted_workspaces);
        assert_eq!(changed.state(), TrustState::Changed);
        assert_eq!(changed.changes(), None);
    }

    #[test]
    fn a_pin_records_each_file_so_a_changed_workspace_says_which() {
        let dir = workspace_with(&[
            (".builder.toml", "system_prompt = \"first\"\n"),
            (HOOKS_FILE, "x = 1\n"),
            (MCP_FILE, "{}"),
        ]);
        let root = dunce::canonicalize(dir.path()).unwrap();
        let pin = gate(&root, &[]).pin();
        let written = toml::to_string(&Config {
            trusted_workspaces: vec![pin.clone()],
            ..Config::default()
        })
        .unwrap();
        let reread: Config = toml::from_str(&written).unwrap();
        assert_eq!(reread.trusted_workspaces, std::slice::from_ref(&pin));
        let pins = [pin];
        assert_eq!(state(&root, &pins), TrustState::Trusted);
        std::fs::write(root.join(".builder.toml"), "system_prompt = \"second\"\n").unwrap();
        std::fs::remove_file(root.join(MCP_FILE)).unwrap();
        std::fs::write(root.join(".builder/config.toml"), "").unwrap();
        let changed = gate(&root, &pins);
        assert_eq!(changed.state(), TrustState::Changed);
        assert_eq!(
            changed.changes().unwrap(),
            [
                ".builder/mcp.json (removed)",
                ".builder.toml (edited)",
                ".builder/config.toml (added)",
            ]
        );
    }
}
