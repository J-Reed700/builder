//! Identity and freshness of durable research evidence.
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::research::{Artifact, Observation, Record, Request};
use builder_tools::{Workspace, code::research as execution};
use serde_json::Value;
use std::collections::HashSet;

pub(super) fn identifier(record: &Record) -> String {
    format!("{}:{}", record.session, record.call_id)
}
pub(super) fn lookup<'a>(records: &'a [Record], session: &str, id: &str) -> Result<&'a Record> {
    records
        .iter()
        .find(|r| identifier(r) == id || (r.session == session && r.call_id == id))
        .with_context(|| {
            format!(
                "Evidence record {id:?} not found (missing, rewound, failed, or outside the configured retrieval window); run a fresh observation/check and copy its returned record_id"
            )
        })
}
/// The record `id` names as evidence of a check: a verify record, or for a
/// recheck the verify record whose check it ran again. Each recheck returns an
/// id of its own, which is as good a name for the check.
pub(super) fn lookup_check<'a>(
    records: &'a [Record],
    session: &str,
    id: &str,
) -> Result<&'a Record> {
    let record = lookup(records, session, id)?;
    match record.result["check"].as_str() {
        Some(check) if matches!(record.request, Request::Recheck { .. }) => {
            lookup(records, session, check)
        }
        _ => Ok(record),
    }
}
/// A verify record, with the check it recorded.
pub(super) struct RecordedCheck<'a> {
    pub(super) record: &'a Record,
    pub(super) criterion: &'a str,
    pub(super) command: &'a str,
    pub(super) dependencies: &'a [Artifact],
    pub(super) timeout_secs: Option<u64>,
}

/// The check recorded by the verify record `id` names ([`lookup_check`]), for
/// the `operation` that takes it.
pub(super) fn recorded_check<'a>(
    records: &'a [Record],
    session: &str,
    id: &str,
    operation: &str,
) -> Result<RecordedCheck<'a>> {
    let record = lookup_check(records, session, id)?;
    // A verify that failed or was denied is recorded without a measurement,
    // so that it voids older passes; it holds no check to run again.
    if matches!(record.request, Request::Verify { .. }) {
        ensure!(
            !record.result["snapshot"].is_null(),
            "Check {id} never ran (it failed or was denied); record it with verify"
        );
    }
    match &record.request {
        Request::Verify {
            criterion,
            command,
            dependencies,
            timeout_secs,
            ..
        } => Ok(RecordedCheck {
            record,
            criterion,
            command,
            dependencies,
            timeout_secs: *timeout_secs,
        }),
        other => bail!(
            "{operation} takes verify record IDs; {id} is a {} record",
            other.operation()
        ),
    }
}
pub(super) fn observations(record: &Record) -> Result<Vec<Observation>> {
    parse_observations(&record.result["observations"])
}
fn parse_observations(value: &Value) -> Result<Vec<Observation>> {
    Ok(serde_json::from_value(value.clone())?)
}

/// One execution of a recorded check: the first, in its `verify` record, or a
/// later one, in a `recheck` record. Both hold the verify result's shape.
#[derive(Clone, Copy)]
pub struct Run<'a> {
    result: &'a Value,
}

impl<'a> Run<'a> {
    /// The run that `result`, of `request`, holds: a verify's or a recheck's.
    /// Other operations hold none.
    pub fn of(request: &Request, result: &'a Value) -> Option<Self> {
        matches!(request, Request::Verify { .. } | Request::Recheck { .. })
            .then_some(Self { result })
    }

    /// The command that ran: the check's identity across its runs.
    pub fn command(self) -> &'a Value {
        &self.result["command"]
    }

    /// Whether the command passed and the source held still while it ran.
    pub fn passed(self) -> bool {
        self.result["passed"] == true
    }

    pub(super) fn output(self) -> &'a str {
        self.result["output"].as_str().unwrap_or_default()
    }

    /// The versions of the check's dependencies the run measured.
    pub(super) fn observations(self) -> &'a Value {
        &self.result["observations"]
    }

    /// Whether it passed on exactly the current source: the workspace
    /// snapshot `hash`, with every declared dependency unchanged.
    fn passes_on(self, workspace: &Workspace, hash: Option<&str>) -> bool {
        self.passed()
            && hash.is_some_and(|h| self.result["snapshot"]["hash"].as_str() == Some(h))
            && parse_observations(self.observations())
                .is_ok_and(|o| execution::fresh(workspace, &o))
    }
}

/// The record holding the newest run of `check`, a verify record, among those
/// before the sequence number `before`: the latest recheck of it, or the
/// verify itself.
fn latest_run_record<'a>(check: &'a Record, records: &'a [Record], before: i64) -> &'a Record {
    let id = identifier(check);
    records
        .iter()
        .filter(|r| {
            r.seq < before
                && matches!(r.request, Request::Recheck { .. })
                && r.result["check"] == id.as_str()
        })
        .max_by_key(|r| r.seq)
        .unwrap_or(check)
}

/// The newest run of `check`, a verify record: the run it stands on.
pub(super) fn latest_run<'a>(check: &'a Record, records: &'a [Record]) -> Run<'a> {
    latest_run_before(check, records, i64::MAX)
}

/// The run `check`, a verify record, stood on at the sequence number `before`.
pub(super) fn latest_run_before<'a>(
    check: &'a Record,
    records: &'a [Record],
    before: i64,
) -> Run<'a> {
    Run {
        result: &latest_run_record(check, records, before).result,
    }
}

/// Whether `record` is a check whose newest run passed on the current source
/// (`hash`), with no later failed run of the same command, by any check, to
/// void it.
pub(super) fn verification_fresh(
    record: &Record,
    workspace: &Workspace,
    hash: Option<&str>,
    records: &[Record],
) -> bool {
    if !matches!(record.request, Request::Verify { .. }) {
        return false;
    }
    let newest = latest_run_record(record, records, i64::MAX);
    let run = Run {
        result: &newest.result,
    };
    let voided = records
        .iter()
        .filter(|r| r.seq > newest.seq)
        .filter_map(|r| Run::of(&r.request, &r.result))
        .any(|later| later.command() == run.command() && !later.passed());
    !voided && run.passes_on(workspace, hash)
}

/// The check the verify record `id` names, with its newest run, which must have
/// passed on the current source (`hash`). An error says which of the ways it
/// falls short of that applies, and what the `operation` that takes it needs.
pub(super) fn current_check<'a>(
    records: &'a [Record],
    session: &str,
    id: &str,
    operation: &str,
    workspace: &Workspace,
    hash: &str,
) -> Result<(RecordedCheck<'a>, Run<'a>)> {
    let check = recorded_check(records, session, id, operation)?;
    let run = latest_run(check.record, records);
    ensure!(
        run.passed(),
        "{operation} check {id:?} did not pass its latest run; fix the failure and record a passing verify first"
    );
    ensure!(
        verification_fresh(check.record, workspace, Some(hash), records),
        "{operation} check {id:?} is stale (workspace changed or a later run of the same command failed); run research recheck with verification_id {id:?} first"
    );
    Ok((check, run))
}

pub(super) fn current_procedures(records: &[Record]) -> Vec<&Record> {
    let mut seen = HashSet::new();
    records
        .iter()
        .filter(|r| match &r.request {
            Request::Learn { key, .. } | Request::Retire { key, .. } => seen.insert(key.clone()),
            _ => false,
        })
        .collect()
}
pub(super) fn procedure_fresh(
    record: &Record,
    records: &[Record],
    workspace: &Workspace,
    hash: Option<&str>,
) -> bool {
    let Request::Learn {
        verification_ids, ..
    } = &record.request
    else {
        return false;
    };
    verification_ids.iter().all(|id| {
        lookup_check(records, &record.session, id)
            .is_ok_and(|r| verification_fresh(r, workspace, hash, records))
    })
}
