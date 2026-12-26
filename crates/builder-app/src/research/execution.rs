//! Typed research operations and bounded independent model analysis.
mod inspection;
mod review;
mod verification;

use super::scope;
use anyhow::{Result, ensure};
use builder_config::PipelineSettings;
use builder_core::domain::{
    research::{Record, Request, ResearchRepository},
    session::JournalRepository,
};
use builder_provider::Provider;
use builder_tools::{Workspace, code::research as execution};
use serde_json::json;
use verification::LearnInput;

/// Bytes a research result aims to fit in; longer text in it is shortened.
const OUTPUT_BYTES: usize = 30_000;

/// Shared execution inputs passed to operation handlers.
struct ExecutionContext<'a, S> {
    store: &'a S,
    session: &'a str,
    workspace: &'a Workspace,
    settings: &'a PipelineSettings,
}

/// Checks that `field` holds some text and at most `max` bytes of it,
/// saying how long it is when it is too long, so it can be cut to fit.
fn text_bound(field: &str, text: &str, max: usize) -> Result<()> {
    ensure!(!text.trim().is_empty(), "{field} must not be empty");
    ensure!(
        text.len() <= max,
        "{field} is {} bytes; it must be at most {max} bytes",
        text.len()
    );
    Ok(())
}

fn load_records<S: ResearchRepository>(ctx: &ExecutionContext<'_, S>) -> Result<Vec<Record>> {
    ctx.store
        .research_records_limited(&scope(ctx.workspace), ctx.settings.retrieval_records)
}

pub async fn execute<P: Provider>(
    provider: &P,
    store: &(impl ResearchRepository + JournalRepository),
    session: &str,
    workspace: &Workspace,
    request: &Request,
    context_tokens: usize,
) -> Result<String> {
    execute_with_settings(
        provider,
        store,
        session,
        workspace,
        request,
        context_tokens,
        &PipelineSettings::default(),
    )
    .await
}

pub async fn execute_with_settings<P: Provider>(
    provider: &P,
    store: &(impl ResearchRepository + JournalRepository),
    session: &str,
    workspace: &Workspace,
    request: &Request,
    context_tokens: usize,
    settings: &PipelineSettings,
) -> Result<String> {
    settings.validate()?;
    ensure!(
        settings.operation_enabled(request.operation()),
        "Research operation {} is disabled by pipeline configuration",
        request.operation()
    );
    let ctx = ExecutionContext {
        store,
        session,
        workspace,
        settings,
    };
    let mut value = match request {
        Request::Plan { criteria } => verification::plan(&ctx, criteria)?,
        Request::Review { verification_ids } => {
            review::review_request(provider, &ctx, verification_ids, context_tokens).await?
        }
        Request::Finish {
            outcome,
            explanation,
        } => verification::finish(&ctx, outcome, explanation)?,
        Request::Semantic { .. } => inspection::semantic(&ctx, request).await?,
        Request::Observe { artifacts } => inspection::observe(&ctx, artifacts)?,
        Request::Symbols { query, glob } => inspection::symbols(&ctx, query, glob.as_deref())?,
        Request::Hypothesis {
            claim,
            falsification,
            evidence_ids,
        } => verification::hypothesis(&ctx, claim, falsification, evidence_ids)?,
        Request::Verify {
            hypothesis_id,
            criterion,
            command,
            dependencies,
            timeout_secs,
        } => {
            verification::verify(
                &ctx,
                hypothesis_id.as_deref(),
                criterion,
                command,
                dependencies,
                *timeout_secs,
            )
            .await?
        }
        Request::Recheck { verification_id } => {
            verification::recheck(&ctx, verification_id).await?
        }
        Request::CandidateTest {
            hypothesis_id,
            criterion,
            patches,
            command,
            timeout_secs,
        } => {
            verification::candidate_test(
                &ctx,
                hypothesis_id,
                criterion,
                patches,
                command,
                *timeout_secs,
            )
            .await?
        }
        Request::CandidateApply { candidate_id } => {
            verification::candidate_apply(&ctx, candidate_id).await?
        }
        Request::Learn {
            key,
            phase,
            procedure,
            applicability,
            verification_ids,
            supersedes,
        } => verification::learn(
            &ctx,
            LearnInput {
                key,
                phase,
                procedure,
                applicability,
                verification_ids,
                supersedes: supersedes.as_deref(),
            },
        )?,
        Request::Retire { key, reason } => verification::retire(key, reason)?,
        Request::Recall { query, phase } => inspection::recall_request(&ctx, query, phase)?,
        Request::HistorySearch {
            query,
            before_seq,
            include_archived,
        } => inspection::history_search(&ctx, query, *before_seq, *include_archived)?,
        Request::HistoryRead { seq, offset } => inspection::history_read(&ctx, *seq, *offset)?,
        Request::Analyze {
            question,
            artifacts,
        } => review::analyze_request(provider, &ctx, question, artifacts, context_tokens).await?,
        Request::Status => inspection::status(&ctx)?,
    };
    value["builder_research"] = json!(1);
    // The work is done by now: a large result is shortened, never refused,
    // or a check that ran would leave no record. Reserve room for the notice
    // key so adding it stays within OUTPUT_BYTES.
    const TRIMMED_NOTICE: &str =
        "Long text fields were shortened to fit this result; narrow the request to see one whole.";
    let trimmed_overhead = format!(r#","trimmed":"{TRIMMED_NOTICE}""#).len();
    if execution::fit_output(&mut value, OUTPUT_BYTES.saturating_sub(trimmed_overhead))? {
        value["trimmed"] = json!(TRIMMED_NOTICE);
    }
    Ok(serde_json::to_string(&value)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::{
        execution::{ExecutionRepository, ToolOutcome},
        protocol::{Function, Message, Role, ToolCall},
        research::{Artifact, Completion, Selector, Workflow},
        session::{HistoryPage, SessionRepository},
        todo::List as TodoList,
    };
    use builder_provider::{Event, Provider};
    use builder_store::Store;
    use builder_tools::code::research::Snapshot;
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingStore {
        inner: Store,
        records_queries: AtomicUsize,
        workflow_queries: AtomicUsize,
    }

    impl CountingStore {
        fn new(inner: Store) -> Self {
            Self {
                inner,
                records_queries: AtomicUsize::new(0),
                workflow_queries: AtomicUsize::new(0),
            }
        }

        fn reset_counts(&self) {
            self.records_queries.store(0, Ordering::Relaxed);
            self.workflow_queries.store(0, Ordering::Relaxed);
        }
    }

    impl ResearchRepository for CountingStore {
        fn research_records(&self, workspace: &str) -> Result<Vec<Record>> {
            self.inner.research_records(workspace)
        }

        fn research_records_limited(&self, workspace: &str, limit: usize) -> Result<Vec<Record>> {
            self.records_queries.fetch_add(1, Ordering::Relaxed);
            self.inner.research_records_limited(workspace, limit)
        }

        fn research_workflow(&self, session: &str) -> Result<Option<Workflow>> {
            self.workflow_queries.fetch_add(1, Ordering::Relaxed);
            self.inner.research_workflow(session)
        }

        fn research_user_query(&self, session: &str) -> Result<String> {
            self.inner.research_user_query(session)
        }

        fn evidence_history(
            &self,
            session: &str,
            query: &str,
            before_seq: Option<i64>,
            include_archived: bool,
        ) -> Result<Vec<Value>> {
            self.inner
                .evidence_history(session, query, before_seq, include_archived)
        }

        fn evidence_page(&self, session: &str, seq: i64, offset: usize) -> Result<Value> {
            self.inner.evidence_page(session, seq, offset)
        }

        fn evidence_page_limited(
            &self,
            session: &str,
            seq: i64,
            offset: usize,
            max_bytes: usize,
        ) -> Result<Value> {
            self.inner
                .evidence_page_limited(session, seq, offset, max_bytes)
        }
    }

    impl JournalRepository for CountingStore {
        fn history_page(
            &self,
            id: &str,
            before: i64,
            include_archived: bool,
        ) -> Result<HistoryPage> {
            self.inner.history_page(id, before, include_archived)
        }

        fn chat_tip(&self, id: &str) -> Result<i64> {
            self.inner.chat_tip(id)
        }

        fn chat_pending(&self, id: &str) -> Result<bool> {
            self.inner.chat_pending(id)
        }

        fn messages(&self, id: &str) -> Result<Vec<Message>> {
            self.inner.messages(id)
        }

        fn history_messages(&self, id: &str) -> Result<Vec<Message>> {
            self.inner.history_messages(id)
        }

        fn archived_messages(&self, id: &str) -> Result<Vec<Message>> {
            self.inner.archived_messages(id)
        }

        fn checkpoint_messages(&self, id: &str) -> Result<Option<Vec<Message>>> {
            self.inner.checkpoint_messages(id)
        }

        fn checkpoint(
            &mut self,
            id: &str,
            expected: &[Message],
            context: &[Message],
        ) -> Result<()> {
            self.inner.checkpoint(id, expected, context)
        }

        fn append(&mut self, id: &str, message: &Message) -> Result<()> {
            self.inner.append(id, message)
        }

        fn user_sources(&self, id: &str) -> Result<Vec<(i64, Message)>> {
            self.inner.user_sources(id)
        }

        fn latest_user_seq(&self, session: &str) -> Result<i64> {
            self.inner.latest_user_seq(session)
        }

        fn tool_result_seqs(&self, id: &str) -> Result<std::collections::HashMap<String, i64>> {
            self.inner.tool_result_seqs(id)
        }

        fn turn_context(&self, session: &str) -> Result<Option<String>> {
            self.inner.turn_context(session)
        }

        fn todos(&self, session: &str) -> Result<Option<TodoList>> {
            self.inner.todos(session)
        }
    }

    struct StubReviewer {
        mutate_path: Option<std::path::PathBuf>,
    }

    impl Provider for StubReviewer {
        async fn complete(
            &self,
            _messages: &[Message],
            _tools: &[Value],
            _emit: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            if let Some(path) = &self.mutate_path {
                std::fs::write(path, "mutated during review\n")?;
            }
            Ok(Message::text(
                Role::Assistant,
                r#"{"verdict":"adequate","reason":"check covers criterion"}"#,
            ))
        }
    }

    fn record_research_call(
        store: &mut Store,
        session: &str,
        call_id: &str,
        request: &Request,
        result: &str,
    ) {
        let mut call_msg = Message::text(Role::Assistant, "");
        call_msg.tool_calls.push(ToolCall {
            id: call_id.into(),
            kind: "function".into(),
            function: Function {
                name: "research".into(),
                arguments: json!({"request": request}).to_string(),
            },
        });
        store.append(session, &call_msg).unwrap();
        store.claim_tool(session, call_id).unwrap();
        store
            .complete_tool_with_outcome(session, call_id, result, ToolOutcome::Succeeded)
            .unwrap();
    }

    #[tokio::test]
    async fn review_loads_records_once_and_avoids_redundant_pre_review_snapshot() {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, "pub fn ok() -> bool { true }\n").unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut raw = Store::open(home.path()).unwrap();
        let session = raw.create("s", "local", workspace.root(), "sys").unwrap();
        raw.append(&session, &Message::text(Role::User, "verify lib.rs"))
            .unwrap();

        let provider = StubReviewer { mutate_path: None };
        let settings = PipelineSettings::default();

        let plan_req = Request::Plan {
            criteria: vec!["ok returns true".into()],
        };
        let plan_out = execute_with_settings(
            &provider, &raw, &session, &workspace, &plan_req, 16_000, &settings,
        )
        .await
        .unwrap();
        record_research_call(&mut raw, &session, "p1", &plan_req, &plan_out);

        let verify_req = Request::Verify {
            hypothesis_id: None,
            criterion: "ok returns true".into(),
            command: "true".into(),
            dependencies: vec![Artifact {
                path: "lib.rs".into(),
                selector: Selector::File,
            }],
            timeout_secs: Some(10),
        };
        let verify_out = execute_with_settings(
            &provider,
            &raw,
            &session,
            &workspace,
            &verify_req,
            16_000,
            &settings,
        )
        .await
        .unwrap();
        record_research_call(&mut raw, &session, "v1", &verify_req, &verify_out);

        let store = CountingStore::new(raw);
        let ctx = ExecutionContext {
            store: &store,
            session: &session,
            workspace: &workspace,
            settings: &settings,
        };
        let captures = AtomicUsize::new(0);
        let reviewed = review::review_request_with_capture(
            &provider,
            &ctx,
            &["v1".to_owned()],
            16_000,
            |ws| {
                captures.fetch_add(1, Ordering::Relaxed);
                Snapshot::capture(ws)
            },
        )
        .await
        .unwrap();

        assert_eq!(reviewed["verdict"], "adequate");
        // Single records query and single workflow lookup (no nested status_with_settings).
        assert_eq!(store.records_queries.load(Ordering::Relaxed), 1);
        assert_eq!(store.workflow_queries.load(Ordering::Relaxed), 1);
        // Exactly two snapshots: 1 pre-review baseline + 1 post-review mutation guard (never 3).
        assert_eq!(captures.load(Ordering::Relaxed), 2);

        // Status and Verified Finish also query records at most once.
        store.reset_counts();
        let _ = execute_with_settings(
            &provider,
            &store,
            &session,
            &workspace,
            &Request::Status,
            16_000,
            &settings,
        )
        .await
        .unwrap();
        assert_eq!(store.records_queries.load(Ordering::Relaxed), 1);

        store.reset_counts();
        let _ = execute_with_settings(
            &provider,
            &store,
            &session,
            &workspace,
            &Request::Finish {
                outcome: Completion::Verified,
                explanation: "not yet reviewed in journal".into(),
            },
            16_000,
            &settings,
        )
        .await;
        assert_eq!(store.records_queries.load(Ordering::Relaxed), 1);

        // Post-review mutation guard still rejects workspace edits during review.
        let mutating_provider = StubReviewer {
            mutate_path: Some(file),
        };
        let err = review::review_request_with_capture(
            &mutating_provider,
            &ctx,
            &["v1".to_owned()],
            16_000,
            Snapshot::capture,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Source changed during review"),
            "unexpected error: {err:#}"
        );
    }
}
