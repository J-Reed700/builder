//! The checkout read as code: the language-aware index, the LSP pool,
//! Git history and source research.
pub mod git_history;
pub mod index;
pub mod lang;
pub mod research;
pub mod semantic;

/// VCS and build-cache directories excluded from isolated research snapshots
/// (preserves checked-in `vendor/`, `dist/`, and `build/` directories that
/// verification runs may depend on).
pub(crate) const EXCLUDED_SNAPSHOT_DIRS: &[&str] =
    &[".git", ".buildog", "target", "node_modules", "__pycache__"];

/// Broader generated and vendored directory names excluded from code-index
/// scans so indexing focuses on authored source code.
pub(crate) const EXCLUDED_BUILD_DIRS: &[&str] = &[
    ".git",
    ".buildog",
    "target",
    "node_modules",
    "vendor",
    "dist",
    "build",
    "__pycache__",
];
