//! Application policy for current-code retrieval. Exact/FTS, graph and dense
//! ranks are independent signals; embeddings are never treated as correctness.

mod indexing;
mod query;
mod watcher;

pub use indexing::{coverage, maintain, query_summary, refresh, status};
pub use query::{packet, search, search_with_trace};
pub use watcher::CodeIndexWatch;

use builder_tools::Workspace;

fn scope(workspace: &Workspace) -> String {
    workspace.root().to_string_lossy().into_owned()
}

/// What ends an excerpt the code index cut, for whoever must tell a cut one
/// from a whole one.
pub(crate) const EXCERPT_LIMITED: &str = "\n[excerpt limited]";

/// `text` as an excerpt of at most `limit` bytes, a cut marked with
/// [`EXCERPT_LIMITED`].
fn clip(text: &str, limit: usize) -> String {
    builder_core::text::clip_marked(text, limit, EXCERPT_LIMITED).into_owned()
}

#[cfg(test)]
use query::{query_terms, reciprocal};
#[cfg(test)]
use watcher::should_refresh;
#[cfg(test)]
mod tests;
