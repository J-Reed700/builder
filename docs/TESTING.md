# Testing

You need Rust 1.95+, Node.js 22+ and Python 3.11+. No test needs a model or an API
key.

```sh
npm ci
npx playwright install chromium firefox webkit    # on Linux, add --with-deps
npm run test:all
```

| Tests | Where | Run with |
| --- | --- | --- |
| Rust | `src/`, `crates/`, `tests/` | `cargo test --workspace --locked` |
| Browser client | `tests/web/` | `npm test` |
| Browser client with a real host | `tests/browser/` | `npm run test:browser` |
| Terminal (Linux, macOS) | `tests/terminal/*.py` | `cargo build --locked && python3 tests/terminal/smoke.py target/debug/buildog` |
| Code search | `eval/retrieval/` | `cargo run --locked --example retrieval_eval -- eval/retrieval/cases.json` |
| Desktop app | `desktop/`, `tests/desktop/` | `python3 scripts/test.py --desktop` |
| Gateway in Docker | `tests/remote/container.py` | `python3 scripts/test.py --docker` |

`npm run test:all` runs everything except the desktop app and the Docker test.
`python3 scripts/test.py --skip-browsers` leaves out Playwright. Tests that need a
real model are described in [Evaluations](EVALUATIONS.md).

When a browser test fails, look at it with `npx playwright show-report`.

## Fixtures

The browser client's tests use JSON captured from the real host, in
`tests/web/fixtures/`. Don't write those files by hand. If you change a response,
update them and check the difference:

```sh
UPDATE_FIXTURES=1 cargo test --test remote
npm test
```

For a new fixture, replace IDs, times and paths with fixed values before calling
`assert_fixture`.

## Coverage

`npm test` fails if the browser client drops below 100% of lines and functions, 99%
of statements or 94% of branches. Rust has a minimum per package in
`tests/coverage/baseline.json`:

```sh
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov --locked --version 0.9.1
npm run test:coverage:rust    # report in coverage/rust/html/index.html
```

## CI

Checks run on pull requests and on `main`. `scripts/changed_parts.py` looks at the
changed files: a docs-only change skips the tests, and a change to the browser client
runs only its own. The desktop app is tested on all three systems when it changes, and
on Linux when other Rust code does. Anything else runs everything. Windows and macOS each run as two
jobs, one for the `builder` package and one for the rest.

## Writing tests

- Test at the smallest level that shows the problem.
- Wait for a condition, not for a fixed time.
- For a failed edit or command, check that it isn't run again.
- Don't add retries or lower a minimum to get a test to pass.
