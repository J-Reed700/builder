//! Editing: the one atomic, backed-up, optimistic-concurrency write every
//! mutating tool goes through, and the exact-text replacement behind
//! `edit_file` and `multi_edit`.

use super::{
    FileMutationRecord, MAX_FILE, Workspace, backups,
    lines::{BorrowedLine, dominant_eol, split_borrowed},
    managed_dir,
    paths::verify_no_symlink_ancestors,
    truncate,
};
use crate::{safe_io, security::redact::redact_secrets};
use anyhow::{Result, ensure};
use fs2::FileExt;
use std::{
    borrow::Cow,
    io::Write,
    path::{Path, PathBuf},
};

/// Inspect `path` without following symlinks and, if it exists, verify it is a
/// regular file within `max_bytes` and read at most `max_bytes + 1` bytes so a
/// concurrent writer cannot trigger an unbounded allocation.
pub(super) fn read_regular_file_bounded(
    path: &Path,
    max_bytes: u64,
    symlink_err: &str,
    size_err: &str,
) -> Result<Option<Vec<u8>>> {
    safe_io::read_optional_regular_bytes(
        path,
        max_bytes,
        symlink_err,
        "Not a regular file",
        "File changed after verification",
        size_err,
    )
}

impl Workspace {
    /// Auto-create missing parent directories strictly inside `self.root`
    /// without following symlink ancestors.
    fn ensure_parent_dir(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            ensure!(
                parent.starts_with(&self.root),
                "Parent directory escapes the workspace"
            );
            verify_no_symlink_ancestors(&self.root, parent)?;
            std::fs::create_dir_all(parent)?;
            let canonical_parent = dunce::canonicalize(parent)?;
            ensure!(
                canonical_parent.starts_with(&self.root),
                "Created parent directory escapes the workspace"
            );
        }
        Ok(())
    }

    /// Atomically replace `target` with `bytes`: ensures parent directories
    /// exist inside `self.root`, writes and syncs a unique temporary file beside
    /// `target` preserving existing regular-file permissions, runs
    /// `before_replace`, renames into place, and cleans up the temp file on any
    /// failure.
    pub(super) fn atomic_write_file(
        &self,
        target: &Path,
        bytes: &[u8],
        tmp_prefix: &str,
        symlink_err: &str,
        before_replace: impl FnOnce() -> Result<()>,
    ) -> Result<Option<std::io::Error>> {
        self.ensure_parent_dir(target)?;
        let tmp = target.with_file_name(format!("{tmp_prefix}-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> Result<Option<std::io::Error>> {
            let mut file = std::fs::File::options()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            match std::fs::symlink_metadata(target) {
                Ok(meta) => {
                    ensure!(!meta.file_type().is_symlink(), "{symlink_err}");
                    ensure!(meta.is_file(), "Not a regular file");
                    file.set_permissions(meta.permissions())?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            before_replace()?;
            Ok(builder_config::files::atomic_file::replace_file(
                &tmp, target,
            )?)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    pub(crate) fn write(
        &self,
        path: &Path,
        content: &str,
        expected: Option<&str>,
    ) -> Result<(String, Option<FileMutationRecord>)> {
        const SYMLINK_ERR: &str = "Refusing to write over a symlink";
        const SIZE_ERR: &str = "Existing file exceeds 2 MiB; refusing an unbounded read or backup";
        ensure!(content.len() as u64 <= MAX_FILE, "Write exceeds 2 MiB");

        // Lock-free fast path: identical content needs neither the write lock
        // (which creates `.buildog/`) nor a prior read of the file. Skip reading
        // bytes unless the file size matches `content.len()`.
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                ensure!(!meta.file_type().is_symlink(), "{SYMLINK_ERR}");
                safe_io::ensure_regular(&meta)?;
                ensure!(meta.len() <= MAX_FILE, "{SIZE_ERR}");
                if meta.len() == content.len() as u64
                    && let Some(existing) =
                        read_regular_file_bounded(path, MAX_FILE, SYMLINK_ERR, SIZE_ERR)?
                    && existing == content.as_bytes()
                {
                    self.remember(
                        path,
                        builder_core::domain::memory::digest(content.as_bytes()),
                    );
                    return Ok((
                        format!(
                            "UNCHANGED: {} already has the requested contents; no file was written",
                            path.display()
                        ),
                        None,
                    ));
                }
                ensure!(
                    expected.is_some(),
                    "Existing file has not been read in this workspace; refusing to overwrite it. Read the current file and retry."
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let _lock = self.write_lock()?;
        let mut backup: Option<(PathBuf, String)> = None;
        let mut before_sha256: Option<String> = None;
        let existed = match read_regular_file_bounded(
            path,
            MAX_FILE,
            SYMLINK_ERR,
            "Existing file exceeds 2 MiB; refusing an unbounded backup",
        )? {
            Some(current) => {
                let current_hash = builder_core::domain::memory::digest(&current);
                ensure!(
                    expected.is_some_and(|hash| hash == current_hash),
                    "File changed since it was read (or has not been read in this workspace); refusing to overwrite newer contents. Read the current file and retry."
                );
                ensure_no_secret_lost(&current, content)?;
                before_sha256 = Some(current_hash);
                backup = Some(backups::create_backup(&self.root, &current)?);
                true
            }
            None => {
                ensure!(
                    expected.is_none(),
                    "File was removed since it was read; refusing to recreate it"
                );
                false
            }
        };

        let result =
            self.atomic_write_file(path, content.as_bytes(), ".buildog", SYMLINK_ERR, || {
                match read_regular_file_bounded(path, MAX_FILE, SYMLINK_ERR, SIZE_ERR)? {
                    Some(now) => {
                        ensure!(
                            expected.is_some_and(
                                |hash| hash == builder_core::domain::memory::digest(&now)
                            ),
                            "File changed during write; refusing to overwrite newer contents"
                        );
                        Ok(())
                    }
                    None => {
                        ensure!(
                            expected.is_none(),
                            "File was removed during write; refusing to recreate it"
                        );
                        Ok(())
                    }
                }
            });
        if result.is_err()
            && let Some((backup_abs, _)) = &backup
        {
            let _ = std::fs::remove_file(backup_abs);
        }
        let flush_warning = result?;
        let after_sha256 = builder_core::domain::memory::digest(content.as_bytes());
        self.remember(path, after_sha256.clone());
        let backup_rel = backup.as_ref().map(|(_, rel)| rel.clone());
        let mutation = path
            .strip_prefix(&self.root)
            .ok()
            .map(|rel| FileMutationRecord {
                relative_path: rel.to_string_lossy().replace('\\', "/"),
                existed,
                backup_path: backup_rel.clone(),
                before_sha256,
                after_sha256,
            });
        if backup_rel.is_some() {
            let mut protected = self
                .protected_backups
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(rel) = &backup_rel {
                protected.insert(rel.clone());
            }
            let _ = backups::prune_backups_with_policy(&self.root, self.backup_policy, &protected);
        }
        let receipt = format!(
            "Wrote {} bytes to {}.{}{}",
            content.len(),
            path.display(),
            backup
                .map(|(p, _)| format!(" Backup: {}", p.display()))
                .unwrap_or_default(),
            flush_warning
                .map(|error| format!(
                    " Warning: the directory entry could not be flushed to disk, so the write may not survive a crash: {error}"
                ))
                .unwrap_or_default()
        );
        Ok((receipt, mutation))
    }

    /// [`Self::write`], keeping the record of the mutation it made for the
    /// caller that is running the action.
    pub(super) fn record_write(
        &self,
        path: &Path,
        content: &str,
        expected: Option<&str>,
        mutations: &mut Vec<FileMutationRecord>,
    ) -> Result<String> {
        let (receipt, mutation) = self.write(path, content, expected)?;
        mutations.extend(mutation);
        Ok(receipt)
    }

    pub(super) fn remember(&self, path: &Path, hash: String) {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), hash);
    }

    pub(super) fn observed_hash(&self, path: &Path) -> Option<String> {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .cloned()
    }

    pub(super) fn write_lock(&self) -> Result<std::fs::File> {
        let metadata = self.root.join(".buildog");
        managed_dir::ensure_not_symlink(&metadata, "Buildog metadata cannot be a symlink")?;
        std::fs::create_dir_all(&metadata)?;
        let lock_path = metadata.join("write.lock");
        managed_dir::ensure_not_symlink(&lock_path, "Write lock cannot be a symlink")?;
        // Advisory lock shared by Builder processes; unrelated editors do not
        // participate, so the destination is also rechecked before rename.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        file.lock_exclusive()?;
        Ok(file)
    }
}

/// Refuse a write that puts a redaction marker where the file has the secret:
/// the tools show `[REDACTED:…]` in its place, so a model that writes a file
/// back from what it read would replace the real value.
fn ensure_no_secret_lost(current: &[u8], content: &str) -> Result<()> {
    const MARKER: &str = "[REDACTED:";
    let markers = |text: &str| text.matches(MARKER).count();
    let written = markers(content);
    if written == 0 {
        return Ok(());
    }
    let current = String::from_utf8_lossy(current);
    let hidden = |text: &str| markers(&redact_secrets(text)).saturating_sub(markers(text));
    ensure!(
        written <= markers(&current) || hidden(content) >= hidden(&current),
        "Refusing to write: `{MARKER}…]` stands for a secret this file contains, and writing it would replace the real value. Change only the other lines, with edit_file or apply_patch, and leave the lines that show `{MARKER}` out of the edit."
    );
    Ok(())
}

/// `content` with the line endings of the file it replaces, when that file
/// ends every line with CRLF and `content` none: the tools never show a
/// file's line endings, so the model cannot have meant to change them.
pub(super) fn with_crlf_of(path: &Path, content: &str) -> Option<String> {
    if content.contains('\r') || !content.contains('\n') {
        return None;
    }
    let current = read_regular_file_bounded(path, MAX_FILE, "symlink", "size").ok()??;
    let current = String::from_utf8_lossy(&current);
    let lines = current.matches('\n').count();
    (lines > 0 && current.matches("\r\n").count() == lines).then(|| content.replace('\n', "\r\n"))
}

/// Updated file content plus an optional note when a non-exact fuzzy matching
/// tier (Tier 2–4) was used so the tool receipt reports it transparently.
pub(super) struct ReplaceOutcome {
    pub(super) content: String,
    pub(super) match_note: Option<&'static str>,
}

/// Replace text using a strict, deterministic 4-tier matching cascade:
/// 1. Exact byte match (unique unless `all`). New lines take the file's CRLF.
/// 2. CRLF↔LF normalized match, preserving each untouched line's original line
///    ending byte-for-byte even in mixed-EOL files.
/// 3. Trailing-whitespace-tolerant line-window match (unique unless `all`).
/// 4. Unique trimmed-line indentation-realignment fallback (strictly unique
///    only, re-indenting `new` to match the file's actual leading whitespace).
///
/// Ambiguous multi-match hits at any tier fail with a diagnostic rather than
/// falling through to a looser tier.
pub(super) fn replace_with_note(
    content: &str,
    old: &str,
    new: &str,
    all: bool,
) -> Result<ReplaceOutcome> {
    ensure!(!old.is_empty(), "Old text cannot be empty");
    ensure!(
        old != new,
        "Old and new text are identical; file unchanged. Propose an actual change or report the existing result."
    );
    // Tier 1: Exact byte match.
    let matches = content.matches(old).count();
    let bare_lf = |text: &str| text.matches('\n').count() > text.matches("\r\n").count();
    let written = if bare_lf(new) && !bare_lf(old) && dominant_eol(content) == "\r\n" {
        Cow::Owned(new.replace("\r\n", "\n").replace('\n', "\r\n"))
    } else {
        Cow::Borrowed(new)
    };
    if all && matches > 0 {
        return Ok(ReplaceOutcome {
            content: content.replace(old, &written),
            match_note: None,
        });
    }
    if matches == 1 {
        return Ok(ReplaceOutcome {
            content: content.replacen(old, &written, 1),
            match_note: None,
        });
    }
    if matches > 1 {
        return Err(mismatch_error(content, old, matches, all));
    }

    // Tier 2: CRLF↔LF normalization preserving untouched lines' exact EOLs.
    if content.contains('\r') || old.contains('\r') {
        match replace_preserving_mixed_eol(content, old, new, all) {
            LineWindowOutcome::Applied(updated) => {
                return Ok(ReplaceOutcome {
                    content: updated,
                    match_note: Some("matched via line-ending normalization"),
                });
            }
            LineWindowOutcome::Ambiguous(count) => {
                return Err(mismatch_error(content, old, count, all));
            }
            LineWindowOutcome::NoMatch => {}
        }
    }

    // Tier 3: Trailing-whitespace-tolerant line-window match.
    match replace_by_line_window(content, old, new, all, LineMatchMode::TrimEnd)? {
        LineWindowOutcome::Applied(updated) => {
            return Ok(ReplaceOutcome {
                content: updated,
                match_note: Some("matched via trailing-whitespace tolerance"),
            });
        }
        LineWindowOutcome::Ambiguous(count) => {
            return Err(mismatch_error(content, old, count, all));
        }
        LineWindowOutcome::NoMatch => {}
    }

    // Tier 4: Unique trimmed-line indentation-realignment fallback.
    if !all {
        match replace_by_line_window(content, old, new, false, LineMatchMode::TrimmedReindent)? {
            LineWindowOutcome::Applied(updated) => {
                return Ok(ReplaceOutcome {
                    content: updated,
                    match_note: Some("matched via indentation realignment"),
                });
            }
            LineWindowOutcome::Ambiguous(count) => {
                return Err(mismatch_error(content, old, count, false));
            }
            LineWindowOutcome::NoMatch => {}
        }
    }

    Err(mismatch_error(content, old, 0, all))
}

pub(super) fn replace(content: &str, old: &str, new: &str, all: bool) -> Result<String> {
    replace_with_note(content, old, new, all).map(|outcome| outcome.content)
}

/// Match `old` against `content` with CRLF↔LF normalized while copying every
/// untouched byte of `content` verbatim so mixed CRLF/LF files keep their
/// original per-line endings outside the replaced span(s).
fn replace_preserving_mixed_eol(
    content: &str,
    old: &str,
    new: &str,
    all: bool,
) -> LineWindowOutcome {
    let mut content_lf = String::with_capacity(content.len());
    // `lf_to_orig[i]` is the byte index in `content` corresponding to byte `i`
    // in `content_lf`. For `\r\n`, the `\r` is omitted from `content_lf` and
    // the `\n` maps to the `\r` start so spans end cleanly after `\r\n` when
    // the match includes `\n` and end cleanly before `\r\n` when the match
    // stops right before the line ending.
    let mut lf_to_orig = Vec::with_capacity(content.len() + 1);
    let bytes = content.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'\r' && bytes.get(idx + 1) == Some(&b'\n') {
            lf_to_orig.push(idx);
            content_lf.push('\n');
            idx += 2;
        } else {
            lf_to_orig.push(idx);
            let ch = content[idx..].chars().next().expect("valid utf-8 char");
            for _ in 1..ch.len_utf8() {
                lf_to_orig.push(idx);
            }
            content_lf.push(ch);
            idx += ch.len_utf8();
        }
    }
    lf_to_orig.push(content.len());

    let old_lf = old.replace("\r\n", "\n");
    let new_lf = new.replace("\r\n", "\n");
    let hits: Vec<(usize, usize)> = content_lf
        .match_indices(&old_lf)
        .map(|(start, m)| (start, start + m.len()))
        .collect();
    if hits.is_empty() {
        return LineWindowOutcome::NoMatch;
    }
    if hits.len() > 1 && !all {
        return LineWindowOutcome::Ambiguous(hits.len());
    }

    let fallback_eol = dominant_eol(content);
    let mut out = String::with_capacity(content.len() + new.len());
    let mut orig_cursor = 0usize;
    for (start_lf, end_lf) in hits {
        let orig_start = lf_to_orig[start_lf];
        let orig_end = lf_to_orig[end_lf];
        out.push_str(&content[orig_cursor..orig_start]);
        let matched_slice = &content[orig_start..orig_end];
        let span_eol = if matched_slice.contains("\r\n") {
            "\r\n"
        } else if matched_slice.contains('\n') {
            "\n"
        } else {
            fallback_eol
        };
        if span_eol == "\r\n" {
            out.push_str(&new_lf.replace('\n', "\r\n"));
        } else {
            out.push_str(&new_lf);
        }
        orig_cursor = orig_end;
    }
    out.push_str(&content[orig_cursor..]);
    LineWindowOutcome::Applied(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineMatchMode {
    TrimEnd,
    TrimmedReindent,
}

enum LineWindowOutcome {
    Applied(String),
    Ambiguous(usize),
    NoMatch,
}

fn split_logical_lines(text: &str) -> (Vec<String>, bool) {
    let normalized = text.replace("\r\n", "\n");
    let had_trailing_nl = normalized.ends_with('\n');
    let body = normalized.strip_suffix('\n').unwrap_or(&normalized);
    if body.is_empty() && !had_trailing_nl {
        return (Vec::new(), false);
    }
    let lines = body.split('\n').map(str::to_owned).collect();
    (lines, had_trailing_nl)
}

fn leading_whitespace(line: &str) -> &str {
    let trimmed = line.trim_start();
    &line[..line.len() - trimmed.len()]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IndentShift<'a> {
    Add(&'a str),
    Remove(&'a str),
}

fn line_indent_shift<'a>(actual: &'a str, expected: &'a str) -> Option<IndentShift<'a>> {
    let a = leading_whitespace(actual);
    let e = leading_whitespace(expected);
    if let Some(added) = a.strip_prefix(e) {
        Some(IndentShift::Add(added))
    } else {
        e.strip_prefix(a).map(IndentShift::Remove)
    }
}

fn matches_uniform_reindent(actual_window: &[BorrowedLine<'_>], old_lines: &[String]) -> bool {
    let mut uniform: Option<IndentShift<'_>> = None;
    for (line, expected) in actual_window.iter().zip(old_lines.iter()) {
        let actual = line.text;
        if actual.trim() != expected.trim() {
            return false;
        }
        if actual.trim().is_empty() {
            continue;
        }
        let Some(shift) = line_indent_shift(actual, expected) else {
            return false;
        };
        match uniform {
            None => uniform = Some(shift),
            Some(prev) if prev == shift => {}
            Some(_) => return false,
        }
    }
    uniform.is_some()
}

fn reindent_replacement(
    actual_window: &[BorrowedLine<'_>],
    old_lines: &[String],
    new_lines: &[String],
) -> Option<Vec<String>> {
    let Some(shift) = actual_window
        .iter()
        .zip(old_lines.iter())
        .find(|(a, _)| !a.text.trim().is_empty())
        .and_then(|(a, e)| line_indent_shift(a.text, e))
    else {
        return Some(new_lines.to_vec());
    };
    let mut out = Vec::with_capacity(new_lines.len());
    for line in new_lines {
        if line.trim().is_empty() {
            out.push(String::new());
        } else {
            match shift {
                IndentShift::Add(delta) => out.push(format!("{delta}{line}")),
                IndentShift::Remove(delta) => {
                    // Reject dedent if any non-empty replacement line lacks the
                    // exact leading `delta` prefix, preventing silent relative
                    // indentation corruption in Python/YAML/etc.
                    let stripped = line.strip_prefix(delta)?;
                    out.push(stripped.to_owned());
                }
            }
        }
    }
    Some(out)
}

fn replace_by_line_window(
    content: &str,
    old: &str,
    new: &str,
    all: bool,
    mode: LineMatchMode,
) -> Result<LineWindowOutcome> {
    let (file_lines, layout) = split_borrowed(content);
    let dominant_eol = layout.eol;
    let (old_lines, old_trailing_nl) = split_logical_lines(old);
    if old_lines.is_empty() || old_lines.len() > file_lines.len() {
        return Ok(LineWindowOutcome::NoMatch);
    }
    if mode == LineMatchMode::TrimmedReindent && old_lines.iter().all(|l| l.trim().is_empty()) {
        return Ok(LineWindowOutcome::NoMatch);
    }
    let window = old_lines.len();
    let mut hits = Vec::new();
    let mut i = 0;
    while i + window <= file_lines.len() {
        let slice = &file_lines[i..i + window];
        let matched = match mode {
            LineMatchMode::TrimEnd => slice
                .iter()
                .zip(old_lines.iter())
                .all(|(actual, expected)| actual.text.trim_end() == expected.trim_end()),
            LineMatchMode::TrimmedReindent => matches_uniform_reindent(slice, &old_lines),
        };
        if matched {
            hits.push(i);
            i += if all { window } else { 1 };
        } else {
            i += 1;
        }
    }
    if hits.is_empty() {
        return Ok(LineWindowOutcome::NoMatch);
    }
    if hits.len() > 1 && !all {
        return Ok(LineWindowOutcome::Ambiguous(hits.len()));
    }

    let (raw_new_lines, new_trailing_nl) = split_logical_lines(new);
    let mut out = String::with_capacity(content.len() + new.len());
    let mut cursor = 0usize;
    for hit in hits {
        for line in &file_lines[cursor..hit] {
            out.push_str(line.text);
            out.push_str(line.eol_str());
        }
        let span = &file_lines[hit..hit + window];
        let trailing_eol = span.last().map_or("", |line| line.eol_str());
        let replacement_lines = match mode {
            LineMatchMode::TrimEnd => raw_new_lines.clone(),
            LineMatchMode::TrimmedReindent => {
                let Some(reindented) = reindent_replacement(span, &old_lines, &raw_new_lines)
                else {
                    return Ok(LineWindowOutcome::NoMatch);
                };
                reindented
            }
        };
        if !replacement_lines.is_empty() {
            for (idx, line) in replacement_lines.iter().enumerate() {
                out.push_str(line);
                if idx + 1 < replacement_lines.len() {
                    out.push_str(dominant_eol);
                } else if !trailing_eol.is_empty() || (new_trailing_nl && !old_trailing_nl) {
                    out.push_str(if trailing_eol.is_empty() {
                        dominant_eol
                    } else {
                        trailing_eol
                    });
                }
            }
        }
        cursor = hit + window;
    }
    for line in &file_lines[cursor..] {
        out.push_str(line.text);
        out.push_str(line.eol_str());
    }
    Ok(LineWindowOutcome::Applied(out))
}

fn mismatch_error(content: &str, old: &str, matches: usize, all: bool) -> anyhow::Error {
    let mut hint = String::new();
    if matches == 0
        && let Some(anchor) = old.lines().find(|line| !line.trim().is_empty())
    {
        let mut candidates = content
            .lines()
            .enumerate()
            .filter(|(_, line)| line.trim() == anchor.trim());
        if let Some((index, _)) = candidates.next()
            && candidates.next().is_none()
        {
            let snippet = content
                .lines()
                .skip(index)
                .take(8)
                .map(str::to_owned)
                .collect::<Vec<_>>()
                .join("\n");
            hint = format!(
                " A possible first-line anchor is at line {}. Current source, without line-number prefixes:\n{}",
                index + 1,
                truncate(snippet, 2048)
            );
        }
    }
    let expectation = if all {
        "Old text must match at least once"
    } else {
        "Old text must match exactly once"
    };
    let uniqueness = if matches > 1 {
        " Add surrounding lines to make it unique, or set replace_all when every occurrence should change."
    } else {
        ""
    };
    anyhow::anyhow!(
        "{expectation}; found {matches} matches. File unchanged. Preserve source indentation and actual newlines in old/new; do not copy line-number prefixes. Use a unique exact block.{uniqueness}{hint}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_normalizes_crlf_and_preserves_mixed_line_endings_on_untouched_lines() {
        let content = "line1\r\nline2\r\nline3\r\n";
        let outcome = replace_with_note(content, "line2\nline3", "LINE2\nLINE3", false).unwrap();
        assert_eq!(outcome.content, "line1\r\nLINE2\r\nLINE3\r\n");
        assert_eq!(
            outcome.match_note,
            Some("matched via line-ending normalization")
        );

        // Mixed-EOL file: untouched LF lines stay LF and untouched CRLF lines stay CRLF!
        let mixed = "lf_head\nmid_a\r\nmid_b\r\nlf_tail\n";
        let mixed_out = replace_with_note(mixed, "mid_a\nmid_b", "MID_A\nMID_B", false).unwrap();
        assert_eq!(mixed_out.content, "lf_head\nMID_A\r\nMID_B\r\nlf_tail\n");
    }

    #[test]
    fn replace_tolerates_trailing_whitespace_on_unique_line_match() {
        let content = "fn a() {   \n    let x = 1;  \n}\n";
        let outcome = replace_with_note(
            content,
            "fn a() {\n    let x = 1;\n}",
            "fn a() {\n    let x = 2;\n}",
            false,
        )
        .unwrap();
        assert_eq!(outcome.content, "fn a() {\n    let x = 2;\n}\n");
        assert_eq!(
            outcome.match_note,
            Some("matched via trailing-whitespace tolerance")
        );
    }

    #[test]
    fn replace_realigns_indentation_on_unique_trimmed_block_and_rejects_ambiguous() {
        let content = "mod m {\n    fn target() {\n        let x = 1;\n    }\n}\n";
        let outcome = replace_with_note(
            content,
            "fn target() {\n    let x = 1;\n}",
            "fn target() {\n    let x = 42;\n}",
            false,
        )
        .unwrap();
        assert_eq!(
            outcome.content,
            "mod m {\n    fn target() {\n        let x = 42;\n    }\n}\n"
        );
        assert_eq!(
            outcome.match_note,
            Some("matched via indentation realignment")
        );

        // Ambiguous trimmed match must still fail.
        let dup = "    let x = 1;\n        let x = 1;\n";
        assert!(replace(dup, "let x = 1;", "let x = 2;", false).is_err());
    }

    #[test]
    fn replace_rejects_dedent_when_replacement_lacks_prefix() {
        // File has base indent 0, `old` is over-indented by 4 spaces -> Remove("    ").
        // If `new` contains a line without 4 leading spaces, Tier 4 MUST reject
        // rather than silently corrupting Python/YAML relative indentation.
        let py = "def f():\n    return 1\n";
        let old = "    def f():\n        return 1";
        let bad_new = "    def f():\n  return 2";
        assert!(replace(py, old, bad_new, false).is_err());

        // When every non-empty replacement line DOES carry the 4-space prefix,
        // dedent succeeds cleanly and preserves exact relative indentation.
        let good_new = "    def f():\n        return 2";
        assert_eq!(
            replace(py, old, good_new, false).unwrap(),
            "def f():\n    return 2\n"
        );
    }

    #[test]
    fn replace_all_updates_every_occurrence() {
        let content = "foo bar foo baz foo\n";
        assert_eq!(
            replace(content, "foo", "qux", true).unwrap(),
            "qux bar qux baz qux\n"
        );
    }

    #[test]
    fn read_regular_file_bounded_enforces_size_regular_file_and_symlink_safety() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            read_regular_file_bounded(&dir.path().join("missing.txt"), 16, "symlink", "too big")
                .unwrap()
                .is_none()
        );

        let small = dir.path().join("small.txt");
        std::fs::write(&small, b"hello").unwrap();
        assert_eq!(
            read_regular_file_bounded(&small, 5, "symlink", "too big")
                .unwrap()
                .as_deref(),
            Some(b"hello".as_slice())
        );
        let too_big = read_regular_file_bounded(&small, 4, "symlink", "too big")
            .unwrap_err()
            .to_string();
        assert!(too_big.contains("too big"), "{too_big}");

        let sub = dir.path().join("subdir");
        std::fs::create_dir(&sub).unwrap();
        assert!(
            read_regular_file_bounded(&sub, 16, "symlink", "too big")
                .unwrap_err()
                .to_string()
                .contains("Not a regular file")
        );

        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&small, &link).unwrap();
            assert!(
                read_regular_file_bounded(&link, 16, "symlink rejected", "too big")
                    .unwrap_err()
                    .to_string()
                    .contains("symlink rejected")
            );
        }
    }

    #[test]
    fn writing_a_redaction_marker_over_the_secret_it_hides_is_refused() {
        let current = "API_KEY=sk-abcdefghijklmnopqrstuvwxyz123456\nDEBUG=1\n";
        let shown = crate::security::redact::redact_secrets(current).into_owned();
        assert!(shown.contains("[REDACTED:"), "{shown}");
        let written = shown.replace("DEBUG=1", "DEBUG=0");
        assert!(ensure_no_secret_lost(current.as_bytes(), &written).is_err());
        // The secret kept, or a file about redaction, is an ordinary write.
        let kept = current.replace("DEBUG=1", "DEBUG=0");
        ensure_no_secret_lost(current.as_bytes(), &kept).unwrap();
        ensure_no_secret_lost(b"", "Tools show [REDACTED:key].\n").unwrap();
        ensure_no_secret_lost(b"See [REDACTED:key].\n", "Now [REDACTED:key]!\n").unwrap();
    }

    #[test]
    fn a_rewritten_file_keeps_crlf_only_when_every_line_had_it() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a.txt");
        std::fs::write(&path, "one\r\ntwo\r\n").unwrap();
        assert_eq!(with_crlf_of(&path, "1\n2\n").as_deref(), Some("1\r\n2\r\n"));
        assert_eq!(with_crlf_of(&path, "1\r\n2\n"), None);
        std::fs::write(&path, "one\r\ntwo\n").unwrap();
        assert_eq!(with_crlf_of(&path, "1\n2\n"), None);
    }
}
