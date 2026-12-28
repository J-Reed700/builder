<p align="center"><img src="docs/assets/builder-mark.svg" width="84" alt="Builder logo"></p>
<h1 align="center">Builder</h1>
<p align="center"><strong>Your model. Your machine. Your code.</strong></p>
<p align="center">A local-first coding agent written in Rust: SQLite-backed durable turns, multi-model routing and review panels, repository indexing, optional Linux sandboxing, and a browser interface.</p>
<p align="center">
  <a href="https://github.com/J-Reed700/builder/actions/workflows/ci.yml"><img src="https://github.com/J-Reed700/builder/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-8b78e6.svg" alt="MIT licensed"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-1.95%2B-ea8d55.svg" alt="Rust 1.95+"></a>
</p>
<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#turn-lifecycle-and-durability">Agent loop</a> ·
  <a href="#providers-local-llama-server-and-llama-gate">Providers</a> ·
  <a href="#multi-model-workflows">Workflows</a> ·
  <a href="#tools-indexing-memory-and-extensions">Tools &amp; context</a> ·
  <a href="#security-and-trust-model">Security</a> ·
  <a href="#documentation">Docs</a>
</p>

<br>

![Builder remote interface](docs/design/refinement/browser.png)

## Quick start

### 1. Install

Requires [Rust 1.95+](https://rustup.rs) and Git. On Linux, install your distro's C/C++ toolchain and `pkg-config` first (`build-essential pkg-config` on Debian/Ubuntu, `gcc gcc-c++ make pkgconf-pkg-config` on Fedora/RHEL, `base-devel pkgconf` on Arch).

```sh
git clone https://github.com/J-Reed700/builder.git
cd builder
./install.sh
```

`install.sh` builds a release binary and installs `builder` into `~/.local/bin` (override with `BUILDER_INSTALL_DIR`). On Windows, run `cargo install --path . --locked`.

### 2. Connect a model

Pick whichever matches your setup:

**Built-in preset** (`builder config presets` lists all 11: `openai`, `openai-responses`, `anthropic`, `gemini`, `openrouter`, `deepseek`, `xai`, `ollama`, `vllm`, `llama-cpp`, `lmstudio`):

```sh
builder config connect ollama --default
```

**Managed local `llama-server`** (scans standard directories for `.gguf` files and launches a shared local `llama-server` on demand):

```sh
builder local models
builder local setup --ctx-size 32768 --default
```

**Manual `~/.config/builder/config.toml`:**

```toml
default_profile = "local"

[profiles.local]
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"
```

Verify config, storage, and endpoint connectivity:

```sh
builder doctor
```

### 3. Run

```sh
cd /path/to/project
builder                     # interactive terminal (asks before edits/commands)
builder --approval read-only
builder --auto              # approve mutations for this invocation
builder run "Map the auth middleware"
builder resume              # pick a saved session
builder -C /path/to/project remote
```

---

## Architecture

Builder is a 10-crate Rust workspace with `unsafe_code = "forbid"` at the workspace root. Dependencies point strictly inward; [`tests/architecture/main.rs`](tests/architecture/main.rs) parses workspace manifests and root-package imports in CI to enforce every boundary.

```text
  Terminal TUI / CLI / Remote Host (builder)          Remote Relay (builder-gateway)
                    │                                               │
                    │  calls application use cases                  │  WebSocket relay
                    ▼                                               ▼
             builder-app  ◀────────────── builder-remote-protocol ──┘
        (agent loop, routing, review,
         memory, code_index, research,
         scheduling, session service)
          │         │         │         │
          ▼         ▼         ▼         ▼
   builder-store  builder-  builder-  builder-
   (SQLite WAL)   provider  tools     embedding
          │         │         │         │
          └────┬────┴────┬────┴─────────┘
               ▼         ▼
         builder-config  builder-core
         (layers, trust) (domain types & traits — zero I/O, zero SQL)
```

| Crate | Responsibility | Explicitly excluded |
| :--- | :--- | :--- |
| `builder-core` | Domain types (`Message`, `ToolOutcome`, `ProviderState`, `Session`, `Memory`, `CodeIndex`, `Research`, `Schedule`) and repository/embedder trait ports | SQL, HTTP, filesystem I/O, config parsing, UI |
| `builder-config` | Layered `config.toml` + `.builder.toml` parsing, typed `ProfilePatch`/`ProfileOverrides`, 11 presets, workspace trust pinning, Continue/OpenCode importers, atomic & advisory-locked file helpers | Durable sessions, HTTP transport, UI |
| `builder-store` | Sole owner of SQLite connections (`builder.sqlite3` + per-checkout `code-index/*.sqlite3`), transactional migrations, OS session/scheduler locks, and all repository trait implementations (`Store`) | Policy, HTTP, terminal rendering |
| `builder-provider` | `Provider` trait, single `Endpoint` HTTP/SSE transport, 4 wire protocols, retry classification, `llama-gate` switching, model discovery, and managed local `llama-server` daemon | Durable journal writes, permissions, tool execution |
| `builder-embedding` | Optional pinned local CPU embedding runtime | Chat transport, retrieval policy, SQLite |
| `builder-tools` | JSON tool schemas, typed `Action` decoding, workspace path confinement, bounded file I/O & 4-tier edits, shell + background jobs, secret redaction, Linux `bwrap` sandbox, hooks, MCP client, skills, tree-sitter index, persistent LSP pool | Model calls, conversation state, approval UI |
| `builder-remote-protocol` | Serializable host ↔ gateway relay envelopes | HTTP/WS routing, auth, app state |
| `builder-gateway` | Outbound host connection registry, pairing, auth, trusted-proxy checks, request proxying | Agent loop, workspace files, model calls |
| `builder-app` | `Agent<P: Provider>` run loop, context budgeting & compaction, macro-phase routing, `/review` engine, subagents & git worktrees, memory, code index, research runtime, scheduler daemon, shared `Session` service | Terminal UI, HTTP routes, opening `Store` |
| `builder` (root) | Composition root (`src/main.rs`), CLI grammar (`src/cli.rs`), one-shot commands (`src/commands/`), terminal UI/composer/interactive loop (`src/terminal/`), remote host server (`src/remote/`), shared command table (`src/presentation/`) | Agent policy, SQLite schema, wire protocols |

**Dependency inversion:** `builder-app` never depends on `builder-store` outside tests. It defines narrow domain repository traits (`JournalRepository`, `TurnRepository`, `FileCheckpointRepository`, `ExecutionRepository`, `MemoryRepository`, etc.) and `Agent<P: Provider>` uses static dispatch over `Provider`. Frontends open `Store`, construct `Endpoint`, equip the agent via `Agent::equip`, and consume `AgentEvent` streams.

---

## Turn lifecycle and durability

The central design rule is that **SQLite owns the conversation, not the HTTP connection or process memory**. Every session holds an OS advisory file lock for its lifetime so two processes cannot race on the same journal.

### State machine

1. **Commit input:** The user message is written to `builder.sqlite3` (WAL mode, `FULL` sync) before any model request is built.
2. **Assemble request (`agent/request.rs`):** Static tool JSON schemas are built once per profile so provider KV prefix caches stay warm (phase routing and plan mode are enforced via trailing runtime context and call admission guards, never by mutating the schema prefix). The request sends the active compaction checkpoint (if any), recent messages, dynamic `AGENTS.md`/`CLAUDE.md`/`.builder/rules` instructions, and active memory/todo/review packets.
3. **Stream & validate:** Streamed chunks stay provisional in memory. Every wire protocol's output passes `reply::validate` before entering the journal. Partial replies on disconnect, transient HTTP errors (`408`, `429`, `5xx`), timeouts, malformed tool JSON, or empty/reasoning-only replies are discarded and retried from committed input with bounded exponential backoff (honoring `Retry-After`). An attempt that timed out gets longer the next time, and a reply that could not be used is asked for again with a note saying what was wrong. A `length` finish reason retries once per round with doubled output allowance (capped by the context window and 65,536 tokens).
4. **Commit tool batch:** The entire assistant message (all requested tool calls) is committed before any tool runs.
5. **Admit & claim:** Admission checks `[permissions]` (`Deny` / `Ask` / `Allow`), plan mode, review write-blocks, and approval mode, then runs `PreToolUse` hooks. Each call ID is durably claimed in SQLite before execution and cannot be reused across generations. Side-effect-free read calls (and read-only subagents) execute concurrently; mutating calls run sequentially.
6. **Commit result:** The tool output, typed `ToolOutcome` (`Succeeded`, `Changed`, `Failed`, `Denied`), and conversation tool-result row commit in a single SQLite transaction, followed by `PostToolUse` hooks.

### Crash recovery, `/undo`, and `/rewind`

- **Uncertain mutations never auto-replay.** If Builder is killed mid-tool before the result commits, recovery checks the claimed call on restart: an interrupted side-effect-free read closes cleanly as a retryable failure; an interrupted write or shell command halts the turn for explicit user inspection.
- **File checkpoints (`/undo [N]`):** Every file-mutating tool (`write_file`, `edit_file`, `multi_edit`, `apply_patch`, and applied worktree patches) snapshots originals before modifying disk and records turn file checkpoints. `/undo` restores prior file contents without touching git history.
- **Turn rewind (`/rewind [--keep-files]`):** Marks turns inactive in the journal (never deleting audit history), restores files to that point unless `--keep-files` is passed, and reloads the edited prompt into the composer.

### Two-stage context management

1. **Micro-compaction (deterministic, zero model calls):** Masks older bulky tool outputs in discrete pinned batches (`MaskWatermark`) targeting ~45% of the context window. Planning batches against unmasked history keeps earlier prompt prefixes byte-identical so KV caches remain valid between crossings.
2. **Checkpoint compaction (model-summarized, automatic or `/compact`):** Summarizes older history into a bounded handoff checkpoint stored alongside the original rows—no transcript row is ever deleted. Calibration tracks server-reported token counts against byte estimates per API/model so compaction triggers accurately instead of guessing.

---

## Providers, local `llama-server`, and `llama-gate`

### Wire protocols & `Endpoint`

`Endpoint` separates immutable `TransportConfig` (HTTP client, TLS root certs, proxy, resolved credential headers, protocol) from mutable `SessionRuntimeConfig` (active model, token budgets, sampling options, reasoning effort, `extra_body`). Switching models or settings with `/model`, `/effort`, or `/set` updates runtime config in place without rebuilding the HTTP client unless credentials or network settings change.

| `api` value | Wire protocol | Notes |
| :--- | :--- | :--- |
| `openai` | OpenAI Chat Completions | Works with llama.cpp, Ollama, vLLM, LM Studio, OpenRouter, DeepSeek, xAI, OpenAI. Reads `/props` and `timings` (`cache_n`, tok/s), extracts `<think>...</think>` blocks, repairs trivial malformed tool JSON, defaults to `current_turn` reasoning replay. |
| `openai-responses` | OpenAI Responses API | Stateless (`store: false`), sends a stable session-derived `prompt_cache_key`, requests `reasoning.encrypted_content`, replays interleaved reasoning/message/call items via `ProviderState`. |
| `anthropic` | Anthropic Messages | API keys only (`x-api-key`; Claude Pro/Max OAuth subscription tokens are rejected). Applies `cache_control: {"type": "ephemeral"}` breakpoints to system, tools, and rolling history; preserves signed `thinking` and `redacted_thinking` blocks across tool loops. |
| `gemini` | Gemini `generateContent` | Maps tool schemas to Gemini's schema subset, preserves `thoughtSignature` per part/call via `ProviderState`, classifies transient stream errors (`UNAVAILABLE`, `RESOURCE_EXHAUSTED`, etc.). |

**Scoped reasoning state (`ProviderState`):** Opaque reasoning blobs are tagged with `(api, model, endpoint)` in SQLite and only replayed to the exact provider, model, and endpoint that created them. Switching models mid-session never corrupts the next model's request.

**Context window auto-detection:** When a profile does not set an explicit `context_tokens` cap, Builder queries the server's reported window (e.g. llama.cpp `/props`) and uses it automatically.

### Managed local `llama-server` (`builder local`)

Builder can manage a shared local `llama-server` process automatically when a profile has `[profiles.<name>.local_server]` configured (created via `builder local setup`):

- **Discovery (`local_server/discovery.rs`):** Locates `llama-server` (via `BUILDER_LLAMA_SERVER`, `PATH`, Homebrew, or standard install paths) and scans common model folders for `.gguf` weights and vision `--mmproj` projectors.
- **Shared leased daemon (`local_server/{manager,lease,state}.rs`):** Multiple Builder sessions sharing a home reuse one running daemon tracked by a `0o600` state file and per-process lease files. An active server with live leases is never killed or replaced out from under another session; listing models never starts a daemon.
- **Configurable launch flags:** `--ctx-size`, `--gpu-layers` (`-ngl`, default 99), `--slots` (`-np`, enables unified KV when > 1), `--no-kv-quant` (defaults to `q8_0` KV cache), `--mmproj`, and optional fixed `--port`.

### `llama-gate` integration

When talking to a `llama-gate` single-model router (`GET /gate/status`, `POST /gate/switch`):

- Switching models with `/model`, role routing, subagents, or `/review` triggers a real host swap with bounded retry on `429`/`502`/`503`/`504` (`Retry-After` aware) and `Ctrl+C` cancellation.
- Before switching models on a shared gate host, Builder waits for any active background subagents on that host so a live worker is never unloaded mid-turn.
- Server capability caches (`/props`) are keyed by model and invalidated on swap so a transient `503` or model change never poisons context-window discovery.

---

## Multi-model workflows

### Role routing (`/routing`) and plan mode (`/plan`)

A profile or session can assign separate models (on the same server or across profiles) to distinct roles via `/routing`:

- **`planner`** — active in `/plan` mode.
- **`implementer`** — takes over on `/plan execute` (and on `/plan off`).
- **`reviewer`** — used for `/escalate`, stall escalation (`stall on`), automated review cycles, and single-model `/review`.
- **`small`** — optional lightweight model for utility tasks.
- **`panel`** — ordered list of `profile/model` reviewers run sequentially by `/review`.

`/plan` blocks all file writes and shell execution (in both the main agent and any reviewers launched while planning). `/plan execute --auto [--max-cycles N]` runs an automated implement → review → rework loop through `phase_handoff`, switching between `implementer` and `reviewer` until approved or the cycle cap is reached.

### Evidence-checked `/review` and sequential multi-model panels

Running `/review [PR|URL|BRANCH]` reviews either your uncommitted working tree (in place, with all file edits and worktree subagents mechanically blocked in every approval mode) or a branch/PR inside a temporary detached git worktree:

1. **Checklist assembly:** Combines 8 built-in checks (`B1–B8`), project rules from `.builder/review.md` (`P1…`), and items derived from new symbols introduced in the diff (`D1…`). Add persistent project rules with `/review lesson "TEXT"`.
2. **Reviewer selection:** Plain `/review` runs in order: configured `review_panel` (sequential isolated sessions) → `routing.reviewer` (single isolated session) → active session model. Override with `--panel` (interactive picker), `--models m1,m2,...`, or `--current`.
3. **Sequential execution & `llama-gate` swapping:** Each panel reviewer runs in its own fresh child session so it cannot see the implementer's reasoning or prior reviewers' opinions. Between models on `llama-gate`, Builder waits for active subagents, switches the server to the next reviewer model, and marks the parent endpoint so your next chat message automatically switches `llama-gate` back to your session model. `Ctrl+C` stops the panel and compares whichever reviewers already finished.
4. **Independent evidence verification:** Each reviewer must finish by calling `review_report`, settling every checklist item and citing the tool-call IDs that prove each finding. A fresh model call verifies every finding solely against its cited tool outputs; unsupported claims are sent back (up to twice) before accepting the report with unverified items marked `UNCONFIRMED`.
5. **Synthesis saved to your session:** Multi-model runs produce a side-by-side scoreboard, consensus findings (2+ models agreeing), unique findings, checklist matrix, and verdicts—printed to the terminal and recorded into the parent session journal so you can immediately follow up (e.g. *"fix consensus findings 1 and 2"*).

### Subagents

- **Read-only inspection (`isolation: "readonly"`, default):** Runs with `list_files`, `read_file`, `search`, and `code_search` only; multiple calls execute concurrently up to the server's parallel slots.
- **Worktree-isolated edits (`isolation: "worktree"`):** Spawns an isolated temporary git worktree with edit/patch/shell tools. The parent checkout stays untouched until completion; setting `apply_patch: true` cleanly applies the verified diff back to the parent workspace (subject to approval mode and `/undo` checkpointing).
- **Foreground or background:** Press `Ctrl+B` during a foreground subagent to detach it to the background, or pass `background: true`. Completed background reports deliver automatically into the parent session; `/tasks` inspects or cancels running workers. Subagents cannot nest further subagents.

---

## Tools, indexing, memory, and extensions

### Built-in workspace tools

- **Inspection:** `list_files` (respects `.gitignore`/ignore files), `read_file` (bounded to 500 lines / 12 KiB; returns a declaration outline + opening lines for large rangeless reads; supports `hashline=true` emitting 16-bit `line:hhhh|source` anchors), `search` (literal or regex, context lines, large results spill to `.builder/tool-outputs/`).
- **Editing:** `edit_file` (4-tier matching: exact → CRLF/LF normalized → trailing-whitespace tolerant → unique uniform-indent realignment, plus `start_anchor`/`end_anchor` hashline ranges), atomic `multi_edit`, unified-diff `apply_patch`, and `write_file`. Edits run offloaded `tree-sitter` syntax checks and non-blocking diagnostics from any already-warm LSP session in `LspPool`.
- **Execution:** `shell` (scrubbed environment, secret redaction, Unix process-group cleanup on cancel/timeout, >12 KiB outputs spilled to disk), plus `shell_bg`, `shell_logs`, and `shell_stop` for background daemons.
- **Coordination:** `todo_write` (`/todo`), `subagent`, `code_search`, `research`, `review_report`, `phase_handoff`, and `memory_*`.

### Code index (`code_search`)

Each checkout gets its own rebuildable SQLite index under `code-index/` (never contending for the conversation journal's writer lock). Indexing combines tree-sitter structural declarations, FTS5/BM25 lexical search, a symbol-reference graph, git history, and optional embeddings. Every returned snippet is source-hash validated against disk before reaching the model, and a background watcher keeps the index current while idle. See [docs/CODE_INDEX.md](docs/CODE_INDEX.md).

### Memory (`/memory`)

Optional durable notes scoped to the project or user, carrying provenance, source-evidence validation, confidence decay, and inverted-index consolidation. Supports lexical retrieval by default, local CPU embeddings via `builder-embedding`, or remote embedding endpoints. Read-only sessions only receive `memory_search` and `memory_get`. See [docs/MEMORY.md](docs/MEMORY.md).

### Research runtime (`research`)

Structured workflow for multi-step investigations: tracks typed evidence records, runs candidate patch experiments in isolation, checks freshness against file modifications, and can enforce verification gates before conclusions. See [docs/RESEARCH_RUNTIME.md](docs/RESEARCH_RUNTIME.md).

### Instructions, hooks, MCP, skills, and scheduling

- **Dynamic instructions:** Loads `AGENTS.md` / `CLAUDE.md` along the directory hierarchy and path-scoped `.builder/rules` lazily as files are touched.
- **Hooks:** `PreToolUse` and `PostToolUse` shell hooks configured in project or user settings.
- **MCP servers & skills:** Project `.builder/mcp.json` servers are namespaced as `mcp__<server>__<tool>` and loaded alongside skills through a single trust-gated `ExtensionRuntime::load`.
- **Scheduled jobs (`builder schedule` / `/schedule`):** Persistent one-shot (`in`, `at`) and recurring (`every`, cron) tasks executed by `builder schedule-daemon` (with `builder schedule-service` generating `systemd` and `launchd` units). See [docs/SCHEDULING.md](docs/SCHEDULING.md).

---

## Terminal, CLI, and Remote Web

<table>
  <tr>
    <td width="64%"><img src="docs/design/refinement/terminal.png" alt="Builder terminal interface"></td>
    <td width="36%"><img src="docs/design/refinement/mobile.png" alt="Builder mobile browser interface"></td>
  </tr>
</table>

### Key slash commands

Run `/help [command]` in the terminal (or open the command palette in the browser) for full options:

| Category | Commands |
| :--- | :--- |
| **Models & routing** | `/model`, `/profile`, `/connect`, `/effort`, `/routing`, `/escalate`, `/plan`, `/set`, `/settings` |
| **Session & recovery** | `/status`, `/cost`, `/history`, `/retry`, `/cancel`, `/compact`, `/undo [N]`, `/rewind [--keep-files]`, `/clear`, `/todo`, `/tasks` |
| **Code review & context** | `/review [--panel\|--models …\|--current] [PR\|BRANCH\|lesson …]`, `/memory`, `/schedule`, `/attach`, `/image`, `/trust` |

### Remote host and `builder-gateway`

```sh
builder -C /path/to/project remote                                  # local web UI
builder -C /path/to/project remote connect https://builder.example  # outbound WS to gateway
```

Both the terminal and the browser share the same application `Session` service and SQLite store. When deployed behind your own reverse proxy with `builder-gateway` (see [`remote/README.md`](remote/README.md) and [`docs/REMOTE_CONTROL.md`](docs/REMOTE_CONTROL.md)), the host initiates an authenticated outbound WebSocket—the gateway relays encrypted traffic and never holds your source tree, API credentials, or SQLite database.

---

## Security and trust model

- **Workspace confinement:** File tools resolve paths without following symlinks outside the workspace root (`dunce::canonicalize` + symlink-safe checks) and bound read/output sizes.
- **Approval modes & rules:** `ask` (default), `read-only` (blocks all mutations), and `trust` (`--auto`, approves mutations for the session). Fine-grained `[permissions]` `allow` / `ask` / `deny` rules evaluate before hooks and approval prompts; `deny` rules hold in every approval mode, including `--auto`.
- **Explicit workspace trust (`builder trust`):** Untrusted repositories cannot execute `.builder/mcp.json` servers, project hooks, or project `.builder.toml` overrides. Trust entries pin file fingerprints so silent edits invalidate trust until re-reviewed.
- **Credential & secret hygiene:** Child shell and LSP processes run with a scrubbed environment allowlist (stripping host API keys and tokens). `Workspace::resolve` blocks unapproved reads of sensitive secret files (`.env`, private keys, credential files). Tool outputs and HTTP error bodies are mechanically redacted before reaching the model or SQLite. HTTP redirects are disabled so credentials never leak across hosts.
- **Optional Linux OS sandbox (`BUILDER_SANDBOX`):** On Linux with `bubblewrap` (`bwrap`), setting `BUILDER_SANDBOX` isolates shell commands in a read-only root filesystem with a writable workspace, private `/tmp`, private PID/IPC/UTS namespaces, dropped capabilities, optional `--unshare-net`, hidden `$HOME` credential files/directories and Builder config dir, and read-only `.builder`, `.git/hooks`, `.git/config`, and submodule configs/hooks. Fail-closed: if a sandbox is requested and `bwrap` cannot start (or on non-Linux hosts), the command is refused rather than run unsandboxed. Without `BUILDER_SANDBOX`, approved shell commands run with the Builder process's OS user permissions.
- **Storage locations:** Config lives in `~/.config/builder`; SQLite journals, per-checkout indexes, and local server state live in the platform data directory. Override both with `--home` or `BUILDER_HOME`. Data on disk is plaintext owned by your OS user; relevant prompt/file/memory content is sent to the model endpoint you configure.

---

## Documentation

| Guide | Covers |
| :--- | :--- |
| [Architecture](ARCHITECTURE.md) | Crate boundaries, turn state machine, SQLite persistence invariants, protocol internals, and extension rules |
| [CLI guide](docs/CLI_GUIDE.md) | Full CLI flags, slash commands, config layers, permissions, authentication, and Continue/OpenCode imports |
| [Code review](docs/REVIEW.md) | Checklist rules, `.builder/review.md`, evidence verification, and sequential multi-model review panels |
| [Remote control](docs/REMOTE_CONTROL.md) | Browser interface, `builder-gateway` deployment, pairing, threat model, and recovery |
| [Remote stack](remote/README.md) | Docker Compose, systemd host service, and reverse-proxy setup |
| [Terminal](docs/TERMINAL.md) | Composer architecture, keybindings, rendering, and terminal regression tests |
| [Code index](docs/CODE_INDEX.md) | Per-checkout index lifecycle, hybrid ranking, freshness validation, and settings |
| [Memory](docs/MEMORY.md) | Local/remote embeddings, provenance, consolidation, and retention |
| [Context & memory design](docs/CONTEXT_MEMORY.md) | Compaction budgets, calibration, and context assembly |
| [Research runtime](docs/RESEARCH_RUNTIME.md) | Evidence tracking, isolated candidate experiments, and verification gates |
| [Scheduling](docs/SCHEDULING.md) | Persistent local automations, daemon lifecycle, and `systemd`/`launchd` units |
| [Testing](docs/TESTING.md) | Rust unit/integration suites, Jest web tests, Playwright browser tests, terminal PTY scripts, and coverage gates |
| [LLM & retrieval evals](docs/LLM_EVALUATIONS.md) | End-to-end model evaluation suites ([retrieval evals](docs/RETRIEVAL_EVALUATION.md)) |
| [Architecture audit](docs/RUST_ARCHITECTURE_AUDIT.md) | Detailed crate-by-crate boundary and invariant audit |
| [Releases](docs/RELEASING.md) | Release gates, tagged GitHub releases, and binary artifacts |

---

## Development & contributing

```sh
# Rust formatting, strict lints, and full workspace tests (includes architecture boundary tests)
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# Web UI unit tests (Node 22+) and Playwright browser tests
npm ci
npm test
npm run test:browser
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for engineering conventions and pull request guidelines. Builder is released under the [MIT license](LICENSE).
