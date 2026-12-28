//! Bounded, symlink-safe reading of workspace gated files and skill discovery.

use anyhow::Result;
use std::io::{ErrorKind, Read};
use std::path::Path;

/// The most of one gated file that is read. A larger file is refused, not
/// truncated: the part that was not read could say anything.
pub(super) const MAX_GATED_BYTES: u64 = 1024 * 1024;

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
    pub(super) fn code(self) -> u8 {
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
    pub(super) fn is_present(&self) -> bool {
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
pub(super) fn read_gated(root: &Path, relative: &str) -> Gated {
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
pub(super) fn read_gated(root: &Path, relative: &str) -> Gated {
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

/// Whether `dir` has a directory with a `SKILL.md` in it.
pub(super) fn holds_a_skill(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().join("SKILL.md").is_file())
    })
}
