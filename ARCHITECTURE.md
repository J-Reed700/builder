# Architecture

Buildog is a Rust workspace of ten packages. The main rule: the SQLite journal owns
the conversation. A model connection can fail at any point without losing or
corrupting it.

## Packages

Each layer depends only on the layers below it. `tests/architecture/main.rs`
enforces this, and `unsafe` code is forbidden.

```text
Frontends       builder, builder-gateway, builder-remote-protocol
Application     builder-app
Infrastructure  builder-store, builder-provider, builder-tools, builder-embedding
Configuration   builder-config
Domain          builder-core
```

| Package | Responsible for |
| --- | --- |
| `builder-core` | Domain types and the traits storage and embedding implement. No I/O. |
| `builder-config` | `config.toml`, profiles, project settings, trust, imports |
| `builder-store` | SQLite, migrations, session and scheduler locks. The only package with SQL. |
| `builder-provider` | Requests to model servers, streaming, retries, the managed `llama-server` |
| `builder-embedding` | The local embedding model |
| `builder-tools` | Tool schemas and execution, path checks, sandbox, hooks, MCP, skills, language servers |
| `builder-app` | The agent loop, sessions, compaction, routing, review, memory, code index, research, scheduling |
| `builder-remote-protocol` | Messages between host and gateway, and the embedded web client |
| `builder-gateway` | The public relay: pairing, login checks, forwarding requests |
| `builder` | Command line, terminal UI and the browser host. `main.rs` connects everything. |

`builder-app` works against the traits in `builder-core`, not `builder-store`. The
frontend opens the `Store` and passes it in. The terminal, the browser host and
`buildog acp` all use the same `session::Session`, so profile, routing and undo
behave the same in each.

The desktop app in `desktop/` is a workspace of its own, because Tauri needs system
packages that the command line does not. It runs the browser host in its own process
and shows its page in a window.

## A turn

```mermaid
stateDiagram-v2
    [*] --> Ready
    Ready --> Pending: save user message
    Pending --> Generating: send request
    Generating --> Generating: discard partial reply, retry
    Generating --> Pending: out of attempts, or paused
    Generating --> Ready: save answer
    Generating --> ToolsPending: save tool calls
    ToolsPending --> ToolClaimed: save claim
    ToolClaimed --> ToolRecorded: run, save result
    ToolRecorded --> ToolsPending: more calls
    ToolRecorded --> Pending: all done
    ToolClaimed --> NeedsInspection: edit or command interrupted
    ToolClaimed --> ToolRecorded: read interrupted, recorded as failed
    NeedsInspection --> Pending: user continues
```

The state is worked out from the saved messages each time. There is no separate
status that could disagree with them.

These rules must hold:

1. Save the user message before building a request.
2. Build every retry from saved state. Never include a partial reply. A note added
   for a retry is not saved.
3. Save only complete, validated replies.
4. Save all of a reply's tool calls before running any of them.
5. Claim each call in the journal before running it. A call ID is never reused.
6. Save a tool's result and its message in one transaction.
7. Never rerun an edit or command that has a claim but no result. Stop and let the
   user look.
8. Hold the session's file lock for as long as the agent lives.
9. Never drop history silently to make a request fit.

SQLite can't make a shell command atomic, so rule 7 is the guarantee: Buildog may
not know whether an interrupted command finished, but it won't run it twice.

## Failures

| Failure | What happens |
| --- | --- |
| Dropped connection, HTTP `408`, `429`, `500`, `502`, `503`, `504`, `529` | Retry the same request with growing pauses, honoring `Retry-After` |
| Connection timeout | Retry with twice the time to connect, up to 60 seconds |
| Reply timeout | Retry with both deadlines doubled, until the total would pass an hour |
| Malformed tool call, or no answer | Retry with a note saying what was wrong |
| Reply cut off by the output limit | Retry once with a higher limit |
| `400`, `401`, `403` and other rejections | Stop; the turn stays pending |
| Tool error or refusal | Save it as the result, so the model sees it |
| Crash during a read | Record it as failed and continue |
| Crash during an edit or command | Stop for the user to look |
| Context too large to compact | Stop with an error; history is untouched |

Retries stop at `max_attempts`, and then the `fallback` chain is tried.
`respond_once` in `endpoint/execute.rs` decides what each retry changes.

## Ownership and cancellation

- Dropping a generation future closes its HTTP stream. Pausing cancels it, closes
  calls that haven't started, and marks a running edit or command as uncertain.
- On Unix, a shell command runs in its own process group, which is killed when the
  command ends, times out or is cancelled.
- Locks, raw terminal mode, temporary worktrees and pending gateway requests are
  released by drop guards.
- Browser runs, subagents and manual compaction catch panics, so one failure
  doesn't take down the host. Shared maps recover from poisoned locks, because each
  critical section replaces whole values.

## Main parts

### Model servers

`Endpoint` in `builder-provider` holds the HTTP client and credentials separately
from the model, limits and sampling, so `/model` and `/set` don't rebuild the
client. Each API has a module in `protocol/` for authorizing, encoding and decoding.
`effort.rs` translates reasoning settings for each model family.

Some APIs return reasoning that must be sent back unchanged. It is saved as
`ProviderState` with the API, address and model that produced it, and is only sent
back to that same combination.

`local_server/` runs one `llama-server` for all sessions. Each session holds a
lease, and a server in use is never replaced. `endpoint/gate.rs` supports an
optional router that swaps models on one server; it is only used when the server
identifies itself as one.

### Storage

`buildog.sqlite3` holds sessions, tool claims, undo data, usage, images, memory and
schedules. Each checkout's code index is a separate database that can be rebuilt, so
indexing never blocks a conversation.

Compaction has two steps. The first shortens old tool output in the request only.
The second saves a summary as a checkpoint and sends that in place of older
messages. The original rows are never deleted.

Token counts are estimated from bytes and corrected with the counts the server
reports.

### Running tools

Every tool call goes through the same checks, in order: `deny` rules, plan mode and
read-only mode, `PreToolUse` hooks, `ask` rules, session approvals and `allow` rules,
the approval mode. After the tool runs, `PostToolUse` hooks run.

Neighboring calls that only read run in parallel, and their results are saved in
order. Files in a repository that can run commands go through `trust::Gate`, which
reads each file once, compares it with the accepted hash and passes on those exact
bytes.

Undo restores files from copies the edit tools save. For shell commands in a git
repository, Buildog compares a snapshot from before the command with one from after.

A subagent is a child `Agent` with its own session. Its changes from a worktree are
all checked before any are applied.

### Browser and gateway

The host in `src/remote/` uses the same sessions and locks as the terminal. Up to
four chats run at once, and `--approval` on the host limits what a browser can
allow. The web client is a React app in `web/`, built with Vite into `remote/web/`;
the built files are committed.

The gateway never sees the workspace. The host opens the connection to it, and the
gateway forwards requests. See [Remote control](docs/REMOTE_CONTROL.md).

[Memory](docs/MEMORY.md), the [code index](docs/CODE_INDEX.md),
[research](docs/RESEARCH_RUNTIME.md) and [scheduling](docs/SCHEDULING.md) have their
own pages.

## Adding things

- **An API:** an `Api` variant in `builder-core`, then a `Protocol` variant, a module
  in `protocol/` and a branch in `effort.rs` in `builder-provider`.
- **A tool:** the action, schema, risk and execution in `builder-tools`, with tests
  for permissions and recovery. Tools never write to the journal.
- **A frontend:** use `session::Session`, handle `AgentEvent`, and supply an approval
  callback.
- **A migration:** a step in `builder-store/src/migrations.rs` and an upgrade test.
  Buildog must refuse a database newer than itself.
- **A sandbox:** a backend in `builder-tools/src/security/sandbox/` that refuses to
  run commands when it isn't available.
