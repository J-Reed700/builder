<p align="center"><img src="docs/assets/builder-mark.svg" width="84" alt="Builder logo"></p>
<h1 align="center">Builder</h1>
<p align="center">A local-first coding agent in Rust with durable SQLite sessions, multi-provider support, code indexing, and an optional remote browser UI.</p>
<p align="center">
  <a href="https://github.com/J-Reed700/builder/actions/workflows/ci.yml"><img src="https://github.com/J-Reed700/builder/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-8b78e6.svg" alt="MIT licensed"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-1.95%2B-ea8d55.svg" alt="Rust 1.95+"></a>
</p>
<p align="center">
  <a href="#install">Install</a> ·
  <a href="#connect-a-model">Connect a model</a> ·
  <a href="#usage">Usage</a> ·
  <a href="remote/README.md">Remote UI</a> ·
  <a href="#documentation">Documentation</a>
</p>

![Builder remote interface](docs/design/refinement/browser.png)

Builder runs directly against local model servers (managed `llama-server`, Ollama, LM Studio, vLLM, or any OpenAI-compatible server) and hosted APIs (OpenAI Chat Completions & Responses, Anthropic, Gemini, OpenRouter, DeepSeek, xAI). Conversations, tool claims, undo checkpoints, and optional memory stay in local SQLite on your machine.

## Install

Requires [Rust 1.95+](https://rustup.rs) and Git. On Linux, install your distro's C/C++ build tools first:

```sh
# Debian / Ubuntu
sudo apt install git build-essential pkg-config

# Fedora / RHEL
sudo dnf install git gcc gcc-c++ make pkgconf-pkg-config

# Arch Linux
sudo pacman -S --needed git base-devel pkgconf

# openSUSE
sudo zypper install git gcc gcc-c++ make pkg-config
```

Clone and install to `~/.local/bin` (set `BUILDER_INSTALL_DIR` to change the target; on Windows run `cargo install --path . --locked`):

```sh
git clone https://github.com/J-Reed700/builder.git
cd builder
./install.sh
```

## Connect a model

Pick one of three ways to configure a profile in `~/.config/builder/config.toml`:

**1. Use a built-in preset** (`builder config presets` lists all 11):

```sh
# Local servers (Ollama, llama.cpp, vLLM, LM Studio)
builder config connect ollama --default

# Cloud APIs (reads OPENAI_API_KEY, ANTHROPIC_API_KEY, GEMINI_API_KEY, etc.)
builder config connect anthropic --default
```

**2. Run a local `.gguf` directly with managed `llama-server`:**

```sh
builder local setup /path/to/model.gguf --default
```

**3. Edit `~/.config/builder/config.toml` directly** (see [examples/config.toml](examples/config.toml)):

```toml
default_profile = "local"

[profiles.local]
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"
```

Verify config, storage, and tool-calling support against your endpoint:

```sh
builder doctor
```

## Usage

```sh
# Interactive chat in the current directory
cd /path/to/project
builder

# Non-interactive single task (final answer on stdout, status on stderr)
builder run "Explain how request routing works"
cat task.txt | builder run -

# Sessions
builder sessions
builder resume                  # interactive picker
builder resume 5e20a117         # unique ID prefix
builder export 5e20a117 --json

# Approval modes (default: ask before edits and shell commands)
builder --approval read-only
builder --auto                  # approve edits/commands for this invocation
```

Inside interactive chat, type `/` to open the command menu or `/help <command>` for full options:

- **Turn control:** `Ctrl+C` pauses a run and returns to the composer; `/retry`, `/cancel`, `/undo [N]`, `/rewind [--keep-files]`, `/compact`, `/clear`.
- **Models & routing:** `/model`, `/profile`, `/effort`, `/plan [on|off|execute --auto]`, `/routing`, `/escalate`, `/cost`.
- **Code review:** `/review [PR|BRANCH]` runs a checklist-backed review in a detached git worktree (single model or sequential multi-model panel).
- **Context & media:** `/attach PATH`, `/image PATH` (or drag-and-drop an image), `/memory`, `/todo`, `/tasks`.
- **Automations:** `/schedule every 30m ...` + `builder daemon` for local background jobs.

### Browser interface

<table>
  <tr>
    <td width="64%"><img src="docs/design/refinement/terminal.png" alt="Builder terminal interface"></td>
    <td width="36%"><img src="docs/design/refinement/mobile.png" alt="Builder mobile browser interface"></td>
  </tr>
</table>

Run the web UI locally on loopback (`http://127.0.0.1:7432`):

```sh
builder -C /path/to/project remote
```

For remote access behind your own HTTPS reverse proxy or tunnel, deploy Builder Gateway and connect your host with an outbound WebSocket (`builder remote connect`). Your source tree, credentials, and SQLite database stay on your machine. See [remote/README.md](remote/README.md).

## Safety and data model

- **Workspace confinement & approvals:** File tools stay inside the workspace root, refuse sensitive secret files (`.env*`, private keys, credentials), and ask before writes or shell commands by default.
- **Process execution:** Approved shell commands run as your user. On Linux, enable the optional `bwrap` sandbox (`[sandbox] enabled = true` or `BUILDER_SANDBOX=1`) for a read-only root, hidden credential directories, and optional network isolation.
- **Workspace trust:** Project config (`.builder.toml`, `.builder/config.toml`), hooks (`.builder/hooks.toml`), and MCP servers (`.builder/mcp.json`) are ignored until you review and pin them with `builder trust`.
- **Failure recovery:** User messages, tool claims, and results commit to SQLite before moving forward. Partial model output is discarded on disconnect; interrupted mutating tools stop for inspection and are never replayed automatically.
- **Local storage:** Config lives in `~/.config/builder` (`$XDG_CONFIG_HOME/builder`); SQLite journals, indexes, and model assets live in the platform data directory. Pass `--home` or `BUILDER_HOME` to keep both in one directory. Data on disk is plaintext; relevant conversation, file, and memory context is sent to your configured model endpoint.

## Documentation

| Guide | Covers |
| --- | --- |
| [CLI & configuration](docs/CLI_GUIDE.md) | Commands, `config.toml`, providers, reasoning, routing, local `llama-server`, tools, permissions, trust, sandbox, hooks, MCP, skills, and compaction |
| [Remote quick start](remote/README.md) | Local browser mode, Docker gateway setup, Pangolin/Newt, and Linux host service |
| [Remote control reference](docs/REMOTE_CONTROL.md) | Reverse-proxy contract, connection lifecycle, HTTP API, security policy, and troubleshooting |
| [Code review](docs/REVIEW.md) | `/review`, sequential multi-model review panels, checklists, and `/review lesson` |
| [Memory](docs/MEMORY.md) | Local MiniLM & remote embeddings, `/memory` manager, idle extraction, and consolidation |
| [Code index](docs/CODE_INDEX.md) | Tree-sitter chunking, hybrid ranking, freshness checks, and `/settings` controls |
| [Research runtime](docs/RESEARCH_RUNTIME.md) | Structured `research` tool, verification, candidates, LSP, and pipeline switches |
| [Scheduling](docs/SCHEDULING.md) | Recurring/cron/one-shot tasks, `builder daemon`, LaunchAgent, and systemd setup |
| [Architecture](ARCHITECTURE.md) | Crate layers, persistence invariants, failure semantics, and extension rules |
| [Testing](docs/TESTING.md) | Rust, Jest, Playwright, PTY suites, contract fixtures, and coverage |
| [Evaluations](docs/EVALUATIONS.md) | Offline retrieval gates and live model behavioral/review/research benchmarks |
| [Releases](docs/RELEASING.md) | Tagging, release gates, and build artifacts |

## Contributing

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for architecture rules and full test commands. Licensed under the [MIT license](LICENSE).
