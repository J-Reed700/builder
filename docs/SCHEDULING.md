# Scheduling

Buildog can run a prompt once, at an interval or on a cron schedule. Each run is a
normal session you can open later.

## Add a task

```text
/schedule every 30m Summarize recent changes
/schedule in 20m Check the build
/schedule at 2026-10-01T09:00:00-05:00 Prepare the release notes
```

```sh
buildog schedule add --cron '0 9 * * MON-FRI' --timezone America/Chicago \
  --name "Morning review" "Review recent commits"
```

| Option | Example | Runs |
| --- | --- | --- |
| `--every` | `90m`, `2h`, `1d` | Repeatedly, at least a minute apart |
| `--in` | `20m` | Once, after a delay |
| `--at` | `2026-10-01T09:00:00-05:00` | Once, at a time |
| `--cron` | `'0 9 * * MON-FRI'` | On a cron schedule, in `--timezone` (default UTC) |

Manage tasks with `list`, `show`, `history`, `pause`, `resume`, `run` and `delete`,
followed by the start of the task's ID.

## Run the daemon

Tasks only run while the daemon does:

```sh
buildog daemon           # keep running
buildog daemon --once    # run one due task and exit
```

To start it at login, generate a service file. Use the same `--home` as for the
tasks, if you set one.

macOS:

```sh
buildog daemon --service launchd > ~/Library/LaunchAgents/ai.buildog.scheduler.plist
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/ai.buildog.scheduler.plist
# stop: launchctl bootout "gui/$(id -u)" ~/Library/LaunchAgents/ai.buildog.scheduler.plist
```

Linux:

```sh
mkdir -p ~/.config/systemd/user
buildog daemon --service systemd > ~/.config/systemd/user/buildog-scheduler.service
systemctl --user daemon-reload
systemctl --user enable --now buildog-scheduler.service
loginctl enable-linger "$USER"    # keep running after logout
```

If your profile reads an API key from the environment, set it for the service too.

## What a task may do

Tasks can only read, unless you add them with `--allow-writes`. Use a separate
checkout for those, so they don't collide with your own edits. MCP servers and skills
are not loaded, `allow` rules don't apply, and anything that would ask is refused. A
task that can only read isn't offered the tools it couldn't use, and its answer says
what it couldn't do.

A task stops after 30 minutes, or `--timeout SECONDS`.

## Results

| Result | Meaning |
| --- | --- |
| `succeeded` | Finished, and its checks passed |
| `unverified` | Finished without checks to prove it, which is normal for a report |
| `failed`, `blocked`, `interrupted` | Something went wrong, and the task is paused |

Look at the session, then use `resume` or `run` to continue. If the computer was
asleep, missed runs become a single run. Pausing or deleting a task doesn't stop a
run in progress.
