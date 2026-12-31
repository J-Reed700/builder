//! Shared discovery, symlink-containment, and display-path helpers for
//! Markdown-based extensions (`skills`, `commands`, and `agents`).

use std::path::{Path, PathBuf};

/// Validate an extension root directory (e.g. `<home>/skills`, `<ws>/.builder/commands`)
/// without following symlinks on either the directory itself or its parent
/// workspace container (`.builder` / `.agents`).
///
/// Returns:
/// - `Ok(Some(canonical_root))` when the directory exists and is safe to scan.
/// - `Ok(None)` when the directory does not exist or is not a directory.
/// - `Err((path, reason))` when a symlinked container or root was rejected.
pub(super) fn validate_extension_root(
    root: &Path,
    workspace_root: Option<&Path>,
    container_label: &str,
    dir_label: &str,
) -> Result<Option<PathBuf>, (PathBuf, String)> {
    if !root.exists() && std::fs::symlink_metadata(root).is_err() {
        return Ok(None);
    }
    if let Some(parent) = root.parent()
        && workspace_root.is_some()
        && let Ok(meta) = std::fs::symlink_metadata(parent)
        && meta.file_type().is_symlink()
    {
        return Err((
            parent.to_path_buf(),
            format!("Skipped symlinked {container_label} container directory"),
        ));
    }
    match std::fs::symlink_metadata(root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err((
                    root.to_path_buf(),
                    format!("Skipped symlinked {dir_label} directory"),
                ));
            }
            if !meta.is_dir() {
                return Ok(None);
            }
        }
        Err(_) => return Ok(None),
    }
    Ok(dunce::canonicalize(root).ok())
}

/// Fail-closed check that `path` canonicalizes inside `canonical_root`.
pub(super) fn is_contained_in(path: &Path, canonical_root: &Path) -> bool {
    dunce::canonicalize(path).is_ok_and(|canon| canon.starts_with(canonical_root))
}

/// Collapse runs of ASCII/Unicode whitespace into single spaces.
pub(super) fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Format a user-facing relative or `~/.config/builder/...` path for an extension file.
pub(super) fn format_display_path(
    file: &Path,
    workspace_root: Option<&Path>,
    is_user_global: bool,
    user_subdir: &str,
    fallback_name: &str,
) -> String {
    if is_user_global {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(fallback_name);
        return format!("~/.config/builder/{user_subdir}/{name}");
    }
    if let Some(ws) = workspace_root
        && let Ok(canon_ws) = dunce::canonicalize(ws)
        && let Ok(rel) = file.strip_prefix(&canon_ws)
    {
        return rel.to_string_lossy().replace('\\', "/");
    }
    file.to_string_lossy().replace('\\', "/")
}
