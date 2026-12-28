# Builder CLI and configuration reference

[Back to the quick start](../README.md) · [Remote control](REMOTE_CONTROL.md)

## Work from your terminal



The UI uses a multiline composer, lavender accents, a live context/status line, command suggestions, streaming text, and elapsed-time progress. It keeps ordinary terminal scrollback and text selection. `NO_COLOR` disables color; `--plain` gives you a basic prompt for limited terminals.

### Fast input, including large pastes

On macOS, **Ctrl+V reads the clipboard directly** using `pbpaste`, bypassing slow terminal clipboard delivery. Use it instead of Cmd+V if large pastes stall. It inserts text into the draft without submitting. Clipboard reads time out after two seconds and oversized text is rejected in full. Cmd+V still uses the terminal’s normal paste path.

Bracketed paste is handled as one insertion. Pastes of 256 bytes or more, or at least three lines, become compact blocks such as `[paste 1 · 121 lines · 5.6 KiB]`. Their full contents are retained, including indentation and line endings, and are expanded only when you send. Paste never sends by itself. You can type before/after a block, remove it with Backspace, and restore it with Undo. Blocks are atomic; their contents are not edited inline.

The composer paints only a bounded viewport and batches bursts of key events. Large blocks use shared immutable storage so typing, layout, undo, and history navigation don't copy the pasted payload. Drafts are capped at 4 MiB; an oversized insertion is rejected in full. History and undo also have memory/count budgets. After submission, the UI distinguishes the saved prompt awaiting the endpoint, an established connection, model reasoning, and tool-call preparation. Reasoning activity is indicated without adding intermediate reasoning to conversation history. While the model responds, terminal output is coalesced on a 16 ms timer or at an 8 KiB threshold, then flushed at completion and tool/retry boundaries.

| Key | Action |
| --- | --- |
| Enter | Send the complete draft |
| Alt+Enter / Ctrl+J | Insert a newline (Shift+Enter also works when the terminal reports it) |
| Left / Right, Home / End | Navigate text and paste blocks |
| Up / Down | Navigate visible lines; access history at the first/last line |
| Ctrl+P / Ctrl+N | Previous/next history entry; returns to your unsent draft |
| Ctrl+V (macOS) | Paste directly from clipboard |
| Ctrl+Z / Ctrl+Y | Undo / redo |
| Ctrl+W / Ctrl+U | Delete previous word / clear draft |
| Tab / Shift+Tab | Complete / select suggested slash commands |
| Ctrl+C | Clear a draft; exit if empty; cancel a running generation/tool |
| Ctrl+D | Exit an empty composer |

Input history lasts for the current process. Submitted conversations remain durable in SQLite. The composer is active between generations; this version does not provide background draft editing while a model is responding. See [terminal performance and test methodology](TERMINAL.md).

| Command | Purpose |
| --- | --- |
| `builder` | Interactive conversation |
| `builder --auto` | Automatically approve all tool actions, including edits and shell commands |
| `builder -C /path/to/repo` | Work in a specific directory |
| `builder run "Explain this repository"` | One task; final answer on stdout, status on stderr |
| `cat task.txt \| builder run -` | Read a task from stdin |
| `builder sessions` | List saved sessions |
| `builder resume` | Pick a saved session from a list, newest first (the most recent when not at a terminal) |
| `builder resume 5e20a117` | Resume by unique ID prefix |
| `builder run --session 5e20a117 "Now add tests"` | Continue a session in a script |
| `builder export 5e20a117 --json` | Export full messages and tool calls |
| `builder models` | Discover the active profile's models |
| `builder models --all` | Ask every chat profile's server (sends each profile's credentials to its own endpoint) and list `profile/model` |
| `builder --effort high run "..."` | Set the reasoning effort for one run |
| `builder trust [PATH] [--yes]` | Show what a workspace's own hooks, MCP servers and project settings would do, and trust them if you confirm, pinned to those files as they are now (default: the current workspace). `--yes` skips the review and the question, for scripts |
| `builder untrust [PATH]` | Remove that trust |
| `builder doctor` | Validate config/storage/discovery and actively probe generation, JSON, and native/parallel tool calls |
| `builder config show` | Inspect all profiles, credentials hidden |
| `builder config show --effective` | Print the profile a session would run, and where each setting came from |
| `builder config validate` | Check every profile, alias, favorite and project file; exits nonzero on errors |
| `builder config set KEY=VALUE ...` | Save settings into the selected profile (the keys `--set` takes) |
| `builder config add NAME ...` / `config remove NAME` | Add a profile, never replacing one; remove one nothing uses |
| `builder config presets` / `config connect PRESET [--name NAME] [--default]` | List the built-in provider presets; add one as a profile, never replacing one |
| `builder [--profile NAME] local setup [MODEL.gguf]` | Create a profile (default name `local`) that runs a model file on a `llama-server` Builder manages; without a file, pick one from a list. Run again, it changes only what you pass. It refuses to take over a profile that connects to another server |
| `builder local [status\|start\|stop\|logs\|models]` | Show, start or stop that server, print its output, or list the `.gguf` files on this computer |

All sessions share one managed `llama-server`. The first session that needs it starts it, later ones reuse it, and it keeps running after they end. While a session is open, no other session can replace the server with one for a different model or different settings: Builder says which model is running and stops there. Close that session, or run `builder local stop`, which always stops the server. When no session uses it, the next session to need another model replaces it. `builder models`, `builder doctor` and the model pickers never start it. Ctrl+C while the model loads stops the server again.

Auto-compaction is enabled by default. At 75% of the configured window (estimated input plus tool schemas and the room set aside for the reply), Builder summarizes older context and continues. A response cut off at its output limit is retried with twice the allowance, and later responses may use that much when the window has it free, but what is set aside is only the configured `max_output_tokens`, at most a quarter of the window, so neither one long answer nor a small window makes compaction start earlier. If the window rather than the allowance cut the response short, Builder compacts first and then retries. What is summarized is the conversation as the model sees it, with replaced reads and old bulky output already shortened; the originals stay saved. `/compact` runs it manually; you can write your next message meanwhile, the status line shows how far it is, and ctrl+c cancels it. Checkpoints preserve the exact system instructions, latest user request, recent complete tool exchanges, and explicit denial/uncertainty constraints. A deterministic inventory of the newest 32 distinct returned file ranges (up to 4 KiB of entries) is rebuilt from original results at each compaction, including legacy sessions. It survives a model omitting those filenames; it records historical reads, not proof of understanding or current file contents. Compaction also restores up to eight recent exact read results as complete call/result pairs, deduplicated and checked against current source hashes. This working set uses at most 8,192 estimated tokens, one sixteenth of the context window, and one quarter of the older context, with further reduction when instructions need the space. Changed, deleted, or legacy files without a source hash are not restored this way; they remain available through targeted reads. Retained exact source can be used directly after compaction. The summary prompt retains per-file findings, unresolved questions, and the next concrete action. The summarizer also reads the reasoning written since the last plain-text answer, up to about a quarter of its window (the longest notes keep their end), because a model that only thinks and calls tools records its findings nowhere else. Earlier context becomes a **lossy handoff summary**; original messages remain on disk in `/history` and `/history archived`. Summaries are saved only after all chunks succeed; cancellation or failure preserves the previous context. Oversized restored sessions are summarized in bounded fragments. An oversized latest prompt or system instruction is never silently shortened.

Compaction also rebuilds a bounded edit history from recorded file mutations, retaining the latest changed call for up to 24 files (4096 bytes of entries). This preserves attribution when a summary forgets that Builder made a fix after the original user report. Failed, denied, uncertain, and no-op calls are excluded; the record does not imply that changes remain present or that tests passed. Recent raw exchanges form a rolling token window (up to one eighth of context, capped at 12,000 estimated tokens and one quarter of the pre-compaction context), preserving complete tool batches. Up to four exact successful edit call/result pairs are also restored outside that window, newest first for selection, in chronological display order. They use at most 2,048 estimated tokens and half of the source working-set allowance; reads use the remainder. Oversized pairs are omitted whole and stay archived. Historical edits are explicitly distinguished from current source and passing tests.

While summarizing, the terminal shows a progress bar estimated from how much of the older transcript has been summarized and how much of the current fragment's handoff has been written. llama.cpp also reports prompt processing, which dominates summarization time on local models: on a server that answers its `/props` probe (or llama-gate's `/gate/status`), Builder asks every streamed request for it (`return_progress`) and shows "reading N of M prompt tokens" in the bar and in ordinary request status. That progress also counts as hearing from the model for a research analysis or review's deadline (`analysis_timeout_secs`), so a long prompt is not cut off while it is read. Set `return_progress = false` under the profile's `[profiles.NAME.extra_body]` to stop asking. The browser shows the same estimate as a percentage.

While the model writes an action, such as a large edit after a line of prose, the status line counts the characters streamed so far (`Preparing Edit file · 7.2k chars written`). A long edit on a local model is still generating even when no new text appears.

Configure `auto_compact = false` to disable automatic summaries, or `compact_at_percent = 75` (50–90) to change the threshold in a model profile. Status shows the setting. These defaults also apply to existing profiles missing the new fields. Compaction uses the same endpoint without tools and adds model requests; it does not make inference faster. Its generation budget follows `max_output_tokens` up to 16,384. The accepted handoff allowance scales with the material being replaced and the context window, from 4,096 to 16,384 estimated tokens; it can use at most one quarter of the older context and one tenth of the full window. Hidden reasoning is stored in the transcript but excluded from prompt estimates and handoff sizing because it is not sent back, unless the profile sets `reasoning_history = "send"`; then the threshold check, the status percentage and the retained tail count it. If a fragment hits the output limit, Builder discards that partial summary and retries it once with twice the allowance (up to 32,768), reserving room in the context beforehand. A genuinely oversized visible handoff gets one separate shortening retry from the original evidence. Empty, tool-bearing, and oversized results report distinct errors; none replace saved history.

Output limits are separate from context limits. On a `length` finish, Builder discards the incomplete result and retries once with up to twice the output budget (capped at 65,536 and available context). It never executes partial tool calls. If the larger response also hits its limit, the turn remains saved for a new instruction or `/retry`.

Inside a conversation: `/help`, `/status`, `/cost`, `/settings`, `/model`, `/profile`, `/connect`, `/effort`, `/approval`, `/plan`, `/escalate`, `/routing`, `/set`, `/schedule`, `/memory`, `/trust`, `/history`, `/history archived`, `/todo`, `/retry`, `/compact`, `/cancel`, `/undo [N]`, `/rewind [--keep-files]`, `/clear`, `/attach PATH`, `/image PATH`, `/review [--panel|--models m1,m2,...|--current] [PR|URL|BRANCH|lesson TEXT]`, `/tasks`, `/exit`. Press `/` for the same list with descriptions. `/help <command>` or appending `help`, `--help`, or `-h` to any slash command (e.g. `/model help`, `/plan --help`, `/set -h`, `/schedule add --help`) shows the command's full definition, every parameter/flag/key it accepts, and what each does.

During a response, **Ctrl+C pauses the agent and returns to the composer**. Send a new message to add context or change direction; completed messages and tool results remain in context, incomplete model output is discarded, and queued tools from the interrupted turn are cancelled. `/retry` instead continues from the saved context. Opening an unfinished session with `builder resume` now waits for your instruction rather than restarting the model automatically.

Use `/cancel` after pausing to end the pending response without sending another request. Use `/rewind` to archive the latest user message and everything after it, then restore that message as an editable draft. By default it also restores the workspace files that turn changed (see below); `--keep-files` leaves the files as they are. Edit the message and press Enter to restart from that point; repeat `/rewind` to move back another user turn. `/undo [N]` archives the last N turns (default 1) and restores their files without restoring a draft. The restored original draft survives restarting Builder. Prompts over 16 KiB are folded as paste blocks; small prompts remain directly editable. In `--plain` mode, Enter resends the displayed draft and typing replaces it.

`/undo` and `/rewind` restore files from per-turn checkpoints that Builder records when its file tools edit, write or create a file: edited files return to their content before the turn, files the turn created are deleted, and a warning names any file that was changed outside Builder since. Content found on disk that Builder did not write (an edit of yours, or a file you recreated after the turn deleted it) is first saved under `.builder/backups/` and reported with its backup path; if it cannot be saved, or a file's own pre-turn backup is missing, the undo stops before changing anything. `.builder/backups/` holds at most 1,024 files and 128 MiB per workspace. When it is full the oldest backups go first, never those of the latest turn that changed files in the chat making room, so an undo reaches back as far as the backups left allow and stops with that message past them. Only file content is restored, not permissions. **Shell commands, files changed by other processes, and other tool side effects are not rolled back**, and `/rewind --keep-files` skips the restore. The original transcript is retained in `/history archived`, and old tool IDs remain reserved. An interrupted tool with an uncertain outcome still stops for inspection—even with `--auto`. When a follow-up discovers that condition, the new message is saved; inspect the workspace and use `/retry` to continue.

`/attach` sends small files (up to 200 lines and 12 KiB of formatted output) through the workspace read tool into the conversation. For larger files, send the path and describe the relevant question so the agent can search and read a targeted range. Project instructions and rules are loaded separately; see [Instructions and rules](#instructions-and-rules).

### Sending images

Pictures go to the model with your message. In the interactive composer, drag an image file into the terminal or type its path and the file is attached: backslash-escaped spaces, quotes, `file://` URLs and `~` all work. On Windows a backslash is the path separator and is kept as typed, so quote a path that has spaces in it. Only a path that ends in `.png`, `.jpg`, `.jpeg`, `.gif` or `.webp`, names an existing file and holds an image is attached; anything else, such as a path in prose that is missing or is not an image, stays plain text and never blocks the message. The path stays in the message the model sees (`/tmp/logo.png [image attached]`), so it still knows where the file lives, and the transcript shows one line per attachment with its name, size and dimensions. Relative paths (`./`, `../` or a bare `assets/logo.png`) resolve against the session's workspace.

`/image PATH [message]` attaches explicitly: the file may have any name, is judged by its content, and if it cannot be used the error says why and nothing is sent. `builder run "<prompt>" --image PATH` (repeatable, also on `builder chat "<prompt>"`) does the same for a prompt given on the command line. Text that comes from a script never attaches anything by itself: `run "<prompt>"`, `run -` (stdin) and the first prompt of an interactive launch leave every path in the text alone, so a pipeline cannot upload a local file by naming it.

- Formats are PNG, JPEG, GIF and WebP, recognised by their content, not the extension. Because you chose the path, it may be outside the workspace; the model's own file tools stay inside it.
- An image may be up to 5 MiB, and one message up to 20 MiB and 20 images. A request sends the newest 20 images (20 MiB); older ones go as `[earlier image omitted: <name>]`.
- A picture larger than the models use (more than 1568 px on its long side or 1.15 megapixels) is scaled down when you attach it, and the smaller copy is what is stored and sent: a JPEG stays a JPEG (quality 85), a PNG, GIF (first frame) or WebP becomes a PNG, and EXIF orientation is applied. Re-encoding drops the picture's metadata (EXIF, GPS, colour profile). A picture already within those limits is stored byte for byte. A picture over 16384 px on a side or 50 megapixels is refused.
- Pictures expire. A picture is used when you attach it and when a request carries it. Each time Builder starts (`chat`, `run`, `remote`, the scheduler daemon and so on), pictures unused for `image_retention_days` days (default 30, a top-level setting of your own `config.toml`; 0 keeps them forever) are deleted from the database, and the space is given back: the file shrinks and the write-ahead log is truncated. Only time since last use counts; messages are not scanned. The conversation keeps its reference, so `/rewind` and resume work, but a picture that has expired is sent to the model, and shown in the web transcript, as `[image no longer stored: <name>]`. `builder doctor` prints one line with the picture count, their size and the setting.
- Image bytes are kept once each in the session database, and the conversation holds only a reference. If a stored picture is missing or fails its checksum it is sent as `[image no longer stored: <name>]` and you are told once. Each image is counted in the context estimate from its pixel size under the model's protocol (Anthropic about width x height / 750, OpenAI tiles of 512 px, Gemini tiles of 768 px).
- If the model cannot see images, the server refuses the request. Builder then sends it again once with each image replaced by `[image omitted: <name> - this model does not accept images]`, tells you, and keeps sending markers for that model and server for the rest of the session. A refusal about size or the number of images is an ordinary error and does not switch images off. Summaries made by `/compact` carry the markers, never the pictures.
- `/rewind` and `/undo` name the pictures of every message they go back past, since the restored draft is text.
- If the model itself calls `read_file` on an image it is told that the file is an image it cannot read as text, and that you can attach it.

### Reviewing a change

`/review 37` reviews pull request #37; `/review BRANCH` reviews a branch, and plain `/review` reviews your uncommitted changes. The review runs in a fresh session on each model of `review_panel` in turn, or on `routing.reviewer` when no panel is set, or else in place on the session's model. `--panel` picks the models, `--models m1,m2` names them, and `--current` stays on the session's model; `/routing panel m1,m2` saves the panel. Builder fetches the change and checks it out under `.builder/worktrees/`, never touching your checkout. It gives the model a numbered checklist: built-in items, the bullets of `.builder/review.md`, and one item for each new command, flag, setting or public function in the diff. The review must end with a report that settles every item and cites, for each finding, the calls whose output shows it. Each finding is then checked against that output in a fresh context, and what the output does not show is sent back. `/review lesson "TEXT"` adds to the project's checklist. See [REVIEW.md](REVIEW.md).

## Instructions and rules

Builder reads project instructions into two layers.

- **At session start**, into the system prompt (so the server's prompt cache is reused every round): the user-global `AGENTS.md` in the config directory (`~/.config/builder/AGENTS.md`), then the workspace root's `AGENTS.md`, `CLAUDE.md` and `.builder/AGENTS.md`, in that order. A link that leaves the workspace is skipped with a warning. A resumed session keeps the system prompt it was created with.
- **For each request**, as trailing runtime context that never changes the cached prefix, based on the files the session has read or edited: the `AGENTS.md` and `CLAUDE.md` in each parent directory of those files, shallowest first, and every `.builder/rules/*.md` rule that matches them. Vendor, build and version-control directories (`.git`, `node_modules`, `vendor`, `target`, `dist`, `build`, `.venv`, `venv`, `__pycache__`, `.tox`), matched by whole directory name at any depth (so `.github` is searched), are never searched, because their `AGENTS.md` files belong to dependencies.

A rule is a Markdown file with optional YAML frontmatter:

```markdown
---
globs: ["src/**/*.rs", "crates/**/*.rs"]   # or `paths:`; inline, block list or one string
always_apply: false                         # or `alwaysApply`
description: Rust conventions
---
Return `Result`; never `unwrap()` in library code.
```

A rule applies when a touched file matches one of its globs (`*`, `**`, `?`, `[a-z]`, `{a,b}`; a pattern without `/` also matches the file name, and a leading `/` or `./` anchors it at the workspace root), or when `always_apply` is true. Other frontmatter keys are ignored, whatever their shape. A rule with neither globs nor `always_apply`, including a file without frontmatter, would never apply, so Builder reports it instead of silently ignoring it.

Each file may be at most 64 KiB; static instructions together at most 128 KiB, dynamic ones 24 KiB across at most 16 sections, and at most 64 rule files are read. Secrets in instruction files are redacted. A file that is oversized, unreadable, malformed or over budget is skipped with a warning (on stderr at session start, or a notice during a run, shown once per run); it never prevents a session from starting. When the dynamic sections exceed their budget, the shallowest are shortened or dropped first, so the most specific directory's instructions survive. Remote chats and scheduled runs load instructions the same way.

## Persistence and recovery

- **Write before send.** The user message is durable before any model request starts. Every request contains the complete committed conversation and tool results.
- **Restartable generations.** Connection errors, timeouts, HTTP 408/429, and selected 5xx errors retry with bounded exponential backoff and jitter. `Retry-After` is honored, capped at five minutes, plus one second for the fraction the header leaves out. Authentication and invalid requests fail immediately.
- **Retries change what failed.** The same request goes out again only when it was not at fault: the server was busy or failing, or the connection dropped. After a connection timeout, the next attempt waits twice as long to connect, up to 60 seconds (or `connect_timeout_secs` if longer). After a reply timeout, `idle_timeout_secs` and `request_timeout_secs` double for the next attempt, until the total would pass an hour (or twice `request_timeout_secs` if longer); Builder then stops, or fails over, without using the attempts left. The next response starts from the profile's values again.
- **Partial output is provisional.** It can appear in the interactive terminal, but isn't committed and cannot trigger tools. On retry, the UI marks it discarded. Headless stdout contains only the final committed answer.
- **Crash recovery.** The authoritative conversation journal uses SQLite WAL, `synchronous=FULL`, `IMMEDIATE` multi-statement writes, and a versioned schema. Current-schema opens do not request its writer lock. Rebuildable code indexes use a failure-isolated WAL sidecar and a checkout-scoped maintenance lock, so bulk or duplicate background indexing cannot lock conversation persistence. An exclusive session lock prevents two processes from driving the same session.
- **No blind tool replay.** Tool calls are durable before execution. Results and tool messages commit in one transaction. An interrupted tool with no durable result is marked uncertain and recovery stops for inspection.
- **Bounded work.** Connection, idle, and total request timeouts; response size limits; bounded tool output; a maximum number of agent rounds; and explicit context budgeting.
- **Explicit compaction with originals retained.** By default, Builder summarizes older context at 75% of the configured window. Checkpoints are labelled and original transcript rows remain available. Disable automatic summaries with `auto_compact = false`; uncompactable input stops without dropping history.

Most compatible endpoints cannot continue a disconnected generation at a specific token. Builder resends the same committed input; a fresh generation may produce different text or consume additional server compute. It does **not** promise exactly-once remote inference or transactional execution of arbitrary shell commands.

## Workspace tools and permissions

The agent can `list_files`, `read_file`, `search`, `code_search`, `write_file`, `edit_file`, `multi_edit`, `todo_write`, `subagent`, and `shell`.

Once the agent knows enough to implement multi-step work, it records an ordered todo list with `todo_write`. The terminal draws the list as a board each time it changes (✓ done, ▸ current, ○ pending), and so does the browser adapter. Every later model request carries the unfinished list and names the current item, so the agent follows its plan instead of re-exploring, including after compaction. `/todo` shows the current board, and a resumed session shows any unfinished one. The list is at most 20 single-line items with one in progress; writing it needs no approval, grants no permission, and does not count as file progress. Disable it with `config pipeline set todos=false`.

Planning and pacing are left to the model. No count of tool calls pauses a tool, nudges the model, or ends its run: some tasks need a long investigation before the first edit, and a todo step may need many reads before its change. The reminder names the current todo item and nothing more.

`read_file` returns files up to 200 lines whole. A rangeless read of a larger file returns an outline of its declarations with line numbers (grammar-backed for Rust, Python, JavaScript/TypeScript, Go and Java, including functions bound to `const`, such as React components and hooks) followed by its first 200 lines, so the next read can target the right range. Each read is limited to 500 lines and 12 KiB of formatted output. Limits shape the result rather than rejecting it: a range that overflows the byte budget returns the lines that fit and the exact `start_line` to continue with, and a single line longer than the budget is shown cut and marked as not exact source. A lone `start_line` reads the next chunk forward, a lone `end_line` reads the chunk ending there, and ranges clamp to the file with explicit notes about preceding or remaining lines. Search returns at most 30 matches and 8 KiB, with explicit truncation notices. A search that finds nothing says what it looked for, how (literal text or a regular expression) and in how many files, so it is not mistaken for proof about files it never opened: ignored and hidden files are not searched, and a glob that matches only such files says so and names one. A literal query that is written like a pattern (`foo|bar`, `\.run\(`) and matches nothing is tried again as a regular expression, and the result says that it was. Targeted reads always read current file contents; previously inspected files are not blocked or served from a stale cache. A file of any size can be read, a spilled tool output included: what one call shows is bounded, not which file it may open.

Writes and exact edits to an existing file require a read in the current Builder workspace first. Builder compares the file with the version read and refuses the write if it changed; after resuming a session or restarting Builder, read the file again before editing it. New files do not need a prior read. Builder processes serialize their own writes with a workspace lock, but external editors do not use that lock, so a change in the brief interval before the atomic replacement may still race.

Shell commands retain bounded head and tail output separately for stdout and stderr.
A nonzero exit is a failed tool; a timeout after launch is uncertain because side
effects may already have happened. An identical timed-out command is not replayed
under a new call ID or a longer timeout. Inspect the workspace before authorizing
another attempt. Noninteractive runs exit nonzero for unresolved failures, denied
actions, or uncertain execution, even if the model's final answer says it is done.
An interactive session, where you read the answer, reports the task failed only
for a recorded research check that failed, a review that asked for more work, or
an edit that failed and was never redone, and it names which. An edit refused
because its path is outside the workspace is not one of these, since the file
tools never write there. Any other call that failed and was not
rerun successfully, such as a command that exited nonzero, is named after the
answer instead: an investigation that hit a dead end, such as a search that found
nothing, has not failed. Record a command as a research check when its failure
should fail the task.
A plain answer without verification remains unverified, not proof of success.
`doctor` also exits nonzero when required configured capabilities fail its probes.

`multi_edit` applies several edits to one file in a single write, and if any edit fails none are applied. It needs the same approval as `edit_file`. Its edits and `apply_patch`'s take the same two shapes, whichever the model sends: by text (`old` → `new`; it must match exactly once unless it sets `replace_all`) or by line (`start_line`–`end_line` → `new`). A line edit may leave out either bound: it follows from the lines `old` spans, or the edit covers one line. With `old` given, it must be those lines or occur in them (then only that text changes), so a stale line number fails instead of changing the wrong lines. Line numbers count from the file as it was; text edits apply in order after them. The names other edit tools use (`old_string`/`new_string`, `old_text`/`new_text`, `expected_old`) are read too, one edit given beside `path` or as a lone object is a list of one, and a `path` inside each edit is accepted when it names the call's file (edits of two files are refused: one call writes one file).

Tool arguments are checked against the tool's own schema. An argument the tool does not take is refused before anything runs, and the refusal names the arguments it does take, so a call is never run with part of what was asked silently dropped (a `read_file` with `offset`, say, instead of `start_line`). The one leniency is the old and new text of `edit_file` and `multi_edit`, which also read the names other tools give them: `old_text`/`new_text` and `old_string`/`new_string`. One response may request at most `pipeline.tool_calls_per_response` calls (default 128); the model is told the number with each request, and a larger batch is rejected whole before any of it runs.

A tool call the model writes out as text (`<tool_call>` or `<function=…>` markup in its answer) instead of through the tool-calling interface is not taken as the answer: it is not shown or run, and the model is asked again with a note saying why. A third such response in a row stops the run with a pending session and a message that the server is not parsing this model's tool calls (on llama.cpp, check `--jinja` and the chat template).

Consecutive reads, searches, file listings and subagent calls in one model response run in parallel (up to `parallel_tools`, default 8). They are still claimed, recorded and displayed in call order, and a group never spans an edit or command, so a read after an edit sees the edit. A side-effect-free call interrupted before its result was saved closes as a retryable failure instead of an uncertain outcome that pauses the session.

`subagent` delegates a task to a separate agent with its own context. By default (`isolation: "readonly"`) it investigates: it sees only `list_files`, `read_file`, `search` and `code_search`, runs under read-only approval whatever the parent's mode, and cannot start further subagents. With `isolation: "worktree"` it gets write, edit, patch and shell tools inside an isolated temporary git worktree; the parent's tree is untouched unless `apply_patch: true` applies its verified diff, which follows the parent's approval mode and is refused in read-only or plan mode. Only its final report (and, for a worktree, its diff summary) returns to the main conversation, so a broad investigation does not fill the main context with file contents. A background subagent (`background: true`, or the session's default) reports when it finishes: the report arrives as a follow-up turn once the conversation is idle and not paused on an interrupted turn (after `/retry`, `/cancel`, `/rewind` or your next message). A report not yet delivered when Builder stops is kept and delivered when the session resumes, and a background subagent still running when Builder stops is marked interrupted, which the parent is told the same way; one another Builder process still runs is left alone. A delivery that cannot be saved waits for your next input before it is tried again. While one runs, the status line shows what it is doing now: its finished actions and its current phase (waiting for the model, reading N of M prompt tokens, thinking, preparing actions, writing, or summarizing its own context with a percentage), followed by whether its model is sending data or how long it has been silent. Its row shows how many tool calls it made. Several subagents run at once. `subagent_parallel=0` (the default) automatically uses the model server's advertised parallel capacity, up to 8 and the `parallel_tools` limit. Builder probes llama.cpp's `GET /props` (`total_slots`) once per provider connection with a two-second timeout, preserving authentication and proxy path prefixes. It includes the detected capacity and effective concurrency in the main agent's prompt and enforces that limit when running subagents. The main agent waits during delegation, so no slot is reserved for it. Unsupported servers, including Ollama endpoints without this metadata, or failed probes fall back to 3; this is a local fallback, not a claim about server capacity. Set `subagent_parallel` to 1–8 for an explicit cap (also bounded by detected capacity). Existing saved nonzero settings remain caps; use `config pipeline set subagent_parallel=0` to enable automatic sizing. Reconnect/restart Builder after changing server capacity. Slots can be shared with other clients. A subagent has no round budget. It investigates until it answers or until its context is full. It never summarizes its own context. Before the profile's `compact_at_percent` point, leaving room for the report and one larger retry, it stops exploring and is asked, without tools, for its report. Summarizing would cost a local model many minutes and drop the detail the report needs. A report cut off by the output limit is retried once with up to twice the room. If no report can be written, the parent receives the subagent's evidence instead of an error: the files it read, and each search or listing with what it found, within the 16 KiB report limit. Its row then reads `N tool calls · no written report, evidence returned`. Its transcript is saved as a linked child session: it is excluded from `builder sessions` and the browser chat list, and the report's session prefix works with `builder export`. Disable with `config pipeline set subagents=false`.

| Mode | Reads | File edits and shell |
| --- | --- | --- |
| `--approval ask` (default) | Automatic | Each action asks; denied if stdin isn't a terminal |
| `--approval read-only` | Automatic | Denied |
| `--auto` or `--approval trust` | Automatic | Authorized automatically, except what `[permissions]` denies or asks about |

`--auto` works with chat, `run`, and `resume`. It is an invocation flag, is not saved as a default, and cannot be combined with an explicit `--approval`. The banner/status show auto mode. It skips approval prompts; workspace boundaries, timeouts, and uncertain-execution safeguards still apply.

A session keeps its approval mode. Resumed without `--approval` or `--auto`, it starts in the mode it was left in, with two exceptions: a session left in trust resumes in ask (and says so), since trust is never resumed unasked; and a session started `--approval read-only` stays locked read-only, so neither `/approval` nor a remote run lifts it. Resume it with `--approval ask` or `--approval trust` to change that. A remote chat's mode is chosen per run and is not saved.

The approval prompt shows the full proposed content, exact replacement, or shell command. A shell command runs until it exits, however long a build or test suite takes; the model sets `timeout_secs` only for a command that may never exit, such as a server, and `pipeline.command_timeout_secs` (default 0, no cap) caps every command when set. Cancelling the turn kills the command's process group. Edits require an unambiguous old-text match. Replacements use a temporary file plus rename; existing files are backed up under `.builder/backups/`. Parent directories must already exist. Search and listing respect ignore files. File tools reject workspace escape paths and symlinks pointing outside the workspace, and protect `.git` and `.builder` internals.

**Allowlists.** `[permissions]` in `config.toml` lets chosen actions skip the prompt under `--approval ask` in interactive chat and `run`:

```toml
[permissions]
allow_tools = ["edit_file"]
allow_shell_prefixes = ["cargo test", "git status"]
```

`deny_*` and `ask_*` lists sit beside them, with the same syntax:

```toml
[permissions]
deny_tools = ["shell_bg"]
deny_shell_prefixes = ["rm", "git push"]
ask_tools = ["write_file"]
ask_shell_prefixes = ["cargo publish"]
```

**Deny and ask.** A `deny_*` entry is refused and an `ask_*` entry is put to you, whatever the approval mode. Both are enforced where tools run, so they hold under `--auto`, `--approval trust` and `/approval trust`, and for every caller: chat, `run`, remote chats, scheduled runs and subagents (a subagent works under its parent's rules). Every action is judged again at the one place it is started, so a tool that acts on the model's behalf cannot skip the rules: `research` `verify`, `candidate_test` and `candidate_apply` (its commands and its file edits), `shell_bg`, and the commands and edits of a subagent's worktree all answer to them. An action that needs asking about, in a place where nobody can answer (inside `research`, a subagent), is refused, not run; the refusal begins `NEEDS APPROVAL` and a deny begins `DENIED`, and both say which entry matched. The approval prompt gives the same reason. An entry that can never match is a configuration error naming the field and the entry, for your file and a project's alike: a blank entry (it matches nothing), a line break, a wildcard (`*`, `?`, `[`; a rule is `rm`, not `rm *` or `Bash(git push:*)`), shell syntax (`;`, `|`, `&&`, `$`, quotes, redirections), a leading `-` or a leading `NAME=value`. A trusted project may add `deny_*` and `ask_*` entries and may only keep fewer of your `allow_*` entries (see [Project settings](#project-settings)). Scheduled runs and remote chats open the same config stack as a chat, so a trusted project's additions reach them too (a project that is not trusted adds nothing anywhere).

**A guardrail, not a sandbox.** These rules catch a model's mistakes and the common ways of spelling a command differently. They are not a security boundary and do not make a command safe to run: what a program does with its arguments, and what a script or an interpreter runs, is outside what a command line states. The boundary is the optional OS sandbox below. Hooks (`PreToolUse` and the others) and MCP servers run outside these rules, since both come from your own configuration: a hook's command and an MCP server's process are started directly, and an MCP tool is matched by its tool name only (a `run_command` MCP tool is not covered by `deny_shell_prefixes`). Commands you type yourself with `!` are not judged either.

Every tool call is judged in this order, and a step that refuses ends it:

1. a `deny_tools` or `deny_shell_prefixes` entry refuses it. The model is told it was denied by configuration;
2. plan mode refuses a write or a command, and so does `--approval read-only`. A call refused at step 1 or 2 never reaches a hook, so no hook has a side effect for a call that can never run;
3. a `PreToolUse` hook may refuse it. A hook can only restrict: exiting 0 means it has no objection, never that the call is approved, so no hook can lift a deny. It runs before you are asked, and a call it blocks is never put to you;
4. an `ask_tools` or `ask_shell_prefixes` entry puts it to you even under trust, and refuses it where nobody can answer (a scheduled run, a subagent working in an isolated worktree, a command run by `research`, or `run` without a terminal). Session grants and `allow_*` entries never answer an ask;
5. session grants and `allow_*` entries approve it;
6. the approval mode decides the rest;
7. if the call ran, its `PostToolUse` hooks run (described under hooks, below).

`deny_tools` and `ask_tools` name tools as the model calls them (`shell`, `write_file`, an MCP tool's name), compared without regard to case. An entry for `shell` also covers `shell_bg`, which runs the same command in the background. The file-writing tools (`write_file`, `edit_file`, `multi_edit`, `apply_patch`) are separate names, and `builder config validate` warns when an entry names some and not all of them, and says which are missing. A deny applies to every tool; an ask applies to tools that write or run something, since reading is never put to you. Saving a memory (`memory_upsert`) and forgetting one (`memory_forget`) are writes: ask mode puts them to you, plan mode refuses them, and a read-only run is offered only `memory_search` and `memory_get`. `config validate` also warns about an `ask_tools` entry for a tool that only reads (it is derived from each tool's risk: `read_file`, `list_files`, `search`, `code_search`, `memory_search`, `memory_get`, `todo_write`, `shell_logs`, `read_skill` and the like), which would never ask; about `research` and `subagent`, of which only the operations that run commands or change files are asked about; and about a name that is no tool, with a hint for a typo.

A shell prefix is matched against the commands a command line would run, not against how it is spelled, one word at a time (`git push` matches `git push origin` and never `git pushx`). Builder reads the line as a POSIX shell does:

- quotes, backslashes and line continuations are removed, and a path is reduced to its program (`/bin/"r"m` and `\rm` are `rm`; `rm.exe`, `.cmd`, `.bat` and `.com` are `rm`);
- every segment of `;`, `&&`, `||`, `|`, `|&`, `&` and newlines is checked, and so is everything inside `$( )`, backticks, `<( )`, here-document bodies the shell expands, subshells, `{ }` groups, functions, and `if`, `while`, `until`, `for` and `case` bodies; the text of `trap` and the value of an `alias` are parsed as command lines too;
- wrappers are seen through with their own options and, for `env` and `sudo`, their `NAME=value` words: `env`, `sudo`, `doas`, `nice`, `ionice`, `nohup`, `setsid`, `timeout`, `time`, `command`, `builtin`, `exec`, `xargs`, `stdbuf`, `chrt`, `busybox`, `toybox` and `watch` (`timeout 5 nice -n 5 rm x` is checked as `rm x`, and the wrapper itself is checked too, so `deny_shell_prefixes = ["sudo"]` works). `command -v`, `command -V`, `type`, `which` and `hash` look a name up and run nothing, so they are not matched;
- `find -exec`, `-execdir`, `-ok` and `-okdir` check their command, and the string of `sh -c`, `bash -c`, `zsh -c` and the other shells (`dash`, `ksh`, `ash`, `hush`, `mksh`, `yash`, `nu`, `xonsh`, `elvish`, `pwsh`, `powershell`, `cmd /c`, and so on, also behind `busybox` and `toybox`) is checked, parsed in turn. Options may stand between `-c` and the string, and `--` ends them (`sh -c -- 'rm x'`, `bash -xc -x 'rm x'`);
- the global options of `git`, `cargo`, `rustup`, `docker`, `podman`, `kubectl`, `npm`, `pnpm` and `yarn` are skipped to reach the subcommand, so `git -C . push`, `git -c a=b push` and `git --no-pager push` are `git push`. An alias given on the command line runs: `git -c alias.p=push p` is `git push`, and `git -c 'alias.p=!rm x' p` runs `rm x`. So does every git setting that names a program (`core.fsmonitor`, `core.sshCommand`, `core.pager`, `core.editor`, `diff.external`, a `credential.helper` or filter command, `GIT_SSH_COMMAND`, `GIT_EXTERNAL_DIFF`, `GIT_PAGER`, `GIT_EDITOR` and `GIT_ASKPASS` assigned on the line) and the git subcommands that take a command (`rebase -x`/`--exec`, `submodule foreach`, `bisect run`, `difftool -x`, `filter-branch`, `--upload-pack`): the command they name is checked as one the line runs;
- program names and rules are always compared without regard to case. `RM` runs `rm` on a case-insensitive volume wherever the workspace lives (a program is found through `PATH`, not in the workspace), so Builder does not probe the filesystem; the price is that `RM` is refused on a case-sensitive system where it would not have run. (The other words of a rule are folded too: a rule `kubectl delete ns Prod` also matches `ns prod`.)

**What falls back to ask.** Where the line does not say what will run, Builder does not guess and does not let it pass: the payload is *opaque*, and an opaque payload only ever asks, never denies (a deny needs a command it resolved). It asks when any `deny_shell_prefixes` or `ask_shell_prefixes` entry starts with a program that is named anywhere on the whole line, because that is the program the payload could be, even under `--auto`. The prompt, or the refusal where nobody can answer, says "could not see through" and what. With no shell deny or ask entries nothing is resolved and nothing falls back. One kind of construct hides the program itself, so it asks whenever any shell deny or ask entry exists, whether or not the line spells the ruled program: a command named by an expansion (`$X x`, `$x$y a`, `r${u}m x`, `$(which rm) x`, `$HOME/bin/tool`, a backtick or a glob in command position), an `awk` program that calls `system(` or pipes to or from a command, a `sed` script with an `e` command or the `s///e` flag, and `make -f -` or `make -f /dev/stdin`. A command word written as `$'\x72m'` is decoded (ANSI-C quoting) and read as `rm`, so it is refused, and `"r""m"`, `\rm` and `r\m` are `rm` too. A `g`-prefixed GNU tool (`gxargs`, `genv`, `gtimeout`, `gnice`, `gfind`) is read as the tool, and `xcrun` as a wrapper. The opaque constructs are: `eval`, `source` and `.`, a shell that reads a script file or standard input (`sh script.sh`, `echo rm | sh`, a here-document fed to `bash`), a `sh -c` string built by an expansion, an interpreter given code (`python -c`, `perl -e`, `ruby -e`, `node -e`, `php -r`), `man -P`/`--pager`/`-H` and an editor given a command (`vim -c`, `+cmd`), launchers it cannot unwrap (`su`, `ssh`, `flock`, `strace`, `chroot`, `unshare`, `nsenter`, `script`, `expect`, `parallel`, `at`, `batch`, `crontab`, `ed`), a launcher that starts a command it is given (`coproc`, `taskset`, `numactl`, `setarch`, `arch`, `unbuffer`, `pkexec`, `runuser`, `systemd-run`, `caffeinate`, `proxychains`, `proxychains4`, `tsocks`, `torify`, `tmux`, `screen`, `dtach`, `zellij`, `sg`, `mise`, `asdf`, `direnv`, `uv`, `uvx`, `poetry`, `pipenv`, `bundle`, `rustup`, `npx`, `bunx`, `nix`, `nix-shell`), `xargs` given a command that itself runs commands or fed one (`echo rm | xargs env`), a git setting or a `git` subcommand that cannot be read statically (`git $X`, a word after `git` that is not a git subcommand, because it may be an alias, a setting taken from the environment), an option of a wrapper or subcommand tool it does not know, text that does not parse (an unclosed quote), and nesting deeper than eight levels. Most of these are not commands you worry about (`man bash`, `uv run pytest`, `bash scripts/test.sh` name no ruled program and are left alone), but `bash scripts/test.sh rm` is put to you. A command that matches a deny is refused even if another part of it is opaque.

**What a deny does not cover.** It judges what the command line states. Two gaps are deliberate and stay open: running a script file (`bash script.sh`, `python x.py`, `source x.sh`, `./script.sh`) is allowed, so a model that writes a script and then runs it gets around a rule on what the script contains, and copying a binary under a new name (`cp /bin/rm ./z; ./z x`) is out of scope. The rules are a guardrail; the real boundary is the OS sandbox below. It also does not see: code that runs inside an interpreter from a file, a script or Makefile the command runs (`./script.sh`, `python script.py`, `make clean`, an `npm` script, `npm exec`/`pnpm exec`/`yarn exec`/`dlx` are not resolved), a shell alias or function defined elsewhere, a symlink that renames a program, or the same job under another name (`pip3 install` and `python -m pip install` for `pip install`, `find -delete` and `git clean -fd` for `rm`, `rm -fr` for `rm -rf`, `git push -f` for `git push --force`). Rules are prefixes of words, so they match the words you wrote, not what a program does with them. Neither are these, which tests keep as known limits: a synonym of a subcommand your rule does not spell (`gh pr -R x merge` for `gh pr merge`, `pnpm recursive publish`, `yarn npm publish`, `docker image push`), an expansion after the subcommand where a rule names more words (`git remote $X` for `git remote add`), and `xargs -a list` and other programs that run what they are given in their own way. A program of a local path name over-matches (`./rm` is `rm`). The resolver reads POSIX shell syntax; on Windows, where commands run under `cmd /C`, `cmd` and PowerShell strings are read as POSIX and `.exe` is dropped, but caret escapes (`r^m`), `%VAR%` expansions and backslash paths (`C:\bin\rm`) are not understood, so rules are less reliable there. Treat `deny_*` as a guard against the agent's mistakes, not as a sandbox; use the optional OS sandbox below for confinement.

`allow_tools` names tools approved at every risk level. A shell prefix matches whole tokens (`cargo test` allows `cargo test --workspace`, not `cargo test_evil`), and a command containing `;`, `&&`, `||`, `|`, `&`, backticks, `$(`, a redirection or a newline never matches one. The allowlists never override `--approval read-only`, which denies every write and command, and `--auto` approves everything not covered by `deny_*` or `ask_*`. Unknown fields in the table are rejected.

The approval prompt also offers session grants. For a tool other than a shell command, `[a]lways` approves every later call of that tool at the same risk level (a grant for a verification run does not cover applying a patch). A shell command never offers `[a]lways`: it offers `[p]`, which names exactly what it grants. For an ordinary command that is the program with any arguments (`` `ls` with any arguments ``); for a subcommand tool it is the subcommand (`` `cargo test` with any arguments ``). Everything that could approve more than you saw grants only that exact command, compared as written (trimmed at both ends, never with whitespace inside it collapsed): shells (`sh`, `bash`, `zsh`, `busybox`, ...), interpreters (`python*`, `node*`, `ruby*`, `perl*`, `java`, ...), wrappers and launchers (`env`, `sudo`, `nice`, `timeout`, `xargs`, `ssh`, ...), `awk`, `sed`, `tar`, shell builtins (`eval`, `exec`, `source`), `make` and `just`, downloaders (`curl`, `wget`), destructive binaries (`rm`, `dd`, `mkfs*`, `chmod`, `chown`), subcommand tools given a leading flag (`git -C . push`), and the subcommands that run code (`npm`/`yarn`/`pnpm` `run`, `exec`, `x`, `dlx`; `npx`, `bunx`, `uvx`, `pipx` `run`; `cargo run`, `go run`, `docker`/`podman` `run` and `exec`, `kubectl exec`). The program name ignores quotes, backslashes and the directory, so `"sh"` and `/bin/sh` count as `sh`; a command whose first word is an expansion, glob or assignment (`$SHELL`, `FOO=1 cmd`) and compound commands offer no `[p]`. `/approval` shows the approval mode of the session and `/approval ask|read-only|trust` changes it for the rest of it, as `--approval` sets it at start. A session started with `--approval read-only` stays read-only: `/approval` refuses to lift it, and neither `/profile`, `/model` nor `/escalate` changes the mode. Session grants end on `/profile`, `/escalate`, an automatic profile switch and `/clear`, and `/status` lists them. Remote chats and scheduled runs do not use these allowlists or grants (they do apply `deny_*` and `ask_*`; a remote chat puts an ask to the browser's approval prompt, a scheduled run refuses it).

By default shell commands run with **your user permissions**, not in an OS sandbox, and can access paths outside the workspace (see the optional sandbox below). On Unix, Builder owns a process group and terminates its non-detached descendants when a tool completes, times out, or is cancelled. Deliberately detached descendants are outside that guarantee; Windows currently kills the direct child only. File path checks are not an OS security boundary against concurrent malicious filesystem changes.

Hooks and MCP servers run commands, and project settings choose which of your profiles a session talks to, so a workspace's own `.builder/hooks.toml`, `.builder/mcp.json`, `.builder.toml`, `.builder/config.toml` and `.builder/config.local.toml` (the *gated files*) are ignored until you trust the workspace. One check decides for all of them. Each start reads the gated files once (at most 1 MiB each, refusing a symbolic link anywhere on the path and anything that is not a regular file; on unix each path component is opened without following links and the file is read through that open, so a link swapped in while it is read is refused; on other platforms the path is re-checked after the read, which is best effort and does not stop a process that races it) and works from those bytes: the fingerprint, the review, the project settings, the hooks and the MCP servers all use the same read, so a file changed while a start is under way cannot be honored under a trust it was not reviewed for; the next start reads it again. An ignored file is read but not honored or parsed at start, so a malformed one cannot stop a session in an untrusted workspace. Your user-global `hooks.toml` and `mcp.json` always apply; they live in Builder's config directory, which follows `--home`/`BUILDER_HOME`, then `XDG_CONFIG_HOME`, then `~/.config/builder`.

Trust is recorded only in your user `config.toml`, as `trusted_workspaces`. An entry is a path, or a path with a fingerprint:

```toml
trusted_workspaces = [
  { path = "/work/repo", fingerprint = "9f2c..." },  # trust by content
  "/work/legacy",                                    # trust by path
]
```

A fingerprint is a SHA-256 over the gated files' paths and contents (a file that is absent counts too). A pin also records a digest per file, so the review of a changed workspace marks which files were edited, added or removed since you trusted it; a pin written before that says only that something changed, and trusting again records the files. While it matches, the workspace is trusted; if any gated file is edited, added or removed, for example by a `git pull`, the workspace is untrusted again until you grant it again. A plain path entry is **trust by path**: whatever the gated files say later is honored at the next start without a prompt, so list a workspace that way only if you review every update to it. `builder trust` always writes the fingerprint form.

- `builder trust [PATH]` reads the gated files, shows the review described below, and on `t` records the canonical path and the fingerprint of the bytes it showed (default: the `-C` workspace). It needs a terminal at both ends; in a script, read the files and pass `--yes`, which skips the review and the question and pins the files as they are. A workspace with no gated files is trusted without a question, which is also how to load the skills of a workspace that has nothing else. Run it again after reviewing a change.
- `builder untrust [PATH]` removes the entry, whichever form it has, and works for a directory that no longer exists.
- `/trust` in a conversation does the same, with the same review and question, for the session's workspace and says it applies at the next start.
- An interactive start (`builder`, `builder chat`, `builder resume`) with a terminal on stdin and stderr, in a workspace whose gated files are untrusted or changed, stops before loading them and shows the review. Answer `t` to trust (the files then load in this same start, and they are the bytes that were shown); anything else, including Enter, is "not now" and the files stay ignored. If trust cannot be recorded, or the review is refused, the start goes on untrusted with the notice. With stderr redirected there is no prompt, since the review would go to the log: the start reports the notice instead.
- The review is the workspace's own text, so it is treated as hostile, and it is shown verbatim: nothing is redacted, summarized or clipped, because anything left out could be the part that matters. It shows each hook's event, name, command, tools, path globs, timeout and `fail_open`/`run_on_error`; each MCP server's name, whether it is `enabled`, its command line, its timeout, a note when it replaces a server of the same name in your own `mcp.json`, and the environment it sets as `NAME=value` (a value such as `NODE_OPTIONS=--require ./x.js` is the payload, and a changed value changes the pin); and every setting the project files make, with its value (a `system_prompt` is read in full). A long command or value is wrapped over as many lines as it needs. Only printable ASCII is shown as itself, and a backslash is doubled; every other character (controls, bidi and zero-width characters, combining marks, look-alike spaces, private-use characters, and every non-ASCII letter) is written as `\u{..}`, so it cannot hide, reorder, overlay or erase text, and an unterminated terminal escape in a command is shown, not obeyed. Every row is shown; a workspace with more than 200 rows (or a review that wraps past 600 lines) is refused and the prompt is not shown, with a message sending you to read the listed files, after which `builder trust --yes` trusts them as they are. A gated file that is a symbolic link, is not a regular file or is over 1 MiB is listed as refused and never loaded. The review parses the files to describe them (bounded by the 1 MiB limit), after you ask for it.
- The notice a non-interactive start prints quotes the workspace path for the shell, so the command it suggests can be copied as it is; a path with anything but printable ASCII in it is not printed, and the notice says to run `builder trust` from inside the directory.
- A gated file that is refused (a symbolic link, not a regular file, over 1 MiB) or does not parse is listed under "Files that will not load", with what trusting it does: a hooks file that cannot load refuses every tool call, an MCP file that cannot load fails MCP loading, and a project file that cannot load makes every start fail, until it is fixed. `builder trust --yes` says its grant was not reviewed.
- The model's file tools, worktree apply and research apply refuse writes to every gated file, `.builder.toml` included, so a model cannot edit the settings that govern its next start. Names are compared with ASCII case folded on every platform, so `.BUILDER/hooks.toml` and `.Builder.toml` are refused as well, also when they do not exist yet (a case-insensitive volume would open them as the gated files). The file tools also refuse `.git/config`, `.git/hooks/**` and `.git/info/attributes`, which git later runs or acts on outside Builder. **With the sandbox off (the default), a shell command can still edit these files and the gated files**: a pin makes an edit to a gated file show as a change at the next start, but `.git/config` (`core.fsmonitor`) and `.git/hooks` run on your next git command with nothing to catch them. Turn the sandbox on to make them read-only to commands.
- Upgrade note: a gated file that is a symbolic link used to be followed and hashed. A gated file that is not a regular file or is over 1 MiB used to be hashed too. They are now refused, so a workspace pinned with such a file shows as changed once, until you review and trust it again (which then honors nothing from that file).
- `builder run`, scheduled runs, `builder remote`, `builder models` and `builder doctor` never prompt. They ignore the gated files and report a one-line notice that names them and says to run `builder trust`: `run` and `doctor` print it, a scheduled run records it in its history entry (`Notice: ...`), and a remote run lists it among the notices in its status. The same notice reports a trusted hooks file that failed to load.

The gate covers the five gated files and nothing else. Workspace skills (`.agents/skills`, `.builder/skills`) and workspace instructions (`.builder/AGENTS.md`, `.builder/rules/*.md`) are instructions for the model, not commands Builder runs, so neither is part of the fingerprint. Instructions load without trust. Skills load only from a trusted workspace: an untrusted one starts with your own skills, and the notice names the skill directories it ignored. A later change to a skill does not ask again, and the review says so. Under the sandbox, `.builder`, an existing `.builder.toml`, `.git/hooks`, `.git/config` and `.git/info/attributes` are read-only (the list is derived from the gated files); a root-level gated file that does not exist yet, `.builder.toml`, cannot be bound read-only, so a sandboxed command can create it. Under a pinned entry that only makes the workspace untrusted at the next start; under trust by path it is honored then.

File tools never read or write anything inside the config directory, even when the workspace contains it (a workspace of `~`).

Your own skills (`skills/` in the config directory) come first: a workspace skill of the same name is ignored, never loaded in its place. Between a workspace's own two directories, `.builder/skills` wins over `.agents/skills`.

A hooks file that fails to load blocks every tool call with the reason. Your own `hooks.toml` has to be a regular file of at most 1 MiB; like `mcp.json`, it is refused when it is a symbolic link. A `PreToolUse` hook answers with its exit status or with one JSON object on stdout: output that starts with `{` and is not one complete object, or is longer than 4 KiB, blocks the call unless the hook sets `fail_open`; any other text is ignored on exit 0. `PreToolUse` hooks run for every tool call that no deny, plan mode or `--approval read-only` has refused already, read-only ones included, and receive the call as JSON on stdin with its raw, unredacted and untruncated arguments, so a guard sees the whole command or file content however long. Hook commands run with the workspace root as their working directory, which the agent can edit: point hooks at scripts by absolute path, outside the workspace. Hooks for a batch of parallel reads run concurrently, so a stateful hook must tolerate overlap. `PostToolUse` hooks run once for every tool call that ran, from the same place as `PreToolUse`: file and shell tools, reads, MCP tools, `read_skill`, subagents and worktree subagents, `research` (including `candidate_apply`), memory tools and `todo_write`. A call that was refused, blocked by a `PreToolUse` hook or declined by you does not run them. Each hook's output is appended to the call's result, so the model reads it in its next request, and a hook marked `run_on_error` also runs for a failed call and its output is appended to the error. A `research` result carries it in a `hook_feedback` field. A broken hooks file also blocks internal calls such as `/undo` and `/rewind`; fix or remove the file first. A research `candidate_test` and a worktree subagent run under the same hooks and sandbox policy as their parent.

With `BUILDER_SANDBOX` set to `1`, `true`, `yes` or `on` (case-insensitive), shell commands run in a Linux `bwrap` sandbox: read-only root, writable workspace and private `/tmp`, private PID/IPC/UTS namespaces, no capabilities, and no network unless `BUILDER_SANDBOX_NETWORK=1`. Credentials stay hidden: `~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.config/gh`, `~/.config/hub`, `~/.kube`, `~/.docker`, `~/.gnupg`, `~/.azure`, `~/.terraform.d` and Builder's own config directory are empty inside the sandbox, and `~/.netrc`, `~/.git-credentials`, `~/.npmrc`, `~/.pypirc`, `~/.cargo/credentials.toml` and `~/.cargo/credentials` read as empty read-only files, even when the workspace is your home directory or contains it. A workspace that is inside one of the hidden directories is refused. The workspace's `.builder`, `.git/hooks`, `.git/config` and `.git/info/attributes` (created empty when `.git` is a directory), and each submodule's `hooks` and `config` under `.git/modules`, are read-only so a command cannot plant code that later runs outside the sandbox. If one of them is a symbolic link, sandboxed commands are refused, since what it points to would stay writable. That also means `git config`, `git remote add` and `git checkout -b` fail inside the sandbox (git cannot rewrite a read-only `.git/config`); run them outside it. The rest of the host stays readable (`/etc`, other users' homes) and sockets such as `/run/docker.sock` stay connectable, so the sandbox limits writes and hides credentials but is not a full jail. The same setting can live in `config.toml`, where the environment variables, when set, still win:

```toml
[sandbox]
enabled = true        # BUILDER_SANDBOX
allow_network = false # BUILDER_SANDBOX_NETWORK
```

Both are booleans and unknown keys are rejected. A set variable decides whichever way it points (`BUILDER_SANDBOX=0` turns a configured sandbox off); an unset or blank one leaves the choice to the config, and with neither the sandbox is off. `BUILDER_SANDBOX_NETWORK` uses the same spellings; a value that is not one of them leaves the network off. A config that enables the sandbox where none can run refuses shell commands exactly as the variable does. The scheduler, the remote host and chat all read this table. A trusted project may turn the sandbox on and the network off, never the reverse. Commands are refused, never run unsandboxed, when `bwrap` is unavailable, when the platform is not Linux, or when `BUILDER_SANDBOX` is anything other than `1`/`true`/`yes`/`on` or `0`/`false`/`no`/`off`/empty. The proxy variables `HTTP_PROXY` and `HTTPS_PROXY` are passed to commands unchanged, userinfo included, so builds behind an authenticated proxy work; tool output masks the password.

## Configuration

Edit `~/.config/builder/config.toml` directly. `$XDG_CONFIG_HOME/builder/config.toml` overrides that default config root. On Windows the default is `%USERPROFILE%\.config\builder\config.toml`. `builder config init` creates a default file if absent and prints its path; the other config commands are optional editing helpers.

The authoritative SQLite journal, derived SQLite index sidecar, WAL files, session locks, model downloads, and remote token remain in the platform's local application-data directory. `BUILDER_HOME` or `--home` explicitly keeps both config and data in the chosen directory. On first default launch, Builder copies a legacy data-directory config to the normal config directory if it has no config yet. The copy preserves comments and credentials, uses owner-only permissions on Unix, and never overwrites an existing destination. Original config and data remain in place; subsequent edits belong in the new file. Config files are bounded to 1 MiB.

Conversations and tool output are stored in plaintext locally; endpoint keys are kept out of the database by Builder's transport.

```toml
default_profile = "local"
# Days a picture you attached may go unused before it is deleted from the
# session database (0 keeps every picture). Your own file only: a project
# cannot set it. See "Sending images".
image_retention_days = 30

[profiles.local]
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"
# api_key_env = "MY_MODEL_API_KEY"
stream = true
tools = true
# context_tokens = 65536  # left out: the window the server reports (see below)
max_output_tokens = 16384
max_attempts = 5
connect_timeout_secs = 10
idle_timeout_secs = 300
request_timeout_secs = 900
# "current_turn" (default) | "strip" | "send" — see below
reasoning_history = "current_turn"
```

These are the built-in defaults. `context_tokens` has none: left out, the window is what the server reports for the model it has loaded, or 65,536 tokens when it reports nothing (see [Context window and progress guards](#context-window-and-progress-guards)). Earlier versions defaulted to `context_tokens = 32768`, `max_output_tokens = 4096` and `idle_timeout_secs = 300`; a profile that omits a field now gets the values shown, while a value written in `config.toml` is always kept.

`reasoning_history` decides whether an assistant turn's reasoning
(`reasoning_content`) goes back to the server with the history. Thinking stays
on either way; this only controls what earlier turns carry. `current_turn`, the
default, replays `reasoning_content` for assistant tool-loop rounds belonging to
the active user turn (so interleaved thinking stays coherent across multi-step
tool calls) and strips it once a new real user turn begins. `strip` removes
visible reasoning from every prior assistant message. Reasoning is still saved
in the transcript and shown in the browser. `send` returns it on every turn,
and token estimates, the status percentage and automatic compaction then count
it. A saved `"auto"` or `"current-turn"` is read as `current_turn`. Memory extraction requests
always run with thinking switched off on llama.cpp servers.

On a template with Qwen's `preserve_thinking` switch, a stripped history still
renders an empty think block for every earlier turn. Add `preserve_thinking =
false` to the profile's `extra_body.chat_template_kwargs` to render earlier
turns as visible output only. With `current_turn` or `send`, set it to `true`:
Builder ends each request with a note of its own, sent as a user message, and
such a template otherwise drops the reasoning of every turn before it.

`strip` makes a local model work out a long task again after every tool call,
since it cannot see what it decided the round before. If each round thinks for
minutes about the same design, use `current_turn`, and cap a single response's
thinking with `reasoning_budget_tokens`. With `strip`, Builder tells the model
that its reasoning is discarded, so that it writes its findings and decisions
beside its tool calls.

A reply that is empty, or whose tool call has arguments that are not valid JSON,
is discarded and asked for again within `max_attempts`, with a note that says
what was wrong. So is a reply that is only reasoning, with no answer and no tool
call. That retry ends with a short note that
tells the model to act and quotes the end of the discarded reasoning (whatever
`reasoning_history` says), and turns thinking off for that response where the
server has a switch for it (llama.cpp, or a `chat_template_kwargs` entry in
`extra_body`). These notes are never saved. While tools are offered, a reply whose
whole text is an API error body, such as `{"message":"Too many tokens"}`, is
asked about once in the same way: a model cut off in the middle of its reasoning
can write one, and it would otherwise end the turn as the answer. If the model
repeats it, it is taken as the answer.

`stream_usage = true`, the default, asks streamed Chat Completions responses
(`api = "openai"`) to include token usage (`stream_options.include_usage`),
which calibrates the context estimate. Set it to `false` for a server that
rejects the `stream_options` field. It applies to Chat Completions only: the
Responses API, Claude and Gemini always report usage in the stream and have no
such switch. With it off the estimate stays uncalibrated at Builder's
conservative byte count, roughly twice the real prompt, so automatic
compaction starts earlier.

### Layered configuration

The profile a session runs is built from layers, lowest first:

1. **Your profile** in `config.toml`, the only file Builder ever writes.
2. **The model's entry**, `[profiles.NAME.models."MODEL-ID"]`, for whichever model the session ends up on.
3. **Project settings**, from a trusted workspace (below).
4. **The session's overrides**: what `/set` and `/model` change, saved with the session and restored by `resume`.
5. **This invocation's flags** (`--model`, `--base-url`, `--set KEY=VALUE`, `--pipeline`), which are never saved.

A later layer wins for the setting it names. The project's values and the flags exist only in memory: `/set save`, `config set` and every other writer change your own profile alone, so nothing a project or a flag said is ever copied into `config.toml` or into a session, and a value stops applying the moment its file or flag is gone. A flag given on `resume` applies to that run and leaves the saved overrides as they were.

**Switching profile.** `/profile`, `/model PROFILE/MODEL`, a routing or fallback move to another profile, and a `--pick-model` choice of another profile all derive the new profile the same way: from that profile's own settings, with the project's values worked out for it (so its `[pipeline]` and routing still apply), without the session's overrides (they described the profile you left; a model you chose is the one override that carries over), and with only the flags that are not about an endpoint. Whether the flags carry over is decided by the endpoint, not by the profile's name: `--base-url`, `--model`, `--effort`, and the `--set` keys that describe a model, a server or a budget (`headers.*`, `env_headers.*`, `extra_body.*`, `completion.*`, `api`, `api_key_env`, `context_tokens`, ...) do not follow a move to another endpoint, so a profile never receives another profile's address, and its own credentials are never sent to an address typed for a different one. That includes `/profile NAME` naming the current profile after `config.toml` pointed it at another server, and a profile a run's routing moved to. Builder says which flags stopped applying (`Flags set for another endpoint no longer apply on 'cloud': base_url, model`); Flags such as `--set stream=false`, `max_attempts` and `--pipeline` keep applying. The flags belong to the endpoint they were typed for: a switch keeps only the portable ones, and the rest apply again when the session returns to that endpoint. A `/profile` naming the current profile on the server it was on (including one you moved with `/set base_url=`) is a reload: your overrides, the flags and the session's approvals stay. The router only proposes a move the session could start on: the target is checked as a session start would check it (the references it follows must resolve), against the project's, `/set` and flag values, in a run and in the remote host alike; a refused role or fallback is said, next to the original failure when it ends the run. A resumed session whose profile `config.toml` has pointed at another server since it was saved loses its endpoint-bound `/set` overrides, and says which. The same rule decides what a remote chat on a profile other than the one the host started on takes from the host's flags.

The session's profile and its overrides are saved together before the switch takes effect, so `builder resume` finds either the old profile with its overrides or the new one with its own. If that write fails the switch is refused and nothing changes. After `/profile cloud`, `builder resume` reopens `cloud`; so does a resume that began on another profile with `--profile`, `--model PROFILE/MODEL` or `--pick-model`, which save the session's profile when it starts. The project's values come from the files read when the session started, so a trust that is revoked or a project file edited mid-session applies from the next start. A model you chose is saved as an override; where routing stands is saved beside it (see [`/routing`](#routing)).

`builder config show --effective` prints the resulting profile with credentials hidden, the project files in effect, and one line for every setting that did not come from your own profile: `pipeline.subagents: project file /work/repo/.builder.toml`, `max_output_tokens: session override`, `temperature: command-line flag`, `context_tokens: models."qwen3" in config.toml`. `builder doctor` prints the same view, so what you check is what runs. `--profile`, `--model`, `--base-url` and `--set` apply to it as they would to a run.

### Project settings

A repository can ship `.builder.toml`, `.builder/config.toml` and `.builder/config.local.toml`. They are read in that order, only for a trusted workspace (see [workspace trust](#workspace-tools-and-permissions); an untrusted workspace's copies are ignored, with a notice), and all three have the same, deliberately small vocabulary. A cloned or downloaded repository can contain any of them, `.local` included, so none is treated as yours.

```toml
default_profile = "cloud"            # one of your own profiles
favorites = ["cloud/big"]
system_prompt = "Prefer small, reviewable diffs."   # added to new sessions' system prompt

[routing]                            # planner, implementer, reviewer, small
reviewer = { profile = "cloud", model = "big" }

[aliases]
big = "cloud/big"

[pipeline]
subagents = false

[permissions]
deny_shell_prefixes = ["rm", "git push"]
ask_tools = ["write_file"]
allow_tools = ["edit_file"]          # keeps only entries your own list has

[sandbox]
enabled = true                       # only true
allow_network = false                # only false
```

What a project may do is choosing among your own profiles (every profile it names must exist in your config), setting `[pipeline]` values, adding text to the system prompt with `system_prompt` (up to 16 KiB; a session keeps the prompt it started with, so a change applies to sessions started afterwards, not to resumed ones, and subagents do not receive it), and tightening: `[permissions]` adds `deny_*` and `ask_*` entries (each entry is checked as yours are: an entry that can never match, such as a blank one, a wildcard or one with a line break, is an error naming the file) and `allow_*` lists keep only the entries your own list also has, `[sandbox]` can switch the sandbox on and the network off. A project alias may not redefine one of yours. When more than one file sets the same thing, the later file wins, except that lists accumulate. A project file that is invalid (a forbidden key after a `git pull`, say) stops every command in that workspace; `builder doctor` and `builder models` still run, without the project's settings, and report the file's error (`doctor` then exits nonzero, as it does for any problem it prints; a start-up error that is not the project's, such as an unknown `--profile`, is reported as itself).

Anything else is an error that names the key and the file, never the file's text: `base_url`, `api`, `api_key`, `api_key_env`, `headers`, `env_headers`, `transport`, `extra_body`, `model`, `reasoning_effort`, `completion`, `fallback`, `[models]`, `[profiles]`, `trusted_workspaces`, `image_retention_days`, `memory`, and a `[sandbox]` value that would loosen what you set: `enabled = false` and `allow_network = true` are refused rather than ignored.

### Aliases, favorites and per-model settings

```toml
favorites = ["claude/claude-sonnet-5-5", "local/qwen3"]   # profile/model

[aliases]
fast = "openai/gpt-4.1-mini"      # profile/model
cheap = "fast"                    # or another alias, up to 4 deep
bare = "qwen3"                    # or a model id on the current profile

[profiles.local.models."qwen3"]   # applied whenever this model is selected
context_tokens = 131072
max_output_tokens = 8192
stream = false
[profiles.local.models."qwen3".completion]
temperature = 0.3
```

Aliases and favorites name `profile/model` (the first `/` separates them, so `openrouter/meta-llama/llama-3` keeps its model id whole); a profile that does not exist, an alias loop and a chain over four aliases are errors in `config validate`. They are not server model aliases: a llama-gate's own aliases are resolved by the server. Aliases resolve when you type `--model` or `/model`, and favorites are listed first in the model picker (see [Choosing a model](#choosing-a-model)). `--model`, `--pick-model`, `/model` and the picker all read the same set: your aliases and favorites plus a trusted project's. A project alias may not redefine one of yours; between project files the later file wins, like every other setting. An alias may share a profile's name (the alias is read as the whole text, a profile only before a `/`), but not `reset` or `save`, the `/model` words, which the command would always take: `config validate` reports such an alias in yours. A project alias with one of those names, or with a `/` in its name (it would answer typed `PROFILE/MODEL` text), is skipped with a notice naming it, and the rest of the project's settings still apply. A profile may have any name, including those. `--model` and `--pick-model` cannot be combined, since both choose the model.

A per-model entry may set `context_tokens`, `max_output_tokens`, `reasoning_history`, `reasoning_effort`, `reasoning_budget_tokens`, `stream`, `tools`, `completion` and `extra_body`; what it leaves out keeps the profile's value. Its window and output budget must fit together once laid over the profile. The entry applies however the model is selected, including as a routing role's model (`routing.reviewer = "qwen3"`). A profile can also name `fallback` targets and `routing.small`, described next.

### Fallback targets

```toml
[[profiles.local.fallback]]
profile = "cloud"
model = "big"                     # optional; the target profile's own model otherwise
```

When the profile in use keeps failing in a way another attempt could have cured (a timeout, a rate limit, a server error, a dropped stream) and its own `max_attempts` retries have run out (or a reply has timed out with the longest wait it gets), the run continues on the first fallback target that has not failed. A rejection (a bad request, a refused key, an unknown model) never fails over, since every endpoint would repeat it. Only targets listed in your own config can be chosen; a project cannot add one. The move is a profile switch like `/profile`: session approvals end, the output allowance starts over for the new profile, and a notice names the failure and the target. The chain is the session's: a target that failed is not returned to (not by the chain and not by a routing role) until you pick a profile with `/profile`, and a chain with nothing left ends the run with the original error. A resumed session starts on its saved profile again.

### `/routing`

`/routing` shows each role (planner, implementer, reviewer, small): its target, the profile and model it resolves to, the endpoint, and whether the router would refuse it and why. The refusal is the router's own admission (references must resolve), so what the table says is what a run would do. Stall escalation is listed last. `[session]` marks a value set in this session rather than read from config.toml.

```
  Role routing for 'local'
    planner      (unset)
    implementer  (unset)
    reviewer     cloud/ [session] -> cloud · cloud-model @ https://cloud.example/v1
    small        (unset)
    stall        on [session]
```

- `/routing <role> <target>` sets a role for the session; `<target>` is a model, `profile/model` or `profile/`. `/routing <role> unset` clears it.
- `/routing stall on|off` sets `routing.escalate_on_stall`.
- `/routing tune [role]` opens the settings of the model a role runs on (or, without a role, the session's model): reasoning, sampling, limits, streaming and tools, each shown with the value it inherits from its profile. ←/→ step a value, Enter types one, `u` goes back to inheriting, `c` clears them all, `s` saves and Esc discards. Saving writes `[profiles.NAME.models."MODEL-ID"]` to config.toml, so it holds for every session, and applies at once; a value this session sets itself (`/set`, a flag, the project) still wins over it. Values the session could not run on are refused and nothing is written. Without a terminal it prints the settings.
- `/routing reset` drops the session's routing overrides.
- `/routing save` writes only the routing keys to config.toml and clears them from the session.
- With no arguments in a terminal, `/routing` opens one screen over every role and setting, which stays open while you change them: Enter on a role opens the model menu over your configured profiles (on the role's current target) and returns to the screen, `t` tunes the model the role runs on (a role whose model has settings of its own says `tuned`), `u` unsets a role, Space toggles stall escalation, ←/→ change the review cycles, `s` saves, `r` resets and Esc closes. Each change applies to the session as you make it, and the table is printed when you leave. Without a terminal (or with `--plain`) it prints the table.
- A change leaves a model you chose standing, unless it changes the target of the role the session is in now. Setting a role target again also forgets that the target failed earlier. While a role has the session on another profile, a change is kept for the session and takes effect when it returns to its own.

Roles set this way are saved with the session, and they apply again when you resume it. A resumed session lists them under its banner (`Routing set in this session: …`), because they move the session between models even though `/plan` is off. `/plan execute` moves the session to the implementer whether or not plan mode is on; `/plan off` leaves a model you chose with `/model` in place. With a planner role set, a run starts in the plan phase. A todo list moves it to the implementer, and so does the first file change the planner asks for: that call is not run, and the implementer makes the change from the plan, so no edit is ever split between two models. A reviewer you bring in with `/escalate` stays until you move the session: it makes the changes it finds needed itself, under the session's approval mode, and an edit never switches models. `/plan execute` goes to the implementer (the session's own model when none is set), and `/profile` to another profile. The same holds for a reviewer a stall brought in. Only the review stage of `/plan execute --auto` leaves changes to the implementer. Where the session stands (its phase, plan mode, an `/escalate` or review in progress, and an automated `/plan execute --auto` workflow) is saved as it changes, so `builder resume`, `builder run --session` and a remote chat's next run carry on where it was instead of planning again. A session saved before Builder kept this resumes implementing when its history shows a todo list or a file change, since a session never goes back to planning by itself. A review you asked for with `/escalate PROFILE` resumes on that profile, not on the configured reviewer. A phase whose role has since been removed resumes as implementation. An automated workflow paused by Ctrl+C goes on with `/retry`, also after a restart; a new message, `/cancel`, `/rewind` and `/undo` end it. A move the routing makes to another profile (to the reviewer, say) keeps routing with the roles of the profile it came from, also after a restart. A profile switch you make (`/profile`, `--profile`, `--model PROFILE/MODEL`, or a host fixed to one profile) starts routing over on the new profile, and `/clear` starts it over too, keeping `/plan`. On a server that hosts one model at a time, Builder says which model it is loading before the load starts, then prints `⇄ routing [phase] → …` once the switch is done. While subagents use another model on such a server, a switch the round can do without is put off until they finish; the move to the implementer and an automated workflow's handoffs wait for them instead, since the round cannot go on without them (Ctrl+C ends the wait).

Every change is the same override `/set routing.*` makes, so there is one write path. A target naming a profile that does not exist or that admission refuses is shown with its reason and never proposed to the router.

### Utility calls: `routing.small`

`routing.small` names the profile and model that answer utility calls: compaction (including its user-memory handoff) and background memory extraction. It is not a routing phase: the session never moves to it, and `/cost` lists its tokens under its own model. It is resolved against your profiles like every other target, and a target that does not exist or cannot chat is an error when a session starts, never a silent fall back to the model in use. On the session's own profile it runs with the session's settings (`/set`, flags, the project), except for the window, output budget and reasoning its `models` entry sets: the session's were chosen for another model. `memory.extraction_profile`, when set, still decides memory extraction. A `/profile` switch re-reads `routing.small` from the profile it switches to. Session titles are not model-generated, so they do not use it.

### Usage per model: `/cost`

`/cost` shows what the session has used of each model: the calls and the prompt, cached and output tokens, in total and per model. Every model call the session makes is added to this ledger, which is stored with the session: the main loop's rounds (including a round that was rejected or cut off, since the server processed it), subagents, compaction and its memory handoff, memory extraction and research analysis. A call adds what the server reported. Resuming a session continues from what it already used. Builder shows no prices and does not limit what a session uses.

### Choosing a model

`--model TEXT` and `/model TEXT` read the text one way, from the session's profile:

1. An alias is replaced by its target, which is then read by the rules below. Your own aliases win over everything. An alias that a trusted project added yields to a model id the profile is known to serve (rule 2), so a repository cannot redirect an id your own profile has. For `--model`, a project alias that would move the run to another profile first asks the active profile's server once which models it serves, when a session starts (not for `builder config show --effective` or `config validate`, which never use the network); an id it serves wins, and a server that does not answer within three seconds or cannot be reached does not stop the alias, which then applies, and Builder says the server did not answer. A move made by an alias leaves the flags that are about the old endpoint behind, as above; naming `PROFILE/MODEL` yourself keeps them, since you named both.
2. A model id the profile is known to serve: its configured `model`, a `models` entry, its preset's model, or (for `/model`) a model the active server has just listed. The match ignores case and uses the server's spelling.
3. `PROFILE/MODEL`, where `PROFILE` is one of your profiles, selects that profile on that model (`PROFILE/` selects it on its own model). `--model` starts the run on that profile, over `--profile`; `/model` moves the session there as `/profile` does.
4. Anything else is a model id on the current profile. An id with a slash such as `anthropic/claude-sonnet-4` on an OpenRouter profile therefore stays on OpenRouter, unless you also have a profile named `anthropic` and the profile has not listed that id. Without a server to ask (an alias that does not move the profile, or `PROFILE/MODEL`), `--model` knows only what the config names.

Whenever the text moves the session to another profile or goes through an alias, Builder says where it ended (for `/model`, once the switch has succeeded; for `--model`, before the run starts): `Using anthropic/claude-sonnet-4-5 (alias 'smart' from your config)`, `Using openai/gpt-4o` or, for a project's alias, `... (alias 'fast' from project file /work/repo/.builder.toml)`. Text that names a model of the profile you are already on prints nothing. `--no-switch`/`--lazy` and `--save` apply to a model of the current profile and are refused for another profile's.

`/model` with no argument opens a picker (a plain list without a terminal). Only the active profile's server is asked for its models. Your other chat profiles are listed from what is already known, with a row that asks one profile's server when you choose it, because asking sends that profile's credentials to its endpoint. Choosing a model of another profile moves the session to it. `--pick-model` shows the same picker before a session starts, and `builder models --all` asks every profile. Favorites in `config.toml` are listed first and marked.

`/model reset` returns to the profile's configured model and `/model save` writes the current one to `config.toml`. `--save` applies to the current profile only.

### Changing configuration from the command line

Every command that writes changes your own `config.toml` through one locked update, whatever project files are in effect:

| Command | Effect |
| --- | --- |
| `config add NAME --base-url URL --model ID [...]` | Add a profile. A name that exists is refused, so credentials and tuning are never replaced; use `config set` or remove it first. |
| `config connect PRESET [--name NAME] [--default]` | Add a built-in preset (`config presets` lists them) as a profile. It shares `config add`'s rule: a name that exists is refused. In a conversation, `/connect [PRESET [NAME]]` does the same and `/profile NAME` switches to it. |
| `config set KEY=VALUE ...` | Save settings into the selected profile (`--profile NAME` selects). Takes the `--set` keys; all are saved or none. |
| `config remove NAME` | Remove a profile, unless it is the default or a routing role, fallback, alias, favorite or memory setting still names it. The error lists them. |
| `config validate` | Report errors (nonzero exit) and warnings for the whole configuration, including trusted project files. |
| `config show --effective` | Print the effective profile and origins as above. |

The override keys, for `config set`, `--set` and `/set`, include the existing profile, `completion.*`, `extra_body.*` and `pipeline.*` settings and these:

| Key | Meaning |
| --- | --- |
| `api_key_env` | Environment variable holding the API key; replaces a stored key |
| `reasoning_effort` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`; `unset` or `auto` clears it (`none` is a level, not a way to clear it). `/effort` and `--effort` set it |
| `reasoning_budget_tokens` | Max thinking tokens per reply; `unset` or `auto` clears it. See [Reasoning effort](#reasoning-effort) |
| `headers.NAME` | A custom request header: a literal value, or one that reads the environment (`env:NAME` for the whole value, or `${NAME}` inside it, as in `Bearer ${TOKEN}`); `unset` removes it. A literal is accepted like any other override and is stored with the session in plain text in the session database (which overwrites what it deletes), so a `/set` literal is kept on disk until the session is deleted; a reference to a variable keeps the credential out of it. Shown as `[redacted]` in `/set`, `/status`, `Debug` and a remote client's view of the overrides when it is a literal, and as `<env:NAME>` when it reads the environment. |
| `env_headers.NAME` | A custom request header read from the environment variable named by the value; `unset` removes it. Setting `headers.NAME` replaces `env_headers.NAME` and the reverse, so the newer choice wins. |
| `routing.planner`, `.implementer`, `.reviewer`, `.small` | `model`, `profile/model` or `profile/`; `unset` clears |
| `routing.escalate_on_stall` | `true` or `false` |

`/set save` and `config set` write a header's value as you typed it, in `config.toml`, as any literal credential is.

### Import Continue or OpenCode models

```sh
builder config import ~/.continue/config.yaml --format continue --activate
builder models
# Correct an outdated server model ID without resetting auth or sampling settings:
builder config model 'the-exact-id-returned-by-builder-models'
builder doctor
builder

# OpenCode custom providers, including JSONC comments and trailing commas:
builder config import ~/.config/opencode/opencode.json --format opencode --activate
```

Imports copy model settings into Builder's `config.toml`; they do not modify or continuously watch the source file. Existing profile names require `--replace`. `--activate` selects the imported chat model as the default. Continue model names become profile names; OpenCode models become `provider-id/model-id`. Use `--profile 'profile name'` to select another model.

The supported [Continue v1 model fields](https://docs.continue.dev/reference) include `provider: openai`, `apiBase`, `apiKey`, roles, tool capabilities, completion settings, and request headers/timeouts/extra body properties. This covers custom servers exposing Chat Completions. Sampling maps to `temperature`, `top_p`, `top_k`, `min_p`, `presence_penalty`, `frequency_penalty`, and `stop` on the wire. Imported millisecond request timeouts round up to seconds and apply to both total and idle timeouts, preserving long prompt-prefill waits; native config can tune those independently.

The [OpenCode custom-provider subset](https://opencode.ai/providers/) supports `npm: @ai-sdk/openai-compatible`, provider `options.baseURL`, `apiKey`, `headers`, `timeout`, `maxRetries`, provider-level `temperature`/`topP`/`topK`, model IDs, limits, headers, and extra body options. Native provider protocols, OpenCode's auth database/OAuth, per-model provider overrides, and Continue proxy/custom-CA/TLS settings are not imported. Unsupported request settings fail; unrelated application settings produce warnings. These are model import adapters, not full replacements for either application's configuration system.

Embedding profiles retain their endpoint and auth, and can use `models`/`doctor`. Builder rejects them for chat. Local CPU embeddings and explicitly configured remote embeddings support persistent hybrid semantic/keyword retrieval. See [memory](MEMORY.md).

### Claude (Anthropic API)

Builder can talk to Claude directly through the Anthropic Messages API, authenticating the same way pi and Claude Code do:

```bash
builder config add claude --api anthropic --model claude-sonnet-5-5 --context-tokens 200000 --max-output-tokens 16384
builder config use claude
```

The base URL defaults to `https://api.anthropic.com/v1`. Credentials are resolved in this order, first match wins:

1. An explicit `Authorization` or `x-api-key` entry in the profile's `[headers]` (for proxies).
2. The profile override: `api_key` (set with `builder config token`) or `api_key_env`.
3. `ANTHROPIC_API_KEY`, only when the base URL is `https://api.anthropic.com` (see [Ambient API keys](#ambient-api-keys)).

`builder config token` reads the credential from stdin with echo off (or from a pipe, e.g. `pbpaste | builder config token`), so it never appears in shell history. It stores the token in the 0600 config file. `builder config token --clear` removes the override.

The credential is an API key (`sk-ant-api…`, from the [Anthropic Console](https://console.anthropic.com)), sent as `x-api-key`. A Claude Pro/Max subscription token (`sk-ant-oat…`) is refused: Anthropic permits those only in Claude Code and Claude.ai, not in other tools.

Anthropic profiles support streaming, tool calls, and prompt caching of the system prompt and tool definitions. Embeddings are not available from Anthropic, so use a local or OpenAI-compatible profile for memory embeddings. Extended thinking (`reasoning_effort`, or `extra_body.thinking` for a budget of your own) runs through tool loops: the signed `thinking` and `redacted_thinking` blocks of each reply are stored with the turn as provider state and sent back first in that assistant message, as Anthropic requires. State records the model that made it and is not replayed to another, so after `/model` to a different Claude model, thinking stays off for the rest of a tool loop that began on the old one (there is no valid signature to send) and comes back on the first request after a final answer. What is sent follows the model id, parsed as a Claude family and version (a Bedrock `us.anthropic.claude-3-7-sonnet-20250219-v1:0`, Vertex `claude-sonnet-4@20250514` or OpenRouter `anthropic/claude-3.7-sonnet:thinking` form, dotted or dashed, family first or version first): 3.7 up to Sonnet 4.5 and Haiku 4.5 get `thinking: {type: "enabled", budget_tokens}`; Opus 4.5 also gets `output_config.effort` (low, medium, high); Opus 4.6 and Sonnet 4.6 get `thinking: {type: "adaptive"}` and `output_config.effort` (low to max, no xhigh); Opus 4.7 and 4.8 the same with xhigh; the 5 generation (Opus, Sonnet, Haiku, Fable, Mythos) is adaptive by default, so only `output_config.effort` is sent (a budget is a 400). Your effort is clamped to the nearest level the model takes. Effort `none` sends nothing extra; on the 5 generation thinking cannot be turned off, so it stays on and `low` is the lowest level, which the notice says. From 4.7 on `temperature`, `top_p` and `top_k` are not sent at all. An id that does not parse (`claude-v2`, a deployment name) or is older than 3.7 gets no `thinking` block or effort and a notice that `reasoning_effort` is ignored; an `extra_body.thinking` of your own is always sent as written. In a tool loop the loop's first step must have stored blocks (Anthropic's API requires the first assistant message of a thinking turn to start with a thinking block, and does not allow switching thinking mid-turn), so a loop that began without them, from older history, another model or another server, runs without thinking until the next answer; later steps that carry no thinking are sent as they are.

### OpenAI Responses API and Gemini

Two more wire formats are selected by `api`:

| `api` | Endpoint | Credential |
|---|---|---|
| `"openai"` (default) | `{base_url}/chat/completions` | bearer token |
| `"openai-responses"` | `{base_url}/responses` | bearer token |
| `"anthropic"` | `{base_url}/messages` | `x-api-key` |
| `"gemini"` | `{base_url}/models/{model}:generateContent` (`:streamGenerateContent?alt=sse` when streaming) | `x-goog-api-key` |

```toml
[profiles.o3]
api = "openai-responses"
base_url = "https://api.openai.com/v1"
model = "o3"
reasoning_effort = "medium"

[profiles.gemini]
api = "gemini"
base_url = "https://generativelanguage.googleapis.com/v1beta"
model = "gemini-2.5-pro"
```

**Responses.** Requests send `store: false`, so OpenAI keeps no copy of the conversation, and ask for `reasoning.encrypted_content`. The model's reasoning items come back encrypted and are saved with the assistant turn, then sent again with the history so the model continues from its own reasoning. They are never shown or interpreted; `provider_state` below explains how they are kept. `reasoning` and the encrypted items are sent only when you set a `reasoning_effort` or the model is a reasoning family (see [Reasoning effort](#reasoning-effort)); `gpt-4*`, `chatgpt-*`, `gpt-5-chat*` and other non-reasoning models are sent none of this. A response that stops at the output limit still reports its usage, so the retry with a larger allowance is sized from the real prompt.

**Gemini.** The conversation becomes `contents`, the leading system messages `systemInstruction`, and each tool result a `functionResponse` named after the call it answers. Gemini 3 refuses a replayed function call without the `thoughtSignature` the model attached to it, so signatures are saved with the turn and sent back on the same parts. History that has none (a session from another API) is sent to Gemini 3 with Google's documented `skip_thought_signature_validator` stand-in on its first call. Tool-call ids Gemini does not supply are generated, random per call, so they never repeat across turns or sessions. The model list (`GET /models`) offers only models that can `generateContent`, with their input and output token limits as the window and output budget. A prompt Gemini refuses (`promptFeedback.blockReason`) and a finish reason such as `SAFETY` fail the request without retrying.

**Opaque provider state.** Assistant messages carry an optional `provider_state`: Gemini's signatures, the Responses API's encrypted reasoning items, or Anthropic's signed thinking blocks. It is saved with the transcript and survives `resume`, is replayed only to the same `api`, model and server that produced it (a session that switches profile to another API, or `/model` to another model, simply stops sending it; state saved before the model was recorded is never replayed), counts toward prompt-size estimates because it is sent on every request, and is not shown to the model that writes a compaction summary or kept in the summary. Messages that compaction leaves in place keep it.

**Token usage.** Both APIs report usage in every response, so the context estimate calibrates without `stream_usage` (which is for Chat Completions only). Gemini's output count includes its thinking tokens. A calibration sample belongs to the `api`, base URL and model that counted it, so changing any of the three starts uncalibrated.

**Reserved `extra_body` keys.** `extra_body` is merged over the request, so each API refuses the top-level keys it sets itself, at config load and again when the request is built:

| `api` | Reserved |
|---|---|
| `openai` | `model`, `messages`, `stream`, `stream_options`, `tools`, `tool_choice`, `max_tokens`, `max_completion_tokens`, `n`, `system` |
| `openai-responses` | `model`, `input`, `instructions`, `stream`, `tools`, `tool_choice`, `max_output_tokens`, `store`, `previous_response_id`, `include` |
| `anthropic` | `model`, `messages`, `system`, `stream`, `tools`, `tool_choice`, `max_tokens` |
| `gemini` | `contents`, `systemInstruction`, `tools`, `toolConfig`, `generationConfig` |

`thinking`, `reasoning`, `safetySettings` and the like stay yours. Gemini's `generationConfig` is reserved whole, so `extra_body` cannot override the output allowance or the thinking settings; use `reasoning_effort` and `max_output_tokens`.

When a request must be answered without tools, the tool definitions stay in the request, so the server's cached prefix survives, and each API says not to call them: `tool_choice: "none"` (Chat Completions, Responses), `{"type": "none"}` (Anthropic), `toolConfig.functionCallingConfig.mode = "NONE"` (Gemini). It is only ever sent beside tools.

### Reasoning effort

`reasoning_effort` is `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`. Unset (the default) leaves the model's own behavior. Set it with `/effort LEVEL` in a conversation (`/effort` alone shows what the current level sends on this profile and model, read from the same table the requests use; `/effort unset` clears it), with `--effort LEVEL` for one run, `/set reasoning_effort=LEVEL`, or `reasoning_effort` in a profile or a `models` entry. It is not a project setting. One table in `builder-provider` translates a level for each API; a level the API or model cannot express clamps to the nearest one it can:

| API | `none` | `minimal` … `high` | `xhigh` / `max` |
|---|---|---|---|
| Chat Completions | `reasoning_effort: "none"`, or `chat_template_kwargs.enable_thinking = false` on a llama.cpp server | the level | `xhigh` |
| Responses | `reasoning.effort: "none"`: reasoning really is off | the level | `xhigh` |
| Anthropic | no `thinking` block | `budget_tokens` 1024, 4096, 10240, 24576 | 32768 / 49152 |
| Gemini 2.5 | thinking budget 0 on Flash and Flash-Lite; 128, the minimum, on Pro, which cannot be switched off | budget 1024, 4096, 10240, 24576, within the model's range | 32768 (Flash: 24576) |
| Gemini 3 | `thinkingLevel` `low` (Flash: `minimal`) | `low`, `medium` (Flash only), `high` | `high` |

`reasoning_budget_tokens` caps thinking at a number instead. It is sent as `budget_tokens` to Claude 3.7 to 4.5 (at least 1024) and `thinkingBudget` to Gemini 2.5, in place of the level's own budget, and as `reasoning_budget_tokens` beside the level on Chat Completions, which llama.cpp reads. Setting it on a Claude model that does not think by default turns thinking on. It is not sent with effort `none`, nor to a model that takes an effort only (OpenAI's reasoning models, Responses, Claude 4.6 and later, Gemini 3); Builder says so like any other setting that is not sent.

OpenAI models take different subsets of the levels, and a level a model does not take clamps to the nearest one it does (a tie goes to the higher): the o-series and the `codex` models take `low`..`high`; `gpt-5` (and `-mini`, `-nano`) `minimal`..`high`; `gpt-5.1` `none`, `low`..`high`; `gpt-5.2` and later also `xhigh`; `gpt-5.1-codex-max` `low`..`xhigh`; `gpt-5-pro` only `high`. Model families are recognised by an explicit grammar, not a prefix: `o1`/`o3`/`o4-mini`/`o3-pro` (with a `-YYYY-MM-DD` date) are the o-series but `o200k` and `o1-like-local` are not; `gpt-5`, `gpt-5.N` and their `-mini`/`-codex`/`-pro` forms are GPT-5 but `-chat` models are not reasoning models; a leading `openai/` is dropped. Anything else, including an Azure deployment name such as `prod-gpt5` or `my-azure-o3`, is not recognised as a reasoning family: it is sent the level as written, keeps its sampling settings and gets no automatic `reasoning` on Responses, so for such a deployment leave `temperature` and the other sampling settings unset, and set a `reasoning_effort` where you want `reasoning` sent. A model whose id says `-chat` on another vendor (`deepseek-chat`) takes a level you set. `/effort` prints what the current level becomes for the profile's model and output allowance, and which of your sampling settings are not sent. A thinking budget is kept 1024 tokens below the request's output allowance (Anthropic requires it below `max_tokens`; on Gemini thinking counts toward `maxOutputTokens`), and Builder never raises `max_tokens` to make room: with less than 2048 tokens there is no thinking at all.

Chat Completions gets `reasoning_effort` only when you set a level, because most servers speaking that API do not know the field. Responses gets `reasoning` (and asks for the encrypted reasoning items to come back) only when you set a level, or when the model is an OpenAI reasoning family (`o1`/`o3`/`o4`\*, `gpt-5`\* except `*-chat*`, `codex`\*); `gpt-4*`, `chatgpt-*`, `gpt-5-chat*` and models of other vendors on a compatible gateway are sent nothing about reasoning unless you set a level, because they answer 400 to it. `reasoning_effort` is no longer an alias for `extra_body.reasoning_effort`; write that key out if you want the raw field. An `extra_body.reasoning_effort` (or `extra_body.thinking`, `extra_body.reasoning`) you write yourself replaces Builder's translation.

**Sampling.** One predicate in `builder-provider` says which sampling settings an API rejects, and each request drops exactly those from its final body:

| Request | Not sent |
|---|---|
| Anthropic with thinking on | `temperature`, `top_p`, `top_k` |
| Chat Completions or Responses to an OpenAI reasoning family (above), unless `reasoning.effort` / `reasoning_effort` is `none` | `temperature`, `top_p`, `presence_penalty`, `frequency_penalty`, `min_p` |
| Gemini, and Chat Completions to any other model (Qwen3, DeepSeek, vLLM, llama.cpp, ...) | nothing |

Gemini's thinking models take `temperature`, `topP` and `topK` beside `thinkingConfig`, and servers that take `reasoning_effort` expect sampling with it, so those keep everything. Some settings have no wire form on an API and are never sent: Responses has no `top_k`, `min_p` or penalties, and Anthropic and Gemini no `min_p` or penalties. When a setting you configured is not sent, Builder says so: once per server and model in the session's notice line when a run starts or switches to it, in `/effort`, in the `Not sent` rows of `/status` and `/set`, and as a warning in `config validate` (one line per profile). An effort the model ignores (a model with no extended thinking, a Claude id Builder cannot tell has it) is told the same way. The provider crate itself prints nothing.

Requests that must not spend their small budget on hidden reasoning (memory extraction) run with reasoning off where the protocol has a switch: Anthropic sends no `thinking`, Gemini a zero (or minimum) budget, Responses `reasoning.effort = "none"` on reasoning families, and Chat Completions only a llama.cpp chat-template switch (an explicit `extra_body.chat_template_kwargs`, or a server that answered the llama.cpp probe). On any other Chat Completions server nothing is sent.

**Provider state and `reasoning_history`.** `reasoning_history = "strip"` removes the visible reasoning text from earlier turns. It does not remove provider state: Gemini thought signatures, Responses encrypted reasoning items and Anthropic signed thinking blocks are what those APIs need back to keep a tool loop valid, so they are replayed whatever `reasoning_history` says, they count toward the prompt size, and compaction drops them with the turns it summarizes. State is replayed only to the API, the model and the server (the normalised `base_url`) that made it; after `/model` or a switch to another server the new one starts without it (Gemini 3 gets Google's documented stand-in signature). A server that refuses state anyway (a 400 naming a signature, an encrypted item or a thinking block) gets the history again without any, once, and Builder stops sending it until the profile or model changes, so a rejected signature never ends a session.

### Ambient API keys

When a profile names no credential, Builder may still send an environment variable, but only to the vendor it belongs to: the base URL must be `https` and its host the vendor's domain or a subdomain of it.

| Domain | Wire formats | Variables, in order |
|---|---|---|
| `openai.com` | `openai`, `openai-responses` | `OPENAI_API_KEY` |
| `openrouter.ai` | `openai`, `openai-responses` | `OPENROUTER_API_KEY` |
| `deepseek.com` | `openai`, `openai-responses` | `DEEPSEEK_API_KEY` |
| `x.ai` | `openai`, `openai-responses` | `XAI_API_KEY` |
| `generativelanguage.googleapis.com` | `gemini`, `openai`, `openai-responses` | `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `anthropic.com` | `anthropic`, `openai`, `openai-responses` | `ANTHROPIC_API_KEY` |

`evilopenai.com`, `openai.com.evil.io`, an `http://` URL, a loopback or private address, a tunnel and any other gateway get no ambient key; give those profiles `api_key` or `api_key_env`. The vendor's own host and its subdomains count; a domain that anyone can host on, such as `*.googleapis.com` (`<bucket>.storage.googleapis.com`), does not, so Gemini is listed by `generativelanguage.googleapis.com` alone.

### Built-in presets

Builder knows eleven ready-made profiles. `builder config presets` lists them, and `builder config connect PRESET` (or `/connect` in a conversation) adds one to `config.toml` as a profile, never replacing a profile of that name; it says which key variables the profile reads when none of them is set. A preset does not pin one as `api_key_env`; the key variables come from the [ambient key table](#ambient-api-keys), the same for a preset and a profile you write by hand:

| Preset (aliases) | `api` | Base URL | Model | Key variable |
|---|---|---|---|---|
| `openai` | `openai` | `https://api.openai.com/v1` | `gpt-4.1` | `OPENAI_API_KEY` |
| `openai-responses` (`responses`) | `openai-responses` | `https://api.openai.com/v1` | `o3` | `OPENAI_API_KEY` |
| `anthropic` (`claude`) | `anthropic` | `https://api.anthropic.com/v1` | `claude-sonnet-4-5` | `ANTHROPIC_API_KEY` |
| `gemini` (`google`) | `gemini` | `https://generativelanguage.googleapis.com/v1beta` | `gemini-2.5-pro` | `GEMINI_API_KEY`, then `GOOGLE_API_KEY` |
| `openrouter` | `openai` | `https://openrouter.ai/api/v1` | `anthropic/claude-sonnet-4` | `OPENROUTER_API_KEY` |
| `deepseek` | `openai` | `https://api.deepseek.com/v1` | `deepseek-chat` | `DEEPSEEK_API_KEY` |
| `xai` (`grok`) | `openai` | `https://api.x.ai/v1` | `grok-3` | `XAI_API_KEY` |
| `ollama` | `openai` | `http://localhost:11434/v1` | `qwen3:8b` | none |
| `vllm` | `openai` | `http://127.0.0.1:8000/v1` | `default` | none |
| `llama-cpp` (`llama.cpp`) | `openai` | `http://127.0.0.1:8080/v1` | `default` | none |
| `lmstudio` | `openai` | `http://127.0.0.1:1234/v1` | `local-model` | none |

A preset also sets its models' context and output sizes (200,000 and up for the hosted ones, 1,000,000 for Gemini; 65,536 and 16,384 for the local ones, except that the llama.cpp preset leaves the window to the server). A preset is "local" when its URL is: loopback, a private or link-local address, `localhost`, or a `.local` or `.internal` name. That one test also decides whether a profile is listed as local in model discovery.

### Headers from the environment, proxy and CA certificate

```toml
[profiles.corp]
base_url = "https://llm.corp.example/v1"
model = "internal-model"

[profiles.corp.headers]
Authorization = "Bearer ${CORP_TOKEN}"   # or "env:CORP_TOKEN" for the whole value

[profiles.corp.env_headers]
X-Tenant = "TENANT_ID"                   # header name = environment variable name

[profiles.corp.transport]
proxy_url = "http://user:password@proxy.corp.example:3128"
ca_cert_path = "/etc/ssl/corp-root.pem"
```

A literal secret (an `api_key` or a `headers` value) may reference the environment: `env:NAME` takes the whole value from `NAME`, and `${NAME}` anywhere inside it is replaced by `NAME`'s value. A malformed or unclosed reference fails with a message that does not repeat the text (so a key pasted where a reference belongs is never echoed), and a missing variable fails when the profile is used, naming the variable. A variable name is valid by the POSIX grammar `[A-Za-z_][A-Za-z0-9_]*` and nothing more, so no real variable name invalidates a config. A name that looks like a pasted key (a known key prefix such as `sk_live_`, `ghp_`, `github_pat_`, `xox…`, `AKIA…`, `AIza…`, a long hex string, or a token that hops between letters and digits) is accepted but shown masked, as its first four characters, `…` and a hint (`sk_l… (this looks like a key, not a variable name)`), by the one display function every place that shows a name uses. Typing the import forms `{env:NAME}`, `{file:PATH}` or `${{ secrets.NAME }}` is refused with a pointer to `env:NAME` and `${NAME}` instead of being sent as text. `env_headers` maps a header to a variable the same way and is rejected if it duplicates a `headers` entry (names compare case-insensitively). Resolved values are held in memory only and marked sensitive. Only your own `config.toml` may use these: a repository's files are never allowed to read variables.

`proxy_url` must be `http://` or `https://` (SOCKS is not supported) and applies to every request of the profile, including model discovery. `ca_cert_path` adds the certificates in a PEM file to the roots Builder trusts for that profile (a leading `~/` is your home directory; a relative path is relative to where Builder was started); a file with no certificate is an error. A changed credential, header value, environment variable, proxy or certificate file (its bytes, not only its path) rebuilds the HTTP client on the next profile change; nothing else does.

Everything that shows a profile hides these secrets: `config show`, `config show --effective`, `doctor`, `/status`, `/set` and `Debug` print `[redacted]` for a literal secret and `<env:NAME>` for any secret that reads the environment (a single convention, for `env:` and `${}` alike), and a proxy URL's user and password are replaced by `redacted`. `env_headers` holds variable names, never their values, so those names are shown (`<env:NAME>` in `/set` and `/status`). Errors never include a proxy URL, a header value or an `api_key`; a malformed reference (`env:`, `${}`, `/set headers.NAME`) is not repeated back, and a variable name is shown only through the masking above (`config show`, `/status`, `/set`, `doctor`, errors and remote replies alike). `Debug` output of a profile is not a display path and prints the stored names. Typed values (`config.toml`, `/set`) use one grammar, `env:NAME` and `${NAME}`; the `{env:NAME}` and `${{ secrets.NAME }}` forms are read only when importing another tool's config.

### Authentication and advanced settings

See the [README Basic Auth walkthrough](../README.md#custom-endpoint-with-http-basic-auth) for a complete config and credential prompt command.

API keys and every custom header accept a literal string or an environment reference in native TOML:

```toml
[profiles.hosted]
base_url = "https://models.example.com/v1"
model = "your-model-id"
api_key = { env = "MODEL_API_KEY" }
context_tokens = 81920
max_output_tokens = 8192
request_timeout_secs = 1800
idle_timeout_secs = 1800

[profiles.hosted.headers]
# Variable contains the entire header value, e.g. Basic <base64(user:password)>.
Authorization = { env = "PANGOLIN_AUTHORIZATION" }
X-API-Key = { env = "GATEWAY_KEY" }

[profiles.hosted.completion]
temperature = 0.6
top_p = 0.85
top_k = 20
min_p = 0.0
presence_penalty = 0.0
frequency_penalty = 0.0

[profiles.hosted.extra_body.chat_template_kwargs]
enable_thinking = false
```

**An explicit `Authorization` header wins over the API key**, case-insensitively. Builder sends exactly one authorization value on discovery and every generation attempt. Without that header, `api_key` or the legacy `api_key_env` becomes bearer auth. Redirects remain disabled. Headers cannot override HTTP routing or message framing, and extra body properties cannot replace the keys each API reserves (see [OpenAI Responses API and Gemini](#openai-responses-api-and-gemini)).

Imports recognize whole-value `{env:NAME}` and `${{ secrets.NAME }}` references as local environment variables. Continue's remote secret service is not contacted. Embedded templates and `{file:...}` references are rejected; use a literal or whole-value environment reference instead.

Literal credentials remain plaintext in the local config, saved atomically with mode `0600` on Unix. Windows uses the user's directory ACLs. `config show` and credential `Debug` output redact values; parser errors suppress source excerpts. Do not put credentials in `extra_body`, model names, or URLs. Environment references avoid copying credential values into Builder's config. Neither config auth nor resolved credentials are added to conversation history by the transport.

A server that answers llama.cpp's `GET /props` probe reports its per-request window (`default_generation_settings.n_ctx`, and a llama-gate's per-slot context when that is smaller) for the model it has loaded, and a profile that leaves `context_tokens` out uses that report: each model is measured when it is selected, so a routing role or a `/model` switch to a model with a larger window gets the larger window. Set `context_tokens` when you want a ceiling: the report can then lower it but never raise it, so a window kept deliberately short for speed is respected. Without a report (a hosted API, a server without the metadata, or a probe that fails) the window is `context_tokens`, or 65,536 tokens when it is not set, so set it for those servers. `/set context_tokens=auto` returns a session to the server's report. The CLI prints one line when the report lowers a set window, or when the window leaves the output budget too little room (it then lowers the budget to a quarter of the window); the browser shows the window in use in its context meter. Automatic summarization occurs only when the estimated request reaches `compact_at_percent` of that window and `auto_compact` is enabled; `/compact` is the only other path that creates a summary checkpoint. The failure guard never summarizes or archives active context.

Builder counts calls without fresh inspection evidence or a successful file edit from the original unrewound history, including calls archived by normal context compaction, but only opt-in stall escalation (`routing.escalate_on_stall`) reads that count: two rounds at or past `progress_check_calls` (default 12) hand the work to the reviewer. Nothing else changes on it; the model keeps every tool and is never told to conclude. A distinct, typed successful read, search, or subagent result resets the count when both the normalized request and result are new; so does a successful typed file edit or a new user instruction.

The guard settings are saved per profile and editable in `/settings`: `progress_check_calls` (the stall-escalation threshold), `failure_check_calls`, `identical_shell_calls`, and `tool_calls_per_response`. Concurrency is set by `parallel_tools` and `subagent_parallel`. Defaults allow three identical shell calls and 128 calls in one response. Guards steer a run; they do not end it. A call the guards will not run is answered with the reason instead, as a `NOT RUN:` result the model reads before choosing something else: an identical execute or mutation request after a denied or uncertain outcome (blocked until the user's next message), a fourth identical shell request since the latest message or file change, and a call to a tool the run does not offer. The round after a call reaches that limit, or asks for it again, tells the model so; later rounds do not. Consecutive tool failures get recovery guidance for as long as the failure streak lasts; any call that works ends it. Oversized, malformed, duplicate-ID, and reused-ID batches are still rejected before execution, since they cannot be answered call by call. Saved pending batches are checked before every unclaimed call, while interrupted claimed calls retain uncertainty precedence and are never replayed. These are model-independent liveness guards, not a guarantee of task completion.

An opt-in live test exercises a resumed compacted investigation against the configured endpoint in a disposable fixture, allowing only edits to its fixture file (no shell):

```sh
BUILDER_LIVE_CONFIG_HOME="/path/to/builder/config-directory" cargo test --test agent live_progress::compacted_investigation_reaches_a_real_edit -- --ignored --nocapture
```

The context estimate uses serialized bytes divided by two plus message overhead; tool definitions and reserved output also count. It is a planning estimate, not the model's tokenizer, and deliberately high: typical tokenizers average three to four bytes per token, so on its own it runs close to twice the real prompt. When the server reports usage (`usage.prompt_tokens` from OpenAI-compatible servers, which Builder requests on streams with `stream_options.include_usage` unless the profile sets `stream_usage = false`; input plus cache tokens from Claude), the latest report for each endpoint and model is saved with the session and calibrates later requests: the conversation and the tool and runtime overhead share one measured density: each is scaled by it up to its own measured share, and growth beyond that share counts at the conservative rate. Remote turns and resumed sessions keep the calibration, and so do subagents that run the same endpoint and model as their parent; after a model switch the new model is uncalibrated until its first report, and switching back finds the earlier model's report. The compaction trigger, the context-budget check, and the compaction notices use this calibrated figure. A report implying more than eight bytes per token is ignored as partial, one implying more than one token per byte is ignored as bogus, and the measured density can fall by at most one eighth per report, so one short report cannot shrink the budget in a single step. A server that keeps undercounting above that floor cannot be told apart from a denser tokenizer, and is trusted after a few reports. Against llama.cpp, leave `context_tokens` out and the probe supplies the window; elsewhere, match it to the server's actual context setting. The compaction status line displays both the estimate and the window in use. A server can still reject a request if its tokenizer or configured limit differs.

Resume uses the saved workspace and profile name. Profiles are resolved at startup, so editing a profile's endpoint/model changes subsequent runs. `--profile` can explicitly override the saved profile. No API keys are copied to the session. `doctor` runs active protocol conformance probes and stores their structured results by a non-secret endpoint/model/settings fingerprint. A passing probe establishes the tested protocol behavior, not coding quality.

## Architecture and development

Ten workspace packages, an acyclic dependency graph, and no application `unsafe` code:

```text
builder (CLI, terminal and remote host)
  ├── builder-app (agent loop, memory, research, code index, retrieval, scheduling)
  │     ├── builder-store (durable session repository on SQLite)
  │     ├── builder-provider (Provider trait, HTTP retries, SSE decoding)
  │     ├── builder-embedding (pinned local model + CPU inference)
  │     └── builder-tools (typed actions, workspace I/O, subprocess lifetime)
  └── builder-remote-protocol (shared wire messages)

builder-store, builder-provider, builder-tools
  └── builder-config (settings, profiles, trust, file helpers)
        └── builder-core (the domain: typed messages and values)
builder-embedding
  └── builder-core

builder-gateway (remote enrollment + request proxy)
  └── builder-remote-protocol
```

Read [ARCHITECTURE.md](../ARCHITECTURE.md) for the state machine, invariants, tradeoffs, and extension seams.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo build --release --locked
python3 tests/terminal/smoke.py target/release/builder
```

Real-model behavior is tested separately with objective file and answer graders. See [LLM_EVALUATIONS.md](LLM_EVALUATIONS.md) for live runs, repeated trials, reports, and limitations. These opt-in tests use disposable synthetic workspaces and deny shell execution.

Tests inject incomplete streams, service errors, rate limits, fragmented UTF-8/tool arguments, and interrupted executions. They also exercise storage reopening, exclusive locks, context preservation, exact edits, ignore rules, path boundaries, and subprocess limits. CI runs on Linux, macOS, and Windows.

## Planned features

The current adapter implements Chat Completions text/tool messages. Native provider protocols, multimodal input, model-specific tokenizers, MCP, an OS sandbox, workspace indexing, and a full-screen TUI remain future work. These additions must preserve the existing persistence guarantees and include failure tests.

Protocol references: [Ollama's compatible API](https://docs.ollama.com/api/openai-compatibility) and [reqwest timeout controls](https://docs.rs/reqwest/0.12.28/reqwest/struct.ClientBuilder.html).

MIT licensed.

## Persistent memory

Builder can retain short, source-backed findings across compaction and sessions, automatically retrieve them, and refresh stale findings through revisioned updates. Open `/memory` and choose local embeddings, or run `builder memory enable --local`. A one-time model download enables on-device semantic/keyword retrieval; vectors remain in SQLite. Remote embeddings require explicit opt-in. Global user preferences use explicit `builder memory remember KEY TEXT`. `/memory` takes the same subcommands as `builder memory` (`list`, `get`, `search`, `remember`, `forget`, `pin`, `unpin`, `consolidate`, `browse`, `status`); `forget`, `pin` and `unpin` need `--user` for an `@user` preference in both. `builder memory --json ...` prints JSON on a terminal, where the default is a panel; output that is not a terminal is always JSON. Memory is reference data, never additional authority, and source-version agreement does not prove a model's interpretation is correct. See [configuration, commands, retention, and limits](MEMORY.md).

## Evidence-driven engineering

Builder's `research` tool adds acceptance criteria, falsifiable hypotheses,
versioned contract observations, optional language-server navigation, isolated
candidate experiments, independent test-coverage review, and phase-aware learned
procedures. Changed sources invalidate affected evidence; stale procedures are
withheld until revalidated. A recorded plan must finish as verified, unverified,
or blocked before the runtime accepts completion.

These tools use the current model and existing approval/recovery rules. Candidate
copies are not OS sandboxes. See [the research runtime guide](RESEARCH_RUNTIME.md)
for source-scope limits, examples, and the same-model evaluation harness.

In interactive chat, press `/` and choose **Settings** to toggle features and edit
limits in a menu. Settings are grouped into sections, and `/` inside the menu
filters them by label or section when you know what you are looking for.
**Save settings** applies changes immediately and saves them to the current
profile; **Cancel** keeps the previous settings.

For scripting, configure features per endpoint profile or override them for one invocation:

```sh
builder config pipeline show
builder config pipeline set candidates=false review=false
builder config pipeline set completion_retries=1 analysis_timeout_secs=30
builder --pipeline enabled=false run "Explain the code"
builder config pipeline reset
```

Use `--profile NAME` to select the saved profile. Repeated `--pipeline KEY=VALUE`
overrides also work with chat and resume and are never persisted. The
[configuration reference](RESEARCH_RUNTIME.md#cli-pipeline-configuration)
lists every feature switch, budget, default and dependency.

A run has no round budget: it continues until the work is done, you stop it, or a loop guard ends a run that has stalled. Earlier `max_rounds` and `subagent_rounds` settings are ignored when a saved configuration loads and are no longer written. `--max-rounds N` caps a single invocation when you want one, for example in a script; `/status` shows the cap, or "until done". A run stopped at that cap keeps its work pending, and `/retry` continues it.

## Scheduled automations

Use `/schedule every 30m Inspect recent changes` inside a conversation, or
`builder schedule add --every 30m "Inspect recent changes"` from your shell.
Start `builder daemon` to execute saved jobs independently of terminal sessions.
Jobs are read-only by default; `--allow-writes` explicitly authorizes agent tools.
See [Scheduling](SCHEDULING.md) for calendar schedules, history, recovery, and
macOS/Linux service setup.
