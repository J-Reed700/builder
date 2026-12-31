//! Bounded embedding access shared by memory retrieval and the code index.
//! Selects the configured [`Embedder`] and owns the fingerprints, caching,
//! deadlines, and failure state around it; it knows nothing about memory
//! records, conversations, or repository storage.
use anyhow::{Result, ensure};
use builder_config::{Config, EmbeddingBackend, ModelRole};
use builder_core::domain::{embedding::Embedder, memory::digest};
use builder_provider::Endpoint;
use serde_json::json;
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Upper bound on stored embedding error strings so an oversized HTTP error
/// body can never bloat retrieval packets or trigger unbounded trimming.
const MAX_EMBEDDING_ERROR_BYTES: usize = 512;

pub struct EmbeddingRuntime {
    embedder: Option<Box<dyn Embedder>>,
    fingerprint: String,
    /// Bounds each [`Self::embed`]; a batch takes its caller's timeout.
    deadline: Duration,
    query_prefix: String,
    document_prefix: String,
    embedding_failed: AtomicBool,
    embedding_error: Mutex<Option<String>>,
    query_cache: Mutex<Option<(String, Vec<f32>)>>,
}

impl EmbeddingRuntime {
    pub fn lexical() -> Self {
        Self {
            embedder: None,
            fingerprint: String::new(),
            deadline: Duration::ZERO,
            query_prefix: String::new(),
            document_prefix: String::new(),
            embedding_failed: AtomicBool::new(false),
            embedding_error: Mutex::new(None),
            query_cache: Mutex::new(None),
        }
    }
    pub fn from_config(config: &Config) -> Result<Self> {
        let mut runtime = Self::lexical();
        match config.memory.embedding_backend {
            EmbeddingBackend::Local => {
                runtime.fingerprint = digest(builder_embedding::FINGERPRINT.as_bytes());
                runtime.embedder = Some(Box::new(builder_embedding::LocalEmbedding::new(
                    config.memory.local_model_dir.clone(),
                )));
                // The first embedding also loads the model.
                runtime.deadline = Duration::from_secs(15);
                return Ok(runtime);
            }
            EmbeddingBackend::Lexical => return Ok(runtime),
            EmbeddingBackend::Remote => {}
        }
        let selected = if let Some(name) = &config.memory.embedding_profile {
            Some(config.profile(Some(name))?.1)
        } else {
            let candidates = config
                .profiles
                .values()
                .filter(|p| p.roles.contains(&ModelRole::Embed))
                .collect::<Vec<_>>();
            if candidates.len() == 1 {
                Some(candidates[0].clone())
            } else {
                None
            }
        };
        if let Some(profile) = selected {
            ensure!(
                profile.roles.contains(&ModelRole::Embed),
                "Memory embedding profile must have the embed role"
            );
            runtime.fingerprint = digest(
                serde_json::to_string(&json!([
                    profile.base_url,
                    profile.model,
                    config.memory.query_prefix,
                    config.memory.document_prefix,
                    config.memory.embedding_revision
                ]))?
                .as_bytes(),
            );
            runtime.embedder = Some(Box::new(Endpoint::new(profile)?));
            runtime.deadline = Duration::from_secs(3);
            runtime.query_prefix = config.memory.query_prefix.clone();
            runtime.document_prefix = config.memory.document_prefix.clone();
        }
        Ok(runtime)
    }
    pub fn reset(&self) {
        self.embedding_failed.store(false, Ordering::Relaxed);
        self.embedding_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.query_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
    pub async fn embed(&self, text: &str, query: bool) -> Option<Vec<f32>> {
        if query {
            let cached = self
                .query_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((cached_text, vector)) = &*cached
                && cached_text == text
            {
                return Some(vector.clone());
            }
        }
        if self.embedding_failed.load(Ordering::Relaxed) {
            return None;
        }
        let embedder = self.embedder.as_ref()?;
        let prefix = if query {
            &self.query_prefix
        } else {
            &self.document_prefix
        };
        let input = format!("{prefix}{text}");
        match tokio::time::timeout(self.deadline, embedder.embed(&input))
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "Embedding deadline exceeded; using lexical retrieval"
                ))
            }) {
            Ok(vector) => {
                if query {
                    *self
                        .query_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((text.into(), vector.clone()));
                }
                Some(vector)
            }
            Err(error) => {
                self.record_failure(&error.to_string());
                None
            }
        }
    }
    pub async fn embed_batch(&self, texts: &[String], timeout_secs: u64) -> Option<Vec<Vec<f32>>> {
        if self.embedding_failed.load(Ordering::Relaxed) || texts.is_empty() {
            return None;
        }
        let embedder = self.embedder.as_ref()?;
        let inputs = texts
            .iter()
            .map(|text| format!("{}{text}", self.document_prefix))
            .collect::<Vec<_>>();
        let result = tokio::time::timeout(
            Duration::from_secs(timeout_secs.clamp(1, 600)),
            embedder.embed_batch(&inputs),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Code embedding batch deadline exceeded")));
        match result {
            Ok(vectors) if vectors.len() == texts.len() => Some(vectors),
            Ok(_) => {
                self.record_failure("Embedding provider returned an unexpected batch");
                None
            }
            Err(error) => {
                self.record_failure(&error.to_string());
                None
            }
        }
    }
    fn record_failure(&self, message: &str) {
        let bounded = builder_core::text::clip(message, MAX_EMBEDDING_ERROR_BYTES)
            .0
            .to_owned();
        *self
            .embedding_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bounded);
        self.embedding_failed.store(true, Ordering::Relaxed);
    }
    pub fn fingerprint(&self) -> Option<&str> {
        (!self.fingerprint.is_empty()).then_some(self.fingerprint.as_str())
    }
    pub fn error(&self) -> Option<String> {
        self.embedding_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    pub fn is_available(&self) -> bool {
        self.embedder.is_some() && !self.embedding_failed.load(Ordering::Relaxed)
    }

    pub fn failed(&self) -> bool {
        self.embedding_failed.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn from_test_embedder(embedder: Box<dyn Embedder>, fingerprint: &str) -> Self {
        Self {
            embedder: Some(embedder),
            fingerprint: fingerprint.to_owned(),
            deadline: Duration::from_secs(1),
            ..Self::lexical()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::Profile;
    use builder_core::domain::embedding::BoxedEmbedding;
    use std::sync::{Arc, Mutex};

    /// Records every input and answers with its length. An input ending in
    /// "unreachable" fails, and one ending in "slow" never answers.
    struct Fake(Arc<Mutex<Vec<String>>>);

    impl Embedder for Fake {
        fn embed<'a>(&'a self, text: &'a str) -> BoxedEmbedding<'a, Vec<f32>> {
            self.0.lock().unwrap().push(text.to_owned());
            Box::pin(async move {
                if text.ends_with("unreachable") {
                    anyhow::bail!("fake embedder unreachable");
                }
                if text.ends_with("slow") {
                    return std::future::pending().await;
                }
                Ok(vec![text.len() as f32, 1.0])
            })
        }
    }

    #[tokio::test]
    async fn a_fake_embedder_drives_the_runtime() {
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let runtime = EmbeddingRuntime {
            embedder: Some(Box::new(Fake(inputs.clone()))),
            fingerprint: "fake".into(),
            deadline: Duration::from_millis(50),
            query_prefix: "q: ".into(),
            document_prefix: "d: ".into(),
            ..EmbeddingRuntime::lexical()
        };
        assert_eq!(runtime.fingerprint(), Some("fake"));
        assert!(runtime.is_available());

        // Each input carries its prefix, and a repeated query is answered
        // from the cache.
        assert_eq!(runtime.embed("shield", true).await, Some(vec![9.0, 1.0]));
        assert_eq!(runtime.embed("shield", true).await, Some(vec![9.0, 1.0]));
        assert_eq!(
            runtime.embed_batch(&["a".into(), "bc".into()], 1).await,
            Some(vec![vec![4.0, 1.0], vec![5.0, 1.0]])
        );
        assert_eq!(*inputs.lock().unwrap(), ["q: shield", "d: a", "d: bc"]);

        // A failure is kept until reset, and nothing reaches the embedder
        // meanwhile.
        assert_eq!(runtime.embed("unreachable", false).await, None);
        assert!(runtime.failed() && !runtime.is_available());
        assert_eq!(
            runtime.error().as_deref(),
            Some("fake embedder unreachable")
        );
        assert_eq!(runtime.embed_batch(&["a".into()], 1).await, None);
        assert_eq!(inputs.lock().unwrap().len(), 4);
        runtime.reset();
        assert!(runtime.is_available() && runtime.error().is_none());

        // An embedder that misses the deadline fails like one that errs.
        assert_eq!(runtime.embed("slow", true).await, None);
        assert!(runtime.failed());
        assert!(runtime.error().unwrap().contains("deadline exceeded"));
    }

    #[tokio::test]
    async fn oversized_embedding_error_is_capped_at_character_boundary() {
        struct HugeError;
        impl Embedder for HugeError {
            fn embed<'a>(&'a self, _text: &'a str) -> BoxedEmbedding<'a, Vec<f32>> {
                Box::pin(async move { anyhow::bail!("{}", "é".repeat(10_000)) })
            }
        }
        let runtime = EmbeddingRuntime {
            embedder: Some(Box::new(HugeError)),
            fingerprint: "huge".into(),
            deadline: Duration::from_secs(1),
            ..EmbeddingRuntime::lexical()
        };
        assert_eq!(runtime.embed("q", true).await, None);
        let err = runtime.error().expect("error recorded");
        assert!(err.len() <= MAX_EMBEDDING_ERROR_BYTES, "len={}", err.len());
        assert!(!err.is_empty());
    }

    /// Stored vectors are keyed by the fingerprint, so a changed digest would
    /// leave every stored vector unreachable.
    #[test]
    fn fingerprints_match_stored_vectors() {
        let mut config = Config::default();
        config.memory.embedding_backend = EmbeddingBackend::Local;
        assert_eq!(
            EmbeddingRuntime::from_config(&config)
                .unwrap()
                .fingerprint(),
            Some("aba6e4547c290c825cc5fc168230b8979301b4af29c748b74414ca4490bf9a60")
        );
        config.profiles.insert(
            "embed".into(),
            Profile {
                base_url: "http://127.0.0.1:8081/v1".into(),
                model: "nomic-embed-text".into(),
                roles: vec![ModelRole::Embed],
                ..Default::default()
            },
        );
        config.memory.embedding_backend = EmbeddingBackend::Remote;
        config.memory.embedding_profile = Some("embed".into());
        config.memory.query_prefix = "search_query: ".into();
        config.memory.document_prefix = "search_document: ".into();
        config.memory.embedding_revision = "2".into();
        assert_eq!(
            EmbeddingRuntime::from_config(&config)
                .unwrap()
                .fingerprint(),
            Some("db49d4df2418c5e7920970e5cff4f61a24dc51c334b08b22b8da9a8d7e66d596")
        );
    }
}
