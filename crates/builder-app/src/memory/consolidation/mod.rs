//! Deterministic memory consolidation: near-duplicate merging,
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

mod index;
#[cfg(test)]
mod tests;

use super::{MemoryRuntime, evidence::EvidenceStatus};
use anyhow::Result;
use builder_core::domain::{
    memory::{Memory, MemoryRepository, TaskState},
    protocol::{Message, ToolCall},
};
use builder_tools::Workspace;
use chrono::{DateTime, Utc};
use index::CandidateIndex;
use std::cell::RefCell;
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
    /// Notes left in place although a listing marks them stale, by the reason
    /// they stayed. First: a source changed under `stale_file_ttl_days` ago.
    pub kept_stale_changed: usize,
    /// They cannot be checked, and have not yet aged out under `stale_ttl_days`.
    pub kept_stale_unverifiable: usize,
    /// They are protected (see [`Memory::is_protected`]), so they never expire.
    pub kept_stale_protected: usize,
    /// The policy's waiting periods, so a client can explain the counts above.
    pub stale_file_ttl_days: i64,
    pub stale_ttl_days: i64,
}

impl ConsolidationReport {
    pub fn total_removed(&self) -> usize {
        self.merged_duplicates + self.pruned_stale + self.pruned_capacity
    }
}

/// Read-only [`MemoryRepository`] wrapper that memoizes successful
/// `memory_event_active(session, seq)` lookups within a single pass so batch
/// freshness checks do not repeat identical SQLite queries. Errors are never
/// cached so transient store failures propagate identically.
pub(super) struct EventActiveCache<'a> {
    inner: &'a dyn MemoryRepository,
    cache: RefCell<HashMap<String, HashMap<i64, bool>>>,
}

impl<'a> EventActiveCache<'a> {
    pub(super) fn new(inner: &'a dyn MemoryRepository) -> Self {
        Self {
            inner,
            cache: RefCell::new(HashMap::new()),
        }
    }

    pub(super) fn is_active(&self, session: &str, seq: i64) -> Result<bool> {
        if let Some(active) = self
            .cache
            .borrow()
            .get(session)
            .and_then(|seqs| seqs.get(&seq).copied())
        {
            return Ok(active);
        }
        let active = self.inner.memory_event_active(session, seq)?;
        self.cache
            .borrow_mut()
            .entry(session.to_owned())
            .or_default()
            .insert(seq, active);
        Ok(active)
    }

    pub(super) fn into_cache(self) -> HashMap<String, HashMap<i64, bool>> {
        self.cache.into_inner()
    }
}

impl MemoryRepository for EventActiveCache<'_> {
    fn memory_source_reads(
        &self,
        session: &str,
        after: i64,
        call_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, Message, ToolCall)>> {
        self.inner
            .memory_source_reads(session, after, call_id, limit)
    }

    fn memory_shell_runs(
        &self,
        session: &str,
        after: i64,
        call_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, Message, ToolCall)>> {
        self.inner.memory_shell_runs(session, after, call_id, limit)
    }

    fn memory_user_messages(
        &self,
        session: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<(i64, Message)>> {
        self.inner.memory_user_messages(session, after, limit)
    }

    fn memory_latest_user(&self, session: &str) -> Result<Option<(i64, Message)>> {
        self.inner.memory_latest_user(session)
    }

    fn memory_events(
        &self,
        session: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<(i64, Message)>> {
        self.inner.memory_events(session, after, limit)
    }

    fn memory_event_active(&self, session: &str, seq: i64) -> Result<bool> {
        self.is_active(session, seq)
    }

    fn memory_latest_seq(&self, session: &str) -> Result<i64> {
        self.inner.memory_latest_seq(session)
    }

    fn memory_get(&self, scope: &str, key: &str, revision: Option<i64>) -> Result<Option<Memory>> {
        self.inner.memory_get(scope, key, revision)
    }

    fn memory_list(&self, scope: &str) -> Result<Vec<Memory>> {
        self.inner.memory_list(scope)
    }

    fn memory_put(&mut self, _: &str, _: i64, _: Memory) -> Result<Memory> {
        anyhow::bail!("EventActiveCache does not support writes")
    }

    fn memory_forget(&mut self, _: &str, _: &str, _: i64) -> Result<()> {
        anyhow::bail!("EventActiveCache does not support writes")
    }

    fn memory_keywords(&self, scope: &str, query: &str) -> Result<Vec<String>> {
        self.inner.memory_keywords(scope, query)
    }

    fn memory_vector(
        &self,
        scope: &str,
        key: &str,
        revision: i64,
        fingerprint: &str,
    ) -> Result<Option<Vec<f32>>> {
        self.inner.memory_vector(scope, key, revision, fingerprint)
    }

    fn memory_set_vector(&mut self, _: &str, _: &str, _: i64, _: &str, _: &[f32]) -> Result<()> {
        anyhow::bail!("EventActiveCache does not support writes")
    }

    fn memory_save_task(&mut self, _: &str, _: &TaskState) -> Result<()> {
        anyhow::bail!("EventActiveCache does not support writes")
    }

    fn memory_task(&self, session: &str) -> Result<Option<TaskState>> {
        self.inner.memory_task(session)
    }

    fn memory_extraction_cursor(&self, session: &str) -> Result<i64> {
        self.inner.memory_extraction_cursor(session)
    }

    fn memory_extraction_done(&mut self, _: &str, _: i64) -> Result<()> {
        anyhow::bail!("EventActiveCache does not support writes")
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
        stale_file_ttl_days: policy.stale_file_ttl_days,
        stale_ttl_days: policy.stale_ttl_days,
        ..Default::default()
    };
    if memories.is_empty() {
        return Ok(report);
    }

    let (mut records, mut event_active_cache) =
        score_and_rank_records(store, workspace, memories, now, policy);
    report.merged_duplicates =
        merge_near_duplicates(store, &scope, &mut records, &mut event_active_cache, policy)?;
    let (pruned_stale, preserved_pins) = prune_expired(store, &scope, &mut records, policy)?;
    report.pruned_stale = pruned_stale;
    report.preserved_pins = preserved_pins;
    report.pruned_capacity = evict_over_capacity(store, &scope, &mut records, policy)?;
    count_kept_stale(&records, &mut report);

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
) -> (Vec<ScoredRecord>, HashMap<String, HashMap<i64, bool>>) {
    let cached_store = EventActiveCache::new(store);
    let mut hashes = HashMap::new();
    let mut records: Vec<ScoredRecord> = memories
        .into_iter()
        .map(|memory| {
            let status =
                MemoryRuntime::evidence_status(&cached_store, workspace, &memory, &mut hashes);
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
    (records, cached_store.into_cache())
}

/// Pass 1: Near-duplicate merging. Each duplicate's contribution is saved
/// onto the survivor first; the duplicate is forgotten only once that
/// succeeded, so a failure never loses confidence or evidence.
fn merge_near_duplicates(
    store: &mut dyn MemoryRepository,
    scope: &str,
    records: &mut [ScoredRecord],
    event_active_cache: &mut HashMap<String, HashMap<i64, bool>>,
    policy: &ConsolidationPolicy,
) -> Result<usize> {
    if records.len() < 2 {
        return Ok(0);
    }
    let min_sim = policy.min_similarity_for_merge;
    if min_sim <= 0.0 || min_sim.is_nan() {
        let mut merged_duplicates = 0usize;
        for i in 0..records.len() {
            if records[i].removed {
                continue;
            }
            for j in (i + 1)..records.len() {
                if try_merge_pair(store, scope, records, i, j, event_active_cache, policy)? {
                    merged_duplicates += 1;
                }
            }
        }
        return Ok(merged_duplicates);
    }

    let index = CandidateIndex::build(records, min_sim);
    let mut candidates = BTreeSet::new();
    let mut seen_paths = HashSet::new();
    let mut merged_duplicates = 0usize;

    for i in 0..records.len() {
        if records[i].removed {
            continue;
        }
        index.collect_candidates(i, records, &mut candidates, &mut seen_paths);
        while let Some(j) = candidates.pop_first() {
            let evidence_before = records[i].memory.evidence.len();
            if try_merge_pair(store, scope, records, i, j, event_active_cache, policy)? {
                merged_duplicates += 1;
                if records[i].memory.evidence.len() > evidence_before {
                    index.add_newly_absorbed_paths(i, j, records, &mut candidates, &mut seen_paths);
                }
            }
        }
    }
    Ok(merged_duplicates)
}

fn try_merge_pair(
    store: &mut dyn MemoryRepository,
    scope: &str,
    records: &mut [ScoredRecord],
    i: usize,
    j: usize,
    event_active_cache: &mut HashMap<String, HashMap<i64, bool>>,
    policy: &ConsolidationPolicy,
) -> Result<bool> {
    // A protected note is never merged away: not into an unprotected
    // survivor (it would lose its protection) and not into another
    // protected one (two distinct pins stay distinct).
    if records[j].removed
        || records[j].protected
        || !are_near_duplicates(&records[i], &records[j], policy.min_similarity_for_merge)
    {
        return Ok(false);
    }
    // Survivors are ranked by evidence status, so a duplicate is never
    // the better note. Only a verified one lends anything: evidence that
    // is stale or unconfirmed would make a verified survivor stale.
    let merged = if records[j].status == EvidenceStatus::Verified {
        absorb(
            store,
            event_active_cache,
            &records[i].memory,
            &records[j].memory,
        )?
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
    Ok(true)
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

/// Count the surviving notes that do not verify, by why each one stayed.
fn count_kept_stale(records: &[ScoredRecord], report: &mut ConsolidationReport) {
    for record in records.iter().filter(|record| !record.removed) {
        let kept = match record.status {
            EvidenceStatus::Verified => continue,
            _ if record.protected => &mut report.kept_stale_protected,
            EvidenceStatus::Stale => &mut report.kept_stale_changed,
            EvidenceStatus::Unverifiable => &mut report.kept_stale_unverifiable,
        };
        *kept += 1;
    }
}

pub(super) struct ScoredRecord {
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
    event_active_cache: &mut HashMap<String, HashMap<i64, bool>>,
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
        if present {
            continue;
        }
        let active = match event_active_cache
            .get(&ev.session)
            .and_then(|seqs| seqs.get(&ev.seq).copied())
        {
            Some(active) => active,
            None => {
                let active = store.memory_event_active(&ev.session, ev.seq)?;
                event_active_cache
                    .entry(ev.session.clone())
                    .or_default()
                    .insert(ev.seq, active);
                active
            }
        };
        if active {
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
    let sim = token_overlap_ratio(&a.tokens, &b.tokens);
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

pub(super) fn record_tokens(key: &str, text: &str) -> HashSet<String> {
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

/// Fraction of combined unique tokens shared by both notes (`shared / total`).
fn token_overlap_ratio(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (small, big) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let shared = small.iter().filter(|token| big.contains(*token)).count();
    let combined = a.len() + b.len() - shared;
    shared as f64 / combined as f64
}
