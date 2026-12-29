//! Multi-model code review panel: compares structured [`AcceptedReport`]s
//! from two or more independent models reviewing the same change, surfaces
//! high-confidence consensus findings alongside unique catches, and builds a
//! side-by-side checklist coverage matrix.

use super::{
    Brief,
    report::{AcceptedFinding, AcceptedReport, Check, Severity, Status},
};
use builder_core::text::clip;
use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

/// How one reviewer's run finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelOutcome {
    Accepted(AcceptedReport),
    /// Stopped or interrupted before an accepted `review_report`.
    Incomplete(String),
    /// Provider, configuration, or runtime error.
    Failed(String),
}

/// One reviewer's result inside a multi-model review panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelEntry {
    /// Short display name for tables and badges (e.g. `muse-glimmer-1.5-30b`,
    /// or `profile/model` when the panel spans multiple profiles).
    pub label: String,
    pub profile: String,
    pub model: String,
    pub elapsed: Duration,
    pub outcome: PanelOutcome,
}

impl PanelEntry {
    pub fn report(&self) -> Option<&AcceptedReport> {
        match &self.outcome {
            PanelOutcome::Accepted(report) => Some(report),
            _ => None,
        }
    }

    pub fn counts(&self) -> ReviewerCounts {
        let Some(report) = self.report() else {
            return ReviewerCounts::default();
        };
        let mut counts = ReviewerCounts {
            checklist_total: report.items.len(),
            ..ReviewerCounts::default()
        };
        for item in &report.items {
            if matches!(item.status, Some(Status::Checked | Status::NotApplicable)) {
                counts.checklist_settled += 1;
            }
        }
        for finding in &report.findings {
            match finding.severity {
                Severity::Blocker => counts.blockers += 1,
                Severity::Major => counts.majors += 1,
                Severity::Minor => counts.minors += 1,
                Severity::Nit => counts.nits += 1,
            }
            if matches!(finding.check, Check::Supported(_)) {
                counts.confirmed += 1;
            }
        }
        counts.total_findings = report.findings.len();
        counts
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReviewerCounts {
    pub blockers: usize,
    pub majors: usize,
    pub minors: usize,
    pub nits: usize,
    pub total_findings: usize,
    pub confirmed: usize,
    pub checklist_settled: usize,
    pub checklist_total: usize,
}

/// One finding attached to the index of the reviewer that reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerFinding {
    pub reviewer_index: usize,
    pub reviewer_label: String,
    pub finding: AcceptedFinding,
}

/// Two or more distinct reviewers flagging the same underlying issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsensusGroup {
    pub highest_severity: Severity,
    pub location: String,
    pub members: Vec<ReviewerFinding>,
}

/// One checklist item's status across every reviewer in the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistRow {
    pub id: String,
    pub text: String,
    pub statuses: Vec<Option<Status>>,
}

/// Full side-by-side comparison across all reviewers in a panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelAnalysis {
    pub consensus: Vec<ConsensusGroup>,
    pub unique: Vec<ReviewerFinding>,
    pub checklist: Vec<ChecklistRow>,
}

/// Compare findings and checklist statuses across `entries`.
pub fn analyze(brief: &Brief, entries: &[PanelEntry]) -> PanelAnalysis {
    let mut flat: Vec<(usize, &AcceptedFinding, ParsedLocation, HashSet<String>)> = Vec::new();
    for (reviewer_index, entry) in entries.iter().enumerate() {
        if let Some(report) = entry.report() {
            for finding in &report.findings {
                let loc = finding_location(finding);
                let tokens = significant_tokens(&format!("{} {}", finding.title, finding.claim));
                flat.push((reviewer_index, finding, loc, tokens));
            }
        }
    }

    // Greedily cluster findings from *distinct* reviewers that refer to the
    // same location or strongly overlapping issue. A reviewer never merges
    // with two of its own findings.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut group_reviewers: Vec<HashSet<usize>> = Vec::new();

    for idx in 0..flat.len() {
        let (rev_i, _, ref loc_i, ref tok_i) = flat[idx];
        let mut best_group: Option<(usize, usize)> = None;
        for (g_idx, members) in groups.iter().enumerate() {
            if group_reviewers[g_idx].contains(&rev_i) {
                continue;
            }
            let best_score = members
                .iter()
                .filter_map(|&m| {
                    let (_, _, ref loc_m, ref tok_m) = flat[m];
                    match_score(loc_i, tok_i, loc_m, tok_m)
                })
                .max();
            if let Some(score) = best_score
                && best_group.is_none_or(|(_, best)| score > best)
            {
                best_group = Some((g_idx, score));
            }
        }
        if let Some((g_idx, _)) = best_group {
            groups[g_idx].push(idx);
            group_reviewers[g_idx].insert(rev_i);
        } else {
            let mut revs = HashSet::new();
            revs.insert(rev_i);
            groups.push(vec![idx]);
            group_reviewers.push(revs);
        }
    }

    let mut consensus = Vec::new();
    let mut unique = Vec::new();

    for member_indices in groups {
        let mut members: Vec<ReviewerFinding> = member_indices
            .into_iter()
            .map(|idx| {
                let (reviewer_index, finding, _, _) = &flat[idx];
                ReviewerFinding {
                    reviewer_index: *reviewer_index,
                    reviewer_label: entries[*reviewer_index].label.clone(),
                    finding: (*finding).clone(),
                }
            })
            .collect();
        if members.len() >= 2 {
            members.sort_by_key(|m| (m.finding.severity, m.reviewer_index));
            let highest_severity = members
                .iter()
                .map(|m| m.finding.severity)
                .min()
                .unwrap_or(Severity::Nit);
            let location = members
                .iter()
                .map(|m| m.finding.location.trim())
                .find(|loc| !loc.is_empty())
                .unwrap_or("")
                .to_owned();
            consensus.push(ConsensusGroup {
                highest_severity,
                location,
                members,
            });
        } else if let Some(single) = members.into_iter().next() {
            unique.push(single);
        }
    }

    consensus.sort_by(|a, b| {
        a.highest_severity
            .cmp(&b.highest_severity)
            .then_with(|| b.members.len().cmp(&a.members.len()))
            .then_with(|| a.location.cmp(&b.location))
    });
    unique.sort_by(|a, b| {
        a.finding
            .severity
            .cmp(&b.finding.severity)
            .then_with(|| a.reviewer_index.cmp(&b.reviewer_index))
    });

    let checklist = brief
        .items
        .iter()
        .map(|item| {
            let statuses = entries
                .iter()
                .map(|entry| {
                    entry.report().and_then(|report| {
                        report
                            .items
                            .iter()
                            .find(|settled| settled.id.eq_ignore_ascii_case(&item.id))
                            .and_then(|settled| settled.status)
                    })
                })
                .collect();
            ChecklistRow {
                id: item.id.clone(),
                text: item.text.clone(),
                statuses,
            }
        })
        .collect();

    PanelAnalysis {
        consensus,
        unique,
        checklist,
    }
}

/// Format a clean Markdown review report (used both for plain output and for
/// saving the synthesis into the parent session journal so the user can
/// immediately follow up in chat). For a single isolated reviewer, omits the
/// multi-model consensus/unique split and renders a focused single-reviewer
/// summary.
pub fn render_markdown(brief: &Brief, entries: &[PanelEntry]) -> String {
    if let [single] = entries {
        return render_single_markdown(brief, single);
    }
    let analysis = analyze(brief, entries);
    let mut out = format!(
        "# Multi-model code review: {}\n\nPanel ({} reviewers): {}\n\n",
        brief.label,
        entries.len(),
        entries
            .iter()
            .map(|e| e.label.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    // 1. Scoreboard table
    out.push_str("## Side-by-side scoreboard\n\n");
    out.push_str(
        "| Reviewer | Status | Blocker | Major | Minor | Nit | Confirmed | Checklist | Time |\n",
    );
    out.push_str("| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for entry in entries {
        let c = entry.counts();
        let status = match &entry.outcome {
            PanelOutcome::Accepted(_) => "accepted",
            PanelOutcome::Incomplete(_) => "incomplete",
            PanelOutcome::Failed(_) => "failed",
        };
        let confirmed = if entry.report().is_some() {
            format!("{}/{}", c.confirmed, c.total_findings)
        } else {
            "-".to_owned()
        };
        let checklist = if entry.report().is_some() {
            format!("{}/{}", c.checklist_settled, c.checklist_total)
        } else {
            "-".to_owned()
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            escape_cell(&entry.label),
            status,
            c.blockers,
            c.majors,
            c.minors,
            c.nits,
            confirmed,
            checklist,
            format_duration(entry.elapsed),
        ));
    }

    // 2. Consensus findings (2+ models)
    out.push_str(&format!(
        "\n## Consensus findings ({} flagged by 2+ reviewers)\n\n",
        analysis.consensus.len()
    ));
    if analysis.consensus.is_empty() {
        out.push_str("- None — no overlapping findings across multiple reviewers.\n");
    } else {
        for (idx, group) in analysis.consensus.iter().enumerate() {
            let loc = if group.location.is_empty() {
                String::new()
            } else {
                format!(" ({})", group.location)
            };
            out.push_str(&format!(
                "{}. **[{}/{} agree · highest: {}]**{}\n",
                idx + 1,
                group.members.len(),
                entries.len(),
                group.highest_severity.label(),
                loc,
            ));
            for member in &group.members {
                let member_loc = if !member.finding.location.is_empty()
                    && member.finding.location != group.location
                {
                    format!(" ({})", member.finding.location)
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "   - **{}** `[{}]` **{}**{}: {} *(evidence: {})*\n",
                    member.reviewer_label,
                    member.finding.severity.label(),
                    member.finding.title,
                    member_loc,
                    member.finding.claim,
                    check_tag(&member.finding.check),
                ));
            }
        }
    }

    // 3. Unique findings (1 model)
    out.push_str(&format!(
        "\n## Unique findings ({} flagged by 1 reviewer)\n\n",
        analysis.unique.len()
    ));
    if analysis.unique.is_empty() {
        out.push_str("- None.\n");
    } else {
        // Numbered on from the shared findings, so a number names one finding.
        for (idx, item) in analysis.unique.iter().enumerate() {
            let loc = if item.finding.location.is_empty() {
                String::new()
            } else {
                format!(" ({})", item.finding.location)
            };
            out.push_str(&format!(
                "{}. **{}** `[{}]` **{}**{}\n   {}\n   *Evidence: {} ({})*\n",
                analysis.consensus.len() + idx + 1,
                item.reviewer_label,
                item.finding.severity.label(),
                item.finding.title,
                loc,
                item.finding.claim,
                item.finding.evidence_call_ids.join(", "),
                check_tag(&item.finding.check),
            ));
        }
    }

    // 4. Checklist side-by-side matrix
    if !analysis.checklist.is_empty() {
        out.push_str("\n## Checklist coverage (side-by-side)\n\n");
        out.push_str("| Item |");
        for entry in entries {
            out.push_str(&format!(" {} |", escape_cell(&entry.label)));
        }
        out.push_str(" Requirement |\n| :--- |");
        for _ in entries {
            out.push_str(" :---: |");
        }
        out.push_str(" :--- |\n");
        for row in &analysis.checklist {
            out.push_str(&format!("| {} |", row.id));
            for status in &row.statuses {
                let cell = match status {
                    Some(Status::Checked) => "✓",
                    Some(Status::NotApplicable) => "–",
                    Some(Status::NotChecked) => "✗",
                    None => "?",
                };
                out.push_str(&format!(" {cell} |"));
            }
            let (short_text, cut) = clip(&row.text, 72);
            out.push_str(&format!(
                " {}{} |\n",
                escape_cell(short_text),
                if cut { "…" } else { "" }
            ));
        }
    }

    // 5. Reviewer verdicts
    out.push_str("\n## Reviewer verdicts\n\n");
    for entry in entries {
        match &entry.outcome {
            PanelOutcome::Accepted(report) => {
                out.push_str(&format!("- **{}**: {}\n", entry.label, report.summary));
                if !report.problems.is_empty() {
                    out.push_str(&format!("  - *Notes:* {}\n", report.problems.join("; ")));
                }
            }
            PanelOutcome::Incomplete(reason) => {
                out.push_str(&format!("- **{}** *(incomplete)*: {reason}\n", entry.label));
            }
            PanelOutcome::Failed(reason) => {
                out.push_str(&format!("- **{}** *(failed)*: {reason}\n", entry.label));
            }
        }
    }

    out
}

fn render_single_markdown(brief: &Brief, entry: &PanelEntry) -> String {
    let mut out = format!(
        "# Code review: {}\n\nReviewer: {} ({})\n\n",
        brief.label,
        entry.label,
        format_duration(entry.elapsed),
    );
    match &entry.outcome {
        PanelOutcome::Accepted(report) => {
            out.push_str(&format!("## Verdict\n\n{}\n", report.summary));
            if !report.problems.is_empty() {
                out.push_str(&format!("\n*Notes:* {}\n", report.problems.join("; ")));
            }
            out.push_str(&format!("\n## Findings ({})\n\n", report.findings.len()));
            if report.findings.is_empty() {
                out.push_str("- None.\n");
            } else {
                for (idx, finding) in report.findings.iter().enumerate() {
                    let loc = if finding.location.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", finding.location)
                    };
                    out.push_str(&format!(
                        "{}. `[{}]` **{}**{}\n   {}\n   *Evidence: {} ({})*\n",
                        idx + 1,
                        finding.severity.label(),
                        finding.title,
                        loc,
                        finding.claim,
                        finding.evidence_call_ids.join(", "),
                        check_tag(&finding.check),
                    ));
                }
            }
            if !brief.items.is_empty() {
                out.push_str(
                    "\n## Checklist\n\n| Item | Status | Requirement |\n| :--- | :---: | :--- |\n",
                );
                for item in &brief.items {
                    let status = report
                        .items
                        .iter()
                        .find(|settled| settled.id.eq_ignore_ascii_case(&item.id))
                        .and_then(|settled| settled.status);
                    let cell = match status {
                        Some(Status::Checked) => "✓",
                        Some(Status::NotApplicable) => "–",
                        Some(Status::NotChecked) => "✗",
                        None => "?",
                    };
                    let (short_text, cut) = clip(&item.text, 72);
                    out.push_str(&format!(
                        "| {} | {} | {}{} |\n",
                        item.id,
                        cell,
                        escape_cell(short_text),
                        if cut { "…" } else { "" }
                    ));
                }
            }
        }
        PanelOutcome::Incomplete(reason) => {
            out.push_str(&format!("## Incomplete\n\n{reason}\n"));
        }
        PanelOutcome::Failed(reason) => {
            out.push_str(&format!("## Failed\n\n{reason}\n"));
        }
    }
    out
}

pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let mins = (secs / 60.0).floor() as u64;
        let rem = secs - (mins as f64) * 60.0;
        format!("{mins}m {rem:.0}s")
    }
}

pub fn check_tag(check: &Check) -> &'static str {
    match check {
        Check::Supported(_) => "confirmed",
        Check::Unsupported(_) => "UNCONFIRMED",
        Check::NotRun(_) => "not checked",
    }
}

fn escape_cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\n', '\r'], " ")
}

#[derive(Debug, Default)]
struct ParsedLocation {
    path: Option<String>,
    line: Option<usize>,
}

fn parse_location(raw: &str) -> ParsedLocation {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '(' | ')'));
    if trimmed.is_empty() {
        return ParsedLocation::default();
    }
    // Strip leading ./ if present and split off trailing :line or :line-line or #L123.
    let cleaned = trimmed.strip_prefix("./").unwrap_or(trimmed);
    let (path_part, line_part) = if let Some((p, rest)) = cleaned.split_once("#L") {
        (p, Some(rest))
    } else if let Some((p, rest)) = cleaned.split_once(':') {
        (p, Some(rest))
    } else {
        (cleaned, None)
    };
    let path = path_part.trim().to_ascii_lowercase();
    let line = line_part.and_then(|rest| {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<usize>().ok()
    });
    let path = (!path.is_empty() && (path.contains('/') || path.contains('.'))).then_some(path);
    ParsedLocation { path, line }
}

/// Where a finding is: its location, or else the first `path:line` its claim
/// names, which is where a reviewer that leaves the location out puts it.
fn finding_location(finding: &AcceptedFinding) -> ParsedLocation {
    let stated = parse_location(&finding.location);
    if stated.path.is_some() {
        return stated;
    }
    finding
        .claim
        .split(|c: char| c.is_whitespace() || matches!(c, '`' | '(' | ')' | ',' | ';' | '\'' | '"'))
        .map(parse_location)
        .find(|named| named.path.is_some() && named.line.is_some())
        .unwrap_or(stated)
}

fn significant_tokens(text: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "when", "does", "not", "into", "only",
        "will", "should", "must", "can", "may", "are", "was", "were", "has", "have", "had", "its",
        "their", "there", "here", "then", "than", "but", "all", "any", "each", "used", "uses",
        "using", "line", "file", "code", "function", "method", "value", "error", "check", "return",
        "returns", "instead", "without", "before", "after", "could", "would",
    ];
    let stop: BTreeSet<&str> = STOP.iter().copied().collect();
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(|w| w.to_ascii_lowercase())
        .filter(|w| w.len() >= 3 && !stop.contains(w.as_str()))
        .map(|w| stem(&w).to_owned())
        .collect()
}

/// `word` without its ending, so that "skips" and "skipped" count as one word.
fn stem(word: &str) -> &str {
    ["ing", "ed", "es", "s"]
        .iter()
        .filter(|ending| **ending != "s" || !word.ends_with("ss"))
        .filter_map(|ending| word.strip_suffix(ending))
        .find(|root| root.len() >= 4)
        .unwrap_or(word)
}

/// How far apart two reviewers may place one issue.
const NEARBY_LINES: usize = 15;

/// Returns a positive match score when two findings from different reviewers
/// refer to the same underlying issue, or `None` when they are distinct. Being
/// near each other is never enough: two problems in one function are still two
/// problems, and calling them agreement would lend both a weight that neither
/// has. When in doubt they stay separate, where the user sees both.
fn match_score(
    a_loc: &ParsedLocation,
    a_tok: &HashSet<String>,
    b_loc: &ParsedLocation,
    b_tok: &HashSet<String>,
) -> Option<usize> {
    let same_file = match (&a_loc.path, &b_loc.path) {
        (Some(a), Some(b)) if paths_match(a, b) => true,
        (Some(_), Some(_)) => return None,
        _ => false,
    };
    // Every finding in a file may name it, so its name says nothing.
    let file = a_loc.path.as_deref().filter(|_| same_file).unwrap_or("");
    let file_words = significant_tokens(file);
    let counted = |tokens: &HashSet<String>| tokens.difference(&file_words).count();
    let shared = a_tok
        .intersection(b_tok)
        .filter(|word| !file_words.contains(*word))
        .count();
    let distance = match (a_loc.line, b_loc.line) {
        (Some(a), Some(b)) if same_file => Some(a.abs_diff(b)),
        _ => None,
    };
    if let Some(distance) = distance.filter(|distance| *distance <= NEARBY_LINES) {
        return (shared >= 2).then_some(100 + shared * 10 - distance);
    }
    // Apart, or without a line or file to compare: the wording must carry it.
    let smaller = counted(a_tok).min(counted(b_tok));
    let base = if same_file { 40 } else { 20 };
    (shared >= 3 && shared * 2 >= smaller).then_some(base + shared * 10)
}

fn paths_match(a: &str, b: &str) -> bool {
    a == b || a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{Item, Source, report::AcceptedItem};

    fn brief() -> Brief {
        Brief {
            label: "pull request #75".into(),
            items: vec![
                Item {
                    id: "B1".into(),
                    text: "Check error paths".into(),
                    source: Source::Builtin,
                },
                Item {
                    id: "P1".into(),
                    text: "Preserve auth checks".into(),
                    source: Source::Project,
                },
            ],
        }
    }

    #[test]
    fn a_claim_that_names_its_place_matches_without_a_location() {
        let claim = "`helper_results` (python.rs:557) has only test callers, so production never reaches it.";
        let other = "helper_results is documented as the verdict path (python.rs:557-565) yet nothing in production calls it; every caller sits in unit tests and finish_run goes elsewhere.";
        let one = finding(
            Severity::Major,
            "helper_results is not called in production",
            claim,
            "",
        );
        let two = finding(
            Severity::Minor,
            "helper_results has no production caller",
            other,
            "",
        );
        let entries = [("one", one), ("two", two)].map(|(label, finding)| {
            let report = report("s", vec![finding], Status::Checked, Status::Checked);
            entry(label, PanelOutcome::Accepted(report), 1)
        });
        let analysis = analyze(&brief(), &entries);
        assert_eq!(analysis.consensus.len(), 1);
        assert!(analysis.unique.is_empty());
    }

    fn finding(severity: Severity, title: &str, claim: &str, location: &str) -> AcceptedFinding {
        AcceptedFinding {
            title: title.into(),
            severity,
            claim: claim.into(),
            location: location.into(),
            evidence_call_ids: vec!["call_1".into()],
            check: Check::Supported("confirmed in diff".into()),
        }
    }

    fn report(
        summary: &str,
        findings: Vec<AcceptedFinding>,
        b1: Status,
        p1: Status,
    ) -> AcceptedReport {
        AcceptedReport {
            label: "pull request #75".into(),
            summary: summary.into(),
            items: vec![
                AcceptedItem {
                    id: "B1".into(),
                    text: "Check error paths".into(),
                    status: Some(b1),
                    evidence_call_ids: vec!["call_1".into()],
                    note: String::new(),
                },
                AcceptedItem {
                    id: "P1".into(),
                    text: "Preserve auth checks".into(),
                    status: Some(p1),
                    evidence_call_ids: vec!["call_2".into()],
                    note: String::new(),
                },
            ],
            findings,
            problems: Vec::new(),
            rendered: String::new(),
        }
    }

    fn entry(label: &str, outcome: PanelOutcome, secs: u64) -> PanelEntry {
        PanelEntry {
            label: label.into(),
            profile: "workstation".into(),
            model: label.into(),
            elapsed: Duration::from_secs(secs),
            outcome,
        }
    }

    #[test]
    fn groups_three_model_consensus_by_location_and_keeps_unique_findings_separate() {
        let brief = brief();
        let entries = vec![
            entry(
                "muse-glimmer-1.5-30b",
                PanelOutcome::Accepted(report(
                    "One auth bypass.",
                    vec![finding(
                        Severity::Major,
                        "Missing token verification on switch",
                        "do_POST skips token check when header absent",
                        "src/switcher.py:345",
                    )],
                    Status::Checked,
                    Status::Checked,
                )),
                32,
            ),
            entry(
                "qwen3.8-27b-ud-q4_k_xl",
                PanelOutcome::Accepted(report(
                    "Auth bypass plus panic on empty slice.",
                    vec![
                        finding(
                            Severity::Blocker,
                            "Unauthenticated POST /switch bypass",
                            "Token check bypassed in switcher.py",
                            "./src/switcher.py:349-355",
                        ),
                        finding(
                            Severity::Minor,
                            "Unchecked slice index",
                            "indexes items[0] without checking len",
                            "src/render.rs:88",
                        ),
                    ],
                    Status::Checked,
                    Status::NotChecked,
                )),
                54,
            ),
            entry(
                "nemochonk-ultra",
                PanelOutcome::Accepted(report(
                    "Confirmed auth bypass on switcher endpoint.",
                    vec![finding(
                        Severity::Blocker,
                        "Switcher POST lacks auth guard",
                        "Request handler allows empty token",
                        "src/switcher.py:350",
                    )],
                    Status::Checked,
                    Status::Checked,
                )),
                47,
            ),
        ];

        let analysis = analyze(&brief, &entries);
        assert_eq!(analysis.consensus.len(), 1);
        assert_eq!(analysis.consensus[0].members.len(), 3);
        assert_eq!(analysis.consensus[0].highest_severity, Severity::Blocker);
        assert_eq!(analysis.unique.len(), 1);
        assert_eq!(analysis.unique[0].reviewer_label, "qwen3.8-27b-ud-q4_k_xl");
        assert_eq!(analysis.checklist.len(), 2);
        assert_eq!(
            analysis.checklist[1].statuses,
            vec![
                Some(Status::Checked),
                Some(Status::NotChecked),
                Some(Status::Checked)
            ]
        );

        let md = render_markdown(&brief, &entries);
        assert!(md.contains("[3/3 agree · highest: Blocker]"));
        assert!(md.contains("muse-glimmer-1.5-30b"));
        assert!(md.contains("qwen3.8-27b-ud-q4_k_xl"));
        assert!(md.contains("nemochonk-ultra"));
        assert!(md.contains("| P1 | ✓ | ✗ | ✓ |"));
    }

    /// How many findings two reviewers agree on when each reports one.
    fn agreed(a: (&str, &str, &str), b: (&str, &str, &str)) -> usize {
        let one = |label: &str, (title, claim, location): (&str, &str, &str)| {
            entry(
                label,
                PanelOutcome::Accepted(report(
                    "One issue.",
                    vec![finding(Severity::Major, title, claim, location)],
                    Status::Checked,
                    Status::Checked,
                )),
                10,
            )
        };
        let analysis = analyze(&brief(), &[one("one", a), one("two", b)]);
        assert_eq!(analysis.consensus.len() * 2 + analysis.unique.len(), 2);
        analysis.consensus.len()
    }

    #[test]
    fn two_issues_near_each_other_are_not_agreement() {
        let password = (
            "Password written to the log",
            "login() logs the raw password",
            "src/login.rs:40",
        );
        for (other, same) in [
            (
                (
                    "Typo in a comment",
                    "The comment says recieve",
                    "src/login.rs:52",
                ),
                0,
            ),
            // The file's own name is no evidence, nor is one word in common.
            (
                (
                    "Login leaks a handle",
                    "login.rs never closes the password file",
                    "src/login.rs:41",
                ),
                0,
            ),
            (
                (
                    "Logging exposes passwords",
                    "Plain password ends up in the logs",
                    "src/login.rs:44",
                ),
                1,
            ),
            // Another file, however alike the wording.
            (
                (
                    "Password written to the log",
                    "login() logs the raw password",
                    "src/signup.rs:40",
                ),
                0,
            ),
            // Far apart, or no line at all: the same words settle it.
            (
                (
                    "Raw password written to log",
                    "The log has the raw password",
                    "src/login.rs:240",
                ),
                1,
            ),
            (
                (
                    "Raw password written to log",
                    "The log has the raw password",
                    "",
                ),
                1,
            ),
        ] {
            assert_eq!(agreed(password, other), same, "{other:?}");
            assert_eq!(agreed(other, password), same, "{other:?}");
        }
    }

    #[test]
    fn never_merges_two_findings_from_the_same_reviewer() {
        let brief = brief();
        let entries = vec![entry(
            "glimmer",
            PanelOutcome::Accepted(report(
                "Two distinct issues near each other.",
                vec![
                    finding(
                        Severity::Major,
                        "First bug",
                        "null check missing",
                        "src/a.rs:10",
                    ),
                    finding(Severity::Minor, "Second bug", "off by one", "src/a.rs:12"),
                ],
                Status::Checked,
                Status::Checked,
            )),
            15,
        )];
        let analysis = analyze(&brief, &entries);
        assert!(analysis.consensus.is_empty());
        assert_eq!(analysis.unique.len(), 2);
    }

    #[test]
    fn renders_gracefully_when_one_reviewer_fails_or_is_incomplete() {
        let brief = brief();
        let entries = vec![
            entry(
                "glimmer",
                PanelOutcome::Accepted(report(
                    "Looks good.",
                    vec![],
                    Status::Checked,
                    Status::Checked,
                )),
                20,
            ),
            entry(
                "nemochonk-ultra",
                PanelOutcome::Failed("server returned 503".into()),
                5,
            ),
            entry(
                "qwen3.8-27b",
                PanelOutcome::Incomplete("interrupted by user".into()),
                11,
            ),
        ];
        let md = render_markdown(&brief, &entries);
        assert!(md.contains("| glimmer | accepted |"));
        assert!(md.contains("| nemochonk-ultra | failed |"));
        assert!(md.contains("| qwen3.8-27b | incomplete |"));
        assert!(md.contains("server returned 503"));
        assert!(md.contains("interrupted by user"));
    }

    #[test]
    fn single_reviewer_markdown_omits_consensus_section() {
        let brief = brief();
        let entries = vec![entry(
            "qwen3.8-27b",
            PanelOutcome::Accepted(report(
                "One bug found.",
                vec![finding(
                    Severity::Major,
                    "Missing check",
                    "value is unchecked",
                    "src/lib.rs:42",
                )],
                Status::Checked,
                Status::NotApplicable,
            )),
            18,
        )];
        let md = render_markdown(&brief, &entries);
        assert!(md.contains("# Code review: pull request #75"));
        assert!(md.contains("Reviewer: qwen3.8-27b"));
        assert!(md.contains("## Findings (1)"));
        assert!(md.contains("Missing check"));
        assert!(!md.contains("Consensus findings"));
        assert!(!md.contains("Unique findings"));
    }
}
