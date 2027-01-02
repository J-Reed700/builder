<p align="center"><img src="docs/assets/buildog-mark.svg" width="84" alt="Buildog logo"></p>
<h1 align="center">Buildog</h1>
<p align="center">A coding agent for the terminal. Works with local models and hosted APIs.</p>
<p align="center">
  <a href="https://github.com/J-Reed700/buildog/actions/workflows/ci.yml"><img src="https://github.com/J-Reed700/buildog/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-8b78e6.svg" alt="MIT licensed"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-1.95%2B-ea8d55.svg" alt="Rust 1.95+"></a>
</p>

![Buildog in a terminal](docs/design/screenshots/terminal.png)

Buildog reads and edits code, runs commands, and reviews changes. It works with
llama.cpp, Ollama, LM Studio, vLLM and other OpenAI-compatible servers, and with
OpenAI, Anthropic, Gemini, OpenRouter, DeepSeek and xAI. Sessions are saved on
your machine, so you can stop, resume and undo.

## Interfaces

### Terminal

The chat fills the window, with a sidebar (`Ctrl+B`) for context use, tasks and changed
files. `Ctrl+O` lists the tools the last turn ran, `Ctrl+T` the subagents, and `Ctrl+K`
finds any command. Scroll with the mouse wheel or PgUp/PgDn, type while a turn runs to
queue the next message, attach files with `@`, and switch themes with `/theme`.

`buildog --plain` prints to your normal scrollback instead.

| Welcome | Inline diff |
| --- | --- |
| ![Welcome screen](docs/design/screenshots/terminal-welcome.png) | ![Inline diff card](docs/design/screenshots/terminal-diff.png) |

| `/model` picker | Daylight theme |
| --- | --- |
| ![Model picker](docs/design/screenshots/terminal-model.png) | ![Daylight theme](docs/design/screenshots/terminal-daylight.png) |

### Browser

`buildog remote` serves the same chats to a browser. It shows each subagent and
what it has changed in its worktree, side-by-side diffs you can comment on, and a
slider to look back at earlier turns and fork from one.

![Buildog in a browser](docs/design/screenshots/browser.png)

### Desktop app

The browser interface in a window for each project, next to a preview of the app
you are building. Click an element in the preview to add it to your message, with
its component and source file when the page's development build names them.

![Buildog's desktop app with a preview](docs/design/screenshots/desktop.png)

## Install

### Desktop app

| System | Download |
| --- | --- |
| macOS, Apple silicon | [Buildog-macOS.dmg](https://github.com/J-Reed700/buildog/releases/latest/download/Buildog-macOS.dmg) |
| Windows | [Buildog-Windows.exe](https://github.com/J-Reed700/buildog/releases/latest/download/Buildog-Windows.exe) |
| Linux, Ubuntu 24.04 or as new | [Buildog-Linux.AppImage](https://github.com/J-Reed700/buildog/releases/latest/download/Buildog-Linux.AppImage) or [Buildog-Linux.deb](https://github.com/J-Reed700/buildog/releases/latest/download/Buildog-Linux.deb) |

It downloads new versions by itself and installs them when you restart it.

The app is not signed yet, so your system asks the first time you open it:

- **macOS:** drag Buildog to Applications and open it. When macOS refuses, go to
  **System Settings > Privacy & Security**, choose **Open Anyway** next to Buildog,
  and open it again. If it says the app is damaged, run
  `xattr -dr com.apple.quarantine /Applications/Buildog.app` in Terminal.
- **Windows:** choose **More info**, then **Run anyway**.

### Terminal

**Prebuilt archives** (with `.sha256` checksums) are published on the
[GitHub Releases](https://github.com/J-Reed700/buildog/releases/latest) page:

| System | Download |
| --- | --- |
| macOS, Apple silicon | [buildog-aarch64-apple-darwin.tar.gz](https://github.com/J-Reed700/buildog/releases/latest/download/buildog-aarch64-apple-darwin.tar.gz) |
| Linux, x86_64 (Ubuntu 24.04+) | [buildog-x86_64-unknown-linux-gnu.tar.gz](https://github.com/J-Reed700/buildog/releases/latest/download/buildog-x86_64-unknown-linux-gnu.tar.gz) |
| Windows, x86_64 | [buildog-x86_64-pc-windows-msvc.zip](https://github.com/J-Reed700/buildog/releases/latest/download/buildog-x86_64-pc-windows-msvc.zip) |

**From source:** You need Git and [Rust 1.95+](https://rustup.rs). On Linux, also install a C/C++
toolchain and `pkg-config` (`build-essential pkg-config` on Debian and Ubuntu).

```sh
git clone https://github.com/J-Reed700/buildog.git
cd buildog
./install.sh
```

This installs `buildog` to `~/.local/bin`. Set `BUILDOG_INSTALL_DIR` to change
that. On Windows, run `cargo install --path . --bin buildog --locked` instead.
To run the CLI directly in debug mode without installing, use `cargo run --`.

### Desktop app from source

You need Rust 1.95+ and
[Tauri's system packages](https://v2.tauri.app/start/prerequisites/). Node.js 22+
is only needed for the Tauri CLI (`tauri:dev` and `tauri:build`).

**Dev / debug mode** (enables Web Inspector DevTools and skips auto-update checks):

```sh
# Watch desktop/ and restart on changes
npm run tauri:dev

# Or run directly with Cargo (no Node.js needed)
cargo run --manifest-path desktop/Cargo.toml
```

Pass a workspace path with `cargo run --manifest-path desktop/Cargo.toml -- /path/to/project`
(or `npm run tauri:dev -- -- -- /path/to/project`).

**Release build and installer:**

```sh
npm run tauri:build
```

The app and its installer are then in `desktop/target/release/bundle`. Both dev
and release builds use the same configuration and chats as `buildog`.

## Migrating from Builder

Buildog uses `~/.config/buildog`, its own `buildog` data directory (`buildog.sqlite3`),
`.buildog.toml` / `.buildog/` in projects, and `BUILDOG_*` environment variables.

If you have existing configuration or sessions from older `builder` versions, run the
migration utility to bring them over:

```sh
buildog migrate --dry-run            # preview what will be copied
buildog migrate                      # copy config, sessions, and data safely
buildog migrate --project            # also migrate .builder.toml and .builder/ in this repo
buildog migrate --move               # move files and remove empty legacy folders
```

The desktop app offers the same when it starts, and under **File > Import from Builder…**.

Close Builder before using `--move`. Buildog reminds you at startup until you have
migrated. A sandbox turned on with `BUILDER_SANDBOX` stays on, and Buildog names
any other `BUILDER_*` setting that needs its new name.

If you installed Builder's scheduler or remote-control service, stop and remove
the old one (`ai.builder.scheduler`, `builder-scheduler.service` or
`builder-remote.service`), then install Buildog's as described in
[Scheduling](docs/SCHEDULING.md) and [Remote control](docs/REMOTE_CONTROL.md).

## Connect a model

Use a preset (`buildog config presets` lists them):

```sh
buildog config connect ollama --default
buildog config connect anthropic --default    # reads ANTHROPIC_API_KEY
```

In the desktop app, open **Settings > Servers** (`Cmd+,` on a Mac) and choose **Add a
server**. Type the address of a server of your own or pick a provider, add the API key or
the user name and password, and test the connection before you save.

Or let Buildog run `llama-server` for a `.gguf` file:

```sh
buildog local setup /path/to/model.gguf --default
```

Or edit `~/.config/buildog/config.toml`:

```toml
default_profile = "local"

[profiles.local]
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"
```

Then check that it works:

```sh
buildog doctor
```

## Use

```sh
cd /path/to/project
buildog                                  # chat
buildog run "Explain how routing works"  # one task, then exit
buildog resume                           # reopen a saved session
buildog remote                           # use it in a browser at 127.0.0.1:7432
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

To reach Buildog from another machine, see [Buildog Remote](remote/README.md).

## Safety

- Buildog asks before it edits a file or runs a command. `--approval read-only`
  refuses both, and `--auto` allows both.
- Commands run as your user. Turn on the [sandbox](docs/CLI_GUIDE.md#sandbox)
  (Linux and macOS) to limit what they can reach.
- A repository's own hooks, MCP servers and settings are ignored until you run
  `buildog trust`.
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
