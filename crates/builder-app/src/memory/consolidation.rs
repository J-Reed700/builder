//! Deterministic episodic memory consolidation: near-duplicate merging,
//! pruning by evidence status, and capacity control well before the
//! 10,000-record SQLite cap while preserving exact user pins and notes whose
//! evidence still checks out.
//!
//! Every note is in one of three evidence states ([`EvidenceStatus`]), and
//! each state has its own pruning rule:
//! - Verified: the cited events are active and the cited files unchanged.
//!   Confirmed on every pass, so it never expires by age or decayed confidence.
//! - Stale: a cited file changed or a cited event was rewound. Pruned once it
//!   has been stale for `stale_file_ttl_days`.
//! - Unverifiable: no evidence, or a cited file is unreadable. Confidence
//!   decays from the last verification (or creation) and the note is pruned
//!   once it is `stale_ttl_days` old and has decayed below the threshold.

use super::{MemoryRuntime, evidence::EvidenceStatus};
use anyhow::Result;
use builder_core::domain::memory::{Memory, MemoryRepository};
use builder_tools::Workspace;
use chrono::{DateTime, Utc};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Policy governing deterministic memory consolidation and staleness decay.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsolidationPolicy {
    /// Target ceiling for active notes per workspace scope (well below the 10K store cap).
    pub max_active_notes: usize,
    /// Age in days (since last verification, or creation) after which an
    /// unverifiable note (no evidence, or an unreadable file) whose confidence
    /// has decayed below `low_confidence_threshold` is pruned. Verified and
    /// stale notes are not subject to it.
    pub stale_ttl_days: i64,
    /// Days after its evidence went stale (a cited file changed, or an event
    /// was rewound) that a note is pruned. A note that merely lacks evidence, or
    /// whose file is momentarily unreadable, is not stale.
    pub stale_file_ttl_days: i64,
    /// Exponential decay half-life in days for confidence of unprotected notes,
    /// counted from their last verification or creation. A note whose evidence
    /// verifies on the current pass is confirmed now and does not decay.
    pub half_life_days: f32,
    /// Decayed confidence below which an aged unverifiable note is pruned.
    pub low_confidence_threshold: f32,
    /// Minimum normalized token similarity in `[0.0, 1.0]` to merge near-duplicate notes.
    pub min_similarity_for_merge: f64,
}

impl Default for ConsolidationPolicy {
    fn default() -> Self {
        Self {
            max_active_notes: 2000,
            stale_ttl_days: 30,
            stale_file_ttl_days: 7,
            half_life_days: 30.0,
            low_confidence_threshold: 0.5,
            min_similarity_for_merge: 0.72,
        }
    }
}

/// Summary statistics from a deterministic consolidation pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ConsolidationReport {
    pub scanned: usize,
    pub merged_duplicates: usize,
    pub pruned_stale: usize,
    pub pruned_capacity: usize,
    pub preserved_pins: usize,
}

impl ConsolidationReport {
    pub fn total_removed(&self) -> usize {
        self.merged_duplicates + self.pruned_stale + self.pruned_capacity
    }
}

/// Deterministic consolidation pass using the default policy at `Utc::now()`.
pub fn consolidate_memories(
    store: &mut dyn MemoryRepository,
    workspace: &Workspace,
) -> Result<ConsolidationReport> {
    consolidate_memories_at(
        store,
        workspace,
        Utc::now(),
        &ConsolidationPolicy::default(),
    )
}

/// Deterministic consolidation pass at explicit timestamp `now` and `policy`:
/// 1. Merges near-duplicate notes by normalized title/body similarity, keeping
///    the strongest/freshest/protected survivor and forgetting duplicates. A
///    verified duplicate's confidence and evidence are saved onto the survivor
///    before it is forgotten; any other duplicate lends nothing, so a merge can
///    never give a verified survivor stale evidence. Notes that differ in
///    negation are never duplicates, and two protected notes are never merged.
/// 2. Prunes notes by evidence status, preserving protected notes: stale
///    notes `stale_file_ttl_days` after their evidence went stale, and
///    unverifiable notes by decayed confidence after `stale_ttl_days`.
///    Verified notes are kept.
/// 3. Enforces `policy.max_active_notes` well before the 10K store cap.
pub fn consolidate_memories_at(
    store: &mut dyn MemoryRepository,
    workspace: &Workspace,
    now: DateTime<Utc>,
    policy: &ConsolidationPolicy,
) -> Result<ConsolidationReport> {
    let scope = MemoryRuntime::scope(workspace);
    let memories = store.memory_list(&scope)?;
    let mut report = ConsolidationReport {
        scanned: memories.len(),
        ..Default::default()
    };
    if memories.is_empty() {
        return Ok(report);
    }

    let mut records = score_and_rank_records(store, workspace, memories, now, policy);
    report.merged_duplicates = merge_near_duplicates(store, &scope, &mut records, policy)?;
    let (pruned_stale, preserved_pins) = prune_expired(store, &scope, &mut records, policy)?;
    report.pruned_stale = pruned_stale;
    report.preserved_pins = preserved_pins;
    report.pruned_capacity = evict_over_capacity(store, &scope, &mut records, policy)?;

    Ok(report)
}

/// Score each note once (precomputing evidence status, decayed confidence,
/// normalized text, and token sets) and rank preferred survivors first.
fn score_and_rank_records(
    store: &dyn MemoryRepository,
    workspace: &Workspace,
    memories: Vec<Memory>,
    now: DateTime<Utc>,
    policy: &ConsolidationPolicy,
) -> Vec<ScoredRecord> {
    let mut hashes = HashMap::new();
    let mut records: Vec<ScoredRecord> = memories
        .into_iter()
        .map(|memory| {
            let status = MemoryRuntime::evidence_status(store, workspace, &memory, &mut hashes);
            let protected = memory.is_protected();
            let timestamp = verified_or_created_at(&memory).unwrap_or(now);
            let age_days = days_between(timestamp, now);
            let stale_days = if status == EvidenceStatus::Stale {
                days_between(
                    went_stale_at(workspace, &memory, &mut hashes, timestamp),
                    now,
                )
            } else {
                0
            };
            let decayed = decayed_for(&memory, status, age_days, policy);
            let norm_key = normalize_identifier(&memory.key);
            let tokens = record_tokens(&memory.key, &memory.text);
            let norm_text = normalize_body(&memory.text);
            let negations = negation_signature(&memory.text);
            ScoredRecord {
                memory,
                status,
                protected,
                timestamp,
                age_days,
                stale_days,
                decayed,
                norm_key,
                tokens,
                norm_text,
                negations,
                removed: false,
            }
        })
        .collect();

    // Sort strongest/preferred survivors first so earlier indices absorb later duplicates.
    records.sort_by(|a, b| {
        b.protected
            .cmp(&a.protected)
            .then_with(|| b.status.cmp(&a.status))
            .then_with(|| b.decayed.total_cmp(&a.decayed))
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| b.memory.revision.cmp(&a.memory.revision))
            .then_with(|| b.memory.text.len().cmp(&a.memory.text.len()))
            .then_with(|| a.memory.key.cmp(&b.memory.key))
    });
    records
}

/// Pass 1: Near-duplicate merging. Each duplicate's contribution is saved
/// onto the survivor first; the duplicate is forgotten only once that
/// succeeded, so a failure never loses confidence or evidence.
fn merge_near_duplicates(
    store: &mut dyn MemoryRepository,
    scope: &str,
    records: &mut [ScoredRecord],
    policy: &ConsolidationPolicy,
) -> Result<usize> {
    let mut merged_duplicates = 0usize;
    for i in 0..records.len() {
        if records[i].removed {
            continue;
        }
        for j in (i + 1)..records.len() {
            // A protected note is never merged away: not into an unprotected
            // survivor (it would lose its protection) and not into another
            // protected one (two distinct pins stay distinct).
            if records[j].removed
                || records[j].protected
                || !are_near_duplicates(&records[i], &records[j], policy.min_similarity_for_merge)
            {
                continue;
            }
            // Survivors are ranked by evidence status, so a duplicate is never
            // the better note. Only a verified one lends anything: evidence that
            // is stale or unconfirmed would make a verified survivor stale.
            let merged = if records[j].status == EvidenceStatus::Verified {
                absorb(store, &records[i].memory, &records[j].memory)?
            } else {
                None
            };
            if let Some(merged) = merged {
                records[i].memory = store.memory_put(scope, records[i].memory.revision, merged)?;
                records[i].protected = records[i].memory.is_protected();
                // Keep decayed confidence in sync with the absorbed survivor so
                // subsequent pruning and capacity eviction use the updated score.
                records[i].decayed = decayed_for(
                    &records[i].memory,
                    records[i].status,
                    records[i].age_days,
                    policy,
                );
            }
            // Forget the duplicate note; revision history stays auditable in SQLite.
            store.memory_forget(scope, &records[j].memory.key, records[j].memory.revision)?;
            records[j].removed = true;
            merged_duplicates += 1;
        }
    }
    Ok(merged_duplicates)
}

/// Pass 2: Pruning, one rule per evidence status. A changed file proves a
/// note wrong, whereas low confidence only says it has gone unconfirmed for
/// long, and a note that verifies right now has not.
fn prune_expired(
    store: &mut dyn MemoryRepository,
    scope: &str,
    records: &mut [ScoredRecord],
    policy: &ConsolidationPolicy,
) -> Result<(usize, usize)> {
    let mut pruned_stale = 0usize;
    let mut preserved_pins = 0usize;
    for record in records {
        if record.removed {
            continue;
        }
        if record.protected {
            preserved_pins += 1;
            continue;
        }
        let expired = match record.status {
            EvidenceStatus::Verified => false,
            EvidenceStatus::Stale => record.stale_days >= policy.stale_file_ttl_days,
            EvidenceStatus::Unverifiable => {
                record.age_days >= policy.stale_ttl_days
                    && record.decayed < policy.low_confidence_threshold
            }
        };

        if expired {
            store.memory_forget(scope, &record.memory.key, record.memory.revision)?;
            record.removed = true;
            pruned_stale += 1;
        }
    }
    Ok((pruned_stale, preserved_pins))
}

/// Pass 3: Capacity guard well before the 10K SQLite limit.
fn evict_over_capacity(
    store: &mut dyn MemoryRepository,
    scope: &str,
    records: &mut [ScoredRecord],
    policy: &ConsolidationPolicy,
) -> Result<usize> {
    let active_count = records.iter().filter(|r| !r.removed).count();
    if active_count <= policy.max_active_notes {
        return Ok(0);
    }
    let mut to_evict = active_count - policy.max_active_notes;
    let mut candidates: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.removed && !r.protected)
        .map(|(idx, _)| idx)
        .collect();
    // Evict stalest, lowest-confidence, oldest notes first.
    candidates.sort_by(|&a, &b| {
        let ra = &records[a];
        let rb = &records[b];
        ra.status
            .cmp(&rb.status)
            .then_with(|| ra.decayed.total_cmp(&rb.decayed))
            .then_with(|| ra.timestamp.cmp(&rb.timestamp))
            .then_with(|| ra.memory.key.cmp(&rb.memory.key))
    });
    let mut pruned_capacity = 0usize;
    for idx in candidates {
        if to_evict == 0 {
            break;
        }
        let record = &mut records[idx];
        store.memory_forget(scope, &record.memory.key, record.memory.revision)?;
        record.removed = true;
        pruned_capacity += 1;
        to_evict -= 1;
    }
    Ok(pruned_capacity)
}

struct ScoredRecord {
    memory: Memory,
    status: EvidenceStatus,
    protected: bool,
    /// Last verification, else creation.
    timestamp: DateTime<Utc>,
    /// Whole days since `timestamp`.
    age_days: i64,
    /// Whole days since the evidence went stale; 0 unless the note is stale.
    stale_days: i64,
    decayed: f32,
    norm_key: String,
    tokens: HashSet<String>,
    norm_text: String,
    negations: BTreeSet<&'static str>,
    removed: bool,
}

fn days_between(earlier: DateTime<Utc>, later: DateTime<Utc>) -> i64 {
    later.signed_duration_since(earlier).num_days().max(0)
}

/// When `memory`'s evidence went stale. The store keeps no "stale since", so
/// this is the latest modification time among the cited files that changed:
/// the file's own timestamp is the best record of when it stopped matching the
/// note. A note cannot have gone stale before it was last confirmed, so that
/// is the floor, and also the answer for rewound evidence, which has no file
/// and whose rewind time is not recorded.
fn went_stale_at(
    workspace: &Workspace,
    memory: &Memory,
    hashes: &mut HashMap<String, Option<String>>,
    last_confirmed: DateTime<Utc>,
) -> DateTime<Utc> {
    MemoryRuntime::changed_sources(workspace, memory, hashes)
        .into_iter()
        .filter_map(|path| {
            let modified = std::fs::metadata(workspace.resolve(path).ok()?)
                .ok()?
                .modified()
                .ok()?;
            Some(DateTime::<Utc>::from(modified))
        })
        .fold(last_confirmed, DateTime::max)
}

fn verified_or_created_at(memory: &Memory) -> Option<DateTime<Utc>> {
    memory
        .last_verified_at
        .as_deref()
        .and_then(parse_rfc3339_utc)
        .or_else(|| parse_rfc3339_utc(&memory.created_at))
}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    if raw.trim().is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// The confidence `memory` has at `now`: the value consolidation prunes by,
/// and so the one to show a person. Pass the same `hashes` across a listing so
/// each cited file is hashed once.
pub fn current_confidence(
    store: &dyn MemoryRepository,
    workspace: &Workspace,
    memory: &Memory,
    hashes: &mut HashMap<String, Option<String>>,
    now: DateTime<Utc>,
    policy: &ConsolidationPolicy,
) -> f32 {
    let status = MemoryRuntime::evidence_status(store, workspace, memory, hashes);
    let timestamp = verified_or_created_at(memory).unwrap_or(now);
    decayed_for(memory, status, days_between(timestamp, now), policy)
}

/// Decay under the TTL rule. Evidence that checks out confirms the note now,
/// so its clock restarts; any other note decays from its last confirmation.
fn decayed_for(
    memory: &Memory,
    status: EvidenceStatus,
    age_days: i64,
    policy: &ConsolidationPolicy,
) -> f32 {
    let unconfirmed_days = if status == EvidenceStatus::Verified {
        0
    } else {
        age_days
    };
    decayed_confidence(memory, unconfirmed_days, policy.half_life_days)
}

fn decayed_confidence(memory: &Memory, age_days: i64, half_life_days: f32) -> f32 {
    let base = memory.base_confidence();
    if memory.is_protected() {
        return base;
    }
    let half_life = half_life_days.max(1.0);
    let exponent = age_days.max(0) as f32 / half_life;
    (base * 0.5_f32.powf(exponent)).clamp(0.0, 1.0)
}

/// The survivor with the verified `duplicate`'s higher confidence and extra
/// evidence merged in, or `None` if the survivor would not change. A survivor
/// that states no confidence has the one its evidence implies, which a lower
/// one never replaces: two notes that agree make neither less certain. Every event
/// the merged evidence cites is active, and the survivor's own are: it is the
/// better or equal note, so it is verified or the duplicate lends nothing. A
/// store error is returned, stopping the pass.
fn absorb(
    store: &dyn MemoryRepository,
    survivor: &Memory,
    duplicate: &Memory,
) -> Result<Option<Memory>> {
    let mut merged = survivor.clone();
    let mut changed = false;
    if let Some(other) = duplicate.confidence
        && other > survivor.base_confidence()
    {
        merged.confidence = Some(other);
        changed = true;
    }
    for ev in &duplicate.evidence {
        if merged.evidence.len() >= 8 {
            break;
        }
        let present = merged.evidence.iter().any(|existing| {
            existing.session == ev.session
                && existing.seq == ev.seq
                && existing.call_id == ev.call_id
        });
        if !present && store.memory_event_active(&ev.session, ev.seq)? {
            merged.evidence.push(ev.clone());
            changed = true;
        }
    }
    Ok(changed.then_some(merged))
}

fn are_near_duplicates(a: &ScoredRecord, b: &ScoredRecord, min_similarity: f64) -> bool {
    // "X is cached" and "X is not cached" share almost every token.
    if a.negations != b.negations {
        return false;
    }
    if !a.norm_text.is_empty() && a.norm_text == b.norm_text {
        return true;
    }
    let sim = jaccard_similarity(&a.tokens, &b.tokens);
    if sim >= min_similarity {
        return true;
    }
    if !a.norm_key.is_empty() && a.norm_key == b.norm_key && sim >= 0.40 {
        return true;
    }
    let min_len = a.norm_text.len().min(b.norm_text.len());
    min_len >= 16
        && (a.norm_text.contains(&b.norm_text) || b.norm_text.contains(&a.norm_text))
        && (sim >= 0.50 || share_evidence_path(&a.memory, &b.memory))
}

fn share_evidence_path(a: &Memory, b: &Memory) -> bool {
    a.evidence
        .iter()
        .any(|ea| !ea.path.starts_with('@') && b.evidence.iter().any(|eb| ea.path == eb.path))
}

fn normalize_identifier(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn normalize_body(raw: &str) -> String {
    raw.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '.' && c != '/')
                .to_ascii_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn normalized_tokens(raw: &str) -> HashSet<String> {
    let mut tokens = HashSet::new();
    extend_normalized_tokens(&mut tokens, raw);
    tokens
}

fn record_tokens(key: &str, text: &str) -> HashSet<String> {
    let mut tokens = HashSet::new();
    extend_normalized_tokens(&mut tokens, key);
    extend_normalized_tokens(&mut tokens, text);
    tokens
}

fn extend_normalized_tokens(out: &mut HashSet<String>, raw: &str) {
    out.extend(
        raw.split(|c: char| !c.is_alphanumeric() && c != '_')
            .map(|part| part.to_ascii_lowercase())
            .filter(|token| token.len() >= 2 && !is_stopword(token)),
    );
}

/// The negations in `text`, with every "not"/"n't" form folded to `"not"`.
fn negation_signature(text: &str) -> BTreeSet<&'static str> {
    const WORDS: [&str; 6] = ["no", "never", "none", "nothing", "neither", "without"];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '\u{2019}')
        .filter_map(|word| {
            // Apostrophes belong to "don't"; at a word's edge they are quotes.
            let word = word.replace('\u{2019}', "'");
            let word = word.trim_matches('\'');
            if word == "not" || word == "cannot" || word.ends_with("n't") {
                Some("not")
            } else {
                WORDS.iter().copied().find(|negation| *negation == word)
            }
        })
        .collect()
}

fn is_stopword(token: &str) -> bool {
    matches!(
        token,
        "the"
            | "and"
            | "for"
            | "with"
            | "that"
            | "this"
            | "from"
            | "are"
            | "was"
            | "were"
            | "into"
            | "have"
            | "has"
            | "been"
            | "not"
            | "but"
            | "can"
            | "all"
            | "any"
            | "its"
    )
}

fn jaccard_similarity(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (small, big) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let intersection = small.iter().filter(|token| big.contains(*token)).count();
    let union = a.len() + b.len() - intersection;
    intersection as f64 / union as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::session::JournalRepository;
    use builder_core::domain::session::TurnRepository;
    use builder_core::{
        domain::memory::{Evidence, EvidenceKind, MemoryKind, MemoryRepository, digest},
        domain::protocol::{Message, Role},
        domain::session::SessionRepository,
    };
    use builder_store::Store;
    use chrono::Duration;

    /// A workspace, journal and one session with a single user turn.
    struct Fixture {
        dir: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
        session: String,
        seq: i64,
        scope: String,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let workspace = Workspace::unenforced(dir.path()).unwrap();
            let mut store = Store::open(dir.path()).unwrap();
            let session = store.create("s", "local", dir.path(), "sys").unwrap();
            store
                .append(&session, &Message::text(Role::User, "check things"))
                .unwrap();
            let seq = store.memory_latest_seq(&session).unwrap();
            let scope = MemoryRuntime::scope(&workspace);
            Self {
                dir,
                workspace,
                store,
                session,
                seq,
                scope,
            }
        }

        fn write(&self, path: &str, text: &str) {
            std::fs::write(self.dir.path().join(path), text).unwrap();
        }

        fn read_evidence(&self, path: &str, call_id: &str) -> Evidence {
            Evidence {
                session: self.session.clone(),
                seq: self.seq,
                call_id: call_id.into(),
                path: path.into(),
                hash: self.workspace.source_hash(path).unwrap(),
                kind: EvidenceKind::FileRead,
            }
        }

        fn note(
            &mut self,
            key: &str,
            text: &str,
            evidence: Vec<Evidence>,
            pinned: bool,
            confidence: Option<f32>,
        ) -> Memory {
            self.store
                .memory_put(
                    &self.scope,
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
                        pinned,
                        confidence,
                        last_verified_at: None,
                    },
                )
                .unwrap()
        }

        fn run(&mut self, after_days: i64) -> ConsolidationReport {
            consolidate_memories_at(
                &mut self.store,
                &self.workspace,
                Utc::now() + Duration::days(after_days),
                &ConsolidationPolicy::default(),
            )
            .unwrap()
        }

        fn keys(&self) -> Vec<String> {
            let mut keys: Vec<_> = self
                .store
                .memory_list(&self.scope)
                .unwrap()
                .into_iter()
                .map(|m| m.key)
                .collect();
            keys.sort();
            keys
        }
    }

    #[test]
    fn merges_near_duplicates_and_preserves_stronger_survivor() {
        let mut fx = Fixture::new();
        fx.write("rates.json", "{\"shield_chance\":0.025}");
        let (ev1, ev2) = (
            fx.read_evidence("rates.json", "r1"),
            fx.read_evidence("rates.json", "r2"),
        );
        fx.note(
            "shield_chance_rate",
            "rates.json sets shield_chance to 0.025 for drop table calculation",
            vec![ev1],
            false,
            Some(0.9),
        );
        fx.note(
            "shield_rate_duplicate",
            "rates.json sets shield_chance to 0.025 for drop table calculation.",
            vec![ev2],
            false,
            Some(0.6),
        );

        let report = fx.run(0);
        assert_eq!(report.scanned, 2);
        assert_eq!(report.merged_duplicates, 1);
        let remaining = fx.store.memory_list(&fx.scope).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].key, "shield_chance_rate");
        assert_eq!(remaining[0].evidence.len(), 2);
    }

    #[test]
    fn contradictory_notes_are_never_merged() {
        let mut fx = Fixture::new();
        for (key, text) in [
            (
                "cache_on",
                "the build cache is enabled for release builds in ci",
            ),
            (
                "cache_off",
                "the build cache is not enabled for release builds in ci",
            ),
            (
                "cache_never",
                "the build cache is never enabled for release builds in ci",
            ),
        ] {
            fx.note(key, text, vec![], false, Some(0.9));
        }
        let report = fx.run(0);
        assert_eq!(report.merged_duplicates, 0, "{report:?}");
        assert_eq!(fx.keys(), ["cache_never", "cache_off", "cache_on"]);
    }

    #[test]
    fn negation_forms_are_folded() {
        assert_eq!(
            negation_signature("it isn\u{2019}t cached"),
            negation_signature("it is not cached")
        );
        assert_eq!(
            negation_signature("Don't cache"),
            negation_signature("do not cache, cannot")
        );
        assert_ne!(
            negation_signature("never cached"),
            negation_signature("not cached")
        );
        assert!(negation_signature("it is cached").is_empty());
    }

    #[test]
    fn quoted_and_punctuated_negations_count() {
        let never = negation_signature("it is never cached");
        for quoted in [
            "it is 'never' cached",
            "it is \"never\" cached",
            "it is (never) cached",
            "it is never, cached",
            "it is \u{2018}never\u{2019} cached",
        ] {
            assert_eq!(negation_signature(quoted), never, "{quoted}");
        }
        let not = negation_signature("it is not cached");
        for quoted in [
            "it is 'not' cached",
            "it is \"not\" cached",
            "it is not. cached",
        ] {
            assert_eq!(negation_signature(quoted), not, "{quoted}");
        }
        assert_eq!(
            negation_signature("'don\u{2019}t' cache"),
            negation_signature("do not cache")
        );
        assert_eq!(
            negation_signature("it cannot cache"),
            negation_signature("it can not cache")
        );
        // Words that merely contain a negation are not negations.
        for plain in [
            "take note and know the nor",
            "now it is another snow",
            "an noun",
        ] {
            assert!(negation_signature(plain).is_empty(), "{plain}");
        }
        assert_eq!(
            negation_signature("it knows nothing"),
            negation_signature("nothing is cached")
        );
        assert_ne!(negation_signature("nothing"), negation_signature("no"));
    }

    #[test]
    fn protected_notes_are_never_merged_into_each_other() {
        let mut fx = Fixture::new();
        fx.note(
            "pin_a",
            "Always run cargo fmt before committing changes",
            vec![],
            true,
            None,
        );
        fx.note(
            "pin_b",
            "Always run cargo fmt before committing changes.",
            vec![],
            true,
            None,
        );
        let report = fx.run(0);
        assert_eq!(report.merged_duplicates, 0);
        assert_eq!(fx.keys(), ["pin_a", "pin_b"]);
    }

    #[test]
    fn a_live_note_outranks_its_rewound_duplicate() {
        let mut fx = Fixture::new();
        fx.write("a.rs", "pub fn a() {}\n");
        let survivor_ev = fx.read_evidence("a.rs", "r1");
        fx.note(
            "rewound",
            "a.rs exports pub fn a for the integration tests",
            vec![survivor_ev],
            false,
            Some(0.9),
        );
        // This note's whole turn is rewound, so it is stale despite its confidence.
        fx.store.rewind_turns(&fx.session, 1, false, false).unwrap();

        let session = fx
            .store
            .create("s2", "local", fx.dir.path(), "sys")
            .unwrap();
        fx.store
            .append(&session, &Message::text(Role::User, "again"))
            .unwrap();
        let seq = fx.store.memory_latest_seq(&session).unwrap();
        fx.store
            .memory_put(
                &fx.scope,
                0,
                Memory {
                    key: "live".into(),
                    revision: 0,
                    kind: MemoryKind::Finding,
                    text: "a.rs exports pub fn a for the integration tests.".into(),
                    evidence: vec![],
                    origin_session: session,
                    origin_seq: seq,
                    created_at: String::new(),
                    pinned: false,
                    confidence: Some(0.6),
                    last_verified_at: None,
                },
            )
            .unwrap();

        let report = fx.run(0);
        assert_eq!(report.merged_duplicates, 1, "{report:?}");
        assert_eq!(fx.keys(), ["live"]);
    }

    #[test]
    fn stale_notes_are_pruned_only_after_the_stale_file_ttl() {
        let mut fx = Fixture::new();
        fx.write("b.rs", "pub fn b() {}\n");
        let ev = fx.read_evidence("b.rs", "rb");
        fx.note(
            "stale_file_note",
            "b.rs defines helper b with old behavior",
            vec![ev],
            false,
            Some(0.6),
        );
        fx.write("b.rs", "pub fn b_v2() {}\n");

        // Changed minutes ago: not yet old enough to discard.
        assert_eq!(fx.run(0).pruned_stale, 0);
        assert_eq!(fx.run(6).pruned_stale, 0);
        assert_eq!(fx.keys(), ["stale_file_note"]);
        assert_eq!(fx.run(8).pruned_stale, 1);
        assert!(fx.keys().is_empty());
    }

    #[test]
    fn notes_that_cannot_be_checked_are_not_stale() {
        let mut fx = Fixture::new();
        fx.write("gone.rs", "pub fn gone() {}\n");
        let ev = fx.read_evidence("gone.rs", "rg");
        fx.note(
            "unreadable_file",
            "gone.rs defines the helper named gone",
            vec![ev],
            false,
            Some(0.7),
        );
        fx.note(
            "no_evidence",
            "the team prefers small focused commits here",
            vec![],
            false,
            None,
        );
        std::fs::remove_file(fx.dir.path().join("gone.rs")).unwrap();

        // Past the stale-file TTL but well short of the confidence TTL.
        let report = fx.run(10);
        assert_eq!(report.pruned_stale, 0, "{report:?}");
        assert_eq!(fx.keys(), ["no_evidence", "unreadable_file"]);
    }

    #[test]
    fn prunes_stale_low_confidence_notes_while_preserving_pins_and_fresh_notes() {
        let mut fx = Fixture::new();
        fx.write("a.rs", "pub fn a() {}\n");
        fx.write("b.rs", "pub fn b() {}\n");
        let (ev_a, ev_b) = (
            fx.read_evidence("a.rs", "ra"),
            fx.read_evidence("b.rs", "rb"),
        );
        let ev_user = Evidence {
            session: fx.session.clone(),
            seq: fx.seq,
            call_id: format!("user:{}", fx.seq),
            path: "@user_correction".into(),
            hash: digest(b"Always run cargo test --workspace."),
            kind: EvidenceKind::UserCorrection,
        };
        // Pinned user correction (must survive even 90 days later).
        fx.note(
            "user_test_cmd",
            "Always run cargo test --workspace before finishing",
            vec![ev_user],
            true,
            Some(1.0),
        );
        fx.note(
            "stale_file_note",
            "b.rs defines helper b with old behavior",
            vec![ev_b],
            false,
            Some(0.6),
        );
        fx.note(
            "aged_weak_note",
            "startup might call helpers in a surprising order",
            vec![],
            false,
            Some(0.45),
        );
        // Recently verified, fresh note.
        let future_now = Utc::now() + Duration::days(60);
        let recent = Memory {
            key: "recently_verified".into(),
            revision: 0,
            kind: MemoryKind::Finding,
            text: "a.rs exports pub fn a() used by integration tests".into(),
            evidence: vec![ev_a],
            origin_session: fx.session.clone(),
            origin_seq: fx.seq,
            created_at: String::new(),
            pinned: false,
            confidence: Some(0.85),
            last_verified_at: Some((future_now - Duration::days(2)).to_rfc3339()),
        };
        assert_eq!(
            fx.store.memory_put(&fx.scope, 0, recent).unwrap().revision,
            1
        );
        fx.write("b.rs", "pub fn b_v2() {}\n");

        let report = fx.run(60);
        assert_eq!(report.pruned_stale, 2);
        assert_eq!(report.preserved_pins, 1);
        assert_eq!(fx.keys(), ["recently_verified", "user_test_cmd"]);
    }

    /// A note written `verified_days_ago` days before `fx.run` time.
    fn verified_note(
        fx: &mut Fixture,
        key: &str,
        text: &str,
        evidence: Vec<Evidence>,
        confidence: f32,
        verified_days_ago: i64,
    ) -> Memory {
        let memory = Memory {
            key: key.into(),
            revision: 0,
            kind: MemoryKind::Finding,
            text: text.into(),
            evidence,
            origin_session: fx.session.clone(),
            origin_seq: fx.seq,
            created_at: String::new(),
            pinned: false,
            confidence: Some(confidence),
            last_verified_at: Some((Utc::now() - Duration::days(verified_days_ago)).to_rfc3339()),
        };
        fx.store.memory_put(&fx.scope, 0, memory).unwrap()
    }

    #[test]
    fn a_stale_duplicate_never_makes_a_verified_survivor_stale() {
        let mut fx = Fixture::new();
        fx.write("a.rs", "pub fn a() {}\n");
        fx.write("b.rs", "pub fn b() {}\n");
        let (ev_a, ev_b) = (
            fx.read_evidence("a.rs", "ra"),
            fx.read_evidence("b.rs", "rb"),
        );
        let text = "the helpers are wired together at startup by the app module";
        fx.note("survivor", text, vec![ev_a], false, Some(0.9));
        fx.note(
            "duplicate",
            &format!("{text}."),
            vec![ev_b],
            false,
            Some(0.95),
        );
        // The duplicate's file changed, so its claim is no longer true.
        fx.write("b.rs", "pub fn b_v2() {}\n");

        assert_eq!(fx.run(0).merged_duplicates, 1);
        let survivor = fx.store.memory_list(&fx.scope).unwrap().remove(0);
        assert_eq!(survivor.key, "survivor");
        assert_eq!(survivor.evidence.len(), 1, "{:?}", survivor.evidence);
        assert_eq!(survivor.confidence, Some(0.9));

        // Still verified on a later pass: nothing stale was carried over.
        let report = fx.run(8);
        assert_eq!(report.pruned_stale, 0, "{report:?}");
        assert_eq!(fx.keys(), ["survivor"]);
    }

    #[test]
    fn a_fresh_duplicate_still_lends_its_evidence_and_confidence() {
        let mut fx = Fixture::new();
        fx.write("a.rs", "pub fn a() {}\n");
        fx.write("b.rs", "pub fn b() {}\n");
        let (ev_a, ev_b) = (
            fx.read_evidence("a.rs", "ra"),
            fx.read_evidence("b.rs", "rb"),
        );
        let text = "the helpers are wired together at startup by the app module";
        fx.note("survivor", text, vec![ev_a], false, Some(0.9));
        fx.note(
            "duplicate",
            &format!("{text}."),
            vec![ev_b],
            false,
            Some(0.95),
        );
        assert_eq!(fx.run(0).merged_duplicates, 1);
        let survivor = fx.store.memory_list(&fx.scope).unwrap().remove(0);
        assert_eq!(survivor.evidence.len(), 2);
        assert_eq!(survivor.confidence, Some(0.95));
    }

    #[test]
    fn stale_age_counts_from_when_the_evidence_changed() {
        let mut fx = Fixture::new();
        fx.write("b.rs", "pub fn b() {}\n");
        let ev = fx.read_evidence("b.rs", "rb");
        // Last verified three months ago, but the file changed only just now.
        verified_note(
            &mut fx,
            "old_note",
            "b.rs defines helper b",
            vec![ev],
            0.9,
            90,
        );
        fx.write("b.rs", "pub fn b_v2() {}\n");

        assert_eq!(fx.run(0).pruned_stale, 0);
        assert_eq!(fx.run(6).pruned_stale, 0);
        assert_eq!(fx.keys(), ["old_note"]);
        assert_eq!(fx.run(8).pruned_stale, 1);
        assert!(fx.keys().is_empty());
    }

    #[test]
    fn verified_notes_do_not_expire_by_confidence_decay() {
        let mut fx = Fixture::new();
        fx.write("a.rs", "pub fn a() {}\n");
        let ev = fx.read_evidence("a.rs", "ra");
        // Half-life equals the TTL and 0.6 decays below the threshold in 30
        // days, yet the evidence still checks out on every pass.
        verified_note(
            &mut fx,
            "still_true",
            "a.rs exports helper a",
            vec![ev],
            0.6,
            90,
        );
        fx.note(
            "unconfirmed",
            "the team likes small commits",
            vec![],
            false,
            Some(0.6),
        );

        let report = fx.run(29);
        assert_eq!(report.pruned_stale, 0, "{report:?}");
        let report = fx.run(120);
        assert_eq!(report.pruned_stale, 1, "{report:?}");
        assert_eq!(fx.keys(), ["still_true"]);
    }

    #[test]
    fn a_less_certain_duplicate_does_not_cost_the_survivor_its_place() {
        let mut fx = Fixture::new();
        fx.write("a.rs", "pub fn a() {}\n");
        fx.write("b.rs", "pub fn b() {}\n");
        let (ev_a1, ev_a2, ev_b) = (
            fx.read_evidence("a.rs", "ra1"),
            fx.read_evidence("a.rs", "ra2"),
            fx.read_evidence("b.rs", "rb"),
        );
        // `alpha` states no confidence, so it has the 0.75 its file evidence
        // implies. Its verified duplicate states 0.50, which must not replace
        // that: `alpha` still outranks `beta`, and pass 3 evicts `beta`.
        fx.note(
            "alpha",
            "a.rs registers the primary startup pipeline handler for requests",
            vec![ev_a1],
            false,
            None,
        );
        fx.note(
            "alpha_dup",
            "a.rs registers the primary startup pipeline handler for requests.",
            vec![ev_a2],
            false,
            Some(0.50),
        );
        fx.note(
            "beta",
            "b.rs formats diagnostic snapshots for offline telemetry exports",
            vec![ev_b],
            false,
            Some(0.65),
        );

        let policy = ConsolidationPolicy {
            max_active_notes: 1,
            ..ConsolidationPolicy::default()
        };
        let report =
            consolidate_memories_at(&mut fx.store, &fx.workspace, Utc::now(), &policy).unwrap();
        assert_eq!(report.merged_duplicates, 1, "{report:?}");
        assert_eq!(report.pruned_capacity, 1, "{report:?}");
        assert_eq!(fx.keys(), ["alpha"]);
        let survivor = fx.store.memory_list(&fx.scope).unwrap().remove(0);
        assert_eq!(survivor.evidence.len(), 2);
        assert_eq!(survivor.confidence, None);
        assert_eq!(survivor.base_confidence(), 0.75);
    }
}
