//! Trust policy evaluation, fingerprinting, per-file change detection, and
//! untrusted workspace notices.

use super::{
    TrustedWorkspace,
    paths::{SKILL_DIRS, assert_gated, gated_files, shell_quote},
    reader::{Gated, holds_a_skill, read_gated},
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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

/// The gated files of one workspace, read once, and what the user's config
/// says about them. See the module doc.
#[derive(Debug, Clone)]
pub struct Gate {
    root: PathBuf,
    /// In [`gated_files`] order; empty for [`Self::unread`].
    files: Vec<(&'static str, Gated)>,
    /// The [`SKILL_DIRS`] that hold a skill.
    skill_dirs: Vec<&'static str>,
    fingerprint: String,
    /// A digest per gated file that is there, as a pin records them.
    digests: BTreeMap<String, String>,
    state: TrustState,
    /// When the state is [`TrustState::Changed`] and the pin recorded its
    /// files: how each differing file changed.
    changes: Option<Vec<String>>,
    /// False for [`Gate::unread`], which can never be trusted or granted.
    read: bool,
}

impl Gate {
    /// Read `root`'s gated files and decide, against `trusted`, whether they
    /// may be honored. `root` is canonicalized.
    pub fn read(root: &Path, trusted: &[TrustedWorkspace]) -> Result<Self> {
        let root = dunce::canonicalize(root).context("Workspace does not exist")?;
        ensure!(root.is_dir(), "Workspace must be a directory");
        let files: Vec<_> = gated_files()
            .map(|relative| (relative, read_gated(&root, relative)))
            .collect();
        let fingerprint = fingerprint_of(&files);
        let digests = digests_of(&files);
        let skill_dirs = SKILL_DIRS
            .into_iter()
            .filter(|dir| holds_a_skill(&root.join(dir)))
            .collect();
        let mut gate = Self {
            root,
            files,
            skill_dirs,
            fingerprint,
            digests,
            state: TrustState::Untrusted,
            changes: None,
            read: true,
        };
        gate.retrust(trusted);
        Ok(gate)
    }

    /// A gate that read nothing and honors nothing, for a workspace whose own
    /// `.builder` configuration is never wanted, such as a subagent's worktree.
    /// It has no fingerprint and cannot be granted.
    pub fn unread(root: &Path) -> Result<Self> {
        let root = dunce::canonicalize(root).context("Workspace does not exist")?;
        ensure!(root.is_dir(), "Workspace must be a directory");
        Ok(Self {
            root,
            files: Vec::new(),
            skill_dirs: Vec::new(),
            fingerprint: String::new(),
            digests: BTreeMap::new(),
            state: TrustState::Untrusted,
            changes: None,
            read: false,
        })
    }

    pub(super) fn is_read(&self) -> bool {
        self.read
    }

    /// The canonical workspace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state(&self) -> TrustState {
        self.state
    }

    /// Whether the gated files may be honored.
    pub fn is_trusted(&self) -> bool {
        self.state.is_trusted()
    }

    /// Decide the state again from the same bytes, against a changed list,
    /// as after a grant. Nothing is read.
    pub fn retrust(&mut self, trusted: &[TrustedWorkspace]) {
        let mut listed = None::<&BTreeMap<String, String>>;
        self.state = TrustState::Untrusted;
        self.changes = None;
        if !self.read {
            return;
        }
        for entry in trusted.iter().filter(|entry| entry.names(&self.root)) {
            match entry {
                TrustedWorkspace::Path(_) => {
                    self.state = TrustState::Trusted;
                    return;
                }
                TrustedWorkspace::Pinned {
                    fingerprint, files, ..
                } => {
                    if *fingerprint == self.fingerprint {
                        self.state = TrustState::Trusted;
                        return;
                    }
                    listed.get_or_insert(files);
                }
            }
        }
        if let Some(files) = listed {
            self.state = TrustState::Changed;
            // A pin from before digests were recorded cannot say which.
            self.changes = (!files.is_empty()).then(|| {
                gated_files()
                    .filter_map(|file| {
                        let how = match (files.get(file), self.digests.get(file)) {
                            (None, Some(_)) => "added",
                            (Some(_), None) => "removed",
                            (Some(old), Some(new)) if old != new => "edited",
                            _ => return None,
                        };
                        Some(format!("{file} ({how})"))
                    })
                    .collect()
            });
        }
    }

    /// The files that differ from the pin this workspace is `Changed` against,
    /// each with how (`added`, `removed` or `edited`); `None` when the state is
    /// not `Changed` or the pin predates per-file digests and cannot say.
    pub fn changes(&self) -> Option<&[String]> {
        self.changes.as_deref()
    }

    /// The entry `builder trust` records for this gate: the workspace pinned to
    /// the fingerprint and per-file digests of the bytes held.
    pub fn pin(&self) -> TrustedWorkspace {
        TrustedWorkspace::Pinned {
            path: self.root.clone(),
            fingerprint: self.fingerprint.clone(),
            files: self.digests.clone(),
        }
    }

    /// SHA-256 over the sorted (relative path, content or absence) pairs of
    /// the gated files as they were read. A file that is added, removed or
    /// edited changes it; an absent file and an empty one differ. Computed
    /// once, from the same bytes the review and the loaders use.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// What was found at gated path `relative`, whether or not it is trusted:
    /// for the review, which shows what trusting would honor.
    pub fn file(&self, relative: &str) -> &Gated {
        assert_gated(relative);
        const ABSENT: &Gated = &Gated::Absent;
        self.files
            .iter()
            .find(|(file, _)| *file == relative)
            .map_or(ABSENT, |(_, found)| found)
    }

    /// `relative` for a loader: what [`Self::file`] found when the workspace
    /// is trusted, and nothing when it is not.
    pub fn honored(&self, relative: &str) -> &Gated {
        assert_gated(relative);
        const ABSENT: &Gated = &Gated::Absent;
        if self.is_trusted() {
            self.file(relative)
        } else {
            ABSENT
        }
    }

    /// The gated files that are there, in [`gated_files`] order.
    pub fn present(&self) -> Vec<&'static str> {
        self.files
            .iter()
            .filter(|(_, found)| found.is_present())
            .map(|(file, _)| *file)
            .collect()
    }

    /// The [`SKILL_DIRS`] that hold a skill, whether or not they are trusted.
    pub fn skill_dirs(&self) -> &[&'static str] {
        &self.skill_dirs
    }

    /// One-line notice naming what is being ignored in a workspace that is not
    /// trusted, its gated files and its skills, and how to trust it; `None`
    /// when it has neither.
    pub fn notice(&self) -> Option<String> {
        let mut ignored = self.present();
        ignored.extend(&self.skill_dirs);
        (!ignored.is_empty() && !self.is_trusted()).then(|| {
            let why = if self.state == TrustState::Changed {
                "changed since you trusted it"
            } else {
                "untrusted"
            };
            let command = match shell_quote(&self.root) {
                Some(path) => format!("run `builder trust {path}`"),
                // A path that cannot be quoted faithfully is not printed as a command.
                None => "run `builder trust` from inside that directory".to_owned(),
            };
            format!(
                "Ignoring {} in this {why} workspace; {command} to honor it.",
                ignored.join(" and "),
            )
        })
    }
}

/// One digest per gated file that is there: the content's SHA-256, or the
/// refusal's fixed code. Not the fingerprint's own stream, so the fingerprint
/// is unchanged.
fn digests_of(files: &[(&'static str, Gated)]) -> BTreeMap<String, String> {
    files
        .iter()
        .filter_map(|(relative, found)| {
            let digest = match found {
                Gated::Absent => return None,
                Gated::Bytes(bytes) => format!("{:x}", Sha256::digest(bytes)),
                Gated::Refused(why) => format!("refused-{}", why.code()),
            };
            Some(((*relative).to_owned(), digest))
        })
        .collect()
}

pub(super) fn fingerprint_of(files: &[(&'static str, Gated)]) -> String {
    let mut sorted: Vec<&(&str, Gated)> = files.iter().collect();
    sorted.sort_unstable_by_key(|(relative, _)| *relative);
    let mut hasher = Sha256::new();
    for (relative, found) in sorted {
        hasher.update((relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        match found {
            Gated::Absent => hasher.update([0]),
            Gated::Bytes(bytes) => {
                hasher.update([1]);
                hasher.update(Sha256::digest(bytes));
            }
            // Its own tag, so no file content can collide with it, and a fixed
            // code, so rewording a message cannot stale a pin.
            Gated::Refused(why) => hasher.update([2, why.code()]),
        }
    }
    format!("{:x}", hasher.finalize())
}
