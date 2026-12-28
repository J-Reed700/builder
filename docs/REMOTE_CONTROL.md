# Remote control

[README](../README.md) · [Quick start](../remote/README.md)

Builder Gateway is the public relay for a Builder process running on your machine. Your computer opens an outbound WebSocket to the gateway—no container needs access to your host filesystem, SQLite database, model credentials, or Docker socket.

```text
Browser ──HTTPS──> reverse proxy / tunnel ──HTTP──> Builder Gateway (:8080)
                                                          ▲
                                                          │ outbound WSS
                                                          │
                                                 Builder host process
                                                 workspace · model · SQLite · tools
```

---

## Reverse-proxy contract

Works behind Caddy, Nginx, Traefik, HAProxy, Pangolin/Newt, or any authenticated tunnel. Your proxy must:

- Terminate HTTPS and forward HTTP + WebSocket upgrades to port `8080`.
- Authenticate browser routes and set `BUILDER_GATEWAY_AUTH_HEADER` to a stable user identity (stripping any client-supplied value).
- Exempt `/api/gateway/connect` from interactive browser login (Builder authenticates it with a one-time pairing code or saved 256-bit device credential).
- Set `BUILDER_GATEWAY_ORIGIN` to the exact browser origin (no path or trailing slash). Never expose port `8080` directly to the internet.

### Spoofing protection on shared networks

When running on a shared Docker network, set one or both of:

- `BUILDER_GATEWAY_PROXY_SECRET` — shared secret (>= 16 bytes, no leading/trailing whitespace; gateway refuses to start otherwise) sent by your proxy in `X-Builder-Proxy-Secret` (override header name with `BUILDER_GATEWAY_PROXY_SECRET_HEADER`).
- `BUILDER_GATEWAY_TRUSTED_PROXIES` — comma-separated peer IPs, CIDRs, or `loopback`.

If either is set, browser API requests failing the check return `403`. Without either, the gateway logs a startup warning.

---

## Deployment

### Standalone Docker Compose

```sh
cp remote/.env.example remote/.env
```

```dotenv
BUILDER_GATEWAY_ORIGIN=https://builder.example.com
BUILDER_GATEWAY_AUTH_HEADER=X-Authenticated-User
COMPOSE_FILE=compose.yaml
```

```sh
cd remote && docker compose up -d
```

Binds `127.0.0.1:8080` by default and persists enrollment in the `builder-gateway-data` volume (runs unprivileged, `no-new-privileges`). Add `proxy-network.yaml` with `BUILDER_PROXY_NETWORK=<name>` if your proxy lives on an external Docker network. `BUILDER_GATEWAY_AUTH_HEADER=none` is for loopback-only local testing.

To build from source instead of pulling `ghcr.io/j-reed700/builder-gateway:latest`:

```sh
docker compose -f remote/compose.yaml -f remote/compose.build.yaml build builder-gateway
```

### Pangolin / Newt stack

Put `BUILDER_GATEWAY_ORIGIN=https://builder.example.com` and `BUILDER_DOMAIN=builder.example.com` in your existing Newt stack's `.env`, then merge:

```sh
docker compose \
  -f compose.yml \
  -f /path/to/builder/remote/compose.yaml \
  -f /path/to/builder/remote/pangolin-labels.yaml \
  up -d builder-gateway
```

`pangolin-labels.yaml` configures Pangolin SSO and exempts only `/api/gateway/connect`. If Newt runs on a separate network, pass `BUILDER_PROXY_NETWORK=pangolin-network` and `-f remote/proxy-network.yaml`.

### Local direct mode (no Docker)

```sh
builder -C /path/to/project remote [--listen 127.0.0.1:7432] [--origin URL]
```

Open `http://127.0.0.1:7432` and paste the token from the file path printed at startup.

---

## Pairing and Linux systemd service

1. Open `BUILDER_GATEWAY_ORIGIN`, sign in through your proxy, and click **Generate connect command** (codes expire after 10 minutes and bind to one device).
2. Run the command in your workspace root:

```sh
cd /path/to/project
builder remote connect https://builder.example.com --code CODE_FROM_DASHBOARD
```

After pairing, Builder saves the device credential under `<data-dir>/remote-gateways/` (mode `0600`). Subsequent runs omit `--code`:

```sh
builder -C /path/to/project remote connect https://builder.example.com
```

Generating a new invitation from the same signed-in user replaces the paired device credential (also the recovery flow if a host credential is lost). One gateway controls one host; each new browser chat picks a subfolder under the workspace root.

### Systemd user service (Linux)

Installs without `sudo` and pairs the host:

```sh
remote/install-host-service.sh \
  --gateway https://builder.example.com \
  --code CODE_FROM_DASHBOARD \
  --workspace /path/to/project
```

Put any env vars needed by model profiles in `~/.config/builder/remote.env`, then:

```sh
systemctl --user status builder-remote
systemctl --user restart builder-remote
journalctl --user -u builder-remote -f
```

Enable systemd lingering (`loginctl enable-linger $USER`) if the host should stay connected after logout. Remove with `systemctl --user disable --now builder-remote`.

---

## Connection lifecycle

Each stage has a hard deadline:

| Stage | Deadline | Purpose |
| --- | --- | --- |
| Dial | 10s DNS/TCP, 15s TLS + WS upgrade | Aborts hung proxies |
| Handshake | 8s send hello, 10s gateway reply | Aborts unresponsive gateways |
| Link | 50s without any inbound frame | Detects half-open NAT/tunnel drops |

- **Keepalives:** Host pings after 15s idle; gateway pings every 20s and drops hosts silent for 60s. Outbound writes time out after 30s (`TCP_USER_TIMEOUT = 55s` on Linux).
- **Concurrency:** Up to 32 relayed requests in flight (`503` above cap), 128 KiB request limit, 8 MiB response limit, 12s relay deadline.
- **Systemd integration:** Sends `READY=1`, live `STATUS=` lines, and watchdog pings (`WatchdogSec=60s`). Restarts automatically except on exit status `78`.

### Failure classification

| Class | Examples | Behavior |
| --- | --- | --- |
| **Transient** | DNS/TCP reset, timeouts, `408`, `425`, `429`, `5xx` (e.g. tunnel `502–504`) | Exponential jittered backoff `1s..60s` (honors `Retry-After` up to 5m). Resets after 30s healthy link. |
| **Misconfigured** | Login redirect (`302`), `401`, `403`, `404`, TLS errors, protocol mismatch | Slow backoff `15s..5m` with diagnostic message; recovers automatically once fixed. |
| **Rejected** | Gateway refused saved device credential | Slow backoff; exits `78` after 3 consecutive refusals (`re-pair this computer`). |
| **Fatal** | Invalid pairing code, bad URL, credential write failure, oversized wire frame | Exits `78` immediately with cause. |

---

## Host flags, permissions, and overrides

- **Host approval ceiling:** The host's `--approval` (`read-only < ask < trust`) is a hard ceiling. Per-run `approval` in `POST /api/run` may keep or tighten it; escalation returns `403`. Sessions started in the terminal with `--approval read-only` stay locked read-only (`approval_locked: true`).
- **Host CLI flags:** `--model`, `--base-url`, `--set`, and `--pipeline` work on `builder remote` and `builder remote connect`. Endpoint-bound flags (`--model`, `--base-url`, `api`, `context_tokens`, `max_output_tokens`, `completion.*`, `extra_body.*`, etc.) apply only to the profile/endpoint the host started on; portable flags (`stream`, `tools`, compaction, timeouts, `--pipeline`) apply to all profiles. Passing `--profile NAME` pins every chat to that profile.
- **Remote override rule:** Browser/API clients may tune model behavior (`stream`, `tools`, compaction, timeouts, `pipeline.*`, sampling, `reasoning_effort`, `reasoning_budget_tokens`, `context_tokens`, `max_output_tokens`, `reasoning_history`) and per-session `routing.*` roles (validated against the host's configured profiles). Destination keys (`base_url`, `api`, `api_key_env`, `headers.*`, `env_headers.*`, `extra_body.*`) are rejected with `400`.
- **Workspace trust:** Remote chats load `.builder/mcp.json`, hooks, skills, and project settings only for workspaces trusted in `config.toml`.
- **No automatic replay:** The browser and gateway never retry a `POST`. Duplicate `request_id` UUIDs are rejected for the process lifetime (up to 4,096 runs). A browser disconnect leaves running work active; click **Pause run** to cancel. Up to 4 chats run concurrently.

---

## HTTP API reference

All `/api/*` routes require auth (reverse-proxy identity header through the gateway, or the local bearer token in direct mode). Mutations also require the exact configured `Origin` header. Errors return `{"error": "..."}`.

### Gateway routes

| Route | Purpose |
| --- | --- |
| `GET /healthz` | Health probe (no private state) |
| `GET /api/gateway/status` | Paired and host-connected status |
| `POST /api/gateway/invitations` | Create 10-minute single-device pairing command |
| `GET /api/gateway/connect` | Host WebSocket upgrade (bypasses browser SSO) |
| `/api/*` | Authenticated relay to connected host |

### Host chat & run routes

| Route | Purpose / payload |
| --- | --- |
| `GET /api/status` | Host state, `approval_ceiling`, `approval_locked`, active runs, pending `approval` (`id`, `tool`, `description`, `grant`), and `usage` |
| `GET /api/commands` | Slash-command metadata table for the web palette |
| `GET /api/folders` | Selectable workspace subfolders under host root |
| `POST /api/run` | Start a turn (`202`). Accepts `request_id`, `session`, `operation`, `profile`, `workspace`, `approval`, `model`, `overrides`, `plan_mode`, `auto_execute`, `attachments` (<= 16 paths, <= 256 KiB text; images <= 5 MiB each / 20 MiB total) |
| `POST /api/approval` | Answer pending prompt: `{"run_id", "approval_id", "allow", "scope": "once"\|"grant"}` (grants live in host memory per chat and clear on profile switch, archive, or restart) |
| `GET /api/sessions/{id}` | Session metadata: `profile`, `model`, `overrides`, `override_warnings`, `archived`, `tip`, `approval_locked`, `plan_mode`, `todos` |
| `GET /api/sessions/{id}/messages` | Paginated transcript (supports `include_archived`; images reported as metadata, never raw bytes) |
| `GET /api/sessions/{id}/routing` | Effective role routing table, refusals, and selectable profile/model targets |
| `POST /api/sessions/{id}` | Session actions (`409` while running): see table below |
| `GET /api/sessions/{id}/subagents` | Live and recorded subagents for the chat |
| `POST /api/sessions/{id}/subagents/{sid}/stop` | Stop a live subagent (`{"stopped": bool}`) |
| `POST /api/sessions/{id}/subagents/{sid}/message` | Send a follow-up message to a subagent's child session |

#### `POST /api/sessions/{id}` actions

| `action` | Fields | Behavior |
| --- | --- | --- |
| `rename`, `archive`, `cancel` | title / flag | Rename, archive/restore, or cancel pending turn |
| `rewind` | `expected_tip`, `restore_files?`, `confirm?` | Archive last turn, return `draft` (null if > 64 KiB); optional file restore |
| `undo` | `expected_tip`, `turns?` (1–100), `restore_files?`, `confirm?` | Archive last `N` turns; optional file restore |
| `clear` | `expected_tip` | Archive conversation and start fresh in same session (clears grants) |
| `set_overrides` | `model?`, `set?`, `unset?`, `clear?` | Update session model, overrides, or per-session `routing.*` (max 32 ops) |
| `switch_profile` | `profile`, `model?` | Switch profile (clears overrides & grants unless reloading same endpoint) |
| `escalate` | *(none)* | Hand off to `routing.reviewer` (`409` if unconfigured/already escalated) |

*File restore on `undo`/`rewind` with `restore_files: true`:* `read-only` host or `approval_locked` chat → `403`; `ask` host → `409 {"needs_confirmation": true, "files": [...]}` until repeated with `confirm: true`; `trust` host → restores directly.

### Files, schedules, memories, and diagnostics

| Route | Purpose |
| --- | --- |
| `GET /api/files?workspace=&path=` | List non-hidden, non-ignored, non-sensitive entries inside workspace |
| `GET /api/file?workspace=&path=` | Read UTF-8 file (capped at 64 KiB; `403` hidden/sensitive/symlink escape, `413` binary) |
| `GET /api/schedules?workspace=` | List schedules at or under workspace |
| `POST /api/schedules` | Create read-only schedule (`request_id`, `workspace?`, `cadence`, `prompt`, `profile?`). Cadence requires keyword (`every 30m`, `in 20m`, `at <rfc3339>`, `cron <5-fields> [tz]`). Caps: 50/folder, 200/host. `read-only` host → `403`. |
| `POST /api/schedules/{id}` | `{"action": "pause"\|"resume"\|"delete"}` (`resume` on a `trust` schedule requires a `trust` host) |
| `GET /api/memories?workspace=&query=` | List or search **project notes only** (`@user` preferences are never exposed remotely) |
| `POST /api/memories` | `{"workspace"?, "action": "pin"\|"unpin"\|"forget", "key"}` or `{"action": "consolidate"}` (`read-only` → `403`) |
| `GET /api/diagnostics` | Non-probing `doctor` checks (config, storage, profile, workspace, extensions; paths shown relative or `~`) |

**File policy** (shared by `/api/files`, `/api/file`, and run attachments): blocks dotfiles (`.git`, `.builder`, `.env*`), sensitive credential paths (SSH/cloud/kube/docker/terraform/keys), gitignored files, symlinks escaping the folder (verified via open fd), multi-hardlink files, and FIFOs/devices.

---

## Troubleshooting

| Symptom | Fix |
| --- | --- |
| Dashboard says host is offline | Run `systemctl --user status builder-remote` (check its `Status:` line) or inspect `builder remote connect` output. |
| Service failed with exit status `78` | Permanent rejection (often re-paired elsewhere). Check `Status:`, generate a new connect command, and re-run pairing. |
| Connector logs `502` / `503` / `504` | Proxy/tunnel reconnecting; connector retries automatically. |
| Connector logs `302`, `401`, or `403` | Exempt only `/api/gateway/connect` from browser SSO. |
| Browser receives `401` | Verify proxy forwards `BUILDER_GATEWAY_AUTH_HEADER`. |
| Browser receives `403` | Check `BUILDER_GATEWAY_PROXY_SECRET` header or `BUILDER_GATEWAY_TRUSTED_PROXIES`. |
| Dashboard says another user owns gateway | Sign in with the user who paired it, or reset with `docker compose down -v` (deletes enrollment only; never touches host data). |
| Pairing code rejected | Codes expire after 10 minutes and bind to one device; generate a fresh one. |
| Send reports an uncertain result | Check chat history/status before resending; do not blindly resubmit. |
| Session already open | Exit the terminal or other Builder process holding that session lock. |
| Missing model credentials in service | Add env vars to `~/.config/builder/remote.env` and restart `builder-remote`. |
