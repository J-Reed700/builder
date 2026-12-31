//! Checkout-scoped index values. Indexed text is navigation evidence;
//! callers must validate file hashes against current source before use.
//! [`CodeIndexRepository`] is the port the application keeps the index through.
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeIndexFile {
    pub path: String,
    /// Changes when the source does, or when the same source would now give
    /// different chunks. A file whose hash is unchanged is not indexed again.
    pub hash: String,
    pub source_bytes: usize,
    pub language: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeChunk {
    pub id: String,
    pub path: String,
    pub file_hash: String,
    pub content_hash: String,
    pub language: String,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub symbols: Vec<String>,
    pub references: Vec<String>,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeIndexSnapshot {
    pub snapshot_hash: String,
    pub files: Vec<CodeIndexFile>,
    pub chunks: Vec<CodeChunk>,
    pub source_bytes: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeIndexStatus {
    pub generation: i64,
    pub snapshot_hash: String,
    pub status: String,
    pub completed_at: String,
    pub files: usize,
    pub chunks: usize,
    pub source_bytes: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodeQuerySource {
    Tool,
    Automatic,
}

impl CodeQuerySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Automatic => "automatic",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeQueryTelemetry {
    pub session: String,
    pub source: CodeQuerySource,
    pub query: String,
    pub elapsed_ms: u64,
    pub candidates: usize,
    pub returned: usize,
    pub stale_suppressed: usize,
    pub semantic: bool,
    pub coverage: Option<(usize, usize)>,
    pub result_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeQuerySummary {
    pub queries: usize,
    pub abstentions: usize,
    pub stale_suppressions: usize,
    pub average_elapsed_ms: u64,
    pub last_query_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeHistoryEntry {
    pub revision: String,
    pub unix_time: i64,
    pub subject: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeHistorySnapshot {
    pub head: String,
    pub snapshot_hash: String,
    pub entries: Vec<CodeHistoryEntry>,
}

/// One index per checkout (`scope`): published generations of files and
/// chunks, their embeddings, a symbol lookup, the commit history index and
/// retrieval telemetry. Readers never wait for the writer; every mutation
/// takes the writer capability for its scope, so there is one writer per
/// index across processes.
pub trait CodeIndexRepository {
    /// The sole-writer capability for one checkout's index. It is held until
    /// dropped, and released when the process ends.
    type Writer: Send + 'static;

    /// Nonblocking: `None` means another holder is writing this checkout's
    /// index, and callers continue on the last published generation.
    fn try_code_index_lock(&self, scope: &str) -> Result<Option<Self::Writer>>;
    /// The state of the latest generation or failed scan of `scope`, if any.
    fn code_index_status(&self, scope: &str) -> Result<Option<CodeIndexStatus>>;
    /// Atomically publish a complete generation, rewriting only the files whose
    /// hash or language changed since the last one. The prior generation remains
    /// visible if validation, serialization, or any SQLite write fails.
    /// Returns false, changing nothing, when the snapshot is already published.
    fn code_index_replace(
        &mut self,
        writer: &Self::Writer,
        snapshot: &CodeIndexSnapshot,
    ) -> Result<bool>;
    /// Up to `limit` chunks whose text matches any of `terms`, each taken as
    /// a whole phrase, best first, with their full-text scores (lower is
    /// better). Refused when there are no terms.
    fn code_index_lexical(
        &self,
        scope: &str,
        terms: &[String],
        limit: usize,
    ) -> Result<Vec<(CodeChunk, f64)>>;
    /// Up to `limit` (at most 128) chunks with distinct content that have no
    /// embedding from the embedder `fingerprint` yet.
    fn code_index_pending_vectors(
        &self,
        scope: &str,
        fingerprint: &str,
        limit: usize,
    ) -> Result<Vec<CodeChunk>>;
    /// Save a batch of up to 128 embeddings by chunk content hash. Refused
    /// when a chunk left the index before the batch completed.
    fn code_index_set_vectors(
        &mut self,
        writer: &Self::Writer,
        fingerprint: &str,
        vectors: &[(String, Vec<f32>)],
    ) -> Result<()>;
    /// Up to `limit` chunks with their embeddings from the embedder `fingerprint`.
    fn code_index_dense(
        &self,
        scope: &str,
        fingerprint: &str,
        limit: usize,
    ) -> Result<Vec<(CodeChunk, Vec<f32>)>>;
    /// Score stored embeddings for `scope` + `fingerprint` against `query`,
    /// returning up to `top_k` chunks with cosine similarity at least
    /// `min_similarity`, sorted by descending similarity then
    /// `(path, start_line, id)`.
    fn code_index_dense_top_k(
        &self,
        scope: &str,
        fingerprint: &str,
        query: &[f32],
        min_similarity: f64,
        scan_limit: usize,
        top_k: usize,
    ) -> Result<Vec<(CodeChunk, f64)>> {
        if top_k == 0 {
            return Ok(Vec::new());
        }
        let mut dense = self
            .code_index_dense(scope, fingerprint, scan_limit)?
            .into_iter()
            .filter_map(|(chunk, vector)| {
                crate::domain::vector::vector_similarity(query, &vector)
                    .ok()
                    .map(|score| (chunk, score))
            })
            .filter(|(_, score)| *score >= min_similarity)
            .collect::<Vec<_>>();
        dense.sort_by(|left, right| {
            right
                .1
                .total_cmp(&left.1)
                .then_with(|| left.0.path.cmp(&right.0.path))
                .then_with(|| left.0.start_line.cmp(&right.0.start_line))
                .then_with(|| left.0.id.cmp(&right.0.id))
        });
        dense.truncate(top_k);
        Ok(dense)
    }
    /// How many distinct chunk contents have an embedding from `fingerprint`,
    /// and how many there are.
    fn code_index_vector_coverage(&self, scope: &str, fingerprint: &str) -> Result<(usize, usize)>;
    /// Drop one file and its chunks from the published generation.
    fn code_index_remove_path(&mut self, writer: &Self::Writer, path: &str) -> Result<()>;
    /// Record a failed complete scan without deleting or replacing the last
    /// queryable generation.
    fn code_index_record_failure(&mut self, writer: &Self::Writer, detail: &str) -> Result<()>;
    /// Persist bounded retrieval diagnostics. This records navigation metadata,
    /// not source excerpts, prompts, model output, or credentials.
    fn code_index_record_query(
        &mut self,
        writer: &Self::Writer,
        telemetry: &CodeQueryTelemetry,
    ) -> Result<i64>;
    /// Totals over the retrieval diagnostics kept for `scope`.
    fn code_index_query_summary(&self, scope: &str) -> Result<CodeQuerySummary>;
    /// Replace the commit history index. Returns false, changing nothing,
    /// when the snapshot is already published.
    fn code_history_replace(
        &mut self,
        writer: &Self::Writer,
        snapshot: &CodeHistorySnapshot,
    ) -> Result<bool>;
    /// Whether a commit history index was ever published for `scope`.
    fn code_history_available(&self, scope: &str) -> Result<bool>;
    /// Up to `limit` history entries matching any of `terms`, each taken as a
    /// whole phrase, best first, with their full-text scores (lower is
    /// better). Refused when there are no terms.
    fn code_history_lexical(
        &self,
        scope: &str,
        terms: &[String],
        limit: usize,
    ) -> Result<Vec<(CodeHistoryEntry, f64)>>;
    /// The first `chunks_per_path` chunks of each of up to 100 `paths`, in
    /// line order.
    fn code_index_chunks_for_paths(
        &self,
        scope: &str,
        paths: &[String],
        chunks_per_path: usize,
    ) -> Result<Vec<CodeChunk>>;
    /// Up to `limit` chunks that declare or reference any of up to 32 exact
    /// `symbols`, declarations first, with the symbol and its role.
    fn code_index_symbol_chunks(
        &self,
        scope: &str,
        symbols: &[String],
        limit: usize,
    ) -> Result<Vec<(CodeChunk, String, String)>>;
}
