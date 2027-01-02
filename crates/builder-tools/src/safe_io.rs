//! Shared symlink-safe, bounded regular-file opening and reading.
//!
//! Unifies the TOCTOU-resistant file-reading invariants used across skills,
//! hooks, MCP configuration, and workspace reads/edits:
//! - Inspects paths with `symlink_metadata` before opening (so a named pipe
//!   never blocks in `open()` and symlinks are rejected upfront).
//! - Opens files with `O_NOFOLLOW` on Unix (zero `unsafe`, via `OpenOptionsExt`).
//! - Verifies `file.metadata()` matches the pre-open `symlink_metadata`
//!   (`dev`/`ino` on Unix; length and modification time elsewhere) so a file
//!   swapped in after verification is refused.
//! - Applies byte ceilings to both metadata and streaming reads (with `EINTR`
//!   retries) so concurrently growing files cannot trigger unbounded memory use.

use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{File, Metadata, OpenOptions},
    io::{self, Read},
    path::Path,
};

/// Upper bound on upfront `Vec` capacity allocated before reading a file so a
/// large or sparse file never causes an oversized upfront allocation.
const INITIAL_CAPACITY_CAP: usize = 1024 * 1024;

/// Whether two metadata snapshots describe the same file: device and inode on
/// Unix. Elsewhere `std` offers no stable file identity, so length and
/// modification time stand in; that is weaker (a same-sized, same-timestamp
/// replacement is not noticed) but still catches an ordinary swap.
pub(crate) fn same_file(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len() && a.modified().ok() == b.modified().ok()
    }
}

/// Open `path` for reading without following a final-component symlink on Unix.
pub(crate) fn open_no_follow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    options.open(path)
}

/// Whether `err` is the kernel's refusal to follow a symlink under `O_NOFOLLOW`.
pub(crate) fn is_symlink_open_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

/// Call `reader.read(buf)`, retrying on [`io::ErrorKind::Interrupted`] (`EINTR`).
pub(crate) fn read_retry_eintr(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Refuse what is not a regular file, saying so when it is a directory.
pub(crate) fn ensure_regular(meta: &Metadata) -> Result<()> {
    ensure!(!meta.is_dir(), "Is a directory, not a file");
    ensure!(meta.is_file(), "Not a regular file");
    Ok(())
}

/// Open `path` with `O_NOFOLLOW` and verify the opened handle still refers to
/// the exact regular file described by `validated`, within optional `max_bytes`.
pub(crate) fn open_validated_file(
    path: &Path,
    validated: &Metadata,
    max_bytes: Option<u64>,
    changed_err: &str,
    size_err: &str,
) -> Result<(File, Metadata)> {
    let file = match open_no_follow(path) {
        Ok(file) => file,
        Err(err) if is_symlink_open_error(&err) => bail!("{changed_err}"),
        Err(err) => return Err(err.into()),
    };
    let opened = file.metadata()?;
    ensure!(same_file(validated, &opened), "{changed_err}");
    ensure_regular(&opened)?;
    if let Some(limit) = max_bytes {
        ensure!(opened.len() <= limit, "{size_err}");
    }
    Ok((file, opened))
}

/// Open an existing regular, non-symlink file with pre-open `symlink_metadata`
/// check (so a named pipe never blocks on `open()`), `O_NOFOLLOW`, `same_file`
/// verification, and optional `max_bytes` enforcement.
pub(crate) fn open_regular_file_no_follow(
    path: &Path,
    max_bytes: Option<u64>,
    size_err: &str,
) -> Result<(File, Metadata)> {
    let link_meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            bail!("File not found: {}", path.display())
        }
        Err(err) => return Err(err).context("Cannot open source file"),
    };
    ensure_regular(&link_meta)?;
    if let Some(limit) = max_bytes {
        ensure!(link_meta.len() <= limit, "{size_err}");
    }
    let file = match open_no_follow(path) {
        Ok(file) => file,
        Err(err) if is_symlink_open_error(&err) => bail!("Not a regular file"),
        Err(err) => return Err(err).context("Cannot open source file"),
    };
    let opened = file.metadata()?;
    ensure!(
        opened.is_file() && same_file(&link_meta, &opened),
        "Not a regular file"
    );
    if let Some(limit) = max_bytes {
        ensure!(opened.len() <= limit, "{size_err}");
    }
    Ok((file, opened))
}

/// Read at most `max_bytes` bytes from `file`, retrying on `EINTR` and refusing
/// the file if a concurrent write pushes it past `max_bytes`.
pub(crate) fn read_bounded_bytes(
    mut file: File,
    opened_len: u64,
    max_bytes: u64,
    size_err: &str,
) -> Result<Vec<u8>> {
    let cap = usize::try_from(opened_len.min(max_bytes))
        .unwrap_or(INITIAL_CAPACITY_CAP)
        .min(INITIAL_CAPACITY_CAP);
    let mut buf = Vec::with_capacity(cap);
    let mut chunk = [0u8; 8192];
    loop {
        let remaining = (max_bytes + 1).saturating_sub(buf.len() as u64);
        if remaining == 0 {
            bail!("{size_err}");
        }
        let to_read = usize::try_from(remaining.min(chunk.len() as u64)).unwrap_or(chunk.len());
        let n = read_retry_eintr(&mut file, &mut chunk[..to_read])?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        ensure!(buf.len() as u64 <= max_bytes, "{size_err}");
    }
    Ok(buf)
}

/// Read at most `max_bytes` of UTF-8 from `path`, which `validated` (from
/// `symlink_metadata`) vouched for. Refuses swapped files/symlinks and
/// enforces `max_bytes` on both the opened metadata and the streamed bytes.
pub(crate) fn read_validated_utf8(
    path: &Path,
    validated: &Metadata,
    max_bytes: u64,
) -> Result<String> {
    let changed_err = format!("File changed after it was verified: {}", path.display());
    let size_err = format!(
        "File exceeds {max_bytes}-byte size limit: {}",
        path.display()
    );
    let (file, opened) =
        open_validated_file(path, validated, Some(max_bytes), &changed_err, &size_err)?;
    let bytes = read_bounded_bytes(file, opened.len(), max_bytes, &size_err)?;
    String::from_utf8(bytes).with_context(|| format!("File is not valid UTF-8: {}", path.display()))
}

/// Inspect `path` without following symlinks and, if it exists, verify it is a
/// regular file within `max_bytes`, open with `O_NOFOLLOW` + `same_file`, and
/// read bounded bytes. Returns `Ok(None)` when `path` does not exist.
pub(crate) fn read_optional_regular_bytes(
    path: &Path,
    max_bytes: u64,
    symlink_err: &str,
    not_regular_err: &str,
    changed_err: &str,
    size_err: &str,
) -> Result<Option<Vec<u8>>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(!meta.file_type().is_symlink(), "{symlink_err}");
    ensure!(meta.is_file(), "{not_regular_err}");
    ensure!(meta.len() <= max_bytes, "{size_err}");

    let (file, opened) = open_validated_file(path, &meta, Some(max_bytes), changed_err, size_err)?;
    let bytes = read_bounded_bytes(file, opened.len(), max_bytes, size_err)?;
    Ok(Some(bytes))
}

/// Same as [`read_optional_regular_bytes`], decoding the bounded bytes as UTF-8.
pub(crate) fn read_optional_regular_utf8(
    path: &Path,
    max_bytes: u64,
    symlink_err: &str,
    not_regular_err: &str,
    changed_err: &str,
    size_err: &str,
) -> Result<Option<String>> {
    let Some(bytes) = read_optional_regular_bytes(
        path,
        max_bytes,
        symlink_err,
        not_regular_err,
        changed_err,
        size_err,
    )?
    else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes)
        .with_context(|| format!("Failed to read {}: invalid UTF-8", path.display()))?;
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FlakyEintrReader<'a> {
        data: &'a [u8],
        pos: usize,
        interrupts_left: usize,
    }

    impl Read for FlakyEintrReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.interrupts_left > 0 {
                self.interrupts_left -= 1;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"));
            }
            let remaining = &self.data[self.pos..];
            let n = remaining.len().min(buf.len());
            buf[..n].copy_from_slice(&remaining[..n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn read_retry_eintr_retries_until_bytes_arrive() {
        let mut reader = FlakyEintrReader {
            data: b"hello",
            pos: 0,
            interrupts_left: 3,
        };
        let mut out = [0u8; 8];
        let n = read_retry_eintr(&mut reader, &mut out).unwrap();
        assert_eq!(&out[..n], b"hello");
    }

    #[test]
    fn optional_regular_readers_handle_missing_size_directory_and_utf8() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_optional_regular_bytes(
                &dir.path().join("missing"),
                16,
                "symlink",
                "not regular",
                "changed",
                "too big",
            )
            .unwrap(),
            None
        );

        let file = dir.path().join("ok.txt");
        std::fs::write(&file, "hello").unwrap();
        assert_eq!(
            read_optional_regular_utf8(&file, 5, "symlink", "not regular", "changed", "too big")
                .unwrap()
                .as_deref(),
            Some("hello")
        );
        let err =
            read_optional_regular_utf8(&file, 4, "symlink", "not regular", "changed", "too big")
                .unwrap_err();
        assert!(err.to_string().contains("too big"), "{err}");

        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let err =
            read_optional_regular_bytes(&sub, 16, "symlink", "not regular", "changed", "too big")
                .unwrap_err();
        assert!(err.to_string().contains("not regular"), "{err}");

        let bad_utf8 = dir.path().join("bad.bin");
        std::fs::write(&bad_utf8, [0xff, 0xfe]).unwrap();
        assert!(
            read_optional_regular_utf8(
                &bad_utf8,
                16,
                "symlink",
                "not regular",
                "changed",
                "too big"
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_swap_after_validation_are_rejected_with_no_follow() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "original").unwrap();
        let validated = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            read_validated_utf8(&path, &validated, 1024).unwrap(),
            "original"
        );

        let target = dir.path().join("target.txt");
        std::fs::write(&target, "secret").unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        let err = read_validated_utf8(&path, &validated, 1024).unwrap_err();
        assert!(err.to_string().contains("changed after"), "{err}");

        let err = read_optional_regular_bytes(
            &path,
            1024,
            "symlink rejected",
            "not regular",
            "changed",
            "big",
        )
        .unwrap_err();
        assert!(err.to_string().contains("symlink rejected"), "{err}");
    }
}
