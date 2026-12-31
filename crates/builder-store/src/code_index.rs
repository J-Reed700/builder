//! Atomic generations, vectors, graph lookups, and retrieval telemetry.
use super::{
    CodeIndexGuard, SQLITE_IN_BATCH_SIZE, Store, lock_contended, now, private_lock_options,
    sql_placeholders,
};
use anyhow::{Context, Result, ensure};
use builder_core::domain::{
    code_index::{
        CodeChunk, CodeHistoryEntry, CodeHistorySnapshot, CodeIndexRepository, CodeIndexSnapshot,
        CodeIndexStatus, CodeQuerySummary, CodeQueryTelemetry,
    },
    memory::validate_vector,
    vector::vector_similarity,
};
use fs2::FileExt;
use rusqlite::{OptionalExtension, ToSql, params, params_from_iter};
use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap, HashSet},
};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS code_index_state (
 scope TEXT PRIMARY KEY, generation INTEGER NOT NULL, snapshot_hash TEXT NOT NULL,
 status TEXT NOT NULL, completed_at TEXT NOT NULL, files INTEGER NOT NULL,
 chunks INTEGER NOT NULL, source_bytes INTEGER NOT NULL, skipped INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS code_index_files (
 scope TEXT NOT NULL, path TEXT NOT NULL, generation INTEGER NOT NULL,
 hash TEXT NOT NULL, source_bytes INTEGER NOT NULL, language TEXT NOT NULL,
 PRIMARY KEY(scope,path));
CREATE TABLE IF NOT EXISTS code_index_chunks (
 scope TEXT NOT NULL, id TEXT NOT NULL, path TEXT NOT NULL, generation INTEGER NOT NULL,
 content_hash TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(scope,id));
CREATE INDEX IF NOT EXISTS code_index_chunks_path ON code_index_chunks(scope,path);
CREATE INDEX IF NOT EXISTS code_index_chunks_content ON code_index_chunks(content_hash);
CREATE VIRTUAL TABLE IF NOT EXISTS code_index_fts USING fts5(
 scope UNINDEXED,id UNINDEXED,path,symbols,references,content);
CREATE TABLE IF NOT EXISTS code_index_vectors (
 content_hash TEXT NOT NULL, fingerprint TEXT NOT NULL, vector BLOB NOT NULL,
 PRIMARY KEY(content_hash,fingerprint));";

pub(super) const TELEMETRY_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS code_index_queries (
 id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL, session TEXT NOT NULL,
 source TEXT NOT NULL CHECK(source IN ('tool','automatic')), query TEXT NOT NULL,
 created_at TEXT NOT NULL, elapsed_ms INTEGER NOT NULL, candidates INTEGER NOT NULL,
 returned INTEGER NOT NULL, stale_suppressed INTEGER NOT NULL,
 semantic INTEGER NOT NULL CHECK(semantic IN (0,1)), coverage_indexed INTEGER,
 coverage_total INTEGER, result_paths TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS code_index_queries_scope
 ON code_index_queries(scope,id DESC);";

pub(super) const HISTORY_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS code_history_state (
 scope TEXT PRIMARY KEY, head TEXT NOT NULL, snapshot_hash TEXT NOT NULL,
 indexed_at TEXT NOT NULL, commits INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS code_history_entries (
 scope TEXT NOT NULL, revision TEXT NOT NULL, body TEXT NOT NULL,
 PRIMARY KEY(scope,revision));
CREATE VIRTUAL TABLE IF NOT EXISTS code_history_fts USING fts5(
 scope UNINDEXED,revision UNINDEXED,subject,paths);";

pub(super) const GRAPH_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS code_index_symbols (
 scope TEXT NOT NULL, normalized TEXT NOT NULL, symbol TEXT NOT NULL,
 chunk_id TEXT NOT NULL, path TEXT NOT NULL,
 role TEXT NOT NULL CHECK(role IN ('declaration','reference')),
 PRIMARY KEY(scope,normalized,chunk_id,role));
CREATE INDEX IF NOT EXISTS code_index_symbols_chunk
 ON code_index_symbols(scope,chunk_id);
CREATE INDEX IF NOT EXISTS code_index_symbols_path
 ON code_index_symbols(scope,path);
UPDATE code_index_state SET status='stale';";

fn join_into(values: &[String], out: &mut String) {
    out.clear();
    for (idx, value) in values.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(value);
    }
}

fn to_ascii_lowercase_into(value: &str, out: &mut String) {
    out.clear();
    out.push_str(value);
    out.make_ascii_lowercase();
}

/// Remove one file, its chunks and everything found through them. A chunk's
/// full-text row has the chunk's rowid; its other columns are not indexed, so
/// finding it by them would read the text of the whole index.
fn remove_file(tx: &rusqlite::Transaction<'_>, scope: &str, path: &str) -> Result<()> {
    tx.prepare_cached("DELETE FROM code_index_symbols WHERE scope=?1 AND path=?2")?
        .execute(params![scope, path])?;
    let rowids = tx
        .prepare_cached("SELECT rowid FROM code_index_chunks WHERE scope=?1 AND path=?2")?
        .query_map(params![scope, path], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for chunk in rowids.chunks(SQLITE_IN_BATCH_SIZE) {
        let placeholders = sql_placeholders(1, chunk.len());
        let sql = format!("DELETE FROM code_index_fts WHERE rowid IN ({placeholders})");
        tx.execute(&sql, params_from_iter(chunk.iter()))?;
    }
    tx.prepare_cached("DELETE FROM code_index_chunks WHERE scope=?1 AND path=?2")?
        .execute(params![scope, path])?;
    tx.prepare_cached("DELETE FROM code_index_files WHERE scope=?1 AND path=?2")?
        .execute(params![scope, path])?;
    Ok(())
}

/// Min-heap entry for keeping only the top-K dense hits in memory while
/// streaming `(id, path, vector)` rows without loading chunk JSON bodies.
struct DenseCandidate {
    score: f64,
    path: String,
    id: String,
}

impl DenseCandidate {
    fn cmp_better(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.path.cmp(&self.path))
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl PartialEq for DenseCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_better(other) == Ordering::Equal
    }
}

impl Eq for DenseCandidate {}

impl PartialOrd for DenseCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DenseCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering so `BinaryHeap::peek` returns the worst kept winner.
        other.cmp_better(self)
    }
}

/// Delete the files of the published generation that `snapshot` no longer has
/// as they are, and return the paths it still has unchanged.
fn retain_unchanged(
    tx: &rusqlite::Transaction<'_>,
    scope: &str,
    snapshot: &CodeIndexSnapshot,
) -> Result<HashSet<String>> {
    // The last rows differ only if something outside Buildog renumbered the
    // chunks (`VACUUM` may), and then no full-text row can be found by rowid.
    let aligned: bool = tx.query_row(
        "SELECT (SELECT MAX(rowid) FROM code_index_chunks)
             IS (SELECT rowid FROM code_index_fts ORDER BY rowid DESC LIMIT 1)",
        [],
        |row| row.get(0),
    )?;
    if !aligned {
        for table in ["symbols", "fts", "chunks", "files"] {
            tx.execute(&format!("DELETE FROM code_index_{table}"), [])?;
        }
        return Ok(HashSet::new());
    }
    let current = snapshot
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect::<HashMap<_, _>>();
    let published = tx
        .prepare("SELECT path,hash,language FROM code_index_files WHERE scope=?1")?
        .query_map([scope], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut unchanged = HashSet::new();
    for (path, hash, language) in published {
        if current
            .get(path.as_str())
            .is_some_and(|file| file.hash == hash && file.language == language)
        {
            unchanged.insert(path);
        } else {
            remove_file(tx, scope, &path)?;
        }
    }
    Ok(unchanged)
}

impl CodeIndexRepository for Store {
    type Writer = CodeIndexGuard;

    fn try_code_index_lock(&self, scope: &str) -> Result<Option<CodeIndexGuard>> {
        let path = self.index_path(scope, "lock")?;
        if let Some(parent) = path.parent() {
            builder_config::ensure_home(parent)?;
        }
        let file = private_lock_options().open(path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(CodeIndexGuard {
                file,
                scope: scope.to_owned(),
            })),
            Err(error) if lock_contended(&error) => Ok(None),
            Err(error) => Err(error).context("Could not acquire code index maintenance lock"),
        }
    }

    fn code_index_status(&self, scope: &str) -> Result<Option<CodeIndexStatus>> {
        Ok(self
            .index(scope)?
            .query_row(
                "SELECT generation,snapshot_hash,status,completed_at,files,chunks,source_bytes,skipped
                 FROM code_index_state WHERE scope=?1",
                [scope],
                |row| {
                    Ok(CodeIndexStatus {
                        generation: row.get(0)?,
                        snapshot_hash: row.get(1)?,
                        status: row.get(2)?,
                        completed_at: row.get(3)?,
                        files: row.get(4)?,
                        chunks: row.get(5)?,
                        source_bytes: row.get(6)?,
                        skipped: row.get(7)?,
                    })
                },
            )
            .optional()?)
    }

    fn code_index_replace(
        &mut self,
        writer: &CodeIndexGuard,
        snapshot: &CodeIndexSnapshot,
    ) -> Result<bool> {
        let scope = writer.scope();
        ensure!(
            !snapshot.snapshot_hash.is_empty(),
            "Code index snapshot hash is missing"
        );
        if self.code_index_status(scope)?.is_some_and(|state| {
            state.status == "ready" && state.snapshot_hash == snapshot.snapshot_hash
        }) {
            return Ok(false);
        }
        ensure!(
            snapshot.files.len() <= 50_000,
            "Code index file count exceeds storage bound"
        );
        ensure!(
            snapshot.chunks.len() <= 100_000,
            "Code index chunk count exceeds storage bound"
        );
        let file_paths = snapshot
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<HashSet<_>>();
        for chunk in &snapshot.chunks {
            ensure!(
                file_paths.contains(chunk.path.as_str()),
                "Code chunk references a missing file"
            );
            ensure!(
                chunk.start_line > 0 && chunk.end_line >= chunk.start_line,
                "Invalid code chunk line range"
            );
            ensure!(
                !chunk.content.is_empty() && chunk.content.len() <= 8192,
                "Invalid code chunk size"
            );
        }
        let mut index = self.index(scope)?;
        let tx = index.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let generation: i64 = tx.query_row(
            "SELECT COALESCE(MAX(generation),0)+1 FROM code_index_state WHERE scope=?1",
            [scope],
            |row| row.get(0),
        )?;
        // One edited file must not cost a rewrite of the whole checkout.
        let unchanged = retain_unchanged(&tx, scope, snapshot)?;
        {
            let mut insert_file = tx.prepare(
                "INSERT INTO code_index_files(scope,path,generation,hash,source_bytes,language)
                 VALUES(?1,?2,?3,?4,?5,?6)",
            )?;
            for file in &snapshot.files {
                if unchanged.contains(&file.path) {
                    continue;
                }
                insert_file.execute(params![
                    scope,
                    file.path,
                    generation,
                    file.hash,
                    file.source_bytes,
                    file.language
                ])?;
            }
        }
        {
            let mut insert_chunk = tx.prepare(
                "INSERT INTO code_index_chunks(scope,id,path,generation,content_hash,body)
                 VALUES(?1,?2,?3,?4,?5,?6)",
            )?;
            let mut insert_fts = tx.prepare(
                "INSERT INTO code_index_fts(rowid,scope,id,path,symbols,\"references\",content)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )?;
            let mut insert_symbol = tx.prepare(
                "INSERT OR IGNORE INTO code_index_symbols(scope,normalized,symbol,chunk_id,path,role)
                 VALUES(?1,?2,?3,?4,?5,?6)",
            )?;
            let mut json_buf = Vec::new();
            let mut symbols_buf = String::new();
            let mut refs_buf = String::new();
            let mut lower_buf = String::new();
            for chunk in &snapshot.chunks {
                if unchanged.contains(&chunk.path) {
                    continue;
                }
                json_buf.clear();
                serde_json::to_writer(&mut json_buf, chunk)?;
                let body = std::str::from_utf8(&json_buf)?;
                insert_chunk.execute(params![
                    scope,
                    chunk.id,
                    chunk.path,
                    generation,
                    chunk.content_hash,
                    body
                ])?;
                join_into(&chunk.symbols, &mut symbols_buf);
                join_into(&chunk.references, &mut refs_buf);
                insert_fts.execute(params![
                    tx.last_insert_rowid(),
                    scope,
                    chunk.id,
                    chunk.path,
                    symbols_buf.as_str(),
                    refs_buf.as_str(),
                    chunk.content
                ])?;
                for (role, values) in [
                    ("declaration", &chunk.symbols),
                    ("reference", &chunk.references),
                ] {
                    for symbol in values {
                        to_ascii_lowercase_into(symbol, &mut lower_buf);
                        insert_symbol.execute(params![
                            scope,
                            lower_buf.as_str(),
                            symbol,
                            chunk.id,
                            chunk.path,
                            role
                        ])?;
                    }
                }
            }
        }
        tx.execute(
            "INSERT INTO code_index_state(scope,generation,snapshot_hash,status,completed_at,files,chunks,source_bytes,skipped)
             VALUES(?1,?2,?3,'ready',?4,?5,?6,?7,?8)
             ON CONFLICT(scope) DO UPDATE SET generation=excluded.generation,snapshot_hash=excluded.snapshot_hash,
             status=excluded.status,completed_at=excluded.completed_at,files=excluded.files,chunks=excluded.chunks,
             source_bytes=excluded.source_bytes,skipped=excluded.skipped",
            params![
                scope,
                generation,
                snapshot.snapshot_hash,
                now(),
                snapshot.files.len(),
                snapshot.chunks.len(),
                snapshot.source_bytes,
                snapshot.skipped
            ],
        )?;
        // Content-addressed vectors can survive generations, but not forever.
        tx.execute(
            // The inner query needs only the key's index, not the vectors.
            "DELETE FROM code_index_vectors WHERE rowid IN (
                SELECT v.rowid FROM code_index_vectors v WHERE NOT EXISTS (
                    SELECT 1 FROM code_index_chunks c WHERE c.content_hash=v.content_hash))",
            [],
        )?;
        tx.commit()?;
        Ok(true)
    }

    fn code_index_lexical(
        &self,
        scope: &str,
        terms: &[String],
        limit: usize,
    ) -> Result<Vec<(CodeChunk, f64)>> {
        let expression = match_any(terms);
        ensure!(!expression.is_empty(), "Code index query is empty");
        // Paths and extracted references repeat across passages; give source
        // text and declarations greater weight than duplicated metadata.
        let index = self.index(scope)?;
        let mut stmt = index.prepare(
            "SELECT c.body,bm25(code_index_fts,0,0,0.1,1,0.1,1) FROM code_index_fts
             JOIN code_index_chunks c ON c.scope=code_index_fts.scope AND c.id=code_index_fts.id
             WHERE code_index_fts.scope=?1 AND code_index_fts MATCH ?2
             ORDER BY bm25(code_index_fts,0,0,0.1,1,0.1,1),c.path,c.id LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![scope, expression, limit.min(500)])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let body = row.get_ref(0)?.as_str()?;
            let score: f64 = row.get(1)?;
            out.push((serde_json::from_str(body)?, score));
        }
        Ok(out)
    }

    fn code_index_pending_vectors(
        &self,
        scope: &str,
        fingerprint: &str,
        limit: usize,
    ) -> Result<Vec<CodeChunk>> {
        let index = self.index(scope)?;
        let mut stmt = index.prepare(
            "SELECT MIN(c.body) FROM code_index_chunks c
             LEFT JOIN code_index_vectors v ON v.content_hash=c.content_hash AND v.fingerprint=?2
             WHERE c.scope=?1 AND v.content_hash IS NULL GROUP BY c.content_hash
             ORDER BY c.content_hash LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![scope, fingerprint, limit.min(128)])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let body = row.get_ref(0)?.as_str()?;
            out.push(serde_json::from_str(body)?);
        }
        Ok(out)
    }

    fn code_index_set_vectors(
        &mut self,
        writer: &CodeIndexGuard,
        fingerprint: &str,
        vectors: &[(String, Vec<f32>)],
    ) -> Result<()> {
        ensure!(
            !vectors.is_empty() && vectors.len() <= 128,
            "Invalid code vector batch"
        );
        let scope = writer.scope();
        let mut unique_hashes = Vec::with_capacity(vectors.len());
        let mut seen = HashSet::with_capacity(vectors.len());
        for (content_hash, vector) in vectors {
            validate_vector(vector)?;
            if seen.insert(content_hash.as_str()) {
                unique_hashes.push(content_hash.as_str());
            }
        }
        let mut index = self.index(scope)?;
        let tx = index.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            // Verify all target content hashes still exist in one batched query
            // instead of issuing one `SELECT EXISTS(...)` per vector.
            let placeholders = sql_placeholders(1, unique_hashes.len());
            let sql = format!(
                "SELECT COUNT(DISTINCT content_hash)
                 FROM code_index_chunks
                 WHERE content_hash IN ({placeholders})"
            );
            let present: usize = tx.query_row(
                &sql,
                params_from_iter(unique_hashes.iter().copied()),
                |row| row.get(0),
            )?;
            ensure!(
                present == unique_hashes.len(),
                "Code generation changed before its embedding batch completed"
            );
            let mut insert_stmt = tx.prepare(
                "INSERT OR REPLACE INTO code_index_vectors(content_hash,fingerprint,vector) VALUES(?1,?2,?3)",
            )?;
            let mut bytes = Vec::new();
            for (content_hash, vector) in vectors {
                super::encode_vector_into(vector, &mut bytes);
                insert_stmt.execute(params![content_hash, fingerprint, &bytes])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn code_index_dense(
        &self,
        scope: &str,
        fingerprint: &str,
        limit: usize,
    ) -> Result<Vec<(CodeChunk, Vec<f32>)>> {
        let index = self.index(scope)?;
        let mut stmt = index.prepare(
            "SELECT c.body,v.vector FROM code_index_chunks c JOIN code_index_vectors v
             ON v.content_hash=c.content_hash WHERE c.scope=?1 AND v.fingerprint=?2
             ORDER BY c.path,c.id LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![scope, fingerprint, limit.min(100_000)])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let body = row.get_ref(0)?.as_str()?;
            let bytes = row.get_ref(1)?.as_blob()?;
            let vector = super::decode_vector(bytes, "Invalid stored code vector")?;
            out.push((serde_json::from_str(body)?, vector));
        }
        Ok(out)
    }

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
        let index = self.index(scope)?;
        let scan_cap = scan_limit.min(100_000);
        let heap_cap = top_k.min(scan_cap).min(1024).saturating_add(1);
        // Phase 1: stream only `(id, path, vector)` and retain the top-K
        // winners in a bounded min-heap without loading chunk JSON bodies.
        let mut heap: BinaryHeap<DenseCandidate> = BinaryHeap::with_capacity(heap_cap);
        {
            let mut stmt = index.prepare(
                "SELECT c.id,c.path,v.vector FROM code_index_chunks c JOIN code_index_vectors v
                 ON v.content_hash=c.content_hash WHERE c.scope=?1 AND v.fingerprint=?2
                 ORDER BY c.path,c.id LIMIT ?3",
            )?;
            let mut rows = stmt.query(params![scope, fingerprint, scan_cap])?;
            let mut vector_buf = Vec::new();
            while let Some(row) = rows.next()? {
                let bytes = row.get_ref(2)?.as_blob()?;
                super::decode_vector_into(bytes, "Invalid stored code vector", &mut vector_buf)?;
                let Ok(score) = vector_similarity(query, &vector_buf) else {
                    continue;
                };
                if score < min_similarity {
                    continue;
                }
                let candidate = DenseCandidate {
                    score,
                    path: row.get(1)?,
                    id: row.get(0)?,
                };
                if heap.len() < top_k {
                    heap.push(candidate);
                } else if let Some(worst) = heap.peek()
                    && candidate.cmp_better(worst) == Ordering::Greater
                {
                    heap.pop();
                    heap.push(candidate);
                }
            }
        }
        if heap.is_empty() {
            return Ok(Vec::new());
        }
        // Phase 2: fetch full chunk bodies only for the surviving top-K ids.
        let winners: HashMap<String, f64> = heap
            .into_iter()
            .map(|candidate| (candidate.id, candidate.score))
            .collect();
        let winner_ids: Vec<&str> = winners.keys().map(String::as_str).collect();
        let mut out = Vec::with_capacity(winner_ids.len());
        for chunk in winner_ids.chunks(SQLITE_IN_BATCH_SIZE) {
            let placeholders = sql_placeholders(2, chunk.len());
            let sql = format!(
                "SELECT id, body FROM code_index_chunks WHERE scope=?1 AND id IN ({placeholders})"
            );
            let mut stmt = index.prepare(&sql)?;
            let mut bind: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() + 1);
            bind.push(&scope);
            for id in chunk {
                bind.push(id);
            }
            let mut rows = stmt.query(bind.as_slice())?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let body = row.get_ref(1)?.as_str()?;
                if let Some(&score) = winners.get(&id) {
                    out.push((serde_json::from_str::<CodeChunk>(body)?, score));
                }
            }
        }
        out.sort_by(|left, right| {
            right
                .1
                .total_cmp(&left.1)
                .then_with(|| left.0.path.cmp(&right.0.path))
                .then_with(|| left.0.start_line.cmp(&right.0.start_line))
                .then_with(|| left.0.id.cmp(&right.0.id))
        });
        Ok(out)
    }

    fn code_index_vector_coverage(&self, scope: &str, fingerprint: &str) -> Result<(usize, usize)> {
        Ok(self.index(scope)?.query_row(
            "SELECT COUNT(DISTINCT CASE WHEN v.content_hash IS NOT NULL THEN c.content_hash END),
                    COUNT(DISTINCT c.content_hash)
             FROM code_index_chunks c LEFT JOIN code_index_vectors v
             ON v.content_hash=c.content_hash AND v.fingerprint=?2 WHERE c.scope=?1",
            params![scope, fingerprint],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    fn code_index_remove_path(&mut self, writer: &CodeIndexGuard, path: &str) -> Result<()> {
        let scope = writer.scope();
        let mut index = self.index(scope)?;
        let tx = index.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        remove_file(&tx, scope, path)?;
        tx.execute(
            "UPDATE code_index_state SET status='stale' WHERE scope=?1",
            [scope],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn code_index_record_failure(&mut self, writer: &CodeIndexGuard, detail: &str) -> Result<()> {
        let scope = writer.scope();
        let flat = detail.replace(['\r', '\n'], " ");
        let detail = builder_core::text::clip(&flat, 500).0;
        let status = format!("refresh_failed: {detail}");
        self.index(scope)?.execute(
            "INSERT INTO code_index_state(scope,generation,snapshot_hash,status,completed_at,files,chunks,source_bytes,skipped)
             VALUES(?1,0,'',?2,?3,0,0,0,0)
             ON CONFLICT(scope) DO UPDATE SET status=excluded.status,completed_at=excluded.completed_at",
            params![scope, status, now()],
        )?;
        Ok(())
    }

    fn code_index_record_query(
        &mut self,
        writer: &CodeIndexGuard,
        telemetry: &CodeQueryTelemetry,
    ) -> Result<i64> {
        let scope = writer.scope();
        ensure!(
            !telemetry.query.is_empty() && telemetry.query.len() <= 1000,
            "Code query telemetry exceeds query bound"
        );
        ensure!(
            telemetry.result_paths.len() <= 20
                && telemetry
                    .result_paths
                    .iter()
                    .all(|path| !path.is_empty() && path.len() <= 4096),
            "Code query telemetry exceeds result bound"
        );
        let mut index = self.index(scope)?;
        let tx = index.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO code_index_queries(scope,session,source,query,created_at,elapsed_ms,
             candidates,returned,stale_suppressed,semantic,coverage_indexed,coverage_total,result_paths)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                scope,
                telemetry.session,
                telemetry.source.as_str(),
                telemetry.query,
                now(),
                telemetry.elapsed_ms,
                telemetry.candidates,
                telemetry.returned,
                telemetry.stale_suppressed,
                telemetry.semantic,
                telemetry.coverage.map(|value| value.0),
                telemetry.coverage.map(|value| value.1),
                serde_json::to_string(&telemetry.result_paths)?,
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "DELETE FROM code_index_queries WHERE scope=?1 AND id NOT IN (
             SELECT id FROM code_index_queries WHERE scope=?1 ORDER BY id DESC LIMIT 2000)",
            [scope],
        )?;
        tx.commit()?;
        Ok(id)
    }

    fn code_index_query_summary(&self, scope: &str) -> Result<CodeQuerySummary> {
        self.index(scope)?
            .query_row(
                "SELECT COUNT(*),COALESCE(SUM(returned=0),0),COALESCE(SUM(stale_suppressed),0),
                 CAST(COALESCE(ROUND(AVG(elapsed_ms)),0) AS INTEGER),MAX(created_at)
                 FROM code_index_queries WHERE scope=?1",
                [scope],
                |row| {
                    Ok(CodeQuerySummary {
                        queries: row.get(0)?,
                        abstentions: row.get(1)?,
                        stale_suppressions: row.get(2)?,
                        average_elapsed_ms: row.get(3)?,
                        last_query_at: row.get(4)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    fn code_history_replace(
        &mut self,
        writer: &CodeIndexGuard,
        snapshot: &CodeHistorySnapshot,
    ) -> Result<bool> {
        let scope = writer.scope();
        ensure!(
            !snapshot.head.is_empty() && !snapshot.snapshot_hash.is_empty(),
            "Code history snapshot identity is missing"
        );
        ensure!(
            snapshot.entries.len() <= 5000,
            "Code history exceeds storage bound"
        );
        if self
            .index(scope)?
            .query_row(
                "SELECT snapshot_hash FROM code_history_state WHERE scope=?1",
                [scope],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .is_some_and(|hash| hash == snapshot.snapshot_hash)
        {
            return Ok(false);
        }
        for entry in &snapshot.entries {
            ensure!(
                !entry.revision.is_empty()
                    && entry.revision.len() <= 128
                    && entry.subject.len() <= 1000
                    && entry.paths.len() <= 512
                    && entry
                        .paths
                        .iter()
                        .all(|path| !path.is_empty() && path.len() <= 4096),
                "Invalid code history entry"
            );
        }
        let mut index = self.index(scope)?;
        let tx = index.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM code_history_fts WHERE scope=?1", [scope])?;
        tx.execute("DELETE FROM code_history_entries WHERE scope=?1", [scope])?;
        {
            let mut insert_entry = tx.prepare(
                "INSERT INTO code_history_entries(scope,revision,body) VALUES(?1,?2,?3)",
            )?;
            let mut insert_fts = tx.prepare(
                "INSERT INTO code_history_fts(scope,revision,subject,paths) VALUES(?1,?2,?3,?4)",
            )?;
            let mut json_buf = Vec::new();
            let mut paths_buf = String::new();
            for entry in &snapshot.entries {
                json_buf.clear();
                serde_json::to_writer(&mut json_buf, entry)?;
                let body = std::str::from_utf8(&json_buf)?;
                insert_entry.execute(params![scope, entry.revision, body])?;
                join_into(&entry.paths, &mut paths_buf);
                insert_fts.execute(params![
                    scope,
                    entry.revision,
                    entry.subject,
                    paths_buf.as_str()
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO code_history_state(scope,head,snapshot_hash,indexed_at,commits)
             VALUES(?1,?2,?3,?4,?5) ON CONFLICT(scope) DO UPDATE SET
             head=excluded.head,snapshot_hash=excluded.snapshot_hash,
             indexed_at=excluded.indexed_at,commits=excluded.commits",
            params![
                scope,
                snapshot.head,
                snapshot.snapshot_hash,
                now(),
                snapshot.entries.len()
            ],
        )?;
        tx.commit()?;
        Ok(true)
    }

    fn code_history_available(&self, scope: &str) -> Result<bool> {
        Ok(self.index(scope)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM code_history_state WHERE scope=?1)",
            [scope],
            |row| row.get(0),
        )?)
    }

    fn code_history_lexical(
        &self,
        scope: &str,
        terms: &[String],
        limit: usize,
    ) -> Result<Vec<(CodeHistoryEntry, f64)>> {
        let expression = match_any(terms);
        ensure!(!expression.is_empty(), "Code history query is empty");
        let index = self.index(scope)?;
        let mut statement = index.prepare(
            "SELECT e.body,bm25(code_history_fts) FROM code_history_fts
             JOIN code_history_entries e ON e.scope=code_history_fts.scope
             AND e.revision=code_history_fts.revision
             WHERE code_history_fts.scope=?1 AND code_history_fts MATCH ?2
             ORDER BY bm25(code_history_fts),e.revision LIMIT ?3",
        )?;
        let mut rows = statement.query(params![scope, expression, limit.min(100)])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let body = row.get_ref(0)?.as_str()?;
            let score: f64 = row.get(1)?;
            out.push((serde_json::from_str(body)?, score));
        }
        Ok(out)
    }

    fn code_index_chunks_for_paths(
        &self,
        scope: &str,
        paths: &[String],
        chunks_per_path: usize,
    ) -> Result<Vec<CodeChunk>> {
        ensure!(paths.len() <= 100, "Too many code history paths");
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique_paths = Vec::with_capacity(paths.len());
        let mut seen = HashSet::with_capacity(paths.len());
        for path in paths {
            if seen.insert(path.as_str()) {
                unique_paths.push(path.as_str());
            }
        }
        let per_path = chunks_per_path.clamp(1, 4);
        let placeholders = sql_placeholders(3, unique_paths.len());
        let sql = format!(
            "SELECT path, body FROM (
                SELECT path, body,
                       ROW_NUMBER() OVER (
                           PARTITION BY path
                           ORDER BY CAST(json_extract(body,'$.start_line') AS INTEGER)
                       ) AS rn
                FROM code_index_chunks
                WHERE scope=?1 AND path IN ({placeholders})
             ) WHERE rn<=?2
             ORDER BY path, rn"
        );
        let index = self.index(scope)?;
        let mut statement = index.prepare(&sql)?;
        let mut bind: Vec<&dyn ToSql> = Vec::with_capacity(unique_paths.len() + 2);
        bind.push(&scope);
        bind.push(&per_path);
        for path in &unique_paths {
            bind.push(path);
        }
        let mut by_path: HashMap<String, Vec<CodeChunk>> =
            HashMap::with_capacity(unique_paths.len());
        let mut rows = statement.query(bind.as_slice())?;
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            let body = row.get_ref(1)?.as_str()?;
            by_path
                .entry(path)
                .or_default()
                .push(serde_json::from_str(body)?);
        }
        let mut chunks = Vec::with_capacity(paths.len() * per_path);
        if unique_paths.len() == paths.len() {
            for path in paths {
                if let Some(path_chunks) = by_path.remove(path) {
                    chunks.extend(path_chunks);
                }
            }
        } else {
            for path in paths {
                if let Some(path_chunks) = by_path.get(path) {
                    chunks.extend(path_chunks.iter().cloned());
                }
            }
        }
        Ok(chunks)
    }

    fn code_index_symbol_chunks(
        &self,
        scope: &str,
        symbols: &[String],
        limit: usize,
    ) -> Result<Vec<(CodeChunk, String, String)>> {
        ensure!(symbols.len() <= 32, "Too many exact code symbols");
        if symbols.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 500);
        let mut unique_symbols: Vec<String> = Vec::with_capacity(symbols.len());
        let mut seen_symbols = HashSet::with_capacity(symbols.len());
        let mut normalized = String::new();
        for symbol in symbols {
            to_ascii_lowercase_into(symbol, &mut normalized);
            if seen_symbols.insert(normalized.clone()) {
                unique_symbols.push(normalized.clone());
            }
        }
        let placeholders = sql_placeholders(3, unique_symbols.len());
        // The caller lists the most telling symbols first, so a common one
        // later in the list never crowds them out of the limit.
        let position = (0..unique_symbols.len())
            .map(|at| format!("WHEN ?{} THEN {at}", at + 3))
            .collect::<Vec<_>>()
            .join(" ");
        let sql = format!(
            "SELECT c.body, s.symbol, s.role FROM (
                SELECT s.chunk_id, s.symbol, s.role, s.path,
                       CASE s.normalized {position} END AS position,
                       ROW_NUMBER() OVER (
                           PARTITION BY s.chunk_id, s.role
                           ORDER BY CASE s.normalized {position} END, s.symbol
                       ) AS rn
                FROM code_index_symbols s
                WHERE s.scope=?1 AND s.normalized IN ({placeholders})
             ) s
             JOIN code_index_chunks c ON c.scope=?1 AND c.id=s.chunk_id
             WHERE s.rn=1
             ORDER BY s.position, s.role='declaration' DESC, s.path, c.id, s.role
             LIMIT ?2"
        );
        let index = self.index(scope)?;
        let mut statement = index.prepare(&sql)?;
        let mut bind: Vec<&dyn ToSql> = Vec::with_capacity(unique_symbols.len() + 2);
        bind.push(&scope);
        bind.push(&limit);
        for symbol in &unique_symbols {
            bind.push(symbol);
        }
        let mut chunks = Vec::with_capacity(limit.min(32));
        let mut rows = statement.query(bind.as_slice())?;
        while let Some(row) = rows.next()? {
            let body = row.get_ref(0)?.as_str()?;
            let symbol_name: String = row.get(1)?;
            let role: String = row.get(2)?;
            let chunk: CodeChunk = serde_json::from_str(body)?;
            chunks.push((chunk, symbol_name, role));
        }
        Ok(chunks)
    }
}

/// An FTS5 query matching any of `terms`, each quoted as a phrase so its
/// characters are never read as query syntax. Empty when there are no terms.
fn match_any(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

#[cfg(test)]
#[path = "code_index_tests.rs"]
mod tests;
