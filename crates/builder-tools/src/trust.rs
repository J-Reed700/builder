//! Workspace trust for workspace-local configuration.
//!
//! `.builder/hooks.toml` and `.builder/mcp.json` make Builder run commands, and
//! the project settings files ([`PROJECT_FILES`]) choose which of the user's
//! profiles a session talks to, so a cloned repository's copies must not take
//! effect on their own. They are honored only for a workspace the user listed
//! in `trusted_workspaces` in the user-global `config.toml`; a workspace cannot
//! grant itself trust because that file lives outside it. This is the one
//! trust check: hooks, MCP servers and project settings all ask it.
//! User-global hooks, MCP servers and settings are unaffected.

use builder_core::config::PROJECT_FILES;
use std::path::{Path, PathBuf};

/// The workspace's own hooks file.
pub const WORKSPACE_HOOKS_FILE: &str = ".builder/hooks.toml";

/// The workspace's own MCP server list.
const WORKSPACE_MCP_FILE: &str = ".builder/mcp.json";

/// Workspace-relative files that need trust before they take effect.
fn workspace_config_files() -> impl Iterator<Item = &'static str> {
    [WORKSPACE_HOOKS_FILE, WORKSPACE_MCP_FILE]
        .into_iter()
        .chain(PROJECT_FILES)
}

/// Whether canonical workspace root `root` appears in `trusted`. Entries are
/// canonicalized before comparing, so symlinks and `..` cannot alias a path;
/// entries that do not exist trust nothing.
pub fn is_trusted(root: &Path, trusted: &[PathBuf]) -> bool {
    trusted
        .iter()
        .filter_map(|entry| entry.canonicalize().ok())
        .any(|entry| entry == root)
}

/// One-line notice naming the untrusted workspace's configuration files that
/// are being ignored and how to trust the workspace; `None` when there are none.
pub fn untrusted_notice(root: &Path) -> Option<String> {
    let present: Vec<&str> = workspace_config_files()
        .filter(|file| std::fs::symlink_metadata(root.join(file)).is_ok())
        .collect();
    (!present.is_empty()).then(|| {
        format!(
            "Ignoring {} in this untrusted workspace; to honor it, add \"{}\" to `trusted_workspaces` in your Builder config.toml.",
            present.join(" and "),
            root.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_compares_canonical_paths() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("repo")).unwrap();
        let root = base.path().join("repo").canonicalize().unwrap();
        let aliased = base.path().join("repo/../repo");
        assert!(is_trusted(&root, &[aliased]));
        assert!(!is_trusted(&root, &[base.path().join("other")]));
        assert!(!is_trusted(&root, &[]));
    }

    #[test]
    fn notice_names_only_files_that_exist() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(untrusted_notice(dir.path()), None);
        std::fs::create_dir(dir.path().join(".builder")).unwrap();
        std::fs::write(dir.path().join(".builder/mcp.json"), "{}").unwrap();
        let notice = untrusted_notice(dir.path()).unwrap();
        assert!(notice.contains(".builder/mcp.json"), "{notice}");
        assert!(!notice.contains("hooks.toml"), "{notice}");
        assert!(notice.contains("trusted_workspaces"), "{notice}");
        assert!(!notice.contains('\n'));
    }

    #[test]
    fn the_notice_covers_the_project_settings_files_too() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".builder")).unwrap();
        for file in PROJECT_FILES {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        let notice = untrusted_notice(dir.path()).unwrap();
        for file in PROJECT_FILES {
            assert!(notice.contains(file), "{file} missing from: {notice}");
        }
        assert!(
            !notice.contains("mcp.json") && !notice.contains("hooks.toml"),
            "{notice}"
        );
    }
}
