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

/// Auto-detect an installed language server suitable for automatic background
/// warm-up on edit. Project-scoped servers (`rust-analyzer`, `gopls`, `jdtls`,
/// `csharp-ls`) require a matching workspace project marker so editing a
/// standalone scratch file never spawns a server that cannot initialize.
pub(crate) fn detect_server_for_auto_warmup(
    workspace_root: &Path,
    path: &Path,
) -> Option<DetectedServer> {
    detect_server_for_auto_warmup_with(workspace_root, path, command_on_path)
}

pub(crate) fn detect_server_for_auto_warmup_with<F>(
    workspace_root: &Path,
    path: &Path,
    is_available: F,
) -> Option<DetectedServer>
where
    F: Fn(&str) -> bool,
{
    let family = server_family_for_path(path)?;
    if requires_workspace_marker(family) && !has_workspace_marker(workspace_root, family) {
        return None;
    }
    match_available_server(family, &is_available)
}

fn requires_workspace_marker(family: &str) -> bool {
    matches!(family, "rust" | "go" | "java" | "csharp")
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
    if let Some(family) = path.and_then(server_family_for_path) {
        candidates.push(family);
    }

    for family in [
        "rust",
        "python",
        "typescript",
        "go",
        "c",
        "java",
        "ruby",
        "csharp",
    ] {
        if has_workspace_marker(workspace_root, family) {
            candidates.push(family);
        }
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

fn server_family_for_path(path: &Path) -> Option<&'static str> {
    if let Some(family) = lang::lsp_server_family_for_path(path) {
        return Some(family);
    }
    match lang::language_for_path(path)? {
        "c" | "cpp" => Some("c"),
        "java" => Some("java"),
        "ruby" => Some("ruby"),
        "csharp" => Some("csharp"),
        _ => None,
    }
}

fn has_workspace_marker(workspace_root: &Path, family: &str) -> bool {
    match family {
        "rust" => {
            workspace_root.join("Cargo.toml").is_file()
                || workspace_root.join("rust-project.json").is_file()
        }
        "python" => {
            workspace_root.join("pyproject.toml").is_file()
                || workspace_root.join("setup.py").is_file()
                || workspace_root.join("pyrightconfig.json").is_file()
                || workspace_root.join("ruff.toml").is_file()
                || workspace_root.join(".ruff.toml").is_file()
        }
        "typescript" => {
            workspace_root.join("package.json").is_file()
                || workspace_root.join("tsconfig.json").is_file()
                || workspace_root.join("jsconfig.json").is_file()
        }
        "go" => workspace_root.join("go.mod").is_file(),
        "c" => {
            workspace_root.join("compile_commands.json").is_file()
                || workspace_root.join("CMakeLists.txt").is_file()
                || workspace_root.join(".clangd").is_file()
        }
        "java" => {
            workspace_root.join("pom.xml").is_file()
                || workspace_root.join("build.gradle").is_file()
                || workspace_root.join("build.gradle.kts").is_file()
                || workspace_root.join("settings.gradle").is_file()
                || workspace_root.join("settings.gradle.kts").is_file()
        }
        "ruby" => {
            workspace_root.join("Gemfile").is_file()
                || workspace_root.join(".ruby-version").is_file()
        }
        "csharp" => {
            workspace_root.join("global.json").is_file()
                || has_extension_in_dir(workspace_root, &["csproj", "sln"])
        }
        _ => false,
    }
}

fn has_extension_in_dir(dir: &Path, exts: &[&str]) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten().take(256) {
        let path = entry.path();
        if path.is_file()
            && let Some(ext) = path.extension().and_then(|s| s.to_str())
            && exts.iter().any(|wanted| ext.eq_ignore_ascii_case(wanted))
        {
            return true;
        }
    }
    false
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
            if is_available("ruff") {
                return Some(DetectedServer {
                    server: "ruff".into(),
                    args: vec!["server".into()],
                    language: "python",
                });
            }
            None
        }
        "typescript" => {
            if is_available("vtsls") {
                return Some(DetectedServer {
                    server: "vtsls".into(),
                    args: vec!["--stdio".into()],
                    language: "typescript",
                });
            }
            if is_available("typescript-language-server") {
                return Some(DetectedServer {
                    server: "typescript-language-server".into(),
                    args: vec!["--stdio".into()],
                    language: "typescript",
                });
            }
            None
        }
        "go" if is_available("gopls") => Some(DetectedServer {
            server: "gopls".into(),
            args: Vec::new(),
            language: "go",
        }),
        "c" if is_available("clangd") => Some(DetectedServer {
            server: "clangd".into(),
            args: Vec::new(),
            language: "c",
        }),
        "java" if is_available("jdtls") => Some(DetectedServer {
            server: "jdtls".into(),
            args: Vec::new(),
            language: "java",
        }),
        "ruby" if is_available("ruby-lsp") => Some(DetectedServer {
            server: "ruby-lsp".into(),
            args: Vec::new(),
            language: "ruby",
        }),
        "csharp" if is_available("csharp-ls") => Some(DetectedServer {
            server: "csharp-ls".into(),
            args: Vec::new(),
            language: "csharp",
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
        "java" => lower.contains("jdtls"),
        "ruby" => lower.contains("ruby-lsp"),
        "csharp" => lower.contains("csharp-ls") || lower.contains("omnisharp"),
        _ => false,
    }
}
