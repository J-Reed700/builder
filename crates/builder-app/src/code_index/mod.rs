//! Application policy for current-code retrieval. Exact/FTS, graph and dense
//! ranks are independent signals; embeddings are never treated as correctness.

mod indexing;
mod query;
mod watcher;

pub use indexing::{coverage, maintain, query_summary, refresh, status};
pub use query::{packet, search, search_with_trace};
pub use watcher::CodeIndexWatch;

pub(crate) use crate::retrieval::EXCERPT_LIMITED;
use crate::retrieval::text::scope;

/// `text` as an excerpt of at most `limit` bytes, a cut marked with
/// [`EXCERPT_LIMITED`].
fn clip(text: &str, limit: usize) -> String {
    builder_core::text::clip_marked(text, limit, EXCERPT_LIMITED).into_owned()
}

#[cfg(test)]
use crate::retrieval::text::query_terms;
#[cfg(test)]
use query::reciprocal;
#[cfg(test)]
use watcher::should_refresh;
#[cfg(test)]
mod tests;
