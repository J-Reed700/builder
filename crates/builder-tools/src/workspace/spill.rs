//! Spill-to-disk for large tool outputs (> 12 KiB).
//!
//! When shell or search output exceeds [`SPILL_THRESHOLD_BYTES`], the full
//! redacted output is written to `<workspace>/.builder/tool-outputs/<id>.log`
//! (with automatic retention/size caps) and a smart head + tail excerpt is
//! returned alongside the artifact path and total line count so the model can
//! inspect specific slices via `read_file` without losing data or blowing KV
//! context.

use crate::redact;
use anyhow::{Result, ensure};
use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

/// Outputs strictly larger than 12 KiB are spilled to `.builder/tool-outputs/`.
pub const SPILL_THRESHOLD_BYTES: usize = 12 * 1024;
/// Maximum size of any single spilled artifact file on disk (4 MiB).
pub const MAX_SPILL_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of spill files retained inside `.builder/tool-outputs/`.
const MAX_SPILL_FILES: usize = 32;
/// Maximum total bytes retained across all spill files (16 MiB).
const MAX_SPILL_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
/// Relative directory inside the workspace where tool output logs are stored.
pub const TOOL_OUTPUTS_REL_DIR: &str = ".builder/tool-outputs";

/// Result of writing a spilled tool output artifact.
#[derive(Debug, Clone)]
pub struct SpilledOutput {
    /// Workspace-relative path (e.g. `.builder/tool-outputs/shell-<id>.log`).
    pub relative_path: String,
    /// Total lines written to the artifact.
    pub total_lines: usize,
    /// Total bytes written to the artifact.
    pub total_bytes: usize,
    /// Bounded head + tail excerpt referencing `relative_path`.
    pub excerpt: String,
}

/// Spill `raw_output` to `.builder/tool-outputs/<prefix>-<id>.log` if its
/// redacted size exceeds `spill_threshold`, returning an excerpt bounded to
/// `inline_limit` bytes.
///
/// If `raw_output` does not exceed `spill_threshold`, returns `Ok(None)` and
/// does not touch `.builder/`.
pub fn maybe_spill(
    workspace_root: &Path,
    prefix: &str,
    raw_output: &str,
    spill_threshold: usize,
    inline_limit: usize,
) -> Result<Option<SpilledOutput>> {
    let redacted = redact::redact_secrets(raw_output);
    if redacted.len() <= spill_threshold {
        return Ok(None);
    }

    let dir = ensure_spill_dir(workspace_root)?;
    prune_spill_dir(&dir)?;

    let safe_prefix: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let safe_prefix = if safe_prefix.is_empty() {
        "output".to_owned()
    } else {
        safe_prefix
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    let filename = format!("{safe_prefix}-{}.log", &id[..12]);
    let full_path = dir.join(&filename);
    let relative_path = format!("{TOOL_OUTPUTS_REL_DIR}/{filename}");

    // Bound disk write to MAX_SPILL_FILE_BYTES on a valid UTF-8 boundary.
    let to_write: &str = if redacted.len() > MAX_SPILL_FILE_BYTES {
        let mut cut = MAX_SPILL_FILE_BYTES;
        while !redacted.is_char_boundary(cut) {
            cut -= 1;
        }
        &redacted[..cut]
    } else {
        &redacted
    };
    std::fs::write(&full_path, to_write.as_bytes())?;

    let total_lines = to_write.lines().count();
    let total_bytes = to_write.len();
    let excerpt = build_head_tail_excerpt(
        to_write,
        inline_limit,
        &relative_path,
        total_lines,
        total_bytes,
    );

    Ok(Some(SpilledOutput {
        relative_path,
        total_lines,
        total_bytes,
        excerpt,
    }))
}

/// Build a smart head + tail excerpt bounded to `inline_limit` bytes.
pub fn build_head_tail_excerpt(
    text: &str,
    inline_limit: usize,
    relative_path: &str,
    total_lines: usize,
    total_bytes: usize,
) -> String {
    let marker = format!(
        "\n[... middle truncated — full output ({total_lines} lines, {total_bytes} bytes) saved to {relative_path}; use read_file with start_line/end_line to inspect ...]\n"
    );
    if text.len() <= inline_limit {
        return text.to_owned();
    }
    let available = inline_limit.saturating_sub(marker.len());
    if available < 64 {
        let mut cut = inline_limit;
        while cut > 0 && !marker.is_char_boundary(cut) {
            cut -= 1;
        }
        return marker[..cut].to_owned();
    }

    let head_budget = available / 2;
    let tail_budget = available - head_budget;

    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    // Snap head to a newline boundary when close so lines stay readable.
    if let Some(nl) = text[..head_end].rfind('\n')
        && nl >= head_budget / 2
    {
        head_end = nl;
    }

    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if let Some(nl) = text[tail_start..].find('\n')
        && nl <= tail_budget / 2
    {
        tail_start = (tail_start + nl + 1).min(text.len());
    }

    if tail_start <= head_end {
        return text.to_owned();
    }

    format!("{}{marker}{}", &text[..head_end], &text[tail_start..])
}

/// Validate that a requested read path is a safe spill artifact under
/// `.builder/tool-outputs/<name>.log` and return its canonical path.
pub(crate) fn resolve_spill_read(workspace_root: &Path, relative: &str) -> Result<Option<PathBuf>> {
    let normalized = relative.replace('\\', "/");
    let Some(filename) = normalized
        .strip_prefix(".builder/tool-outputs/")
        .or_else(|| normalized.strip_prefix("./.builder/tool-outputs/"))
    else {
        return Ok(None);
    };
    ensure!(
        !filename.is_empty()
            && !filename.contains('/')
            && !filename.contains('\\')
            && !filename.contains("..")
            && filename.ends_with(".log")
            && filename
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "Invalid tool output artifact path"
    );
    let builder_dir = workspace_root.join(".builder");
    let spill_dir = builder_dir.join("tool-outputs");
    for p in [&builder_dir, &spill_dir] {
        if let Ok(meta) = std::fs::symlink_metadata(p) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Tool output directory cannot be a symlink"
            );
        }
    }
    let candidate = spill_dir.join(filename);
    if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
        ensure!(
            !meta.file_type().is_symlink(),
            "Tool output artifact cannot be a symlink"
        );
    }
    let canonical = candidate.canonicalize()?;
    let canonical_dir = spill_dir.canonicalize()?;
    ensure!(
        canonical.starts_with(&canonical_dir),
        "Tool output artifact escapes spill directory"
    );
    Ok(Some(canonical))
}

fn ensure_spill_dir(workspace_root: &Path) -> Result<PathBuf> {
    let builder_dir = workspace_root.join(".builder");
    let spill_dir = builder_dir.join("tool-outputs");
    for p in [&builder_dir, &spill_dir] {
        if let Ok(meta) = std::fs::symlink_metadata(p) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Tool output directory cannot be a symlink"
            );
        }
    }
    std::fs::create_dir_all(&spill_dir)?;
    Ok(spill_dir)
}

fn prune_spill_dir(dir: &Path) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    let mut files: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((path, mtime, meta.len()));
        }
    }
    // Sort oldest first.
    files.sort_by_key(|(_, mtime, _)| *mtime);
    let mut total_bytes: u64 = files.iter().map(|(_, _, len)| *len).sum();
    let mut remaining = files.len();

    for (path, _, len) in files {
        if remaining < MAX_SPILL_FILES && total_bytes <= MAX_SPILL_TOTAL_BYTES {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            remaining = remaining.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_outputs_do_not_spill_and_do_not_create_builder_dir() {
        let dir = tempfile::tempdir().unwrap();
        let res = maybe_spill(
            dir.path(),
            "shell",
            "short output",
            SPILL_THRESHOLD_BYTES,
            8192,
        )
        .unwrap();
        assert!(res.is_none());
        assert!(!dir.path().join(".builder").exists());
    }

    #[test]
    fn large_output_spills_redacted_content_and_returns_bounded_excerpt() {
        let dir = tempfile::tempdir().unwrap();
        let mut raw = String::from("HEADER_LINE\n");
        raw.push_str("TOKEN=sk-ant-api03-secretvalue1234567890\n");
        for i in 0..800 {
            raw.push_str(&format!("middle line {i:04} padding padding padding\n"));
        }
        raw.push_str("TAIL_MARKER_LINE\n");
        let spilled = maybe_spill(dir.path(), "shell", &raw, SPILL_THRESHOLD_BYTES, 4096)
            .unwrap()
            .expect("should spill");
        assert!(spilled.excerpt.len() <= 4096, "{}", spilled.excerpt.len());
        assert!(spilled.excerpt.contains("HEADER_LINE"));
        assert!(spilled.excerpt.contains("TAIL_MARKER_LINE"));
        assert!(spilled.excerpt.contains(&spilled.relative_path));
        assert!(spilled.excerpt.contains("middle truncated"));
        assert_eq!(spilled.total_lines, 803);

        let disk = std::fs::read_to_string(dir.path().join(&spilled.relative_path)).unwrap();
        assert!(!disk.contains("sk-ant-api03"));
        assert!(disk.contains("[REDACTED:ANTHROPIC_KEY]"));
        assert!(disk.contains("middle line 0400"));

        // Verify read resolver accepts this artifact and rejects traversal.
        assert!(
            resolve_spill_read(dir.path(), &spilled.relative_path)
                .unwrap()
                .is_some()
        );
        assert!(resolve_spill_read(dir.path(), ".builder/tool-outputs/../hooks.toml").is_err());
        assert!(
            resolve_spill_read(dir.path(), ".builder/write.lock")
                .unwrap()
                .is_none()
        );
    }
}
