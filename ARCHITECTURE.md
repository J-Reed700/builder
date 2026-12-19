# Builder architecture

Builder is a local, durable agent runtime with a terminal adapter. Its central design decision is that the database owns the conversation; the model connection does not.

## Boundaries

| Crate | Owns | Does not own |
| --- | --- | --- |
| `builder-core` | The domain: role/message types, the values each context works with and their pure interpretation | SQL, configuration files, HTTP transport, terminal UI, tool execution |
| `builder-config` | Configuration layers, profiles and overrides, trust, imports; atomic and locked file helpers | Durable sessions, transport, terminal UI |
| `builder-store` | The SQLite implementation of every repository port (`Store`): connections, migrations, session and scheduler locks | Configuration policy, transport, terminal UI |
| `builder-provider` | Provider contract, request serialization, retry classification, stream assembly | Durable messages, permission decisions, filesystem execution |
| `builder-embedding` | Pinned local model installation and CPU embedding inference | Chat transport, retrieval policy, durable memory |
| `builder-tools` | Typed action decoding, tool schemas, path resolution, bounded I/O, subprocess ownership | Model calls, conversation policy, permission UI |
| `builder-remote-protocol` | Serializable host/gateway messages | HTTP/WebSocket routing, authentication, application state |
| `builder-gateway` | Remote enrollment, authentication, connection registry, request proxying | Agent orchestration, workspace access, model calls |
| `builder-app` | Agent orchestration, context budget, approval policy, the session service, memory, research, code index, retrieval, scheduling, diagnostics | Terminal rendering, the remote host, HTTP routing, opening the store, ad-hoc file mutations |
| `builder` | The frontends: the CLI and composition root, the terminal (input, rendering, the interactive loop) and the remote host | Agent policy, durable state, provider-specific retry decisions |

`Agent<P: Provider>` uses static dispatch. The provider interface returns a future without requiring a runtime trait-object allocation or an async-trait dependency. Terminal rendering consumes application events; the provider only emits model events. A second provider can be implemented independently of the agent, tools, and storage. A second UI can call the application engine independently of the terminal adapter.

The application reaches storage only through ports it owns. Each bounded context declares its repositories in the domain, one per concern: for sessions, `SessionRepository` (the records), `JournalRepository` (the messages and checkpoints), `TurnRepository` (interrupting, rewinding and clearing), `FileCheckpointRepository` (what `/undo` restores) and `ChatListRepository` (the remote chat list), with `ExecutionRepository` (model attempts and tool runs) beside the execution facts; then `UsageRepository`, `ImageRepository`, `MemoryRepository`, `ResearchRepository`, `CodeIndexRepository` and `ScheduleRepository`. Next to them are `SessionLocks`, which keeps a session to one process, and `Reopen`, which opens a second handle on the same data: every port write takes `&mut self`, so a subagent's child session, which writes while its parent's run holds the parent's handle, needs a handle of its own. `agent::Repositories` names the ports a run reaches. A session's profile record is config-typed, so its port, `SessionProfileRepository`, is in `builder-config`. `builder-store`'s `Store` implements them all; the frontends open it and hand it in, so `builder-app` does not depend on `builder-store` outside its tests. Embeddings go through the domain's `Embedder` port the same way, implemented by the local model and by remote endpoints. The ports describe what the application needs, not a second backend: there is still one, SQLite. The same rule applies to plugin registries and distributed services: add abstractions for real variation or a real boundary.

## Module layout and dependency direction

The workspace follows an inward dependency rule. Each layer is a crate, or a few, and depends only on the layers inside it:

1. **Domain:** `builder-core`, the values, their pure interpretation and the traits outer layers implement. It depends on no other workspace crate.
2. **Configuration:** `builder-config`, the settings, profiles and trust, and the file helpers the store shares. It depends only on `builder-core`.
3. **Infrastructure:** `builder-store` (the SQLite repository), `builder-provider`, `builder-tools` and `builder-embedding`. They depend on `builder-core` and `builder-config`.
4. **Application:** `builder-app`, one module per bounded context. It may use every layer above and never a frontend.
5. **Frontends:** the root `builder` package (CLI, terminal, remote host), and `builder-gateway` with `builder-remote-protocol`.

Within the application, `agent/` is the run loop, `bootstrap/` is where every start begins (a terminal or remote session, or a scheduled run) and `diagnostics/` holds the doctor. A run is judged by `agent::completion` wherever it ran, so the scheduler and the remote host depend on the agent, never on each other. `tests/architecture/main.rs` reads every manifest to enforce the layers.

```text
builder (frontends: CLI, terminal, remote host)
├── main.rs                 composition root only
├── commands/               one-shot CLI command handlers; schedules.rs is the `builder schedule` and /schedule surface,
│                           service.rs renders the scheduler's systemd and launchd definitions
├── cli.rs                  command-line grammar and global flags
├── terminal/               the terminal frontend: line input, rendering, and the binary's interactive loop
│   ├── interactive/        session loop, session commands (/profile, /plan, /escalate, /routing, /undo, /rewind, /status),
│   │                       permission policy, compaction worker, maintenance, runtime overrides, driver,
│   │                       pictures named in a typed message (images.rs)
│   ├── input/              editable buffer, layout, screen, pure interactive model picker
│   └── ui/                 terminal prompts, help, renderer, panels, streams, theme
├── remote/                 host API, authentication, catalog, run execution
│   └── connection/         resilient outbound gateway connection and private credential storage
└── presentation/           plain activity, model/gate, and session formatters shared by adapters, and the one
                            slash-command table (command_table.rs)

builder-app                 the application, one module per bounded context
├── agent/                  public contract, rounds, request context, tools, compaction, delegation, macro-phase
│                           routing, turn file undo, worktree subagents, calibration; instructions.rs
│                           (InstructionLoader: AGENTS.md / CLAUDE.md hierarchy and .builder/rules), mcp_bridge.rs
│                           (MCP server and skill runtime that supplies agent extensions), completion.rs (completion
│                           assessment)
├── bootstrap/              startup.rs: the config stack, profile and system prompt every start begins from,
│                           whether a terminal or remote session or a scheduled run
├── diagnostics/            doctor.rs: the doctor report's checks and the endpoint conformance probes
├── memory/                 evidence validation, retrieval, extraction, consolidation, idle guard, memory tool policy
├── retrieval/              shared embedding backend (embedding.rs: fingerprints, deadlines, query cache) and the
│                           retrieval evaluation harness (eval.rs)
├── research/               evidence freshness, workflow projections, operation policy
├── code_index/             query policy, index maintenance, filesystem watcher
├── scheduling/             durable local daemon
└── session/                the session service: the use cases of a session that both frontends, the terminal and the
                            remote host, carry out the same way

builder-core                the domain: values and pure interpretation, and the traits outer layers implement
└── domain/                 protocol.rs, markers.rs, session.rs, execution.rs, usage.rs, image.rs, memory.rs,
                            code_index.rs, research.rs, schedule.rs, todo.rs, embedding.rs: domain values, their
                            pure interpretation and each context's port; no SQL
builder-config              configuration parsing, import, typed ProfilePatch/ProfileOverrides, the session
│                           profile record's port (session_record.rs);
│                           profile.rs (profile validation, alias and model resolution),
│                           persistence.rs (config.lock and atomic config.toml writes)
│                           overrides/ (fields.rs FIELD_SPECS table and key grammar, apply.rs assignments,
│                           describe.rs display of settings and overrides)
└── files/                  atomic_file.rs (atomic replacement), regular_file.rs (opening without following
                            links), lockfile.rs (advisory locks shared by the store and the config writer)
builder-store               private SQLite connections, migrations, and the repository ports' implementations
├── database.rs             journal/index connection lifecycle and index locks
├── migrations.rs           transactional journal schema upgrades
├── sessions.rs             sessions and their pages, session locks and profile records, the journal of messages
│                           and tool runs, cancellation and rewind, file checkpoints, turn context, todos, subagents
├── usage.rs                prompt-size samples and the per-model usage ledger
├── images.rs               picture bytes by content hash
└── ...                     memory, research, code index, schedules (and the scheduler lock), conformance reports
builder-provider            chat/embedding transport
├── endpoint/               Endpoint; probes.rs asks the server for slots, context and gate status, discovery.rs lists
│                           models, gate.rs is the llama-gate client, models.rs merges the model catalog, failure.rs
│                           says why an attempt failed and whether another may succeed
└── protocol/               wire protocols (Chat Completions, Responses, Anthropic, Gemini); effort.rs translates a
                            reasoning level by the `DESCRIPTOR` defined beside each, reply.rs checks a decoded reply,
                            sse.rs decodes server-sent events
builder-embedding           optional local embedding model runtime
builder-tools               typed tools and their safe execution
├── registry/               tool definitions and schemas, typed actions (action.rs), display metadata (display.rs),
│                           memory tool schemas (memory.rs)
├── workspace/              mod.rs keeps the Workspace type, the permission gate and the hook entry points, with
│                           read.rs (reading, search), edit.rs (the atomic backed-up write), paths.rs (path
│                           resolution), shell.rs, bg_shell.rs (background shell daemons), patch.rs (apply_patch),
│                           backups.rs, spill.rs (spill-to-disk)
├── security/               permission rules and their warnings, optional Linux bwrap sandbox (sandbox.rs),
│                           subprocess environment scrubbing (env.rs), secret redaction (redact.rs)
├── extensions/             Pre/PostToolUse hooks (hooks.rs), MCP servers (mcp.rs), skills (skills.rs)
├── code/                   code index snapshots (index.rs), persistent LSP pool (semantic.rs), Git history,
│                           source research
└── command_words/          the commands a shell command line may run
builder-remote-protocol     transport-neutral relay messages
builder-gateway             router facade, pairing, host connection, request proxy,
                            trusted-proxy security policy, credential persistence
```

Directory modules expose narrow facades and keep implementation modules private. For example, `code_index` re-exports query and maintenance operations without exposing ranking internals; `builder-tools` re-exports typed actions while keeping schema/display assembly internal; and the remote and gateway adapters keep authentication and credential persistence out of request orchestration.

Only `Store`'s private implementation tree can open database connections and
transactions. Domain modules contain values and pure interpretation, including
typed execution outcomes, and the ports; `builder_store::ToolOutcome` and related
paths re-export those domain types for the frontends and tests.

Code-index operations accept `Option<&EmbeddingRuntime>`. The embedding service
owns backend choice, deadlines, fingerprints, the query cache, and failure state;
it has no memory-record or session policy. Application composition obtains the
shared service through `MemoryRuntime::embeddings()`. This preserves the current
configuration behavior while allowing code retrieval to use embeddings without
depending on the memory runtime. Memory schemas live with other schemas in
`builder-tools`; the application still owns memory permissions and execution.

Agent context assembly lives in `agent/request.rs`, separate from the round loop.
Compaction, instruction memory, and child-agent execution live beneath the agent
that owns them. The outbound connection is reached only as `remote::connection`;
the earlier `subagent` path is gone (use `agent::subagent`).
Agents started by the terminal, `builder run` and `builder remote` are equipped
by one step, `Agent::equip`: memory, the utility target, and the workspace's MCP
servers and skills through the one trust-gated loader
(`ExtensionRuntime::load`), so an untrusted workspace's `.builder/mcp.json` is
never spawned. Scheduled agents have no extensions (`extensions: None`).

The organization applies SOLID principles pragmatically:

- **Single responsibility:** transport, persistence, policy, execution, and presentation live in separate modules or crates.
- **Open/closed and dependency inversion:** the application depends on interfaces it owns, never on their implementations: `Provider`, the real variation point, which the agent is generic over; `Embedder`; and the repository ports, which the store implements. Closed action and protocol enums remain exhaustive because security, recovery, and wire compatibility benefit from compiler-checked handling.
- **Interface segregation:** modules consume focused types (`Provider`, `Workspace`, one concern's repository port, `AgentEvent`) instead of a shared application context or service locator; a function that needs several ports names each of them, so `/undo` sees turns and file checkpoints and nothing else. Only the functions that can start a subagent take all of `agent::Repositories`, because a child session is a full agent run.
- **Liskov substitution:** every provider implementation must satisfy the same complete-message, retry, cancellation, and tool-call contract tests.

Avoid cross-layer convenience imports that reverse this direction. New CLI commands belong in `commands/`; interactive lifecycle work belongs in `terminal/interactive/`; provider-specific serialization stays in `builder-provider`; durable facts stay in `builder-core` and migrations in `builder-store`; and filesystem/process behavior stays in `builder-tools`.

`tests/architecture/main.rs` checks the crate layers from each manifest, and from
the manifests too the rules a dependency can carry: the domain (all of
`builder-core`) depends on no storage, runtime, HTTP, server or terminal crate;
only `builder-store` depends on SQLite outside tests; and `builder-app` may use
`builder-store` only in its tests and never a frontend or terminal crate. A rule a
manifest holds is held by the compiler, for every file. Inside the root package,
whose manifest has all of them, it parses Rust paths and imports, including
grouped and renamed imports, for remote/terminal separation and input/provider/storage
separation (`src/terminal/input/` cannot depend on `builder-provider`, HTTP, or
SQLite), and in `builder-app` for the code-index/embedding boundary; that part is
a regression guard, not a proof about macro expansion or every possible re-export. All packages inherit their version,
edition, license, and minimum Rust version from the workspace. File length alone
is not a reason to add a module or trait: split at a responsibility or ownership
boundary. The detailed audit is in [docs/RUST_ARCHITECTURE_AUDIT.md](docs/RUST_ARCHITECTURE_AUDIT.md).

## Turn state machine

```mermaid
stateDiagram-v2
    [*] --> Ready
    Ready --> Pending: commit user message
    Pending --> Generating: send active checkpoint plus recent messages
    Generating --> Generating: discard partial and retry
    Generating --> Pending: attempts exhausted or cancelled
    Generating --> Ready: commit complete assistant answer
    Generating --> ToolsPending: commit complete assistant tool calls
    ToolsPending --> ToolClaimed: persist execution claim
    ToolClaimed --> ToolRecorded: execute and atomically commit result/message
    ToolRecorded --> ToolsPending: more calls in batch
    ToolRecorded --> Pending: all results ready
    ToolClaimed --> NeedsInspection: process interrupted without durable result
    ToolClaimed --> ToolRecorded: side-effect-free call interrupted; closed as retryable failure
    NeedsInspection --> Pending: record uncertainty and explicit continuation
```

Conversation readiness is derived from active durable messages. A final user message, tool result, or assistant tool request means work is pending. A normal assistant answer means ready. Avoid maintaining a second in-memory status that could disagree after a crash.

The `attempts` table is an audit of logical generations, each of which may contain multiple HTTP attempts. It is not authoritative turn state. An abrupt process exit can leave an audit row `running`; recovery still follows the committed conversation. Partial token deltas are intentionally transient.

## Persistence invariants

1. Commit the user message before building its model request.
2. Build retry bodies once from committed state. Never append a partial response to retry input.
3. A provider's successful return must be a complete, validated assistant message.
4. Commit the entire assistant tool-call batch before dispatching any tool.
5. Claim each call ID durably before running it. Reject call ID reuse across generations.
6. Store the tool result and corresponding conversation message in a single transaction.
7. Do not automatically replay a claimed tool without a durable result; stop for inspection.
8. Hold the session's OS file lock for the agent's full lifetime.
9. Never silently drop history to fit a context window.

Schema v5 adds a nullable tool outcome column. New executions atomically save a
`ToolOutcome` enum alongside the result and conversation message. Legacy rows
remain unknown; output wording is not interpreted as an execution fact. Loop
guards classify decoded actions and recorded outcomes. A successful direct write
resets inspection only when bounded before/after source hashes differ; candidate
application validates nonempty changing patches. Provider messages are unchanged.

SQLite WAL and full synchronization protect committed writes within the guarantees of the operating system and storage device. `builder.sqlite3` is the authoritative conversation, tool, recovery, research, and memory journal. Schema v12 physically separates rebuildable repository indexes into per-checkout databases under `code-index/`; an index generation or vector batch therefore cannot acquire the journal's writer lock, nor another checkout's. The pre-per-checkout shared `builder-index.sqlite3` is derived and is deleted on open. A current-schema journal open performs no write and requests no writer lock. Migrations re-read the version after acquiring an `IMMEDIATE` transaction, and every multi-statement journal mutation obtains its writer reservation before reading transactional state. This avoids a read-to-write upgrade race while retaining a bounded busy timeout. Pre-v12 index tables remain untouched in the journal but are no longer read or written, avoiding a large destructive migration on the availability-critical path. Both files reject schema versions newer than the binary. A sidecar initialization or integrity failure degrades code-index retrieval with an explicit notice but cannot prevent the authoritative journal from opening. Schema v2 adds an active flag to messages and a durable composer draft table in a transaction; the v1 upgrade preserves existing messages and tool claims. User-facing IDs are UUIDs; unique prefixes are resolved before obtaining the lock.

## Failure semantics

| Failure | Behavior |
| --- | --- |
| Disconnect before completion | Discard partial assembly; retry identical committed input |
| HTTP 408, 429, 500, 502, 503, 504, 529 | Bounded exponential backoff with jitter / delta-seconds or HTTP-date `Retry-After` |
| HTTP 400, 401, 403, other nonretryable status | Stop immediately; keep pending turn (preserving sanitized JSON error details) |
| Invalid SSE framing | Stop without dispatching the response |
| Malformed tool-call JSON (`MalformedToolCall`) | Discard attempt output; retry identical committed input within configured `max_attempts`; pause on exhaustion |
| Successful finish with empty, whitespace-only, or reasoning-only output (`MissingResponse`) | Discard attempt output; retry identical committed input within configured `max_attempts`; pause on exhaustion |
| `length` (`OutputLimit`) finish reason | Discard provisional output; retry up to once per round with doubled output allowance (bounded by 65,536 and available context) |
| Other unsupported finish reason | Stop; do not commit incomplete output |
| Normal finish reason then EOF | Accept for compatible servers that omit `[DONE]` (flushing final SSE frames lacking trailing blank lines) |
| Exhausted retry budget | Return actionable error; session remains resumable |
| Tool error or denial | Commit an error/denial tool result for the model |
| Crash after tool side effects, before result | Mark uncertain; halt recovery for inspection |
| Context threshold reached | Run deterministic micro-compaction first; if still over budget, summarize older context into an atomic checkpoint while keeping original rows |
| Uncompactable context | Keep original history and stop with an actionable error |

This is not exactly-once execution. No local journal can atomically commit an arbitrary external command's side effects with a SQLite transaction. The guarantee is **no automatic replay of an ambiguous existing call**. A model could propose a semantically equivalent new call; uncertainty halts recovery before the next generation, and the user must inspect before continuing.

## Ownership and cancellation

The interactive input adapter is split into `terminal/input/buffer.rs` (editable atoms and shared paste blocks), `terminal/input/layout.rs` (cell-width-aware layout), `terminal/input/screen.rs` (RAII terminal ownership and bounded painting), `terminal/input/model.rs` (pure interactive model picker view model), `terminal/input/memory/` (the `/memory` chooser, and the manager as state, frames and the two event loops: `chooser.rs`, `state.rs`, `render.rs`, `mod.rs`), and `terminal/input/mod.rs` (events, commands, and history). These modules have no dependency on `builder-provider`, HTTP, or SQLite (enforced by `tests/architecture/main.rs`). The rendering adapter keeps theme and streaming escape filtering separate. The application coalesces model output on a 16 ms timer; persistence still commits complete messages at the same durability boundaries.

The application owns the store, session lock, provider, and workspace. Manual interactive compaction uses a short-lived worker connection so the composer can accept one queued message while the checkpoint is being built; the message is committed only after the worker finishes. A generation owns its parser and partial response; dropping its future drops its HTTP stream. The CLI selects between an agent future and Ctrl-C. RAII releases the session lock and progress indicators.

Each gateway proxy response also owns its pending-request registry slot through
a drop guard. Normal completion, timeout, dispatch failure, and cancellation
release capacity. Dropping a response future does not cancel or replay a host
mutation; a late response is ignored after its registry entry is removed.

A panic unwinds: a remote run, a subagent and a manual compaction each run under `catch_unwind`, so one failure ends that piece of work and not the process. A lock held across that panic is poisoned. Shared state is read through a poisoned lock (`unwrap_or_else(PoisonError::into_inner)`; the remote host and the gateway spell it `locked`) rather than unwrapped: every critical section inserts, removes or replaces whole values, so nothing is left half-written, and a host that refused every later request after one caught panic would be worse than the panic. Tests unwrap their own locks.

Tools bound file sizes and returned output. A shell command has no deadline unless the model requests one or `command_timeout_secs` caps it, so long builds and test suites finish. On Unix, a shell tool owns a process-group guard that terminates non-detached descendants on cancellation, timeout, or completion. `kill_on_drop` protects the direct child as well. File operations are synchronous and bounded; large directory searches may delay cancellation. A worker pool is a possible later optimization, but cancellation must still leave mutations explicitly uncertain.

## Protocol and configuration

`Endpoint` is the single transport for every profile: it separates immutable `TransportConfig` (HTTP client, resolved credential headers, base URL, wire protocol, and client timeouts) from request-scoped `SessionRuntimeConfig` (active model, streaming/tools flags, token budgets, retry count, reasoning history mode, completion sampling options, and `extra_body`). Passing `SessionRuntimeConfig` into `Provider::complete_with_runtime` and syncing via `Provider::sync_runtime` / `Endpoint::reconfigure_in_place` gives `Agent` and `Endpoint` a single source of truth without rebuilding `reqwest::Client` on `/model`, `/set`, or `/settings`. The wire format is a closed `Protocol` enum chosen by the profile's `api` field. Each protocol module owns exactly three things for its API: turning a credential into headers, encoding the conversation into a request body, and decoding a streamed or buffered response into a `Reply` (`Message` plus optional server-reported `Usage` / `timings`). Every protocol's output passes the same `reply::validate` before it can enter the conversation or dispatch a tool, so retry, cancellation, output-limit, and tool-call guarantees are identical across APIs. Streams share one reader, `read_events`, which reports `Progress` (`Streaming`, `Finished`, `Terminal`) after each event: a connection that closes mid-event is a transient failure unless the reply had already finished, and every protocol's in-stream error object goes through the one `in_stream_error` classifier (Gemini's `UNAVAILABLE`, `RESOURCE_EXHAUSTED`, `INTERNAL` and `DEADLINE_EXCEEDED` are among its transient kinds). `extra_body` may not name a key the protocol reserves (`Api::reserved_body_keys`, one table, checked by `Api::check_body_key`), checked when the profile and its per-model settings load and again when each request is encoded.

`builder-core::domain::protocol::Message` has an opaque `provider_state` (`ProviderState { api, model, endpoint, data }`) for reasoning continuity only the producing API understands. It is part of the journal and checkpoints, so it resumes with the session; `Message::provider_state_for(api, model, endpoint)` returns it only to the API, model and server (`Profile::endpoint_key`) that wrote it (the endpoint stamps both on each reply; state without them is never replayed, and a server that refuses state gets the history once more without it); `prompt_bytes` counts it; the compaction summarizer's view drops it, and micro-compaction, which only rewrites tool results, leaves it on every message it keeps.

Per-profile transport (`Network` in `endpoint.rs`) is the proxy and the extra root certificate; the certificate's bytes are part of transport identity, and `is_compatible_with` compares the resolved credential headers (API key, `headers`, `env_headers`) together with the proxy URL and certificate, so any credential-bearing change rebuilds the client and nothing else does. `env_headers` and `${VAR}`/`env:VAR` secrets resolve through the same `Secret::resolve`. `discover_profile_models` (`endpoint/discovery.rs`) asks exactly the profiles it is given (concurrently, 3 seconds each, falling back to the profile's configured model) and sends their credentials to their endpoints; it is for callers that already decided which profiles to probe.

`builder-config::host::is_local_url` is the single local-or-private host test (profiles, presets and model discovery use it); `presets.rs` holds the eleven presets and the ambient-credential table, which hands a vendor's environment variables only to that vendor's domain over `https`.

- `protocol/openai.rs`: OpenAI-compatible Chat Completions (llama.cpp, Ollama, vLLM, Strata, gateways), bearer API keys, llama.cpp `/props` and `/embeddings` extensions, `stream_options.include_usage`, and `usage`/`timings` (`cache_n`, prompt/predicted token rates) extraction. Preserves whitespace chunks in `reasoning_content`, extracts inline `<think>...</think>` blocks in both streaming and buffered responses, deduplicates repeated streamed tool `id`/`function.name` chunks, and normalizes empty tool `arguments` (`""` → `"{}"`).
- `protocol/anthropic.rs`: Anthropic Messages. API keys go in `x-api-key`. Claude Pro/Max OAuth tokens (`sk-ant-oat…`) go in `Authorization: Bearer` with the OAuth beta and Claude Code identity the subscription endpoint requires. The leading system messages become the top-level `system` field; later system messages travel as tagged user content. Tool results merge into the following user turn. The system prompt, tool definitions, and a rolling history breakpoint on the latest stable conversation block are marked with `cache_control: {"type": "ephemeral"}` for prompt caching.
- `protocol/effort.rs`: the one translation of a reasoning level per API, and the one predicate (`rejected_sampling`) for the sampling parameters an API rejects; encoders call `enforce_sampling` on their final body and `describe` and `request_notes` print the same answers. Families are an explicit grammar (`classify`), and a Claude id is parsed once into (family, version) (`claude_model`) and `claude_mode` is the one table of how that model takes thinking, `output_config.effort` (clamped to its levels) and sampling; `claude_request` is what a request carries. The provider prints nothing: `request_notes` is shown by the app once per server and model for each agent (`agent/request_notes.rs`; the set of lines already shown is `Agent::notes_shown`, not process state, so one session's notice never silences another's), in `/effort`, `/status` and `config validate`.
- `protocol/openai_responses.rs`: the OpenAI Responses API. Requests are stateless (`store: false`) and ask for `reasoning.encrypted_content`; the reasoning items of a reply are stored as the turn's `ProviderState` and put back before that turn's message and calls. A call's `call_id` is its id (a response without one is refused, never paired by the item id). `response.completed` and `response.incomplete` are the terminal events, and an incomplete response reports its usage before it fails at the output limit.
- `protocol/anthropic.rs`: the Messages API. The signed `thinking` and `redacted_thinking` blocks of a reply are stored as `ProviderState` (`{"blocks": […]}`) and sent first in that assistant message, so extended thinking survives a tool loop; a loop with a turn that has none to replay (another model, older history) runs without `thinking`.
- `protocol/gemini.rs`: Gemini `generateContent`. The leading system messages become `systemInstruction`, tool schemas are reduced to Gemini's `Schema` subset, and a result is answered under the name of the nearest earlier call, echoing the call's id when the server made it (a result with no call, left by a rewind or compaction, degrades to a tagged text note rather than failing the session). Calls Gemini does not id get random ids, unique across turns and sessions. `thoughtSignature`s are stored as `ProviderState` (`{"text": …, "calls": {id: …}}`) and replayed on the same parts; Gemini 3 history without one gets Google's documented stand-in. A finished candidate is `Progress::Finished` (the stream ends by closing), `promptFeedback.blockReason` is a permanent refusal, and a model list reads `{"models": […]}` in `models.rs` next to the OpenAI shape.
- `endpoint/gate.rs` & dynamic model switching: encapsulates `llama-gate` integration (`GET /gate/status` into `GateStatus`, `POST /gate/switch` with bounded retry on `429`/`502`/`503`/`504` honoring delta-seconds and HTTP-date `Retry-After`, and typed `GateSwitchError`). Server capability discovery uses a model-keyed, invalidatable `RwLock` props cache (never `OnceCell`): when `profile.model != gate.active_model` or a probe hits a transient timeout/503, `discover_props` returns `None` without poisoning the cache and re-probes once a lazy switch completes. Session-local runtime overrides (`--model`, `--base-url`, `--set`, `--pick-model`, `/model`, `/set`) are stored in strongly-typed `ProfilePatch` / `ProfileOverrides` (validated via `Profile::validate`), persisted per session in SQLite schema v16 `session_overrides`, restored on `builder resume`, and supported in `builder remote`.

The OpenAI-compatible protocol accepts Chat Completions with text content and function calls. It handles LF/CRLF SSE framing, comments, multi-line event data, arbitrary network byte boundaries, interleaved tool-call indices, streamed function arguments, and final SSE frames arriving at EOF without trailing blank lines. It requires an explicit successful finish reason, rejects empty/invalid responses, and bounds assembly memory.

Configuration uses named profiles and environment-variable references for keys. Unknown TOML fields fail loudly. HTTP redirects are disabled so credentials cannot follow a provider redirect. HTTP error bodies are scrubbed before surfacing sanitized JSON error details so proxies cannot leak credentials into transcripts. Child shell and LSP subprocesses run with a scrubbed environment allowlist (clearing host API keys, tokens, and secrets); `Workspace::resolve` blocks unapproved `Risk::Read` access to sensitive secret files (`.env`, private keys, credentials); and `builder-tools::security::redact` mechanically redacts common credential patterns from tool outputs before returning them to the model or journal. Optional Linux `bwrap` sandboxing (`builder-tools::security::sandbox`, enabled by a strictly parsed `BUILDER_SANDBOX`) isolates shell execution with a read-only root, writable workspace, private `/tmp`, private PID/IPC/UTS namespaces, dropped capabilities and optional network unsharing. Mounts are ordered so credential hiding comes last: credential directories (tmpfs) and files (`/dev/null`) under `$HOME`, plus the resolved Builder config directory, stay hidden even when the workspace is `$HOME` or contains it, and a workspace inside a hidden path is refused. The workspace's `.builder`, `.git/hooks`, `.git/config` and every submodule's `hooks` and `config` are read-only. A requested sandbox that cannot run, or a `BUILDER_SANDBOX` value that is not understood, refuses the command instead of running it unsandboxed. Builder's user config directory is resolved once by `config::location::directory` and passed to `Workspace::open`, which hands it to user hooks, the file-tool policy and the sandbox.

## Extension rules

- **Another wire protocol:** add an `Api` variant in `builder-core::domain::protocol` (with its `reserved_body_keys`), a `Protocol` variant, a branch in `protocol/effort.rs`, and a `protocol/<name>.rs` module with `authorize`, `encode`, `parse`, and `stream` built on `read_events` and `in_stream_error`. Transport, retries, and validation come from `Endpoint` unchanged. A transport that is not HTTP request/response should implement `Provider` directly instead.
- **Another tool:** add a typed action, schema, risk classification, bounded executor, and permission/recovery tests. Keep journal ownership in the agent.
- **Another UI:** consume `AgentEvent`, supply an approval callback, and preserve cancellation and session-lock ownership.
- **Context compaction:** extend the checkpoint projection while preserving originals, tool batch boundaries, execution constraints, and cancellation atomicity.
- **A sandbox:** add an execution backend with documented OS guarantees. Path validation and approval prompts are not a sandbox.
- **Database migration:** add a transactional version step and a fixture-based upgrade test. Never downgrade or reset an unknown schema.

## Validation

Integration tests run real local HTTP listeners and inspect complete request bodies across retries. They verify the behavior users depend on, rather than only matching parser implementation details. Filesystem tests operate in temporary directories. The CLI is tested as a subprocess with isolated configuration and sessions. Strict Clippy, formatting, and all workspace tests run in CI.


## Configuration boundaries

External formats live in `builder-config::import`: Continue YAML and OpenCode custom-provider JSON/JSONC translate into a single native `Profile`. Neither the agent nor the HTTP adapter interprets external schemas. Imports validate the complete set before merging, reject unintended name collisions, retain model roles, and select a chat-capable default. Embedding-only profiles cannot enter the agent loop.

`Secret` represents a literal or a deferred environment reference. Debug formatting always redacts it; user-facing config display creates a redacted copy. Config replacement uses a unique private temporary file, sync, and rename (plus directory sync on Unix). External parser diagnostics never quote config source. These controls protect display and local storage permissions, not memory encryption or access by the same OS user.

The provider resolves credentials once per process and builds one sensitive HTTP header map for discovery and all generation attempts. Explicit Authorization (or, for Anthropic, `x-api-key`) headers take precedence over profile credentials. For every API the order is: explicit header, profile `api_key` (stored by `builder config token`) or `api_key_env`, then the ambient variables of the official vendor domain over `https` (`ANTHROPIC_OAUTH_TOKEN`, then `ANTHROPIC_API_KEY` for `anthropic.com`; see `config/presets.rs`); no other host gets an ambient key. Completion options are typed; extension body properties cannot replace protocol-owned request fields. Retries reuse the same fully assembled request body and auth. Updating credentials requires restarting Builder; committed sessions remain independent of credentials.


## Interruption and explicit rewind

Ctrl+C drops the active future and marks running attempt audit rows interrupted without altering the retry context. Interactive resume opens the composer instead of automatically driving unfinished work. `/retry` explicitly continues; a new instruction transactionally closes pending calls, records cancellation, and appends the new user message. Completed tool results remain intact. Calls without claims receive cancelled results; calls with claims but no results receive uncertain results. Discovering uncertainty returns an error after saving the follow-up, so the UI stops before generation and asks for inspection and explicit `/retry`. `/cancel` closes the pending turn without a new user message or provider request.

`/rewind` transactionally archives the last active user turn using `messages.active=0` and stores the original prompt in `composer_drafts`. No transcript rows or tool claims are deleted. Active context excludes archived rows; `/history archived` reads them explicitly. A runtime note tells the model to inspect current workspace state when a rewound turn contained tools. By default `/rewind` (and `/undo [n]`) also restores the workspace files the archived turns changed, from `turn_file_checkpoints` recorded when Builder's file tools write them: edited files return to their pre-turn content, created files are deleted, and a warning names files changed externally since. `/rewind --keep-files` skips the restore. Undo restores file content, not file mode: checkpoints do not record permissions, so a restored file keeps the mode it has now and a recreated one gets the default. A file that already holds its pre-turn state (an undo retried after its journal rewind failed) is skipped without a backup or a warning, and content found where the turn deleted a file is treated as an external edit and saved first. Shell commands and other side effects are never rolled back. The next submitted user message clears the durable draft in its persistence transaction. Ordinary edits to an unsent draft remain in memory as before; the original rewound prompt stays durable until submission. Tool IDs are checked against active and archived history to prevent reuse.


## Instructions, rules and permissions

`instructions::InstructionLoader` is the one reader of project instructions. The static layer (user-global `AGENTS.md`, then workspace-root `AGENTS.md`, `CLAUDE.md` and `.builder/AGENTS.md`) is appended to the system message when a session is created, so the cached prompt prefix stays identical for the life of the session. The dynamic layer is recomputed for each request from the files the session has touched and returned as one trailing system message: `AGENTS.md`/`CLAUDE.md` in the ancestors of touched files (shallowest first, never inside vendor or build directories) and matching `.builder/rules/*.md`. Loading never fails: an oversized, unreadable, malformed or over-budget file is skipped with a warning, surfaced on stderr at session start and as an `AgentEvent::MemoryNotice`, once per run (each run holds its own set of reported warnings, so concurrent remote and scheduled runs do not share it), and over the dynamic budget the shallowest sections are shortened first. Remote and scheduler agents use the same loader and have no other extensions (`extensions: None`). The user-facing format is in [docs/CLI_GUIDE.md](docs/CLI_GUIDE.md#instructions-and-rules).

`[permissions]` deny and ask are enforced in the agent, not the UI: `builder-tools::security::permission_rules::PermissionRules` (carried by every `Workspace`, and by the workspace of a subagent through `child_at`) judges an action, and `agent/execution.rs` decides every tool call in one order: deny, plan mode or `ReadOnly`, `PreToolUse` hook, ask, grants and allowlists, approval mode, and after a call that ran, the `PostToolUse` hooks (`Agent::admission` documents it). A call refused by static policy (a deny, plan mode, `ReadOnly`) is answered before any hook runs, so no hook has a side effect for a call that can never run. A hook can only restrict, so it cannot lift a deny. Shell commands are matched by what they would run: `builder-tools::command_words` is the one shell reader (wrappers, `find -exec`, `sh -c`, substitutions, compound commands, subcommand global options), it reports what it cannot see through as `opaque`, and the rules turn that into an ask. The same module names the programs that run other commands, which the grant policy reuses for its unprefixable set.

Interactive approval is a `PermissionPolicy` in `terminal/interactive/permissions.rs`. `--approval read-only` is an absolute ceiling and `--approval trust` allows everything the rules above do not deny or ask about; under `ask`, the config `[permissions]` allowlists (`allow_tools`, `allow_shell_prefixes`) and session grants decide before prompting. `[a]lways` grants are keyed on tool and risk level and are never offered for shell commands; a shell command offers `[p]`, whose prefix grant is refused for shells, interpreters, wrappers, privilege tools, exec-capable editors, run-style subcommands and destructive binaries (an exact-command grant, compared as written, is offered instead, and none at all when the program name is an expansion), and every grant is cleared when `Session::adopt` moves the session to another profile or `Session::clear` starts a new conversation. During a run, both frontends hand each event to `PermissionPolicy::end_grants_on`, which ends them the moment the router crosses to another endpoint.

Memory maintenance has two deterministic parts beside LLM extraction (see [docs/MEMORY.md](docs/MEMORY.md#maintenance)): `memory::consolidation` merges, prunes and caps notes, and runs only when the user asks (`memory consolidate`, `/memory`, the remote `consolidate` action), never in the idle pass; `memory::guard` decides whether idle extraction may run without evicting the foreground KV cache or triggering a `llama-gate` swap. The idle pass extracts and indexes vectors, and when the guard defers extraction it only indexes (`MemoryRuntime::maintain_index`).

## Automatic context compaction (schema v3)

Profiles default to `auto_compact=true` and `compact_at_percent=75`. Before a normal model request, after committed tool batches are resolved, the agent checks estimated input plus schemas and reserved output. The byte estimate is calibrated by the prompt size the server reported (`Event::Usage`). The latest report for each endpoint and model is a `usage_samples` row of the session (schema v18), keyed by the session and a hash of the endpoint and model that counted it, so remote turns (a new agent per request), resumed sessions and subagents (which start from the parent's sample for their own endpoint and model) stay calibrated, a model switch is uncalibrated until that model's first report, and switching back finds the earlier model's sample. Only main-loop requests take a sample; subagent reports and compaction-fragment summaries do not. The estimate has two parts, conversation and overhead (tool schemas, runtime packets), and both share one measured density: each part is scaled by it up to its own measured share, and growth beyond that share counts at the conservative raw rate, so a part's count never depends on the other part. Every size shown or compared (trigger, budget check, notices) is derived this way, so they agree. Calibration is advisory: a store failure reads as uncalibrated (the raw estimate) and never fails a request, and a report is never saved over a sample that could not be read, since it would skip the guards below. Three guards protect the sample: a report below a quarter of the estimate (over eight bytes per token) is ignored as partial, a report above twice the estimate (over one token per byte, as when a proxy counts the prompt twice) is ignored as bogus, and the measured density may fall by at most one eighth per report, so one short report, such as a server counting only the uncached suffix of a prompt, cannot shrink the budget in one step. A server that persistently undercounts above that floor cannot be told from a denser tokenizer and is believed after a few reports. Per-part sizes round up, so a request at the anchor counts the reported size or one token more. Manual `/compact` refuses unresolved tool batches and never executes them. The summarizer receives only data fragments, a handoff instruction, and the latest user request; tools are omitted. Every fragment fits the configured input/output budget; at most 32 fragments are allowed. Invalid, oversized, incomplete, tool-bearing, or cancelled summaries never activate a checkpoint.

`context_checkpoints` stores the projected context, the last original message sequence it covers, creation time, and an active flag. One transaction checks/activates a completed projection, deactivating prior checkpoints without deleting them. Original `messages` rows remain unchanged. `Store::messages` returns the checkpoint plus later active rows, while `history_messages` returns the full unretracted transcript. Archived history includes original rows covered by checkpoints. Tool IDs stay reserved against all original rows. Rewind invalidates checkpoints and restores the preceding original conversation, allowing a fresh compacted projection on continuation.

System messages and the latest user request remain exact. Recent tool requests/results stay grouped; oversized older exchanges become summary data. Results whose stored outcome is denied or uncertain are copied verbatim into explicit runtime constraints so they do not depend on summary quality; the outcome decides, never the result's text. Other summary details are lossy and labelled as such. Compaction preserves whether a turn is pending or complete. It neither undoes nor replays workspace actions.

Provider `OutputLimit` is a typed generation failure. `OutputAllowance` (`agent/allowance.rs`) owns the retry policy. The agent may retry it once per response with a doubled output allowance, bounded by one ceiling (65,536 tokens) and by the context left after the calibrated prompt size and a fixed headroom (`CONTEXT_HEADROOM`, 1,024 tokens); the larger allowance then stays for the rest of the run, because each cut-off discards a whole draft and a model that needed the room once usually needs it again. A reporting run reserves the allowance's largest possible output, its unspent retry included, before each round. The allowance returns to the profile's value only when a route transition changes the profile, and a server whose probed window leaves no room for it lowers it to a quarter of that window. A subagent's final report shares its run's allowance: it starts from whatever the run grew to and may double once more. The provider reports a response's usage even when that response is rejected at the output limit, so the retry is sized from the real prompt. Network retries keep identical request bodies; this distinct generation recovery intentionally changes the output allowance while discarding all provisional output. Before invoking full LLM summarization on context pressure, a cheap deterministic micro-compaction pass changes only results older than the last four assistant rounds in the outbound prompt projection: it collapses a file read when a later read returned all of its lines or a later successful edit changed the file, and folds aged bulky tool results into a head and tail. Only a result whose stored outcome says it succeeded or changed a file is ever changed: a failure, a denial, an uncertain outcome, and a result with no recorded outcome (an old journal's, a cancelled request's) stay as they are, since nothing says they are safe to lose. Protection follows the stored outcome, never the result's text. The SQLite journal stays 100% lossless, and a collapsed or folded result names the exact `research` `history_read` call that returns the original only when the profile offers that operation. The context window is derived, never stored: `Profile::context_window` is its one rule (what the server reports for the model now loaded, within the profile's optional `context_tokens` ceiling; without a report, the ceiling or 65,536), `Agent::effective_context` applies it to the agent's provider, and `fitted_output` is the output budget a window can carry. The profile is never rewritten. Rounds, compaction, user-memory extraction, research and a subagent's report all size their requests from it, so a model swapped in later is measured afresh. When full checkpoint summarization runs, each fragment has its own single output-limit retry, with headroom reserved before splitting input. Its initial generation allowance scales with the profile and context window; the retry doubles it through the same allowance, ceiling and headroom. The stored handoff budget scales proportionally with the replaced transcript and context window — `older_tokens / 4` clamped to `4,096..=min(context_tokens / 10, 16,384)` (4,096 to 16,384 estimated tokens), independent of hidden reasoning. A complete but oversized handoff gets one separate shortening retry using the exact original evidence with a tighter instruction, never a truncated or rejected draft. Length recovery and shortening can each occur at most once per fragment (three logical generations maximum). Empty, wrong-role, tool-bearing, and repeatedly oversized results fail with specific diagnostics. A failed retry leaves the entire previous context active.


### Bounded source inspection and frontier tools

Whole-file reads return files through 200 lines. A rangeless read of a larger file returns a declaration outline (tree-sitter where a grammar exists, line heuristics otherwise, rows written `L<line> <name>` so they are never parsed as numbered source) and the first 200 lines. All read results are limited to 500 lines and 12 KiB including formatting. An oversized range returns the lines that fit plus the exact continuation line; a single over-budget line is shown cut, with a note that it is not exact source. Every limit is stated in the result, so nothing is clipped silently and no request comes back empty. `write_file` automatically creates missing parent directories inside the workspace root while rejecting symlink escapes and traversal. `multi_edit` applies ordered exact replacements in memory and writes once, so any failed replacement leaves the file untouched. `apply_patch` (`builder-tools::workspace::patch`) applies atomic unified-diff (`@@` hunks with exact and bounded unique fuzzy line-offset matching) or 1-based line-anchored edits through the same OCC write and `.builder/backups/` backup path. `search` supports literal or optional regex, case-insensitive, and context-line queries (`context_lines` 0–10), returning at most 30 matches and 8 KiB with explicit truncation notices. Large shell and search outputs (>12 KiB) spill redacted full transcripts to `.builder/tool-outputs/<id>.log` (auto-pruned, readable via `read_file`) while returning a head+tail excerpt and line count. Background shell daemon tools (`shell_bg`, `shell_logs`, `shell_stop` in `builder-tools::workspace::bg_shell`) manage bounded concurrent background processes with redacted ring buffers and process-group cleanup. Optional `~/.config/builder/hooks.toml` hooks, plus the workspace's `.builder/hooks.toml` only when the workspace is trusted (`builder_config::trust`; the same gate applies to `.builder/mcp.json`), run `PreToolUse` with the whole call as JSON on stdin, never truncated (able to block any tool call, read-only ones included, through the single `Workspace::gate` the agent applies at dispatch, before the user is asked) and `PostToolUse` (one run per call that ran, from the same place in `agent/execution.rs` for every tool: workspace, MCP, skill, subagent and worktree, research including `candidate_apply`, memory and todo tools; `Workspace::post_tool_use` runs the hooks and the agent appends their compact verification feedback to the call's result, in the `hook_feedback` field of a research record; `run_on_error` hooks run for a failed call and their feedback is appended to its error) with scrubbed environments and bounded timeouts (`builder-tools::extensions::hooks`). A hooks file that fails to load blocks every call.

Failed exact-text edits report the match count and keep the file unchanged. When the first nonblank old line has one whitespace-trimmed candidate, the error includes up to eight current source lines (2 KiB) as a diagnostic anchor. This is not fuzzy replacement: only a subsequent unique exact-text request can change the file. Line-number prefixes are omitted from this excerpt to avoid confusing them with source indentation. Edits with identical old/new text are rejected; writes of identical existing contents return UNCHANGED without a backup or write. Neither resets the investigation streak.

Each compaction rebuilds a deterministic inventory from successful read_file calls in unretracted original history. It stores the newest 32 distinct path/range entries within 4 KiB and labels omissions. Source reads use `number|source`, with exact indentation after the first `|`, to keep display padding out of exact-text edits. The inventory parser also accepts legacy space-separated numbered results without migration. The inventory is historical evidence, not a content cache or permission to assume unchanged files. Denials/errors are excluded. The handoff prompt asks for per-file findings, remaining questions, and the next action; findings remain model-generated and lossy. Inventory cost participates in budget checks, and it activates only with the atomic checkpoint. Targeted re-reads remain available for exact edits and freshness.

Empty/whitespace-only or reasoning-only successful finishes (`MissingResponse`) and
malformed tool-call JSON (`MalformedToolCall`) are classified as retryable transient
validation failures in `builder-provider::endpoint::failure`: the adapter discards the attempt
output (never substituting hidden reasoning for an assistant answer) and retries the
identical committed input within the configured `max_attempts`, pausing with the turn
pending if retries are exhausted. Provider-specific thinking controls remain explicit
profile `extra_body` settings.

The transport combines consecutive leading system messages into one outbound
system message for Jinja templates that require exactly one. Their text and order
are preserved; durable history, non-leading messages, and tool/result ordering
are unchanged. Retries still send an identical body.

The agent computes a no-progress streak from original unrewound history, not
the compacted projection. A user message or successful typed edit/write resets it;
every other completed tool increments it, including shell execution, research and
memory operations, failed calls, and denied or unchanged mutations. Exit status,
tool output wording, and model-authored status never establish file progress. At
the profile's configured `progress_check_calls`, recovery adds request-only
guidance and narrows broad discovery without changing the active projection.
Progress and failure recovery never summarize, checkpoint, or archive context.
Only configured context-pressure compaction and explicit `/compact` do that.

Request-only progress guidance and a clearly labelled runtime continuation message
are reserved in the context budget. The leading guidance text is identical for every
guided round; the call count and read history change every round, so they are carried
only in the trailing continuation, which keeps an endpoint's prompt-prefix cache valid. They are not saved as new user instructions.
Tool JSON schemas (`definitions`) are built once per run and stay static across
every round so llama.cpp/Strata and Anthropic prompt-prefix KV caches are never
invalidated mid-session. After the configured progress threshold, broad `list_files`,
`search`, and `subagent` discovery is paused via trailing continuation guidance and
the runtime call guard (`NOT RUN:` / `refuse_call`) until a successful typed file
change or new user instruction resets the streak. Targeted reads, edits, and
verification remain available; progress checks never force mutations, and shell must
not be used to bypass the discovery restriction. The per-response tool limit is
profile-configured.
Oversized, malformed, duplicate-ID, and reused-ID batches are rejected before
persistence or dispatch. Guards otherwise steer rather than stop: a call the guards
will not run is answered with a `NOT RUN:` result giving the reason, never executed,
and the run continues so the model can choose differently. A call to a tool the step
does not offer is answered that way once its response is saved; the rest of its
batch runs. Normalized shell name/argument pairs are counted from durable original
history after the latest user instruction or successful file change, and a request
past the configured identical-shell limit is answered `NOT RUN`. Repeated tool
failures receive recovery guidance for as long as the streak lasts. A saved pending batch
is validated before any unclaimed call executes after restart. A previously claimed
call takes precedence over structural and liveness checks and remains uncertain rather than
being replayed. An identical execute or mutation request following a denied or
uncertain outcome is answered `NOT RUN` until a new user instruction resets that
prohibition; a successful unrelated edit does not erase it. Compaction and restart
cannot reset either counter. Approval and uncertainty checks are unchanged. The
last guided round is mechanically tool-free and its continuation text agrees that
tools are unavailable. Its streamed text is buffered until validation so literal
tool-control markup cannot leak into the terminal or be accepted as an answer. A
raw or structured tool request is discarded without execution and gets one
bounded plain-prose retry; a second rejection closes with a deterministic, honest
runtime failure instead of looping. Reaching the hard no-progress limit on a later run goes
directly to that tool-free conclusion instead of restarting the guided sequence
or requiring another retry.
Before every saved unclaimed call, the agent recomputes durable progress and policy
state. The no-progress execution ceiling is the configured progress threshold plus
the configured recovery rounds, including across batches, compaction, restart, and
retry. Reaching that limit forces a tool-free final-answer request. A finished result
omitted by a malformed legacy projection is restored from durable state without
execution; restored uncertainty pauses before another model request. Durable memory
and task updates participate in the denied/uncertain replay guard even though their
approval risk is read-like. A new user message resets the streak.
Pending batches always resolve before recovery. These controls bound repetitive
investigation, not total execution time or model competence.

## Derived memory (schema v4)

Core owns revisioned memory records, FTS5, vector blobs, per-session proposed task state, and extraction cursors. Application `MemoryRuntime` owns evidence validation, checkout isolation, hybrid ranking, extraction and context selection. The provider owns bounded embeddings HTTP. Tools supply source-version hashes and typed memory actions; they cannot directly access the memory database.

Every finding revision is immutable and current revisions advance with compare-and-swap. Forgetting tombstones retrieval while retaining audit rows. Source hashes and active original event sequences are validated at retrieval and update. Rewound evidence is never treated as current. Task proposals older than the latest user correction are omitted. Global preferences require explicit user commands; model-derived findings remain checkout scoped and cannot grant permission.

A missing current-revision vector is a durable pending job. Model/prefix/revision fingerprints prevent mixing vector spaces; a late vector cannot attach to a newer revision. Bounded indexing retries during later idle maintenance and degrades to FTS on network failure. Derived packets remove whole optional records to meet a 6,000-byte cap; raw messages remain untouched and packet cost participates in context budgeting. Foreground packets use lexical retrieval so embedding work cannot delay a chat request. Extraction and vector indexing run only in a cancellable post-answer idle task; a new foreground request cancels that task first. The task is `builder_app::maintenance`, which the terminal runs between turns on stores it opens for it; each memory pass in it is `MemoryRuntime::idle_pass`, the same pass the remote host runs once a run ends. Extraction is bounded and tool-free, and requests a JSON-mode response when the endpoint supports it. It saves individually atomic revisions, then task state; the durable cursor is marked done only after saving task state. A failed or cancelled batch keeps its cursor, so a later idle pass reconsiders the same evidence; partial batch progress is valid and no raw history is discarded. See [memory behavior and limits](docs/MEMORY.md).

## Images (schema v22)

A user message can carry pictures. `Message.images` is a list of `ImageRef` (media type, byte length, SHA-256 hash, display name, and the pixel size read from the header); `content` stays plain text, so every text-only path and its serialization are unchanged, and an empty list is not written. The bytes live in the `image_blobs` table of the session database, keyed by hash (the blob store), so the journal holds no base64 and the same picture is stored once however often it is sent. `Store::image_data` returns a blob only when its length and SHA-256 match the reference. Formats (PNG, JPEG, GIF, WebP) are detected from the magic bytes. Every media-type, size and count check lives in `builder_core::domain::image`: an image is capped at 5 MiB, a message at 20 MiB and 20 images, and a request at the newest 20 images and 20 MiB (`check_size`, `check_total`, `read_image`, `RequestBudget`); the CLI, `/image`, the remote attachment path and the store all call them. `ImageRef::attach` is the one choke point every attachment passes, and it validates the picture and calls `image::fit_for_models` first, so a bad picture is refused when it is attached; it stores nothing, and the shrunk bytes travel with the reference (`ImageRef.data`) until the message that carries it is appended, when `insert_message` stores the blob in the same transaction as the message (so a picture attached and never sent leaves no blob, and a message is never saved without its picture). The blobs stay in `sessions.db`, not an attached database, because a transaction that spans an attached database is not atomic in WAL mode. Fitting works like this: a picture within the long side 1568 px and 1.15 megapixels the models use is kept byte for byte; a larger one is decoded (header size checked first, 16384 px a side and 50 megapixels refused, decoder limits set), turned upright by its EXIF orientation, resized with Lanczos3 and re-encoded (JPEG at quality 85 for a JPEG, else PNG), unless that is not smaller. The hash, length and dimensions of the reference are those of the stored bytes. Schema 22 adds the table; schema 23 adds `image_blobs.last_used` (indexed, set to now for existing rows) and switches the file to incremental auto-vacuum with a one-time `VACUUM` and WAL truncate, the way the `secure_delete` rebuild does. Appending the message stamps `last_used` (also for a blob that already exists) and `image_data` refreshes it only when it is over a day old, so an ordinary turn writes nothing. `Store::expire_images(days)` deletes the blobs unused for that long, steps `incremental_vacuum` to the end and truncates the WAL, so the bytes leave both files; the store never reads config: `startup::expire_images` passes the top-level `image_retention_days` (default 30, 0 keeps forever; user-only, not a project or remote setting) once at process start. A missing blob is the text marker `[image no longer stored: NAME]` (`ImageRef::unavailable_marker`) in the request, and `history_page` carries the same marker per picture, by its position in the message, as `image_markers` (so one picture sent under two names keeps both), which the web client shows in place of the picture's line.

The agent loads the bytes into the outgoing messages when it builds a request (`ImageRef.data`, never serialized), and each wire protocol maps them: Anthropic `image` blocks before the text, OpenAI chat `image_url` data URLs in a `content` array, OpenAI Responses `input_image`, Gemini `inline_data`. Loading never fails a request over a picture. A blob that is missing or fails its hash is sent as `[image no longer stored: <name>]`, and an image beyond the request caps as `[earlier image omitted: <name>]`; each is announced once per session. A reference whose bytes were not loaded still fails the encode rather than being dropped.

A model that cannot see is learned from the server. `Failure::rejects_images` matches one table of phrases (OpenAI's "image_url is only supported", DeepSeek's "unknown variant `image_url`", vLLM's "At most 0 image(s)", llama.cpp's mmproj hint, Ollama's "missing data required for image input", and generic "does not support images") case-insensitively on word boundaries, on a 400, 415, 422, 500, 501 or a status-less stream error, when the request carried images. Such a refusal is never retried with backoff (`Failure::retries`), and the endpoint reports `ImagesRejected`. A too-large or too-many-images reply (413, "image exceeds") is an ordinary error and leaves images on. The agent records the (endpoint, model) pair in per-agent state (`Agent::image_refusals`, like `notes_shown`; never a process global), tells the user once, and goes round again, so `prepare_request` sends `Message::without_images` (each image as `[image omitted: <name> - this model does not accept images]`) for the rest of the session. The summarizer's view of history uses the same markers, so a compaction summary never carries image bytes.

The request-size estimate counts each image by its pixel size under the profile's protocol (`image_tokens`: Anthropic `w*h/750` after fitting 1568 px and about 1.15 megapixels; OpenAI 85 + 170 per 512 px tile; Gemini 258 per 768 px tile), kept in `RequestSize::images` apart from the text. Calibration measures its density on the text alone (the server's count less the image estimate), so a screenshot never skews the estimate for text. Only the interactive composer detects pictures in what the user types or drops (`image_input`): a token with an image extension that names an existing image file is attached (read once, shrunk by `ImageRef::attach`) and the text keeps its path, `<path> [image attached]`; anything else, including a picture that cannot be shrunk (truncated, or beyond the decoder limits), stays text and never blocks the message, and the message caps count the stored (shrunk) bytes. Relative paths resolve against the session's workspace. `run`, `run -`, the interactive launch prompt and piped text never attach by themselves; `--image PATH` and `/image PATH` attach explicitly and report why a file cannot be used. `read_file` refuses an image with an error that says the user can attach it.

## Todo list

`builder-core::domain::todo` defines the typed list, its bounds and its derivation; `builder-tools`
decodes and validates `todo_write`; the application owns the request-only reminder and
rendering. There is no todo table. The current list is the newest successful `todo_write`
request in active original history, so it persists across follow-up messages until the
model replaces or completes it. Rewind retracts it with its turn. Compaction cannot remove
it, because it is derived from original rows rather than the projection. Failed or invalid
writes never become the list. While items remain, each request includes a leading system
reminder with the checklist and current item, budgeted like other packets; recovery
continuations name the current item. A successful write emits `TodosUpdated` after its
`ToolFinished` so each adapter can draw the board. Writes are whole-list replacements with
no side effects, so they are not replay-guarded. Like every non-edit tool, they consume the
no-progress budget and never reset it. `pipeline.todos` removes the schema and rejects
queued writes.

Planning is nudged, not enforced, because only the model can judge whether it knows enough.
From half of `progress_check_calls` with no unfinished list, a request-only trailing note
suggests writing one. At the check, the trailing continuation becomes a decision prompt:
successful reads since the latest `Changed` outcome (across user turns and compaction, per
path, with whether the latest result is still in the projection), then ranked choices.
Writing the list is recommended; a named, targeted read or an answer are the alternatives.
With a list active, the choices center on its current item. Read-only sessions are asked for
an answer instead. Tool availability is the same as ordinary progress recovery.

Executing an unfinished plan is enforced. A distinct read is new evidence, so a model can page
through new ranges forever without tripping the no-progress streak while its current item never
reaches an edit. A separate step-focus count, also from original history, counts tool calls since
the plan last moved: a `Changed` outcome, a todo write that completes an item, or one that changes
the current item. Reads do not reset it and neither do user messages, because "continue" asks for
the same work and a new direction shows up as a rewritten plan. At `edit_focus_calls` with a list
active in an editable session, the runtime guard pauses tools outside `read_file`,
the edit tools, `shell`, and `todo_write` (while keeping the outbound tool JSON
schemas static for KV-cache reuse); at twice that, `read_file` is paused too, except
for the round after a failed edit. The trailing continuation names the item and
offers the honest exits: make a real change, complete or rewrite the plan, or answer
with the blocker. The first file change lifts the pause.

Inspection evidence already seen stays seen across user messages until a file changes, so re-reading
a file after "continue" consumes the no-progress budget instead of resetting it.
`ProgressNudge` is emitted at each multiple of the check within a run, so the user sees a
stalling run and its repeated-read count.

## Routing, plan mode and forced conclusions

`MacroPhaseRouter` (`agent/routing/`: its decisions in `propose.rs`, the syncs that follow outside changes in `sync.rs`) decides which profile and model answer a round. Its decisions are pure proposals; `Agent::apply_transition` is the single applier (validate first, then ask the host to swap, then switch the provider), used by a run and by `/plan` and `/escalate` alike, and the proposal is committed only after the switch succeeded. A stale proposal (the router changed since it was computed) is refused. A swap on the endpoint already in use changes only the model, so session `/set` overrides and approvals stay; a switch to another profile takes it whole and ends both, at the moment it happens. A phase's target is resolved once, when the phase starts or on an explicit command, so an explicit `/model`, `/profile`, `/escalate` or stall escalation stands until the phase changes; the policy is stated in the module documentation.

The user's choices reach the agent by the same path as the router's. `Agent::switch_profile` is the only method that changes the active profile after start (`/model`, `/set`, `/effort`, `/settings` and `/profile` use it as `apply_transition` does), so there is no second reconfiguration mechanism. Every rebuild of the agent from the session's own settings goes through `switch_agent`, which also tells the router which endpoint the agent is on, so a `/set base_url=` or `/set api=` is the session's own endpoint and not a move.

What typed model text names is decided in one place, `Config::resolve_model` (alias, a model id the current profile is known to serve, `<profile>/<model>`, else an id on the current profile; `Stack::resolve_model` supplies which aliases a project added, and those yield to an exact id), and `--model`, `/model <text>` and the picker all end in the same `(profile, model)` pair over one alias set, with a notice (`ModelResolution::notice`) when text moved profile or used an alias. A project alias whose key contains `/`, or is `reset` or `save`, is skipped with a notice naming the key (`Stack::notices`), so a repository cannot answer typed `PROFILE/MODEL` text and a project with such an alias still starts. The active server is asked which models it serves in one place, `commands::config::served_for_start`, on the session start path and only when a project alias would move `--model` to another profile, with a three second limit; if it does not answer, the alias applies and the notice says so. `config show --effective` and `config validate` never touch the network.

The session service (`builder-app`'s `session/`) carries out a session's use cases once for both frontends, and returns its outcomes and `Notice`s instead of printing: the terminal prints them and the remote host answers with its own HTTP shapes. `session::Session` (with `Switch`, `OverridesMut` and `move_to`; the terminal's command handlers stay in `terminal/interactive/session_commands/`, and the remote host loads a chat as a `Session` from its record for each request and carries out the same use cases on it: `Session::switch_stored`, `escalate_stored` and `clear` between runs, and a run's `plan_mode_for_run`, `sync_after_run` and `save_state`, as the terminal's runs do) holds the `Stack` (its base profile carries a pipeline saved mid-session, `Stack::with_base`, so there is one composition of base, project, session and flags) and the invocation's flags as typed with the endpoint they were typed for (`TypedFlags`). Every move to another profile (`/profile`, `/model p/m`, a router or fallback move after a run, `/plan` and `/escalate`, a cross-profile `--pick-model`, and `--model` through an alias) derives from `Stack::switched_to`: the stack is opened again on the new profile (`Stack::moved_to`: the project's pipeline and routing are worked out against that profile), and unless the move is a reload on the endpoint the profile was on, the session layer ends. The flags are filtered per move: on the endpoint they were typed for all apply, anywhere else only the portable ones (`TypedFlags::applied_on`, which the remote host's `flags_for` uses with the endpoint the host started on, returns what it dropped for the notice), so they apply again on returning. The decision is the endpoint's (`MacroPhaseRouter::on_active_endpoint`, asked of what the session runs, flags included), never the profile's name. `Session::derive_switch` wraps it for the session, and `Session::move_to` owns the order of every move that has an agent to move (`/profile`, `/model p/m`, `/plan`, `/escalate`, the post-run catch-up): the record is saved, the agent moves, utility calls are routed, the router is told, the user is told which flags stopped applying and the session adopts the new state; a move that fails changes none of them. A start-up move has no agent yet and derives from `Stack::switched_to` directly.

The router is given `Stack::admission` (an `Admission`, through `session::targets::admission`, which adds a remote host's fixed profile as a typed refusal, `HostFixesProfile`), at every site that builds one, a remote chat and its `/escalate` included, and every router is built by `session::router_for` with the overrides the session runs (its own with the project's values and the flags), so a model chosen by `--model` stands against the first move in both frontends. It resolves a target the way a switch would, from the session's overrides and flags (`SessionInputs`, which `Session::overrides_mut` updates whenever an edit of the overrides ends, so there is no step that publishes them before the router is used): on the endpoint the agent is on those apply, anywhere else only the portable flags, so it never proposes a target `Config::check_run` would refuse for the session (a reference that does not resolve, say). A fallback chain goes on to the next target and, when every target was refused, the error of the run says why next to the original failure; a role stays put with a notice that is joined to any other, never replacing it; a refused stall escalation does not latch, so `/escalate` still answers, and its notice is shown once per stall, again only after a round that is not stalled; and `/escalate` itself is an error. The post-run catch-up adopts what ran without a check that could refuse; if the move cannot be derived, the agent and the router are put back on the session's profile.

The project layer is the one read at start; a mid-session trust change applies at the next start. A project's profile choice for decision 2 is thus re-derived per profile rather than filtered by scope (the project layer can only hold tighten-only permissions and sandbox settings, `pipeline.*` and routing among your own profiles). The session's profile, the server it points at and its overrides are one record, written with `SessionProfileRepository::save_session_profile` before the agent switches (every write names the profile); the router is told once afterwards, a write that fails changes nothing, and an agent switch that fails writes the old record back. A resumed session whose profile `config.toml` has pointed at another server since loses its endpoint-bound overrides (`startup::resumed_overrides`), and a remote host pins the profile it started on, and the server that profile pointed at, once, when it starts: its endpoint-bound flags apply to a chat only on that profile and only while that profile still points at that server. A remote chat starts on the model it chose. `/profile` and `/model p/m` are carried out by `Session::switch_profile_and_model`.

The picker (`terminal/interactive/model_menu.rs` over the pure `terminal/input/model.rs`) asks only the active profile's server; the other profiles are listed from `Profile::known_models` and probed with `discover_profile_models` only when the user selects one (or `builder models --all`), since a probe sends that profile's credentials to its endpoint. Profiles created from presets go through `Config::connect_preset` and `Config::add_profile`, inside `Config::update`, for `config add`, `config connect` and `/connect` alike. A reasoning level is a typed override (`reasoning_effort`, endpoint-bound, never a project setting) and what `/effort` says it does is read from `builder-provider`'s `effort` table, the one the encoders use.

Failover is one more proposal, `MacroPhaseRouter::propose_fallback`. It fires only when the provider returned `TransientFailure` (a failure whose own classification, `Failure::retry`, said another attempt could succeed, after `max_attempts` ran out; a rejection is a plain error and never fails over), takes its targets only from the home profile's `fallback`, and goes through the same `route_round` as a phase change: `Agent::apply_transition`, then `commit`, so a switch that fails changes nothing. The router keeps the failed `(profile, model)` pairs for the session and skips them as failover targets and as role targets; an explicit `/profile` clears them. A cross-profile failover is announced as `PhaseRouted { same_endpoint: false }`, which is what ends session grants, and `route_round` restarts the output allowance. The routing roles and `fallback` are read from the profile as the config stack resolved it, so a project's `[routing]` reaches the router.

`MacroPhaseRouter::role_table` reports each role's resolution and its refusal from that same admission; `/routing` and the remote `GET /api/sessions/{id}/routing` both print it, and `MacroPhaseRouter::sync_external_routing` keeps the router's roles equal to the session's after any override change. The `routing.*` keys keep Destination scope (so flags do not follow them to another endpoint) and are remotely settable through one named exception, `ROUTING_KEYS`, in `ProfileOverrides::is_remotely_settable`. `routing.small` is not routed. `Agent::utility` is an agent of its own on the same session and workspace, built from `Stack::utility_target` (the one `RoleTarget::resolve` that routing roles and fallbacks use, with the project's settings worked out for a target on another profile) wherever an agent starts, terminal, remote host or scheduler, and when `/profile` changes the profile; compaction sends its summary requests through it. A host started with `--profile` does not use a `routing.small` or a `memory.extraction_profile` that names another profile (`RemoteOptions::utility_target` and `extraction_target`), as its admission refuses the move for the other roles; the chat's own profile serves its utility calls, and extraction falls back to them. A utility or extraction target on another profile is derived like a role switch to it (`Stack::utility_target` and `extraction_target`, through `Stack::target_profile`). Memory extraction takes `memory.extraction_profile`, else `Agent::utility_profile`.

Plan mode has one source (the router) and is enforced at one point: a tool call that is a write or an execute is admitted already refused, so no hook runs for it and the model is told to wait for `/plan off`. Tool schemas never change within a profile, to keep prompt caches valid; a forced conclusion keeps them and sends `tool_choice: none`; a server that rejects the field with 400 or 422 is sent the request again without it, as a request of its own, and not sent it again.

## Parallel execution and subagents

A tool batch is processed as consecutive groups. Admission, claiming and committing stay sequential and durable; only execution is concurrent. A group is either one call, or a run of side-effect-free calls (list, read, search, subagent) up to `parallel_tools`. The first call of a group keeps the original stop-and-explain checks. A later call that would cross the no-progress limit, or any call that is not side-effect free, ends the group and waits to lead the next one. Inspections run on blocking threads with a cloned `Workspace`. Results are committed and reported in call order, so the journal is identical to sequential execution. Such calls are claimed with `side_effect_free=1` (schema v13). An interrupted side-effect-free claim closes as a retryable failure, both when the agent resumes and inside `interrupt_turn`/`rewind`, instead of pausing for inspection. Legacy and mutating claims keep the uncertain path.

`subagent` runs a complete `Agent` in a child session, created atomically with a `subagent_sessions` link to the parent session and call ID; one call starts at most one child. The child uses its own `Store` connection to the same journal. It gets the parent's profile with the research workflow, todos, subagents and automatic compaction disabled, a later focus guard, no round budget, no memory runtime, and `ApprovalMode::ReadOnly`. Its provider is `subagent::Delegated`, a view over the parent's model through the object-safe `builder_provider::DynProvider`. That view exposes only inspection tool schemas, and every nested agent has the same concrete type, so the recursive run is boxed once instead of instantiating an unbounded generic tower. Read-only approval independently denies anything a model requests outside that view. A semaphore bounds concurrent subagents. Children forward `SubagentProgress` events through a `RefCell` borrowed only for synchronous callbacks. The parent journal receives only the bounded report. It runs with `BudgetEnd::Report`: when its context reaches the compaction point (less room for the report and one larger retry), the run returns instead of compacting. When the child has not answered on its own, because its context filled or its run failed, its pending calls are closed and one tool-free request asks for a report. That request is retried once with a larger output allowance. If it still fails, the parent receives the child's evidence instead of an error: the paths it read, and each search or listing with what it found. Child sessions are excluded from session and chat listings, but `resolve` finds them for export.

A worktree subagent applies its changes to the parent in two phases. Validation
covers every changed file before anything is written: drift, path confinement,
the workspace's policy and size cap, and the `PreToolUse` hooks, which see each
file as the `write_file` call it amounts to (a deletion as a write that empties
the file). Any refusal leaves the parent untouched and lists every refused file.
Writing then takes one file at a time: backup, temp-and-rename, and the file's
undo checkpoint saved to the store before the next file starts, so a crash
leaves a record for every file already changed. A child that never produced a
report is not applied. A subagent that names another model switches the host to
it and switches back when it finishes or fails. If it is cancelled instead, the
endpoint, which stays marked as possibly off its own model from the start of
the child's swap until a swap back has finished, makes the host serve the
parent's model again before the parent's next request. A `llama-gate` probe
that fails transiently fails a swap only on a server that has answered
`/gate/status` before; elsewhere it means there is no gate.


Compaction emits `CompactionProgress` with an estimated fraction of the older transcript: completed fragments plus the current fragment's progress. Within a fragment, reported prompt processing counts for 60%, and output is measured against the handoff byte ceiling. The estimate never reaches 100% before the checkpoint is validated. The OpenAI-compatible transport turns llama.cpp `prompt_progress` stream chunks into `Event::PromptProgress`; other servers never send them. Each streamed tool-call delta also emits `Event::ToolProgress` (latest call name, call count, cumulative argument bytes), so the terminal can restore a live status after streamed prose cleared it; the enforced conclusion suppresses it with the other streamed output.

## Evidence-driven research runtime

`builder-core::domain::research` defines closed research request states and bounded queries
against original journal rows. `builder-tools::code::research` owns artifact selection,
source fingerprints, AST navigation, disposable candidate copies and checks;
`builder-tools::code::semantic` owns a persistent workspace LSP pool (`LspPool`) keyed by
`(workspace_root, server, args)` that auto-detects `rust-analyzer`,
`basedpyright-langserver`/`pyright-langserver`, `typescript-language-server`, and
`gopls` from workspace markers, reuses warm initialized servers with
`didOpen`/`didChange` document synchronization, runs with scrubbed child
environments, restarts on crash, and cleanly evicts idle servers via `shutdown`/`exit`.
The servers' processes and pipes belong to a runtime the pool owns, so a warm server
outlives the run that started it (a remote run and a subagent each drive their work on a
runtime of their own), and a reaper there shuts idle servers down without waiting for the
next query.
`builder_app::research` owns evidence policy, procedural retrieval, independent model
analysis/review and completion criteria. The crate graph remains acyclic.

Research operations use the existing committed batch/claim/atomic result path. No
new schema or sidecar mutable task state is introduced. Missing, failed, denied,
rewound or stale evidence cannot establish a passing verification. Broad source
fingerprints invalidate checks and procedures when callers/contracts change; exact
JSON/anchor selectors allow finer observation freshness. Fingerprints have an
explicit bounded scope and are not claims about external service/environment state.

A recorded acceptance plan enables a completion gate. Unsupported final proposals
are retained in attempt audit details and are not committed as accepted assistant
completions. At most two corrective final attempts are allowed per run. The turn
remains pending on exhaustion. Verified completion requires all criteria plus a
current independent coverage review; unverified/blocked outcomes remain explicit.
Unplanned ordinary conversations retain their previous completion behavior. Runtime guidance requests a research finish only while the current turn has a recorded acceptance plan; unplanned legacy sessions may report actual test results directly without starting a workflow merely to close completed work.

Phase-specific procedures are derived from the newest 256 completed research
records. Retrieval revalidates proof at use time and withholds stale procedure
text. Original records remain accessible through explicit paginated history reads.
Candidate attempts are counted from durable claims after the active user message;
compaction and restart do not reset their bound. Candidate application rechecks
source preconditions and never replays uncertain side effects. See
[RESEARCH_RUNTIME.md](docs/RESEARCH_RUNTIME.md) for operations, limits and evaluation.

### Profile-local pipeline policy

`config::PipelineSettings` provides validated defaults for legacy profiles, typed
feature switches and bounded resource budgets. CLI persistent updates and transient
`--pipeline KEY=VALUE` overrides share one atomic decoder. Profile selection occurs
before transient overrides, including saved-session resume. Overrides never mutate
the saved configuration. Pipeline policy stays in the application and tool layers;
it is not sent as provider-specific API configuration.

The tool schema advertises enabled operations, and dispatch checks the same policy
before executing each claimed research call. Thus disabling a feature also blocks
previously queued calls, without replay or erasure. Default operation wrappers retain
the existing library API; the agent uses explicit policy-aware entry points.
Disabling the completion gate changes final-answer enforcement, never source
freshness or side-effect permission rules. Disabling review removes the model-review
requirement, while a verified finish still requires current measured checks.
Budgets flow to source snapshots, subprocess/LSP lifetimes, submodel generation,
durable candidate counters and explicit history/retrieval pages. A smaller retrieval
window cannot hide the acceptance plan; unavailable proof fails closed.

### Repeated tool failures

Consecutive error results reaching `pipeline.failure_check_calls` (default 3)
trigger request-only tool-failure recovery guidance (emitting `ExplorationRecovery`
once) for as long as the failure streak lasts, using original unrewound history and
surviving restart. Failure recovery never summarizes, checkpoints, or archives
context; it has no separate retired 3-round cap and remains bounded by the normal
no-progress execution ceiling (`progress_check_calls + progress_recovery_rounds`). An
already active investigation recovery keeps its existing bound instead of starting a
second recovery. Successful tool results or new user instructions reset the failure
streak. Exhaustion moves to the tool-free conclusion and never invents successful
completion or replays an uncertain claim. Research requests and artifact selectors
advertise disjoint schemas with operation-specific required fields and no extra
properties; runtime decoding and permissions remain independently enforced.
Committed research results include their session-qualified record_id for follow-up
references. This label does not bypass evidence lookup or source freshness.

Automatic memory extraction considers only fresh source evidence and runs at most once
per post-answer idle pass. No eligible evidence means no model request. Foreground
requests and compaction never wait for extraction or indexing; a new request cancels
idle maintenance before model work begins. Automatic foreground retrieval is lexical.
Explicit remote embedding calls have a three-second application deadline and open a
per-pass circuit on failure; indexing handles at most two records per pass and missing
vectors stay queued. Lexical retrieval and source validation continue.

### Local embedding generation

Memory configuration defaults to an explicit Local backend; a legacy remote profile name
alone never enables HTTP generation. Local, Remote and Lexical are closed core settings.
Application memory policy selects the provider; the agent has no model-backend details.
The provider's local implementation loads pinned, size/hash-checked MiniLM ONNX and
tokenizer assets. Only explicit model setup downloads them, without chat credentials.
FastEmbed is compiled without its online model-loading feature. Ordinary generation
cannot download assets or silently fall back to a remote endpoint.

CPU inference uses fixed dimensions, bounded input/token length and two intra-op threads.
An owned async mutex guard moves into one blocking inference worker, preventing timeout
or cancellation from creating additional queued blocking work. In-flight numerical work
can finish after caller cancellation, but cannot mutate workspace files or the journal.
Local vectors have a separate model/revision/pooling fingerprint from remote vectors;
old revisions remain intact and current notes are reindexed as pending local jobs.
Freshness checks, permission rules and original transcript persistence are unchanged.
The `/memory` menu installs/selects local mode, keyword-only mode, or disables memory;
its selection applies immediately and persists atomically. CLI setup commits configuration
only after verified model installation and successful local inference.

### Checkout code index

Code capture belongs to `builder-tools`, durable generations and vectors belong to
`builder-core`, and watcher/embedding/ranking policy belongs to the application.
This preserves the application → provider/tools → core dependency direction and
keeps provider details outside the agent state machine.

An application-owned recursive filesystem watcher is RAII-bound to the idle
maintenance thread. A checkout-scoped advisory lock permits only one index
maintainer across Builder processes; contention reuses the last published
generation instead of queuing duplicate scans. A timed-out cooperative stop
retains ownership of the old worker, so a replacement can never overlap a
still-running synchronous capture. Its bounded one-item channel deliberately coalesces event
bursts; a configurable debounce combines editor save sequences. Generated and
dependency directories do not wake the scanner. Watch events are an acceleration,
not a correctness contract: configurable periodic complete scans remain active,
and explicit indexed search synchronously reconciles the current checkout.

A capture either satisfies every configured file/byte/chunk bound or fails. The
derived index store publishes its files, chunks, FTS rows, state and new generation
in one transaction in that checkout's own `code-index/<sha256(path)>.sqlite3`.
Every index mutation requires the checkout's `CodeIndexGuard`, so each index
database has exactly one writer and WAL readers never wait on it. Foreground
paths never block on that guard: automatic context is read-only, and
`code_search` refreshes, prunes stale paths and records telemetry only when the
guard is free. The WAL is truncated to 64 MiB after checkpoints. Failure is
recoverable because the entire database is derived. The authoritative `builder.sqlite3`
journal is a separate WAL database, so even a maximum-size index publication cannot
delay user-message or tool-result persistence. Publication never exposes a prefix or mixes generations. If capture or
publication fails, the previous complete generation remains queryable and the
state records the bounded error. Deletions disappear on a successful replacement.
Canonical checkout paths scope all lexical, structural and dense artifacts.

Chunks carry their file digest, content digest, language, line range, declarations
and identifier references. Vectors are keyed by content digest plus the complete
embedding fingerprint, so unchanged content is reusable and model migrations do
not compare incompatible spaces. Missing vectors are a durable queue drained by
cancellable, bounded local batches during idle time. Exact/FTS retrieval remains
available during an embedding outage or partial vector generation.

Application ranking fuses exact/path signals, FTS5/BM25, an exact persisted
declaration/reference graph, separately labelled Git-history path priors and
similarity-above-threshold dense candidates. Common languages use bundled
Tree-sitter syntax trees while bounded fallback extraction covers the rest. It diversifies by path,
clips output, reports the independent ranks, and can abstain. Immediately before
return, each selected path is read and hashed through `Workspace`; raced or stale
chunks are withheld and removed. Returned code is navigation evidence and cannot
satisfy verification without current reads and checks.

Retrieval telemetry is a separate bounded table. It records query metadata,
candidate/return counts, result paths, semantic coverage, stale suppressions and
elapsed time, without duplicating source excerpts or model output. Git commit
subjects and changed paths occupy their own FTS table and are always returned as
historical leads. Current chunks introduced through history still pass the same
live source-digest check.

The agent derives phase guidance from typed completed actions and durable
`ToolOutcome` values after the latest user message without inspecting prompt phrases,
model names, or assistant prose, while keeping outbound tool JSON schemas static across
rounds to preserve KV prefix caches. A new instruction resets the phase.

`builder doctor` performs ordinary generation, JSON-object, native tool and
parallel tool-call probes through the provider interface. Results are stored by a
non-secret endpoint/model/settings fingerprint. They establish wire-protocol
conformance for those calls, not model intelligence or task completion.

A run has no generation budget by default: it ends when the work is done, the
user stops it, or an investigation or failure guard ends a run that has stalled.
An explicit CLI `--max-rounds` flag (including `builder remote --max-rounds`, which
applies host-wide) caps one invocation; per-request `POST /api/run` JSON
(`RunRequest` with `deny_unknown_fields`) does not accept a `max_rounds` field.
Under a cap, the last five rounds carry an ephemeral, token-accounted
budget notice, and exhaustion pauses with durable work pending, without
synthesizing a completion or dispatching the last generation's unclaimed calls.
Explicit continuation recovers those calls under normal claim and approval rules.
Saved profiles may still contain the retired `max_rounds` and `subagent_rounds`
settings; they load, are ignored, and are not written back.

## Remote browser adapter

`builder remote` exposes one canonical workspace through an application-layer
Axum adapter (supporting `--model`, `--base-url`, `--set`, and `--pipeline` runtime
overrides). The Docker distribution is static assets plus an nginx reverse
proxy; it has no workspace mounts, provider keys, database, or tool executor.
The host uses the same `Agent`, `Store`, `MemoryRuntime`, and session OS lock as
the terminal. The dependency direction remains application → provider/tools → core.
The browser client (`remote/web/`) is ES modules loaded by `index.html`'s
`<script type="module" src="/js/app.js">`, which keeps the CSP at `script-src 'self'`:
`js/app.js` is the entry; `js/core/` holds the shared leaves, `state.js` (the one `app`
object the areas share), `dom.js`, `api.js`, `markdown.js`, `drawer.js` (the phone drawer),
`inspector.js` (the activity panel) and `composer.js` (drafts, queued sends and the controls
that follow the chat's state); and `js/areas/` holds one module per area (chat, transcript,
sessions, connection, manage, settings, models, files, memories, schedules, doctor, shell),
each owning the state of its own dialog. A leaf imports only other leaves. The
import graph has no cycle: an area never imports one that imports it back, and where an
area has to call upward the entry wires it (`app.js` passes `maybeSendQueued` to
`initialize`; the settings dialog passes its model chooser to `loadModels`). The host and
the gateway serve the modules from the one `WEB_CLIENT` table in `builder-remote-protocol`,
so a module is listed once, and a test there fails on any import cycle, naming its modules;
Jest runs them as native modules.
The outbound WebSocket connector (`src/remote/connection/`) enforces dial, handshake,
and link deadlines, TCP keepalive, non-fatal `502`/`503`/`504` reconnect backoff with
jitter and `Retry-After`, concurrent request dispatch (cap 32), systemd readiness /
watchdog notifications, and exit code `78` on explicit rejection.

A four-permit semaphore bounds concurrent chats; a separate admission gate serializes
preparation and request-ID registration. Each chat has independent run, cancellation,
and approval state. A bounded registry retains up to 64 chat statuses, while
original transcripts remain durable. Each run owns its store,
agent, and full-lifetime session guard on a dedicated current-thread Tokio runtime.
Cancellation drops the agent future, marks running attempts interrupted, and
releases resources through RAII. Browser disconnects do not imply cancellation;
explicit Pause and host shutdown signal it. A synchronous approval callback waits
on a bounded channel on the worker, never on an HTTP executor thread, and denies
on cancellation or a two-minute timeout. Replies are tied to one run and approval
ID. The host's configured `--approval` mode (`read-only < ask < trust`) is a hard
ceiling: `POST /api/run` may keep or tighten permissions for a run (e.g.
`trust → ask → read-only`), never escalate above the host's configured mode.
Escalation requests are rejected with HTTP `403 Forbidden` before creating a session
or contacting the model (unknown modes return HTTP `409 Conflict`), and
`GET /api/status` reports `approval_ceiling` and `approval_locked` so the browser UI
disables modes above the ceiling.

All API reads/writes authenticate with an owner-private random token. Mutations
also require the configured exact browser Origin; there is no cookie auth, CORS,
or credential-bearing URL. When fronted by `builder-gateway` with header-based
reverse-proxy auth, `BUILDER_GATEWAY_PROXY_SECRET` (at least 16 bytes with no edge whitespace, else
the gateway refuses to start; constant-time checked against
`X-Builder-Proxy-Secret` or `BUILDER_GATEWAY_PROXY_SECRET_HEADER`) and
`BUILDER_GATEWAY_TRUSTED_PROXIES` (peer IP/CIDR allowlist) fail closed with HTTP 403
when configured, and the gateway emits a startup warning if header auth is enabled
without either restriction. Static content applies a restrictive CSP and renders
transcript text without HTML interpretation. This is single-user remote access,
not a sandbox or a multi-tenant authorization system. The operator owns HTTPS,
proxy access control, and the private container-to-host transport.

HTTP operations never replay automatically. The host rejects duplicate accepted
request UUIDs for the process lifetime, bounded to 4,096 runs; this is not durable
idempotency after a host restart. Status and reconnect only read state. A restored
session requires explicit submission/retry, and uncertain tool execution retains
the engine's stop-for-inspection behavior. Transient previews (64 KiB) and notices
(32) are visibly bounded; they are not durable messages. History uses explicit
SQL pages of original rows, preserving compacted originals and offering rewound
rows separately. These display pages never alter active context or stored history.

Chat management uses the same workspace scope and session lock as execution. Schema
6 adds only `chat_metadata` archive flags; renames update session titles. Archive
is reversible and does not remove transcript, tool, or memory rows. Cancel and
rewind compare the caller’s active transcript tip while holding the session lock
before applying existing transactional store operations. A stale repeated rewind
is rejected. Rewind retains originals and its durable composer draft, never
undoing filesystem effects. Manual remote compaction invokes the existing explicit
checkpoint operation without continuing tool execution. Concurrent chats share
workspace files; they do not imply filesystem isolation.

## Configuration location

Human-edited TOML lives at `~/.config/builder/config.toml`, or under the explicit
absolute `XDG_CONFIG_HOME`. Application data keeps its existing platform directory.
An explicit `--home`/`BUILDER_HOME` preserves the self-contained config/data layout.
The application resolves and passes the config directory separately to the remote
adapter, so later runs reload the same file used by the CLI. Startup migrates only
legacy config text, using a synced owner-private temporary file and atomic
no-overwrite publication. Legacy config and all durable data remain untouched.
Invalid or oversized legacy config fails before publication without quoting secrets.

Every write of `config.toml` goes through `Config::update`: it takes an advisory
lock held from the read to the atomic replace, reloads the file, applies the
caller's change to that fresh copy, and writes nothing when the change was a
no-op. A caller that loaded the config earlier passes the `ConfigBaseline` from
that load, the digest of the exact bytes it parsed, and the update refuses any
byte-level difference (a comment edit counts), reloading the caller so a retry
works. Whenever an update fails (a conflict, the caller's own refusal, the
write), the caller is reloaded with the file as it is, so reopening a menu
starts from current settings. `Config::load` does not check that profile references resolve, so the
`builder config` commands can repair a dangling one. Every start resolves its
profile through the config stack (`startup::open_stack`, or `startup::start_profile`
for a start with no session overrides to restore) and runs `Config::check_run`
(`check_references`) on what the stack resolved: at
interactive and `run` start, the remote host and each remote run, each
scheduled run, and `/profile`, before the server is asked anything.
`doctor` reports the check's result instead, and checks only what that run follows: the
selected profile's routing, and the memory extraction and embedding profiles
when memory is enabled (embedding only for the remote backend).


## Layered configuration and trust

`builder-config::layers` is the one place a session's profile is computed.
`Stack::open(user_config, project_files, requested_profile)` folds a trusted
project's settings over the user's config and selects the profile (an explicit
choice, else the project's `default_profile`, else the user's);
`Stack::resolve(session_overrides, cli_overrides)` returns the effective profile
and a `Provenance` map from each setting that did not come from the user's own
profile to the layer that set it. Startup and resume, `doctor` and
`config show --effective` all call these two functions, so none of them has a
precedence rule of its own, and the commands that switch profile or model are
meant to as well. From lowest to highest: the user's profile; the entry for the
model the session ends up on (`Profile::effective_for_model`, chosen after the
upper layers have picked the model); the project; the session's overrides; the
command-line flags.

The layers are carried by `ProfileOverrides`, which holds the session's own
`ProfilePatch` and, beside it, a project patch beneath and a flag patch above.
`ProfileOverrides::apply_to` is the only function that orders them. Everything
that lists, serializes or saves overrides (`iter`, `len`, the wire JSON,
`Store::save_session_overrides`) sees the session's patch alone, so a project
value or a flag cannot reach the database; `apply_to_stored` writes a session's
overrides onto a stored profile for `/set save` and `config set` without the
model entry, the project or the flags. `restore` still rebuilds saved overrides
against the user's profile and is a fixpoint, unaffected by the layers.

Config writers never see the layered view. `Stack::config()` is the user's config
with the project's additions folded in, for reading permissions, sandbox settings,
aliases and favorites; every change to `config.toml` still goes through
`Config::update` on a `Config` loaded from the user file only, so the project's
values cannot be copied into it. `Config::add_profile` is the single place a
profile is created (it refuses an existing name), for `config add` and any
other creator.

Trust is one module, `builder_config::trust`, and one read. A `trust::Gate`
reads every gated file once per start (`Gate::read(root, &trusted_workspaces)`):
at most 1 MiB each, regular files only, no symbolic link on the path. On unix every
component is opened with `openat` from a directory fd, with `O_NOFOLLOW`
(`O_DIRECTORY` for a parent), and the file is read only through the fd it was
checked on, so a component swapped for a link while it is read is refused, not
followed, and no path is looked up twice. On other platforms the path is
checked, read, and required to canonicalize to itself afterwards: best effort,
which narrows the race but does not close it. What is shown, pinned and honored
is the same bytes either way. A
file that is there but not read is `Gated::Refused(Refusal)`; it counts as
present and is never honored, and the fingerprint records a fixed code for the
kind of refusal under its own tag, never the message. The gate then decides the state against
`trusted_workspaces`, which exists only in the user's config (a project file
that carries the key is rejected like any other key outside its allow-list). An
entry is a plain path (trust by path) or `{ path, fingerprint }`
(`TrustedWorkspace`, read by hand so a malformed entry is named); a pinned
entry is trusted only while `Gate::fingerprint` (SHA-256 over the sorted
relative-path and content-or-absence pairs of the gated files, computed once
from the bytes read) still matches, otherwise the state is `Changed`.
`gated_files` is the one list of those files (`PROJECT_FILES` plus
`.builder/hooks.toml` and `.builder/mcp.json`); the gate, the fingerprint, the
notice, the review and the sandbox's protected paths all read it. Everything
else works from the gate's bytes, so nothing is read twice and a file that
changes during a start changes nothing in it: `load_project(&Gate)` parses the
project settings, `Workspace::open(root, &Gate, config_dir, WorkspacePolicy)`
parses the hooks and keeps the MCP bytes (`Workspace::honored_mcp`, passed to
`ExtensionRuntime::load`), the review is rendered from them, and
`Gate::notice` is the one notice, which names the ignored files and quotes the
path in `builder trust`. `WorkspacePolicy { permissions, sandbox }` is a
required argument of `open`, taken from the resolved stack's config
(`WorkspacePolicy::of(stack.config())`), so the chat, the scheduler and remote
chats enforce the same deny and ask lists and sandbox, a trusted project's
tightenings included. `Config::change_trust` is the only writer of the list,
through `Config::update`: `TrustChange::Grant(&Gate)` pins the fingerprint of
the bytes the gate holds, which are the bytes that were reviewed, and
`Revoke(path)` works for a deleted directory. `commands::trust` is its only
caller: `builder trust` and `/trust` (`grant`: review, then confirm, or `--yes`),
`builder untrust` (`revoke`) and the interactive start prompt (`offer`, which
needs a terminal on stdin and stderr). The review (`Review`) treats the
files as hostile and shows them verbatim (no redaction): commands and setting
values are wrapped, never clipped; everything but printable ASCII is written
out as `\u{..}` and backslashes are doubled (`trust::escape_untrusted`); more
than 200 rows (or 600 wrapped lines) refuses the review and so the prompt; MCP
environment (`NAME=value`), `enabled`, a server shadowing one of the
user's, and each hook's tools, path globs and options are shown. `main.rs` reads the gate once,
offers trust, and passes that gate to `open_selected_stack`, `Workspace::open`
and the diagnostics. Workspace skills and `.builder/AGENTS.md`/`rules` are outside the gate:
they are model instructions, not commands Builder runs.

A project file is parsed into `ProjectConfig`, whose fields are the whole
allow-list and which rejects every other key with `deny_unknown_fields`: choose
among the user's own profiles (`default_profile`, `[routing]`, `[aliases]`,
`favorites`), set `[pipeline]` values, or tighten (`[permissions]` adds `deny_*`/`ask_*` and keeps a subset of `allow_*`,
`[sandbox]` can only turn isolation on). Values that name a profile are checked
against the user's profiles when the stack opens, and the parse error names the
key and the file but never quotes the file. Per-model settings, fallbacks,
endpoints, credentials, headers, transport and extra body fields are not in it.

Every agent start (the CLI, a scheduled run, a remote chat) opens the stack and
checks what it resolved with `Config::check_run` (through `startup::open_stack`
or `startup::start_profile`): referenced profiles exist, `routing.small`
resolves; `config validate` and `doctor`
call `check_run` too. The remote handlers that read a chat's profile (routing, models, overrides, escalation, schedules and diagnostics) take the same steps through one function, `remote::session::Admitted::open`: the config, the folder's trust gate, then the profile with the chat's overrides and the host's flags, reporting which step stopped; a route that refuses on `check_run` asks `Admitted::check_run`. `startup::system_prompt` is the one place a session's system prompt is built,
including a trusted project's `system_prompt`; a session stores it and a
subagent has its own. `PermissionsConfig` (allow, deny and ask lists) and
`SandboxConfig` are data with validation; the sandbox table is read by
`SandboxPolicy::from_config_and_env`, which shares one on/off spelling table with
the two `BUILDER_SANDBOX*` variables, while enforcement of the deny and ask lists
belongs to the tool-execution pipeline.

## Usage ledger

`Store::record_usage` adds one reported response to `model_costs` (schema 19), one
row per model per session; a subagent's session writes to its parent's ledger.
`agent::usage` is the only way a call is recorded: a `Tally` observes the
`Event::Usage` of a call and `record_usage` writes it under the model the profile
runs. The main loop, a subagent's report, compaction, the user-memory handoff,
memory extraction and research analysis (through `usage::Metered`) all use them.
`/cost` reads `Store::session_usage`: calls and tokens per model, with no prices.

## Durable scheduling

`builder-core::domain::schedule` owns typed definitions, closed lifecycle states, pure
cadence calculation and the `ScheduleRepository` port, whose `scheduler_lock` makes its
caller the one scheduler process of the home. `builder_store`'s `schedules` implements it:
schema 14, transaction boundaries, execution history, and the process-lifetime lock file.
`builder_app::scheduling` executes claimed work on the store the binary opened and handed
it, using the existing agent, provider, workspace instructions, and tool journal. The
binary's `commands::service` only renders OS service definitions, and the shared
shell/slash adapter is the binary's `commands::schedules`, because it prints.

A schedule contains a workspace, named profile, prompt, cadence, explicit access
mode, and deadline. Calendar schedules carry an IANA timezone;
intervals retain phase and do not round to cron expressions. Each execution gets a
fresh conversation. No model is needed to parse a schedule or determine its next
occurrence. Profile settings reload for each execution.

The daemon serializes execution across its home and holds an exclusive advisory
file lock. An immediate SQLite transaction either claims a queued manual run or
inserts a scheduled occurrence and advances its next timestamp. Partial unique
indexes enforce one scheduled record per occurrence and one pending execution per
job. Missed ticks coalesce; completion advances over ticks missed during execution.
Pause/delete cancel queued work without claiming to cancel an active agent.
Deletion is a tombstone so audit history remains available.

Session linkage precedes execution. Cancellation drops the agent future (and its
owned subprocesses) before recording the interrupted execution. After process
loss, the next exclusive runner marks abandoned claims interrupted and pauses
their schedules. Failed, blocked, and timed-out jobs also pause. There is no blind
job-level retry; existing provider transport retries retain their usual semantics.
The journal cannot atomically commit external command effects, so scheduling
preserves the existing no-automatic-replay guarantee rather than claiming
exactly-once effects.

The default is read-only, regardless of the creating conversation's approval
mode. Explicit job trust permits the existing tools. Jobs share their saved
checkout with ordinary conversations; execution serialization is not workspace
isolation or an OS sandbox. Terminal and shell commands expose the same records;
JSON output is available for scripting. Services are explicit and local: the host
and its model endpoint must be available for execution.
