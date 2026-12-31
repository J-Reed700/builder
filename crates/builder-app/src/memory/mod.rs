//! Source-backed memory policy. Derived notes never override instructions or outcomes.
pub mod consolidation;
mod evidence;
mod extraction;
pub mod guard;
mod idle;
pub mod ops;
mod retrieval;
mod stale;
mod tools;

use crate::retrieval::embedding::EmbeddingRuntime;
use anyhow::Result;
use builder_config::Config;
use builder_tools::Workspace;
use std::sync::Mutex;

pub use consolidation::{
    ConsolidationPolicy, ConsolidationReport, consolidate_memories, consolidate_memories_at,
    current_confidence,
};
pub use extraction::EXTRACTION_EXISTING_NOTES_LIMIT;
pub use guard::{
    IdleExtractionDecision, IdleExtractionGuardInput, check_idle_extraction_guard,
    evaluate_idle_extraction_guard, resolve_extraction_profile,
};
pub use idle::{IdleExtraction, IdlePass};
pub use tools::{definitions, is_memory};

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct ExtractionBackoff {
    /// Highest session sequence number attempted in this runtime.
    pub(super) attempted_through: i64,
    /// Consecutive failed extraction attempts without a success.
    pub(super) failures: u32,
    /// Earliest instant the same sequence number may be retried after failure.
    pub(super) next_retry: Option<std::time::Instant>,
}

pub struct MemoryRuntime {
    embeddings: EmbeddingRuntime,
    extraction_backoff: Mutex<ExtractionBackoff>,
}

impl MemoryRuntime {
    pub fn lexical() -> Self {
        Self {
            embeddings: EmbeddingRuntime::lexical(),
            extraction_backoff: Mutex::new(ExtractionBackoff::default()),
        }
    }

    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        if !config.memory.enabled {
            return Ok(None);
        }
        Ok(Some(Self {
            embeddings: EmbeddingRuntime::from_config(config)?,
            extraction_backoff: Mutex::new(ExtractionBackoff::default()),
        }))
    }

    /// The shared embedding service; code retrieval needs no memory policy.
    pub fn embeddings(&self) -> &EmbeddingRuntime {
        &self.embeddings
    }

    pub fn scope(workspace: &Workspace) -> String {
        workspace.root().to_string_lossy().into_owned()
    }

    pub(super) fn backoff(&self) -> ExtractionBackoff {
        *self
            .extraction_backoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn set_backoff(&self, next: ExtractionBackoff) {
        *self
            .extraction_backoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
    }

    pub fn reset_network(&self) {
        self.set_backoff(ExtractionBackoff::default());
        self.embeddings.reset();
    }
}

/// `text` within `max` bytes, a cut marked as an excerpt of a message that is
/// kept whole elsewhere.
fn bounded(text: &str, max: usize) -> String {
    builder_core::text::clip_marked(text, max, " [excerpt; original retained]").into_owned()
}

#[cfg(test)]
mod send_sync_tests {
    use super::MemoryRuntime;

    #[test]
    fn memory_runtime_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<MemoryRuntime>();
    }
}
