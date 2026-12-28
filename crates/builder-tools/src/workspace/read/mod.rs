//! Reading and searching: whole files and bounded ranges, the file walk, and
//! the side-effect-free inspection entry.

mod search;
mod stream;
#[cfg(test)]
mod tests;
mod walk;

pub(crate) use search::NO_MATCHES;
pub(crate) use walk::NO_FILES;

use super::{MAX_OUTPUT, Workspace, truncate};
use crate::{Action, security::redact};
use anyhow::{Result, bail, ensure};
use builder_core::domain::memory::DigestHasher;
use builder_core::text::{ELLIPSIS, clip_marked};
use std::path::Path;
use stream::OpenedTextFile;

const WHOLE_FILE_LINES: usize = 200;
const MAX_READ_LINES: usize = 500;
const MAX_READ_OUTPUT: usize = 12 * 1024;
/// Room kept for range notes after the numbered lines.
const READ_NOTE_RESERVE: usize = 640;
const OUTLINE_ENTRIES: usize = 80;
const OUTLINE_BYTES: usize = 3 * 1024;
/// Upper bound for building an AST/declaration outline on whole-file reads;
/// larger files still stream their opening lines without loading into RAM.
const MAX_OUTLINE_BYTES: u64 = 8 * 1024 * 1024;

struct StreamedRange {
    sha256: String,
    total_bytes: u64,
    total_lines: usize,
    window: Vec<(usize, String, Option<[u8; 4]>)>,
    outline_text: String,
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
    pub(super) fn read_range(
        &self,
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
        hashline: bool,
    ) -> Result<String> {
        let resolved = self.resolve_for_read(path)?;
        let start = resolve_range_start(start_line, end_line)?;
        let mut file = OpenedTextFile::open(&resolved, None)?;
        let whole_request = start_line.is_none() && end_line.is_none();
        let collect_outline = whole_request && file.snapshot_len() <= MAX_OUTLINE_BYTES;
        let max_window_end = end_line
            .unwrap_or(usize::MAX)
            .min(start.saturating_add(MAX_READ_LINES - 1));

        let streamed =
            stream_range_window(&mut file, start, max_window_end, hashline, collect_outline)?;
        self.remember(&resolved, streamed.sha256.clone());

        format_range_output(
            path,
            start,
            end_line,
            whole_request,
            collect_outline,
            hashline,
            streamed,
        )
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
            Action::ListFiles { glob } => self.list_files_bounded(glob.as_deref())?,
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

    fn list_files_bounded(&self, glob: Option<&str>) -> Result<String> {
        let mut shown = Vec::with_capacity(1000);
        let mut total = 0usize;
        for path in self.walk_files(glob)? {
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
        Ok(out)
    }
}

fn resolve_range_start(start_line: Option<usize>, end_line: Option<usize>) -> Result<usize> {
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
    Ok(start)
}

fn stream_range_window(
    file: &mut OpenedTextFile,
    start: usize,
    max_window_end: usize,
    hashline: bool,
    collect_outline: bool,
) -> Result<StreamedRange> {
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

    Ok(StreamedRange {
        sha256: hasher.finish(),
        total_bytes,
        total_lines,
        window,
        outline_text,
    })
}

fn format_range_output(
    path: &str,
    start: usize,
    end_line: Option<usize>,
    whole_request: bool,
    collect_outline: bool,
    hashline: bool,
    streamed: StreamedRange,
) -> Result<String> {
    let StreamedRange {
        sha256,
        total_bytes,
        total_lines,
        window,
        outline_text,
    } = streamed;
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
    if whole_request && (total_lines > WHOLE_FILE_LINES || total_bytes > MAX_READ_OUTPUT as u64) {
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
