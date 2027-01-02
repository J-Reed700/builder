# Remote control

To set this up, start with [Buildog Remote](../remote/README.md). This page has the
details: proxy requirements, connection behavior, limits and the HTTP API.

```text
Browser ──HTTPS──> your proxy or tunnel ──> Buildog Gateway (:8080)
                                                  ▲
                                                  │ WebSocket opened by your computer
                                                  │
                                             Buildog on your computer
```

The gateway only passes requests on. Your files, model keys and sessions stay on your
computer.

## Proxy requirements

Any proxy or tunnel that supports WebSockets works. It must:

- handle HTTPS and forward requests and WebSocket upgrades to port `8080`
- sign users in, and set the header named in `BUILDOG_GATEWAY_AUTH_HEADER` to a fixed
  user ID, replacing any value the client sent
- let `/api/gateway/connect` through without a login, since Buildog checks a pairing
  code or saved key there

Set `BUILDOG_GATEWAY_ORIGIN` to the address you open in the browser, without a path or
trailing slash. Never expose port `8080` to the internet.

If other containers can reach the gateway, they could fake the user header. Set one or
both of these, and other requests get `403`:

- `BUILDOG_GATEWAY_PROXY_SECRET`: at least 16 bytes, sent by your proxy in
  `X-Buildog-Proxy-Secret` (change the name with `BUILDOG_GATEWAY_PROXY_SECRET_HEADER`)
- `BUILDOG_GATEWAY_TRUSTED_PROXIES`: IP addresses, ranges or `loopback`, separated by
  commas

`BUILDOG_GATEWAY_AUTH_HEADER=none` turns off sign-in. Use it only for tests on your own
machine.

## Pairing

A pairing code works for 10 minutes and for one computer. The computer then saves a key
under `remote-gateways/` in its data directory and doesn't need a code again. If the
key is lost, create a new code. That replaces the old key.

One gateway connects to one computer and belongs to the user who paired it. Each chat
can use a different folder under the workspace.

## Connection lifecycle

Buildog reconnects by itself:

| Problem | What Buildog does |
| --- | --- |
| Network error, timeout, `408`, `425`, `429`, `5xx` | Retries after 1 to 60 seconds |
| Login page, `401`, `403`, `404`, TLS error | Retries after 15 seconds to 5 minutes, and says what to fix |
| Gateway refuses the saved key | Exits with status `78` after three refusals; pair again |
| Invalid code or address | Exits with status `78` |

A connection with no traffic for 50 seconds counts as lost.

## Limits and permissions

- The host's `--approval` is the most a browser can use. A chat can be stricter, never
  looser. A session started in the terminal as `read-only` stays that way.
- `--model`, `--base-url` and similar options apply only to the profile the host
  started with. `--profile NAME` fixes the profile for every chat.
- A browser can change the model, sampling, limits and roles, but not server addresses,
  keys, headers or `extra_body`.
- Project settings, hooks, MCP servers and skills load only in
  [trusted](CLI_GUIDE.md#trusting-a-repository) folders.
- Up to four chats run at once. A run continues if the browser disconnects.
- An approval request expires after two minutes.
- A message is never sent twice automatically. If the browser says a result is
  uncertain, look at the chat before sending again.
- Requests are limited to 128 KiB, a message with its images to 15 MiB, and responses
  to 8 MiB.

The browser can't open hidden files, ignored files, credentials, or links that lead
outside the folder.

## HTTP API

Every `/api/*` route needs sign-in: the proxy's user header through the gateway, or the
token printed by `buildog remote` locally. Requests that change something also need the
exact `Origin`. Errors are returned as `{"error": "..."}`.

### Gateway

| Route | Purpose |
| --- | --- |
| `GET /healthz` | Health check |
| `GET /api/gateway/status` | Whether a computer is paired and connected |
| `POST /api/gateway/invitations` | Create a pairing code |
| `GET /api/gateway/connect` | The computer's WebSocket |

All other `/api/*` requests go to the connected computer.

### Chats

| Route | Purpose |
| --- | --- |
| `GET /api/status` | Running chats, waiting approvals and token use |
| `GET /api/events` | The same as a live stream (local only; the gateway doesn't pass it on) |
| `GET /api/commands`, `/api/profiles`, `/api/models`, `/api/folders`, `/api/override-schema` | What the browser can offer |
| `POST /api/run` | Send a message: `request_id`, `session`, `operation`, `profile`, `workspace`, `approval`, `model`, `overrides`, `plan_mode`, `auto_execute`, `attachments` |
| `POST /api/pause` | Pause a run |
| `POST /api/approval` | Answer an approval: `run_id`, `approval_id`, `allow`, `scope` (`once` or `grant`) |
| `GET /api/sessions/{id}` | A chat's settings and state |
| `GET /api/sessions/{id}/messages` | Its messages, in pages |
| `GET /api/sessions/{id}/timeline` | Its turns, to fork from or go back to |
| `POST /api/sessions/{id}/fork` | Continue in a copy |
| `GET /api/sessions/{id}/routing` | Its roles and the models they can use |
| `POST /api/sessions/{id}` | Change it (see below) |
| `GET /api/sessions/{id}/subagents` | Its subagents |
| `POST /api/sessions/{id}/subagents/{sid}/stop` | Stop a subagent |
| `POST /api/sessions/{id}/subagents/{sid}/message` | Send a subagent a message |

`POST /api/sessions/{id}` takes an `action`. It returns `409` while the chat is running.

| Action | Fields |
| --- | --- |
| `rename`, `archive`, `cancel` | A title or flag |
| `rewind` | `expected_tip`, `restore_files`, `confirm` |
| `undo` | `expected_tip`, `turns` (1 to 100), `restore_files`, `confirm` |
| `clear` | `expected_tip` |
| `set_overrides` | `model`, `set`, `unset`, `clear` |
| `switch_profile` | `profile`, `model` |
| `escalate` | |
| `plan_mode` | `on` |

With `restore_files`, a host in `ask` mode first answers `409` with the list of files.
Send the request again with `confirm: true`.

### Files, schedules and memory

| Route | Purpose |
| --- | --- |
| `GET /api/files`, `/api/files/search`, `/api/file` | List, search and read files (64 KiB at most) |
| `GET /api/changes`, `POST /api/changes/discard` | Show or discard uncommitted Git changes |
| `GET /api/worktrees`, `/api/worktrees/{session}/diff` | Subagents' worktrees and their changes |
| `GET /api/schedules`, `POST /api/schedules` | List or add tasks (read-only tasks; 50 per folder, 200 in all). `runner_active` says whether a daemon is there to run them |
| `GET /api/schedules/preview` | When a cadence would run |
| `POST /api/schedules/{id}` | `pause`, `resume`, `delete`, `update` or `run_now` |
| `GET /api/memories`, `POST /api/memories` | Show project notes, or `remember`, `edit`, `pin`, `unpin`, `forget`, `consolidate`, `remove_stale` |
| `GET /api/mcp/apps`, `/api/mcp/apps/resource`, `POST /api/mcp/apps/call` | Interactive views from MCP servers |
| `GET /api/diagnostics` | The checks from `buildog doctor` that don't contact a model |

## Troubleshooting

| Problem | Fix |
| --- | --- |
| Computer shows as offline | Check the output of `buildog remote connect`, or `systemctl --user status buildog-remote` |
| Service stopped with status `78` | Create a new code and pair again |
| Connecting gives `302`, `401` or `403` | Exempt `/api/gateway/connect` from your proxy's login |
| Browser gets `401` | Your proxy isn't sending the user header |
| Browser gets `403` | Check the proxy secret or trusted proxies |
| Gateway belongs to another user | Sign in as that user, or reset it with `docker compose down -v` (this only removes the pairing) |
| Session already open | Close it in the terminal or the other process |
| Model key missing in the service | Add it to `~/.config/buildog/remote.env` and restart the service |
