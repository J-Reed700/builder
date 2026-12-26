//! Streaming UTF-8/binary-checked regular file reader backed by `crate::safe_io`.

use crate::safe_io;
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::memory::DigestHasher;
use std::{
    io::{BufRead, BufReader, Cursor, Read},
    path::Path,
};

/// Cap initial upfront capacity when reading a file into memory so a huge or
/// sparse file never triggers an unbounded upfront allocation.
const INITIAL_READ_CAPACITY_CAP: usize = 1024 * 1024;
/// Maximum bytes buffered for a single physical line in [`OpenedTextFile::next_line`].
/// Larger than `MAX_READ_OUTPUT` so normal and moderately long lines are kept
/// intact while a 500 MiB minified line cannot OOM the process.
pub(super) const MAX_LINE_BYTES: usize = 256 * 1024;

/// One line yielded by [`OpenedTextFile::next_line`].
pub(super) struct ReadLine {
    pub(super) text: String,
    /// True when the physical line exceeded [`MAX_LINE_BYTES`] and its tail was
    /// streamed through validation and hashing without being buffered in RAM.
    pub(super) truncated: bool,
}

/// Incremental UTF-8 validator across arbitrary `BufReader` chunk boundaries.
#[derive(Default)]
struct Utf8StreamValidator {
    carry: [u8; 4],
    carry_len: usize,
}

impl Utf8StreamValidator {
    fn push(&mut self, mut bytes: &[u8]) -> Result<()> {
        if self.carry_len > 0 {
            while !bytes.is_empty() && self.carry_len < 4 {
                self.carry[self.carry_len] = bytes[0];
                self.carry_len += 1;
                bytes = &bytes[1..];
                match std::str::from_utf8(&self.carry[..self.carry_len]) {
                    Ok(_) => {
                        self.carry_len = 0;
                        break;
                    }
                    Err(error) if error.error_len().is_some() => {
                        bail!("Cannot read file as UTF-8");
                    }
                    Err(_) => {}
                }
            }
            if self.carry_len == 4 {
                bail!("Cannot read file as UTF-8");
            }
            if bytes.is_empty() {
                return Ok(());
            }
        }
        match std::str::from_utf8(bytes) {
            Ok(_) => Ok(()),
            Err(error) if error.error_len().is_some() => {
                bail!("Cannot read file as UTF-8");
            }
            Err(error) => {
                let tail = &bytes[error.valid_up_to()..];
                self.carry[..tail.len()].copy_from_slice(tail);
                self.carry_len = tail.len();
                Ok(())
            }
        }
    }

    fn finish(&self) -> Result<()> {
        ensure!(self.carry_len == 0, "Cannot read file as UTF-8");
        Ok(())
    }
}

/// Regular text file opened once, sniffed for images/binary bytes, and ready
/// for streaming line-by-line or chunked reads without holding the whole file
/// in memory.
pub(super) struct OpenedTextFile {
    reader: BufReader<std::io::Chain<Cursor<Vec<u8>>, std::fs::File>>,
    snapshot_len: u64,
    max_bytes: Option<u64>,
}

impl OpenedTextFile {
    pub(super) fn snapshot_len(&self) -> u64 {
        self.snapshot_len
    }

    pub(super) fn open(path: &Path, max_bytes: Option<u64>) -> Result<Self> {
        let size_err = max_bytes
            .map(|limit| {
                format!("Existing file exceeds {limit} bytes; refusing an unbounded read or backup")
            })
            .unwrap_or_default();
        let (mut file, meta) = safe_io::open_regular_file_no_follow(path, max_bytes, &size_err)?;
        let length = meta.len();
        let head =
            builder_core::domain::image::sniff(&mut file).context("Cannot open source file")?;
        if let Some(media_type) = builder_core::domain::image::media_type(&head) {
            let kind = media_type.trim_start_matches("image/").to_ascii_uppercase();
            anyhow::bail!(
                "This file is a {kind} image (a PNG, JPEG, GIF or WebP image), which cannot be read as text. The user can attach it to their message so you can see it."
            );
        }
        // Reject binary data (NUL bytes or invalid UTF-8) from the opening
        // bytes before streaming the rest. An incomplete trailing multi-byte
        // UTF-8 sequence at the end of `head` is not an error.
        if head.contains(&0)
            || matches!(std::str::from_utf8(&head), Err(error) if error.error_len().is_some())
        {
            bail!("Cannot read file as UTF-8: it is not text");
        }
        let snapshot_len = length.max(head.len() as u64);
        let reader = BufReader::new(Cursor::new(head).chain(file));
        Ok(Self {
            reader,
            snapshot_len,
            max_bytes,
        })
    }

    /// Read the next line with bounded per-line memory ([`MAX_LINE_BYTES`]),
    /// feeding ALL raw bytes (even past the per-line buffer cap) into `hasher`,
    /// rejecting NUL bytes and invalid UTF-8 across the full line, and stopping
    /// cleanly at a line boundary once `snapshot_len` bytes of a growing file
    /// have been read.
    pub(super) fn next_line(
        &mut self,
        raw: &mut Vec<u8>,
        bytes_read: &mut u64,
        mut hasher: Option<&mut DigestHasher>,
    ) -> Result<Option<ReadLine>> {
        if self.max_bytes.is_none() && *bytes_read >= self.snapshot_len {
            return Ok(None);
        }
        raw.clear();
        let mut line_bytes = 0usize;
        let mut truncated = false;
        let mut utf8 = Utf8StreamValidator::default();
        loop {
            let available = match self.reader.fill_buf() {
                Ok(buf) => buf,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            if available.is_empty() {
                break;
            }
            let (take, found_newline) = match available.iter().position(|&b| b == b'\n') {
                Some(pos) => (pos + 1, true),
                None => (available.len(), false),
            };
            let chunk = &available[..take];
            if chunk.contains(&0) {
                bail!("Cannot read file as UTF-8: it is not text");
            }
            utf8.push(chunk)?;
            *bytes_read += take as u64;
            if let Some(limit) = self.max_bytes {
                ensure!(
                    *bytes_read <= limit,
                    "Existing file exceeds {} bytes; refusing an unbounded read or backup",
                    limit
                );
            }
            if let Some(hasher) = hasher.as_deref_mut() {
                hasher.update(chunk);
            }
            if raw.len() < MAX_LINE_BYTES {
                let room = MAX_LINE_BYTES - raw.len();
                let copy = room.min(take);
                raw.extend_from_slice(&chunk[..copy]);
                if copy < take {
                    truncated = true;
                }
            } else {
                truncated = true;
            }
            line_bytes += take;
            self.reader.consume(take);
            if found_newline {
                break;
            }
        }
        if line_bytes == 0 {
            return Ok(None);
        }
        utf8.finish()?;
        if truncated {
            // Trim any trailing incomplete multi-byte UTF-8 character at the cap boundary.
            if let Err(error) = std::str::from_utf8(raw) {
                ensure!(error.error_len().is_none(), "Cannot read file as UTF-8");
                raw.truncate(error.valid_up_to());
            }
        }
        let text = std::str::from_utf8(raw).context("Cannot read file as UTF-8")?;
        let line = text
            .strip_suffix('\n')
            .unwrap_or(text)
            .strip_suffix('\r')
            .unwrap_or_else(|| text.strip_suffix('\n').unwrap_or(text));
        Ok(Some(ReadLine {
            text: line.to_owned(),
            truncated,
        }))
    }

    /// Read the whole file into a `String` in chunks with NUL-byte checks,
    /// capped upfront capacity, `EINTR` retries, and safe UTF-8 boundary
    /// completion if a growing file reaches `snapshot_len` mid-character.
    pub(super) fn read_all(mut self) -> Result<String> {
        let initial = usize::try_from(self.snapshot_len)
            .unwrap_or(INITIAL_READ_CAPACITY_CAP)
            .min(INITIAL_READ_CAPACITY_CAP);
        let mut bytes = Vec::with_capacity(initial);
        let mut buf = [0u8; 64 * 1024];
        let limit = self.max_bytes.unwrap_or(self.snapshot_len);
        let mut read_total: u64 = 0;
        while read_total < limit || self.max_bytes.is_some() {
            let to_read = if self.max_bytes.is_some() {
                buf.len()
            } else {
                usize::try_from((limit - read_total).min(buf.len() as u64)).unwrap_or(buf.len())
            };
            if to_read == 0 {
                break;
            }
            let n = safe_io::read_retry_eintr(&mut self.reader, &mut buf[..to_read])?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            if chunk.contains(&0) {
                bail!("Cannot read file as UTF-8: it is not text");
            }
            read_total += n as u64;
            if let Some(max) = self.max_bytes {
                ensure!(
                    read_total <= max,
                    "Existing file exceeds {} bytes; refusing an unbounded read or backup",
                    max
                );
            }
            bytes.extend_from_slice(chunk);
        }
        // If `snapshot_len` landed inside a multi-byte UTF-8 character of a
        // concurrently growing file, read the remaining 1–3 continuation bytes.
        for _ in 0..3 {
            match std::str::from_utf8(&bytes) {
                Ok(_) => break,
                Err(error) if error.error_len().is_none() => {
                    let mut one = [0u8; 1];
                    if safe_io::read_retry_eintr(&mut self.reader, &mut one)? == 0 {
                        break;
                    }
                    if one[0] == 0 {
                        bail!("Cannot read file as UTF-8: it is not text");
                    }
                    bytes.push(one[0]);
                }
                Err(_) => break,
            }
        }
        String::from_utf8(bytes).context("Cannot read file as UTF-8")
    }
}
