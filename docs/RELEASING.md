# Releases

Pushing a `v*` tag triggers `.github/workflows/release.yml`:

1. **Quality gates:** `cargo fmt`, `clippy`, workspace tests, offline retrieval gates, browser recovery (`remote_web.cjs`), Unix PTY regressions (`smoke`, `interrupt`, `compact`), and Docker gateway end-to-end tests must all pass.
2. **Artifacts:** Builds Linux (`x86_64`), macOS (`aarch64`), and Windows (`x86_64`) archives with SHA-256 checksums and publishes them to the GitHub Release.
3. **Gateway image:** Builds and pushes `ghcr.io/j-reed700/builder-gateway` (`latest` and semver tags).

Manual `workflow_dispatch` runs execute the same quality gates, target builds (uploaded as workflow artifacts, without creating a GitHub Release), and gateway image publish.
