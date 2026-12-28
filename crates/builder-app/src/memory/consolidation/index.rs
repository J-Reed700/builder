//! Fast prefilter index for finding near-duplicate memory notes during
//! consolidation.
//!
//! Produces the exact same merges and ascending-index order as checking every
//! pair (`O(N^2)`) across all four duplicate rules:
//! 1. Exact normalized body match (`norm_text`).
//! 2. Word overlap ratio (`shared / combined`) `>= min_similarity`, found by
//!    sorting each note's words rarest-first and indexing only the prefix needed
//!    to guarantee at least one shared word.
//! 3. Matching normalized key (`norm_key`) with word overlap `>= 0.40`.
//! 4. Substring containment (`min_len >= 16`) with word overlap `>= 0.50` or a
//!    shared non-`@` evidence path (including paths newly absorbed mid-pass).

use super::ScoredRecord;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Clone, Copy)]
struct TokenPosting {
    token_len: usize,
    pos: usize,
    idx: usize,
}

/// Candidate prefilter over unprotected records.
pub(super) struct CandidateIndex {
    /// Minimum word-overlap threshold used for prefix and length filtering (`min(min_similarity, 0.50)`).
    min_overlap_threshold: f64,
    /// Maximum token set size across all records, bounding length binary searches.
    max_token_len: usize,
    /// Rare-first prefix token IDs for every record `0..records.len()`.
    prefixes: Vec<Vec<usize>>,
    /// Total token set size for each record `0..records.len()`.
    token_lens: Vec<usize>,
    /// Posting list of unprotected records for each token ID, sorted by `(token_len, idx)`.
    token_postings: Vec<Vec<TokenPosting>>,
    /// Unprotected record indices whose normalized token set is empty (sorted ascending).
    empty_tokens: Vec<usize>,
    /// Hash bucket of non-empty `norm_text` -> sorted unprotected record indices.
    norm_text_postings: HashMap<u64, Vec<usize>>,
    /// Hash bucket of non-empty `norm_key` -> sorted unprotected record indices.
    norm_key_postings: HashMap<u64, Vec<usize>>,
    /// Non-`@` evidence file path -> sorted unprotected record indices.
    evidence_path_postings: HashMap<String, Vec<usize>>,
    /// Precomputed `norm_text` hash for each record (`0` when empty).
    norm_text_hashes: Vec<u64>,
    /// Precomputed `norm_key` hash for each record (`0` when empty).
    norm_key_hashes: Vec<u64>,
}

impl CandidateIndex {
    /// Build candidate indices for `records` under word-overlap threshold `min_similarity`.
    /// Callers must ensure `min_similarity > 0.0` (degenerate `<= 0.0` or `NaN`
    /// thresholds fall back to direct scan).
    pub(super) fn build(records: &[ScoredRecord], min_similarity: f64) -> Self {
        // Cover both direct overlap (`>= min_similarity`) and substring overlap (`>= 0.50`).
        // Key-matched (`>= 0.40`) pairs are retrieved directly via `norm_key_postings`.
        let min_overlap_threshold = min_similarity.min(0.50);

        let mut token_ids: HashMap<&str, usize> = HashMap::new();
        let mut token_doc_counts: Vec<usize> = Vec::new();
        let mut record_token_ids: Vec<Vec<usize>> = Vec::with_capacity(records.len());
        let mut max_token_len = 0usize;

        for record in records {
            max_token_len = max_token_len.max(record.tokens.len());
            let mut ids = Vec::with_capacity(record.tokens.len());
            for token in &record.tokens {
                let next_id = token_doc_counts.len();
                let id = *token_ids.entry(token.as_str()).or_insert_with(|| {
                    token_doc_counts.push(0);
                    next_id
                });
                token_doc_counts[id] += 1;
                ids.push(id);
            }
            record_token_ids.push(ids);
        }
        drop(token_ids);

        let mut prefixes = Vec::with_capacity(records.len());
        let mut token_lens = Vec::with_capacity(records.len());
        let mut token_postings: Vec<Vec<TokenPosting>> = vec![Vec::new(); token_doc_counts.len()];
        let mut empty_tokens = Vec::new();
        let mut norm_text_postings: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut norm_key_postings: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut evidence_path_postings: HashMap<String, Vec<usize>> = HashMap::new();
        let mut norm_text_hashes = Vec::with_capacity(records.len());
        let mut norm_key_hashes = Vec::with_capacity(records.len());
        let mut seen_paths: HashSet<&str> = HashSet::new();

        for (idx, (record, mut ids)) in records.iter().zip(record_token_ids).enumerate() {
            let token_len = ids.len();
            token_lens.push(token_len);
            // Sort tokens rarest-first so common boilerplate words fall at the
            // end of each prefix and get skipped by length and position bounds.
            ids.sort_unstable_by_key(|&id| (token_doc_counts[id], id));
            let prefix_len = required_prefix_len(token_len, min_overlap_threshold);
            ids.truncate(prefix_len);

            let text_hash = if record.norm_text.is_empty() {
                0
            } else {
                hash_str(&record.norm_text)
            };
            let key_hash = if record.norm_key.is_empty() {
                0
            } else {
                hash_str(&record.norm_key)
            };
            norm_text_hashes.push(text_hash);
            norm_key_hashes.push(key_hash);

            // Protected records are never absorbed as `j`, only ever act as survivor `i`.
            if !record.protected {
                if token_len == 0 {
                    empty_tokens.push(idx);
                } else {
                    for (pos, &token_id) in ids.iter().enumerate() {
                        token_postings[token_id].push(TokenPosting {
                            token_len,
                            pos,
                            idx,
                        });
                    }
                }
                if !record.norm_text.is_empty() {
                    norm_text_postings.entry(text_hash).or_default().push(idx);
                }
                if !record.norm_key.is_empty() {
                    norm_key_postings.entry(key_hash).or_default().push(idx);
                }
                seen_paths.clear();
                for ev in &record.memory.evidence {
                    if !ev.path.starts_with('@') && seen_paths.insert(ev.path.as_str()) {
                        evidence_path_postings
                            .entry(ev.path.clone())
                            .or_default()
                            .push(idx);
                    }
                }
            }
            prefixes.push(ids);
        }

        for postings in &mut token_postings {
            postings.sort_unstable_by_key(|p| (p.token_len, p.idx));
        }

        Self {
            min_overlap_threshold,
            max_token_len,
            prefixes,
            token_lens,
            token_postings,
            empty_tokens,
            norm_text_postings,
            norm_key_postings,
            evidence_path_postings,
            norm_text_hashes,
            norm_key_hashes,
        }
    }

    /// Populate `candidates` with every unprotected `j > survivor_idx` that could
    /// satisfy `are_near_duplicates(&records[survivor_idx], &records[j], ...)`,
    /// recording the survivor's initial evidence paths in `seen_paths`.
    pub(super) fn collect_candidates(
        &self,
        survivor_idx: usize,
        records: &[ScoredRecord],
        candidates: &mut BTreeSet<usize>,
        seen_paths: &mut HashSet<String>,
    ) {
        candidates.clear();
        seen_paths.clear();
        let survivor = &records[survivor_idx];
        let len_a = self.token_lens[survivor_idx];

        if len_a == 0 {
            add_postings(
                &self.empty_tokens,
                survivor_idx,
                survivor,
                records,
                candidates,
            );
        } else {
            let min_len = min_matching_len(len_a, self.min_overlap_threshold);
            for (pos_a, &token_id) in self.prefixes[survivor_idx].iter().enumerate() {
                let remaining_a = len_a - pos_a;
                let max_len = max_matching_len_at_pos(
                    len_a,
                    remaining_a,
                    self.min_overlap_threshold,
                    self.max_token_len,
                );
                if min_len > max_len {
                    continue;
                }
                let postings = &self.token_postings[token_id];
                let start = postings.partition_point(|p| p.token_len < min_len);
                let end = postings.partition_point(|p| p.token_len <= max_len);
                for posting in &postings[start..end] {
                    if posting.idx <= survivor_idx {
                        continue;
                    }
                    let candidate = &records[posting.idx];
                    if candidate.removed || candidate.negations != survivor.negations {
                        continue;
                    }
                    let max_overlap = remaining_a.min(posting.token_len - posting.pos);
                    let min_combined = len_a + posting.token_len - max_overlap;
                    if (max_overlap as f64 / min_combined as f64) >= self.min_overlap_threshold {
                        candidates.insert(posting.idx);
                    }
                }
            }
        }
        if !survivor.norm_text.is_empty()
            && let Some(postings) = self
                .norm_text_postings
                .get(&self.norm_text_hashes[survivor_idx])
        {
            add_postings(postings, survivor_idx, survivor, records, candidates);
        }
        if !survivor.norm_key.is_empty()
            && let Some(postings) = self
                .norm_key_postings
                .get(&self.norm_key_hashes[survivor_idx])
        {
            add_postings(postings, survivor_idx, survivor, records, candidates);
        }
        for ev in &survivor.memory.evidence {
            if !ev.path.starts_with('@')
                && seen_paths.insert(ev.path.clone())
                && let Some(postings) = self.evidence_path_postings.get(&ev.path)
            {
                add_postings(postings, survivor_idx, survivor, records, candidates);
            }
        }
    }

    /// When a survivor absorbs new verified evidence from `absorbed_idx`, add
    /// any candidate `k > absorbed_idx` sharing the newly gained evidence paths.
    pub(super) fn add_newly_absorbed_paths(
        &self,
        survivor_idx: usize,
        after_idx: usize,
        records: &[ScoredRecord],
        candidates: &mut BTreeSet<usize>,
        seen_paths: &mut HashSet<String>,
    ) {
        let survivor = &records[survivor_idx];
        for ev in &survivor.memory.evidence {
            if !ev.path.starts_with('@')
                && seen_paths.insert(ev.path.clone())
                && let Some(postings) = self.evidence_path_postings.get(&ev.path)
            {
                add_postings(postings, after_idx, survivor, records, candidates);
            }
        }
    }
}

fn add_postings(
    postings: &[usize],
    after_idx: usize,
    survivor: &ScoredRecord,
    records: &[ScoredRecord],
    candidates: &mut BTreeSet<usize>,
) {
    let start = postings.partition_point(|&idx| idx <= after_idx);
    for &idx in &postings[start..] {
        let candidate = &records[idx];
        if !candidate.removed && candidate.negations == survivor.negations {
            candidates.insert(idx);
        }
    }
}

fn hash_str(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Smallest integer `min_shared >= 1` where `min_shared / len >= threshold`.
fn min_matching_len(len: usize, threshold: f64) -> usize {
    if len == 0 || threshold <= 0.0 || threshold.is_nan() {
        return 1;
    }
    let mut min_shared = ((threshold * len as f64).floor() as usize).clamp(1, len);
    while min_shared > 1 && ((min_shared - 1) as f64 / len as f64) >= threshold {
        min_shared -= 1;
    }
    while min_shared < len && (min_shared as f64 / len as f64) < threshold {
        min_shared += 1;
    }
    min_shared
}

/// Largest token count `len_b <= cap` that can still reach `threshold` overlap
/// with `A` if their first shared word appears with `remaining_a` words left in `A`.
fn max_matching_len_at_pos(len_a: usize, remaining_a: usize, threshold: f64, cap: usize) -> usize {
    if remaining_a == 0 || threshold <= 0.0 || threshold.is_nan() {
        return cap;
    }
    let raw = ((remaining_a as f64 * (1.0 + threshold) / threshold).ceil() as usize)
        .saturating_sub(len_a)
        .saturating_add(1);
    let mut max_len = raw.min(cap);
    while max_len > 0 && (remaining_a as f64 / (len_a + max_len - remaining_a) as f64) < threshold {
        max_len -= 1;
    }
    while max_len < cap
        && (remaining_a as f64 / (len_a + (max_len + 1) - remaining_a) as f64) >= threshold
    {
        max_len += 1;
    }
    max_len
}

/// Minimum prefix length `len - min_shared + 1` that must be indexed so any
/// pair reaching `threshold` word overlap is guaranteed to share at least one
/// word in their prefixes (assuming both lists use the same sort order).
pub(super) fn required_prefix_len(len: usize, threshold: f64) -> usize {
    if len == 0 || threshold <= 0.0 || threshold.is_nan() {
        return len;
    }
    len - min_matching_len(len, threshold) + 1
}
