//! One idle memory pass, as every frontend runs it once a session's turn ends.

use super::{MemoryRuntime, check_idle_extraction_guard, resolve_extraction_profile};
use anyhow::Result;
use builder_config::Profile;
use builder_core::domain::{memory::MemoryRepository, usage::UsageRepository};
use builder_provider::Endpoint;
use builder_tools::Workspace;

/// Where a session's idle extraction goes: the profile
/// `memory.extraction_profile` names, else the utility profile
/// ([`resolve_extraction_profile`]), and the endpoint that serves it.
pub struct IdleExtraction {
    profile: Profile,
    provider: Endpoint,
    separate_endpoint: bool,
}

impl IdleExtraction {
    /// Extraction for a session running `foreground`, with utility calls on
    /// `utility`, on the profile `named` when the config names one.
    ///
    /// # Errors
    /// The chosen profile is not valid, or its endpoint cannot be built.
    pub fn new(named: Option<&Profile>, foreground: &Profile, utility: &Profile) -> Result<Self> {
        let (profile, separate_endpoint) = resolve_extraction_profile(named, foreground, utility)?;
        Ok(Self {
            provider: MemoryRuntime::extraction_provider(profile)?,
            profile: profile.clone(),
            separate_endpoint,
        })
    }
}

/// What an idle pass did.
#[derive(Debug)]
pub enum IdlePass {
    /// Extraction ran, and failed if this holds an error.
    Extracted(Result<()>),
    /// Extraction waits for a better moment, for the reason given; only the
    /// embeddings still to index were indexed.
    Deferred(String),
}

impl std::fmt::Display for IdlePass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Extracted(Ok(())) => f.write_str("idle pass complete; no extraction error"),
            Self::Extracted(Err(error)) => write!(f, "maintenance failed; will retry: {error}"),
            Self::Deferred(reason) => {
                write!(
                    f,
                    "idle LLM extraction deferred ({reason}); indexing complete"
                )
            }
        }
    }
}

impl MemoryRuntime {
    /// One idle pass over `session`: extraction when its endpoint can take the
    /// work now ([`check_idle_extraction_guard`]), otherwise only the
    /// embeddings still to index.
    pub async fn idle_pass(
        &self,
        extraction: &IdleExtraction,
        store: &mut (impl MemoryRepository + UsageRepository),
        session: &str,
        workspace: &Workspace,
    ) -> IdlePass {
        let guard = check_idle_extraction_guard(
            &extraction.provider,
            &extraction.profile,
            extraction.separate_endpoint,
        )
        .await;
        if guard.should_extract() {
            IdlePass::Extracted(
                self.maintain(
                    &extraction.provider,
                    store,
                    session,
                    workspace,
                    &extraction.profile,
                )
                .await,
            )
        } else {
            self.maintain_index(store, workspace).await;
            IdlePass::Deferred(guard.reason().to_owned())
        }
    }
}
