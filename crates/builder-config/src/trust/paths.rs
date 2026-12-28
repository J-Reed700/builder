//! Path gating, lexical normalization, protected git paths, and safe terminal
//! escaping for untrusted workspace content.

use crate::PROJECT_FILES;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

/// The workspace's own hooks file.
pub const HOOKS_FILE: &str = ".builder/hooks.toml";

/// The workspace's own MCP server list.
pub const MCP_FILE: &str = ".builder/mcp.json";

/// Where a workspace keeps skills. A skill is instructions for the model, not
/// something Builder runs, so it is no gated file and a pin does not cover its
/// text; but the model follows it, so only a trusted workspace's skills load.
pub const SKILL_DIRS: [&str; 2] = [".agents/skills", ".builder/skills"];

/// Git paths whose contents git later runs or acts on outside Builder (a hook,
/// `core.fsmonitor` in the config, a filter named by `attributes`). The file
/// tools refuse them ([`is_protected_git_path`]) and the sandbox keeps them
/// read-only. With the sandbox off, a shell command can still edit them.
pub const PROTECTED_GIT_PATHS: &[&str] = &[".git/config", ".git/hooks", ".git/info/attributes"];

/// Workspace-relative files that need trust before they take effect. This is
/// the one list: the gate, the fingerprint, the notice, the review and the
/// sandbox's protected paths all use it.
pub fn gated_files() -> impl Iterator<Item = &'static str> {
    [HOOKS_FILE, MCP_FILE].into_iter().chain(PROJECT_FILES)
}

/// The top-level workspace entries that hold gated files, as
/// `(name, is_directory)`: `.builder` (a directory) and `.builder.toml`. The
/// one derivation the sandbox, the file tools and worktree apply protect.
pub fn gated_top_level() -> BTreeSet<(&'static str, bool)> {
    gated_files()
        .map(|file| match file.split_once('/') {
            Some((top, _)) => (top, true),
            None => (file, false),
        })
        .collect()
}

/// Lexical normalization of a workspace-relative path so `..` segments cannot
/// mask a gated or protected prefix (`foo/../.builder/hooks.toml`).
enum Normalized<'a> {
    Relative(Vec<&'a std::ffi::OsStr>),
    Escapes,
}

fn normalize_relative(relative: &Path) -> Normalized<'_> {
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => parts.push(name),
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Normalized::Escapes;
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Normalized::Escapes;
            }
        }
    }
    Normalized::Relative(parts)
}

/// Whether the workspace-relative `relative` is a gated file, or inside a
/// directory that holds some, so that Builder's own file tools refuse to
/// change what the trust gate reads.
pub fn is_gated_path(relative: &Path) -> bool {
    let parts = match normalize_relative(relative) {
        Normalized::Relative(parts) => parts,
        Normalized::Escapes => return true,
    };
    let Some(first) = parts.first().and_then(|name| name.to_str()) else {
        return false;
    };
    let has_rest = parts.len() > 1;
    // Case is folded on every platform: a volume that ignores case opens
    // `.BUILDER/hooks.toml` as `.builder/hooks.toml`, including a file that
    // does not exist yet, so an exact comparison would let a tool create it.
    gated_top_level()
        .iter()
        .any(|&(name, is_dir)| name.eq_ignore_ascii_case(first) && (is_dir || !has_rest))
}

/// Whether the workspace-relative `relative` is one of [`PROTECTED_GIT_PATHS`]
/// or inside one, comparing names with ASCII case folded.
pub fn is_protected_git_path(relative: &Path) -> bool {
    let parts = match normalize_relative(relative) {
        Normalized::Relative(parts) => parts,
        Normalized::Escapes => return true,
    };
    PROTECTED_GIT_PATHS.iter().any(|protected| {
        let wanted: Vec<&str> = protected.split('/').collect();
        parts.len() >= wanted.len()
            && wanted.iter().zip(&parts).all(|(part, name)| {
                name.to_str()
                    .is_some_and(|name| part.eq_ignore_ascii_case(name))
            })
    })
}

/// A name that is not a gated file is a bug in the caller, not an absent file:
/// it would silently honor nothing.
pub(super) fn assert_gated(relative: &str) {
    assert!(
        gated_files().any(|file| file == relative),
        "{relative} is not a gated file"
    );
}

/// `path` made absolute, with the part that exists resolved through links and
/// the part that does not (a deleted workspace) kept as written, so it can be
/// compared with the canonical path an entry was recorded under.
pub(super) fn absolute_through_existing(path: &Path) -> Option<PathBuf> {
    let path = std::path::absolute(path).ok()?;
    let mut missing = Vec::new();
    let mut existing = path.as_path();
    loop {
        if let Ok(resolved) = dunce::canonicalize(existing) {
            return Some(
                missing
                    .iter()
                    .rev()
                    .fold(resolved, |acc, part| acc.join(part)),
            );
        }
        missing.push(existing.file_name()?);
        existing = existing.parent()?;
    }
}

/// `path` as one shell word in single quotes, so a copied command cannot
/// run anything the path contains. `None` unless every character is plain
/// printable ASCII: a path with anything else cannot be shown and quoted
/// faithfully at once.
pub(super) fn shell_quote(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    text.chars()
        .all(|c| c.is_ascii_graphic() || c == ' ')
        .then(|| format!("'{}'", text.replace('\'', "'\\''")))
}

/// Untrusted text for a terminal, injectively: printable ASCII passes, a
/// backslash is doubled, and every other character (controls, format and
/// bidi characters, combining marks, look-alike spaces, private-use and
/// unassigned characters, and every other non-ASCII character, letters
/// included) is written as `\u{..}`. Nothing in the result can hide, reorder,
/// overlay or erase anything, and the escapes cannot be forged: a real
/// backslash is always doubled.
pub fn escape_untrusted(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            c if c.is_ascii_graphic() || c == ' ' => out.push(c),
            c => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
            }
        }
    }
    out
}
