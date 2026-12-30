# Contributing

Issues and focused pull requests are welcome. Open an issue first for larger changes.

## Before you open a pull request

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

If you changed the browser client:

```sh
npm ci
npx playwright install chromium firefox webkit    # once
npm test
npm run test:browser
```

If you changed a dependency, also update the desktop app's lock file:

```sh
cargo update --workspace --manifest-path desktop/Cargo.toml
```

[Testing](docs/TESTING.md) covers the terminal and retrieval tests.

## Rules

- Follow the package layers and the turn rules in [Architecture](ARCHITECTURE.md).
- Never run a tool call from an incomplete reply, rerun an interrupted edit or
  command, or drop history silently.
- Put limits on I/O, retries and subprocesses.
- Add a test for any change to recovery or permissions.
- Write docs and comments in plain language, and only what a reader needs.
