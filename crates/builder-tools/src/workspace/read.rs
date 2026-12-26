//! Reading and searching: whole files and bounded ranges, the file walk, and
//! the side-effect-free inspection entry.

use super::{MAX_OUTPUT, SPILL_THRESHOLD_BYTES, Workspace, maybe_spill, truncate};
use crate::{Action, security::redact};
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::memory::DigestHasher;
use builder_core::text::{ELLIPSIS, clip_marked};
use globset::Glob;
use ignore::WalkBuilder;
use regex::RegexBuilder;
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Cursor, Read},
    path::{Path, PathBuf},
};

const WHOLE_FILE_LINES: usize = 200;
const MAX_READ_LINES: usize = 500;
const MAX_READ_OUTPUT: usize = 12 * 1024;
const MAX_SEARCH_OUTPUT: usize = 8 * 1024;
const MAX_SEARCH_MATCHES: usize = 30;
const MAX_SEARCH_SPILL_MATCHES: usize = 500;
const MAX_SEARCH_CONTEXT_LINES: usize = 10;
/// Opens the answer of a search that went through files and found nothing.
pub(crate) const NO_MATCHES: &str = "No matches for ";
/// Opens the answer of a search or listing whose glob named no file.
pub(crate) const NO_FILES: &str = "No files matched glob ";
/// Most entries looked at to say whether a glob that named no file names an
/// ignored one.
const MAX_IGNORED_WALK: usize = 10_000;
/// Room kept for range notes after the numbered lines.
const READ_NOTE_RESERVE: usize = 640;
const OUTLINE_ENTRIES: usize = 80;
const OUTLINE_BYTES: usize = 3 * 1024;
/// Upper bound for building an AST/declaration outline on whole-file reads;
/// larger files still stream their opening lines without loading into RAM.
const MAX_OUTLINE_BYTES: u64 = 8 * 1024 * 1024;
/// Cap initial upfront capacity when reading a file into memory so a huge or
/// sparse file never triggers an unbounded upfront allocation.
const INITIAL_READ_CAPACITY_CAP: usize = 1024 * 1024;
/// Maximum bytes buffered for a single physical line in [`OpenedTextFile::next_line`].
/// Larger than [`MAX_READ_OUTPUT`] so normal and moderately long lines are kept
/// intact while a 500 MiB minified line cannot OOM the process.
const MAX_LINE_BYTES: usize = 256 * 1024;

/// Compile the optional regex matcher for `search_files`; plain case-sensitive
/// queries use direct substring matching instead of a regex engine.
fn build_search_matcher(
    query: &str,
    is_regex: bool,
    case_insensitive: bool,
) -> Result<Option<regex::Regex>> {
    if is_regex {
        Ok(Some(
            RegexBuilder::new(query)
                .case_insensitive(case_insensitive)
                .size_limit(1 << 20)
                .build()
                .context("Invalid search regex. Put \\ before ( ) [ ] { } . * + ? | ^ $ to match them as text, or leave out regex to search for the exact text")?,
        ))
    } else if case_insensitive {
        Ok(Some(
            RegexBuilder::new(&regex::escape(query))
                .case_insensitive(true)
                .size_limit(1 << 20)
                .build()
                .context("Invalid search query")?,
        ))
    } else {
        Ok(None)
    }
}

/// The pattern a literal `query` that was found nowhere was probably meant as,
/// when it is written like one: an escape such as `\.` or `\b`, `.*`, or words
/// joined by `|`. `\|` is grep's spelling of `|`. A pattern that matches an
/// empty line would match every line, so it is not one to try.
fn pattern_meant(query: &str, case_insensitive: bool) -> Option<regex::Regex> {
    const SIGNS: [&str; 15] = [
        ".*", ".+", r"\.", r"\(", r"\)", r"\[", r"\]", r"\{", r"\}", r"\|", r"\b", r"\s", r"\w",
        r"\d", r"\S",
    ];
    let chars: Vec<char> = query.chars().collect();
    let joined = chars.windows(3).any(|around| {
        let beside = |c: char| !c.is_whitespace() && c != '|';
        around[1] == '|' && beside(around[0]) && beside(around[2])
    });
    if !joined && !SIGNS.iter().any(|sign| query.contains(sign)) {
        return None;
    }
    build_search_matcher(&query.replace(r"\|", "|"), true, case_insensitive)
        .ok()
        .flatten()
        .filter(|pattern| !pattern.is_match(""))
}

/// What one pass over the files found.
struct SearchPass {
    output: String,
    matches: usize,
    files: usize,
}

/// One line yielded by [`OpenedTextFile::next_line`].
struct ReadLine {
    text: String,
    /// True when the physical line exceeded [`MAX_LINE_BYTES`] and its tail was
    /// streamed through validation and hashing without being buffered in RAM.
    truncated: bool,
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
struct OpenedTextFile {
    reader: BufReader<std::io::Chain<Cursor<Vec<u8>>, std::fs::File>>,
    snapshot_len: u64,
    max_bytes: Option<u64>,
}

impl OpenedTextFile {
    fn open(path: &Path, max_bytes: Option<u64>) -> Result<Self> {
        // Checked before opening as well as after: opening a named pipe for
        // reading blocks until something writes to it.
        ensure!(path.is_file(), "Not a regular file");
        let mut file = std::fs::File::open(path).context("Cannot open source file")?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "Not a regular file");
        let length = meta.len();
        if let Some(limit) = max_bytes {
            ensure!(
                length <= limit,
                "Existing file exceeds {} bytes; refusing an unbounded read or backup",
                limit
            );
        }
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
    fn next_line(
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
    /// capped upfront capacity, and safe UTF-8 boundary completion if a
    /// growing file reaches `snapshot_len` mid-character.
    fn read_all(mut self) -> Result<String> {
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
            let n = self.reader.read(&mut buf[..to_read])?;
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
                    if self.reader.read(&mut one)? == 0 {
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

impl Workspace {
    pub fn source_hash(&self, path: &str) -> Result<String> {
        let mut file = OpenedTextFile::open(&self.resolve(path)?, None)?;
        let mut hasher = DigestHasher::new();
        let mut raw = Vec::new();
        let mut bytes_read = 0u64;
        while file
            .next_line(&mut raw, &mut bytes_read, Some(&mut hasher))?
            .is_some()
        {}
        Ok(hasher.finish())
    }

    /// The files a model means by `glob`, matched against paths relative to the
    /// workspace: a folder is every file under it, a literal file inside the
    /// workspace is escaped so bracketed names like `src/[id]/b.txt` match,
    /// and an absolute path inside the workspace or one starting `./` is
    /// turned into the relative path it stands for. Paths outside the
    /// workspace (such as `/` or `../other`) are never probed or widened.
    fn selection(&self, glob: &str) -> String {
        let path = Path::new(glob);
        let owned_relative;
        let relative = if path.is_absolute() {
            let stripped = match path.strip_prefix(&self.root) {
                Ok(rel) => Some(rel.to_path_buf()),
                Err(_) => super::paths::canonicalize_existing_prefix(path)
                    .strip_prefix(&self.root)
                    .ok()
                    .map(Path::to_path_buf),
            };
            let Some(rel) = stripped else {
                return glob.to_owned();
            };
            if rel.as_os_str().is_empty() {
                return "**".to_owned();
            }
            let Some(text) = rel.to_str() else {
                return glob.to_owned();
            };
            owned_relative = if cfg!(windows) {
                text.replace('\\', "/")
            } else {
                text.to_owned()
            };
            owned_relative.as_str()
        } else if cfg!(windows) {
            owned_relative = glob.replace('\\', "/");
            owned_relative.as_str()
        } else {
            glob
        };
        let mut relative = relative;
        let mut had_dot_prefix = false;
        while let Some(rest) = relative.strip_prefix("./") {
            relative = rest;
            had_dot_prefix = true;
        }
        let trimmed = relative.trim_end_matches('/');
        if trimmed == "." || (trimmed.is_empty() && had_dot_prefix) {
            return "**".to_owned();
        }
        let safe_to_stat = !trimmed.is_empty()
            && !Path::new(trimmed).components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            });
        if safe_to_stat {
            let candidate = self.root.join(trimmed);
            if let Ok(meta) = std::fs::symlink_metadata(&candidate)
                && !meta.file_type().is_symlink()
            {
                if meta.is_dir() {
                    return format!("{}/**", globset::escape(trimmed));
                }
                if !relative.ends_with('/') && meta.is_file() {
                    return globset::escape(trimmed);
                }
            }
        }
        relative.to_owned()
    }

    /// Stream non-ignored, non-protected regular files in deterministic path
    /// order without eagerly collecting the whole tree into memory.
    fn walk_files(&self, glob: Option<&str>) -> Result<impl Iterator<Item = PathBuf> + '_> {
        let matcher = glob
            .map(|s| Glob::new(&self.selection(s)).map(|g| g.compile_matcher()))
            .transpose()?;
        let walker = WalkBuilder::new(&self.root)
            .hidden(true)
            .require_git(false)
            .follow_links(false)
            .sort_by_file_path(|a, b| a.cmp(b))
            .build();
        Ok(walker.filter_map(move |entry| {
            let entry = entry.ok()?;
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                return None;
            }
            let relative = entry.path().strip_prefix(&self.root).ok()?;
            if self.is_protected(relative) {
                return None;
            }
            if matcher.as_ref().is_none_or(|m| m.is_match(relative)) {
                Some(relative.to_path_buf())
            } else {
                None
            }
        }))
    }

    pub(crate) fn files(&self, glob: Option<&str>) -> Result<Vec<PathBuf>> {
        Ok(self.walk_files(glob)?.collect())
    }

    /// The whole text of a file, whatever its size: what a tool shows of it
    /// is bounded, not what it may open, so a large file (a spilled tool
    /// output, a dataset document) reads like any other. A file still being
    /// written is read as long as it was when opened.
    pub(crate) fn read(&self, path: &Path) -> Result<String> {
        self.read_bounded(path, None)
    }

    /// Read a text file into memory with an optional byte ceiling enforced
    /// before reading (used by mutating edit tools to enforce `MAX_FILE`).
    pub(crate) fn read_bounded(&self, path: &Path, max_bytes: Option<u64>) -> Result<String> {
        OpenedTextFile::open(path, max_bytes)?.read_all()
    }

    /// A bounded, numbered range streamed line-by-line in O(1) memory with
    /// single-pass SHA-256 hashing and multi-line secret redaction. Limits
    /// shape the result instead of rejecting it: a model that asks for too
    /// much still gets the part that fits and the exact next range.
    fn read_range(
        &self,
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
        hashline: bool,
    ) -> Result<String> {
        let resolved = self.resolve_for_read(path)?;
        let start = match (start_line, end_line) {
            (Some(start), _) => start,
            (None, Some(end)) => end.saturating_sub(MAX_READ_LINES - 1).max(1),
            (None, None) => 1,
        };
        ensure!(
            start > 0,
            "Invalid line range: start_line must be at least 1"
        );
        if let Some(end) = end_line {
            ensure!(
                end >= start,
                "Invalid line range: end_line {end} is before start_line {start}"
            );
        }

        let mut file = OpenedTextFile::open(&resolved, None)?;
        let whole_request = start_line.is_none() && end_line.is_none();
        let collect_outline = whole_request && file.snapshot_len <= MAX_OUTLINE_BYTES;
        let max_window_end = end_line
            .unwrap_or(usize::MAX)
            .min(start.saturating_add(MAX_READ_LINES - 1));

        let mut hasher = DigestHasher::new();
        let mut redactor = redact::LineRedactor::default();
        let mut raw = Vec::new();
        let mut total_bytes = 0u64;
        let mut total_lines = 0usize;
        let mut window: Vec<(usize, String, Option<[u8; 4]>)> = Vec::new();
        let mut window_bytes = 0usize;
        let mut outline_text = String::new();

        while let Some(read_line) = file.next_line(&mut raw, &mut total_bytes, Some(&mut hasher))? {
            total_lines += 1;
            let line = read_line.text;
            let redacted = redactor.redact_line(&line);
            let was_redacted = redacted != line;
            if collect_outline {
                if !outline_text.is_empty() {
                    outline_text.push('\n');
                }
                outline_text.push_str(&redacted);
            }
            if total_lines >= start
                && total_lines <= max_window_end
                && (window.is_empty() || window_bytes <= MAX_READ_OUTPUT)
            {
                let hash = (hashline && !was_redacted && !read_line.truncated)
                    .then(|| super::hashline::line_hash(total_lines, &line));
                let owned = redacted.into_owned();
                // Lower bound on the formatted line cost (`{:>5}|` + line + `\n`)
                // so streaming never stops short of the real byte budget below.
                window_bytes = window_bytes.saturating_add(owned.len() + 6);
                window.push((total_lines, owned, hash));
            }
        }

        let sha256 = hasher.finish();
        self.remember(&resolved, sha256.clone());

        let line_format_note = if hashline {
            "Line format: number:hash|source. Everything after the first | is exact source indentation; pass start_anchor/end_anchor as \"number:hash\" (e.g. \"42:a3f9\") or omit the prefix when editing. Redacted secret lines show number:----|... and cannot be edited via anchors."
        } else {
            "Line format: number|source. Everything after the first | is exact source indentation; omit the number and | when editing."
        };
        let mut header = format!(
            "File: {} · {total_lines} total lines · {total_bytes} bytes\nSource-SHA256: {sha256}\n{line_format_note}",
            serde_json::to_string(path)?,
        );
        if total_lines == 0 {
            return Ok(format!("{header}\n[empty file]"));
        }
        if start > total_lines {
            return Ok(format!(
                "{header}\n[start_line {start} is beyond the last line {total_lines}; no lines returned. Use a start_line between 1 and {total_lines}]"
            ));
        }
        let mut end = end_line.unwrap_or(total_lines).min(total_lines);
        let mut notes: Vec<String> = Vec::new();
        if whole_request && (total_lines > WHOLE_FILE_LINES || total_bytes > MAX_READ_OUTPUT as u64)
        {
            if collect_outline {
                header.push_str(&outline(path, &outline_text));
            }
            end = end.min(WHOLE_FILE_LINES);
            let next = if collect_outline {
                "the outline, code_search, or search"
            } else {
                "code_search or search"
            };
            notes.push(format!(
                "large file: this whole-file request returns only its opening lines; choose the next range from {next} instead of paging through the file"
            ));
        }
        if start > 1 {
            notes.push(format!("lines 1–{} precede this range", start - 1));
        }
        if end - start + 1 > MAX_READ_LINES {
            end = start + MAX_READ_LINES - 1;
            notes.push(format!(
                "requested range exceeds {MAX_READ_LINES} lines; showing {start}–{end}"
            ));
        }
        // Fill the byte budget line by line; notes are short and reserved.
        let budget = MAX_READ_OUTPUT.saturating_sub(header.len() + READ_NOTE_RESERVE);
        let mut body = String::new();
        let mut shown = start - 1;
        for (line_number, line, hash) in window.into_iter().take_while(|(n, _, _)| *n <= end) {
            let numbered = if hashline {
                match hash {
                    Some(h) => super::hashline::format_hashline_with_hash(line_number, h, &line),
                    None => super::hashline::format_redacted_hashline(line_number, &line),
                }
            } else {
                format!("{line_number:>5}|{line}")
            };
            let cost = numbered.len() + usize::from(!body.is_empty());
            if body.len() + cost > budget {
                if shown < start {
                    // A single minified or generated line: show its head.
                    body.push_str(&clip_marked(&numbered, budget, ELLIPSIS));
                    shown = line_number;
                    notes.push(format!(
                        "line {shown} exceeds the {MAX_READ_OUTPUT}-byte output budget and was cut at …; that line is not exact source, so use search to locate the needed part"
                    ));
                } else {
                    notes.push(format!(
                        "{MAX_READ_OUTPUT}-byte output budget reached; showing {start}–{shown}"
                    ));
                }
                break;
            }
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&numbered);
            shown = line_number;
        }
        if shown < total_lines {
            notes.push(format!(
                "lines {}–{total_lines} remain; continue with start_line={}",
                shown + 1,
                shown + 1
            ));
        }
        let mut output = header;
        output.push('\n');
        output.push_str(&body);
        if !notes.is_empty() {
            output.push_str(&format!("\n[{}]", notes.join("; ")));
        }
        Ok(output)
    }

    fn search_files(
        &self,
        query: &str,
        glob: Option<&str>,
        is_regex: bool,
        case_insensitive: bool,
        context_lines: usize,
    ) -> Result<String> {
        ensure!(!query.is_empty(), "Search query cannot be empty");
        // Too much context is a request for the most there is, not an error
        // worth a retry: it is served at the cap, and the result says so.
        let capped = context_lines > MAX_SEARCH_CONTEXT_LINES;
        let context_lines = context_lines.min(MAX_SEARCH_CONTEXT_LINES);
        let matcher = build_search_matcher(query, is_regex, case_insensitive)?;
        let mut found = self.search_pass(query, matcher.as_ref(), glob, context_lines)?;
        // A pattern sent without regex=true finds nothing as text, and that
        // reads as proof the code is not there. Try it as the pattern it is.
        let pattern = (found.matches == 0 && found.files > 0 && !is_regex)
            .then(|| pattern_meant(query, case_insensitive))
            .flatten();
        if let Some(pattern) = &pattern {
            found = self.search_pass(query, Some(pattern), glob, context_lines)?;
        }
        if found.matches == 0 {
            return Ok(match glob {
                Some(glob) if found.files == 0 => self.no_files_note(glob),
                _ => no_matches_note(query, glob, found.files, is_regex, pattern.is_some()),
            });
        }
        let mut output = found.output;
        if pattern.is_some() {
            output.push_str(
                "\n[not found as literal text; these lines match it as a regular expression. Set regex=true for a pattern]",
            );
        }
        if capped {
            output.push_str(&format!(
                "\n[context_lines capped at {MAX_SEARCH_CONTEXT_LINES}]"
            ));
        }
        Ok(output)
    }

    /// The answer when `glob` names no file the walk goes through. A file it
    /// leaves out (ignored or hidden) that the glob does name is pointed to:
    /// it exists, and nothing was learned about what is in it.
    fn no_files_note(&self, glob: &str) -> String {
        let mut note = format!(
            "{NO_FILES}`{}`, so nothing was searched.",
            clip_marked(glob, 200, ELLIPSIS)
        );
        if let Some(left_out) = self.ignored_match(glob) {
            note.push_str(&format!(
                " It does match files left out as ignored or hidden, such as {}. Read those by path with read_file, or search them with shell.",
                left_out.display()
            ));
        }
        note
    }

    /// The first file `glob` names among those the walk leaves out, protected
    /// and gated files excepted.
    fn ignored_match(&self, glob: &str) -> Option<PathBuf> {
        let selected = self.selection(glob);
        let matcher = Glob::new(&selected).ok()?.compile_matcher();
        let mut walk_root = self.root.clone();
        let mut prefix = PathBuf::new();
        for segment in selected.split('/') {
            if segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.eq_ignore_ascii_case(".git")
                || segment.eq_ignore_ascii_case(".builder")
                || segment.contains(['*', '?', '[', ']', '{', '}', '\\'])
            {
                break;
            }
            let next_prefix = prefix.join(segment);
            let next_path = self.root.join(&next_prefix);
            let Ok(meta) = std::fs::symlink_metadata(&next_path) else {
                break;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                break;
            }
            prefix = next_prefix;
            walk_root = next_path;
        }
        WalkBuilder::new(&walk_root)
            .standard_filters(false)
            .follow_links(false)
            .sort_by_file_name(|a, b| a.cmp(b))
            .filter_entry(|entry| {
                !entry.file_name().to_str().is_some_and(|name| {
                    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".builder")
                })
            })
            .build()
            .take(MAX_IGNORED_WALK)
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
            .filter_map(|entry| {
                let relative = entry.path().strip_prefix(&self.root).ok()?;
                Some(relative.to_path_buf())
            })
            .find(|relative| {
                matcher.is_match(relative)
                    && !self.is_protected(relative)
                    && !builder_config::trust::is_gated_path(relative)
                    && !builder_config::trust::is_protected_git_path(relative)
            })
    }

    /// One pass over the files `glob` names for lines that match `matcher`,
    /// or hold `query` when there is none.
    fn search_pass(
        &self,
        query: &str,
        matcher: Option<&regex::Regex>,
        glob: Option<&str>,
        context_lines: usize,
    ) -> Result<SearchPass> {
        let mut files = 0usize;
        let mut all_rows: Vec<String> = Vec::new();
        let mut inline_rows: Vec<String> = Vec::new();
        let mut match_count = 0usize;
        let mut matches_in_inline = 0usize;
        let inline_limit = if context_lines == 0 {
            MAX_SEARCH_MATCHES
        } else {
            MAX_SEARCH_MATCHES * (2 * context_lines + 1)
        };
        let mut hit_spill_cap = false;
        let mut raw = Vec::new();

        'files: for relative in self.walk_files(glob)? {
            files += 1;
            let Ok(mut file) = OpenedTextFile::open(&self.root.join(&relative), None) else {
                continue;
            };
            let rel_disp = relative.display();
            let mut redactor = redact::LineRedactor::default();
            let mut bytes_read = 0u64;
            let mut line_idx = 0usize;
            let mut before: VecDeque<(usize, String)> = VecDeque::with_capacity(context_lines);
            let mut after_remaining = 0usize;
            let mut prev_emitted: Option<usize> = None;

            let mut emit = |idx: usize, line: &str, is_match: bool| {
                if prev_emitted.is_some_and(|prev| idx <= prev) {
                    return;
                }
                if context_lines > 0
                    && let Some(prev) = prev_emitted
                    && idx > prev + 1
                {
                    all_rows.push("--".to_owned());
                    if matches_in_inline < inline_limit {
                        inline_rows.push("--".to_owned());
                    }
                }
                let clipped = clip_marked(line, 1000, "\n[output truncated]");
                let row = if context_lines == 0 {
                    format!("{rel_disp}:{}: {clipped}", idx + 1)
                } else {
                    let sep = if is_match { ':' } else { '-' };
                    format!("{rel_disp}{sep}{}{sep} {clipped}", idx + 1)
                };
                if matches_in_inline < inline_limit {
                    inline_rows.push(row.clone());
                    matches_in_inline += 1;
                }
                all_rows.push(row);
                prev_emitted = Some(idx);
            };

            loop {
                let line = match file.next_line(&mut raw, &mut bytes_read, None) {
                    Ok(Some(read_line)) => read_line.text,
                    Ok(None) | Err(_) => break,
                };
                // Match against what the model may see: a pattern can neither
                // find text inside a redacted secret nor reveal that it exists.
                let shown = redactor.redact_line(&line);
                let is_match = if hit_spill_cap {
                    false
                } else {
                    match matcher {
                        Some(re) => re.is_match(&shown),
                        None => shown.contains(query),
                    }
                };

                if is_match {
                    match_count += 1;
                    for (prev_idx, prev_line) in before.drain(..) {
                        emit(prev_idx, &prev_line, false);
                    }
                    emit(line_idx, &shown, true);
                    after_remaining = context_lines;
                    if match_count >= MAX_SEARCH_SPILL_MATCHES {
                        hit_spill_cap = true;
                        if after_remaining == 0 {
                            break;
                        }
                    }
                } else if after_remaining > 0 {
                    emit(line_idx, &shown, false);
                    after_remaining -= 1;
                    if hit_spill_cap && after_remaining == 0 {
                        break;
                    }
                } else if context_lines > 0 {
                    if before.len() == context_lines {
                        before.pop_front();
                    }
                    before.push_back((line_idx, shown.into_owned()));
                }
                line_idx += 1;
            }

            if hit_spill_cap {
                all_rows.push(format!(
                    "[capped at {MAX_SEARCH_SPILL_MATCHES} matches; narrow the query or glob]"
                ));
                break 'files;
            }
        }

        let full_joined = all_rows.join("\n");
        if full_joined.len() > SPILL_THRESHOLD_BYTES
            && let Ok(Some(spilled)) = maybe_spill(
                &self.root,
                "search",
                &full_joined,
                SPILL_THRESHOLD_BYTES,
                MAX_SEARCH_OUTPUT,
            )
        {
            return Ok(SearchPass {
                output: spilled.excerpt,
                matches: match_count,
                files,
            });
        }

        if match_count > MAX_SEARCH_MATCHES {
            inline_rows.push(format!(
                "[limited to {MAX_SEARCH_MATCHES} matches ({match_count} found); narrow the query or glob]"
            ));
        }
        Ok(SearchPass {
            output: truncate(inline_rows.join("\n"), MAX_SEARCH_OUTPUT),
            matches: match_count,
            files,
        })
    }

    /// Side-effect-free inspection, judged against the `[permissions]` rules
    /// like every other entry to the workspace. Synchronous and
    /// self-contained, so several may run at once on blocking threads.
    pub fn inspect(&self, action: &Action) -> Result<String> {
        self.enforce(action, None)?;
        self.inspect_enforced(action)
    }

    /// [`Self::inspect`] for an action [`Self::enforce`] has already judged.
    pub(super) fn inspect_enforced(&self, action: &Action) -> Result<String> {
        let output = match action {
            Action::ListFiles { glob } => {
                let mut shown = Vec::with_capacity(1000);
                let mut total = 0usize;
                for path in self.walk_files(glob.as_deref())? {
                    total += 1;
                    if shown.len() < 1000 {
                        shown.push(path.display().to_string());
                    }
                }
                let mut out = shown.join("\n");
                if total == 0
                    && let Some(glob) = glob
                {
                    out = self.no_files_note(glob);
                }
                if total > 1000 {
                    out.push_str(&format!(
                        "\n[showing the first 1000 of {total} files; narrow the glob]"
                    ));
                }
                out
            }
            Action::ReadFile {
                path,
                start_line,
                end_line,
                hashline,
            } => self.read_range(path, *start_line, *end_line, *hashline)?,
            Action::Search {
                query,
                glob,
                regex,
                case_insensitive,
                context_lines,
            } => self.search_files(
                query,
                glob.as_deref(),
                *regex,
                *case_insensitive,
                *context_lines,
            )?,
            _ => bail!("Not a workspace inspection"),
        };
        Ok(truncate(output, MAX_OUTPUT))
    }
}

/// The answer of a search that went through `files` files and found nothing:
/// what was looked for and how, so that it is not read as more than it shows.
fn no_matches_note(
    query: &str,
    glob: Option<&str>,
    files: usize,
    is_regex: bool,
    tried_as_regex: bool,
) -> String {
    let mut note = format!(
        "{NO_MATCHES}`{}` as {} in {files} file{}{}. Ignored and hidden files are not searched.",
        clip_marked(query, 200, ELLIPSIS),
        match (is_regex, tried_as_regex) {
            (true, _) => "a regular expression",
            (false, true) => "literal text or as a regular expression",
            (false, false) => "literal text",
        },
        if files == 1 { "" } else { "s" },
        glob.map(|glob| format!(" matching `{}`", clip_marked(glob, 200, ELLIPSIS)))
            .unwrap_or_default(),
    );
    if is_regex && query.contains(r"\|") {
        note.push_str(r" Here \| is a literal |; write | between alternatives.");
    }
    if query.contains('\n') {
        note.push_str(" A search matches within one line, and this query spans several.");
    }
    note
}

/// Declarations with line numbers for a file too large to read whole. Rows
/// use `L<line> <name>` so they are never mistaken for numbered source.
fn outline(path: &str, content: &str) -> String {
    let entries = crate::code::index::outline(Path::new(path), content);
    if entries.is_empty() {
        return String::new();
    }
    let mut text = String::from("\nOutline (line and declaration; read a range with start_line):");
    let mut shown = 0;
    for (line, symbol) in &entries {
        let row = format!("\n L{line} {symbol}");
        if shown == OUTLINE_ENTRIES || text.len() + row.len() > OUTLINE_BYTES {
            break;
        }
        text.push_str(&row);
        shown += 1;
    }
    if shown < entries.len() {
        text.push_str(&format!(
            "\n [outline shows {shown} of {} declarations; use search for others]",
            entries.len()
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_walk_visits_every_file_in_path_order_however_many() {
        let temp = tempfile::tempdir().unwrap();
        let total = 20_050;
        for i in 0..total {
            std::fs::write(temp.path().join(format!("f{i:05}.txt")), "").unwrap();
        }
        std::fs::write(temp.path().join("z_last.txt"), "needle\n").unwrap();
        let workspace = Workspace::unenforced(temp.path()).unwrap();
        let files = workspace.files(None).unwrap();
        let mut expected: Vec<PathBuf> = (0..total)
            .map(|i| PathBuf::from(format!("f{i:05}.txt")))
            .collect();
        expected.push(PathBuf::from("z_last.txt"));
        assert_eq!(files, expected);
        // Search reaches the last file of a large tree.
        let found = workspace
            .search_files("needle", None, false, false, 0)
            .unwrap();
        assert!(found.contains("z_last.txt"), "{found}");
    }

    #[test]
    fn too_much_search_context_is_served_at_the_cap() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let workspace = Workspace::unenforced(temp.path()).unwrap();
        let found = workspace
            .search_files("two", None, false, false, MAX_SEARCH_CONTEXT_LINES + 1)
            .unwrap();
        assert!(found.contains("a.txt:2: two"), "{found}");
        assert!(
            found.ends_with(&format!(
                "\n[context_lines capped at {MAX_SEARCH_CONTEXT_LINES}]"
            )),
            "{found}"
        );
    }

    #[test]
    fn a_search_that_finds_nothing_says_what_was_searched() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("a.py"), "from collections import Counter\n").unwrap();
        std::fs::write(root.join("b.py"), "groups = defaultdict(list)\n").unwrap();
        std::fs::write(root.join(".gitignore"), "out/\n").unwrap();
        std::fs::create_dir(root.join("out")).unwrap();
        std::fs::write(root.join("out/problem.json"), "{}\n").unwrap();
        std::fs::write(root.join("out/.env"), "KEY=1\n").unwrap();
        let workspace = Workspace::unenforced(root).unwrap();
        let search = |query: &str, glob: Option<&str>, regex: bool| {
            workspace
                .search_files(query, glob, regex, false, 0)
                .unwrap()
        };

        assert_eq!(
            search("deque", Some("*.py"), false),
            "No matches for `deque` as literal text in 2 files matching `*.py`. Ignored and hidden files are not searched."
        );
        // A pattern sent as text is tried as the pattern, and the result says so.
        for query in ["Counter|defaultdict", r"Counter\|defaultdict"] {
            let found = search(query, None, false);
            assert!(
                found.contains("a.py:1:") && found.contains("b.py:1:"),
                "{found}"
            );
            assert!(found.contains("Set regex=true"), "{found}");
        }
        assert!(search(r"\.absent\(", None, false).contains("or as a regular expression in"));
        // Text that only looks a little like a pattern is not one.
        for text in ["a || b", "x |", "list[int]", "a | b"] {
            assert!(pattern_meant(text, false).is_none(), "{text}");
        }
        assert!(pattern_meant(r"\s*|x", false).is_none(), "matches any line");
        assert!(search(r"Counter\|deque", None, true).contains("write | between"));
        assert!(search("one\ntwo", None, false).contains("within one line"));

        // A glob that names no searched file is not a search that found nothing.
        assert_eq!(
            search("anything", Some("**/*.rs"), false),
            "No files matched glob `**/*.rs`, so nothing was searched."
        );
        let ignored = search("anything", Some("**/problem.json"), false);
        assert!(
            ignored.contains("nothing was searched")
                && ignored.contains(&Path::new("out").join("problem.json").display().to_string()),
            "{ignored}"
        );
        // A protected or gated file is not named.
        std::fs::create_dir(root.join(".builder")).unwrap();
        std::fs::write(root.join(".builder/hooks.toml"), "secret = true\n").unwrap();
        assert!(!search("KEY", Some("**/.env"), false).contains("such as"));
        assert!(!search("secret", Some("**/hooks.toml"), false).contains("such as"));
        let listed = workspace
            .inspect(&Action::ListFiles {
                glob: Some("**/problem.json".into()),
            })
            .unwrap();
        assert_eq!(listed, ignored);

        let error = workspace
            .search_files("run(", None, true, false, 0)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("leave out regex"),
            "{error:#}"
        );
    }

    #[test]
    fn a_file_shorter_than_a_signature_is_read_whole_and_an_image_is_named() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(temp.path()).unwrap();
        std::fs::write(temp.path().join("tiny.txt"), "hi\n").unwrap();
        assert_eq!(
            workspace.read(&temp.path().join("tiny.txt")).unwrap(),
            "hi\n"
        );
        // A WebP gives its size 30 bytes in, past what one short read may return.
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0".to_vec();
        webp.extend([0; 4]);
        webp.extend([9, 0, 0, 19, 0, 0]);
        std::fs::write(temp.path().join("w.dat"), webp).unwrap();
        let error = workspace.read(&temp.path().join("w.dat")).unwrap_err();
        assert!(error.to_string().contains("WEBP image"), "{error}");
        // Text that merely begins like a GIF is read as text.
        std::fs::write(temp.path().join("t.txt"), "GIF89a is a format\n").unwrap();
        assert_eq!(
            workspace.read(&temp.path().join("t.txt")).unwrap(),
            "GIF89a is a format\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_named_pipe_is_refused_without_waiting_for_a_writer() {
        let temp = tempfile::tempdir().unwrap();
        let pipe = temp.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());
        let workspace = Workspace::unenforced(temp.path()).unwrap();
        let error = workspace.read_range("pipe", None, None, false).unwrap_err();
        assert!(error.to_string().contains("Not a regular file"), "{error}");
        let error = workspace
            .read_bounded(&pipe, Some(super::super::MAX_FILE))
            .unwrap_err();
        assert!(error.to_string().contains("Not a regular file"), "{error}");
    }

    #[test]
    fn a_file_of_any_size_reads_and_searches_and_binary_is_refused_from_its_head() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(temp.path()).unwrap();
        // Larger than the 4 MiB a spilled tool output may be, so the model
        // can always read back its own output.
        let mut big = String::new();
        let mut line = 0;
        while big.len() < 5 * 1024 * 1024 {
            line += 1;
            big.push_str(&format!("row {line}: some text\n"));
        }
        big.push_str("needle at the end\n");
        std::fs::write(temp.path().join("big.txt"), &big).unwrap();
        let shown = workspace
            .read_range("big.txt", Some(line + 1), None, false)
            .unwrap();
        assert!(shown.contains("needle at the end"), "{shown}");
        let found = workspace
            .search_files("needle at the end", None, false, false, 0)
            .unwrap();
        assert!(found.contains("big.txt"), "{found}");

        let mut binary = vec![0xFF, 0xFE, 0x00, 0x81];
        binary.extend(std::iter::repeat_n(b'x', 1024));
        std::fs::write(temp.path().join("blob.bin"), binary).unwrap();
        let error = workspace
            .read(&temp.path().join("blob.bin"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not text"), "{error}");

        // Valid UTF-8 containing NUL bytes (e.g. sparse zeros or tar headers)
        // is still binary and must be refused.
        let mut nul_only = vec![b'a', b'b', 0x00, b'c', b'd'];
        nul_only.extend(std::iter::repeat_n(0u8, 1024));
        std::fs::write(temp.path().join("zeros.bin"), nul_only).unwrap();
        let error = workspace
            .read(&temp.path().join("zeros.bin"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not text"), "{error}");
        let error = workspace
            .read_range("zeros.bin", None, None, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("not text"), "{error}");

        // Bounded edit reads refuse oversized files before reading them.
        let error = workspace
            .read_bounded(&temp.path().join("big.txt"), Some(super::super::MAX_FILE))
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeds"), "{error}");
    }

    #[test]
    fn oversized_single_line_bounds_ram_and_still_hashes_and_validates_full_line() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(temp.path()).unwrap();

        // Single physical line larger than MAX_LINE_BYTES with multi-byte UTF-8
        // straddling the MAX_LINE_BYTES cap boundary.
        let mut huge_line = "a".repeat(MAX_LINE_BYTES - 1);
        huge_line.push('🦀');
        huge_line.push_str(&"b".repeat(128 * 1024));
        huge_line.push_str("\nsecond line\n");
        let path = temp.path().join("minified.js");
        std::fs::write(&path, &huge_line).unwrap();

        // Direct OpenedTextFile::next_line bounds `raw` to MAX_LINE_BYTES while
        // hashing every byte of the physical line accurately.
        let mut opened = OpenedTextFile::open(&path, None).unwrap();
        let mut raw = Vec::new();
        let mut bytes_read = 0u64;
        let mut hasher = DigestHasher::new();
        let first = opened
            .next_line(&mut raw, &mut bytes_read, Some(&mut hasher))
            .unwrap()
            .unwrap();
        assert!(first.truncated);
        assert!(raw.len() <= MAX_LINE_BYTES);
        assert!(first.text.len() <= MAX_LINE_BYTES);
        let second = opened
            .next_line(&mut raw, &mut bytes_read, Some(&mut hasher))
            .unwrap()
            .unwrap();
        assert!(!second.truncated);
        assert_eq!(second.text, "second line");
        assert!(
            opened
                .next_line(&mut raw, &mut bytes_read, Some(&mut hasher))
                .unwrap()
                .is_none()
        );
        assert_eq!(bytes_read, huge_line.len() as u64);
        assert_eq!(
            hasher.finish(),
            builder_core::domain::memory::digest(huge_line.as_bytes())
        );

        // `source_hash` and `read_range` work seamlessly on the oversized line.
        assert_eq!(
            workspace.source_hash("minified.js").unwrap(),
            builder_core::domain::memory::digest(huge_line.as_bytes())
        );
        let shown = workspace
            .read_range("minified.js", Some(2), Some(2), false)
            .unwrap();
        assert!(shown.contains("    2|second line"), "{shown}");

        // A NUL byte past MAX_LINE_BYTES is still rejected as non-text.
        let mut bad_tail = vec![b'a'; MAX_LINE_BYTES + 1024];
        bad_tail.push(0);
        bad_tail.push(b'\n');
        std::fs::write(temp.path().join("bad_tail.txt"), bad_tail).unwrap();
        let err = workspace.source_hash("bad_tail.txt").unwrap_err();
        assert!(err.to_string().contains("not text"), "{err}");
    }
}
