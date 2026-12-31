//! Which notes a listing marks stale a person may remove on request, without
//! the waiting periods of [`super::consolidation`].

use super::{MemoryRuntime, evidence::EvidenceStatus};
use builder_core::domain::memory::{EvidenceKind, Memory, MemoryRepository};
use builder_tools::Workspace;
use std::{collections::HashMap, io::ErrorKind};

/// What removing stale notes does with one note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    /// Its evidence checks out, so it is not stale.
    Verified,
    /// Stale, but pinned, a preference or a user's correction: kept.
    Protected,
    /// Stale, but only because a check failed that may work later: kept.
    Unreadable,
    /// Stale because its source changed, was deleted or never existed.
    Removable,
}

pub(super) fn standing(
    store: &dyn MemoryRepository,
    workspace: &Workspace,
    memory: &Memory,
    hashes: &mut HashMap<String, Option<String>>,
) -> Standing {
    match MemoryRuntime::evidence_status(store, workspace, memory, hashes) {
        EvidenceStatus::Verified => Standing::Verified,
        _ if memory.is_protected() => Standing::Protected,
        EvidenceStatus::Stale => Standing::Removable,
        EvidenceStatus::Unverifiable if cannot_recover(store, workspace, memory, hashes) => {
            Standing::Removable
        }
        EvidenceStatus::Unverifiable => Standing::Unreadable,
    }
}

/// Whether an unverifiable note will stay so: it has no evidence at all, or the
/// only thing wrong is that files it cites were deleted. A failed store lookup
/// or a file that exists but cannot be read may be temporary.
fn cannot_recover(
    store: &dyn MemoryRepository,
    workspace: &Workspace,
    memory: &Memory,
    hashes: &HashMap<String, Option<String>>,
) -> bool {
    if memory.evidence.is_empty() {
        return true;
    }
    let events_known = store
        .memory_event_active(&memory.origin_session, memory.origin_seq)
        .is_ok()
        && memory
            .evidence
            .iter()
            .all(|e| store.memory_event_active(&e.session, e.seq).is_ok());
    let mut unread = memory
        .evidence
        .iter()
        .filter(|e| e.kind == EvidenceKind::FileRead)
        .filter(|e| !matches!(hashes.get(&e.path), Some(Some(_))))
        .peekable();
    // With no unread file, it was a store lookup that failed.
    events_known && unread.peek().is_some() && unread.all(|e| is_deleted(workspace, &e.path))
}

/// Whether the file is gone from a folder that is certainly there. A missing or
/// empty folder may be a drive that is not mounted, so that proves nothing.
fn is_deleted(workspace: &Workspace, path: &str) -> bool {
    let path = workspace.root().join(path);
    std::fs::symlink_metadata(&path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
        && path
            .parent()
            .and_then(|folder| std::fs::read_dir(folder).ok())
            .is_some_and(|mut entries| entries.any(|entry| entry.is_ok()))
}
