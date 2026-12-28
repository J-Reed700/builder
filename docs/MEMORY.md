# Memory

Builder maintains two forms of memory in local SQLite:

1. **Cross-session project notes & `@user` preferences** — short, source-backed findings scoped to a canonical checkout path, plus explicit global preferences.
2. **Archived transcript retrieval** — compacted and rewound messages remain on disk and can be queried via `research` (`history_search` / `history_read`) while compaction checkpoints carry up to 32 exact source-verified user instruction quotes.

---

## Setup and modes

Run `/memory` in chat to open the interactive mode chooser, or configure from the CLI:

```sh
# 1. Local on-device embeddings (default; downloads ~91 MB pinned MiniLM ONNX model once)
builder memory enable --local

# 2. Keyword-only (SQLite FTS5, no model download)
builder memory enable --lexical

# 3. Opt-in remote embeddings (uses an explicit embedding profile)
builder memory enable --embedding-profile NAME \
  --query-prefix "query: " \
  --document-prefix "passage: "
```

- **Local model details:** Pinned [all-MiniLM-L6-v2 ONNX](https://huggingface.co/Qdrant/all-MiniLM-L6-v2-onnx/tree/5f1b8cd78bc4fb444dd171e59b18f3a3af89a079) (384-dim, 256-token limit, 2 CPU threads, SHA-256 verified) stored under `<data-dir>/models/all-MiniLM-L6-v2` (e.g. `~/Library/Application Support/dev.builder.builder/models/...` on macOS, `~/.local/share/builder/models/...` on Linux). Offline after install; missing/corrupt files fall back to lexical search, never to a remote endpoint.
- Changes made via `/memory` apply immediately; CLI changes take effect on the next session start.

---

## Commands and memory manager

`builder memory <cmd>`, `/memory <cmd>` in chat, the interactive manager, and remote `/api/memories` share one operations layer.

| Command | Action |
| --- | --- |
| `memory status` | Active backend, note counts, and last maintenance status |
| `memory list [--user]` | List project notes (or `@user` preferences with `--user`) |
| `memory get KEY [--revision N] [--user]` | Inspect a note and revision |
| `memory search QUERY` | Hybrid FTS5 + exact key/path + vector search |
| `memory remember KEY TEXT` | Save or update a global `@user` preference |
| `memory forget KEY [--user]` | Tombstone a note (retains audit revisions) |
| `memory pin KEY [--user]` / `unpin` | Protect or unprotect a note from consolidation pruning |
| `memory consolidate` | Merge near-duplicate project notes and prune stale/low-confidence ones |
| `memory browse` | Open the interactive full-screen memory manager |
| `memory index` | *(CLI only)* Embed pending notes |
| `memory refresh SESSION_ID` | *(CLI only)* Run bounded extraction/embedding on an inactive session |
| `memory task SESSION_ID` | *(CLI only)* Show extracted session task state |

- **Explicit scope:** Project notes and `@user` preferences can share a key. `list`, `get`, `forget`, `pin`, and `unpin` always target project notes unless `--user` is passed.
- **Output:** Terminal commands render a formatted panel; pass `--json` for JSON (non-TTY output is always JSON).

### Interactive manager (`/memory browse`)

| Key | Action |
| --- | --- |
| `Up`/`Down` or `j`/`k` | Move selection |
| `Tab` | Cycle filter: All / Project / `@user` |
| `/` | Filter by key, text, kind, scope, or evidence |
| `p` | Pin / unpin |
| `a` | Add `@user` preference (key <= 100 bytes, text <= 1,600 bytes) |
| `d` then `y` | Forget selected note |
| `c` | Run consolidation |
| `Esc` / `q` | Exit |

---

## Automatic idle extraction and retrieval

- **Post-answer idle pass:** After a foreground turn finishes with new `read_file` results (up to 16 recent reads), a cancellable idle task extracts structured findings (90s deadline, 2,048 output tokens, JSON mode, thinking disabled on `llama.cpp`) and embeds up to 2 pending notes per pass. Any new user message cancels idle maintenance immediately.
- **KV-cache / `llama-gate` guard:** Idle extraction is deferred while a `llama-gate` model swap is active, when the loaded model differs from the extraction model, or when the server advertises a single slot (`/props` `total_slots == 1`), preventing foreground KV-cache eviction. Point `memory.extraction_profile` (or `routing.small`) at a separate endpoint to avoid deferral. `/status` reports deferrals.
- **Source-hash verification:** Every finding must cite at least one `read_file` call with its full-file hash. On search, Builder re-checks cited files: changed, deleted, or rewound files withhold the old claim and return only a stale location lead.
- **Foreground packet vs. explicit search:** Automatic per-turn packets use fast lexical + exact key/path matching (capped at 6,000 bytes) so embeddings never stall a prompt. Explicit agent searches fuse FTS5, exact keys/paths, and cosine vectors (RRF), returning up to 8 notes / 6,000 bytes and requiring `memory_min_similarity_percent` and `memory_min_margin_percent` (configurable in `/settings`) to accept dense matches.
- **Session task state:** Extracted next-step proposals are omitted while an unfinished `todo_write` list exists so the agent follows one plan.

---

## Consolidation

Consolidation never runs automatically and never calls a model—trigger it with `builder memory consolidate` or `/memory consolidate`:

- **Merge:** Near-duplicate project notes (similarity >= 0.72, excluding pairs differing in negation) merge into the strongest survivor (pinned → verified → unverifiable → stale). Unverified duplicates never contribute evidence to a verified survivor.
- **Prune:**
  - *Verified* (active evidence, unchanged files): kept; confidence does not decay.
  - *Stale* (changed file or rewound evidence): pruned 7 days after going stale.
  - *Unverifiable* (no evidence or unreadable file): confidence halves every 30 days; pruned once >= 30 days old and confidence < 0.5.
- **Capacity:** Active notes cap at 2,000 per checkout (hard write cap 10,000). Stalest, lowest-confidence unprotected notes prune first.
- **Protected notes:** Pinned notes, `@user` preferences, and explicit short user corrections are never merged away or pruned.

---

## Storage, permissions, and limits

- **Scoping & concurrency:** Findings are scoped to canonical checkout paths and updated via optimistic CAS revisions. Rewinds deactivate provenance without deleting audit history.
- **Permissions:** `memory_search` and `memory_get` are read-only; `memory_upsert` and `memory_forget` are writes (require approval under `ask`, blocked in plan/read-only mode). Remote `/api/memories` exposes project notes only and never allows creating `@user` preferences.
- **Deadlines:** Local embeddings use a 15s caller deadline (8,192-byte input cap); remote embeddings use a 3s deadline with per-pass circuit breaking.
- **Privacy:** Notes and transcripts live in plaintext SQLite. Local embeddings never leave your machine; relevant findings are sent to your configured chat endpoint.
