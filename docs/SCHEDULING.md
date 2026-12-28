# Scheduling and local automations

Builder can run saved prompts once, on exact intervals, or on a cron schedule. Schedules and run history live in the same SQLite journal as conversations; every execution creates a normal session you can inspect, export, or resume.

## Creating and managing schedules

Inside chat (`/schedule`):

```text
/schedule every 30m Inspect recent changes and summarize anything needing attention
/schedule in 20m Check project status
/schedule add --cron "0 9 * * MON-FRI" --timezone America/Chicago --name "Morning review" "Review recent commits"
/schedule list | show ID | history ID | pause ID | resume ID | run ID | delete ID
```

From the shell (`builder schedule`):

```sh
builder -C /path/to/project schedule add --every 90m \
  --name "Repository review" "Inspect recent commits and report concerns"
builder -C /path/to/project schedule add \
  --cron '0 9 * * MON-FRI' --timezone America/Chicago \
  'Review changes since the last working day'
builder schedule list
builder schedule show ID --json
builder schedule history ID --json
```

Shortcuts (`every`, `in`, `at`) create read-only tasks. IDs accept unique prefixes. Pass `--profile NAME` to bind a profile (profile config reloads at execution time).

### Cadence formats

| Flag | Example | Behavior |
| --- | --- | --- |
| `--every` | `90m`, `2h`, `1d` | Exact interval (`1m` to `1y`), preserving original phase |
| `--in` | `20m` | One-time run after delay |
| `--at` | `2026-10-01T09:00:00-05:00` | One-time run at RFC3339 timestamp |
| `--cron` | `'0 9 * * MON-FRI'` | 5-field cron (0/7 = Sun, 1 = Mon) in `--timezone` (IANA, default `UTC`). Spring DST gaps run at the first valid instant after; fall repeats run once. |

## Running the daemon

Creating a schedule does not start a runner. Run one daemon per Builder home:

```sh
builder daemon          # polls every second, runs one job at a time across all workspaces
builder daemon --once   # runs at most one due/queued job and exits
```

### OS background services

`builder daemon --service` prints a service definition using the current executable's absolute path (never embeds secrets or auto-installs). Use the same `--home` / `BUILDER_HOME` when adding tasks and generating the service.

#### macOS (LaunchAgent)

```sh
mkdir -p "$HOME/Library/LaunchAgents"
builder daemon --service launchd > "$HOME/Library/LaunchAgents/ai.builder.scheduler.plist"
plutil -lint "$HOME/Library/LaunchAgents/ai.builder.scheduler.plist"
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/ai.builder.scheduler.plist"

# Logs: <data-dir>/scheduler.log
# Stop:
launchctl bootout "gui/$(id -u)" "$HOME/Library/LaunchAgents/ai.builder.scheduler.plist"
```

#### Linux (systemd user service)

```sh
mkdir -p "$HOME/.config/systemd/user"
builder daemon --service systemd > "$HOME/.config/systemd/user/builder-scheduler.service"
systemctl --user daemon-reload
systemctl --user enable --now builder-scheduler.service
journalctl --user -u builder-scheduler.service -f

# Stop:
systemctl --user disable --now builder-scheduler.service
```

Enable lingering (`loginctl enable-linger $USER`) if jobs must run after logout. Configure any environment-backed API keys or tool `PATH` entries in your service manager.

## Permissions, status, and recovery

- **Read-only by default:** Jobs cannot edit files or run shell commands unless created with `--allow-writes`:
  ```sh
  builder -C /path/to/dedicated-checkout schedule add --every 2h \
    --allow-writes --timeout 900 'Run the test suite and investigate failures'
  ```
  Use a dedicated checkout for write-enabled jobs so they don't collide with interactive edits.
- **No extensions:** Scheduled runs never load MCP servers, skills, or `[permissions]` `allow_*` lists (`deny_*`, `ask_*`, and `[sandbox]` still apply; `ask_*` refuses because nobody can answer).
- **Deadlines & outcomes:** Default timeout is 30 minutes (`--timeout 1..=86400`), no round cap. History distinguishes:
  - `succeeded` — finished with a verified `research` finish.
  - `unverified` — completed cleanly without objective verification (normal for status reports; recurs normally).
  - `failed` / `blocked` / `interrupted` — unresolved tool failure, denied/uncertain action, timeout, or daemon crash. Automatically **pauses** the schedule until you inspect the saved session and run `schedule resume ID` or `schedule run ID`.
- **Missed ticks:** When the machine wakes from sleep or a job runs long, missed recurring ticks coalesce into a single run rather than queuing a backlog.
- **Pause / delete:** Cancels queued/future runs without killing an active run (stop the daemon to interrupt an active run). Deleted schedules keep their execution history by ID.
- **Locking:** One daemon holds an exclusive OS lock per Builder home; claiming an occurrence and advancing its next timestamp commit in one SQLite transaction. Interrupted claims are never replayed automatically.
