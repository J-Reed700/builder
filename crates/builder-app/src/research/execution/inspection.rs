//! Inspection, recall, history, and status research operations.
use super::super::retrieval::{recall, status_with_settings};
use super::{ExecutionContext, load_records};
use anyhow::Result;
use builder_core::domain::{
    research::{Phase, Request, ResearchRepository},
    session::JournalRepository,
};
use builder_tools::code::research as execution;
use serde_json::{Value, json};

pub(super) async fn semantic<S>(ctx: &ExecutionContext<'_, S>, request: &Request) -> Result<Value> {
    builder_tools::code::semantic::query_with_settings(ctx.workspace, request, ctx.settings).await
}

pub(super) fn observe<S>(
    ctx: &ExecutionContext<'_, S>,
    artifacts: &[builder_core::domain::research::Artifact],
) -> Result<Value> {
    Ok(json!({
        "observations": execution::observe(ctx.workspace, artifacts)?,
        "meaning": "Observed source versions. Excerpts may be previews; interpretation and dependency completeness remain unproven."
    }))
}

pub(super) fn symbols<S>(
    ctx: &ExecutionContext<'_, S>,
    query: &str,
    glob: Option<&str>,
) -> Result<Value> {
    execution::symbols(ctx.workspace, query, glob)
}

pub(super) fn recall_request<S: ResearchRepository>(
    ctx: &ExecutionContext<'_, S>,
    query: &str,
    phase: &Phase,
) -> Result<Value> {
    let records = load_records(ctx)?;
    recall(&records, ctx.workspace, query, phase, ctx.settings)
}

pub(super) fn history_search<S: ResearchRepository>(
    ctx: &ExecutionContext<'_, S>,
    query: &str,
    before_seq: Option<i64>,
    include_archived: bool,
) -> Result<Value> {
    let results = ctx
        .store
        .evidence_history(ctx.session, query, before_seq, include_archived)?
        .into_iter()
        .take(ctx.settings.history_search_results)
        .collect::<Vec<_>>();
    Ok(json!({
        "results": results,
        "pagination": "Use the smallest returned seq as before_seq to continue; originals remain intact"
    }))
}

pub(super) fn history_read<S: ResearchRepository>(
    ctx: &ExecutionContext<'_, S>,
    seq: i64,
    offset: usize,
) -> Result<Value> {
    ctx.store
        .evidence_page_limited(ctx.session, seq, offset, ctx.settings.history_page_bytes)
}

pub(super) fn status<S: ResearchRepository + JournalRepository>(
    ctx: &ExecutionContext<'_, S>,
) -> Result<Value> {
    status_with_settings(ctx.store, ctx.session, ctx.workspace, ctx.settings)
}
