# Testing

Builder is tested across four deterministic layers using disposable workspaces and scripted local HTTP endpoints (no model credentials or downloads required):

1. **Rust unit & integration** (`src/`, `crates/`, `tests/*/`)
2. **Web client unit** (`tests/web/` via Jest + jsdom against real `remote/web/js/*.js` ES modules)
3. **End-to-end browser** (`tests/browser/` via Playwright against a real `builder remote` process)
4. **Real terminal PTY** (`tests/terminal/*.py` on Linux/macOS) + **offline retrieval gates** (`eval/retrieval/`)

## Running the suite

Requires Rust 1.95+, Node.js 22+, and Python 3.11+.

```sh
npm ci
npx playwright install chromium firefox webkit   # add --with-deps on Linux
npm run test:all
```

Focused runs:

```sh
# Rust
cargo test --workspace --locked
cargo test --locked --test remote
cargo test --locked --test cli input_properties::
cargo test --locked -p builder-provider --test sse_boundaries

# Web & browser
npm test                                         # Jest + coverage
npm run test:unit:watch
npm run test:browser -- --project=chromium
npm run test:browser:ui

# Runner options
python3 scripts/test.py --skip-browsers
python3 scripts/test.py --docker                 # includes Docker gateway test (tests/remote/container.py)

# Real terminal PTY suites (Linux / macOS)
cargo build --locked
python3 tests/terminal/smoke.py target/debug/builder          # paste, layout, resize (--clipboard on macOS)
python3 tests/terminal/interrupt.py target/debug/builder      # Ctrl+C, rewind, cancel, resume
python3 tests/terminal/compact.py target/debug/builder        # auto/manual compaction & recovery
python3 tests/terminal/pipeline.py target/debug/builder       # /settings menu
python3 tests/terminal/memory.py target/debug/builder         # /memory menu
python3 tests/terminal/review_panel.py target/debug/builder   # /review --models & Ctrl+C

# Offline retrieval regression corpus
cargo run --locked --example retrieval_eval -- eval/retrieval/cases.json
```

## What each layer covers

| Layer | Location | Scope |
| --- | --- | --- |
| Rust unit & integration | `src/`, `crates/`, `tests/*/` | Persistence, tool claims, crash/uncertainty recovery, permissions, retries, SSE/UTF-8 property tests, composer model tests (32k ops), compaction, memory, code index, research, scheduling, CLI subprocesses, architecture boundary enforcement, in-process gateway pairing |
| Jest + jsdom | `tests/web/` | Production ES modules (`remote/web/js/app.js`): auth, drafts, approvals/grants, command palette, undo confirmation, plan mode, attachments, dialogs, polling backoff, pagination, queued sends, stale responses, focus |
| Playwright | `tests/browser/` | Desktop Chromium/Firefox/WebKit + Pixel/iPhone profiles against live `builder remote`: login/reload/disconnect, Unicode history, approved/denied writes, read-only ceiling, lost acks, pause/retry/cancel, compaction, hostile HTML |
| Unix PTY | `tests/terminal/*.py` | Bracketed paste, 1 MiB paste folding, resize, Ctrl+C interrupt/steer/rewind, compaction, `/settings`, `/memory`, `/review --models` |
| Retrieval gates | `eval/retrieval/`, `tests/memory/retrieval_eval_cli.py` | Recall/MRR/abstention quality gates and manifest hash checks |
| Docker gateway | `tests/remote/container.py` | End-to-end container pairing, outbound WS relay, proxy identity auth, browser approval, host mutation |

Playwright fails on any uncaught browser JS error, disables automatic retries, and saves screenshots, video, traces, and host logs on failure (`npx playwright show-report` or `npx playwright show-trace path/to/trace.zip`).

## Contract fixtures (`tests/web/fixtures/`)

The Jest suite tests the web client against JSON captured from real Rust host routes:

- Rust tests in `tests/remote/host.rs` assert responses via `assert_fixture("<name>", &value)`.
- Jest tests load the same file via `fixture('<name>')` from `tests/web/harness.cjs` (do not hand-write server JSON in JS tests).

```sh
cargo test --test remote                      # fails when a fixture drifts
UPDATE_FIXTURES=1 cargo test --test remote    # regenerate fixtures; review diff
npm test
```

When adding a route fixture, replace nondeterministic IDs, timestamps, or paths with constants in the Rust test before calling `assert_fixture`, then run once with `UPDATE_FIXTURES=1`.

## Coverage

- **Web (`jest.config.cjs`):** Enforced across all files under `remote/web/` — 100% lines, 100% functions, 99% statements, 94% branches. Reports write to `coverage/web/`.
- **Rust (`cargo-llvm-cov`):**
  ```sh
  rustup component add llvm-tools-preview
  cargo install cargo-llvm-cov --locked --version 0.9.1
  npm run test:coverage:rust     # workspace crates -> coverage/rust/html/index.html
  npm run test:coverage:all      # includes PTY, retrieval, and Chromium coverage (Linux/macOS)
  ```

Live model evaluations are opt-in and ignored in the default suite; see [EVALUATIONS.md](EVALUATIONS.md).

## Writing regressions

1. Reproduce at the smallest boundary; assert preserved history, exact output, denied side effects, or request counts.
2. For UI/interactive bugs, add a Playwright or PTY scenario alongside the unit test using condition-based waits (no fixed sleeps).
3. For write/mutation failure paths, prove no automatic replay occurs.
4. Never weaken assertions, exclude production files from coverage, or add retries to mask flakes.
