<p align="center"><img src="docs/assets/builder-mark.svg" width="84" alt="Builder logo"></p>
<h1 align="center">Builder</h1>
<p align="center">A coding agent for the terminal. Works with local models and hosted APIs.</p>
<p align="center">
  <a href="https://github.com/J-Reed700/builder/actions/workflows/ci.yml"><img src="https://github.com/J-Reed700/builder/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-8b78e6.svg" alt="MIT licensed"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-1.95%2B-ea8d55.svg" alt="Rust 1.95+"></a>
</p>

![Builder Web Mission Control](docs/design/screenshots/web-mission-control.png)

Builder reads and edits code, runs commands, and reviews changes. It works with
llama.cpp, Ollama, LM Studio, vLLM and other OpenAI-compatible servers, and with
OpenAI, Anthropic, Gemini, OpenRouter, DeepSeek and xAI. Sessions are saved on
your machine, so you can stop, resume and undo.

## Interfaces

### Terminal UI

Runs in your existing scrollback without switching to an alternate screen. Supports
an Active Agents Control Center dock (`working` vs `waiting for slot`, live tokens,
and research runs), OSC 8 file hyperlinks, OSC 9;4 native tab progress, Kitty keyboard
shortcuts, inline images with half-block fallback, a mid-stream prompt queue, `@`
fuzzy file picker, collapsible tool batches, and hunk-level diff approval.

![Builder Terminal UI](docs/design/screenshots/terminal-ui.png)

### Web Mission Control

Run `builder remote` to work from any browser with multi-agent worktree swimlanes,
an Active Agents Control Center tracking slot utilization and live token/duration
telemetry, split diffs with inline line comments, a SQLite turn time-travel scrubber
with token breakdown, and sandboxed MCP App widgets.

![Builder Web Mission Control](docs/design/screenshots/web-mission-control.png)

### Native Desktop

`builder-desktop` runs on Tauri v2 wired directly to Builder's local session engine,
pairing the Active Agents Control Center (`working` vs `waiting for slot` cards and
transcript inspection), worktree sessions, the live agent stream, and an embedded
localhost preview where clicking any element pins its selector and styles straight to
your next prompt.

![Builder Native Desktop](docs/design/screenshots/desktop-app.png)

## Install

You need Git and [Rust 1.95+](https://rustup.rs). On Linux, also install a C/C++
toolchain and `pkg-config` (`build-essential pkg-config` on Debian and Ubuntu).

```sh
git clone https://github.com/J-Reed700/builder.git
cd builder
./install.sh
```

This installs `builder` to `~/.local/bin`. Set `BUILDER_INSTALL_DIR` to change
that. On Windows, run `cargo install --path . --locked` instead.

## Connect a model

Use a preset (`builder config presets` lists them):

```sh
builder config connect ollama --default
builder config connect anthropic --default    # reads ANTHROPIC_API_KEY
```

Or let Builder run `llama-server` for a `.gguf` file:

```sh
builder local setup /path/to/model.gguf --default
```

Or edit `~/.config/builder/config.toml`:

```toml
default_profile = "local"

[profiles.local]
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"
```

Then check that it works:

```sh
builder doctor
```

## Use

```sh
cd /path/to/project
builder                                  # chat
builder run "Explain how routing works"  # one task, then exit
builder resume                           # reopen a saved session
builder remote                           # use it in a browser at 127.0.0.1:7432
```

In a chat, type `/` for commands and `@` to attach a file. `Esc` or `Ctrl+C`
pauses a run. Some commands to start with:

| Command | What it does |
| --- | --- |
| `/model` | Switch models |
| `/plan` | Plan without changing files, then `/plan execute` |
| `/review` | Review local changes, a branch or a pull request |
| `/undo` | Undo the last turn and restore its files |
| `/help` | List everything else |

To reach Builder from another machine, see [Builder Remote](remote/README.md).

## Safety

- Builder asks before it edits a file or runs a command. `--approval read-only`
  refuses both, and `--auto` allows both.
- Commands run as your user. Turn on the [sandbox](docs/CLI_GUIDE.md#sandbox)
  (Linux and macOS) to limit what they can reach.
- A repository's own hooks, MCP servers and settings are ignored until you run
  `builder trust`.
- Sessions are stored unencrypted on your disk. The conversation, and the files
  the model reads, are sent to the model server you configured.

## Documentation

- [CLI guide](docs/CLI_GUIDE.md): commands, configuration, providers, permissions, hooks, MCP
- [Code review](docs/REVIEW.md)
- [Scheduling](docs/SCHEDULING.md)
- [Memory](docs/MEMORY.md)
- [Code index](docs/CODE_INDEX.md)
- [Research tool](docs/RESEARCH_RUNTIME.md)
- [Browser and remote access](remote/README.md), and its [reference](docs/REMOTE_CONTROL.md)
- For contributors: [contributing](CONTRIBUTING.md), [architecture](ARCHITECTURE.md),
  [testing](docs/TESTING.md), [evaluations](docs/EVALUATIONS.md), [releases](docs/RELEASING.md)

## License

[MIT](LICENSE)
