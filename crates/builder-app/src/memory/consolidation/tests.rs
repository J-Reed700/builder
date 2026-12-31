use super::*;
use builder_core::domain::session::JournalRepository;
use builder_core::domain::session::TurnRepository;
use builder_core::{
    domain::memory::{Evidence, EvidenceKind, MemoryKind, MemoryReader, MemoryWriter, digest},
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
fn the_report_says_how_many_stale_notes_stayed_and_why() {
    let mut fx = Fixture::new();
    for file in ["same.rs", "changed.rs", "pinned.rs"] {
        fx.write(file, "before\n");
    }
    let same = fx.read_evidence("same.rs", "r1");
    let changed = fx.read_evidence("changed.rs", "r2");
    let pinned = fx.read_evidence("pinned.rs", "r3");
    fx.note("verified", "alpha parser", vec![same], false, None);
    fx.note("changed", "bravo renderer", vec![changed], false, None);
    fx.note("pinned", "charlie scheduler", vec![pinned], true, None);
    fx.note("unverifiable", "delta exporter", vec![], false, None);
    fx.write("changed.rs", "after\n");
    fx.write("pinned.rs", "after\n");

    let report = fx.run(0);
    assert_eq!(report.total_removed(), 0, "{report:?}");
    assert_eq!(report.kept_stale_changed, 1);
    assert_eq!(report.kept_stale_unverifiable, 1);
    assert_eq!(report.kept_stale_protected, 1);
    assert_eq!((report.stale_file_ttl_days, report.stale_ttl_days), (7, 30));

    // A removed note is not also counted as kept.
    let report = fx.run(8);
    assert_eq!(report.pruned_stale, 1, "{report:?}");
    assert_eq!(report.kept_stale_changed, 0);
    assert_eq!(report.kept_stale_unverifiable, 1);
    assert_eq!(report.kept_stale_protected, 1);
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

struct BruteForceOutcome {
    survivors: Vec<String>,
    merges: Vec<(String, String)>,
    evidence_ids: Vec<Vec<String>>,
}

/// Reference brute-force `O(N^2)` near-duplicate merge pass over pre-scored
/// records (in memory, no SQLite) used to verify exact equivalence of the
/// inverted-index prefilter across every duplicate criterion and edge case.
fn reference_brute_force_merges(
    records: &[ScoredRecord],
    min_similarity: f64,
) -> BruteForceOutcome {
    let mut working: Vec<(Memory, bool)> =
        records.iter().map(|r| (r.memory.clone(), false)).collect();
    let mut merges = Vec::new();
    for i in 0..records.len() {
        if working[i].1 {
            continue;
        }
        for j in (i + 1)..records.len() {
            if working[j].1 || records[j].protected {
                continue;
            }
            let a = ScoredRecord {
                memory: working[i].0.clone(),
                status: records[i].status,
                protected: records[i].protected,
                timestamp: records[i].timestamp,
                age_days: records[i].age_days,
                stale_days: records[i].stale_days,
                decayed: records[i].decayed,
                norm_key: records[i].norm_key.clone(),
                tokens: records[i].tokens.clone(),
                norm_text: records[i].norm_text.clone(),
                negations: records[i].negations.clone(),
                removed: false,
            };
            if !are_near_duplicates(&a, &records[j], min_similarity) {
                continue;
            }
            if records[j].status == EvidenceStatus::Verified {
                let dup_evidence = working[j].0.evidence.clone();
                for ev in dup_evidence {
                    if working[i].0.evidence.len() >= 8 {
                        break;
                    }
                    let present = working[i].0.evidence.iter().any(|existing| {
                        existing.session == ev.session
                            && existing.seq == ev.seq
                            && existing.call_id == ev.call_id
                    });
                    if !present {
                        working[i].0.evidence.push(ev);
                    }
                }
            }
            working[j].1 = true;
            merges.push((working[i].0.key.clone(), working[j].0.key.clone()));
        }
    }
    let survivors: Vec<String> = working
        .iter()
        .filter(|(_, removed)| !removed)
        .map(|(m, _)| m.key.clone())
        .collect();
    let evidence_ids: Vec<Vec<String>> = working
        .iter()
        .filter(|(_, removed)| !removed)
        .map(|(m, _)| m.evidence.iter().map(|e| e.call_id.clone()).collect())
        .collect();
    BruteForceOutcome {
        survivors,
        merges,
        evidence_ids,
    }
}

#[test]
fn prefix_len_bound_never_misses_boundary_overlap_ratios() {
    for len in 1..=120 {
        for threshold in [0.14, 0.29, 0.40, 0.50, 0.72, 0.99, 1.0] {
            let prefix = index::required_prefix_len(len, threshold);
            assert!(prefix >= 1 && prefix <= len);
            let max_skipped = len - prefix;
            // Any overlap `shared` with `shared / len >= threshold` must satisfy
            // `shared > max_skipped`, guaranteeing at least one overlapping token in the prefix.
            for shared in 1..=len {
                if (shared as f64 / len as f64) >= threshold {
                    assert!(
                        shared > max_skipped,
                        "len={len} threshold={threshold} shared={shared} prefix={prefix}"
                    );
                }
            }
        }
    }
}

#[test]
fn inverted_index_merge_matches_brute_force_across_all_duplicate_rules() {
    for min_similarity in [0.0, 0.30, 0.50, 0.72, 0.95] {
        let mut fx = Fixture::new();
        fx.write("alpha.rs", "pub fn alpha() {}\n");
        fx.write("beta.rs", "pub fn beta() {}\n");
        fx.write("gamma.rs", "pub fn gamma() {}\n");
        let ev_a1 = fx.read_evidence("alpha.rs", "ra1");
        let ev_a2 = fx.read_evidence("alpha.rs", "ra2");
        let ev_b1 = fx.read_evidence("beta.rs", "rb1");
        let ev_b2 = fx.read_evidence("beta.rs", "rb2");
        let ev_g1 = fx.read_evidence("gamma.rs", "rg1");

        // 1. Exact text with empty significant tokens (all stopwords / 1-char) & disjoint keys.
        fx.note(
            "first_stop_key",
            "the and for a b",
            vec![],
            false,
            Some(0.9),
        );
        fx.note(
            "second_stop_key",
            "the and for a b",
            vec![],
            false,
            Some(0.7),
        );

        // 2. Empty tokens on both key and text.
        fx.note("a", "the and", vec![], false, Some(0.85));
        fx.note("b", "for with", vec![], false, Some(0.65));

        // 3. Shared boilerplate tokens + high-overlap cluster + contradictory negation.
        fx.note(
            "cluster_primary",
            "rust cargo workspace module caches compiled artifacts inside target dir",
            vec![ev_a1],
            false,
            Some(0.95),
        );
        fx.note(
            "cluster_dup",
            "rust cargo workspace module caches compiled artifacts inside target directory",
            vec![ev_b1],
            false,
            Some(0.80),
        );
        fx.note(
            "cluster_negated",
            "rust cargo workspace module does not cache compiled artifacts inside target dir",
            vec![ev_g1],
            false,
            Some(0.90),
        );

        // 4. Substring containment via dynamically absorbed evidence path:
        //    `cluster_primary` starts with only `alpha.rs`, absorbs `beta.rs` from `cluster_dup`,
        //    and then matches `cluster_sub_beta` (which shares `beta.rs` and contains a 16+ byte
        //    substring despite low overlap < 0.50).
        fx.note(
            "cluster_sub_beta",
            "rust cargo workspace module caches compiled artifacts inside target dir plus extra diagnostic flags for nightly profiling builds and custom linker overrides",
            vec![ev_b2],
            false,
            Some(0.60),
        );

        // 5. Same normalized key (`norm_key`) with moderate overlap >= 0.40 and < 0.72.
        fx.note(
            "retry_policy",
            "http client uses exponential backoff jitter retries",
            vec![ev_a2],
            false,
            Some(0.88),
        );
        fx.note(
            "retry-policy!",
            "http client uses exponential backoff with request timeout budget",
            vec![],
            false,
            Some(0.55),
        );

        // 6. Protected pins stay distinct while absorbing unprotected duplicates.
        fx.note(
            "pin_fmt_a",
            "always run cargo fmt check before opening pull requests",
            vec![],
            true,
            Some(1.0),
        );
        fx.note(
            "pin_fmt_b",
            "always run cargo fmt check before opening pull requests.",
            vec![],
            true,
            Some(1.0),
        );
        fx.note(
            "unprotected_fmt",
            "always run cargo fmt check before opening pull requests!",
            vec![],
            false,
            Some(0.70),
        );

        // 7. Distinct unrelated notes sharing common boilerplate words.
        for idx in 0..40 {
            fx.note(
                &format!("distinct_note_{idx:02}"),
                &format!(
                    "rust cargo workspace module handles subsystem_{idx:02} token_{idx:02}_a token_{idx:02}_b"
                ),
                vec![],
                false,
                Some(0.75),
            );
        }

        let policy = ConsolidationPolicy {
            min_similarity_for_merge: min_similarity,
            ..ConsolidationPolicy::default()
        };
        let now = Utc::now();
        let initial = fx.store.memory_list(&fx.scope).unwrap();
        let (scored, _) = score_and_rank_records(&fx.store, &fx.workspace, initial, now, &policy);
        let BruteForceOutcome {
            survivors: expected_survivors,
            merges: expected_merges,
            evidence_ids: expected_evidence,
        } = reference_brute_force_merges(&scored, min_similarity);

        let report = consolidate_memories_at(&mut fx.store, &fx.workspace, now, &policy).unwrap();
        assert_eq!(
            report.merged_duplicates,
            expected_merges.len(),
            "min_similarity={min_similarity}"
        );

        let remaining = fx.store.memory_list(&fx.scope).unwrap();
        let mut actual_keys: Vec<String> = remaining.iter().map(|m| m.key.clone()).collect();
        actual_keys.sort();
        let mut expected_keys = expected_survivors.clone();
        expected_keys.sort();
        assert_eq!(
            actual_keys, expected_keys,
            "survivors differed for min_similarity={min_similarity}"
        );

        let actual_by_key: HashMap<String, Vec<String>> = remaining
            .into_iter()
            .map(|m| {
                (
                    m.key,
                    m.evidence
                        .into_iter()
                        .map(|e| e.call_id)
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        for (key, ev_ids) in expected_survivors.into_iter().zip(expected_evidence) {
            assert_eq!(
                actual_by_key.get(&key),
                Some(&ev_ids),
                "absorbed evidence differed for key={key} min_similarity={min_similarity}"
            );
        }
    }
}

#[test]
fn inverted_index_prefilter_scales_subquadratically_on_hundreds_of_memories() {
    let mut fx = Fixture::new();
    let total_clusters = 600usize;
    let duplicate_clusters = 25usize;

    // 600 distinct memories that all share 4 high-frequency boilerplate tokens,
    // plus 25 near-duplicate notes that should merge into their primary note.
    for i in 0..total_clusters {
        fx.note(
            &format!("service_{i:04}"),
            &format!(
                "rust cargo workspace config handles component_{i:04} endpoint_{i:04} parser_{i:04} validator_{i:04}"
            ),
            vec![],
            false,
            Some(0.85),
        );
    }
    for i in 0..duplicate_clusters {
        fx.note(
            &format!("service_{i:04}_copy"),
            &format!(
                "rust cargo workspace config handles component_{i:04} endpoint_{i:04} parser_{i:04} validator_{i:04}."
            ),
            vec![],
            false,
            Some(0.65),
        );
    }

    let policy = ConsolidationPolicy::default();
    let now = Utc::now();
    let memories = fx.store.memory_list(&fx.scope).unwrap();
    let n = memories.len();
    assert_eq!(n, total_clusters + duplicate_clusters);

    // Measure how many candidate pairs the prefilter generates vs brute force N*(N-1)/2.
    let (scored, _) = score_and_rank_records(&fx.store, &fx.workspace, memories, now, &policy);
    let idx = CandidateIndex::build(&scored, policy.min_similarity_for_merge);
    let mut candidates = BTreeSet::new();
    let mut seen_paths = HashSet::new();
    let mut total_candidates = 0usize;
    for i in 0..scored.len() {
        idx.collect_candidates(i, &scored, &mut candidates, &mut seen_paths);
        total_candidates += candidates.len();
    }
    let brute_force_pairs = n * (n - 1) / 2;
    assert!(
        total_candidates < n * 4,
        "expected linear-ish candidate count (< {}), got {total_candidates} (vs {brute_force_pairs} brute-force pairs)",
        n * 4
    );

    let started = std::time::Instant::now();
    let report = consolidate_memories_at(&mut fx.store, &fx.workspace, now, &policy).unwrap();
    let elapsed = started.elapsed();

    assert_eq!(report.scanned, n);
    assert_eq!(report.merged_duplicates, duplicate_clusters);
    assert_eq!(
        fx.store.memory_list(&fx.scope).unwrap().len(),
        total_clusters
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "consolidation of {n} notes took unexpectedly long: {elapsed:?}"
    );
}
