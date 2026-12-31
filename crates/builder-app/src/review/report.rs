//! The `review_report` a review must end with, and how Builder rules on it.
//!
//! The report settles every checklist item and states its findings, each
//! citing the calls that show it. The runtime checks the shape and that every
//! cited call is one this review made; then a fresh call reads each finding
//! beside only the output it cites and says whether that output shows it. A
//! report with problems is sent back with each one named, at most
//! [`CORRECTIONS`] times; after that it is accepted as it stands, with what
//! was never settled marked so.

use super::Brief;
use crate::structured::{self, Answer, Problem};
use anyhow::{Result, bail};
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role},
};
use builder_core::text::clip;
use builder_provider::Provider;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

/// The tool a review ends with.
pub const TOOL: &str = builder_tools::REVIEW_TOOL;

/// Reports sent back before one is accepted as it stands.
pub const CORRECTIONS: usize = 2;

/// Output of one cited call the second check reads, at most.
const EVIDENCE_BYTES: usize = 6000;

/// Room for the second check's answer, in tokens.
const SUPPORT_OUTPUT: usize = 512;

/// One tool call this review made.
#[derive(Debug, Clone)]
pub struct Evidence {
    pub id: String,
    pub tool: String,
    pub arguments: String,
    pub result: String,
    pub outcome: ToolOutcome,
}

impl Evidence {
    /// One line for the evidence list the model is shown.
    pub fn line(&self) -> String {
        let arguments = self.arguments.replace(['\n', '\r'], " ");
        let (arguments, cut) = clip(&arguments, 140);
        let status = match self.outcome {
            ToolOutcome::Failed => " (failed)",
            ToolOutcome::Denied => " (denied)",
            _ => "",
        };
        format!(
            "{} · {} {arguments}{}{status}",
            self.id,
            self.tool,
            if cut { "…" } else { "" }
        )
    }

    /// Whether a finding may rest on this call: it ran. A search that found
    /// nothing, or a command that exited nonzero, still shows something.
    fn citable(&self) -> bool {
        self.tool != TOOL
            && matches!(
                self.outcome,
                ToolOutcome::Succeeded | ToolOutcome::Changed | ToolOutcome::Failed
            )
    }
}

/// Every call made since the review's request, oldest first.
pub fn evidence(history: &[Message], outcomes: &HashMap<String, ToolOutcome>) -> Vec<Evidence> {
    let Some(start) = super::start(history) else {
        return Vec::new();
    };
    let results: HashMap<&str, &str> = history[start..]
        .iter()
        .filter_map(|message| {
            Some((
                message.tool_call_id.as_deref()?,
                message.content.as_deref().unwrap_or_default(),
            ))
        })
        .collect();
    history[start..]
        .iter()
        .flat_map(|message| &message.tool_calls)
        .filter_map(|call| {
            Some(Evidence {
                id: call.id.clone(),
                tool: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
                result: (*results.get(call.id.as_str())?).to_owned(),
                outcome: outcomes.get(&call.id).copied().unwrap_or_default(),
            })
        })
        .collect()
}

fn standing_from_evidence(calls: &[Evidence]) -> (usize, bool) {
    let mut rejected = 0;
    let mut accepted = false;
    for call in calls.iter().filter(|call| call.tool == TOOL) {
        if call.outcome == ToolOutcome::Failed {
            rejected += 1;
        } else if call.outcome == ToolOutcome::Succeeded {
            accepted = true;
        }
    }
    (rejected, accepted)
}

/// Reports this review sent back so far, and whether one was accepted.
pub fn standing(history: &[Message], outcomes: &HashMap<String, ToolOutcome>) -> (usize, bool) {
    let calls = evidence(history, outcomes);
    standing_from_evidence(&calls)
}

/// The review's standing for the request: the checklist ids, the calls it
/// may cite, and whether its report is in.
pub fn packet(
    brief: &Brief,
    history: &[Message],
    outcomes: &HashMap<String, ToolOutcome>,
) -> Message {
    const LISTED: usize = 60;
    let calls = evidence(history, outcomes);
    let (rejected, accepted) = standing_from_evidence(&calls);
    let ids = brief
        .items
        .iter()
        .map(|item| item.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let citable: Vec<&Evidence> = calls.iter().filter(|call| call.citable()).collect();
    let skipped = citable.len().saturating_sub(LISTED);
    let mut lines = citable[skipped..]
        .iter()
        .map(|call| format!("- {}", call.line()))
        .collect::<Vec<_>>();
    if skipped > 0 {
        lines.insert(
            0,
            format!("- ({skipped} earlier calls not listed; their ids still count)"),
        );
    }
    if lines.is_empty() {
        lines.push("- none yet: read and search before you report".into());
    }
    if accepted {
        return Message::text(
            Role::System,
            format!(
                "Code review: {}. Your review_report was accepted. Give the user the report it returned: findings first, then what was not checked.",
                brief.label
            ),
        );
    }
    // The checklist travels with every request, so a checkpoint that
    // summarizes the review's request away cannot lose it.
    let checklist = brief
        .items
        .iter()
        .map(|item| format!("{}. {}", item.id, clip(&item.text, 200).0))
        .collect::<Vec<_>>()
        .join("\n");
    Message::text(
        Role::System,
        format!(
            "Code review in progress: {}. Finish with review_report: a status for every checklist item ({ids}), and findings that each cite the ids of the calls below that show them. Sent back so far: {rejected} of {CORRECTIONS}.\nChecklist:\n{checklist}\nCalls you can cite (id · tool arguments):\n{}",
            brief.label,
            lines.join("\n")
        ),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Checked,
    NotApplicable,
    NotChecked,
}

/// Entries are read leniently: a `null` reads as empty and an extra key is
/// ignored, since local models send both, and a report sent back for them
/// would spend a correction on nothing that matters.
#[derive(Debug, Deserialize)]
struct ItemStatus {
    id: String,
    status: Status,
    #[serde(default, deserialize_with = "structured::nullable")]
    evidence_call_ids: Vec<String>,
    #[serde(default, deserialize_with = "structured::nullable")]
    note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Blocker,
    Major,
    Minor,
    Nit,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Blocker => "Blocker",
            Self::Major => "Major",
            Self::Minor => "Minor",
            Self::Nit => "Nit",
        }
    }
}

#[derive(Debug, Deserialize)]
struct Finding {
    #[serde(default, deserialize_with = "structured::nullable")]
    title: String,
    severity: Severity,
    #[serde(default, deserialize_with = "structured::nullable")]
    claim: String,
    #[serde(default, deserialize_with = "structured::nullable")]
    location: String,
    #[serde(default, deserialize_with = "structured::nullable")]
    evidence_call_ids: Vec<String>,
}

/// Ids trimmed, each kept once, in the order given.
fn distinct(ids: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    ids.retain_mut(|id| {
        *id = id.trim().to_owned();
        seen.insert(id.clone())
    });
}

/// What the second check said of one finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Supported(String),
    Unsupported(String),
    /// The check itself could not be run; the finding stands unchecked.
    NotRun(String),
}

/// One checklist item's settled status in an [`AcceptedReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedItem {
    pub id: String,
    pub text: String,
    pub status: Option<Status>,
    pub evidence_call_ids: Vec<String>,
    pub note: String,
}

/// One finding in an [`AcceptedReport`], paired with its second-check verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedFinding {
    pub title: String,
    pub severity: Severity,
    pub claim: String,
    pub location: String,
    pub evidence_call_ids: Vec<String>,
    pub check: Check,
}

/// The structured form of an accepted `review_report`, alongside its rendered
/// tool output so multi-model review panels can compare reports without
/// re-parsing prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedReport {
    pub label: String,
    pub summary: String,
    pub items: Vec<AcceptedItem>,
    pub findings: Vec<AcceptedFinding>,
    pub problems: Vec<String>,
    pub rendered: String,
}

/// The second check's answer.
#[derive(Debug, Deserialize)]
struct Support {
    supported: bool,
    #[serde(default, deserialize_with = "structured::nullable")]
    reason: String,
}

impl Answer for Support {}

/// What the second check needs beside the report.
pub struct Room<'a> {
    pub context_tokens: usize,
    pub settings: &'a builder_config::PipelineSettings,
}

/// A `review_report` call's arguments.
#[derive(Debug, Clone, Copy)]
pub struct Report<'a> {
    pub summary: &'a str,
    pub items: &'a [Value],
    pub findings: &'a [Value],
}

/// Rules on a `review_report` call. `Ok` holds the accepted report, as the
/// tool's result; `Err` names every problem, for the model to correct.
pub async fn submit<P: Provider>(
    provider: &P,
    room: Room<'_>,
    brief: &Brief,
    history: &[Message],
    outcomes: &HashMap<String, ToolOutcome>,
    report: Report<'_>,
) -> Result<String> {
    submit_detailed(provider, room, brief, history, outcomes, report)
        .await
        .map(|accepted| accepted.rendered)
}

/// Like [`submit`], returning both the structured [`AcceptedReport`] and its
/// rendered text so multi-model review panels can compare findings directly.
pub async fn submit_detailed<P: Provider>(
    provider: &P,
    room: Room<'_>,
    brief: &Brief,
    history: &[Message],
    outcomes: &HashMap<String, ToolOutcome>,
    report: Report<'_>,
) -> Result<AcceptedReport> {
    let Report {
        summary,
        items,
        findings,
    } = report;
    let calls = evidence(history, outcomes);
    let (rejected, _) = standing(history, outcomes);
    let last_chance = rejected >= CORRECTIONS;
    let by_id: HashMap<&str, &Evidence> = calls
        .iter()
        .filter(|call| call.citable())
        .map(|call| (call.id.as_str(), call))
        .collect();
    let mut problems = Vec::new();
    if summary.trim().is_empty() {
        problems.push(Problem::new(
            "summary",
            "required: the review's verdict in a sentence or two",
        ));
    }
    let statuses = read_items(brief, items, &by_id, &mut problems);
    let findings = read_findings(findings, &by_id, &mut problems);
    if !problems.is_empty() && !last_chance {
        bail!(sent_back(&problems, rejected));
    }
    let mut checks = Vec::with_capacity(findings.len());
    for (_, finding) in &findings {
        checks.push(second_check(provider, &room, finding, &by_id).await);
    }
    let unsupported: Vec<Problem> = findings
        .iter()
        .zip(&checks)
        .filter_map(|((index, _), check)| match check {
            Check::Unsupported(reason) => Some(Problem::new(
                format!("findings[{index}]"),
                format!(
                    "the cited output does not show this ({reason}). Cite the calls that show it, narrow the claim to what they show, or drop the finding"
                ),
            )),
            _ => None,
        })
        .collect();
    if !unsupported.is_empty() && !last_chance {
        bail!(sent_back(&unsupported, rejected));
    }
    let rendered = render(brief, summary, &statuses, &findings, &checks, &problems);
    let mut order: Vec<usize> = (0..findings.len()).collect();
    order.sort_by_key(|&index| findings[index].1.severity);
    let accepted_findings = order
        .into_iter()
        .map(|index| {
            let finding = &findings[index].1;
            AcceptedFinding {
                title: finding.title.trim().to_owned(),
                severity: finding.severity,
                claim: finding.claim.trim().to_owned(),
                location: finding.location.trim().to_owned(),
                evidence_call_ids: finding.evidence_call_ids.clone(),
                check: checks[index].clone(),
            }
        })
        .collect();
    let accepted_items = brief
        .items
        .iter()
        .map(|item| match statuses.get(item.id.as_str()) {
            Some(status) => AcceptedItem {
                id: item.id.clone(),
                text: item.text.clone(),
                status: Some(status.status),
                evidence_call_ids: status.evidence_call_ids.clone(),
                note: status.note.trim().to_owned(),
            },
            None => AcceptedItem {
                id: item.id.clone(),
                text: item.text.clone(),
                status: None,
                evidence_call_ids: Vec::new(),
                note: String::new(),
            },
        })
        .collect();
    let problem_notes = problems.iter().map(ToString::to_string).collect();
    Ok(AcceptedReport {
        label: brief.label.clone(),
        summary: summary.trim().to_owned(),
        items: accepted_items,
        findings: accepted_findings,
        problems: problem_notes,
        rendered,
    })
}

fn sent_back(problems: &[Problem], rejected: usize) -> String {
    let left = CORRECTIONS - rejected;
    let mut text = format!(
        "review_report sent back ({left} more {} before it is accepted as it stands). Fix each problem and call review_report again with the whole report:",
        if left == 1 { "time" } else { "times" }
    );
    for problem in problems {
        text.push_str(&format!("\n- {problem}"));
    }
    text
}

/// The items' statuses by id. A malformed or unknown entry, a missing item,
/// a `checked` without evidence or a note missing where one is due is a
/// problem.
fn read_items<'a>(
    brief: &'a Brief,
    entries: &[Value],
    evidence: &HashMap<&str, &Evidence>,
    problems: &mut Vec<Problem>,
) -> HashMap<&'a str, ItemStatus> {
    let mut statuses = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let path = format!("items[{index}]");
        let mut status = match serde_json::from_value::<ItemStatus>(entry.clone()) {
            Ok(status) => status,
            Err(error) => {
                problems.push(Problem::new(&path, format!("unreadable: {error}")));
                continue;
            }
        };
        distinct(&mut status.evidence_call_ids);
        let Some(item) = brief.item(&status.id) else {
            problems.push(Problem::new(
                format!("{path}.id"),
                format!("no checklist item {:?}", status.id),
            ));
            continue;
        };
        if statuses.contains_key(item.id.as_str()) {
            problems.push(Problem::new(
                format!("{path}.id"),
                format!("{} is listed twice", item.id),
            ));
            continue;
        }
        cited(
            &format!("{path}.evidence_call_ids"),
            &status.evidence_call_ids,
            evidence,
            problems,
        );
        match status.status {
            Status::Checked if status.evidence_call_ids.is_empty() => problems.push(Problem::new(
                format!("{path}.evidence_call_ids"),
                "checked needs the ids of the calls that checked it",
            )),
            Status::NotApplicable | Status::NotChecked if status.note.trim().is_empty() => {
                problems.push(Problem::new(format!("{path}.note"), "required: say why"))
            }
            _ => {}
        }
        statuses.insert(item.id.as_str(), status);
    }
    let missing: Vec<&str> = brief
        .items
        .iter()
        .map(|item| item.id.as_str())
        .filter(|id| !statuses.contains_key(id))
        .collect();
    if !missing.is_empty() {
        problems.push(Problem::new(
            "items",
            format!("no status for {}", missing.join(", ")),
        ));
    }
    statuses
}

/// The findings that read, with their index in the report.
fn read_findings(
    entries: &[Value],
    evidence: &HashMap<&str, &Evidence>,
    problems: &mut Vec<Problem>,
) -> Vec<(usize, Finding)> {
    let mut findings = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let path = format!("findings[{index}]");
        let mut finding = match serde_json::from_value::<Finding>(entry.clone()) {
            Ok(finding) => finding,
            Err(error) => {
                problems.push(Problem::new(&path, format!("unreadable: {error}")));
                continue;
            }
        };
        distinct(&mut finding.evidence_call_ids);
        let before = problems.len();
        for (field, text) in [("title", &finding.title), ("claim", &finding.claim)] {
            if text.trim().is_empty() {
                problems.push(Problem::new(format!("{path}.{field}"), "required"));
            }
        }
        if finding.evidence_call_ids.is_empty() {
            problems.push(Problem::new(
                format!("{path}.evidence_call_ids"),
                "a finding needs the ids of the calls that show it",
            ));
        }
        cited(
            &format!("{path}.evidence_call_ids"),
            &finding.evidence_call_ids,
            evidence,
            problems,
        );
        if problems.len() == before {
            findings.push((index, finding));
        }
    }
    findings
}

/// Problems with the ids at `path`: any id not from a call this review made.
fn cited(
    path: &str,
    ids: &[String],
    evidence: &HashMap<&str, &Evidence>,
    problems: &mut Vec<Problem>,
) {
    let unknown: BTreeSet<&str> = ids
        .iter()
        .map(|id| id.trim())
        .filter(|id| !evidence.contains_key(id))
        .collect();
    if !unknown.is_empty() {
        problems.push(Problem::new(
            path,
            format!(
                "not calls this review made: {}. Cite ids from the list of calls you can cite",
                unknown.into_iter().collect::<Vec<_>>().join(", ")
            ),
        ));
    }
}

/// Asks, in a fresh context, whether the output `finding` cites shows it.
async fn second_check<P: Provider>(
    provider: &P,
    room: &Room<'_>,
    finding: &Finding,
    evidence: &HashMap<&str, &Evidence>,
) -> Check {
    let cited: Vec<&Evidence> = finding
        .evidence_call_ids
        .iter()
        .filter_map(|id| evidence.get(id.trim()).copied())
        .collect();
    // Shares the window evenly; a long output is cut, never left out.
    let window = room
        .context_tokens
        .saturating_sub(SUPPORT_OUTPUT * 2 + 1024);
    let per_call = (window * 3 / cited.len().max(1)).clamp(400, EVIDENCE_BYTES);
    let mut shown = String::new();
    for call in &cited {
        let (arguments, _) = clip(&call.arguments, 600);
        let (result, cut) = clip(&call.result, per_call);
        shown.push_str(&format!(
            "\n[call {}] {} {arguments}\n{result}{}\n",
            call.id,
            call.tool,
            if cut { "\n[output cut]" } else { "" }
        ));
    }
    let messages = [
        Message::text(
            Role::System,
            "You check one code-review finding against the tool output it cites. Judge only from that output: does it show what the claim says? A claim that goes beyond the output, or rests on context the output does not include, is not supported. Reply with JSON only: {\"supported\": true or false, \"reason\": \"one or two sentences naming what in the output shows it, or what is missing\"}.",
        ),
        Message::text(
            Role::User,
            format!(
                "Finding: {}\nClaim: {}\nLocation: {}\n\nCited output:{shown}",
                finding.title,
                finding.claim,
                if finding.location.trim().is_empty() {
                    "not given"
                } else {
                    finding.location.trim()
                }
            ),
        ),
    ];
    let prompt = crate::agent::estimate_tokens(&messages);
    if prompt + SUPPORT_OUTPUT > room.context_tokens {
        return Check::NotRun("the cited output does not fit the context window".into());
    }
    let call = structured::Call {
        messages: &messages,
        output_tokens: SUPPORT_OUTPUT,
        output_ceiling: (SUPPORT_OUTPUT * structured::GROWTH).min(room.context_tokens - prompt),
        context_tokens: room.context_tokens,
    };
    let deadline = room.settings.analysis_timeout_secs * (1 + structured::CORRECTIONS as u64);
    let asked = tokio::time::timeout(
        std::time::Duration::from_secs(deadline),
        structured::ask::<Support, _>(
            provider,
            call,
            |support| match support.reason.trim() {
                "" => vec![Problem::new(
                    "reason",
                    "required: what in the output shows it, or what is missing",
                )],
                _ => Vec::new(),
            },
            &mut |_| {},
        ),
    )
    .await;
    match asked {
        Ok(Ok(answered)) if answered.answer.supported => Check::Supported(answered.answer.reason),
        Ok(Ok(answered)) => Check::Unsupported(answered.answer.reason),
        Ok(Err(error)) => Check::NotRun(format!("{error:#}")),
        Err(_) => Check::NotRun("the second check timed out".into()),
    }
}

/// The accepted report, as the tool's result and for the user.
fn render(
    brief: &Brief,
    summary: &str,
    statuses: &HashMap<&str, ItemStatus>,
    findings: &[(usize, Finding)],
    checks: &[Check],
    problems: &[Problem],
) -> String {
    let mut out = format!("Review accepted: {}\n\n{}\n", brief.label, summary.trim());
    let mut order: Vec<usize> = (0..findings.len()).collect();
    order.sort_by_key(|&index| findings[index].1.severity);
    out.push_str(&format!("\nFindings ({}):\n", findings.len()));
    if findings.is_empty() {
        out.push_str("- none\n");
    }
    for (number, index) in order.into_iter().enumerate() {
        let finding = &findings[index].1;
        let given = |reason: &str| {
            let reason = reason.trim();
            if reason.is_empty() {
                "no reason given".to_owned()
            } else {
                reason.to_owned()
            }
        };
        let check = match &checks[index] {
            Check::Supported(reason) => format!("confirmed: {}", given(reason)),
            Check::Unsupported(reason) => format!(
                "UNCONFIRMED, the cited output does not show it: {}",
                given(reason)
            ),
            Check::NotRun(why) => format!("not checked: {}", given(why)),
        };
        let location = finding.location.trim();
        out.push_str(&format!(
            "{}. [{:?}] {}{}\n   {}\n   Evidence: {}. Second check {check}\n",
            number + 1,
            finding.severity,
            finding.title.trim(),
            if location.is_empty() {
                String::new()
            } else {
                format!(" ({location})")
            },
            finding.claim.trim(),
            finding.evidence_call_ids.join(", "),
        ));
    }
    out.push_str("\nChecklist:\n");
    for item in &brief.items {
        let line = match statuses.get(item.id.as_str()) {
            Some(status) => {
                let label = match status.status {
                    Status::Checked => "checked",
                    Status::NotApplicable => "not applicable",
                    Status::NotChecked => "NOT CHECKED",
                };
                let mut line = format!("- {} {label}: {}", item.id, item.text);
                if !status.note.trim().is_empty() {
                    line.push_str(&format!(" — {}", status.note.trim()));
                }
                if !status.evidence_call_ids.is_empty() {
                    line.push_str(&format!(" [{}]", status.evidence_call_ids.join(", ")));
                }
                line
            }
            None => format!("- {} NOT CHECKED (no status given): {}", item.id, item.text),
        };
        out.push_str(&line);
        out.push('\n');
    }
    if !problems.is_empty() {
        out.push_str(&format!(
            "\nAccepted after {CORRECTIONS} corrections with these problems left:\n"
        ));
        for problem in problems {
            out.push_str(&format!("- {problem}\n"));
        }
    }
    out
}
