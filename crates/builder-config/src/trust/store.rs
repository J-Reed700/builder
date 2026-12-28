//! Trust store entries, custom TOML deserialization, and persistence through
//! [`Config::change_trust`].

use super::{Gate, paths::absolute_through_existing};
use crate::{Config, ConfigBaseline};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One `trusted_workspaces` entry. Written as a plain string for a path and as
/// `{ path, fingerprint }` for a pinned one; both are read either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum TrustedWorkspace {
    /// Trust by path: the workspace's files are honored whatever they say.
    Path(PathBuf),
    /// Trust by content: honored only while `fingerprint` still matches.
    /// `files` has a digest per gated file that was there when it was pinned,
    /// so a later review can say which files changed; a pin written before
    /// that has none (it still verifies, by `fingerprint`, and says only that
    /// something changed).
    Pinned {
        path: PathBuf,
        fingerprint: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        files: BTreeMap<String, String>,
    },
}

/// Read by hand rather than as an untagged enum, so a mistyped entry is an
/// error that says which entry and what it lacks instead of "data did not
/// match any variant".
impl<'de> Deserialize<'de> for TrustedWorkspace {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, Visitor};

        struct Entry;
        impl<'de> Visitor<'de> for Entry {
            type Value = TrustedWorkspace;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a path string or { path, fingerprint, files }")
            }

            fn visit_str<E: Error>(self, path: &str) -> Result<Self::Value, E> {
                Ok(TrustedWorkspace::Path(path.into()))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let (mut path, mut fingerprint) = (None::<PathBuf>, None::<String>);
                let mut files = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "path" => path = Some(map.next_value()?),
                        "fingerprint" => fingerprint = Some(map.next_value()?),
                        "files" => files = map.next_value()?,
                        other => {
                            return Err(A::Error::custom(format!(
                                "a trusted_workspaces entry has the unknown key `{other}`; \
                                 it takes `path`, `fingerprint` and `files`"
                            )));
                        }
                    }
                }
                let Some(path) = path else {
                    return Err(A::Error::custom(
                        "a trusted_workspaces entry in table form needs a `path`",
                    ));
                };
                let Some(fingerprint) = fingerprint else {
                    return Err(A::Error::custom(format!(
                        "the trusted_workspaces entry for {} is missing `fingerprint`; \
                         write the path alone to trust it by path, or run `builder trust` \
                         to pin it",
                        path.display()
                    )));
                };
                Ok(TrustedWorkspace::Pinned {
                    path,
                    fingerprint,
                    files,
                })
            }
        }
        deserializer.deserialize_any(Entry)
    }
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
    pub(crate) fn names(&self, root: &Path) -> bool {
        dunce::canonicalize(self.path()).is_ok_and(|path| path == root)
    }
}

/// What [`Config::change_trust`] does.
#[derive(Debug, Clone, Copy)]
pub enum TrustChange<'a> {
    /// Record the gate's workspace pinned to the fingerprint of the bytes the
    /// gate holds: the bytes that were shown and are being loaded, so trust
    /// never covers contents that were not reviewed. Files that changed since
    /// the gate read them are untrusted at the next start, not trusted now.
    Grant(&'a Gate),
    /// Remove the workspace's entry, whatever kind it is. The directory need
    /// not exist, so an entry for a deleted workspace can be removed.
    Revoke(&'a Path),
}

impl Config {
    /// Grant or revoke trust: the one writer of `trusted_workspaces`. A grant
    /// replaces any entry that names the same workspace. Returns whether the
    /// workspace already had an entry, and the flush warning
    /// [`Config::update`] returns.
    pub fn change_trust(
        &mut self,
        home: &Path,
        baseline: Option<&mut ConfigBaseline>,
        change: TrustChange<'_>,
    ) -> Result<(bool, Option<String>)> {
        let (root, literal) = match change {
            TrustChange::Grant(gate) => {
                ensure!(
                    gate.is_read(),
                    "That workspace's files were not read, so there is nothing to trust"
                );
                (Some(gate.root().to_owned()), None)
            }
            TrustChange::Revoke(workspace) => (
                dunce::canonicalize(workspace).ok(),
                absolute_through_existing(workspace),
            ),
        };
        self.update(home, baseline, |latest| {
            let before = latest.trusted_workspaces.len();
            latest.trusted_workspaces.retain(|entry| {
                let by_root = root.as_deref().is_some_and(|root| entry.names(root));
                let by_text =
                    literal.is_some() && absolute_through_existing(entry.path()) == literal;
                !(by_root || by_text)
            });
            let had_entry = latest.trusted_workspaces.len() != before;
            if let TrustChange::Grant(gate) = change {
                latest.trusted_workspaces.push(gate.pin());
            }
            Ok(had_entry)
        })
    }
}
