# Remote control

[Back to README](../README.md)

For the shortest installation path, start with the
[Builder Remote quick start](../remote/README.md). This page documents the full
deployment, security, recovery, and API behavior.

Builder Gateway is the public control plane for a Builder process running on your computer. It works behind any HTTPS reverse proxy or authenticated tunnel that meets the contract below. The computer makes an outbound WebSocket connection to it; no container needs to reach a host port.

```text
Browser ──HTTPS──> proxy / tunnel ──HTTP──> Builder Gateway
                                               ▲
                                               │ outbound WSS
                                               │
                                      Builder host process
                                      workspace · model · SQLite · tools
```

The gateway contains the browser assets, pairing state, one hashed device credential, and a bounded request relay. The host injects its local API credential after each request reaches the computer. Workspace contents, provider credentials, conversations, memory, tool output, and the Docker socket never enter the gateway container.

## Reverse-proxy contract

Caddy, Nginx, Traefik, HAProxy, Pangolin/Newt, and authenticated tunnel services can all sit in front of the gateway. The proxy must:

- terminate HTTPS and forward HTTP plus WebSocket upgrades to port 8080;
- protect browser routes with authentication;
- replace any client-supplied identity header with a stable signed-in user value, matching `BUILDER_GATEWAY_AUTH_HEADER`;
- inject a shared proxy secret header matching `BUILDER_GATEWAY_PROXY_SECRET` (at least 16 bytes, with no leading or trailing whitespace; the gateway refuses to start otherwise; default header `X-Builder-Proxy-Secret`, customizable via `BUILDER_GATEWAY_PROXY_SECRET_HEADER`) and/or connect from an IP listed in `BUILDER_GATEWAY_TRUSTED_PROXIES` so other containers on a shared Docker network cannot spoof the identity header; and
- let `/api/gateway/connect` bypass interactive login. Builder authenticates that route with a single-use invitation or saved 256-bit device credential.

Set `BUILDER_GATEWAY_ORIGIN` to the exact browser origin, with no path or trailing slash. Never expose port 8080 directly to the internet.

When `BUILDER_GATEWAY_AUTH_HEADER` is enabled without either `BUILDER_GATEWAY_PROXY_SECRET` or `BUILDER_GATEWAY_TRUSTED_PROXIES` (which accepts comma-separated IPs, CIDRs, or `loopback`), the gateway logs a startup warning because any peer able to reach port 8080 could otherwise forge the identity header. Whenever `BUILDER_GATEWAY_PROXY_SECRET` or `BUILDER_GATEWAY_TRUSTED_PROXIES` is configured, browser API requests fail closed with HTTP 403 if the secret is missing/mismatched or the peer IP is outside the allowlist.

## Pangolin/Newt example

The production Compose definition is deliberately image-only. It can be merged into a stack that is already running Newt:

```sh
# Run from the directory containing the existing compose.yml. Put the two
# BUILDER_* values below in this stack's .env first.
docker compose -f compose.yml \
  -f /path/to/builder/remote/compose.yaml \
  -f /path/to/builder/remote/pangolin-labels.yaml \
  up -d builder-gateway
```

```dotenv
BUILDER_GATEWAY_ORIGIN=https://builder.example.com
BUILDER_DOMAIN=builder.example.com
```

Compose pulls `ghcr.io/j-reed700/builder-gateway:latest`; it does not need the Builder source tree or a Rust toolchain. Because the gateway becomes part of the existing Compose project, it joins that project's default network and Newt can target `http://builder-gateway:8080` by service name. The gateway has no Docker-socket mount; only Newt needs its normal container-discovery access.

The files are conventional Compose fragments, so copying the `builder-gateway` service and `builder-gateway-data` volume directly into the existing `compose.yml` works the same way. Pin the image to a release tag instead of `latest` when the stack requires deterministic upgrades, then run `docker compose pull builder-gateway && docker compose up -d builder-gateway` to upgrade it.

`pangolin-labels.yaml` declares an HTTP resource for `BUILDER_DOMAIN`, targets `builder-gateway:8080`, and enables Pangolin SSO. It adds one path rule: `/api/gateway/connect` may bypass interactive SSO because command-line WebSocket clients cannot complete a browser login. Builder Gateway still authenticates every connection on that path using a single-use invitation or a saved 256-bit device credential.

Container-label discovery must be enabled for the Newt site. If Newt and the gateway cannot share the default network because they are separately managed, set `BUILDER_PROXY_NETWORK` and include the supplied network override:

```sh
BUILDER_PROXY_NETWORK=pangolin-network docker compose \
  -f remote/compose.yaml \
  -f remote/proxy-network.yaml \
  -f remote/pangolin-labels.yaml \
  up -d builder-gateway
```

## Start a standalone gateway stack

Copy the example environment file and set your public URL plus the identity
header supplied by your proxy:

```sh
cp remote/.env.example remote/.env
```

```dotenv
BUILDER_GATEWAY_ORIGIN=https://builder.example.com
BUILDER_GATEWAY_AUTH_HEADER=X-Authenticated-User
COMPOSE_FILE=compose.yaml
```

Start the gateway from the `remote` directory:

```sh
cd remote
docker compose up -d
```

The service listens on container port 8080, publishes it on loopback for a host-side proxy, and keeps its device record in the `builder-gateway-data` volume. It runs as an unprivileged user with `no-new-privileges` and has no host or Docker-socket mount. Add `proxy-network.yaml` when the proxy runs in Docker on an existing external network.

The gateway requires the configured identity header, binds the paired computer to that identity, and rejects other signed-in users. Configure your proxy's roles or user allowlist to decide who may initially claim it. Pangolin forwards `Remote-User` by default; other proxies may use another header name.

For a reverse proxy with another identity header, set `BUILDER_GATEWAY_AUTH_HEADER` to that header name. `BUILDER_GATEWAY_AUTH_HEADER=none` is intended only for a loopback-bound local test.

Release tags publish the image as `ghcr.io/j-reed700/builder-gateway`. A source checkout can build the same image by adding the opt-in build override:

```sh
docker compose -f remote/compose.yaml -f remote/compose.build.yaml build builder-gateway
```

## Pair a computer

Open `BUILDER_GATEWAY_ORIGIN` and sign in through your proxy. The dashboard shows **Connect your computer** while the host is offline. Click **Generate connect command**, open a terminal in the project you want Builder to control, and run the command it displays:

```sh
cd /path/to/project
builder remote connect https://builder.example.com --code 64_CHARACTER_CODE
```

Invitations expire after ten minutes and are consumed by one device identity. If the acknowledgement is lost, the same device can retry the code during that window and receive the same credential. A different device cannot reuse it.

After enrollment, the host saves a gateway-specific credential under `remote-gateways/` in the Builder home directory. On Unix, the directory is mode 0700 and credential is mode 0600. Future starts omit `--code`:

```sh
builder -C /path/to/project remote connect https://builder.example.com
```

The connector keeps itself connected; see [Connection lifecycle](#connection-lifecycle). Reconnection never resubmits an API request.

Generating a new invitation from the same signed-in identity replaces the paired device credential. This is also the current recovery flow if the host credential is lost. One gateway controls one paired computer; the workspace root can contain many projects, and each new chat chooses a subfolder.

## Keep the connector running on Linux

The included installer performs pairing, writes a private environment file, and installs a systemd user service without sudo:

```sh
remote/install-host-service.sh \
  --gateway https://builder.example.com \
  --code 64_CHARACTER_CODE \
  --workspace /path/to/project
```

The service runs `builder remote connect` without keeping the invitation code. Re-run the installer to update the gateway or workspace. Add any environment variables required by model profiles to `~/.config/builder/remote.env`, then restart it:

```sh
systemctl --user restart builder-remote
journalctl --user -u builder-remote -f
```

The installer reports when systemd lingering is disabled. Enable it if Builder should stay online after logout. Remove the service with `systemctl --user disable --now builder-remote`.

## Connection lifecycle

The connector is a small supervisor over three stages, each with its own deadline, so no failure can leave it waiting forever:

| Stage | Deadline | What ends it |
| --- | --- | --- |
| Dial | 10 s for DNS and TCP, 15 s for TLS and the WebSocket upgrade | A proxy that accepts the connection but never answers the upgrade |
| Handshake | 8 s to send hello, 10 s for the gateway's answer | A gateway that never authenticates |
| Link | 50 s without any frame from the gateway | A half-open connection left by a NAT, proxy, or tunnel restart |

While linked, the host pings after 15 s of silence and the gateway pings every 20 s, so a healthy link is never quiet for long. Each outbound frame must be accepted within 30 s, and on Linux `TCP_USER_TIMEOUT` (55 s) plus TCP keepalive bound a write to a peer that vanished. Relayed requests run concurrently, up to 32 at once (the gateway's own cap), so a slow request never delays another or the heartbeat; any request beyond the cap is answered `503` immediately. The gateway applies the same rule from its side: a host silent for 60 s is dropped and shown offline, and its pending requests fail at once.

Every failure is classified once, and only the supervisor acts on the class:

| Class | Examples | Response |
| --- | --- | --- |
| Transient | DNS failure, refused or reset connection, missed deadline, a gateway that closes during the handshake, a handshake or link frame that is not JSON, HTTP 408, 425, 429, or 5xx (a proxy whose tunnel is reconnecting answers 502 to 504) | Wait a random delay between 1 s and a ceiling that starts at 1 s and doubles to 60 s (never less than 1 s). `Retry-After` replaces that delay, floored at 1 s and capped at 5 min; the attempt still counts toward the doubling. |
| Misconfigured | Redirect to a login page, 401, 403, 404, other 4xx, TLS validation, a message of a shape this version does not know during the handshake (a gateway speaking another protocol) | Wait between 15 s and a ceiling that starts at 15 s and doubles to 5 min, and say what to check. The fix happens elsewhere and is picked up without a restart. |
| Rejected | The gateway refused the saved device credential, or closed the link with an error | Retry on the slow schedule; after three refusals in a row with no successful authentication between them, exit with status 78 and the status line `Rejected by the gateway; re-pair this computer`. |
| Fatal | Invalid pairing code, an incompatible protocol version or host identity, a credential that cannot be saved, an invalid gateway URL, a gateway message over the wire limit | Exit with status 78 at once; the status line and error name the actual cause. Only a rejected device or pairing code needs re-pairing. |

Once the link is established, a message of an unknown shape (one a newer gateway added) is ignored rather than dropping the link; only a frame that is not JSON ends it.

A link that stayed up for 30 s resets the backoff, so a nightly proxy restart reconnects within about a second instead of inheriting the previous day's delay.

Under systemd the connector reports `READY=1`, a one-line `STATUS=` describing what it is doing, and watchdog pings. It only pings while the current stage is within its deadline, so any hang that escapes the timeouts above is killed and restarted within `WatchdogSec` (60 s), with a core dump showing where it hung. The unit never stops restarting (`StartLimitIntervalSec=0`) except on status 78 (`RestartPreventExitStatus=78`), where retrying cannot help.

## Model and settings overrides

The global `--model`, `--base-url`, `--set KEY=VALUE` and `--pipeline KEY=VALUE` flags work with `builder remote` and `builder remote connect`; they are validated at startup and are never saved. Where they apply depends on what they describe:

- **Endpoint-bound overrides** apply only to the profile the host was started on (`--profile NAME`, or the default profile): `--model`, `--base-url`, and the `--set` keys `model`, `base_url`, `api`, `context_tokens`, `max_output_tokens`, `stream_usage` (a server capability), `reasoning_history` (model-specific), `completion.*` (sampling) and `extra_body.*`. A chat that selects another profile keeps that profile's own endpoint, credentials, model and sampling, so a local `--base-url` never receives a cloud profile's API key.
- **Behavior overrides** apply to every profile: the remaining `--set` keys (`stream`, `tools`, `auto_compact`, `compact_at_percent`, `max_attempts`, the timeouts) and every `--pipeline` setting, since they describe how this host drives any model.

`--profile` also fixes the profile for every chat. A chat saved on another profile runs on the fixed one, without the overrides it saved there, as `builder resume --profile` would resume it, and its record moves to the fixed profile at its next run. The profile list shows the effective model for each profile.

Chats started through the browser load skills and MCP servers through the same trust-gated loader as the terminal. A workspace's `.builder/mcp.json` is honored only when the workspace is in the user config's `trusted_workspaces`; otherwise it is ignored, never spawned, and the run's notices say so.

## Chats: runs, settings, approvals and undo

### `/api/run` fields

Besides `request_id`, `session`, `operation`, `profile`, `workspace` and `approval`:

- `model`: a model for the chat, in the grammar of `/model` on the chat's own profile. It is saved as the chat's `model` override. A `<profile>/<model>` that names another profile is a 400; use `switch_profile`.
- `overrides`: `["key=value", ...]`, saved with the chat. Keys that are refused (below) are a 400 that names the key, and nothing is created or saved.
- `plan_mode`: `true` or `false` turns plan mode on or off from this run on, as `/plan on` and `/plan off` do; while it is on, writes and shell execution are blocked. Left out, the chat keeps the plan mode it has, as a terminal message does, and `auto_execute` turns it off. Where routing stands after a run, plan mode included, is saved with the chat (as the terminal saves it), so `builder resume` continues from there.
- `auto_execute`: start the automated Implement and Review workflow, as `/plan execute --auto` does (400 with `plan_mode`). The workflow is saved with the chat's routing: a `retry` goes on with a paused one, also after a host restart, and a new message ends it. A background subagent report delivered by the host does not.
- `approval` tightens or keeps the host's mode for this run and is not saved with the chat. A chat started in the terminal with `--approval read-only` is locked: its runs are read-only whatever `approval` asks, and the run's `approval_mode` says so.

A saved chat runs on its own profile. Sending a different `profile` for it is a 400 that points to `switch_profile`. A run whose routing left the chat's endpoint (a role on another profile, or a fallback after the primary kept failing) makes the profile it ended on the chat's, as a terminal session follows its run: the chat's overrides and session grants end with the old endpoint, and its next run starts there. A chat that cannot follow (that profile no longer loads, say) stays where it was, and the run's notices say why.

Every chat change and every run is carried out by the same session service the terminal uses (`builder_app::session::Session`), loaded from the chat's record for each request, so a chat follows the terminal's rules for each.

### Subagents

- `GET /api/sessions/{id}/subagents` returns `{"subagents": [...]}`: this host's live subagents for the chat, then the recorded ones. When no process holds the chat, a subagent still recorded as running was cut short by a restart: it is marked failed (`Interrupted: …`) before the list is read.
- `POST /api/sessions/{id}/subagents/{subagent_id}/stop` returns 200 `{"stopped": bool}`; `false` means no live subagent matched.
- `POST /api/sessions/{id}/subagents/{subagent_id}/message` sends a follow-up message to a subagent's child session.

A background subagent's report reaches its chat as a follow-up run once the chat is idle. A chat that is running, archived, or paused on a turn (waiting for `retry`, `cancel`, `rewind` or a new message after an interruption) keeps its reports queued: a report is not the instruction a paused turn waits for. One delivery runs per chat at a time, carrying as many reports as fit one message. A follow-up refused for now (the chat is running, held by another Builder process, paused or archived, or the host is at its run limit) puts its reports back; one refused for good (the chat's profile cannot chat, the run could not start) leaves them undelivered in the store, for the chat's next run. A report is marked delivered with its follow-up message, under the chat's lock, so a report that was not delivered when the host stopped, and an interruption notice for a background subagent the stop cut short, are delivered the next time the chat runs or its subagents are listed. A subagent another Builder process still runs is left running, not marked interrupted. A delivery leaves plan mode and an automated workflow as they stand.

### Remote override rule

A remote client may drive and tune the model of its own chat, never choose where requests go. Settings fall into three scopes. The settings that **drive any model** (`stream`, `tools`, compaction, timeouts, retries, `pipeline.*`) and the settings **tuned for one model** (`temperature` and the other sampling keys, `reasoning_effort`, `reasoning_budget_tokens`, `context_tokens`, `max_output_tokens`, `stream_usage`, `reasoning_history`) are accepted. **Destination** keys are refused with a 400 naming the key, whichever route carries them: `base_url`, `api`, `api_key_env`, `headers.*`, `env_headers.*`, `extra_body.*`, and the `completion` shortcut. So are keys that name nothing known. The one named exception among the Destination keys is role routing (below). The host's own `--model`, `--base-url` and `--set` flags always win over a chat's overrides.

The profile and overrides of a chat are stored with the chat, written and read under its session lock, so `builder resume` and a host restart see the same state.

### `GET /api/sessions/{id}` and `POST /api/sessions/{id}`

`GET` adds `id`, `title`, `profile`, `model` (the effective model), `overrides` (`[{"key","value"}]`, header values redacted), `override_warnings` (what restoring the saved overrides dropped, worded as the terminal prints it on resume), `archived`, `tip`, `approval_locked` (the chat was started `--approval read-only`, so every run is read-only), `plan_mode` (as the chat's last run left it) and `todos` (the saved todo list, or `null`, so a reload shows it before a run's snapshot does) to the existing fields. `profile_error` appears instead of `model` when the profile no longer resolves.

`POST` takes an `action`. A chat that is running answers every one with 409.

| action | fields | result |
|---|---|---|
| `rename`, `archive`, `cancel` | as before | as before |
| `rewind` | `expected_tip`, `restore_files` (default false), `confirm?` | `{"rewound","draft","uncertain","restored","tip"}`. The terminal's `/rewind`: the last turn is taken back and its prompt returned as `draft` (`null` over 64 KiB; it stays saved for the host's CLI). With `restore_files`, the files the turn changed are restored as undo restores them, under the same ceiling (below). |
| `clear` | `expected_tip` | `{"cleared","archived","uncertain"}`. The terminal's `/clear`: the conversation is archived and a fresh one starts in the same chat, which keeps its profile, overrides and plan mode. The chat's session grants end. Archived messages stay readable with `include_archived`. |
| `set_overrides` | `model?`, `set?`, `unset?`, `clear?` (applied in that order) | the `GET` body |
| `switch_profile` | `profile`, `model?` | the `GET` body. The terminal's `/profile`: another profile is taken whole (the chat's overrides are cleared and its session grants end), while the chat's own profile on the server it was on is reloaded and keeps both. Where routing stands is kept, with the phase starting again on the new profile. Unknown profile 404, non-chat profile 400, and a profile whose `routing.small` cannot be resolved 400. |
| `escalate` | none | `{"profile","model","overrides_cleared"}`. The router's `/escalate` decision: a move to another endpoint takes the target profile whole and clears overrides and grants (`overrides_cleared: true`); a model swap on the same endpoint keeps both, and the reviewer's model is the routing's, not an override, so the chat's next run takes the review up on it. Nothing to escalate to, and a chat already escalated, are 409 with the reason; a reviewer on another profile than the host fixes is 403. |
| `undo` | `expected_tip`, `turns` (default 1, at most 100), `restore_files` (default false), `confirm?` | `{"undone","restored","tip"}` |

**What the ceiling gates.** The `--approval` ceiling gates mutation of the workspace, schedules and memories, nothing else. Renaming, archiving, cancelling, clearing and rewinding a chat (without `restore_files`), changing its overrides, `switch_profile` and `escalate` stay available under `read-only`: they touch no workspace file. A profile move can send later chat content to another endpoint, but only one the host's own configuration lists, and a switch still passes the same check (`Config::check_run`) a run does. A host that must not do that fixes the endpoint profile with `--profile`. The `ask` confirmation on undo and rewind is a guard against a mis-click in the browser, not a boundary: whoever holds the token is the user and may send `confirm: true` at once.

**Overrides.** `model` is chosen only through the `model` field (its `profile/model` grammar is checked); `set: ["model=..."]` is 400. Each `key=value` is at most 4 KiB, a model name at most 256 bytes, and `set` and `unset` together at most 32 per request. Values go through the same validation `/set` uses, so `pipeline.*` budgets and the like keep their ranges. `pipeline.*` is deliberately settable remotely, including the quality gates (`completion_gate`, `verification`, `review`): they describe how the host drives a model, and the token holder is the user.

**Role routing.** `routing.planner`, `routing.implementer`, `routing.reviewer`, `routing.small` and `routing.escalate_on_stall` are settable through `set_overrides`, for the chat's own session only (the host's config.toml is never written remotely; `/routing save` is terminal-only). This is safe for the reason `switch_profile` is: a role target can only name a profile the host's own config lists, so a client reaches no endpoint, credential or header it could not already reach. A target the router's admission would refuse (the same `Stack::admission` every proposed move passes: references must resolve), or that names an unknown profile, is answered with a 400 naming the key and the reason, and is not stored. `GET /api/sessions/{id}/routing` returns `{"profile","roles":[{"role","key","target","profile","model","refusal"}],"escalate_on_stall","targets":[{"profile","models"}]}`: the router's own table, with `refusal` set when a stored target is now refused, and the profiles and known models a client may offer. The web settings dialog shows it as a Role routing section.

**Page and token.** The token is stored in the browser's `localStorage` when the user asks to remember it; the page's CSP (`script-src 'self'`) is the defence. The `Host` header is not checked, because the token cannot be read from another origin and a check would break reverse proxies that rewrite it.

### Undo, rewind and the host ceiling

Undo and rewind restore files under the same rules.

| host `--approval` | without `restore_files` | with `restore_files` |
|---|---|---|
| `read-only` | allowed | 403 |
| `ask` | allowed | 409 `{"error", "needs_confirmation": true, "files": [...]}` until the request is repeated with `confirm: true`; then it restores |
| `trust` | allowed | restores |

`files` lists only the files a restore would change or delete, compared with what is on disk now. When none would change, `ask` needs no confirmation. A chat started `--approval read-only` (its `approval_locked` is true) is read-only on every host: undo or rewind with `restore_files` is 403 for it too.

### Approvals

`GET /api/status` shows a pending `approval` as `{"id","tool","description","grant"}` and a `usage` object (`prompt_tokens`, `completion_tokens`, `cached_tokens`, `tok_per_sec`, each possibly `null`).

`grant` is `null` when the policy offers no session grant, and the card must say what it would grant, in the policy's words:

- shell: `` `cargo test` with any arguments `` for a program that can be grouped, or ``exactly `<command>` `` for everything else. Interpreters, shells and wrappers (`python`, `bash`, `env`, `sudo`, `xargs` and the like), commands with a leading flag or a code-running subcommand, and compound commands are never offered a prefix. A compound command is offered no grant at all.
- any other tool: ``every `write_file` call at write risk``.

`POST /api/approval` takes `{"run_id","approval_id","allow","scope"}`. `scope` is `once` (the default) or `grant`. `grant` is a 400 unless the pending approval offered one, and `allow: false` ignores `scope`.

Session grants are kept in the host's memory only, one policy per chat, and do not survive a host restart. They end when the chat switches profile, when an escalate crosses to another endpoint, when the chat is archived or deleted, and when a run moves to another endpoint. They last across runs of the same chat otherwise. `[permissions]` allow lists and asks apply as in the terminal, and `read-only` is never overridden by a grant.

## Direct local mode

The original direct interface remains useful for a browser on the same computer:

```sh
builder -C /path/to/project remote
```

Open `http://127.0.0.1:7432`, read the token file path Builder prints, and paste that token into the page. Direct mode binds to loopback by default. `--listen` and `--origin` remain available for explicitly managed private proxy setups.

## Browser behavior and permissions

The web interface manages saved chats, folders below the workspace root, profiles, drafts, live output, approvals, pause/retry, rename, archive/restore, rewind and undo (each restoring the turn's files where the host and the chat allow it; a rewind can keep them, as `/rewind --keep-files` does), clear, explicit compaction, and transcript export. It supports up to four concurrent chats. A session already open in another Builder process remains locked.

The host's configured `--approval` mode (`read-only`, `ask`, or `trust`) is a hard ceiling that no browser or API request can raise. Each run may keep the host's mode or tighten it (for example, `trust → ask → read-only`), while attempts to escalate (such as requesting `trust` from a host started with `--approval ask`) are rejected with HTTP 403, and a mode that does not exist (anything other than `ask`, `read-only` or `trust`) with HTTP 400. Gateway ownership authenticates access; it is not an operating-system sandbox. Tool processes use the account running Builder.

The configured proxy identity is required for every browser API request. Browser mutations also require the exact configured gateway Origin. The connector route accepts only the versioned Builder wire protocol, limits messages and request concurrency, and authenticates credentials in constant time. Pairing and device secrets are never placed in gateway logs by Builder.

## Files, attachments, schedules and diagnostics

Every route below sits behind the same token, origin and body-limit layer as the rest of `/api/*`, and `workspace` is always a folder relative to the host root (as `GET /api/folders` returns it; omitted means the root). A hidden folder, such as a worktree under `.worktrees`, is accepted only when a saved chat already works there; start that chat in the terminal. Every error, including a malformed body, a wrong content type, an oversized body or an unknown query field, is `{"error": "..."}`. A chat that is missing, malformed or outside the root is 404 on every route. Paths in errors are relative to the folder, or `~` for the host's home, never absolute.

**File policy.** One policy serves `GET /api/files`, `GET /api/file` and run attachments. A path is served only when none of its components inside the chat's folder starts with a dot (so no dotfiles, `.git` or `.builder`), it is not a sensitive path (the list agent file tools use: `.env*`, SSH and cloud credentials, `.docker/config.json`, `.kube/config`, `*.tfvars`, Terraform state, `.vault-token`, `.config/gh/hosts.yml`, `.builder/config.local.toml`, `.builder/hooks.toml`, `.builder/mcp.json`, keys and certificates), and it stays inside the chat's folder and is still visible after symlinks are followed. The opened file handle is checked against the resolved path, so a link swapped in after the check cannot lead outside. Builder's own configuration directory is never served. Files that the `.gitignore`, `.ignore` and `.git/info/exclude` of their repository or the global git excludes list are neither listed nor read (a chat in a nested repository or worktree follows its own rules, not those of the repository around it), a regular file with more than one hard link is refused (a second name may point outside the folder), and a FIFO, socket or device is refused without being opened. A NUL byte or other malformed path is 400. Redaction is a pattern match on common secret shapes, not a secret scanner: do not expose a folder that holds secrets in files these rules do not cover.

- `GET /api/files?workspace=&path=` returns `{"path", "entries": [{"name", "kind": "file"|"dir", "size"}], "truncated"}`, directories first, then by name. It lists nothing the reader would refuse.
- `GET /api/file?workspace=&path=` returns `{"path", "content", "truncated"}`; content is cut at 64 KiB. A hidden or sensitive path, or a link that leaves the folder, is 403; a missing path 404; a path that is absolute or climbs with `..` 400; a binary file (a NUL byte or invalid UTF-8) 413.

**Attachments.** `POST /api/run` accepts `attachments: ["relative/path", ...]` (at most 16 paths, message operations only), read under the file policy relative to the chat's folder. They total at most 256 KiB, counted as raw bytes read before redaction (a redacted file can only grow, so it cannot get past the cap); more is 413 and nothing is created, and no file is truncated. The saved user message is the prompt alone. The files go to the model as a context block with every request of that turn, in code fences longer than any run of backticks inside the file, and with no later turn. The transcript, the export and the draft a rewind returns show the prompt only; rewinding the turn drops its files.

**Picture attachments.** An attached path whose bytes (not its name) are a PNG, JPEG, GIF or WebP is sent to the model as an image instead of text, under the same file policy, so it must be inside the chat's folder. Each image is at most 5 MiB and a message's images total at most 20 MiB and 20 images; more is 413 and nothing is created. The text allowance above does not count them. Pictures go through the same store and request path as the terminal's `/image`: the bytes are stored once, the saved user message carries a reference, and a server that rejects images gets one retry with text markers and is not sent them again in that chat. The transcript (`GET /api/sessions/{id}/messages`) shows them as an `images` list on the user message, each with `name`, `media_type`, `bytes` and, when known, `width` and `height`, never the bytes; the web client lists them by name, size and dimensions. Uploading a picture from the browser's own device is not supported.

**Schedules.** A schedule outlives the browser and runs unattended, so every change is checked against the host's `--approval` ceiling: `read-only` refuses create, pause, resume and delete with 403; `ask` and `trust` allow them. A schedule runs with its own `access`, which every schedule body shows: resuming one whose `access` is `trust` is 403 unless the host itself is `trust`. Listing stays open.

- `GET /api/schedules?workspace=` lists the schedules at or below that folder (the host root when omitted), with `cadence`, `prompt`, `profile`, `workspace`, `next_due`, `state` and `last_status`.
- `POST /api/schedules` takes `{"request_id": "<uuid>", "workspace"?, "cadence", "prompt", "profile"?}`. The cadence uses the grammar of `builder schedule add`, written as one string with a required keyword: `every 30m`, `in 20m`, `at 2026-10-01T09:00:00-05:00`, or `cron 0 9 * * 1-5 [America/Chicago]` (five fields, then an optional IANA timezone, UTC by default). A bare `30m` or bare cron expression is 400. The profile must be configured, support chat, and pass the same check a run does; the schedule is read-only with a 30-minute timeout. A folder holds at most 50 schedules and the host at most 200 in all (409 above either; the one-minute floor on a cadence stays, so cost is bounded by the total). A `request_id` repeated with a different cadence, prompt, folder or profile is 409 rather than answering with the first body. `request_id` is remembered durably: repeating it returns the original schedule with 200, creating nothing, even after a restart or after the schedule was deleted; a new schedule is 201.
- `POST /api/schedules/{id}` takes `{"action": "pause"|"resume"|"delete"}` and returns the schedule, or `{"deleted": true}`. A schedule outside the host root, or a deleted one, is 404.

**Diagnostics.** `GET /api/diagnostics` returns `{"checks": [{"name", "status": "ok"|"warn"|"fail", "detail"}]}`, built by the function that builds `builder doctor`'s configuration, storage, profile, workspace and extension lines (no model probes). MCP servers appear as `mcp server <name>` with the program name only, never its path or arguments. A configuration or extension file that fails to load is a `fail` check. The endpoint URL and storage path stay on the host, and the host's home and configuration paths appear as `~`.

## Failure and recovery rules

- The browser and gateway never replay a POST. If the gateway loses the host before receiving its acknowledgement, it returns an explicit uncertain-result error and tells the user to inspect the chat.
- Builder commits the user message before inference and retains its existing request-ID deduplication, session locks, approval binding, tool claims, and uncertain-execution handling.
- Reconnecting only restores the transport and reads status. It does not resume an unfinished turn or repeat a tool.
- Gateway requests are limited to 128 KiB, responses to 8 MiB, pending requests to 32, and a twelve-second relay deadline. The host keeps its own stricter per-operation bounds.
- A browser disconnect leaves accepted host work running. Use **Pause run** to request cancellation.
- Original and rewound conversation rows remain in SQLite. Display and export limits produce explicit errors rather than deleting history.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| Dashboard says the host is offline | Run `systemctl --user status builder-remote` on the paired computer: its `Status:` line says what the connector is doing and why the last attempt failed. Without the service, start `builder remote connect` and read its terminal. |
| Service is `failed` with status 78 | The connector stopped because retrying cannot help; `systemctl --user status builder-remote` names the cause. Most often the gateway refused this computer's credential because it was paired again elsewhere: generate a connect command on the dashboard and re-run the installer with the new code. |
| Connector reports HTTP 502, 503, or 504 | The proxy cannot reach the gateway yet, usually while its tunnel client reconnects. No action is needed; the connector retries on its own. If it persists, check the tunnel client and the gateway container. |
| Connector reports a redirect, 401, or 403 | Exempt only `/api/gateway/connect` from interactive login; the rest of the site should remain authenticated. The connector picks up the fix within five minutes, or restart the service to retry at once. |
| Dashboard receives 401 | Confirm the proxy forwards the identity header named by `BUILDER_GATEWAY_AUTH_HEADER`. |
| Dashboard says another user owns the gateway | Sign in with the identity that paired it, or remove the gateway data volume only if you intend to erase enrollment. |
| Pairing code is rejected | Generate a fresh command; codes expire after ten minutes and cannot enroll a second device identity. |
| Send reports an uncertain result | Inspect status and durable chat history. Do not resubmit until you know whether Builder accepted the original request. |
| Session is already open | Exit the terminal conversation or other Builder process that holds its lock. |
| Model credentials are missing in the service | Add the profile's required environment variables to `~/.config/builder/remote.env` and restart the service. |

Stopping the gateway container does not delete its named volume. `docker compose down -v` removes the saved gateway enrollment and requires pairing again; it never touches the host workspace or Builder database.

## Gateway endpoints

| Route | Purpose |
| --- | --- |
| `GET /healthz` | Container health probe; returns no private state. |
| `GET /api/gateway/status` | Authenticated browser view of paired and connected state. |
| `POST /api/gateway/invitations` | Creates a ten-minute, single-device pairing command for the authenticated identity. |
| `GET /api/gateway/connect` | WebSocket upgrade for the Builder host; bypasses interactive SSO and requires protocol credentials. |
| `/api/*` | Authenticated, bounded relay to the connected host's existing remote API. |

The direct host API retains its existing routes and response contracts. A successful `POST /api/run` returns 202 after the host accepts it. Transport errors are never an idempotency guarantee.

## Memory

Remote memory is project scope only. `GET /api/memories?workspace=<folder>&query=<text>` lists the active notes for that folder (omitted means the host root; the folder must be inside it). With `query` it runs the same search as `builder memory search`.

```json
{"memories": [{"key": "...", "kind": "finding", "text": "...", "pinned": false,
  "evidence": "file", "confidence": 0.4, "created_at": "RFC3339"}]}
```

A plain listing marks `stale` with the same check a search uses. `kind` is `finding` or `preference`; `evidence` is the strongest stored evidence kind (`file`, `command`, `user`) or `null`; `confidence` is the decayed value consolidation prunes by.

`POST /api/memories` takes `{"workspace"?: "...", "action": "pin" | "unpin" | "forget", "key": "..."}` or `{"action": "consolidate"}`. Pin, unpin and forget return `{"key": "...", "done": true}`; consolidate returns `{"report": {"scanned", "merged_duplicates", "pruned_stale", "pruned_capacity", "preserved_pins"}}`. An unknown key is 404, bad input 400. Every change is a `Mutation::Memory` under the host's `--approval` ceiling: a `read-only` host answers 403.

`@user` preferences are never listed, changed or forgotten remotely (a key that exists only as a preference is a 404), and there is no remember action: project notes are written by the agent with evidence, and a client cannot plant a preference that would follow the user into other workspaces.
