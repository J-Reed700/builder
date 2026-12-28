# Contributing

Issues and focused pull requests are welcome. Open an issue before larger design or compatibility changes.

## Engineering rules

- Keep crate dependencies acyclic (`builder` → `builder-app` → infrastructure crates → `builder-config` → `builder-core`), enforced by `tests/architecture/main.rs`.
- Preserve all persistence and recovery invariants in [ARCHITECTURE.md](ARCHITECTURE.md).
- Keep provider details out of `builder-app`, terminal/HTTP details out of library crates, and SQL private to `builder-store`.
- Use closed enums for domain states, RAII guards for lifetimes, and bounded I/O/retries/subprocesses. `unsafe` code is forbidden workspace-wide.
- Never dispatch provisional tool calls, automatically replay uncertain tool execution, or silently truncate conversation history.
- Pass narrow capabilities (`&EmbeddingRuntime`, individual repository ports) instead of broad service contexts.
- Add a behavioral regression test for any reliability, recovery, or permission change.
- Inherit package version, edition, license, and MSRV from the workspace manifest.

## Pre-PR checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
npm ci
npm test
npm run test:browser
```

Install Playwright browsers once with `npx playwright install chromium firefox webkit`. Run `npm run test:all` to include retrieval and Unix PTY suites (see [docs/TESTING.md](docs/TESTING.md)).

For retrieval changes, also run:

```sh
cargo run --locked --example retrieval_eval -- eval/retrieval/cases.json
```
