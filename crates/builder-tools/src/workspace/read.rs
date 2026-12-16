//! Reading and searching: whole files and bounded ranges, the file walk, and
//! the side-effect-free inspection entry.

use super::{MAX_OUTPUT, SPILL_THRESHOLD_BYTES, Workspace, maybe_spill, truncate};
use crate::{Action, security::redact, text::truncate_bytes};
use anyhow::{Context, Result, bail, ensure};
use globset::Glob;
use ignore::WalkBuilder;
use regex::RegexBuilder;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

const WHOLE_FILE_LINES: usize = 200;
const MAX_READ_LINES: usize = 500;
const MAX_READ_OUTPUT: usize = 12 * 1024;
const MAX_SEARCH_OUTPUT: usize = 8 * 1024;
const MAX_SEARCH_MATCHES: usize = 30;
const MAX_SEARCH_SPILL_MATCHES: usize = 500;
const MAX_SEARCH_CONTEXT_LINES: usize = 10;
/// Room kept for range notes after the numbered lines.
const READ_NOTE_RESERVE: usize = 640;
const OUTLINE_ENTRIES: usize = 80;
const OUTLINE_BYTES: usize = 3 * 1024;

impl Workspace {
    pub fn source_hash(&self, path: &str) -> Result<String> {
        Ok(builder_core::domain::memory::digest(
            self.read(&self.resolve(path)?)?.as_bytes(),
        ))
    }

    pub(crate) fn files(&self, glob: Option<&str>) -> Result<Vec<PathBuf>> {
        let matcher = glob
            .map(|s| Glob::new(s).map(|g| g.compile_matcher()))
            .transpose()?;
        let mut files = vec![];
        for entry in WalkBuilder::new(&self.root)
            .hidden(true)
            .require_git(false)
            .follow_links(false)
            .sort_by_file_path(|a, b| a.cmp(b))
            .build()
        {
            let entry = entry?;
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let relative = entry.path().strip_prefix(&self.root)?;
            if self.is_protected(relative) {
                continue;
            }
            if matcher.as_ref().is_none_or(|m| m.is_match(relative)) {
                files.push(relative.to_path_buf());
            }
        }
        files.sort();
        Ok(files)
    }

    /// The whole text of a file, whatever its size: what a tool shows of it
    /// is bounded, not what it may open, so a large file (a spilled tool
    /// output, a dataset document) reads like any other. A file still being
    /// written is read as long as it was when opened.
    pub(crate) fn read(&self, path: &Path) -> Result<String> {
        ensure!(path.is_file(), "Not a regular file");
        let mut file = std::fs::File::open(path).context("Cannot open source file")?;
        let length = file.metadata()?.len();
        let head =
            builder_core::domain::image::sniff(&mut file).context("Cannot open source file")?;
        if let Some(media_type) = builder_core::domain::image::media_type(&head) {
            let kind = media_type.trim_start_matches("image/").to_ascii_uppercase();
            anyhow::bail!(
                "This file is a {kind} image (a PNG, JPEG, GIF or WebP image), which cannot be read as text. The user can attach it to their message so you can see it."
            );
        }
        // A binary file is told by its opening bytes, before the rest of it
        // is read for nothing. A character cut off at the end of them is not
        // an error.
        if let Err(error) = std::str::from_utf8(&head)
            && error.error_len().is_some()
        {
            bail!("Cannot read file as UTF-8: it is not text");
        }
        // The same handle, with the bytes already read put back in front.
        let rest = std::io::Read::chain(&head[..], file);
        let mut content = String::with_capacity(usize::try_from(length).unwrap_or(0));
        std::io::Read::read_to_string(
            &mut std::io::Read::take(rest, length.max(head.len() as u64)),
            &mut content,
        )
        .context("Cannot read file as UTF-8")?;
        Ok(content)
    }

    /// A bounded, numbered range. Limits shape the result instead of
    /// rejecting it: a model that asks for too much still gets the part that
    /// fits and the exact next range, never an empty retry round.
    fn read_range(
        &self,
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<String> {
        let resolved = self.resolve_for_read(path)?;
        let content = self.read(&resolved)?;
        self.remember(
            &resolved,
            builder_core::domain::memory::digest(content.as_bytes()),
        );
        // Redact the whole text before splitting it into lines, so a secret
        // spanning lines (a PEM block) cannot slip through. Redaction keeps
        // the line count, so numbers stay truthful for later edits.
        let shown_content = redact::redact_secrets(&content);
        let total_lines = content.lines().count();
        // One approximate location is enough to begin: a lone start_line
        // reads forward from it, a lone end_line reads the chunk ending at
        // it, and out-of-range ends clamp to the file.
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
        let mut header = format!(
            "File: {} · {total_lines} total lines · {} bytes\nSource-SHA256: {}\nLine format: number|source. Everything after the first | is exact source indentation; omit the number and | when editing.",
            serde_json::to_string(path)?,
            content.len(),
            builder_core::domain::memory::digest(content.as_bytes())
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
        let whole_request = start_line.is_none() && end_line.is_none();
        if whole_request && (total_lines > WHOLE_FILE_LINES || content.len() > MAX_READ_OUTPUT) {
            header.push_str(&outline(path, &shown_content));
            end = end.min(WHOLE_FILE_LINES);
            notes.push(
                "large file: this whole-file request returns only its opening lines; choose the next range from the outline, code_search, or search instead of paging through the file"
                    .to_owned(),
            );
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
        for (index, line) in shown_content
            .lines()
            .enumerate()
            .skip(start - 1)
            .take(end - start + 1)
        {
            let numbered = format!("{:>5}|{line}", index + 1);
            let cost = numbered.len() + usize::from(!body.is_empty());
            if body.len() + cost > budget {
                if shown < start {
                    // A single minified or generated line: show its head.
                    body.push_str(&truncate_bytes(&numbered, budget.saturating_sub(1)));
                    shown = index + 1;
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
            shown = index + 1;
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
        // With no match the result stays empty, as a search that found
        // nothing reads.
        let capped = context_lines > MAX_SEARCH_CONTEXT_LINES;
        let context_lines = context_lines.min(MAX_SEARCH_CONTEXT_LINES);
        let noted = |output: String| {
            if capped && !output.is_empty() {
                format!("{output}\n[context_lines capped at {MAX_SEARCH_CONTEXT_LINES}]")
            } else {
                output
            }
        };

        let matcher = if is_regex {
            Some(
                RegexBuilder::new(query)
                    .case_insensitive(case_insensitive)
                    .size_limit(1 << 20)
                    .build()
                    .context("Invalid search regex")?,
            )
        } else if case_insensitive {
            Some(
                RegexBuilder::new(&regex::escape(query))
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .build()
                    .context("Invalid search query")?,
            )
        } else {
            None
        };

        let mut all_rows: Vec<String> = Vec::new();
        let mut inline_rows: Vec<String> = Vec::new();
        let mut match_count = 0usize;
        let mut hit_spill_cap = false;

        'files: for relative in self.files(glob)? {
            let Ok(content) = self.read(&self.root.join(&relative)) else {
                continue;
            };
            // Match against what the model may see: a pattern can neither find
            // text inside a redacted secret nor reveal that it exists.
            let content = redact::redact_secrets(&content);
            let lines: Vec<&str> = content.lines().collect();
            let mut matched_indices: Vec<usize> = Vec::new();
            for (idx, line) in lines.iter().enumerate() {
                let is_match = match &matcher {
                    Some(re) => re.is_match(line),
                    None => line.contains(query),
                };
                if is_match {
                    matched_indices.push(idx);
                    match_count += 1;
                    if match_count >= MAX_SEARCH_SPILL_MATCHES {
                        hit_spill_cap = true;
                        break;
                    }
                }
            }
            if matched_indices.is_empty() {
                continue;
            }

            let rel_disp = relative.display();
            if context_lines == 0 {
                for idx in matched_indices {
                    let row = format!(
                        "{rel_disp}:{}: {}",
                        idx + 1,
                        truncate(lines[idx].to_owned(), 1000)
                    );
                    if inline_rows.len() < MAX_SEARCH_MATCHES {
                        inline_rows.push(row.clone());
                    }
                    all_rows.push(row);
                }
            } else {
                let match_set: BTreeSet<usize> = matched_indices.iter().copied().collect();
                let mut included: BTreeSet<usize> = BTreeSet::new();
                for &m in &matched_indices {
                    let lo = m.saturating_sub(context_lines);
                    let hi = (m + context_lines).min(lines.len().saturating_sub(1));
                    for i in lo..=hi {
                        included.insert(i);
                    }
                }
                let mut prev: Option<usize> = None;
                let mut matches_in_inline =
                    inline_rows.iter().filter(|r| !r.starts_with("--")).count();
                for idx in included {
                    if let Some(p) = prev
                        && idx > p + 1
                    {
                        all_rows.push("--".to_owned());
                        if matches_in_inline < MAX_SEARCH_MATCHES * (2 * context_lines + 1) {
                            inline_rows.push("--".to_owned());
                        }
                    }
                    let sep = if match_set.contains(&idx) { ':' } else { '-' };
                    let row = format!(
                        "{rel_disp}{sep}{}{sep} {}",
                        idx + 1,
                        truncate(lines[idx].to_owned(), 1000)
                    );
                    all_rows.push(row.clone());
                    if matches_in_inline < MAX_SEARCH_MATCHES * (2 * context_lines + 1) {
                        inline_rows.push(row);
                        matches_in_inline += 1;
                    }
                    prev = Some(idx);
                }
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
            return Ok(noted(spilled.excerpt));
        }

        if match_count > MAX_SEARCH_MATCHES {
            inline_rows.push(format!(
                "[limited to {MAX_SEARCH_MATCHES} matches ({match_count} found); narrow the query or glob]"
            ));
        }
        Ok(noted(truncate(inline_rows.join("\n"), MAX_SEARCH_OUTPUT)))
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
                let files = self.files(glob.as_deref())?;
                let mut out = files
                    .iter()
                    .take(1000)
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                if files.len() > 1000 {
                    out.push_str(&format!(
                        "\n[showing the first 1000 of {} files; narrow the glob]",
                        files.len()
                    ));
                }
                out
            }
            Action::ReadFile {
                path,
                start_line,
                end_line,
            } => self.read_range(path, *start_line, *end_line)?,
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
    fn too_much_search_context_is_served_at_the_cap_and_no_match_stays_empty() {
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
        // An empty result is how a search that found nothing reads.
        let none = workspace
            .search_files("absent", None, false, false, MAX_SEARCH_CONTEXT_LINES + 1)
            .unwrap();
        assert_eq!(none, "");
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
            .read_range("big.txt", Some(line + 1), None)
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
    }
}
