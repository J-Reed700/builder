//! Source-backed memory policy. Derived notes never override instructions or outcomes.
pub mod consolidation;
mod evidence;
mod extraction;
pub mod guard;
mod idle;
pub mod ops;
mod retrieval;
mod tools;

use crate::retrieval::embedding::EmbeddingRuntime;
use anyhow::Result;
use builder_config::Config;
use builder_tools::Workspace;
use std::cell::Cell;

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

pub struct MemoryRuntime {
    embeddings: EmbeddingRuntime,
    extraction_attempt: Cell<i64>,
}

impl MemoryRuntime {
    pub fn lexical() -> Self {
        Self {
            embeddings: EmbeddingRuntime::lexical(),
            extraction_attempt: Cell::new(0),
        }
    }

    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        if !config.memory.enabled {
            return Ok(None);
        }
        Ok(Some(Self {
            embeddings: EmbeddingRuntime::from_config(config)?,
            extraction_attempt: Cell::new(0),
        }))
    }

    /// The shared embedding service; code retrieval needs no memory policy.
    pub fn embeddings(&self) -> &EmbeddingRuntime {
        &self.embeddings
    }

    pub fn scope(workspace: &Workspace) -> String {
        workspace.root().to_string_lossy().into_owned()
    }

    pub fn reset_network(&self) {
        self.extraction_attempt.set(0);
        self.embeddings.reset();
    }
}

/// `text` within `max` bytes, a cut marked as an excerpt of a message that is
/// kept whole elsewhere.
fn bounded(text: &str, max: usize) -> String {
    builder_core::text::clip_marked(text, max, " [excerpt; original retained]").into_owned()
}
