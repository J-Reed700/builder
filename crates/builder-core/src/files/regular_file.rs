//! Opening a file known only by its name, without letting what it turns out to
//! be decide what happens to the caller. This is the one opener: the workspace
//! trust gate and the remote file browser both read files they did not choose
//! through it, and each keeps its own policy on top (the browser refuses a
//! file with other hard links; the gate decides for itself).
//!
//! A named pipe blocks `open` until something writes to it, a device can
//! block or never end, and a symlink can lead anywhere. [`open_in`] opens a
//! name inside a directory handle with `O_NOFOLLOW | O_NONBLOCK`, so it never
//! blocks and never follows a link in the last component; [`confirm`] checks
//! the opened handle (`fstat`) is a regular file before anything reads it.
//! [`open`] is the path form: it asks `symlink_metadata` first, then opens the
//! name in its parent directory the same way.
//!
//! Without `O_NOFOLLOW` and `O_NONBLOCK` (not unix) the `symlink_metadata`
//! check is all there is, so a path swapped for a pipe between the check and
//! the open is not caught there.

use std::{
    fs::{File, Metadata},
    io,
    path::Path,
};

fn not_regular(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("'{}' is not a regular file", path.display()),
    )
}

/// Open `name` inside the directory `dir` for reading, without following a
/// link and without blocking on a pipe. The handle is not yet known to be a
/// regular file: pass it to [`confirm`].
#[cfg(unix)]
pub fn open_in(
    dir: &impl std::os::fd::AsFd,
    name: &(impl nix::NixPath + ?Sized),
) -> nix::Result<File> {
    use nix::{
        fcntl::{OFlag, openat},
        sys::stat::Mode,
    };
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    openat(dir, name, flags, Mode::empty()).map(File::from)
}

/// The metadata of `file` as the handle reports it, if it is a regular file.
///
/// # Errors
/// `InvalidInput` for a pipe, a socket, a device or a directory.
pub fn confirm(file: File, path: &Path) -> io::Result<(File, Metadata)> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(not_regular(path));
    }
    Ok((file, metadata))
}

/// Open `path` for reading if, and only if, it is a regular file and not a
/// symbolic link. Returns the handle and its metadata as the handle reports it.
///
/// # Errors
/// `InvalidInput` for anything that is not a regular file (a pipe, a socket, a
/// device, a directory, a link), and whatever the system reports otherwise.
pub fn open(path: &Path) -> io::Result<(File, Metadata)> {
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(not_regular(path));
    }
    #[cfg(unix)]
    let file = {
        use nix::fcntl::{OFlag, open as open_dir};
        use nix::sys::stat::Mode;
        let (Some(parent), Some(name)) = (
            path.parent().map(|p| {
                if p.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    p
                }
            }),
            path.file_name(),
        ) else {
            return Err(not_regular(path));
        };
        let dir = open_dir(
            parent,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        open_in(&dir, name)?
    };
    #[cfg(not(unix))]
    let file = File::open(path)?;
    confirm(file, path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn mkfifo(path: &Path) {
        nix::unistd::mkfifo(path, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
    }

    #[test]
    fn a_pipe_is_refused_at_once_and_a_regular_file_opens() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        mkfifo(&pipe);
        let started = Instant::now();
        let error = open(&pipe).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(started.elapsed() < Duration::from_secs(2));
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "hi").unwrap();
        assert_eq!(open(&file).unwrap().1.len(), 2);
    }

    #[test]
    fn a_link_and_a_directory_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "hi").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(open(&link).is_err());
        assert!(open(dir.path()).is_err());
    }

    #[test]
    fn a_name_swapped_for_a_pipe_after_the_check_still_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let handle = File::open(dir.path()).unwrap();
        mkfifo(&dir.path().join("p"));
        let started = Instant::now();
        let file = open_in(&handle, "p").unwrap();
        assert!(confirm(file, Path::new("p")).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
