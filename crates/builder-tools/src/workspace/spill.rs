//! Spill-to-disk for large tool outputs (> 12 KiB).
//!
//! When shell or search output exceeds [`SPILL_THRESHOLD_BYTES`], the full
//! redacted output is written to `<workspace>/.builder/tool-outputs/<id>.log`
//! (with automatic retention/size caps) and a smart head + tail excerpt is
//! returned alongside the artifact path and total line count so the model can
//! inspect specific slices via `read_file` without losing data or blowing KV
//! context.

use super::managed_dir::{ManagedDir, RetentionCaps};
use anyhow::Result;
use builder_core::text::{clip, excerpt};
use std::path::{Path, PathBuf};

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

const SPILL_DIR: ManagedDir = ManagedDir {
    subdir: "tool-outputs",
    label: "Tool output",
    required_suffix: Some(".log"),
};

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

/// Spill `redacted` to `.builder/tool-outputs/<prefix>-<id>.log` if it exceeds
/// `spill_threshold`, returning an excerpt bounded to `inline_limit` bytes.
///
/// The caller redacts: the text is written to disk as given, so redaction
/// happens exactly once per output however it ends up bounded.
///
/// If `redacted` does not exceed `spill_threshold`, returns `Ok(None)` and does
/// not touch `.builder/`.
pub(crate) fn maybe_spill(
    workspace_root: &Path,
    prefix: &str,
    redacted: &str,
    spill_threshold: usize,
    inline_limit: usize,
) -> Result<Option<SpilledOutput>> {
    if redacted.len() <= spill_threshold {
        return Ok(None);
    }

    let dir = SPILL_DIR.ensure_dir(workspace_root)?;
    let _ = SPILL_DIR.prune(
        workspace_root,
        RetentionCaps {
            max_count: MAX_SPILL_FILES.saturating_sub(1),
            max_bytes: MAX_SPILL_TOTAL_BYTES,
        },
        |_| false,
    );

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
    let (to_write, _) = clip(redacted, MAX_SPILL_FILE_BYTES);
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

/// Build a head + tail excerpt bounded to `inline_limit` bytes, whose marker
/// points at the spilled artifact.
fn build_head_tail_excerpt(
    text: &str,
    inline_limit: usize,
    relative_path: &str,
    total_lines: usize,
    total_bytes: usize,
) -> String {
    let marker = format!(
        "\n[... middle truncated — full output ({total_lines} lines, {total_bytes} bytes) saved to {relative_path}; use read_file with start_line/end_line to inspect ...]\n"
    );
    excerpt(text, inline_limit, &marker).into_owned()
}

/// Validate that a requested read path is a safe spill artifact under
/// `.builder/tool-outputs/<name>.log` and return its canonical path.
pub(crate) fn resolve_spill_read(workspace_root: &Path, relative: &str) -> Result<Option<PathBuf>> {
    let normalized = relative.replace('\\', "/");
    let Some(filename) = SPILL_DIR.strip_relative_prefix(&normalized) else {
        return Ok(None);
    };
    SPILL_DIR
        .resolve_member(workspace_root, filename, true)
        .map(Some)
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
    fn spill_writes_the_text_it_is_given_because_the_caller_redacts() {
        let dir = tempfile::tempdir().unwrap();
        let secret = "sk-ant-api03-secretvalue1234567890";
        let raw = format!("{secret}\n{}", "x".repeat(SPILL_THRESHOLD_BYTES));
        let spilled = maybe_spill(dir.path(), "shell", &raw, SPILL_THRESHOLD_BYTES, 4096)
            .unwrap()
            .expect("should spill");
        let disk = std::fs::read_to_string(dir.path().join(&spilled.relative_path)).unwrap();
        assert_eq!(disk, raw, "spilling must not redact a second time");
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
        let redacted = crate::security::redact::redact_secrets(&raw);
        let spilled = maybe_spill(dir.path(), "shell", &redacted, SPILL_THRESHOLD_BYTES, 4096)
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

    #[test]
    fn spill_pruning_enforces_file_count_cap_and_rejects_symlink_dir() {
        let dir = tempfile::tempdir().unwrap();
        let payload = "x".repeat(SPILL_THRESHOLD_BYTES + 16);
        for i in 0..(MAX_SPILL_FILES + 4) {
            maybe_spill(
                dir.path(),
                &format!("job-{i:02}"),
                &payload,
                SPILL_THRESHOLD_BYTES,
                1024,
            )
            .unwrap()
            .expect("should spill");
        }
        let count = std::fs::read_dir(dir.path().join(TOOL_OUTPUTS_REL_DIR))
            .unwrap()
            .count();
        assert!(
            count <= MAX_SPILL_FILES,
            "expected <= {MAX_SPILL_FILES}, got {count}"
        );

        #[cfg(unix)]
        {
            let link_ws = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(link_ws.path().join(".builder")).unwrap();
            std::os::unix::fs::symlink(outside.path(), link_ws.path().join(TOOL_OUTPUTS_REL_DIR))
                .unwrap();
            assert!(
                maybe_spill(
                    link_ws.path(),
                    "shell",
                    &payload,
                    SPILL_THRESHOLD_BYTES,
                    1024,
                )
                .is_err()
            );
        }
    }
}
