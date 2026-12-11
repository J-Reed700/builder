//! The port retrieval embeds text through. The pinned local model and remote
//! embedding endpoints implement it; the embedding runtime holds one and owns
//! the fingerprint, prefixes, caching, deadlines and failure state around it.
use anyhow::Result;
use std::{future::Future, pin::Pin};

/// An embedding in progress, boxed so the runtime can hold any [`Embedder`],
/// and `Send` so it can run on a spawned task.
pub type BoxedEmbedding<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Turns text into vectors. Every vector returned passes
/// [`validate_vector`](super::memory::validate_vector). An embedder is `Send`
/// so that an agent holding one can still move between threads, and `Sync` so
/// that an embedding, which borrows it, is `Send` too.
pub trait Embedder: Send + Sync {
    /// The vector for `text`.
    fn embed<'a>(&'a self, text: &'a str) -> BoxedEmbedding<'a, Vec<f32>>;

    /// One vector per text, in order. An embedder without a batch request
    /// embeds the texts one at a time.
    fn embed_batch<'a>(&'a self, texts: &'a [String]) -> BoxedEmbedding<'a, Vec<Vec<f32>>> {
        Box::pin(async move {
            let mut vectors = Vec::with_capacity(texts.len());
            for text in texts {
                vectors.push(self.embed(text).await?);
            }
            Ok(vectors)
        })
    }
}
