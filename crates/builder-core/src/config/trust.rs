//! Workspace trust for workspace-local configuration.
//!
//! The files in [`gated_files`] make Builder run commands (`.builder/hooks.toml`,
//! `.builder/mcp.json`) or choose which of the user's profiles a session talks
//! to ([`PROJECT_FILES`]), so a cloned repository's copies must not take effect
//! on their own. They are honored only for a workspace the user listed in
//! `trusted_workspaces` in the user-global `config.toml`; a workspace cannot
//! grant itself trust because that file lives outside it. [`trust_state`] is
//! the one check: hooks, MCP servers and project settings all ask it, and
//! [`Config::change_trust`] is the one writer behind `builder trust`,
//! `builder untrust`, `/trust` and the prompt at interactive start.
//!
//! An entry is either a plain path (trust by path: whatever the workspace's
//! files say later is honored) or a path with the [`fingerprint`] of the gated
//! files at the time it was granted (trust by content: any change to them is
//! untrusted until the user grants it again). User-global hooks, MCP servers
//! and settings are unaffected.

use super::{Config, ConfigBaseline, PROJECT_FILES};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The workspace's own hooks file.
pub const HOOKS_FILE: &str = ".builder/hooks.toml";

/// The workspace's own MCP server list.
pub const MCP_FILE: &str = ".builder/mcp.json";

/// Workspace-relative files that need trust before they take effect. This is
/// the one list: the gate, the fingerprint, the notice and the review all use it.
pub fn gated_files() -> impl Iterator<Item = &'static str> {
    [HOOKS_FILE, MCP_FILE].into_iter().chain(PROJECT_FILES)
}

/// One `trusted_workspaces` entry. Written as a plain string for a path and as
/// `{ path, fingerprint }` for a pinned one; both are read either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TrustedWorkspace {
    /// Trust by path: the workspace's files are honored whatever they say.
    Path(PathBuf),
    /// Trust by content: honored only while [`fingerprint`] still matches.
    Pinned { path: PathBuf, fingerprint: String },
}

impl TrustedWorkspace {
    pub fn path(&self) -> &Path {
        match self {
            Self::Path(path) | Self::Pinned { path, .. } => path,
        }
    }

    /// Whether this entry names `root`, a canonical workspace root. The entry
    /// is canonicalized first so symlinks and `..` cannot alias a path; an
    /// entry that does not exist names nothing.
    fn names(&self, root: &Path) -> bool {
        self.path().canonicalize().is_ok_and(|path| path == root)
    }
}

/// What the user's config says about a workspace's gated files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustState {
    /// Listed by path, or listed with the fingerprint the files still have.
    Trusted,
    /// Listed with a fingerprint the files no longer have.
    Changed,
    /// Not listed.
    Untrusted,
}

impl TrustState {
    pub fn is_trusted(self) -> bool {
        self == Self::Trusted
    }
}

/// Whether the canonical workspace root `root` may have its gated files
/// honored, according to `trusted`.
pub fn trust_state(root: &Path, trusted: &[TrustedWorkspace]) -> TrustState {
    let mut listed = false;
    for entry in trusted.iter().filter(|entry| entry.names(root)) {
        match entry {
            TrustedWorkspace::Path(_) => return TrustState::Trusted,
            TrustedWorkspace::Pinned {
                fingerprint: pinned,
                ..
            } => {
                if *pinned == fingerprint(root) {
                    return TrustState::Trusted;
                }
                listed = true;
            }
        }
    }
    if listed {
        TrustState::Changed
    } else {
        TrustState::Untrusted
    }
}

/// SHA-256 over the sorted (relative path, content or absence) pairs of
/// `root`'s [`gated_files`]. A file that is added, removed or edited changes
/// it; an absent file and an empty one differ.
pub fn fingerprint(root: &Path) -> String {
    let mut files: Vec<&str> = gated_files().collect();
    files.sort_unstable();
    let mut hasher = Sha256::new();
    for relative in files {
        hasher.update((relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        match content_digest(&root.join(relative)) {
            Some(digest) => {
                hasher.update([1]);
                hasher.update(digest);
            }
            None => hasher.update([0]),
        }
    }
    format!("{:x}", hasher.finalize())
}

/// The digest of a file's bytes, streamed so a huge file costs no memory;
/// `None` when there is no such file. A file that exists but cannot be read
/// digests its error kind instead, so it differs from an absent file.
fn content_digest(path: &Path) -> Option<[u8; 32]> {
    let opened = std::fs::File::open(path);
    let mut hasher = Sha256::new();
    match opened.and_then(|mut file| std::io::copy(&mut file, &mut hasher)) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return None,
        Err(error) => hasher.update(format!("unreadable: {:?}", error.kind())),
    }
    Some(hasher.finalize().into())
}

/// The gated files `root` has, in [`gated_files`] order.
pub fn present_files(root: &Path) -> Vec<&'static str> {
    gated_files()
        .filter(|file| std::fs::symlink_metadata(root.join(file)).is_ok())
        .collect()
}

/// One-line notice naming the gated files of a workspace that is not trusted
/// that are being ignored, and how to trust it; `None` when there are none.
pub fn untrusted_notice(root: &Path, state: TrustState) -> Option<String> {
    let present = present_files(root);
    (!present.is_empty() && !state.is_trusted()).then(|| {
        let why = if state == TrustState::Changed {
            "changed since you trusted it"
        } else {
            "untrusted"
        };
        format!(
            "Ignoring {} in this {why} workspace; run `builder trust \"{}\"` to honor it.",
            present.join(" and "),
            root.display()
        )
    })
}

/// What [`Config::change_trust`] does to a workspace's entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustChange<'a> {
    /// Record the workspace with the fingerprint its files have now. When
    /// `reviewed` is the fingerprint of the files the user was shown, the
    /// grant fails if they have changed since, so trust never covers contents
    /// that were not reviewed.
    Grant { reviewed: Option<&'a str> },
    /// Remove the workspace's entry, whatever kind it is.
    Revoke,
}

impl Config {
    /// Grant or revoke trust for the workspace at `workspace`: the one writer
    /// of `trusted_workspaces`. A grant records the canonical path with the
    /// fingerprint its files have, taken under the config lock so it is their
    /// state at the moment of writing, and replaces any entry that names the
    /// same workspace. Returns whether the workspace already had an entry.
    pub fn change_trust(
        &mut self,
        home: &Path,
        baseline: Option<&mut ConfigBaseline>,
        workspace: &Path,
        change: TrustChange<'_>,
    ) -> Result<bool> {
        let root = workspace
            .canonicalize()
            .with_context(|| format!("Workspace {} does not exist", workspace.display()))?;
        ensure!(root.is_dir(), "Workspace must be a directory");
        self.update(home, baseline, |latest| {
            let before = latest.trusted_workspaces.len();
            latest
                .trusted_workspaces
                .retain(|entry| !entry.names(&root));
            let had_entry = latest.trusted_workspaces.len() != before;
            if let TrustChange::Grant { reviewed } = change {
                let current = fingerprint(&root);
                ensure!(
                    reviewed.is_none_or(|shown| shown == current),
                    "The files changed while you were reviewing them; nothing was trusted"
                );
                latest.trusted_workspaces.push(TrustedWorkspace::Pinned {
                    fingerprint: current,
                    path: root,
                });
            }
            Ok(had_entry)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (relative, content) in files {
            let path = dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        dir
    }

    fn pinned(root: &Path) -> Vec<TrustedWorkspace> {
        vec![TrustedWorkspace::Pinned {
            path: root.to_owned(),
            fingerprint: fingerprint(root),
        }]
    }

    #[test]
    fn the_fingerprint_is_stable_and_follows_every_gated_file_being_added_or_removed() {
        let dir = workspace_with(&[]);
        let empty = fingerprint(dir.path());
        assert_eq!(empty, fingerprint(dir.path()));
        for file in gated_files() {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x").unwrap();
            assert_ne!(empty, fingerprint(dir.path()), "adding {file}");
            std::fs::remove_file(&path).unwrap();
            assert_eq!(empty, fingerprint(dir.path()), "removing {file}");
        }
    }

    #[test]
    fn an_edit_an_empty_file_and_a_removal_all_differ() {
        let dir = workspace_with(&[(MCP_FILE, "{}")]);
        let original = fingerprint(dir.path());
        std::fs::write(dir.path().join(MCP_FILE), "{ }").unwrap();
        let edited = fingerprint(dir.path());
        std::fs::write(dir.path().join(MCP_FILE), "").unwrap();
        let empty = fingerprint(dir.path());
        std::fs::remove_file(dir.path().join(MCP_FILE)).unwrap();
        let absent = fingerprint(dir.path());
        let all = [original, edited, empty, absent];
        for (index, digest) in all.iter().enumerate() {
            assert!(
                !all[..index].contains(digest),
                "{index} repeats an earlier state"
            );
        }
    }

    #[test]
    fn the_same_content_in_a_different_file_is_a_different_fingerprint() {
        let hooks = workspace_with(&[(HOOKS_FILE, "x")]);
        let mcp = workspace_with(&[(MCP_FILE, "x")]);
        assert_ne!(fingerprint(hooks.path()), fingerprint(mcp.path()));
    }

    #[test]
    fn files_outside_the_gate_do_not_change_the_fingerprint() {
        let dir = workspace_with(&[(HOOKS_FILE, "a")]);
        let before = fingerprint(dir.path());
        std::fs::write(dir.path().join("README.md"), "hello").unwrap();
        std::fs::write(dir.path().join(".builder/notes.txt"), "hello").unwrap();
        assert_eq!(before, fingerprint(dir.path()));
    }

    #[test]
    fn a_plain_path_trusts_by_path_whatever_the_files_say() {
        let dir = workspace_with(&[(HOOKS_FILE, "a")]);
        let root = dir.path().canonicalize().unwrap();
        let by_path = vec![TrustedWorkspace::Path(root.clone())];
        assert_eq!(trust_state(&root, &by_path), TrustState::Trusted);
        std::fs::write(root.join(HOOKS_FILE), "rewritten").unwrap();
        assert_eq!(trust_state(&root, &by_path), TrustState::Trusted);
    }

    #[test]
    fn a_pinned_entry_is_untrusted_once_the_files_change_and_trusted_again_on_revert() {
        let dir = workspace_with(&[(HOOKS_FILE, "a")]);
        let root = dir.path().canonicalize().unwrap();
        let entries = pinned(&root);
        assert_eq!(trust_state(&root, &entries), TrustState::Trusted);
        std::fs::write(root.join(HOOKS_FILE), "b").unwrap();
        assert_eq!(trust_state(&root, &entries), TrustState::Changed);
        std::fs::write(root.join(HOOKS_FILE), "a").unwrap();
        assert_eq!(trust_state(&root, &entries), TrustState::Trusted);
        std::fs::write(root.join(".builder.toml"), "").unwrap();
        assert_eq!(trust_state(&root, &entries), TrustState::Changed);
    }

    #[test]
    fn a_workspace_that_is_not_listed_is_untrusted_and_entries_compare_canonically() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("repo")).unwrap();
        let root = base.path().join("repo").canonicalize().unwrap();
        let aliased = TrustedWorkspace::Path(base.path().join("repo/../repo"));
        assert_eq!(trust_state(&root, &[aliased]), TrustState::Trusted);
        let elsewhere = TrustedWorkspace::Path(base.path().join("other"));
        assert_eq!(trust_state(&root, &[elsewhere]), TrustState::Untrusted);
        assert_eq!(trust_state(&root, &[]), TrustState::Untrusted);
    }

    #[test]
    fn plain_and_pinned_entries_read_and_write_in_one_list() {
        let source = "trusted_workspaces = [\"/work/a\", { path = \"/work/b\", fingerprint = \"abc\" }]\ndefault_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n";
        let config: Config = toml::from_str(source).unwrap();
        assert_eq!(
            config.trusted_workspaces,
            [
                TrustedWorkspace::Path("/work/a".into()),
                TrustedWorkspace::Pinned {
                    path: "/work/b".into(),
                    fingerprint: "abc".into()
                },
            ]
        );
        let written = toml::to_string_pretty(&config).unwrap();
        let again: Config = toml::from_str(&written).unwrap();
        assert_eq!(again.trusted_workspaces, config.trusted_workspaces);
        assert!(written.contains("\"/work/a\""), "{written}");
    }

    #[test]
    fn granting_and_revoking_round_trip_through_the_config_file() {
        let home = tempfile::tempdir().unwrap();
        let workspace = workspace_with(&[(HOOKS_FILE, "a")]);
        let root = workspace.path().canonicalize().unwrap();
        let mut config = Config::default();
        config.save(home.path()).unwrap();
        let (_, mut baseline) = Config::load_with_baseline(home.path()).unwrap();

        let had = config
            .change_trust(
                home.path(),
                Some(&mut baseline),
                &root,
                TrustChange::Grant { reviewed: None },
            )
            .unwrap();
        assert!(!had);
        let saved = Config::load(home.path()).unwrap();
        assert_eq!(saved.trusted_workspaces, pinned(&root));
        assert_eq!(config.trusted_workspaces, pinned(&root));

        // Granting again replaces the entry, and a plain path for the same
        // workspace is replaced by the pinned one.
        std::fs::write(root.join(HOOKS_FILE), "b").unwrap();
        config
            .update(home.path(), Some(&mut baseline), |latest| {
                latest
                    .trusted_workspaces
                    .push(TrustedWorkspace::Path(root.clone()));
                Ok(())
            })
            .unwrap();
        assert!(
            config
                .change_trust(
                    home.path(),
                    Some(&mut baseline),
                    &root,
                    TrustChange::Grant { reviewed: None }
                )
                .unwrap()
        );
        let saved = Config::load(home.path()).unwrap();
        assert_eq!(saved.trusted_workspaces, pinned(&root));
        assert_eq!(
            trust_state(&root, &saved.trusted_workspaces),
            TrustState::Trusted
        );

        assert!(
            config
                .change_trust(home.path(), Some(&mut baseline), &root, TrustChange::Revoke)
                .unwrap()
        );
        assert!(
            Config::load(home.path())
                .unwrap()
                .trusted_workspaces
                .is_empty()
        );
        assert!(
            !config
                .change_trust(home.path(), Some(&mut baseline), &root, TrustChange::Revoke)
                .unwrap()
        );
    }

    #[test]
    fn a_grant_for_reviewed_contents_fails_when_they_changed_since() {
        let home = tempfile::tempdir().unwrap();
        let workspace = workspace_with(&[(HOOKS_FILE, "benign")]);
        let root = workspace.path().canonicalize().unwrap();
        let mut config = Config::default();
        let reviewed = fingerprint(&root);
        std::fs::write(root.join(HOOKS_FILE), "swapped").unwrap();
        let error = config
            .change_trust(
                home.path(),
                None,
                &root,
                TrustChange::Grant {
                    reviewed: Some(&reviewed),
                },
            )
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("changed while you were reviewing"),
            "{error:#}"
        );
        assert!(config.trusted_workspaces.is_empty());
        assert!(!home.path().join("config.toml").exists());

        std::fs::write(root.join(HOOKS_FILE), "benign").unwrap();
        config
            .change_trust(
                home.path(),
                None,
                &root,
                TrustChange::Grant {
                    reviewed: Some(&reviewed),
                },
            )
            .unwrap();
        assert_eq!(config.trusted_workspaces, pinned(&root));
    }

    #[test]
    fn trust_for_a_workspace_that_does_not_exist_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let error = config
            .change_trust(
                home.path(),
                None,
                &home.path().join("missing"),
                TrustChange::Grant { reviewed: None },
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("does not exist"), "{error:#}");
        assert!(!home.path().join("config.toml").exists());
    }

    #[test]
    fn the_notice_names_the_present_files_the_cause_and_builder_trust() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(untrusted_notice(root, TrustState::Untrusted), None);
        let dir = workspace_with(&[(MCP_FILE, "{}")]);
        let root = dir.path();
        let notice = untrusted_notice(root, TrustState::Untrusted).unwrap();
        assert!(
            notice.contains(MCP_FILE) && !notice.contains("hooks.toml"),
            "{notice}"
        );
        assert!(notice.contains("builder trust"), "{notice}");
        assert!(notice.contains("untrusted workspace"), "{notice}");
        assert!(!notice.contains('\n'));
        let changed = untrusted_notice(root, TrustState::Changed).unwrap();
        assert!(
            changed.contains("changed since you trusted it"),
            "{changed}"
        );
        assert_eq!(untrusted_notice(root, TrustState::Trusted), None);
    }

    #[test]
    fn the_notice_covers_the_project_settings_files_too() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".builder")).unwrap();
        for file in PROJECT_FILES {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        let notice = untrusted_notice(dir.path(), TrustState::Untrusted).unwrap();
        for file in PROJECT_FILES {
            assert!(notice.contains(file), "{file} missing from: {notice}");
        }
        assert!(
            !notice.contains("mcp.json") && !notice.contains("hooks.toml"),
            "{notice}"
        );
    }
}
