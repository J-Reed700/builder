# CLI guide

- [Commands](#commands)
- [Chat](#chat)
- [Configuration](#configuration)
- [Providers](#providers)
- [Roles, plan mode and failover](#roles-plan-mode-and-failover)
- [Local llama-server](#local-llama-server)
- [Tools](#tools)
- [Permissions](#permissions)
- [Instructions and extensions](#instructions-and-extensions)
- [Context and retries](#context-and-retries)

## Commands

| Command | Purpose |
| --- | --- |
| `buildog` | Start a chat |
| `buildog run PROMPT` | Run one task and exit (`-` reads the prompt from stdin) |
| `buildog resume [ID]` | Reopen a session; `--fork` continues in a copy |
| `buildog sessions` | List saved sessions |
| `buildog export ID [--json]` | Print a session as Markdown or JSON |
| `buildog models [--all]` | List the server's models (`--all`: every profile) |
| `buildog doctor` | Check configuration, storage and the model server |
| `buildog config ...` | Manage profiles and settings (see [Configuration](#configuration)) |
| `buildog local ...` | Manage a [local `llama-server`](#local-llama-server) |
| `buildog trust [PATH]`, `untrust [PATH]` | Allow or stop using a repository's [own settings](#trusting-a-repository) |
| `buildog memory ...` | Manage [memory](MEMORY.md) |
| `buildog schedule ...`, `buildog daemon` | Manage and run [scheduled tasks](SCHEDULING.md) |
| `buildog remote`, `buildog remote connect URL` | Use Buildog in a [browser](REMOTE_CONTROL.md) |
| `buildog acp` | Serve an editor over the Agent Client Protocol (stdin/stdout) |
| `buildog migrate [--dry-run] [--move] [--project [PATH]]` | Copy or move legacy `builder` config, sessions, and project files into Buildog |

Options for any command:

| Option | Purpose |
| --- | --- |
| `-p, --profile NAME` | Profile to use |
| `-m, --model TEXT` | Model, alias or `profile/model` |
| `--pick-model` | Choose from the server's models first |
| `--base-url URL` | Override the server address |
| `--effort LEVEL` | Reasoning effort: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` |
| `--set KEY=VALUE` | Override a setting (repeatable) |
| `--pipeline KEY=VALUE` | Override a pipeline setting (repeatable) |
| `-C, --workspace DIR` | Project directory (default: current) |
| `--approval MODE` | `ask` (default), `read-only` or `trust` |
| `--auto` | Same as `--approval trust` |
| `--max-rounds N` | Stop after this many model calls. Without it, a run stops only when 100 in a row repeat earlier tool calls with the same results |
| `--plain` | Plain line prompt; `NO_COLOR` turns off color |
| `--home DIR` | Keep configuration and data in this directory (or set `BUILDOG_HOME`) |

### Scripting

`buildog run` prints the answer to stdout and progress to stderr. It exits with
1 if the task failed or was blocked.

| Option | Purpose |
| --- | --- |
| `--output-format text\|json\|stream-json` | Result format; `stream-json` prints one event per line |
| `--input-format text\|stream-json` | `stream-json` reads several messages from stdin, one JSON object per line; give `-` as the prompt |
| `--json-schema FILE_OR_JSON` | Require an answer that matches this schema |
| `--allowed-tools`, `--disallowed-tools` | Limit the tools (comma-separated or repeated) |
| `--append-system-prompt TEXT` | Add instructions |
| `--max-budget-usd AMOUNT` | Stop at this estimated cost; an error for a model whose price Buildog doesn't know |
| `--session ID` | Continue a session |
| `--image PATH` | Attach an image (repeatable) |

With nobody to ask, anything that needs approval is refused. Pass `--auto`, or
allow specific tools and commands under [Permissions](#permissions).

## Chat

### Keys

With `--plain`, only the keys your terminal handles itself work while the model
answers: `Ctrl+C` pauses the run, and `Esc`, `Ctrl+B`, `Ctrl+T` and `Ctrl+O` do
nothing.

| Key | Action |
| --- | --- |
| `Enter` | Send |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J` | New line |
| `Esc`, `Ctrl+C` | Pause the run |
| `Ctrl+C` | Clear the draft, or exit when it is empty |
| `Ctrl+D` | Exit when the draft is empty |
| `/`, `@` | Complete a command, or a file or image to attach |
| `Tab`, `Shift+Tab` | Next or previous completion |
| `Up`, `Down`, `Ctrl+P`, `Ctrl+N` | Previous and next message |
| `Ctrl+R` | Search earlier messages |
| `Ctrl+G` | Edit the draft in your editor |
| `Ctrl+K` | List the commands |
| `Ctrl+B` | Show or hide the sidebar |
| `Ctrl+T` | Show or hide the subagents |
| `Ctrl+O` | Show or hide the tools the last turn ran |
| `Ctrl+V` | Paste text from the clipboard (macOS) |
| `Ctrl+Z`, `Ctrl+Y` | Undo, redo |
| `Ctrl+A`, `Ctrl+E` | Start or end of line |
| `Alt+B`, `Alt+F` | Back or forward one word |
| `Ctrl+W`, `Alt+D` | Delete the word before or after |
| `Ctrl+U` | Delete the whole draft |

### Slash commands

`/help COMMAND` shows a command's options.

| Command | Purpose |
| --- | --- |
| `/retry` | Continue a paused turn |
| `/cancel` | Drop a paused turn |
| `/undo [N]` | Undo the last N turns and restore their files |
| `/rewind [--keep-files]` | Undo the last turn and edit its message |
| `/clear` | Start over in the same session |
| `/fork [TITLE]` | Continue in a copy of this session |
| `/history [archived]` | Show messages; `archived` shows undone and summarized ones |
| `/attach PATH`, `/image PATH` | Attach a file or an image |
| `/review [TARGET]` | [Review](REVIEW.md) local changes, a branch or a pull request |
| `/todo`, `/tasks` | Show the todo list, or the subagents |
| `/status`, `/cost` | Show context use and settings, or tokens per model |
| `/compact` | Summarize older messages now |
| `/model`, `/profile`, `/connect` | Switch model or profile, or add a profile from a preset |
| `/effort` | Set reasoning effort |
| `/approval` | Change the approval mode |
| `/plan`, `/routing`, `/escalate` | See [Roles, plan mode and failover](#roles-plan-mode-and-failover) |
| `/set KEY=VALUE`, `/settings` | Change settings for this session (`/set save` keeps them) |
| `/memory`, `/schedule`, `/trust` | Manage memory, scheduled tasks and trust |
| `/exit` | Save and exit |

### Undo

`/undo` and `/rewind` put back files that Buildog's edit tools changed. In a git
repository they also put back what shell commands changed, except ignored files,
symlinks, nested repositories and very large files. If you edited a file since,
your version is copied to `.buildog/backups/` first. File permissions are not
restored.

### Images

Drag an image into the prompt, type `@`, or use `/image` or `--image`. PNG, JPEG,
GIF and WebP work, up to 5 MiB each and 20 per message. Large images are scaled
down. If the model doesn't accept images, Buildog says so and sends the text only.

Unused images are deleted after `image_retention_days` (default 30; 0 keeps them).

## Configuration

| What | Where |
| --- | --- |
| Settings, hooks, MCP servers, skills | `~/.config/buildog` |
| Sessions, indexes, local models | `~/Library/Application Support/dev.buildog.buildog` (macOS), `~/.local/share/buildog` (Linux) |

```sh
buildog config init | validate | show [--effective]
buildog config presets
buildog config connect PRESET [--name NAME] [--default]
buildog config add NAME --model ID [--api API] [--base-url URL]
buildog config set KEY=VALUE ...      # save settings to the profile
buildog config model MODEL            # change the profile's model
buildog config use NAME               # change the default profile
buildog config remove NAME
buildog config token [--clear]        # read an API key from stdin and save it
buildog config import FILE --format continue|opencode
```

`config show --effective` prints the settings in use and where each came from.

### `config.toml`

Only `base_url` and `model` are required.

```toml
default_profile = "local"
favorites = ["claude/claude-sonnet-5-5"]     # shown first in the model picker
review_panel = ["local/qwen3:8b", "claude/claude-sonnet-5-5"]
image_retention_days = 30
theme = "tokyo-night"                        # what /theme saves; BUILDOG_THEME overrides it

[aliases]
fast = "local/qwen3:8b"

[permissions]                                # see Permissions
allow_shell_prefixes = ["cargo test", "git status"]
deny_shell_prefixes = ["git push"]

[sandbox]                                    # see Sandbox
enabled = false

[profiles.claude]
api = "anthropic"                            # openai (default), openai-responses, anthropic, gemini
base_url = "https://api.anthropic.com/v1"
model = "claude-sonnet-5-5"

[profiles.local]
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"
api_key_env = "MODEL_API_KEY"                # or api_key = "..."
context_tokens = 65536                       # default: what the server reports
max_output_tokens = 16384
max_attempts = 5
connect_timeout_secs = 10
idle_timeout_secs = 300                      # longest silence during a reply
request_timeout_secs = 900                   # longest whole reply
auto_compact = true
compact_at_percent = 75                      # 50 to 90
stream = true
tools = true
reasoning_effort = "medium"
reasoning_history = "current_turn"           # or strip, send

[profiles.local.headers]
X-Team = "${TEAM_ID}"                        # from the environment

[profiles.local.transport]
proxy_url = "http://proxy.example:3128"
ca_cert_path = "/etc/ssl/corp-root.pem"

[profiles.local.completion]                  # sampling
temperature = 0.6
top_p = 0.85

[profiles.local.extra_body.chat_template_kwargs]
enable_thinking = true                       # anything else the server accepts

[profiles.local.models."qwen3:8b"]           # only while this model is active
context_tokens = 131072

[profiles.local.routing]                     # see Roles
reviewer = { profile = "claude", model = "claude-sonnet-5-5" }

[[profiles.local.fallback]]                  # see Failover
profile = "claude"
```

Later entries win: profile, per-model settings, project settings, `/set` and
`/model`, command-line options. Changing profile drops the session's overrides
and approvals, so nothing meant for one server reaches another.

### Project settings

A [trusted](#trusting-a-repository) repository can set these in `.buildog.toml`,
`.buildog/config.toml` or `.buildog/config.local.toml`:

```toml
default_profile = "claude"                   # one of your own profiles
favorites = ["claude/claude-sonnet-5-5"]
system_prompt = "Prefer small, focused diffs."

[routing]
reviewer = { profile = "claude", model = "claude-sonnet-5-5" }

[aliases]
big = "claude/claude-sonnet-5-5"

[pipeline]
subagents = false

[permissions]
deny_shell_prefixes = ["git push"]

[sandbox]
enabled = true
```

Permissions and the sandbox can only be made stricter. Servers, keys and profiles
can't be set here.

## Providers

| Preset | Address | Key read from |
| --- | --- | --- |
| `openai`, `openai-responses` | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| `anthropic` | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` |
| `gemini` | `https://generativelanguage.googleapis.com/v1beta` | `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `openrouter` | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| `deepseek` | `https://api.deepseek.com/v1` | `DEEPSEEK_API_KEY` |
| `xai` | `https://api.x.ai/v1` | `XAI_API_KEY` |
| `ollama` | `http://localhost:11434/v1` | |
| `vllm` | `http://127.0.0.1:8000/v1` | |
| `llama-cpp` | `http://127.0.0.1:8080/v1` | |
| `lmstudio` | `http://127.0.0.1:1234/v1` | |

These keys are only sent to that vendor's own `https://` address. For any other
server, set `api_key` or `api_key_env`. Keys and header values can be written as
`"${VAR}"`, `"env:VAR"` or `{ env = "VAR" }`. Anthropic needs an API key; Claude
subscription tokens are refused.

### Reasoning

Set `reasoning_effort`, `--effort` or `/effort`. A level the model doesn't have
becomes the nearest one it does, and `/effort` alone shows what is sent. Where the
API takes a number of tokens instead, `reasoning_budget_tokens` sets it.

Buildog leaves out sampling settings the API would reject, such as `temperature`
on models that reason, and tells you once.

`reasoning_history` decides how much earlier reasoning is sent back on Chat
Completions: `current_turn` (default), `send` (all) or `strip` (none). With Qwen on
llama.cpp, also set `preserve_thinking` under `extra_body.chat_template_kwargs`:
`true` with `current_turn` or `send`, `false` with `strip`.

### `extra_body`

`extra_body` adds fields to each request. Fields Buildog sets itself, such as
`model`, `messages`, `tools` and the token limit, are refused when the
configuration loads.

## Roles, plan mode and failover

Different steps can use different models. Set them with `/routing` or under
`[profiles.NAME.routing]`:

| Role | Used for |
| --- | --- |
| `planner` | Plan mode, and the start of a task |
| `implementer` | Making the changes |
| `reviewer` | `/escalate`, automatic review cycles, and `/review` when there is no `review_panel` |
| `small` | Summaries and memory notes |

`/routing stall on` moves the session to the reviewer when it stops making
progress. `/routing save` writes your choices to `config.toml`.

`/plan on` lets the model read but not edit files or run commands. It can still ask
to fetch a web page or query a language server. `/plan execute` starts the work,
and `/plan execute --auto` repeats implementing and reviewing, up to `--max-cycles`
times.

A name given to `/model` or `--model` is looked up as an alias, then as a model of
the current profile, then as `profile/model`. Otherwise it is sent as is.

### Failover

If a server keeps failing after all attempts, the session moves to the next
`[[profiles.NAME.fallback]]` entry. That covers timeouts, rate limits, server
errors and dropped connections, not rejections such as a wrong key. A server that
failed isn't tried again until you pick it with `/profile`, also after you close and
resume the session.

## Local llama-server

```sh
buildog local models                      # find .gguf files and llama-server
buildog local setup MODEL.gguf --ctx-size 32768 --default
buildog local status | start | stop | logs
```

The server starts when a session needs it, is shared between sessions, and keeps
running after they exit. Its model can't be changed while another session is using
it. `buildog local setup --help` lists the options for GPU layers, slots, the port
and image support.

## Tools

| Tools | Purpose |
| --- | --- |
| `list_files`, `read_file`, `search`, `code_search` | Read the project |
| `write_file`, `edit_file`, `multi_edit`, `apply_patch` | Change files |
| `shell`, `shell_bg`, `shell_logs`, `shell_stop` | Run commands |
| `web_search`, `web_fetch` | Search the web, read a page |
| `lsp` | Definitions, references and errors from an installed language server |
| `ask_user` | Ask you a question |
| `subagent` | Hand a task to another agent |
| `todo_write`, `memory_*`, `read_skill`, `research` | Todo list, [memory](MEMORY.md), skills, [research](RESEARCH_RUNTIME.md) |

- A file has to be read before it is edited, and an edit fails if the file changed
  since.
- Long output is cut, and the full text is saved under `.buildog/tool-outputs/`.
- Commands have no time limit unless `pipeline.command_timeout_secs` is set.
- `shell` ends when its command does. Anything the command left running with `&` is
  stopped then, and the output says so. `shell_bg` starts a server or a watcher that
  keeps running.
- `shell_logs` can wait for a background command to finish, up to 10 minutes per call.
- `web_search` uses DuckDuckGo. To use another service, set `TAVILY_API_KEY`,
  `BRAVE_SEARCH_API_KEY`, `BING_SEARCH_API_KEY` or `SEARXNG_URL`.

A subagent only reads by default. With worktree isolation it edits in a separate
git worktree, and you approve its changes like any other edit. Several can run at
once: one fewer than the slots a llama.cpp server reports, so the chat keeps one,
or 3 if the server has no slot limit. The rest wait their turn. A report reaches
the chat when its subagent finishes, even in the middle of a turn. `/tasks` shows
them.

## Permissions

| Mode | Reading | Editing, commands, `web_fetch`, `lsp` |
| --- | --- | --- |
| `ask` (default) | Allowed | Asks |
| `read-only` | Allowed | Refused, as are MCP tools |
| `trust`, `--auto` | Allowed | Allowed |

At a prompt, answer with a letter and `Enter`. You can also allow the tool or
command for the rest of the session.

Set permanent rules in `config.toml`:

```toml
[permissions]
allow_tools = ["Edit(src/**)", "mcp__github__*"]
allow_shell_prefixes = ["cargo test"]
ask_tools = ["Write(docs/**)"]
ask_shell_prefixes = ["cargo publish"]
deny_tools = ["Read(secrets/**)", "shell_bg"]
deny_shell_prefixes = ["git push", "rm"]
```

`deny` always wins, and `ask` asks even with `--auto`. `allow` skips the question
in `ask` mode. Shell rules match whole words, also inside pipes and behind `sudo`,
`env` or `sh -c`, so `git push` also matches `git -C . push`. They can't see inside
scripts. Treat them as protection against mistakes, and use the sandbox for a real
limit.

`allow_shell_prefixes` is deliberately narrower. It applies only to a single plain
command: one with a pipe, `&&`, `;` or a redirection still asks, even if each part
is allowed.

### Trusting a repository

A repository can contain settings that run commands: `.buildog.toml` and
`.buildog/` files for configuration, hooks, MCP servers, skills, commands and
agents. Buildog ignores them until you accept them, at startup or with
`buildog trust`. If the settings, hooks or MCP file changes, you are asked again.

### Sandbox

```toml
[sandbox]
enabled = true
allow_network = false
allowed_domains = ["*.crates.io"]        # macOS only
extra_ro_binds = ["/opt/data"]           # more paths to read
extra_rw_binds = ["/var/tmp/build"]      # more paths to write
```

`BUILDOG_SANDBOX=1` and `BUILDOG_SANDBOX_NETWORK=1` do the same for one run.

Commands can then write only to the project and a temporary directory, have no
network, and can't read credentials such as `~/.ssh` and `~/.aws`. Inside the
project, `.buildog`, `.git/hooks` and `.git/config` are read-only, so `git config`
fails. In a linked git worktree, whose git data lies outside the project, `git add`
and `git commit` fail too. On macOS `mktemp` ignores `$TMPDIR`, so give it a path:
`mktemp "$TMPDIR/x.XXXXXX"`. Linux uses `bwrap`, which you need to install, and macOS uses its built-in
`sandbox-exec`. If the sandbox can't start, commands are refused.

## Instructions and extensions

Files in `~/.config/buildog` apply everywhere. The same files under a project's
`.buildog/` apply there, once you [trust](#trusting-a-repository) it.

### Instructions

Buildog reads `AGENTS.md` and `CLAUDE.md` from the project root, and from other
directories when it touches files there. No trust is needed. Rules in
`.buildog/rules/*.md` apply to matching files:

```markdown
---
globs: ["src/**/*.rs"]
---
Return `Result`; don't use `unwrap()` in library code.
```

Set `always_apply: true` to use a rule everywhere.

### Slash commands

`commands/fix-issue.md` becomes `/fix-issue`, and `commands/git/commit.md` becomes
`/git:commit`. `$ARGUMENTS` is everything typed after the command, and `$1`, `$2`
are single words.

```markdown
---
description: Fix a GitHub issue
argument_hint: NUMBER
---
Fix issue $1. Add a test that fails without the fix.
```

### Agents

`agents/NAME.md` defines a subagent the model can use:

```markdown
---
description: Look for security problems
tools: [read_file, search, code_search]
read_only: true
---
You review code for security problems...
```

### Skills

A skill is a set of instructions the model loads when it needs them. Put it in
`skills/NAME/SKILL.md` or, in a project, `.agents/skills/NAME/SKILL.md`:

```markdown
---
name: release-checklist
description: Steps to take before tagging a release
---
1. Run the tests...
```

The model can also read the other files in the skill's directory, such as
`FORMS.md` or `scripts/check.sh`.

### Hooks

`hooks.toml` runs your own commands at certain points:

```toml
[[pre_tool_use]]
name = "block-secrets"
tools = ["write_file", "edit_file"]      # default: all
path_globs = ["**/*.toml"]               # default: all
command = "/usr/local/bin/check-secrets"
timeout_secs = 10

[[post_tool_use]]
name = "cargo-check"
tools = ["write_file", "edit_file"]
command = "cargo check --quiet"
timeout_secs = 60
```

`tools` takes tool names, and a name may end in `*`, as in `mcp__github__*`. `shell`
also covers `shell_bg`. Buildog warns about a name that matches no tool.

| Hook | Runs | Can block |
| --- | --- | --- |
| `session_start`, `session_end` | When a session opens or closes | |
| `user_prompt_submit` | Before your message is sent | Yes |
| `pre_tool_use` | Before a tool runs | Yes |
| `post_tool_use` | After a tool succeeds (`run_on_error = true`: always); its output goes to the model | |
| `pre_compact` | Before older messages are summarized | Yes |
| `stop`, `subagent_stop` | When a turn or a subagent finishes | |

The hook gets the event as JSON on stdin. It blocks by exiting with an error, or by
printing JSON:

```json
{"decision": "block", "reason": "Contains a secret"}
```

`"decision": "ask"` asks you instead. A `pre_tool_use` hook can also change the
call with `updatedInput`, or tell the model something with `additionalContext`. A
hook that fails or times out also blocks, unless it has `fail_open = true`. If
`hooks.toml` itself is invalid, all tool calls are blocked until you fix it. That
includes a misspelled field in a hook that can block. In the other hooks an unknown
field is ignored with a warning, and `fail_open` changes nothing.

### MCP servers

`mcp.json`:

```json
{
  "mcpServers": {
    "postgres": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-postgres", "postgresql://localhost/mydb"]
    },
    "issues": {
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer ${ISSUES_TOKEN}" }
    }
  }
}
```

A server is either a `command` or a `url`. Also available: `env`, `timeout_secs`
(default 30), `enabled` or `disabled`, `"transport": "sse"` for older servers, and `oauth` with an
`access_token`, or a `token_url` plus a refresh token or client credentials. Tools
appear as `mcp__SERVER__TOOL`. A server with a mistake in its settings is skipped
with a warning, and the others still load. One that doesn't start is named in the
chat, then tried again later in the session. `buildog doctor` starts each server and
shows what went wrong.

With the [sandbox](#sandbox) on, a server started with `command` is sandboxed like
the commands the model runs: it writes only to the project and a temporary
directory, has no network, and can't read your credentials. Many servers need more.
`npx` and `uvx`, for example, write to a cache in your home directory and download
packages. A server's own `sandbox` gives it more, on top of what `[sandbox]` allows,
without giving it to other commands:

```json
{
  "mcpServers": {
    "docs": {
      "command": "npx",
      "args": ["-y", "docs-server"],
      "sandbox": {
        "extra_rw_binds": ["/home/me/.npm"],
        "allow_network": true
      }
    }
  }
}
```

It takes `allow_network`, `allowed_domains`, `extra_ro_binds` and `extra_rw_binds`.
Paths are absolute, and on Linux must exist. `allowed_domains` works on macOS only,
and only for a server that uses the `HTTPS_PROXY` it is given. Credential
directories stay hidden, so pass a token with `env`. Only your own `mcp.json` can
set `sandbox`; in a project's file it is ignored with a warning. A server reached by
`url` is not started by Buildog, so the sandbox doesn't apply to it. When a server
fails to start, the error ends with what it wrote to stderr.

## Context and retries

Buildog uses the context size the server reports, or 65,536 tokens if it reports
none. `context_tokens` lowers it. When a request would pass `compact_at_percent` of
that, Buildog first shortens old tool output, then has the model summarize older
messages. Your latest message and recent work stay as they are, and nothing is
deleted: `/history archived` shows the originals.

A failed request is tried up to `max_attempts` times:

- If the server was busy or the connection dropped, the same request is sent again
  after a pause.
- If it timed out, the next attempt waits twice as long. With the default settings,
  a server that never answers is given up on after about 35 minutes. Lower
  `idle_timeout_secs` to fail sooner.
- If the reply was empty or its tool call was malformed, the model is told what was
  wrong.
- If the reply was cut off by `max_output_tokens`, it is tried again with twice the
  limit, and again, for as long as the context window has room.

If Buildog is stopped while a command or an edit is running, it does not run it
again. It shows you what was interrupted and waits.
