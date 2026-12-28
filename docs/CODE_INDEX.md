# Code index and repository retrieval

Builder maintains a per-checkout code index so the model can locate relevant symbols and passages via `code_search` without flooding context with broad listings.

## Update lifecycle

- **Triggers:** An idle OS filesystem watcher (debounced bursts, ignoring build/dependency dirs), a periodic full-scan fallback, and synchronous refresh on explicit `code_search`.
- **Isolated storage:** Published atomically into `code-index/<sha256(checkout_path)>.sqlite3` under a checkout-scoped advisory lock. Conversation writes in `builder.sqlite3` are never blocked by indexing; if another Builder process holds the index lock, readers use the last published generation.
- **Failure isolation:** Failed scans leave the last generation queryable and surface `refresh_error`. Index corruption disables code enrichment with a notice without affecting the conversation journal.
- **Live freshness check:** Before returning any result, Builder re-hashes each candidate file on disk and withholds stale entries.
- **Incremental vectors:** Embeddings are keyed by `(chunk_content_hash, embedding_fingerprint)` and drained in bounded idle batches. Lexical, exact, and graph search work normally while vectors are pending or disabled.

```mermaid
flowchart LR
    E[Filesystem event] --> D[Debounce]
    P[Periodic scan] --> S[Bounded scan]
    Q[Explicit code_search] --> S
    D --> S
    S --> H[Hash files & Tree-sitter chunks]
    H --> A[Atomic publish]
    A --> V[Content-addressed vector queue]
    V --> B[Idle embedding batches]
    A --> R[Exact + BM25 + graph + history + dense RRF]
    B --> R
    R --> F[Live file-hash check]
    F --> C[Diversified results]
```

## Ranking channels

Tree-sitter parses declarations and references for Rust, Python, JavaScript/TypeScript, Go, and Java; other languages use a bounded line-based fallback.

`code_search` fuses five channels with reciprocal-rank fusion (RRF):

1. **Exact symbol & path boosts**
2. **SQLite FTS5 / BM25** lexical matches
3. **Declaration/reference graph expansion** (seeded by top candidates, up to `code_index_graph_hops`)
4. **Recent Git commit subjects and changed paths** (path priors)
5. **Dense cosine similarity** (when memory embeddings are enabled and above `code_index_min_similarity_percent`)

Final selection diversifies to at most `code_index_chunks_per_file` chunks per file and explicitly abstains when nothing clears the bar. New user turns can also receive a small automatic lexical packet (up to 4 files, read-only, no foreground embedding) when the context budget allows.

## Configuration (`/settings`)

| Setting | Default | Purpose |
| --- | ---: | --- |
| `code_index` | on | Master switch and `code_search` availability |
| `code_index_background` | on | Idle refresh and vector batching |
| `code_index_watch` | on | Recursive filesystem watcher |
| `code_index_auto_context` | on | Automatic bounded lexical context on new turns |
| `code_index_telemetry` | on | Record query rank/latency/abstention stats (no source excerpts) |
| `code_index_semantic` | on | Dense indexing/search (requires `/memory` embeddings enabled) |
| `code_history` | on | Local Git commit/path ranking priors |
| `code_index_refresh_secs` | 30 | Full-scan fallback interval |
| `code_index_debounce_ms` | 500 | Watcher event coalesce delay |
| `code_index_embedding_batch` | 16 | Chunks per idle embedding batch |
| `code_index_embedding_timeout_secs` | 60 | Batch deadline |
| `code_search_results` | 10 | Max results returned |
| `code_index_chunks_per_file` | 2 | Per-file diversity cap |
| `code_index_lexical_candidates` | 100 | FTS5 candidate pool |
| `code_index_exact_candidates` | 100 | Exact symbol/reference pool |
| `code_index_dense_candidates` | 100 | Dense pool above similarity floor |
| `code_index_min_similarity_percent` | 25 | Minimum cosine similarity for dense candidates |
| `code_index_graph_hops` | 2 | Reference graph traversal depth |
| `code_index_graph_symbols` | 16 | Frontier width per hop |
| `code_index_graph_candidates` | 80 | Exact candidates per hop |
| `code_index_history_results` | 20 | Git history matches used as path priors |
| `code_history_commits` | 500 | Recent commits indexed |
| `code_history_timeout_secs` | 5 | Git capture timeout |
| `code_index_auto_candidates` | 40 | Lexical pool for automatic context |
| `code_index_auto_files` | 4 | Max files in automatic context |

`/settings` also configures max file count, per-file byte cap, total source bytes, and max chunks. Files exceeding those caps (or unreadable) are skipped and reported in `code_search` status and `/status` (fall back to `search` when files are skipped).

## Limits

- The symbol/reference graph is syntax/identifier-based, not compiler type-resolved (for compiler-resolved navigation, use `research` `semantic` with an installed LSP server).
- Local MiniLM embeddings have a 256-token chunk input limit.
