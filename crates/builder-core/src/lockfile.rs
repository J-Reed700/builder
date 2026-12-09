//! Advisory lock files shared by the store and the config writer.
use std::{fs::OpenOptions, io::Error};

/// Whether a nonblocking lock attempt failed only because another process
/// holds the lock. Unix reports `WouldBlock`; Windows reports
/// `ERROR_LOCK_VIOLATION`, which `fs2` exposes as the contended error.
pub(crate) fn lock_contended(error: &Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// Options for a lock file only its owner may read or write. The file is never
/// removed: the lock lives on the open descriptor, not on the file's existence.
pub(crate) fn private_lock_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}
