//! Planning, hypothesis, verification, candidate, procedure, and finish operations.
use super::super::{
    evidence::{
        current_procedures, identifier, lookup, observations, recorded_check, verification_fresh,
    },
    measurement::measure,
    retrieval::{StatusInput, status_from_records},
};
use super::{ExecutionContext, load_records, text_bound};
use anyhow::{Context, Result, ensure};
use builder_core::domain::{
    research::{Artifact, Completion, Patch, Phase, Request, ResearchRepository},
    session::JournalRepository,
};
use builder_tools::code::research::{self as execution, Snapshot};
use serde_json::{Value, json};
use std::collections::HashSet;

pub(super) fn plan<S: ResearchRepository + JournalRepository>(
    ctx: &ExecutionContext<'_, S>,
    criteria: &[String],
) -> Result<Value> {
    ensure!(
        !criteria.is_empty(),
        "Plan needs at least one acceptance criterion"
    );
    let mut seen = HashSet::new();
    for criterion in criteria {
        text_bound("criterion", criterion, 600)?;
        ensure!(seen.insert(criterion), "Duplicate criterion");
    }
    if let Some(workflow) = ctx.store.research_workflow(ctx.session)? {
        ensure!(
            ctx.store.latest_user_seq(ctx.session)? > workflow.turn,
            "Acceptance criteria are already recorded for this request and stay fixed until the user's next message. Keep working against them: research status lists them with the checks still missing. If one cannot be met, finish with outcome unverified or blocked and say why."
        );
    }
    Ok(json!({"criteria": criteria, "state": "planned_not_completed"}))
}

pub(super) fn hypothesis<S: ResearchRepository>(
    ctx: &ExecutionContext<'_, S>,
    claim: &str,
    falsification: &str,
    evidence_ids: &[String],
) -> Result<Value> {
    text_bound("claim", claim, 1600)?;
    text_bound("falsification", falsification, 1600)?;
    ensure!(
        !evidence_ids.is_empty(),
        "Hypothesis needs at least one observe result ID"
    );
    let records = load_records(ctx)?;
    for id in evidence_ids {
        let record = lookup(&records, ctx.session, id)?;
        ensure!(
            matches!(record.request, Request::Observe { .. })
                && execution::fresh(ctx.workspace, &observations(record)?),
            "Hypothesis evidence is stale or not an observation"
        );
    }
    Ok(json!({
        "claim": claim,
        "falsification": falsification,
        "state": "proposed_not_proven",
        "evidence_ids": evidence_ids
    }))
}

pub(super) async fn verify<S: ResearchRepository>(
    ctx: &ExecutionContext<'_, S>,
    hypothesis_id: Option<&str>,
    criterion: &str,
    command: &str,
    dependencies: &[Artifact],
    timeout_secs: Option<u64>,
) -> Result<Value> {
    text_bound("criterion", criterion, 1200)?;
    if let Some(id) = hypothesis_id {
        let records = load_records(ctx)?;
        ensure!(
            matches!(
                lookup(&records, ctx.session, id)?.request,
                Request::Hypothesis { .. }
            ),
            "Expected a hypothesis ID"
        );
    }
    let mut result = measure(
        ctx.workspace,
        ctx.settings,
        command,
        dependencies,
        timeout_secs,
    )
    .await?;
    result["criterion"] = json!(criterion);
    result["hypothesis_id"] = json!(hypothesis_id);
    Ok(result)
}

pub(super) async fn recheck<S: ResearchRepository>(
    ctx: &ExecutionContext<'_, S>,
    verification_id: &str,
) -> Result<Value> {
    let records = load_records(ctx)?;
    let check = recorded_check(&records, ctx.session, verification_id, "Recheck")?;
    // Its command runs unseen, so only a check this session recorded,
    // whose verify showed that command for approval, runs again.
    ensure!(
        check.record.session == ctx.session,
        "Check {verification_id} was recorded in another session; recheck takes only this session's checks, so record it here with verify"
    );
    let mut result = measure(
        ctx.workspace,
        ctx.settings,
        check.command,
        check.dependencies,
        check.timeout_secs,
    )
    .await?;
    result["check"] = json!(identifier(check.record));
    result["criterion"] = json!(check.criterion);
    Ok(result)
}

pub(super) async fn candidate_test<S: ResearchRepository>(
    ctx: &ExecutionContext<'_, S>,
    hypothesis_id: &str,
    criterion: &str,
    patches: &[Patch],
    command: &str,
    timeout_secs: Option<u64>,
) -> Result<Value> {
    text_bound("criterion", criterion, 1200)?;
    let records = load_records(ctx)?;
    let hypothesis = lookup(&records, ctx.session, hypothesis_id)?;
    ensure!(
        matches!(hypothesis.request, Request::Hypothesis { .. }),
        "Expected hypothesis ID"
    );
    let mut result = execution::candidate_with_settings(
        ctx.workspace,
        patches,
        command,
        timeout_secs,
        ctx.settings,
    )
    .await?;
    result["criterion"] = json!(criterion);
    result["hypothesis_id"] = json!(hypothesis_id);
    Ok(result)
}

pub(super) async fn candidate_apply<S: ResearchRepository>(
    ctx: &ExecutionContext<'_, S>,
    candidate_id: &str,
) -> Result<Value> {
    let records = load_records(ctx)?;
    let candidate = lookup(&records, ctx.session, candidate_id)?;
    ensure!(
        candidate.session == ctx.session,
        "Apply candidates only in their originating session"
    );
    let Request::CandidateTest { patches, .. } = &candidate.request else {
        anyhow::bail!("Expected a candidate result");
    };
    ensure!(
        candidate.result["passed"] == true,
        "Candidate did not pass its check"
    );
    ensure!(
        Snapshot::capture(ctx.workspace)?.hash
            == candidate.result["baseline"]["hash"]
                .as_str()
                .context("Missing candidate baseline")?,
        "Workspace changed since the candidate experiment; evaluate again"
    );
    execution::apply_patches(ctx.workspace, patches).await?;
    Ok(json!({
        "applied": candidate_id,
        "verification": "Required in the real workspace; candidate check does not establish completion"
    }))
}

pub(super) struct LearnInput<'a> {
    pub key: &'a str,
    pub phase: &'a Phase,
    pub procedure: &'a str,
    pub applicability: &'a str,
    pub verification_ids: &'a [String],
    pub supersedes: Option<&'a str>,
}

pub(super) fn learn<S: ResearchRepository>(
    ctx: &ExecutionContext<'_, S>,
    input: LearnInput<'_>,
) -> Result<Value> {
    text_bound("key", input.key, 100)?;
    text_bound("procedure", input.procedure, 1600)?;
    text_bound("applicability", input.applicability, 1200)?;
    ensure!(
        !input.verification_ids.is_empty(),
        "Learning requires at least one passing verification ID"
    );
    let records = load_records(ctx)?;
    let previous = current_procedures(&records)
        .into_iter()
        .find(|r| match &r.request {
            Request::Learn { key: k, .. } | Request::Retire { key: k, .. } => k == input.key,
            _ => false,
        });
    if let Some(previous) = previous {
        ensure!(
            matches!(previous.request, Request::Learn { .. }),
            "Retired key cannot be revived; use a new key"
        );
        ensure!(
            input.supersedes.is_some_and(|id| {
                id == identifier(previous)
                    || (previous.session == ctx.session && id == previous.call_id)
            }),
            "Procedure revision changed; recall and supply supersedes ID"
        );
    } else {
        ensure!(
            input.supersedes.is_none(),
            "Superseded procedure not available"
        );
    }
    let snapshot = Snapshot::capture(ctx.workspace)?;
    for id in input.verification_ids {
        ensure!(
            verification_fresh(
                lookup(&records, ctx.session, id)?,
                ctx.workspace,
                Some(&snapshot.hash),
                &records,
            ),
            "Learning requires a fresh passing real-workspace verification; candidates, stale checks, and model analyses cannot qualify"
        );
    }
    Ok(json!({
        "key": input.key,
        "phase": input.phase,
        "procedure": input.procedure,
        "applicability": input.applicability,
        "verification_ids": input.verification_ids,
        "state": "provisional_procedure_supported_by_checks_not_universal_proof",
        "snapshot": snapshot.summary()
    }))
}

pub(super) fn retire(key: &str, reason: &str) -> Result<Value> {
    text_bound("key", key, 100)?;
    text_bound("reason", reason, 1200)?;
    Ok(json!({"key": key, "retired": true, "reason": reason}))
}

pub(super) fn finish<S: ResearchRepository + JournalRepository>(
    ctx: &ExecutionContext<'_, S>,
    outcome: &Completion,
    explanation: &str,
) -> Result<Value> {
    text_bound("explanation", explanation, 1600)?;
    let snapshot = Snapshot::capture(ctx.workspace).ok();
    if *outcome == Completion::Verified {
        let records = load_records(ctx)?;
        let (state, _) = status_from_records(
            ctx.store,
            StatusInput {
                session: ctx.session,
                workspace: ctx.workspace,
                settings: ctx.settings,
                records: &records,
                work: None,
                snapshot: snapshot.as_ref(),
            },
        )?;
        ensure!(
            state["ready_to_finish_verified"] == true,
            "Cannot finish verified: missing, stale, failed, or insufficiently reviewed checks"
        );
    }
    Ok(json!({
        "outcome": outcome,
        "explanation": explanation,
        "snapshot": snapshot.map(|s| s.summary())
    }))
}
