# CLI and configuration reference

[README](../README.md) · [Remote control](REMOTE_CONTROL.md) · [Architecture](../ARCHITECTURE.md)

## Contents

- [CLI commands and global flags](#cli-commands-and-global-flags)
- [Interactive terminal and slash commands](#interactive-terminal-and-slash-commands)
- [Images](#images)
- [Configuration](#configuration)
- [Providers, auth, and reasoning](#providers-auth-and-reasoning)
- [Role routing, plan mode, and model selection](#role-routing-plan-mode-and-model-selection)
- [Managed local server (`builder local`)](#managed-local-server-builder-local)
- [Workspace tools and subagents](#workspace-tools-and-subagents)
- [Permissions, workspace trust, and Linux sandbox](#permissions-workspace-trust-and-linux-sandbox)
- [Instructions, rules, hooks, MCP, and skills](#instructions-rules-hooks-mcp-and-skills)
- [Compaction, context estimation, and reliability](#compaction-context-estimation-and-reliability)

---

## CLI commands and global flags

### Global flags

| Flag | Purpose |
| --- | --- |
| `--home DIR` / `BUILDER_HOME` | Store both config and data in `DIR` |
| `-p, --profile NAME` | Select profile for this invocation |
| `-m, --model TEXT` | Override model (`model`, alias, or `profile/model`) |
| `--pick-model` | Open interactive model picker before starting (conflicts with `--model`) |
| `--base-url URL` | Override API base URL for this invocation |
| `--effort LEVEL` | Reasoning effort (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) |
| `--set KEY=VALUE` | Transient profile/sampling/pipeline override (repeatable) |
| `--pipeline KEY=VALUE` | Transient pipeline override (repeatable) |
| `-C, --workspace DIR` | Workspace directory (default: `.`) |
| `--approval MODE` | `ask` (default), `read-only`, or `trust` |
| `--auto` | Shorthand for `--approval trust` (not persisted; conflicts with `--approval`) |
| `--plain` | Plain line-oriented prompt (`NO_COLOR` disables ANSI color) |
| `--max-rounds N` | Cap model rounds for this invocation (`1..=1000`; default: unlimited) |

### Commands

| Command | Purpose |
| --- | --- |
| `builder [chat [PROMPT] [--image PATH]...]` | Start interactive chat (default command) |
| `builder run PROMPT [--session ID] [--image PATH]...` | Run one task (`-` reads prompt from stdin); final answer on stdout, status on stderr |
| `builder sessions` | List saved sessions |
| `builder resume [ID]` | Reopen a session by unique ID prefix, or pick from a list |
| `builder export ID [--json]` | Export full transcript (Markdown or JSON) |
| `builder models [--all]` | List active profile's models (`--all` queries every chat profile's server) |
| `builder doctor` | Validate config/storage and probe generation, JSON, and native/parallel tool calls |
| `builder trust [PATH] [--yes]` / `untrust [PATH]` | Review and pin (or revoke) a workspace's hooks, MCP servers, and project settings |
| `builder config init \| validate \| show [--effective]` | Initialize, check, or inspect config (secrets redacted) |
| `builder config presets \| connect PRESET [--name N] [--default]` | List or add a built-in provider preset |
| `builder config add NAME --model ID [--api ...] [--base-url ...]` | Add a profile (refuses to overwrite existing) |
| `builder config set KEY=VALUE ...` | Save settings to the selected profile |
| `builder config model MODEL` / `config use NAME` / `config remove NAME` | Update model ID, switch default profile, or delete unused profile |
| `builder config token [--clear]` | Store or clear an API key from stdin (no echo) |
| `builder config import PATH --format continue\|opencode [--replace] [--activate]` | Import profiles from Continue YAML or OpenCode JSON/JSONC |
| `builder config pipeline show \| set KEY=VALUE... \| reset` | Inspect or modify per-profile pipeline switches and budgets |
| `builder local [status\|start\|stop\|logs\|models\|setup ...]` | Manage the shared local `llama-server` daemon |
| `builder memory [--json] <subcommand>` | Manage project/user memory (see [MEMORY.md](MEMORY.md)) |
| `builder schedule <subcommand>` / `builder daemon [--once\|--service ...]` | Manage and run scheduled tasks (see [SCHEDULING.md](SCHEDULING.md)) |
| `builder remote [--listen ADDR] [--origin URL]` / `remote connect URL [--code C]` | Local browser UI or gateway connector (see [REMOTE_CONTROL.md](REMOTE_CONTROL.md)) |

---

## Interactive terminal and slash commands

The terminal UI stays in your normal scrollback buffer (no alternate screen for chat), streams markdown with terminal-escape filtering, and handles large pastes as folded atomic blocks (`[paste 1 · 121 lines · 5.6 KiB]` for >= 256 bytes or >= 3 lines) expanded on send. Drafts cap at 4 MiB.

### Composer shortcuts

| Key | Action |
| --- | --- |
| `Enter` | Send draft |
| `Alt+Enter` / `Ctrl+J` / `Shift+Enter` | Insert newline |
| `Up` / `Down` | Move across visible lines; open history at boundaries |
| `Ctrl+P` / `Ctrl+N` | Previous / next input history entry (restores unsent draft) |
| `Ctrl+V` (macOS) | Read clipboard directly via `pbpaste` (fast path for large pastes; 2s timeout) |
| `Ctrl+Z` / `Ctrl+Y` | Undo / redo draft edit |
| `Ctrl+W` / `Ctrl+U` | Delete previous word / clear draft |
| `Tab` / `Shift+Tab` | Complete / cycle slash-command suggestions |
| `Ctrl+C` | Clear draft; exit if empty; pause an active model run or cancel tools |
| `Ctrl+D` | Exit empty composer |

### Slash commands

Press `/` to filter commands interactively. Run `/help <command>` or `<command> --help` for every flag and option.

| Group | Command | Purpose |
| --- | --- | --- |
| **Conversation** | `/retry` | Continue a paused or interrupted turn |
| | `/cancel` | Close a paused turn without calling the model |
| | `/undo [N]` | Archive last `N` turns (default 1) and restore their workspace files |
| | `/rewind [--keep-files]` | Archive last turn, restore its files (unless `--keep-files`), and load prompt into composer |
| | `/clear` | Archive current conversation and start fresh in the same session |
| | `/attach PATH` | Send a small workspace file (<= 200 lines / 12 KiB) into context |
| | `/image PATH [msg]` | Attach an image file (PNG, JPEG, GIF, WebP) |
| | `/review [opts] [target]` | Run a checklist-backed code review (see [REVIEW.md](REVIEW.md)) |
| | `/history [archived]` | View active or archived/compacted/rewound messages |
| | `/todo` | Display the agent's current todo board |
| **Context** | `/status` | Context meter, active profile/model, grants, and maintenance status |
| | `/cost` | Calls and prompt/cached/output tokens used per model in this session |
| | `/compact` | Manually summarize older context (you can type the next message while it runs) |
| **Config** | `/model [spec]` | Open picker, switch model/`profile/model`, `reset`, or `save` |
| | `/profile [name]` | List or switch profiles |
| | `/connect [preset [name]]` | Add a profile from a built-in preset |
| | `/effort [level\|unset]` | Show or set reasoning effort |
| | `/approval [ask\|read-only\|trust]` | Show or change approval mode for this session |
| | `/plan [on\|off\|execute\|status]` | Toggle plan mode or execute a plan (`execute --auto` runs implement/review cycles) |
| | `/escalate [profile]` | Hand work to `routing.reviewer` (or a named profile) |
| | `/routing [...]` | Open routing UI or set roles, review panel, per-model tuning, stall escalation |
| | `/set [KEY=VALUE...]` | View, set, `unset`, `reset`, or `save` session overrides |
| | `/settings` (alias `/pipeline`) | Full-screen menu for pipeline switches and budgets (`/` filters, `s` saves, `r` resets) |
| | `/memory [...]` | Memory mode chooser, manager (`/memory browse`), and note commands |
| | `/schedule [...]` | Create, list, pause, resume, run, or inspect scheduled tasks |
| | `/trust` | Review and trust this workspace's gated files (applies at next start) |
| **Session** | `/tasks` | List subagents and inspect their transcripts |
| | `/help [command]` | Show command reference |
| | `/exit` (alias `/quit`) | Save and exit |

### Pausing, rewinding, and file undo

- **Ctrl+C during a run** cancels in-flight generation and queued tools and returns to the composer. Send a new message to steer, `/retry` to continue, or `/cancel` to close the turn.
- **`/undo [N]` and `/rewind`** roll back files written by Builder's file tools (`write_file`, `edit_file`, `multi_edit`, `apply_patch`) using per-turn checkpoints: edited files return to pre-turn content, created files are deleted, and any external edits you made since are backed up under `.builder/backups/` (capped at 1,024 files / 128 MiB per workspace) before restoring.
- **Limits of undo:** File modes/permissions and side effects of `shell` commands or external processes are not rolled back. All rewound/undone messages stay archived in `/history archived`.

---

## Images

Attach images by dragging them into the terminal composer, typing their path in interactive chat, using `/image PATH [message]`, or passing `--image PATH` (repeatable) to `builder run` or `builder chat "prompt"`. Scripted/piped text never auto-attaches paths found in prose.

- **Formats & caps:** PNG, JPEG, GIF, and WebP (detected from magic bytes). Up to 5 MiB per image, 20 MiB and 20 images per message/request. Older images beyond the request cap are replaced with `[earlier image omitted: <name>]`.
- **Automatic resizing:** Images larger than 1568 px on the long side or 1.15 MP are resized (EXIF orientation applied; JPEG kept at q85, others encoded as PNG; metadata stripped). Images over 16384 px or 50 MP are refused.
- **Storage & expiration:** Deduplicated by SHA-256 in SQLite. Unused images expire after `image_retention_days` (top-level `config.toml` key, default `30`, `0` = keep forever) on startup.
- **Unsupported models:** If an endpoint rejects image input, Builder retries once with `[image omitted: <name> - this model does not accept images]` and keeps images off for that model for the rest of the session.

---

## Configuration

### File locations

| Data | Default location | Override |
| --- | --- | --- |
| User config (`config.toml`, `hooks.toml`, `mcp.json`, `AGENTS.md`, `skills/`) | `~/.config/builder` (Windows: `%USERPROFILE%\.config\builder`) | `$XDG_CONFIG_HOME/builder`, `--home`, or `BUILDER_HOME` |
| Durable data (SQLite journal, code indexes, locks, local models, remote tokens) | Platform app-data directory (`~/Library/Application Support/dev.builder.builder` on macOS, `~/.local/share/builder` on Linux) | `--home` or `BUILDER_HOME` |

Config files are capped at 1 MiB and written atomically with mode `0600` on Unix.

### Complete `config.toml` reference

```toml
default_profile = "local"
image_retention_days = 30
favorites = ["claude/claude-sonnet-5-5", "local/qwen3"]
review_panel = ["local/qwen3", "claude/claude-sonnet-5-5"]

[aliases]
fast = "openai/gpt-4.1-mini"
cheap = "fast"                        # chains up to 4 deep

[permissions]
allow_tools = ["edit_file"]
allow_shell_prefixes = ["cargo test", "git status"]
deny_tools = ["shell_bg"]
deny_shell_prefixes = ["rm", "git push"]
ask_tools = ["write_file"]
ask_shell_prefixes = ["cargo publish"]

[sandbox]
enabled = false                       # Linux bwrap; overridden by BUILDER_SANDBOX
allow_network = false                 # overridden by BUILDER_SANDBOX_NETWORK

[profiles.local]
api = "openai"                        # openai | openai-responses | anthropic | gemini
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"
# api_key = { env = "MODEL_API_KEY" } # or api_key_env = "MODEL_API_KEY"
stream = true
tools = true
stream_usage = true                   # Chat Completions stream_options.include_usage
# context_tokens = 65536              # omit to use server-reported window (fallback: 65536)
max_output_tokens = 16384
auto_compact = true
compact_at_percent = 75               # 50..=90
max_attempts = 5
connect_timeout_secs = 10
idle_timeout_secs = 300
request_timeout_secs = 900
reasoning_history = "current_turn"    # current_turn | strip | send
# reasoning_effort = "medium"         # none | minimal | low | medium | high | xhigh | max
# reasoning_budget_tokens = 8192

[profiles.local.headers]
Authorization = "Bearer ${MY_TOKEN}"  # or "env:MY_TOKEN" or { env = "MY_TOKEN" }

[profiles.local.env_headers]
X-Tenant = "TENANT_ID"

[profiles.local.transport]
proxy_url = "http://user:pass@proxy.example:3128"
ca_cert_path = "/etc/ssl/corp-root.pem"

[profiles.local.completion]
temperature = 0.6
top_p = 0.85
top_k = 20
min_p = 0.0
presence_penalty = 0.0
frequency_penalty = 0.0

[profiles.local.extra_body.chat_template_kwargs]
enable_thinking = true

# Per-model overrides (applied whenever this model ID is active on this profile)
[profiles.local.models."qwen3:8b"]
context_tokens = 131072
max_output_tokens = 8192
[profiles.local.models."qwen3:8b".completion]
temperature = 0.3

# Role routing for this profile
[profiles.local.routing]
planner = "claude/claude-sonnet-5-5"
implementer = "local/qwen3:8b"
reviewer = "claude/claude-sonnet-5-5"
small = "openai/gpt-4.1-mini"         # used for compaction & memory extraction
escalate_on_stall = false

# Automatic failover after transient retries exhaust
[[profiles.local.fallback]]
profile = "claude"
model = "claude-sonnet-5-5"           # optional; defaults to target profile's model
```

### Layered precedence

Effective settings resolve from lowest to highest priority:

1. **User profile** in `config.toml` (the only file Builder writes to).
2. **Per-model entry** (`[profiles.NAME.models."MODEL"]`) for the active model.
3. **Trusted project files**: `.builder.toml`, `.builder/config.toml`, `.builder/config.local.toml` (in that order).
4. **Session overrides**: `/set` and `/model` changes, persisted per session for `resume`.
5. **CLI flags**: `--model`, `--base-url`, `--effort`, `--set`, `--pipeline` (never persisted).

Inspect the resolved profile and where every value came from with `builder config show --effective`.

**Profile switching:** Switching to another endpoint (`/profile`, `/model P/M`, fallback, or cross-profile routing) clears session overrides, session approval grants, and endpoint-bound CLI flags (`--base-url`, `--model`, `--effort`, `headers.*`, `completion.*`, `extra_body.*`, token limits) so credentials and endpoint settings never leak across servers. Portable flags (`stream`, `max_attempts`, `--pipeline`, timeouts) carry over.

### Project settings

Trusted workspaces may ship `.builder.toml`, `.builder/config.toml`, and `.builder/config.local.toml` with a restricted vocabulary:

```toml
default_profile = "cloud"                  # must name one of your own profiles
favorites = ["cloud/big"]
system_prompt = "Prefer small, focused diffs."  # up to 16 KiB, appended at session start

[routing]
reviewer = { profile = "cloud", model = "big" }

[aliases]
big = "cloud/big"                          # cannot shadow your own aliases

[pipeline]
subagents = false

[permissions]
deny_shell_prefixes = ["rm", "git push"]   # additive only
ask_tools = ["write_file"]                 # additive only
allow_tools = ["edit_file"]                # intersected with your own allowlist

[sandbox]
enabled = true                             # may only tighten (cannot set false)
allow_network = false                      # may only tighten (cannot set true)
```

Endpoints, credentials, headers, transport, `extra_body`, `[profiles]`, `trusted_workspaces`, `image_retention_days`, `memory`, and loosening `[sandbox]` are rejected as errors.

### Built-in presets and ambient API keys

`builder config connect PRESET [--name NAME] [--default]` (or `/connect` in chat) creates a profile from a preset. When a profile configures no explicit `api_key`, `api_key_env`, or `Authorization`/`x-api-key` header, Builder checks the vendor's environment variable **only** over `https://` to that vendor's official host:

| Preset (aliases) | `api` | Base URL | Default model | Ambient key env |
| --- | --- | --- | --- | --- |
| `openai` | `openai` | `https://api.openai.com/v1` | `gpt-4.1` | `OPENAI_API_KEY` |
| `openai-responses` (`responses`) | `openai-responses` | `https://api.openai.com/v1` | `o3` | `OPENAI_API_KEY` |
| `anthropic` (`claude`) | `anthropic` | `https://api.anthropic.com/v1` | `claude-sonnet-4-5` | `ANTHROPIC_API_KEY` |
| `gemini` (`google`) | `gemini` | `https://generativelanguage.googleapis.com/v1beta` | `gemini-2.5-pro` | `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `openrouter` | `openai` | `https://openrouter.ai/api/v1` | `anthropic/claude-sonnet-4` | `OPENROUTER_API_KEY` |
| `deepseek` | `openai` | `https://api.deepseek.com/v1` | `deepseek-chat` | `DEEPSEEK_API_KEY` |
| `xai` (`grok`) | `openai` | `https://api.x.ai/v1` | `grok-3` | `XAI_API_KEY` |
| `ollama` | `openai` | `http://localhost:11434/v1` | `qwen3:8b` | *(none)* |
| `vllm` | `openai` | `http://127.0.0.1:8000/v1` | `default` | *(none)* |
| `llama-cpp` (`llama.cpp`) | `openai` | `http://127.0.0.1:8080/v1` | `default` | *(none)* |
| `lmstudio` | `openai` | `http://127.0.0.1:1234/v1` | `local-model` | *(none)* |

Custom gateways, tunnels, and `http://` endpoints never receive ambient keys; configure `api_key` or `api_key_env` explicitly.

### Importing from Continue or OpenCode

```sh
builder config import ~/.continue/config.yaml --format continue --activate
builder config import ~/.config/opencode/opencode.json --format opencode --activate
```

Copies OpenAI-compatible model profiles, headers, timeouts, sampling, and `{env:NAME}` / `${{ secrets.NAME }}` references into `config.toml` (pass `--replace` to overwrite existing profile names).

---

## Providers, auth, and reasoning

### Supported wire protocols

| `api` | Endpoint path | Auth header | Prompt caching / reasoning state |
| --- | --- | --- | --- |
| `openai` (default) | `{base_url}/chat/completions` | `Authorization: Bearer ...` | `reasoning_content` controlled by `reasoning_history` |
| `openai-responses` | `{base_url}/responses` | `Authorization: Bearer ...` | Stateless (`store: false`), `prompt_cache_key`, encrypted reasoning items preserved per turn |
| `anthropic` | `{base_url}/messages` | `x-api-key` | Ephemeral cache breakpoints on system/tools/history; signed `thinking` blocks replayed across tool loops |
| `gemini` | `{base_url}/models/{model}:generateContent` | `x-goog-api-key` | Gemini 3 `thoughtSignature` saved and replayed on matching calls |

**Credential precedence (first wins):**
1. Explicit `Authorization` (or `x-api-key` for Anthropic) in `[profiles.NAME.headers]`.
2. Profile `api_key` (via `config.toml` or `builder config token`) or `api_key_env`.
3. Ambient vendor environment variable (official `https://` hosts only).

For Anthropic, only API keys (`sk-ant-api...`) are accepted; Claude Pro/Max subscription tokens (`sk-ant-oat...`) are refused.

**Secrets in config:** `api_key` and `headers` values accept literals, `env:VAR`, `${VAR}` interpolation, or `{ env = "VAR" }`. `config show`, `/status`, `/set`, and `doctor` display `[redacted]` for literals and `<env:VAR>` for env references. HTTP redirects are disabled.

**Reserved `extra_body` keys** (rejected at load and encode time):

| `api` | Reserved top-level keys |
| --- | --- |
| `openai` | `model`, `messages`, `stream`, `stream_options`, `tools`, `tool_choice`, `max_tokens`, `max_completion_tokens`, `n`, `system` |
| `openai-responses` | `model`, `input`, `instructions`, `stream`, `tools`, `tool_choice`, `max_output_tokens`, `store`, `previous_response_id`, `include` |
| `anthropic` | `model`, `messages`, `system`, `stream`, `tools`, `tool_choice`, `max_tokens` |
| `gemini` | `contents`, `systemInstruction`, `tools`, `toolConfig`, `generationConfig` |

### Reasoning effort and history

Set `reasoning_effort` (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) via profile config, `--effort`, or `/effort`. Levels unsupported by a model clamp to the nearest supported level; run `/effort` with no argument to see the exact wire fields sent for your active model.

| API | `none` | `minimal` … `high` | `xhigh` / `max` |
| --- | --- | --- | --- |
| Chat Completions | `reasoning_effort: "none"` (llama.cpp: `enable_thinking: false`) | level as-is | `xhigh` |
| Responses | `reasoning.effort: "none"` | level as-is | `xhigh` |
| Anthropic | no `thinking` block (Claude 5 stays adaptive, min `low`) | `budget_tokens` (`1024..24576`) on 3.7–4.5; adaptive + `output_config.effort` on 4.6+ | `32768` / `49152` (or `xhigh`/`max`) |
| Gemini 2.5 | `thinkingBudget: 0` (Pro min `128`) | `thinkingBudget: 1024..24576` | `32768` (Flash `24576`) |
| Gemini 3 | `thinkingLevel: "low"` (Flash: `"minimal"`) | `low`, `medium` (Flash), `high` | `high` |

- **`reasoning_budget_tokens`:** Explicit thinking token cap for Claude 3.7–4.5, Gemini 2.5, and llama.cpp Chat Completions (kept >= 1,024 tokens below `max_output_tokens`).
- **Sampling stripping:** Parameters rejected by an API are dropped automatically (e.g., `temperature`/`top_p`/`top_k` on Anthropic with thinking enabled or Claude 4.7+; sampling/penalties on OpenAI reasoning families unless effort is `none`). Builder notifies you once per model and lists dropped keys in `/effort`, `/status`, and `config validate`.
- **`reasoning_history`:** Controls visible `reasoning_content` sent back on Chat Completions:
  - `current_turn` *(default)* — replays reasoning within the active multi-step tool loop, strips it on the next user turn.
  - `strip` — strips visible reasoning from all prior assistant messages.
  - `send` — keeps reasoning on every turn (counted in context/compaction).
  - *Tip for Qwen / llama.cpp templates:* set `extra_body.chat_template_kwargs.preserve_thinking = true` with `current_turn`/`send`, or `false` with `strip`. If a local thinking model burns its output budget without answering, set `enable_thinking = false` under `extra_body.chat_template_kwargs`.
- **Opaque provider state** (Anthropic thinking signatures, Responses encrypted items, Gemini thought signatures) is persisted and replayed only to the exact `(api, endpoint, model)` that produced it.

---

## Role routing, plan mode, and model selection

### Roles and `/routing`

Assign different models or profiles to phases via `[profiles.NAME.routing]` or interactively with `/routing`:

| Role | When used |
| --- | --- |
| `planner` | Active while `/plan on` or at the start of a run (hands off to `implementer` once a todo list is written or the first file edit is requested) |
| `implementer` | Code changes and execution (also target of `/plan execute`) |
| `reviewer` | Used by `/escalate`, `/plan execute --auto`, stall escalation (`escalate_on_stall = true`), and `/review` when `review_panel` is empty |
| `small` | Utility calls: compaction summarization and background memory extraction (unless `memory.extraction_profile` is set) |

Common commands:

```text
/routing                              # interactive editor (roles, panel, stall, cycles, tune)
/routing reviewer claude/claude-sonnet-5-5
/routing panel local/qwen3,claude/claude-sonnet-5-5
/routing tune [role]                  # edit per-model settings ([profiles.P.models."M"])
/routing stall on|off                 # escalate after 2 stalled rounds (>= progress_check_calls)
/routing save                         # write session routing to config.toml
/routing reset                        # revert to config.toml
```

### Plan mode (`/plan`)

- `/plan on` blocks all writes and shell commands and switches to `routing.planner` if set.
- `/plan off` exits plan mode.
- `/plan execute` exits plan mode and switches to `routing.implementer`.
- `/plan execute --auto [--max-cycles N] [instructions]` runs automated implement → review → fix cycles (1–10 cycles).

Routing phase, plan mode, and active workflows persist with the session across `builder resume` and remote runs.

### How `--model` and `/model` resolve

1. **Aliases** (your aliases first; project aliases yield to model IDs served by the active profile).
2. **Known model ID** on the active profile (configured `model`, `[models]` entries, preset model, or server-listed models).
3. **`PROFILE/MODEL`** (or `PROFILE/` for that profile's default model) — switches profile and model together.
4. **Literal model ID** on the current profile (so `anthropic/claude-sonnet-4` on OpenRouter stays on OpenRouter unless you have a profile named `anthropic`).

### Failover

Configure `[[profiles.NAME.fallback]]` to fail over automatically after transient errors (`408`, `429`, `5xx`, timeouts, dropped streams) exhaust `max_attempts`. Permanent errors (`400`, `401`, `403`) never fail over. Failed targets are skipped for the rest of the session until `/profile` resets them.

---

## Managed local server (`builder local`)

Builder can manage a single shared `llama-server` process across sessions for local `.gguf` models:

```sh
# Scan standard directories for .gguf files and llama-server
builder local models

# Configure a profile (defaults to "local"; pass --profile NAME to customize)
builder local setup /path/to/model.gguf \
  --ctx-size 32768 \
  --gpu-layers 99 \
  --slots 2 \
  --default

# Optional flags: --name ALIAS, --binary PATH, --mmproj PATH, --no-kv-quant, --port PORT
builder local status | start | stop | logs [--lines 50]
```

- The first session needing the profile starts `llama-server`; subsequent sessions reuse it and it stays running after they exit.
- While any session holds a lease, another session cannot swap it to a different model — stop the session or run `builder local stop`.
- `builder models`, `builder doctor`, and model pickers never auto-start the server. `Ctrl+C` while loading stops it.

---

## Workspace tools and subagents

Built-in tools available to the agent:

- **Inspection:** `list_files`, `read_file`, `search`, `code_search`
- **Editing:** `write_file`, `edit_file`, `multi_edit`, `apply_patch`
- **Execution:** `shell`, `shell_bg`, `shell_logs`, `shell_stop`
- **Workflow:** `todo_write`, `subagent`, `research`, `memory_*`, `read_skill`, plus any configured MCP tools

Key tool behaviors:

- **`read_file`:** Files <= 200 lines return whole. Rangeless reads of larger files return a declaration outline (Tree-sitter for Rust, Python, JS/TS, Go, Java) plus the first 200 lines. Each call caps at 500 lines / 12 KiB and returns the exact continuation `start_line`. Optional `hashline = true` emits `line:hhhh|source` anchors.
- **Safe edits:** Editing an existing file requires a prior read in the current workspace and fails if the file changed on disk since. `edit_file` uses 4-tier matching (exact → EOL-normalized → trailing-whitespace → uniform-indent). `multi_edit` and `apply_patch` are all-or-nothing atomic writes with `.builder/backups/` snapshots.
- **Large outputs:** Shell and search outputs over 12 KiB spill redacted full logs to `.builder/tool-outputs/<id>.log` (readable via `read_file`) while returning a head+tail excerpt.
- **Parallel read batching:** Consecutive side-effect-free calls (`list_files`, `read_file`, `search`, `code_search`, `subagent`) in one response run in parallel (up to `pipeline.parallel_tools`, default `8`) and commit in call order.
- **Shell timeouts:** Commands run until exit unless the model sets `timeout_secs` or `pipeline.command_timeout_secs` (default `0`, unlimited) caps them. On Unix, cancellation kills the command's process group.
- **Subagents (`subagent`):**
  - `isolation: "readonly"` *(default)* — read-only inspection agent in a linked child session; only its bounded report returns to the parent.
  - `isolation: "worktree"` — full edit/shell tools in an isolated temporary git worktree; `apply_patch: true` validates and applies its diff to the parent under the parent's approval mode.
  - `background: true` — runs asynchronously and delivers its report when the parent turn is idle; inspect via `/tasks`.
  - Concurrency: `pipeline.subagent_parallel = 0` *(default)* auto-sizes to `llama.cpp`'s `/props` `total_slots` (capped at `8` and `parallel_tools`; fallback `3`). Disable subagents with `builder config pipeline set subagents=false`.
- **Todo board (`todo_write`):** Up to 20 items (one active). Rendered on updates and injected into requests across compaction. Disable with `builder config pipeline set todos=false`.

---

## Permissions, workspace trust, and Linux sandbox

### Approval modes

| Mode | Reads | File edits & shell commands |
| --- | --- | --- |
| `--approval ask` *(default)* | Automatic | Prompts per action (denied if stdin is not a terminal) |
| `--approval read-only` | Automatic | Denied (sessions started read-only stay locked read-only on resume) |
| `--auto` / `--approval trust` | Automatic | Automatic, except `[permissions]` `deny_*` and `ask_*` rules |

A session left in `trust` resumes in `ask` unless you pass `--auto` or `--approval trust` again.

### `[permissions]` rules and admission order

Every tool call (including `research`, `shell_bg`, and worktree subagents) is evaluated in order:

1. **`deny_tools` / `deny_shell_prefixes`** — always refused, even under `--auto`.
2. **Plan mode / `--approval read-only`** — refuses all writes and commands.
3. **`PreToolUse` hooks** — can block any tool call (cannot override a deny or approve an ask).
4. **`ask_tools` / `ask_shell_prefixes`** — always prompts (or refuses in non-interactive/subagent/scheduled runs), even under `--auto`.
5. **Session grants & `allow_tools` / `allow_shell_prefixes`** — approves under `ask` mode.
6. **Approval mode** — prompts or approves the remainder.
7. **`PostToolUse` hooks** — runs after execution completes.

**Shell prefix matching:** `deny_shell_prefixes` and `ask_shell_prefixes` parse POSIX shell structure (pipes, chains, command substitutions, `sh -c`, `find -exec`, wrappers like `env`/`sudo`/`nice`/`timeout`/`xargs`, and global flags on `git`/`cargo`/`docker`/`kubectl`/`npm` etc.) and match whole tokens case-insensitively (`git push` matches `git -C . push origin`, not `git pushx`). Rules must be plain word prefixes — wildcards (`*`), shell operators, and leading flags are config errors. Opaque constructs (`eval`, `source`, scripts, variable command names, `python -c`) fall back to `ask` when any ruled program could be invoked.

**Session grants:** Interactive prompts offer `[a]lways` for non-shell tools (scoped to tool + risk level) and `[p]` for shell commands (prefix grant for safe programs/subcommands; exact-command-only for shells, interpreters, wrappers, downloaders, and destructive commands; none for compound commands). Grants clear on `/profile`, `/escalate`, profile switch, or `/clear`.

> `[permissions]` rules are guardrails against mistakes (they cannot inspect inside script files or binaries). For real confinement, enable the OS sandbox below.

### Workspace trust

Five repo files can run commands or alter routing: `.builder.toml`, `.builder/config.toml`, `.builder/config.local.toml`, `.builder/hooks.toml`, and `.builder/mcp.json`. Until trusted, they are ignored (with a one-line notice in non-interactive commands).

- **Interactive start:** Prompts with a verbatim, escape-safe review of every hook, MCP server, and project setting. Answer `t` to pin their SHA-256 fingerprint in `config.toml` under `trusted_workspaces`.
- **CLI / scripts:** Run `builder trust [PATH]` (or `builder trust --yes` after reviewing the files) and `builder untrust [PATH]`. In chat, `/trust` applies at the next start.
- **Change detection:** Any edit to a pinned file invalidates trust until reviewed again. Plain path entries in `trusted_workspaces` trust by path without content pinning.
- **Write protection:** Agent file tools refuse writes to all five gated files plus `.git/config`, `.git/hooks/**`, and `.git/info/attributes`.

### Linux `bwrap` sandbox

Enable via `[sandbox]` in `config.toml` or environment variables (env vars win when set):

```sh
BUILDER_SANDBOX=1 builder                    # isolated shell, no network
BUILDER_SANDBOX=1 BUILDER_SANDBOX_NETWORK=1 builder
```

Runs shell commands in `bwrap` with:
- Read-only host root, writable workspace, private `/tmp`, private PID/IPC/UTS namespaces, dropped capabilities, and optional network unsharing.
- Hidden credential paths (`~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.config/gh`, `~/.kube`, `~/.docker`, `~/.gnupg`, `~/.azure`, `~/.terraform.d`, `~/.netrc`, `~/.git-credentials`, `~/.npmrc`, `~/.pypirc`, `~/.cargo/credentials*`, and Builder's config dir).
- Read-only `.builder`, `.git/hooks`, `.git/config`, and `.git/info/attributes` inside the workspace (note: `git config` / `git checkout -b` fail inside the sandbox; run those outside).
- Fails closed: if `bwrap` is missing or the OS is not Linux, commands are refused rather than run unsandboxed.

---

## Instructions, rules, hooks, MCP, and skills

### Instructions (`AGENTS.md` / `CLAUDE.md`) and `.builder/rules/*.md`

Loaded automatically in two layers (no workspace trust required):

1. **Static (session start, prompt-cached):** `~/.config/builder/AGENTS.md`, then workspace root `AGENTS.md`, `CLAUDE.md`, and `.builder/AGENTS.md`.
2. **Dynamic (per request, trailing context):** `AGENTS.md` / `CLAUDE.md` in parent directories of files touched in the session (skipping `.git`, `node_modules`, `target`, `vendor`, `dist`, `build`, `.venv`, etc.), plus matching `.builder/rules/*.md`.

Rule file format (`.builder/rules/rust.md`):

```markdown
---
globs: ["src/**/*.rs", "crates/**/*.rs"]   # or `paths:`
always_apply: false                         # or `alwaysApply:`
description: Rust conventions
---
Return `Result`; never `unwrap()` in library code.
```

Limits: 64 KiB per file, 128 KiB total static, 24 KiB dynamic (up to 16 sections, 64 rule files). Secrets are redacted; invalid/oversized files skip with a warning.

### Hooks (`hooks.toml`)

Configured in `~/.config/builder/hooks.toml` (always active) and `<workspace>/.builder/hooks.toml` (trusted workspaces only). A malformed `hooks.toml` fails closed and blocks all tool calls until fixed.

```toml
[[pre_tool_use]]
name = "block-secrets"
tools = ["write_file", "edit_file"]   # empty = all tools
path_globs = ["**/*.rs", "**/*.toml"] # optional workspace-relative globs
command = "/usr/local/bin/check-secrets"
timeout_secs = 10                     # default 10, max 60
fail_open = false                     # true = allow on hook error/timeout

[[post_tool_use]]
name = "cargo-check"
tools = ["write_file", "edit_file", "multi_edit", "apply_patch"]
path_globs = ["**/*.rs"]
command = "cargo check --quiet"
timeout_secs = 30                     # default 15, max 120
run_on_error = false                  # true = also run after failed tool calls
```

- Hooks run with the workspace as cwd (use absolute script paths outside the workspace for security hooks) and a scrubbed environment.
- Stdin receives the full, unredacted tool call JSON.
- `PreToolUse` blocks if it exits nonzero or prints a JSON decision blocking the call. `PostToolUse` stdout/stderr (up to 4 KiB, redacted) is appended to the tool result for the model.

### MCP servers (`mcp.json`)

Configured in `~/.config/builder/mcp.json` (always active) and `<workspace>/.builder/mcp.json` (trusted workspaces only; overrides user servers of the same name). Stdio JSON-RPC 2.0 transport:

```json
{
  "mcpServers": {
    "postgres": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-postgres", "postgresql://localhost/mydb"],
      "env": {
        "PGSSLMODE": "prefer"
      },
      "timeout_secs": 30,
      "enabled": true
    }
  }
}
```

- Tools are exposed as `mcp__<server>__<tool>` and can be targeted by `[permissions]` `allow_tools`/`deny_tools`/`ask_tools`.
- Default `timeout_secs` is `30` (max `300`). Outputs > 12 KiB spill to `.builder/tool-outputs/mcp-<id>.log`.
- Scheduled runs (`builder daemon`) never load MCP servers or skills.

### Skills (`SKILL.md`)

Discovered progressively (compact catalog in context; full body loaded on demand via `read_skill`) from:

1. `~/.config/builder/skills/*/SKILL.md` *(user-global — cannot be shadowed by workspace skills)*
2. `<workspace>/.builder/skills/*/SKILL.md` *(trusted workspaces only; overrides `.agents/skills`)*
3. `<workspace>/.agents/skills/*/SKILL.md` *(trusted workspaces only)*

```markdown
---
name: release-checklist
description: Verify changelog, version bumps, and CI before tagging a release
tags: [release, git]
globs: ["Cargo.toml"]
---
# Release checklist
1. Run `cargo test --workspace --locked`...
```

Optional companion files inside `scripts/`, `references/`, and `examples/` under the skill directory are listed when the skill is loaded and can be read via `read_skill`.

---

## Compaction, context estimation, and reliability

### Context window and calibration

- **Window size:** If `context_tokens` is omitted, Builder uses the window reported by `llama.cpp`'s `GET /props` (or `llama-gate`'s `/gate/status`), falling back to `65,536`. Setting `context_tokens` acts as a ceiling (a smaller server window still lowers it). Use `/set context_tokens=auto` to revert to server detection.
- **Calibration:** Before the first usage report, Builder estimates tokens conservatively (~2 bytes/token). Once the server reports `usage.prompt_tokens` (enabled by default via `stream_usage = true` on Chat Completions; always reported on Responses/Anthropic/Gemini), Builder saves a per-`(endpoint, model)` density calibration with the session so context meters and compaction triggers track real prompt size.

### Automatic and manual compaction

When estimated prompt + tool schemas + reserved output reaches `compact_at_percent` (default `75%`, range `50–90`, disable with `auto_compact = false`):

1. **Micro-compaction (free, deterministic):** Older superseded file reads and bulky successful tool outputs beyond the last 4 assistant rounds are collapsed in the outbound prompt projection (never modifying SQLite; failures, denials, and uncertain outcomes stay intact).
2. **Checkpoint summarization:** If still over budget (or on `/compact`), Builder summarizes older context into an atomic checkpoint while preserving:
   - Exact system prompt, latest user request, recent tool exchanges, and explicit denial/uncertainty constraints.
   - Source-backed user instruction pins (up to 32 exact quoted instructions verified against original user messages).
   - A rebuilt read inventory (up to 32 recent file ranges) plus up to 8 hash-verified recent read pairs and 4 edit pairs as a working set.
   - All original messages remain intact on disk (`/history archived`, `history_search`, `history_read`).

On `llama.cpp` servers, Builder sends `return_progress` to display prompt-processing progress (`reading N of M prompt tokens`); disable with `extra_body.return_progress = false`.

### Output limits, retries, and loop guards

- **Output limit (`length`):** Discards incomplete output and retries once with up to 2x `max_output_tokens` (capped at `65,536` and available context). Never executes partial tool calls.
- **Transient failures:** Disconnects, HTTP `408`/`429`/`500`/`502`/`503`/`504`/`529`, malformed tool JSON, and empty/reasoning-only replies retry with exponential backoff + jitter (honoring `Retry-After`) up to `max_attempts`.
- **No blind tool replay:** Tool calls are claimed in SQLite before execution. An interrupted mutating tool with no recorded result halts recovery for inspection—even with `--auto`.
- **Loop & failure guards** (editable in `/settings`): `failure_check_calls` (default `3` consecutive errors adds recovery guidance), `identical_shell_calls` (default `3` identical commands before answering `NOT RUN`), `tool_calls_per_response` (default `128`), and `progress_check_calls` (default `12`, used only when `routing.escalate_on_stall = true`). No tool-call count stops a run or removes tools.
