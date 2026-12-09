//! Deterministic episodic memory consolidation: near-duplicate merging,
//! staleness/confidence decay pruning, and capacity control well before the
//! 10,000-record SQLite cap while preserving exact user pins and recently
//! verified notes.

use super::MemoryRuntime;
use anyhow::Result;
use builder_core::{
    memory::{Evidence, Memory},
    store::Store,
};
use builder_tools::Workspace;
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};

/// Policy governing deterministic memory consolidation and staleness decay.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsolidationPolicy {
    /// Target ceiling for active notes per workspace scope (well below the 10K store cap).
    pub max_active_notes: usize,
    /// Age in days after which unverified low-confidence notes become eligible for decay pruning.
    pub stale_ttl_days: i64,
    /// Age in days after which stale findings (backing file changed or rewound) are pruned.
    pub stale_file_ttl_days: i64,
    /// Exponential decay half-life in days for unverified notes.
    pub half_life_days: f32,
    /// Decayed confidence below which non-protected stale notes are pruned.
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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

impl MemoryRuntime {
    /// Run deterministic consolidation on the workspace memory scope using the
    /// default policy and current UTC wall-clock time.
    pub fn consolidate(
        &self,
        store: &mut Store,
        workspace: &Workspace,
    ) -> Result<ConsolidationReport> {
        consolidate_memories(store, workspace)
    }

    /// Run deterministic consolidation with an explicit timestamp and policy.
    pub fn consolidate_with_policy(
        &self,
        store: &mut Store,
        workspace: &Workspace,
        now: DateTime<Utc>,
        policy: &ConsolidationPolicy,
    ) -> Result<ConsolidationReport> {
        consolidate_memories_at(store, workspace, now, policy)
    }
}

/// Deterministic consolidation pass using the default policy at `Utc::now()`.
pub fn consolidate_memories(
    store: &mut Store,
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
///    the strongest/freshest/protected survivor and forgetting duplicates.
/// 2. Decays and prunes stale unverified low-confidence notes while preserving
///    exact user pins and recently verified findings.
/// 3. Enforces `policy.max_active_notes` well before the 10K store cap.
pub fn consolidate_memories_at(
    store: &mut Store,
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

    let mut hashes = HashMap::new();
    let mut records: Vec<ScoredRecord> = memories
        .into_iter()
        .map(|memory| {
            let fresh = MemoryRuntime::fresh(store, workspace, &memory, &mut hashes);
            let protected = memory.is_protected();
            let timestamp = verified_or_created_at(&memory).unwrap_or(now);
            let age_days = now.signed_duration_since(timestamp).num_days().max(0);
            let decayed = decayed_confidence(&memory, fresh, age_days, policy.half_life_days);
            let norm_key = normalize_identifier(&memory.key);
            let tokens = normalized_tokens(&format!("{} {}", memory.key, memory.text));
            let norm_text = normalize_body(&memory.text);
            ScoredRecord {
                memory,
                fresh,
                protected,
                timestamp,
                age_days,
                decayed,
                norm_key,
                tokens,
                norm_text,
                removed: false,
            }
        })
        .collect();

    // Sort strongest/preferred survivors first so earlier indices absorb later duplicates.
    records.sort_by(|a, b| {
        b.protected
            .cmp(&a.protected)
            .then_with(|| b.fresh.cmp(&a.fresh))
            .then_with(|| b.decayed.total_cmp(&a.decayed))
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| b.memory.revision.cmp(&a.memory.revision))
            .then_with(|| b.memory.text.len().cmp(&a.memory.text.len()))
            .then_with(|| a.memory.key.cmp(&b.memory.key))
    });

    // Pass 1: Near-duplicate merging.
    for i in 0..records.len() {
        if records[i].removed {
            continue;
        }
        let mut merged_evidence = records[i].memory.evidence.clone();
        let mut merged_pinned = records[i].memory.pinned;
        let mut merged_confidence = records[i].memory.confidence;
        let mut survivor_changed = false;

        for j in (i + 1)..records.len() {
            if records[j].removed {
                continue;
            }
            // Never automatically merge a protected user pin away into a non-protected note.
            if records[j].protected && !records[i].protected {
                continue;
            }
            if !are_near_duplicates(&records[i], &records[j], policy.min_similarity_for_merge) {
                continue;
            }
            // Forget the duplicate note; revision history stays auditable in SQLite.
            if store
                .memory_forget(&scope, &records[j].memory.key, records[j].memory.revision)
                .is_ok()
            {
                records[j].removed = true;
                report.merged_duplicates += 1;

                if records[j].memory.pinned && !merged_pinned {
                    merged_pinned = true;
                    survivor_changed = true;
                }
                if let Some(other_conf) = records[j].memory.confidence
                    && merged_confidence.is_none_or(|c| other_conf > c)
                {
                    merged_confidence = Some(other_conf);
                    survivor_changed = true;
                }
                for ev in &records[j].memory.evidence {
                    if merged_evidence.len() >= 8 {
                        break;
                    }
                    let already_present = merged_evidence.iter().any(|existing| {
                        existing.session == ev.session
                            && existing.seq == ev.seq
                            && existing.call_id == ev.call_id
                    });
                    if !already_present
                        && store
                            .memory_event_active(&ev.session, ev.seq)
                            .unwrap_or(false)
                    {
                        merged_evidence.push(ev.clone());
                        survivor_changed = true;
                    }
                }
            }
        }

        if survivor_changed && can_update_memory(store, &records[i].memory, &merged_evidence) {
            let expected = records[i].memory.revision;
            let mut updated = records[i].memory.clone();
            updated.evidence = merged_evidence;
            updated.pinned = merged_pinned;
            updated.confidence = merged_confidence;
            if let Ok(saved) = store.memory_put(&scope, expected, updated) {
                records[i].memory = saved;
                records[i].protected = records[i].memory.is_protected();
            }
        }
    }

    // Pass 2: Staleness and low-confidence decay pruning.
    for record in &mut records {
        if record.removed {
            continue;
        }
        if record.protected {
            report.preserved_pins += 1;
            continue;
        }
        let stale_and_expired = !record.fresh
            && (record.age_days >= policy.stale_file_ttl_days
                || record.decayed < policy.low_confidence_threshold);
        let aged_low_confidence = record.age_days >= policy.stale_ttl_days
            && record.decayed < policy.low_confidence_threshold;

        if (stale_and_expired || aged_low_confidence)
            && store
                .memory_forget(&scope, &record.memory.key, record.memory.revision)
                .is_ok()
        {
            record.removed = true;
            report.pruned_stale += 1;
        }
    }

    // Pass 3: Capacity guard well before the 10K SQLite limit.
    let active_count = records.iter().filter(|r| !r.removed).count();
    if active_count > policy.max_active_notes {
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
            ra.fresh
                .cmp(&rb.fresh)
                .then_with(|| ra.decayed.total_cmp(&rb.decayed))
                .then_with(|| ra.timestamp.cmp(&rb.timestamp))
                .then_with(|| ra.memory.key.cmp(&rb.memory.key))
        });
        for idx in candidates {
            if to_evict == 0 {
                break;
            }
            let record = &mut records[idx];
            if store
                .memory_forget(&scope, &record.memory.key, record.memory.revision)
                .is_ok()
            {
                record.removed = true;
                report.pruned_capacity += 1;
                to_evict -= 1;
            }
        }
    }

    Ok(report)
}

struct ScoredRecord {
    memory: Memory,
    fresh: bool,
    protected: bool,
    timestamp: DateTime<Utc>,
    age_days: i64,
    decayed: f32,
    norm_key: String,
    tokens: HashSet<String>,
    norm_text: String,
    removed: bool,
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

fn decayed_confidence(memory: &Memory, fresh: bool, age_days: i64, half_life_days: f32) -> f32 {
    let base = memory.base_confidence();
    if memory.is_protected() {
        return base;
    }
    let half_life = half_life_days.max(1.0);
    let penalty = if fresh { 0.0 } else { 1.0 };
    let exponent = (age_days.max(0) as f32 / half_life) + penalty;
    (base * 0.5_f32.powf(exponent)).clamp(0.0, 1.0)
}

fn can_update_memory(store: &Store, memory: &Memory, evidence: &[Evidence]) -> bool {
    let origin_ok = memory.origin_session.is_empty()
        || store
            .memory_event_active(&memory.origin_session, memory.origin_seq)
            .unwrap_or(false);
    origin_ok
        && evidence.iter().all(|e| {
            store
                .memory_event_active(&e.session, e.seq)
                .unwrap_or(false)
        })
}

fn are_near_duplicates(a: &ScoredRecord, b: &ScoredRecord, min_similarity: f64) -> bool {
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
    if min_len >= 16
        && (a.norm_text.contains(&b.norm_text) || b.norm_text.contains(&a.norm_text))
        && (sim >= 0.50 || share_evidence_path(&a.memory, &b.memory))
    {
        return true;
    }
    false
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
    raw.split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(|part| part.to_ascii_lowercase())
        .filter(|token| token.len() >= 2 && !is_stopword(token))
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
    let intersection = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    intersection / union
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::{
        memory::{EvidenceKind, MemoryKind, digest},
        protocol::{Message, Role},
    };
    use chrono::Duration;

    struct SeedCtx<'a> {
        scope: &'a str,
        session: &'a str,
        seq: i64,
    }

    fn seed_memory(
        store: &mut Store,
        ctx: &SeedCtx<'_>,
        key: &str,
        text: &str,
        evidence: Vec<Evidence>,
        pinned: bool,
        confidence: Option<f32>,
    ) -> Memory {
        store
            .memory_put(
                ctx.scope,
                0,
                Memory {
                    key: key.into(),
                    revision: 0,
                    kind: MemoryKind::Finding,
                    text: text.into(),
                    evidence,
                    origin_session: ctx.session.into(),
                    origin_seq: ctx.seq,
                    created_at: String::new(),
                    pinned,
                    confidence,
                    last_verified_at: None,
                },
            )
            .unwrap()
    }

    #[test]
    fn merges_near_duplicates_and_preserves_stronger_survivor() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("rates.json");
        std::fs::write(&file_path, "{\"shield_chance\":0.025}").unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let session = store.create("s", "local", dir.path(), "sys").unwrap();
        store
            .append(&session, &Message::text(Role::User, "check shield rate"))
            .unwrap();
        let seq = store.memory_latest_seq(&session).unwrap();
        let hash = workspace.source_hash("rates.json").unwrap();
        let ev1 = Evidence {
            session: session.clone(),
            seq,
            call_id: "r1".into(),
            path: "rates.json".into(),
            hash: hash.clone(),
            kind: EvidenceKind::FileRead,
        };
        let ev2 = Evidence {
            session: session.clone(),
            seq,
            call_id: "r2".into(),
            path: "rates.json".into(),
            hash,
            kind: EvidenceKind::FileRead,
        };
        let scope = MemoryRuntime::scope(&workspace);
        let ctx = SeedCtx {
            scope: &scope,
            session: &session,
            seq,
        };
        seed_memory(
            &mut store,
            &ctx,
            "shield_chance_rate",
            "rates.json sets shield_chance to 0.025 for drop table calculation",
            vec![ev1],
            false,
            Some(0.9),
        );
        seed_memory(
            &mut store,
            &ctx,
            "shield_rate_duplicate",
            "rates.json sets shield_chance to 0.025 for drop table calculation.",
            vec![ev2],
            false,
            Some(0.6),
        );

        let report = consolidate_memories(&mut store, &workspace).unwrap();
        assert_eq!(report.scanned, 2);
        assert_eq!(report.merged_duplicates, 1);
        let remaining = store.memory_list(&scope).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].key, "shield_chance_rate");
        assert_eq!(remaining[0].evidence.len(), 2);
    }

    #[test]
    fn prunes_stale_low_confidence_notes_while_preserving_pins_and_fresh_notes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "pub fn b() {}\n").unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let session = store.create("s", "local", dir.path(), "sys").unwrap();
        store
            .append(
                &session,
                &Message::text(Role::User, "Always run cargo test --workspace."),
            )
            .unwrap();
        let seq = store.memory_latest_seq(&session).unwrap();
        let scope = MemoryRuntime::scope(&workspace);

        let ev_a = Evidence {
            session: session.clone(),
            seq,
            call_id: "ra".into(),
            path: "a.rs".into(),
            hash: workspace.source_hash("a.rs").unwrap(),
            kind: EvidenceKind::FileRead,
        };
        let ev_b = Evidence {
            session: session.clone(),
            seq,
            call_id: "rb".into(),
            path: "b.rs".into(),
            hash: workspace.source_hash("b.rs").unwrap(),
            kind: EvidenceKind::FileRead,
        };
        let ev_user = Evidence {
            session: session.clone(),
            seq,
            call_id: format!("user:{seq}"),
            path: "@user_correction".into(),
            hash: digest(b"Always run cargo test --workspace."),
            kind: EvidenceKind::UserCorrection,
        };

        let ctx = SeedCtx {
            scope: &scope,
            session: &session,
            seq,
        };
        // 1. Pinned user correction (must survive even 90 days later).
        seed_memory(
            &mut store,
            &ctx,
            "user_test_cmd",
            "Always run cargo test --workspace before finishing",
            vec![ev_user],
            true,
            Some(1.0),
        );
        // 2. Stale file note (backing file b.rs modified -> stale + low decayed confidence).
        seed_memory(
            &mut store,
            &ctx,
            "stale_file_note",
            "b.rs defines helper b with old behavior",
            vec![ev_b],
            false,
            Some(0.6),
        );
        // 3. Old unverified low-confidence note (a.rs unchanged, but 60 days old with 0.45 confidence).
        seed_memory(
            &mut store,
            &ctx,
            "aged_weak_note",
            "a.rs might be called during startup sequence",
            vec![ev_a.clone()],
            false,
            Some(0.45),
        );
        // 4. Recently verified fresh note (last_verified_at set near `future_now`).
        let future_now = Utc::now() + Duration::days(60);
        let mut recent = Memory {
            key: "recently_verified".into(),
            revision: 0,
            kind: MemoryKind::Finding,
            text: "a.rs exports pub fn a() used by integration tests".into(),
            evidence: vec![ev_a],
            origin_session: session.clone(),
            origin_seq: seq,
            created_at: String::new(),
            pinned: false,
            confidence: Some(0.85),
            last_verified_at: Some((future_now - Duration::days(2)).to_rfc3339()),
        };
        recent = store.memory_put(&scope, 0, recent).unwrap();
        assert_eq!(recent.revision, 1);

        // Modify b.rs so `stale_file_note` becomes stale.
        std::fs::write(dir.path().join("b.rs"), "pub fn b_v2() {}\n").unwrap();

        let report = consolidate_memories_at(
            &mut store,
            &workspace,
            future_now,
            &ConsolidationPolicy::default(),
        )
        .unwrap();
        assert_eq!(report.pruned_stale, 2);
        assert_eq!(report.preserved_pins, 1);

        let keys: Vec<String> = store
            .memory_list(&scope)
            .unwrap()
            .into_iter()
            .map(|m| m.key)
            .collect();
        assert!(keys.contains(&"user_test_cmd".to_string()));
        assert!(keys.contains(&"recently_verified".to_string()));
        assert!(!keys.contains(&"stale_file_note".to_string()));
        assert!(!keys.contains(&"aged_weak_note".to_string()));
    }
}
