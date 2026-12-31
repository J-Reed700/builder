//! The checkout read as code: the language-aware index, the LSP pool,
//! Git history and source research.
pub mod git_history;
pub mod index;
pub mod lang;
pub mod research;
pub mod semantic;

/// Generated and VCS directory names excluded from both code-index snapshots
/// and research workspace walks.
pub(crate) const EXCLUDED_BUILD_DIRS: &[&str] = &[
    ".git",
    ".builder",
    "target",
    "node_modules",
    "vendor",
    "dist",
    "build",
    "__pycache__",
];
