//! Auto-detection of installed language servers from file paths and workspace markers.

use crate::code::lang;
use std::{collections::HashSet, path::Path};

/// Auto-detected language server invocation for a workspace or file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedServer {
    pub server: String,
    pub args: Vec<String>,
    pub language: &'static str,
}

/// Auto-detect an installed language server for `workspace_root` and optional target `path`.
pub fn detect_server(workspace_root: &Path, path: Option<&Path>) -> Option<DetectedServer> {
    detect_server_with(workspace_root, path, command_on_path)
}

/// Deterministic auto-detection helper accepting a custom binary-availability predicate.
pub fn detect_server_with<F>(
    workspace_root: &Path,
    path: Option<&Path>,
    is_available: F,
) -> Option<DetectedServer>
where
    F: Fn(&str) -> bool,
{
    // Prefer target file extension first, then fall back to workspace markers.
    let mut candidates: Vec<&str> = Vec::new();
    if let Some(family) = path.and_then(lang::lsp_server_family_for_path) {
        candidates.push(family);
    }

    if workspace_root.join("Cargo.toml").is_file() {
        candidates.push("rust");
    }
    if workspace_root.join("pyproject.toml").is_file()
        || workspace_root.join("setup.py").is_file()
        || workspace_root.join("pyrightconfig.json").is_file()
    {
        candidates.push("python");
    }
    if workspace_root.join("package.json").is_file()
        || workspace_root.join("tsconfig.json").is_file()
    {
        candidates.push("typescript");
    }
    if workspace_root.join("go.mod").is_file() {
        candidates.push("go");
    }

    let mut seen = HashSet::new();
    for language in candidates {
        if !seen.insert(language) {
            continue;
        }
        if let Some(detected) = match_available_server(language, &is_available) {
            return Some(detected);
        }
    }
    None
}

fn match_available_server<F>(language: &str, is_available: &F) -> Option<DetectedServer>
where
    F: Fn(&str) -> bool,
{
    match language {
        "rust" if is_available("rust-analyzer") => Some(DetectedServer {
            server: "rust-analyzer".into(),
            args: Vec::new(),
            language: "rust",
        }),
        "python" => {
            if is_available("basedpyright-langserver") {
                return Some(DetectedServer {
                    server: "basedpyright-langserver".into(),
                    args: vec!["--stdio".into()],
                    language: "python",
                });
            }
            if is_available("pyright-langserver") {
                return Some(DetectedServer {
                    server: "pyright-langserver".into(),
                    args: vec!["--stdio".into()],
                    language: "python",
                });
            }
            None
        }
        "typescript" if is_available("typescript-language-server") => Some(DetectedServer {
            server: "typescript-language-server".into(),
            args: vec!["--stdio".into()],
            language: "typescript",
        }),
        "go" if is_available("gopls") => Some(DetectedServer {
            server: "gopls".into(),
            args: Vec::new(),
            language: "go",
        }),
        _ => None,
    }
}

fn command_on_path(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    command_on_path_in(name, &path_var)
}

/// Check whether `name` exists in an absolute directory listed in `path_var`.
/// Empty (`::`) and relative (`.`, `bin`) `PATH` entries are skipped so a
/// binary planted inside an untrusted workspace is never auto-detected.
pub(super) fn command_on_path_in(name: &str, path_var: &std::ffi::OsStr) -> bool {
    for dir in std::env::split_paths(path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return true;
            }
        }
    }
    false
}

pub(super) fn server_matches_language(server: &str, language: &str) -> bool {
    let lower = Path::new(server)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(server)
        .to_ascii_lowercase();
    match language {
        "rust" => lower.contains("rust-analyzer"),
        "python" => lower.contains("pyright") || lower.contains("pylsp") || lower.contains("ruff"),
        "typescript" | "javascript" => lower.contains("typescript") || lower.contains("vtsls"),
        "go" => lower.contains("gopls"),
        "c" | "cpp" => lower.contains("clangd"),
        _ => false,
    }
}
