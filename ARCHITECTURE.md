# Architecture

Builder is a local-first coding agent runtime written in Rust. Its central design rule is that **the SQLite journal owns conversation state; the model connection does not.**

## Crate boundaries and dependency layers

The workspace enforces an inward dependency rule across 10 packages (checked automatically by `tests/architecture/main.rs`, with `unsafe_code = "forbid"` workspace-wide):

```text
Frontends       builder (CLI, terminal, remote host), builder-gateway, builder-remote-protocol
                    │
Application     builder-app (agent loop, session service, memory, research, code index, scheduling, doctor)
                    │
Infrastructure  builder-store (SQLite), builder-provider (HTTP/SSE/local server), builder-tools, builder-embedding
                    │
Configuration   builder-config (layers, profiles, overrides, trust, imports, atomic/locked files)
                    │
Domain          builder-core (domain values, pure interpretation, repository & embedder ports)
```

| Crate | Owns | Does not own |
| --- | --- | --- |
| `builder-core` | Domain types (`Message`, `ToolOutcome`, `ProviderState`, etc.), pure interpretation, repository & `Embedder` ports | SQL, config files, HTTP, terminal UI, tool execution |
| `builder-config` | Config layers (`Stack`), `ProfileOverrides`, presets, workspace `trust::Gate`, imports, atomic/locked file I/O | Durable sessions, transport, UI |
| `builder-store` | Private SQLite connections, transactional migrations, `Store` implementing all repository ports, session/index/scheduler OS locks | Config policy, transport, UI |
| `builder-provider` | `Provider` trait, `Endpoint`, wire protocols, retry classification, SSE streaming, `llama-gate`, managed `llama-server` | Durable messages, permissions, filesystem execution |
| `builder-embedding` | Pinned local MiniLM ONNX model setup and CPU inference | Chat transport, retrieval policy, durable memory |
| `builder-tools` | Typed tool actions/schemas, `Workspace` path confinement & OCC edits, shell/`bwrap` sandbox, hooks, MCP, skills, Tree-sitter/LSP | Model calls, conversation policy, permission UI |
| `builder-remote-protocol` | Transport-neutral host/gateway messages and embedded web asset table | HTTP/WS routing, auth, app state |
| `builder-gateway` | Enrollment, reverse-proxy identity auth, host connection registry, bounded request relay | Agent orchestration, workspace access, model calls |
| `builder-app` | `Agent<P>`, `session::Session`, context budget & compaction, routing, memory, research, code index, scheduling, diagnostics | Terminal rendering, HTTP routing, opening `Store` |
| `builder` | Composition root (`main.rs`), CLI grammar (`cli.rs`), one-shot commands, terminal UI/input, Axum remote host + WS connector | Agent policy, durable state, wire protocols |

### Module map

```text
src/                        CLI & frontends (root `builder` package)
├── main.rs                 composition root
├── cli.rs                  clap grammar and global flags
├── commands/               one-shot CLI handlers (config, local, memory, schedules, service, trust, ...)
├── terminal/               interactive/ (session loop, commands, permissions), input/ (buffer, layout, menus), ui/ (markdown, renderer)
├── remote/                 Axum host API, auth, run execution, connection/ (resilient outbound WS client)
└── presentation/           shared formatters and single slash-command table (`command_table.rs`)

crates/builder-app/src/
├── agent/                  run loop, request assembly, allowance, compaction, routing/, subagents, instructions, mcp_bridge, completion
├── bootstrap/              shared startup stack, profile resolution, system prompt, image GC
├── session/                use-case service shared by terminal and remote host (`Session`, `Switch`, `OverridesMut`)
├── memory/                 extraction, hybrid retrieval, consolidation, idle KV-cache guard, shared ops
├── retrieval/              shared `EmbeddingRuntime` (fingerprints, deadlines, cache) + eval harness
├── code_index/             query fusion, watcher, background refresh
├── research/               evidence freshness, candidates, review/analysis, procedural recall
├── scheduling/             durable local daemon loop
└── diagnostics/            `doctor` checks and active endpoint conformance probes
```

### Key decoupling patterns

- **Ports and adapters:** Domain contexts declare narrow repository traits (`SessionRepository`, `JournalRepository`, `TurnRepository`, `FileCheckpointRepository`, `ExecutionRepository`, `UsageRepository`, `ImageRepository`, `MemoryRepository`, `ResearchRepository`, `CodeIndexRepository`, `ScheduleRepository`, `SessionLocks`, `Reopen`). `builder-store::Store` implements them all; frontends open `Store` and pass it in so `builder-app` has no non-test dependency on `builder-store`.
- **Static provider dispatch:** `Agent<P: Provider>` uses static dispatch without `async-trait`; nested subagents wrap the parent's provider through an object-safe `DynProvider` once to avoid unbounded monomorphization.
- **Narrow capabilities:** Code indexing accepts `Option<&EmbeddingRuntime>`, not the whole `MemoryRuntime`. Terminal input modules (`src/terminal/input/`) cannot import `builder-provider`, HTTP, or SQLite (enforced by `tests/architecture/main.rs`).

---

## Turn state machine

```mermaid
stateDiagram-v2
    [*] --> Ready
    Ready --> Pending: commit user message
    Pending --> Generating: send active checkpoint + recent messages
    Generating --> Generating: discard partial and retry
    Generating --> Pending: attempts exhausted or cancelled
    Generating --> Ready: commit complete assistant answer
    Generating --> ToolsPending: commit complete assistant tool calls
    ToolsPending --> ToolClaimed: persist execution claim
    ToolClaimed --> ToolRecorded: execute and atomically commit result + message
    ToolRecorded --> ToolsPending: more calls in batch
    ToolRecorded --> Pending: all results ready
    ToolClaimed --> NeedsInspection: mutating call interrupted without durable result
    ToolClaimed --> ToolRecorded: side-effect-free call interrupted; closed as retryable failure
    NeedsInspection --> Pending: record uncertainty and explicit continuation
```

Readiness is always derived from active committed messages—never from a second in-memory status that could drift across crashes. The `attempts` table is an audit log only, not authoritative turn state.

### Persistence invariants

1. Commit the user message before building any model request.
2. Build retry requests from committed state; never append partial output to retry input.
3. A successful provider return must be a complete, validated assistant message.
4. Commit the entire assistant tool-call batch before dispatching any tool.
5. Durably claim each call ID before execution; reject call ID reuse across active and archived history.
6. Store each tool result (with its typed `ToolOutcome`) and conversation message in one transaction.
7. Never automatically replay a claimed mutating tool without a durable result; halt for inspection.
8. Hold the session's OS advisory file lock for the agent's full lifetime.
9. Never silently drop conversation history to fit a context window.

> **Guarantee boundary:** No local journal can make arbitrary shell commands atomic with SQLite. Builder's guarantee is **no automatic replay of an ambiguous existing call**.

---

## Failure and recovery semantics

| Failure | Behavior |
| --- | --- |
| Disconnect mid-stream | Discard partial assembly; retry identical committed input |
| HTTP `408`, `429`, `500`, `502`, `503`, `504`, `529` | Exponential backoff + jitter (honoring `Retry-After`, capped at 5m) up to `max_attempts`, then `fallback` chain |
| HTTP `400`, `401`, `403`, other non-retryable | Stop immediately with sanitized error; keep turn pending (no failover) |
| Malformed tool JSON or empty/reasoning-only reply | Discard attempt; retry within `max_attempts` (reasoning-only retries quote the tail and disable thinking where supported) |
| `length` (`OutputLimit`) finish | Discard partial; retry once per response with up to 2x output allowance (capped at `65,536` and available context) |
| Invalid SSE framing or unsupported finish reason | Stop without committing or dispatching |
| Tool error or denial | Commit error/denial tool result for the model |
| Crash during side-effect-free tool | Close claim as retryable failure on resume/interrupt |
| Crash during mutating tool | Mark uncertain; halt recovery for user inspection |
| Context threshold reached | Run deterministic micro-compaction; if still over budget, summarize into atomic checkpoint while keeping originals |
| Uncompactable context | Preserve original history and stop with an actionable error |

---

## Ownership, cancellation, and panic safety

- **Cancellation:** Dropping a generation future drops its HTTP stream. `Ctrl+C` (or remote Pause) cancels the active future, closes unclaimed calls as cancelled, marks claimed mutating calls uncertain, and returns to a pending state. On Unix, shell tools own a process-group guard terminating non-detached descendants on completion, timeout, or cancellation.
- **RAII guards:** Session locks, checkout index locks, scheduler daemon locks, terminal raw-mode/bracketed-paste state, temporary candidate/worktree directories, and gateway pending-response registry slots are all drop-guarded.
- **Panic isolation:** Remote runs, subagents, and manual compaction workers execute inside `catch_unwind` so a single failure cannot take down the host process. Shared in-memory maps/registries recover from poisoned locks (`unwrap_or_else(PoisonError::into_inner)`) because critical sections replace whole values atomically.

---

## Subsystems

### Provider, wire protocols, and local server

`Endpoint` separates immutable `TransportConfig` (HTTP client, resolved auth headers, base URL, proxy, custom CA cert bytes) from request-scoped `SessionRuntimeConfig` (model, budgets, sampling, `extra_body`), avoiding client rebuilds on `/model` or `/set`. Redirects are disabled and error bodies are scrubbed.

Each protocol module in `builder-provider/src/protocol/` owns auth headers, request encoding, and buffered/streamed decoding over a shared SSE reader (`read_events`) and output validator (`reply::validate`):

- **`openai.rs`:** Chat Completions, `stream_options.include_usage`, `reasoning_content` (`current_turn`/`strip`/`send`), `<think>` extraction, trivial malformed tool JSON repair, and `llama.cpp` `/props` & `prompt_progress`.
- **`openai_responses.rs`:** Stateless Responses API (`store: false`, `prompt_cache_key`, `reasoning.encrypted_content` preserved in `ProviderState`).
- **`anthropic.rs`:** Messages API (`x-api-key`, rejects Pro/Max OAuth tokens), ephemeral cache breakpoints on system/tools/history, and signed `thinking` / `redacted_thinking` blocks in `ProviderState`.
- **`gemini.rs`:** `generateContent` / SSE streaming, Gemini schema subset reduction, random tool-call IDs when omitted, and Gemini 3 `thoughtSignature` replay in `ProviderState`.
- **`effort.rs`:** Single source of truth translating `reasoning_effort` / `reasoning_budget_tokens` and stripping API-rejected sampling parameters per model family.
- **`endpoint/gate.rs`:** `llama-gate` `/gate/status` & `/gate/switch` integration with a model-keyed invalidatable props cache.
- **`local_server/`:** Manages one shared `llama-server` per Builder home using a `0o600` state file, start lock, and per-session leases so an active session's model is never swapped out from under it.

`ProviderState { api, model, endpoint, data }` is stored on assistant messages and replayed only to the exact `(api, endpoint, model)` that created it.

### Storage, compaction, images, and usage

- **Two-database split:** `builder.sqlite3` (WAL, `synchronous=FULL`, `IMMEDIATE` transactions) is the authoritative journal for sessions, messages, checkpoints, tool claims, undo checkpoints, usage, images, memory, and schedules. Rebuildable code indexes live in per-checkout sidecar DBs (`code-index/<sha256(path)>.sqlite3`) with checkout-scoped advisory locks so indexing never blocks conversation writes.
- **Context sizing & calibration:** Effective window comes from `Profile::context_window` (server-reported limit within optional `context_tokens` ceiling; fallback `65,536`). Byte estimates calibrate per `(session, endpoint, model)` from reported `usage.prompt_tokens` with outlier guards (`0.25x..2x`, max `1/8` step decay).
- **Compaction:**
  1. *Micro-compaction* pins masked successful tool outputs older than 4 assistant rounds (`MaskWatermark`) to keep prompt-prefix KV caches stable while leaving SQLite lossless.
  2. *Checkpoint summarization* builds a new active row in `context_checkpoints` atomically after all fragments validate. It preserves system prompt, latest user turn, recent tool batches, denial/uncertainty constraints, up to 32 source-verified user instruction quotes, a 32-file read inventory, and a hash-verified read/edit working set. Original `messages` rows are never deleted.
- **Images:** Deduplicated by SHA-256 in `image_blobs` inside the session DB (inserted atomically with the referencing message). `ImageRef::attach` validates magic bytes, enforces size caps, and resizes oversized images before storage. `Store::expire_images` deletes unused blobs on startup and runs `incremental_vacuum`.
- **Usage ledger:** `agent::usage::Tally` records every model call (main loop, subagents, compaction, memory extraction, research analysis) into `model_costs` per `(session, model)`.

### Configuration layers, trust, and permissions

- **Config stack (`builder-config::layers`):** `Stack::open` + `Stack::resolve` compute the single effective profile and per-field provenance (`user profile → per-model entry → trusted project → session overrides → CLI flags`). All `config.toml` writes go through `Config::update` under an advisory lock with `ConfigBaseline` conflict detection; project and flag layers are never persisted.
- **Trust (`builder-config::trust::Gate`):** Reads the five gated workspace files (`.builder.toml`, `.builder/config.toml`, `.builder/config.local.toml`, `.builder/hooks.toml`, `.builder/mcp.json`) once per start via `O_NOFOLLOW` / `openat` on Unix (refusing symlinks and files > 1 MiB), verifies against `trusted_workspaces` SHA-256 pins, and feeds those exact bytes to config, hooks, and MCP loaders so TOCTOU races cannot load unreviewed bytes.
- **Tool admission (`agent/execution.rs`):** Every tool call passes one ordered pipeline: `deny_*` rules → plan mode / `read-only` → `PreToolUse` hooks → `ask_*` rules → session grants & `allow_*` → approval mode → execution → `PostToolUse` hooks. `builder-tools::command_words` parses POSIX shell commands for rule matching and unprefixable grant checks.
- **Extensions:** `Agent::equip` wires memory, utility target, `InstructionLoader` (`AGENTS.md`/`CLAUDE.md` + `.builder/rules/*.md`), and trust-gated `ExtensionRuntime` (MCP stdio pool + progressive `SKILL.md` registry). Scheduled runs always set `extensions: None`.

### Routing, parallel tools, and subagents

- **Session service & router:** `session::Session` owns profile/override/routing mutations identically for terminal and remote frontends. `MacroPhaseRouter` emits pure transition proposals; `Agent::apply_transition` validates, swaps models, and commits only on success.
- **Parallel tool batches:** Consecutive side-effect-free calls (`list_files`, `read_file`, `search`, `code_search`, `subagent`) execute concurrently up to `parallel_tools` (default `8`) while claiming and committing sequentially in call order.
- **Subagents:** Each `subagent` spawns a child `Agent` linked via `subagent_sessions` with its own `Store` handle (`Reopen`). `readonly` children receive only inspection schemas; `worktree` children run in a temporary git worktree and apply diffs in two phases (validate all + `PreToolUse` hooks, then atomic backup/write/undo-checkpoint per file). Context pressure ends a subagent with a forced tool-free report (or raw evidence fallback) instead of compacting.

### Memory, code index, research, and scheduling

Each bounded context keeps domain types in `builder-core`, SQLite persistence in `builder-store`, and runtime policy in `builder-app`:

- **Memory:** Revisioned CAS findings + FTS5 + local/remote vectors + deterministic consolidation (`docs/MEMORY.md`). Idle extraction runs post-answer behind a KV-cache/`llama-gate` guard.
- **Code index:** Tree-sitter chunking, exact symbol/reference graph, Git history priors, hybrid RRF fusion, live source-hash freshness verification (`docs/CODE_INDEX.md`).
- **Research runtime:** Derived view over committed `research` tool calls/results with source-manifest invalidation, warm `LspPool`, disposable candidates, and plan completion gate (`docs/RESEARCH_RUNTIME.md`).
- **Scheduling:** Single-process OS-locked daemon claiming due/manual jobs in `IMMEDIATE` transactions with coalesced missed ticks (`docs/SCHEDULING.md`).

### Remote host and gateway

- **Host (`src/remote/`):** Axum adapter exposing the same `Session`, `Agent`, `Store`, and session locks as the terminal. A 4-permit semaphore caps concurrent runs; each run executes on its own current-thread Tokio runtime with channel-backed approval callbacks. Host `--approval` is a non-escalatable ceiling (`403` on escalation attempts).
- **Web client (`remote/web/`):** Zero-build native ES modules (`js/app.js`, `js/core/*`, `js/areas/*`) embedded via `builder-remote-protocol::WEB_CLIENT` with strict `script-src 'self'` CSP and acyclic import enforcement.
- **Gateway & connector (`crates/builder-gateway`, `src/remote/connection/`):** Outbound WebSocket with dial/handshake/link deadlines, concurrent request relay (cap 32, 12s deadline, 128 KiB req / 8 MiB resp), reverse-proxy identity header + optional proxy secret / trusted CIDR enforcement, and systemd readiness/watchdog notifications.

---

## Extension rules

- **Add a wire protocol:** Add an `Api` variant (with `reserved_body_keys`) in `builder-core`, a `Protocol` variant + `effort.rs` branch + `protocol/<name>.rs` (`authorize`, `encode`, `parse`, `stream`) in `builder-provider`.
- **Add a tool:** Define typed action, JSON schema, risk level, and bounded executor in `builder-tools`; add admission/permission and recovery tests. Never move journal ownership into tools.
- **Add a frontend:** Consume `AgentEvent`, supply an approval callback, and use `session::Session` while preserving cancellation and session-lock ownership.
- **Add a database migration:** Add a transactional version step in `builder-store/src/migrations.rs` with a fixture upgrade test. Always reject schemas newer than the binary.
- **Add a sandbox backend:** Implement an execution backend in `builder-tools/src/security/` that fails closed when unavailable.
