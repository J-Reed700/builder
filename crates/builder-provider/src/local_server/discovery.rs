//! Pure discovery of the `llama-server` executable and local `.gguf` model files.
//!
//! No processes are spawned and no network calls are made here.

use anyhow::{Result, bail};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Environment variable overriding the `llama-server` executable path.
pub const ENV_LLAMA_SERVER: &str = "BUILDER_LLAMA_SERVER";

#[cfg(windows)]
const BINARY_NAME: &str = "llama-server.exe";
#[cfg(not(windows))]
const BINARY_NAME: &str = "llama-server";

/// Ignore tiny placeholder or corrupt files when scanning user model folders.
const MIN_DISCOVERED_GGUF_BYTES: u64 = 1024 * 1024;
const MAX_SCAN_DEPTH: usize = 4;

/// A local `.gguf` chat model found on disk, with an optional paired vision projector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub path: PathBuf,
    pub name: String,
    pub size_bytes: u64,
    pub mmproj_path: Option<PathBuf>,
}

/// Expand a leading `~/` against the current user's home directory.
#[must_use]
pub fn expand_tilde(path: &Path) -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    expand_tilde_with(path, home.as_deref())
}

pub(crate) fn expand_tilde_with(path: &Path, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path.to_path_buf();
    };
    let text = path.to_string_lossy();
    if text == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// Locate the `llama-server` executable in priority order:
/// 1. Explicit `local_server.binary` setting (fails loudly if configured but missing).
/// 2. `BUILDER_LLAMA_SERVER` environment variable (fails loudly if set but missing).
/// 3. `PATH`.
/// 4. `<data_dir>/bin/llama-server` and standard local install directories.
pub fn resolve_binary(explicit: Option<&Path>, data_dir: Option<&Path>) -> Result<PathBuf> {
    let env_override = std::env::var_os(ENV_LLAMA_SERVER)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let path_env = std::env::var_os("PATH");
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let mut extra_dirs = Vec::new();
    if let Some(dir) = data_dir {
        extra_dirs.push(dir.join("bin"));
    }
    #[cfg(target_os = "macos")]
    {
        extra_dirs.push(PathBuf::from("/opt/homebrew/bin"));
        extra_dirs.push(PathBuf::from("/usr/local/bin"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        extra_dirs.push(PathBuf::from("/usr/local/bin"));
    }
    if let Some(ref home_dir) = home {
        extra_dirs.push(home_dir.join(".local").join("bin"));
    }
    resolve_binary_from(
        explicit,
        env_override.as_deref(),
        path_env.as_deref(),
        &extra_dirs,
        home.as_deref(),
    )
}

pub(crate) fn resolve_binary_from(
    explicit: Option<&Path>,
    env_override: Option<&Path>,
    path_env: Option<&OsStr>,
    extra_dirs: &[PathBuf],
    home: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(path) = explicit {
        let expanded = expand_tilde_with(path, home);
        if is_executable_file(&expanded) {
            return Ok(expanded);
        }
        bail!(
            "Configured local_server.binary is missing or not executable: {}",
            expanded.display()
        );
    }
    if let Some(path) = env_override {
        let expanded = expand_tilde_with(path, home);
        if is_executable_file(&expanded) {
            return Ok(expanded);
        }
        bail!(
            "{ENV_LLAMA_SERVER} points to a missing or non-executable file: {}",
            expanded.display()
        );
    }
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(BINARY_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    for dir in extra_dirs {
        let candidate = dir.join(BINARY_NAME);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    bail!(
        "Could not find `{BINARY_NAME}`. Install llama.cpp (e.g. `brew install llama.cpp`), \
         set `{ENV_LLAMA_SERVER}`, or set `local_server.binary` in config.toml."
    )
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Standard local directories where users keep `.gguf` models.
#[must_use]
pub fn default_model_search_dirs(data_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = data_dir {
        dirs.push(dir.join("models"));
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        dirs.push(home.join("models"));
        dirs.push(home.join("Models"));
        dirs.push(home.join(".cache").join("lm-studio").join("models"));
        dirs.push(home.join(".lmstudio").join("models"));
        #[cfg(target_os = "macos")]
        {
            dirs.push(
                home.join("Library")
                    .join("Application Support")
                    .join("tech.lattice.app")
                    .join("models"),
            );
        }
    }
    dirs
}

/// Scan `dirs` for local `.gguf` chat models, auto-pairing sibling `mmproj` files.
#[must_use]
pub fn discover_gguf_models(dirs: &[PathBuf]) -> Vec<DiscoveredModel> {
    discover_gguf_models_with_min_size(dirs, MIN_DISCOVERED_GGUF_BYTES)
}

pub(crate) fn discover_gguf_models_with_min_size(
    dirs: &[PathBuf],
    min_bytes: u64,
) -> Vec<DiscoveredModel> {
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for dir in dirs {
        if dir.is_dir() {
            scan_dir(dir, 0, min_bytes, &mut seen, &mut models);
        }
    }
    models.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    models
}

fn scan_dir(
    dir: &Path,
    depth: usize,
    min_bytes: u64,
    seen: &mut BTreeSet<PathBuf>,
    out: &mut Vec<DiscoveredModel>,
) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    let mut chat_files = Vec::new();
    let mut mmproj_files = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            subdirs.push(path);
        } else if file_type.is_file() && is_gguf(&path) {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let size = meta.len();
            if size < min_bytes {
                continue;
            }
            if is_mmproj_name(&path) {
                mmproj_files.push(path);
            } else {
                chat_files.push((path, size));
            }
        }
    }
    mmproj_files.sort();
    let paired_mmproj = (chat_files.len() == 1 && mmproj_files.len() == 1)
        .then(|| mmproj_files.first().cloned())
        .flatten();
    for (path, size_bytes) in chat_files {
        let canonical = dunce::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen.insert(canonical) {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap_or("local-model")
            .to_owned();
        out.push(DiscoveredModel {
            path,
            name,
            size_bytes,
            mmproj_path: paired_mmproj.clone(),
        });
    }
    for sub in subdirs {
        scan_dir(&sub, depth + 1, min_bytes, seen, out);
    }
}

fn is_gguf(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
}

fn is_mmproj_name(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.to_ascii_lowercase().contains("mmproj"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(not(unix))]
    fn make_executable(path: &Path) {
        std::fs::write(path, b"stub").unwrap();
    }

    #[test]
    fn expand_tilde_resolves_home_and_preserves_other_paths() {
        let home = Path::new("/tmp/fake-home");
        assert_eq!(
            expand_tilde_with(Path::new("~/models/a.gguf"), Some(home)),
            PathBuf::from("/tmp/fake-home/models/a.gguf")
        );
        assert_eq!(
            expand_tilde_with(Path::new("/abs/a.gguf"), Some(home)),
            PathBuf::from("/abs/a.gguf")
        );
    }

    #[test]
    fn binary_resolution_respects_priority_and_fails_loudly_on_bad_override() {
        let dir = tempfile::tempdir().unwrap();
        let path_bin_dir = dir.path().join("path-bin");
        let extra_bin_dir = dir.path().join("extra-bin");
        std::fs::create_dir_all(&path_bin_dir).unwrap();
        std::fs::create_dir_all(&extra_bin_dir).unwrap();

        let path_bin = path_bin_dir.join(BINARY_NAME);
        let extra_bin = extra_bin_dir.join(BINARY_NAME);
        let explicit_bin = dir.path().join("custom-llama-server");
        make_executable(&path_bin);
        make_executable(&extra_bin);
        make_executable(&explicit_bin);

        // Explicit wins over everything.
        let found = resolve_binary_from(
            Some(&explicit_bin),
            Some(&extra_bin),
            Some(path_bin_dir.as_os_str()),
            std::slice::from_ref(&extra_bin_dir),
            None,
        )
        .unwrap();
        assert_eq!(found, explicit_bin);

        // Missing explicit override fails loudly instead of falling back.
        let missing = dir.path().join("does-not-exist");
        assert!(
            resolve_binary_from(
                Some(&missing),
                None,
                Some(path_bin_dir.as_os_str()),
                &[],
                None,
            )
            .is_err()
        );

        // Env override wins over PATH.
        let found = resolve_binary_from(
            None,
            Some(&extra_bin),
            Some(path_bin_dir.as_os_str()),
            &[],
            None,
        )
        .unwrap();
        assert_eq!(found, extra_bin);

        // PATH wins over extra_dirs.
        let found = resolve_binary_from(
            None,
            None,
            Some(path_bin_dir.as_os_str()),
            std::slice::from_ref(&extra_bin_dir),
            None,
        )
        .unwrap();
        assert_eq!(found, path_bin);

        // Extra dirs work when PATH has nothing.
        let found =
            resolve_binary_from(None, None, None, std::slice::from_ref(&extra_bin_dir), None)
                .unwrap();
        assert_eq!(found, extra_bin);
    }

    #[test]
    fn gguf_discovery_finds_models_and_pairs_sibling_mmproj() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("qwen-vl");
        std::fs::create_dir_all(&nested).unwrap();
        let model = nested.join("qwen3-8b-q4.gguf");
        let mmproj = nested.join("mmproj-qwen3-f16.gguf");
        std::fs::write(&model, vec![0u8; 64]).unwrap();
        std::fs::write(&mmproj, vec![0u8; 64]).unwrap();

        let models = discover_gguf_models_with_min_size(&[dir.path().to_path_buf()], 16);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name, "qwen3-8b-q4");
        assert_eq!(models[0].path, model);
        assert_eq!(models[0].mmproj_path.as_deref(), Some(mmproj.as_path()));
    }
}
