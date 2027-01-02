//! The one place memory is read and changed on a person's behalf: `builder
//! memory`, the REPL `/memory`, the full-screen manager and the remote routes
//! all call this, so a rule such as "forgetting an `@user` note must name that
//! scope" cannot differ between them.
//!
//! The agent's own memory tools write findings with evidence and are not part
//! of it; everything here is a person's action.

use super::{
    ConsolidationPolicy, ConsolidationReport, MemoryRuntime, consolidation,
    stale::{Standing, standing},
};
use builder_core::domain::memory::{
    EvidenceKind, Memory, MemoryKind, MemoryRepository, RevisionConflict,
};
use builder_tools::Workspace;
use chrono::Utc;
use serde::Serialize;
use serde_json::Value;
use std::{collections::HashMap, fmt};

/// Longest note key, in bytes. The store enforces the same limit.
pub const KEY_LIMIT: usize = 100;
/// Longest note text, in bytes. The store enforces the same limit.
pub const TEXT_LIMIT: usize = 1600;

/// Where a note lives. `User` notes follow the person into every workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Project,
    User,
}

impl Scope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "@user",
        }
    }

    /// `--user` on the command line and in `/memory`.
    pub fn from_user_flag(user: bool) -> Self {
        if user { Self::User } else { Self::Project }
    }
}

#[derive(Debug)]
pub enum MemoryError {
    /// No active note has this key in this scope.
    NotFound {
        scope: Scope,
        key: String,
    },
    Empty(&'static str),
    TooLong {
        field: &'static str,
        limit: usize,
    },
    InvalidKind(String),
    /// The note changed since it was read; read it again.
    Conflict(String),
    Store(anyhow::Error),
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { scope, key } => {
                write!(f, "Memory not found: '{key}' in {} scope", scope.label())
            }
            Self::Empty(field) => write!(f, "Memory {field} cannot be empty"),
            Self::TooLong { field, limit } => {
                write!(f, "Memory {field} must be at most {limit} bytes")
            }
            Self::InvalidKind(kind) => {
                write!(
                    f,
                    "Memory kind must be 'finding' or 'preference', got '{kind}'"
                )
            }
            Self::Conflict(message) => f.write_str(message),
            Self::Store(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for MemoryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<anyhow::Error> for MemoryError {
    fn from(error: anyhow::Error) -> Self {
        // A lost race comes back as the domain's RevisionConflict, under any
        // context added on the way; callers can act on this variant.
        if error.downcast_ref::<RevisionConflict>().is_some() {
            Self::Conflict(error.to_string())
        } else {
            Self::Store(error)
        }
    }
}

/// A note as shown to a person: the stored record plus its confidence now.
#[derive(Debug, Clone)]
pub struct Entry {
    pub scope: Scope,
    pub memory: Memory,
    /// Decayed by the TTL rule consolidation prunes by, in `0.0..=1.0`.
    pub confidence: f32,
}

impl Entry {
    pub fn percent(&self) -> usize {
        (self.confidence * 100.0).round().clamp(0.0, 100.0) as usize
    }

    pub fn evidence_kind(&self) -> Option<EvidenceKind> {
        strongest_evidence(&self.memory)
    }
}

/// The stored kind of the evidence that carries the most weight: the user's
/// own words, then a resolved shell failure, then a file read.
pub fn strongest_evidence(memory: &Memory) -> Option<EvidenceKind> {
    [
        EvidenceKind::UserCorrection,
        EvidenceKind::ShellResolution,
        EvidenceKind::FileRead,
    ]
    .into_iter()
    .find(|kind| memory.evidence.iter().any(|e| e.kind == *kind))
}

/// The name a person or client sees for an evidence kind.
pub fn evidence_name(kind: EvidenceKind) -> &'static str {
    match kind {
        EvidenceKind::FileRead => "file",
        EvidenceKind::ShellResolution => "command",
        EvidenceKind::UserCorrection => "user",
    }
}

pub fn kind_name(kind: MemoryKind) -> &'static str {
    match kind {
        MemoryKind::Finding => "finding",
        MemoryKind::Preference => "preference",
    }
}

pub fn parse_kind(raw: &str) -> Result<MemoryKind, MemoryError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "finding" => Ok(MemoryKind::Finding),
        "preference" => Ok(MemoryKind::Preference),
        _ => Err(MemoryError::InvalidKind(raw.trim().to_owned())),
    }
}

/// Whether `c` still fits in `buffer` under a byte `limit`.
pub fn fits(buffer: &str, c: char, limit: usize) -> bool {
    buffer.len() + c.len_utf8() <= limit
}

/// What a search found.
#[derive(Debug, Clone)]
pub struct SearchResult {
    pub retrieval: String,
    pub notes: Vec<Found>,
    /// The retrieval result as the agent's own `memory_search` returns it.
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub enum Found {
    /// The cited sources still match.
    Fresh(Box<Memory>),
    /// A location lead only: a cited file changed or its event was rewound.
    Stale {
        key: String,
        revision: i64,
        paths: Vec<String>,
    },
}

impl SearchResult {
    fn parse(raw: Value) -> Self {
        let notes = raw["notes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|note| {
                if let Some(memory) = note.get("memory") {
                    return serde_json::from_value(memory.clone())
                        .ok()
                        .map(|memory| Found::Fresh(Box::new(memory)));
                }
                Some(Found::Stale {
                    key: note["key"].as_str()?.to_owned(),
                    revision: note["revision"].as_i64().unwrap_or(0),
                    paths: note["paths"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|path| path.as_str().map(str::to_owned))
                        .collect(),
                })
            })
            .collect();
        Self {
            retrieval: raw["retrieval"].as_str().unwrap_or("lexical").to_owned(),
            notes,
            raw,
        }
    }
}

/// Every action on stored notes. Implemented over the store by
/// [`StoreMemories`]; the manager takes this so it never touches storage.
///
/// This is a service a person drives, not the storage port: it speaks in
/// [`Scope`]s and [`Entry`]s, validates text, and reports [`MemoryError`]s
/// a person can act on, all on top of
/// [`MemoryRepository`].
pub trait Memories {
    fn list(&self, scope: Scope) -> Result<Vec<Entry>, MemoryError>;
    fn get(&self, scope: Scope, key: &str, revision: Option<i64>) -> Result<Entry, MemoryError>;
    /// Save an explicit `@user` preference; the same key revises it.
    fn remember(&mut self, key: &str, text: &str) -> Result<Memory, MemoryError>;
    /// Pin or unpin a note. A note already in that state is returned as is.
    fn set_pinned(&mut self, scope: Scope, key: &str, pinned: bool) -> Result<Memory, MemoryError>;
    /// Remove a note from retrieval, retaining its audit history. Returns the
    /// revision that was forgotten.
    fn forget(&mut self, scope: Scope, key: &str) -> Result<Memory, MemoryError>;
    /// Merge duplicates and prune stale project notes.
    fn consolidate(&mut self) -> Result<ConsolidationReport, MemoryError>;
}

/// What [`StoreMemories::remove_stale`] did, and the stale notes it kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StaleRemoval {
    pub removed: usize,
    /// Pinned notes and the user's corrections.
    pub kept_protected: usize,
    /// Notes whose source could not be read, which may be temporary.
    pub kept_unreadable: usize,
    /// Notes that changed, or were pinned, while this ran.
    pub kept_changed: usize,
}

/// [`Memories`] over any memory repository, for one workspace.
pub struct StoreMemories<'a> {
    store: &'a mut dyn MemoryRepository,
    workspace: &'a Workspace,
}

impl<'a> StoreMemories<'a> {
    pub fn new(store: &'a mut dyn MemoryRepository, workspace: &'a Workspace) -> Self {
        Self { store, workspace }
    }

    fn scope_name(&self, scope: Scope) -> String {
        match scope {
            Scope::Project => MemoryRuntime::scope(self.workspace),
            Scope::User => "@user".into(),
        }
    }

    pub fn counts(&self) -> Result<(usize, usize), MemoryError> {
        Ok((
            self.store
                .memory_list(&self.scope_name(Scope::Project))?
                .len(),
            self.store.memory_list("@user")?.len(),
        ))
    }

    /// Search the notes of `scope` the way `builder memory search` does.
    pub async fn search(
        &self,
        runtime: &MemoryRuntime,
        scope: Scope,
        query: &str,
    ) -> Result<SearchResult, MemoryError> {
        Ok(SearchResult::parse(
            runtime
                .search_scope(self.store, self.workspace, &self.scope_name(scope), query)
                .await?,
        ))
    }

    /// The keys among `entries` whose cited sources no longer match: the check
    /// a search applies to each note it returns, applied to a plain listing.
    pub fn stale_keys(&self, entries: &[Entry]) -> Vec<String> {
        let mut hashes = HashMap::new();
        entries
            .iter()
            .filter(|entry| {
                !MemoryRuntime::fresh(self.store, self.workspace, &entry.memory, &mut hashes)
            })
            .map(|entry| entry.memory.key.clone())
            .collect()
    }

    /// How many of `entries` [`Self::remove_stale`] would remove now.
    pub fn removable_stale(&self, entries: &[Entry]) -> usize {
        let mut hashes = HashMap::new();
        entries
            .iter()
            .filter(|entry| {
                standing(self.store, self.workspace, &entry.memory, &mut hashes)
                    == Standing::Removable
            })
            .count()
    }

    /// Forget the project notes that are stale now, without the waiting
    /// periods consolidation has. Protected notes stay, and so do notes whose
    /// check failed for a reason that may pass. `confirmed` is the number the
    /// person agreed to: if more are stale by now, nothing is removed.
    pub fn remove_stale(&mut self, confirmed: usize) -> Result<StaleRemoval, MemoryError> {
        let mut report = StaleRemoval::default();
        let mut removable = Vec::new();
        let mut hashes = HashMap::new();
        for memory in self.store.memory_list(&self.scope_name(Scope::Project))? {
            match standing(self.store, self.workspace, &memory, &mut hashes) {
                Standing::Verified => {}
                Standing::Protected => report.kept_protected += 1,
                Standing::Unreadable => report.kept_unreadable += 1,
                Standing::Removable => removable.push(memory),
            }
        }
        if removable.len() > confirmed {
            return Err(MemoryError::Conflict(format!(
                "{} notes are stale now, not {confirmed}, so nothing was removed. Check the notes and try again",
                removable.len()
            )));
        }
        self.forget_unchanged(&removable, &mut report)?;
        Ok(report)
    }

    /// Forget each of `memories` that is still at the revision given.
    fn forget_unchanged(
        &mut self,
        memories: &[Memory],
        report: &mut StaleRemoval,
    ) -> Result<(), MemoryError> {
        for memory in memories {
            match self.forget_revision(Scope::Project, memory) {
                Ok(()) => report.removed += 1,
                Err(MemoryError::Conflict(_)) => {
                    // Changed since it was checked, unless already forgotten.
                    if self.current(Scope::Project, &memory.key).is_ok() {
                        report.kept_changed += 1;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn forget_revision(&mut self, scope: Scope, memory: &Memory) -> Result<(), MemoryError> {
        let scope = self.scope_name(scope);
        Ok(self
            .store
            .memory_forget(&scope, &memory.key, memory.revision)?)
    }

    fn entry(
        &self,
        scope: Scope,
        memory: Memory,
        hashes: &mut HashMap<String, Option<String>>,
    ) -> Entry {
        let confidence = consolidation::current_confidence(
            self.store,
            self.workspace,
            &memory,
            hashes,
            Utc::now(),
            &ConsolidationPolicy::default(),
        );
        Entry {
            scope,
            memory,
            confidence,
        }
    }

    fn current(&self, scope: Scope, key: &str) -> Result<Memory, MemoryError> {
        self.store
            .memory_get(&self.scope_name(scope), key, None)?
            .ok_or_else(|| MemoryError::NotFound {
                scope,
                key: key.to_owned(),
            })
    }

    fn check_key_and_text(key: &str, text: &str) -> Result<(), MemoryError> {
        if key.trim().is_empty() {
            return Err(MemoryError::Empty("key"));
        }
        if key.trim().len() > KEY_LIMIT {
            return Err(MemoryError::TooLong {
                field: "key",
                limit: KEY_LIMIT,
            });
        }
        if text.trim().is_empty() {
            return Err(MemoryError::Empty("text"));
        }
        if text.len() > TEXT_LIMIT {
            return Err(MemoryError::TooLong {
                field: "text",
                limit: TEXT_LIMIT,
            });
        }
        Ok(())
    }

    /// Save or revise a manual project-scoped note (`Finding` or `Preference`),
    /// optionally pinned, returning its current [`Entry`].
    pub fn remember_project(
        &mut self,
        key: &str,
        kind: MemoryKind,
        text: &str,
        pinned: bool,
    ) -> Result<Entry, MemoryError> {
        Self::check_key_and_text(key, text)?;
        let key = key.trim();
        let scope = self.scope_name(Scope::Project);
        let previous = self.store.memory_get(&scope, key, None)?;
        let saved = self.store.memory_put(
            &scope,
            previous.map_or(0, |memory| memory.revision),
            Memory {
                key: key.to_owned(),
                revision: 0,
                kind,
                text: text.to_owned(),
                evidence: vec![],
                origin_session: String::new(),
                origin_seq: 0,
                created_at: String::new(),
                pinned,
                confidence: Some(1.0),
                last_verified_at: None,
            },
        )?;
        Ok(self.entry(Scope::Project, saved, &mut HashMap::new()))
    }

    /// Edit an existing project-scoped note's text, kind, or pinned status,
    /// returning its updated [`Entry`].
    pub fn edit_project(
        &mut self,
        key: &str,
        text: &str,
        kind: Option<MemoryKind>,
        pinned: Option<bool>,
    ) -> Result<Entry, MemoryError> {
        let key = key.trim();
        Self::check_key_and_text(key, text)?;
        let mut memory = self.current(Scope::Project, key)?;
        let expected = memory.revision;
        let next_kind = kind.unwrap_or(memory.kind);
        let content_changed = memory.text != text || memory.kind != next_kind;
        memory.text = text.to_owned();
        memory.kind = next_kind;
        if let Some(pinned) = pinned {
            memory.pinned = pinned;
        }
        if content_changed {
            memory.evidence.clear();
            memory.origin_session.clear();
            memory.origin_seq = 0;
            memory.confidence = Some(1.0);
        }
        let scope = self.scope_name(Scope::Project);
        let saved = self.store.memory_put(&scope, expected, memory)?;
        Ok(self.entry(Scope::Project, saved, &mut HashMap::new()))
    }
}

impl Memories for StoreMemories<'_> {
    fn list(&self, scope: Scope) -> Result<Vec<Entry>, MemoryError> {
        let mut hashes = HashMap::new();
        Ok(self
            .store
            .memory_list(&self.scope_name(scope))?
            .into_iter()
            .map(|memory| self.entry(scope, memory, &mut hashes))
            .collect())
    }

    fn get(&self, scope: Scope, key: &str, revision: Option<i64>) -> Result<Entry, MemoryError> {
        let memory = self
            .store
            .memory_get(&self.scope_name(scope), key, revision)?
            .ok_or_else(|| MemoryError::NotFound {
                scope,
                key: key.to_owned(),
            })?;
        Ok(self.entry(scope, memory, &mut HashMap::new()))
    }

    fn remember(&mut self, key: &str, text: &str) -> Result<Memory, MemoryError> {
        if key.trim().is_empty() {
            return Err(MemoryError::Empty("key"));
        }
        if key.len() > KEY_LIMIT {
            return Err(MemoryError::TooLong {
                field: "key",
                limit: KEY_LIMIT,
            });
        }
        if text.trim().is_empty() {
            return Err(MemoryError::Empty("text"));
        }
        if text.len() > TEXT_LIMIT {
            return Err(MemoryError::TooLong {
                field: "text",
                limit: TEXT_LIMIT,
            });
        }
        let previous = self.store.memory_get("@user", key, None)?;
        Ok(self.store.memory_put(
            "@user",
            previous.map_or(0, |memory| memory.revision),
            Memory {
                key: key.to_owned(),
                revision: 0,
                kind: MemoryKind::Preference,
                text: text.to_owned(),
                evidence: vec![],
                origin_session: String::new(),
                origin_seq: 0,
                created_at: String::new(),
                pinned: true,
                confidence: Some(1.0),
                last_verified_at: None,
            },
        )?)
    }

    fn set_pinned(&mut self, scope: Scope, key: &str, pinned: bool) -> Result<Memory, MemoryError> {
        let mut memory = self.current(scope, key)?;
        if memory.pinned == pinned {
            return Ok(memory);
        }
        memory.pinned = pinned;
        let expected = memory.revision;
        Ok(self
            .store
            .memory_put(&self.scope_name(scope), expected, memory)?)
    }

    fn forget(&mut self, scope: Scope, key: &str) -> Result<Memory, MemoryError> {
        let memory = self.current(scope, key)?;
        self.forget_revision(scope, &memory)?;
        Ok(memory)
    }

    fn consolidate(&mut self) -> Result<ConsolidationReport, MemoryError> {
        Ok(super::consolidate_memories(self.store, self.workspace)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::session::JournalRepository;
    use builder_core::{
        domain::memory::{Evidence, MemoryReader, MemoryWriter, digest},
        domain::protocol::{Message, Role},
        domain::session::SessionRepository,
    };
    use builder_store::Store;

    struct Fixture {
        _dir: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
        session: String,
        seq: i64,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let workspace = Workspace::unenforced(dir.path()).unwrap();
            let mut store = Store::open(dir.path()).unwrap();
            let session = store.create("s", "local", dir.path(), "sys").unwrap();
            store
                .append(&session, &Message::text(Role::User, "look"))
                .unwrap();
            let seq = store.memory_latest_seq(&session).unwrap();
            Self {
                _dir: dir,
                workspace,
                store,
                session,
                seq,
            }
        }

        fn ops(&mut self) -> StoreMemories<'_> {
            StoreMemories::new(&mut self.store, &self.workspace)
        }

        fn finding(&mut self, key: &str, text: &str, kinds: &[EvidenceKind]) -> Memory {
            let evidence = kinds
                .iter()
                .map(|kind| Evidence {
                    session: self.session.clone(),
                    seq: self.seq,
                    call_id: format!("{kind:?}"),
                    path: "@none".into(),
                    hash: digest(b"x"),
                    kind: *kind,
                })
                .collect();
            let scope = MemoryRuntime::scope(&self.workspace);
            self.store
                .memory_put(
                    &scope,
                    0,
                    Memory {
                        key: key.into(),
                        revision: 0,
                        kind: MemoryKind::Finding,
                        text: text.into(),
                        evidence,
                        origin_session: self.session.clone(),
                        origin_seq: self.seq,
                        created_at: String::new(),
                        pinned: false,
                        confidence: None,
                        last_verified_at: None,
                    },
                )
                .unwrap()
        }
    }

    #[test]
    fn remember_pin_forget_and_list_round_trip_in_their_own_scopes() {
        let mut fx = Fixture::new();
        let saved = fx.ops().remember("indent", "four spaces").unwrap();
        assert_eq!((saved.revision, saved.pinned), (1, true));
        fx.finding("rates", "rates.rs returns 0.5", &[]);
        assert_eq!(fx.ops().list(Scope::User).unwrap().len(), 1);
        assert_eq!(fx.ops().list(Scope::Project).unwrap().len(), 1);

        let unpinned = fx.ops().set_pinned(Scope::User, "indent", false).unwrap();
        assert!(!unpinned.pinned);
        assert_eq!(unpinned.revision, 2);
        let again = fx.ops().set_pinned(Scope::User, "indent", false).unwrap();
        assert_eq!(again.revision, 2, "no change, no new revision");
        assert!(
            fx.ops()
                .set_pinned(Scope::Project, "rates", true)
                .unwrap()
                .pinned
        );

        fx.ops().forget(Scope::User, "indent").unwrap();
        assert!(fx.ops().list(Scope::User).unwrap().is_empty());
    }

    #[test]
    fn forgetting_names_its_scope_and_a_project_forget_never_reaches_user_notes() {
        let mut fx = Fixture::new();
        fx.ops().remember("indent", "four spaces").unwrap();
        let error = fx.ops().forget(Scope::Project, "indent").unwrap_err();
        assert!(
            matches!(
                error,
                MemoryError::NotFound {
                    scope: Scope::Project,
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(fx.ops().list(Scope::User).unwrap().len(), 1);
    }

    #[test]
    fn invalid_notes_are_typed_errors_counted_in_bytes() {
        let mut fx = Fixture::new();
        let mut ops = fx.ops();
        assert!(matches!(
            ops.remember(" ", "t"),
            Err(MemoryError::Empty("key"))
        ));
        assert!(matches!(
            ops.remember("k", "  "),
            Err(MemoryError::Empty("text"))
        ));
        assert!(matches!(
            ops.remember(&"é".repeat(51), "t"),
            Err(MemoryError::TooLong { field: "key", .. })
        ));
        assert!(ops.remember(&"é".repeat(50), "t").is_ok());
        assert!(matches!(
            ops.remember("k", &"x".repeat(1601)),
            Err(MemoryError::TooLong { field: "text", .. })
        ));
        assert!(fits(&"é".repeat(49), 'é', KEY_LIMIT));
        assert!(!fits(&"é".repeat(50), 'a', KEY_LIMIT));
    }

    #[test]
    fn the_evidence_shown_is_the_strongest_stored_kind() {
        let mut fx = Fixture::new();
        let memory = fx.finding(
            "mixed",
            "note",
            &[EvidenceKind::FileRead, EvidenceKind::ShellResolution],
        );
        assert_eq!(
            strongest_evidence(&memory),
            Some(EvidenceKind::ShellResolution)
        );
        let memory = fx.finding("none", "bare", &[]);
        assert_eq!(strongest_evidence(&memory), None);
        assert_eq!(evidence_name(EvidenceKind::UserCorrection), "user");
        assert_eq!(kind_name(MemoryKind::Finding), "finding");
    }

    #[test]
    fn shown_confidence_is_the_value_consolidation_prunes_by() {
        let mut fx = Fixture::new();
        // No evidence: unverifiable, base 0.4, so it decays and is pruned.
        fx.finding("bare", "an evidence-free guess", &[]);
        let shown = fx.ops().list(Scope::Project).unwrap().remove(0);
        assert!(
            (shown.confidence - 0.4).abs() < 0.01,
            "{}",
            shown.confidence
        );

        let policy = ConsolidationPolicy::default();
        let scope = MemoryRuntime::scope(&fx.workspace);
        let memory = fx.store.memory_get(&scope, "bare", None).unwrap().unwrap();
        for days in [0, 15, 29, 30, 45] {
            let now = Utc::now() + chrono::Duration::days(days);
            let value = consolidation::current_confidence(
                &fx.store,
                &fx.workspace,
                &memory,
                &mut HashMap::new(),
                now,
                &policy,
            );
            let expected = 0.4 * 0.5_f32.powf(days as f32 / policy.half_life_days);
            assert!((value - expected).abs() < 0.01, "day {days}: {value}");
        }
        // At 30 days the note is aged and below the threshold: pruned, and the
        // value shown on the last day before was also below it.
        let report = consolidation::consolidate_memories_at(
            &mut fx.store,
            &fx.workspace,
            Utc::now() + chrono::Duration::days(30),
            &policy,
        )
        .unwrap();
        assert_eq!(report.pruned_stale, 1);
        assert!(shown.confidence < policy.low_confidence_threshold);
    }

    #[test]
    fn a_pinned_or_preference_note_shows_its_undecayed_confidence() {
        let mut fx = Fixture::new();
        fx.ops().remember("indent", "four spaces").unwrap();
        let entry = fx.ops().get(Scope::User, "indent", None).unwrap();
        assert_eq!(entry.percent(), 100);
        assert_eq!(entry.evidence_kind(), None);
    }

    #[test]
    fn search_parses_fresh_and_stale_notes() {
        let raw = serde_json::json!({
            "retrieval": "hybrid",
            "notes": [
                {"freshness": "x", "memory": {
                    "key": "a", "revision": 1, "kind": "finding", "text": "t",
                    "evidence": [], "origin_session": "s", "origin_seq": 1,
                    "created_at": "2026-01-01T00:00:00Z"}},
                {"key": "old", "revision": 3, "freshness": "stale", "paths": ["src/a.rs"]}
            ]
        });
        let result = SearchResult::parse(raw);
        assert_eq!(result.retrieval, "hybrid");
        assert!(matches!(&result.notes[0], Found::Fresh(m) if m.key == "a"));
        assert!(matches!(&result.notes[1], Found::Stale { key, paths, .. }
            if key == "old" && paths == &["src/a.rs"]));
    }

    impl Fixture {
        fn write(&self, path: &str, text: &str) {
            let path = self.workspace.root().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        /// A finding that cites `path`, which is written first.
        fn citing(&mut self, key: &str, path: &str, extra: &[EvidenceKind]) -> Memory {
            self.write(path, "before\n");
            let mut memory = self.finding(key, &format!("{key} cites a file"), extra);
            memory.evidence.push(Evidence {
                session: self.session.clone(),
                seq: self.seq,
                call_id: format!("read-{key}"),
                path: path.into(),
                hash: self.workspace.source_hash(path).unwrap(),
                kind: EvidenceKind::FileRead,
            });
            let scope = MemoryRuntime::scope(&self.workspace);
            self.store.memory_put(&scope, 1, memory).unwrap()
        }

        fn keys(&mut self) -> Vec<String> {
            let mut keys: Vec<_> = self
                .ops()
                .list(Scope::Project)
                .unwrap()
                .into_iter()
                .map(|entry| entry.memory.key)
                .collect();
            keys.sort();
            keys
        }

        fn removable(&mut self) -> usize {
            let ops = self.ops();
            ops.removable_stale(&ops.list(Scope::Project).unwrap())
        }
    }

    #[test]
    fn removing_stale_notes_skips_the_wait_and_keeps_protected_and_unreadable_ones() {
        let mut fx = Fixture::new();
        fx.write("src/other.rs", "still here\n");
        fx.citing("current", "src/current.rs", &[]);
        fx.citing("changed", "src/changed.rs", &[]);
        fx.citing("deleted", "src/deleted.rs", &[]);
        fx.finding("no_source", "an evidence-free guess", &[]);
        fx.citing("pinned", "src/pinned.rs", &[]);
        fx.ops().set_pinned(Scope::Project, "pinned", true).unwrap();
        fx.finding("pinned_no_source", "a pinned guess", &[]);
        fx.ops()
            .set_pinned(Scope::Project, "pinned_no_source", true)
            .unwrap();
        fx.citing(
            "correction",
            "src/correction.rs",
            &[EvidenceKind::UserCorrection],
        );
        fx.ops().remember("indent", "four spaces").unwrap();
        // Not a readable file any more, but something is there.
        fx.citing("unreadable", "src/unreadable.rs", &[]);
        // Its folder is empty, as one is where a drive is not mounted.
        fx.citing("unmounted", "drive/unmounted.rs", &[]);
        for file in ["changed", "pinned", "correction"] {
            fx.write(&format!("src/{file}.rs"), "after\n");
        }
        let root = fx.workspace.root().to_owned();
        std::fs::remove_file(root.join("src/deleted.rs")).unwrap();
        std::fs::remove_file(root.join("drive/unmounted.rs")).unwrap();
        std::fs::remove_file(root.join("src/unreadable.rs")).unwrap();
        std::fs::create_dir(root.join("src/unreadable.rs")).unwrap();

        // Consolidation still waits for all of them.
        assert_eq!(fx.ops().consolidate().unwrap().total_removed(), 0);
        assert_eq!(fx.removable(), 3);
        assert_eq!(
            fx.ops().remove_stale(3).unwrap(),
            StaleRemoval {
                removed: 3,
                kept_protected: 3,
                kept_unreadable: 2,
                kept_changed: 0,
            }
        );
        assert_eq!(
            fx.keys(),
            [
                "correction",
                "current",
                "pinned",
                "pinned_no_source",
                "unmounted",
                "unreadable"
            ]
        );
        assert_eq!(fx.ops().list(Scope::User).unwrap().len(), 1);
        assert_eq!(fx.removable(), 0);
        assert_eq!(fx.ops().remove_stale(0).unwrap().removed, 0);
    }

    #[test]
    fn a_missing_folder_does_not_prove_its_notes_wrong() {
        let mut fx = Fixture::new();
        fx.citing("away", "drive/folder/away.rs", &[]);
        std::fs::remove_dir_all(fx.workspace.root().join("drive")).unwrap();
        assert_eq!(fx.ops().remove_stale(1).unwrap().kept_unreadable, 1);
        assert_eq!(fx.keys(), ["away"]);
    }

    #[test]
    fn nothing_is_removed_when_more_notes_are_stale_than_were_confirmed() {
        let mut fx = Fixture::new();
        fx.finding("first", "an evidence-free guess", &[]);
        fx.finding("second", "another thing entirely", &[]);
        let error = fx.ops().remove_stale(1).unwrap_err();
        assert!(matches!(&error, MemoryError::Conflict(_)), "{error:?}");
        assert!(error.to_string().contains("2 notes are stale now, not 1"));
        assert_eq!(fx.keys(), ["first", "second"]);
        assert_eq!(fx.ops().remove_stale(2).unwrap().removed, 2);
    }

    #[test]
    fn a_note_pinned_while_stale_ones_are_removed_is_kept() {
        let mut fx = Fixture::new();
        let listed = [
            fx.finding("pinned_since", "an evidence-free guess", &[]),
            fx.finding("forgotten_since", "another thing entirely", &[]),
            fx.finding("same", "unrelated words here", &[]),
        ];
        fx.ops()
            .set_pinned(Scope::Project, "pinned_since", true)
            .unwrap();
        fx.ops().forget(Scope::Project, "forgotten_since").unwrap();
        let mut report = StaleRemoval::default();
        fx.ops().forget_unchanged(&listed, &mut report).unwrap();
        assert_eq!((report.removed, report.kept_changed), (1, 1));
        assert_eq!(fx.keys(), ["pinned_since"]);
    }

    #[test]
    fn consolidate_reports_through_the_shared_report_type() {
        let mut fx = Fixture::new();
        fx.finding("a", "the rate limiter allows ten requests per second", &[]);
        let report = fx.ops().consolidate().unwrap();
        assert_eq!(report.scanned, 1);
        assert_eq!(report.total_removed(), 0);
    }

    #[tokio::test]
    async fn a_search_covers_the_scope_it_names() {
        let mut fx = Fixture::new();
        fx.ops().remember("indent", "use four spaces").unwrap();
        fx.finding("layout", "spaces separate the columns", &[]);
        let runtime = MemoryRuntime::lexical();
        for (scope, expected) in [(Scope::User, "indent"), (Scope::Project, "layout")] {
            let found = fx.ops().search(&runtime, scope, "spaces").await.unwrap();
            let keys: Vec<&str> = found
                .notes
                .iter()
                .map(|note| match note {
                    Found::Fresh(memory) => memory.key.as_str(),
                    Found::Stale { key, .. } => key.as_str(),
                })
                .collect();
            assert_eq!(keys, [expected]);
            // A preference cites no file, so it can never be out of date.
            if scope == Scope::User {
                assert!(matches!(found.notes[0], Found::Fresh(_)));
            }
        }
    }
}
