# Research runtime

When tools are enabled, Builder exposes the `research` tool for structured, evidence-tracked engineering: acceptance criteria, source-hashed observations, hypotheses, measured workspace checks, isolated candidate experiments, LSP navigation, independent coverage review, and archived history retrieval.

Ordinary conversations stay unconstrained; once the agent records a `plan`, the completion gate enforces a valid `finish` (`verified`, `unverified`, or `blocked`).

---

## Operations

All calls use `research({"request": {"operation": "...", ...}})`:

| Operation | Required / key fields | Purpose |
| --- | --- | --- |
| `plan` | `criteria` (>= 1) | Record acceptance criteria for the turn (fixed until the next user message) |
| `observe` | `artifacts` | Hash current file, JSON-pointer, or unique text-anchor selections |
| `symbols` | `query`, `glob?` | Rust AST declarations/references; lexical candidates for other languages |
| `semantic` | `server`, `args`, `path`, `line`, `character`, `feature` | Query an installed stdio LSP server (0-based UTF-16 positions) for definitions, references, or diagnostics |
| `hypothesis` | `claim`, `falsification`, `evidence_ids` | Record a falsifiable explanation backed by fresh observations |
| `verify` | `criterion`, `command`, `dependencies`, `hypothesis_id?`, `timeout_secs?` | Run a workspace check matching a planned criterion and snapshot source hashes before/after |
| `recheck` | `verification_id` | Re-run a previously recorded `verify` check unchanged against current source |
| `candidate_test` | `hypothesis_id`, `criterion`, `patches`, `command`, `timeout_secs?` | Test patches in a disposable copy of the workspace |
| `candidate_apply` | `candidate_id` | Apply a passing candidate if original snapshots and patch preconditions still match |
| `review` | `verification_ids` | Tool-free review call checking whether recorded outputs actually cover the criteria (`adequate` or `needs_work`) |
| `finish` | `outcome` (`verified`\|`unverified`\|`blocked`), `explanation` | Close a planned turn honestly |
| `learn` | `key`, `phase`, `procedure`, `applicability`, `verification_ids`, `supersedes?` | Save a reusable procedure backed by passing checks (requires memory enabled) |
| `recall` | `query`, `phase` (`locate`\|`diagnose`\|`implement`\|`verify`) | Retrieve current procedures or stale leads |
| `retire` | `key`, `reason` | Withdraw a procedure while keeping journal history |
| `history_search` | `query`, `include_archived`, `before_seq?` | Keyset-paginated search over original SQLite transcript |
| `history_read` | `seq`, `offset` | Read exact original message JSON page |
| `analyze` | `question`, `artifacts` | Independent map/reduce analysis over up to 4 source excerpts + synthesis |
| `status` | *(none)* | Current criteria, latest check statuses, review freshness, and finish state |

### Artifact and patch formats

```json
{"path": "src/api.rs", "selector": {"kind": "file"}}
{"path": "contracts.json", "selector": {"kind": "json_pointer", "pointer": "/responses/order"}}
{"path": "src/api.rs", "selector": {"kind": "anchor", "text": "pub fn lookup(id: Id) -> Option<Order>"}}
```

- Exact `anchor` selectors must match once. `json_pointer` hashes the parsed JSON subtree so unrelated edits do not invalidate it.
- Candidate patches take `{path, source_hash, old, new}` (one patch per physical file; `old` must match uniquely).

---

## Freshness, completion gate, and permissions

- **Freshness:** Observations track the selected bytes/JSON value. `verify` and candidates also hash all non-ignored workspace files (excluding `.git`, `.builder`, `target`, `node_modules`, `__pycache__`) before and after execution. Any source change—including by the check command itself—invalidates the check until re-verified (`recheck`). A later failed run of the same command voids an earlier pass.
- **Verified finish:** Requires a current passing check for every planned criterion plus a fresh `adequate` `review` (unless `review=false`). Without a valid `finish`, final answers are rejected up to `completion_retries` times before pausing pending.
- **Stale procedures:** `recall` revalidates proof hashes on every use and withholds text for stale procedures.
- **Permissions:** `verify`, `recheck`, `candidate_test`, and `semantic` require Execute approval; `candidate_apply` and `retire` require Write approval. Denied in `read-only` / plan mode. Candidate copies run with your user permissions (enable the Linux `bwrap` sandbox for confinement).
- **Storage:** Research state is derived from committed `research` tool calls/results in the existing journal; compound IDs use `session_id:call_id`.

---

## Bounds

- **Source snapshot:** Streaming hash of all non-ignored files (symlinks hashed by target, never followed; put large generated data in `.gitignore` or `.ignore`).
- **Retrieval window:** Newest 256 committed research records; up to 4 recalled procedures.
- **Output trimming:** Results > 30,000 bytes trim long text fields while keeping IDs/hashes/paths intact (`trimmed`). `semantic` caps at 20,000 bytes (`omitted`).
- **LSP:** Persistent warm pool (`rust-analyzer`, `basedpyright`/`pyright`, `typescript-language-server`, `gopls`), 20s default session timeout, 5s diagnostic wait, 1 MiB/message.
- **Analysis:** Up to 4 excerpts + 1 synthesis, 2,048 output tokens/call, 45s idle timeout (prompt-processing progress resets idle).

---

## Pipeline configuration

Configure per profile via CLI, `/settings` in chat (`/` filters, `s` saves, `r` resets), or transient `--pipeline KEY=VALUE` flags:

```sh
builder config pipeline show
builder --profile local config pipeline set candidates=false review=false
builder config pipeline set completion_retries=1 analysis_timeout_secs=30
builder config pipeline set enabled=false      # disable entire research tool
builder config pipeline reset
builder --pipeline review=false run "Refactor parser"
```

### Feature switches (all default `true`)

| Switch | Controls |
| --- | --- |
| `enabled` | Master switch for `research` tool, packet, and completion gate |
| `guidance` | Automatic workflow prompts |
| `planning` | `plan` operation and completion gate activation |
| `observations` | Explicit `observe` operation |
| `symbols` | `symbols` AST/lexical navigation |
| `semantic` | `semantic` LSP navigation/diagnostics |
| `hypotheses` | `hypothesis` operation |
| `verification` | `verify` / `recheck` (also disables `review`, `learn`, and verified finishes) |
| `candidates` | `candidate_test` and `candidate_apply` |
| `review` | `review` operation and review requirement for verified finishes |
| `completion_gate` | Reject/retry final answers without `finish` after a recorded `plan` |
| `procedures` | `learn`, `recall`, `retire` (also requires `builder memory enable`) |
| `auto_recall` | Automatic phase-aware procedure injection |
| `history` | `history_search` and `history_read` |
| `analysis` | `analyze` map/reduce operation |

### Budgets

| Budget | Default | Range / meaning |
| --- | ---: | --- |
| `completion_retries` | 2 | `0–8` corrective final attempts per run |
| `analysis_artifacts` | 4 | `1–4` source excerpts per `analyze` |
| `analysis_timeout_secs` | 45 | `1–120` idle seconds for `analyze` / `review` |
| `analysis_output_tokens` | 2048 | `256–8192` tokens per `analyze` / `review` call |
| `command_timeout_secs` | 0 | Max seconds for shell/research commands (`0` = unlimited) |
| `semantic_timeout_secs` | 20 | `1–120` total LSP session seconds |
| `diagnostic_wait_secs` | 5 | `1–120` seconds waiting for LSP diagnostics |
| `history_page_bytes` | 8000 | `256–8000` UTF-8 bytes per `history_read` page |
| `history_search_results` | 16 | `1–16` results per `history_search` page |
| `procedure_results` | 4 | `1–4` recalled procedures |
| `retrieval_records` | 256 | `1–256` recent research records scanned |

Freshness validation, exact patch preconditions, approval checks, and original-history retention cannot be disabled. See [EVALUATIONS.md](EVALUATIONS.md#research-runtime-ablation) for the ablation harness.
