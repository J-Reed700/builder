//! Memory tool policy. Tool schemas belong to builder-tools.
use super::MemoryRuntime;
use anyhow::{Context, Result, ensure};
use builder_core::domain::memory::{Memory, MemoryKind, MemoryRepository};
use builder_tools::{Action, Workspace, security::redact};
use serde_json::json;
use std::collections::HashMap;

pub use builder_tools::memory_definitions as definitions;

impl MemoryRuntime {
    pub async fn execute(
        &self,
        store: &mut dyn MemoryRepository,
        session: &str,
        workspace: &Workspace,
        action: &Action,
    ) -> Result<String> {
        self.execute_with_settings(store, session, workspace, action, None)
            .await
    }

    pub async fn execute_with_settings(
        &self,
        store: &mut dyn MemoryRepository,
        session: &str,
        workspace: &Workspace,
        action: &Action,
        settings: Option<&builder_config::PipelineSettings>,
    ) -> Result<String> {
        let scope = Self::scope(workspace);
        let value = match action {
            Action::MemorySearch { query } => match settings {
                Some(settings) => {
                    self.search_with_settings(store, workspace, query, settings)
                        .await?
                }
                None => self.search(store, workspace, query).await?,
            },
            Action::MemoryGet { key, revision } => {
                let memory = store
                    .memory_get(&scope, key, *revision)?
                    .context("Memory not found")?;
                let fresh = Self::fresh(store, workspace, &memory, &mut HashMap::new());
                json!({"fresh":fresh,"historical_revision":revision.is_some(),"memory":memory,"instruction":"Historical/stale contents are not current truth"})
            }
            Action::MemoryUpsert {
                key,
                text,
                expected_revision,
                evidence_call_ids,
            } => {
                ensure!(
                    !redact::contains_secret(text),
                    "Memory text contains a secret; leave it out"
                );
                let evidence = self.evidence(store, session, workspace, evidence_call_ids)?;
                let memory = Memory {
                    key: key.clone(),
                    revision: 0,
                    kind: MemoryKind::Finding,
                    text: text.clone(),
                    evidence,
                    origin_session: session.into(),
                    origin_seq: store.memory_latest_seq(session)?,
                    created_at: String::new(),
                    pinned: false,
                    confidence: None,
                    last_verified_at: None,
                };
                json!(store.memory_put(&scope, *expected_revision, memory)?)
            }
            Action::MemoryForget {
                key,
                expected_revision,
            } => {
                store.memory_forget(&scope, key, *expected_revision)?;
                json!({"forgotten":key,"note":"Removed from retrieval; original transcript and revisions retained"})
            }
            _ => anyhow::bail!("Not a memory action"),
        };
        Ok(serde_json::to_string(&value)?)
    }
}

pub fn is_memory(action: &Action) -> bool {
    matches!(
        action,
        Action::MemorySearch { .. }
            | Action::MemoryGet { .. }
            | Action::MemoryUpsert { .. }
            | Action::MemoryForget { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::session::SessionRepository;
    use builder_store::Store;

    #[tokio::test]
    async fn memory_upsert_rejects_secret_bearing_text() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("secret", "local", dir.path(), "sys").unwrap();
        let memory = MemoryRuntime::lexical();
        let token = format!("ghp_{}", "a".repeat(36));
        let action = Action::MemoryUpsert {
            key: "creds".into(),
            text: format!("Use token {token} for deploys"),
            expected_revision: 0,
            evidence_call_ids: vec!["c1".into()],
        };
        let err = memory
            .execute(&mut store, &session, &workspace, &action)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("contains a secret"),
            "unexpected error: {err:#}"
        );
    }
}
