//! Terminal rendering of `/review` results: one reviewer's report, or several
//! compared.

use builder::terminal::ui::{self, stream::cells, theme};
use builder_app::review::{
    Brief,
    panel::{self, PanelEntry, PanelOutcome, ReviewerFinding},
    report::{AcceptedFinding, Check, Severity, Status},
};

pub(super) fn print_styled_comparison(brief: &Brief, entries: &[PanelEntry]) {
    tui_println!("\n{}\n", comparison(brief, entries).join("\n"));
}

/// The report as lines that fit the terminal. Findings are numbered through
/// both lists, as in the saved report, so "fix 3" means one finding.
fn comparison(brief: &Brief, entries: &[PanelEntry]) -> Vec<String> {
    let mut out = Vec::new();
    let title = if entries.len() == 1 {
        "Review"
    } else {
        "Review comparison"
    };
    out.push(format!(
        "  {} {}",
        theme::accent(title),
        theme::muted(&format!("· {}", ui::safe(&brief.label)))
    ));
    out.push(String::new());
    let names = entries
        .iter()
        .map(|entry| cells(&ui::safe(&entry.label)))
        .max()
        .unwrap_or(0)
        .min(32);
    for entry in entries {
        out.push(scoreboard_line(entry, names));
    }

    let analysis = panel::analyze(brief, entries);
    let total_reviewers = entries.iter().filter(|e| e.report().is_some()).count();
    let mut number = 0;
    if !analysis.consensus.is_empty() {
        heading(
            &mut out,
            &format!(
                "Found by more than one reviewer ({})",
                analysis.consensus.len()
            ),
        );
        for group in &analysis.consensus {
            number += 1;
            shared_finding(&mut out, number, &group.members, total_reviewers);
        }
    }
    let several = total_reviewers > 1;
    if !analysis.unique.is_empty() {
        heading(
            &mut out,
            &if several {
                format!("Found by one reviewer ({})", analysis.unique.len())
            } else {
                format!("Findings ({})", analysis.unique.len())
            },
        );
        for item in &analysis.unique {
            number += 1;
            let by = several.then_some(item.reviewer_label.as_str());
            let heat = several.then_some((1, total_reviewers));
            finding(&mut out, number, &item.finding, by, heat);
        }
    }
    if number == 0 && entries.iter().any(|entry| entry.report().is_some()) {
        heading(&mut out, "No findings");
    }

    open_checks(&mut out, &analysis.checklist, entries);

    heading(&mut out, "Summary");
    for entry in entries {
        summary(&mut out, entry, entries.len() > 1);
    }
    out
}

fn heading(out: &mut Vec<String>, text: &str) {
    out.push(String::new());
    out.push(format!("  {}", theme::title(text)));
}

/// `✓ name  1 major, 2 minor · 2 of 3 confirmed · 9/9 checks · 1m 02s`
fn scoreboard_line(entry: &PanelEntry, names: usize) -> String {
    let counts = entry.counts();
    let (mark, result) = match &entry.outcome {
        PanelOutcome::Accepted(_) => {
            let found = [
                (counts.blockers, "blocker"),
                (counts.majors, "major"),
                (counts.minors, "minor"),
                (counts.nits, "nit"),
            ]
            .iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, severity)| format!("{count} {severity}"))
            .collect::<Vec<_>>()
            .join(", ");
            let mut result = if found.is_empty() {
                "no findings".to_owned()
            } else {
                format!(
                    "{found} · {} of {} confirmed",
                    counts.confirmed, counts.total_findings
                )
            };
            if counts.checklist_total > 0 {
                result.push_str(&format!(
                    " · {}/{} checks",
                    counts.checklist_settled, counts.checklist_total
                ));
            }
            (theme::success("✓"), result)
        }
        PanelOutcome::Incomplete(_) => (theme::warning("!"), "incomplete".to_owned()),
        PanelOutcome::Failed(_) => (theme::danger("✗"), "failed".to_owned()),
    };
    let name = ui::safe(&entry.label);
    let gap = " ".repeat(names.saturating_sub(cells(&name)) + 2);
    let time = panel::format_duration(entry.elapsed);
    ui::paragraph(
        &format!("    {mark} {name}{gap}"),
        "        ",
        &format!("{result} · {time}"),
        theme::muted,
    )
}

/// One issue several reviewers raised: the strongest account of it in full,
/// and how each other reviewer put it.
fn shared_finding(
    out: &mut Vec<String>,
    number: usize,
    members: &[ReviewerFinding],
    total_reviewers: usize,
) {
    let Some(lead) = members
        .iter()
        .find(|member| matches!(member.finding.check, Check::Supported(_)))
        .or_else(|| members.first())
    else {
        return;
    };
    let mut distinct = std::collections::HashSet::new();
    for m in members {
        distinct.insert(m.reviewer_index);
    }
    let heat = (total_reviewers > 1).then_some((distinct.len(), total_reviewers));
    finding(out, number, &lead.finding, Some(&lead.reviewer_label), heat);
    for other in members
        .iter()
        .filter(|member| member.reviewer_index != lead.reviewer_index)
    {
        out.push(ui::paragraph(
            &format!("       {} ", theme::success("+")),
            "         ",
            &format!(
                "{} ({}, {}): {}",
                other.reviewer_label,
                other.finding.severity.label().to_lowercase(),
                check_words(&other.finding.check),
                other.finding.title
            ),
            theme::muted,
        ));
    }
}

fn consensus_heatmap_badge(flagged: usize, total: usize) -> String {
    let filled = "●".repeat(flagged.min(total));
    let empty = "○".repeat(total.saturating_sub(flagged));
    let raw = format!("[{flagged}/{total} {filled}{empty}]");
    if flagged >= total && total > 1 {
        theme::danger(&raw)
    } else if flagged > 1 {
        theme::warning(&raw)
    } else {
        theme::muted(&raw)
    }
}

fn finding(
    out: &mut Vec<String>,
    number: usize,
    finding: &AcceptedFinding,
    by: Option<&str>,
    heat: Option<(usize, usize)>,
) {
    let severity = finding.severity.label();
    let rest = " ".repeat(7);
    out.push(String::new());
    out.push(ui::paragraph(
        &format!(
            "    {number:<2} {} ",
            paint_severity(finding.severity, severity)
        ),
        &rest,
        &finding.title,
        theme::title,
    ));
    if !finding.location.trim().is_empty() {
        out.push(ui::paragraph(
            &rest,
            &rest,
            finding.location.trim(),
            theme::muted,
        ));
    }
    let checked = check_words(&finding.check);
    let mut source = match by {
        Some(by) => format!("{} · {checked}", ui::safe(by)),
        None => checked.to_owned(),
    };
    if let Some((flagged, total)) = heat {
        source.push_str(&format!(" · {}", consensus_heatmap_badge(flagged, total)));
    }
    out.push(ui::paragraph(&rest, &rest, &source, theme::muted));
    out.push(ui::paragraph(&rest, &rest, &finding.claim, str::to_owned));
}

/// The checklist items some reviewer left open. The scoreboard counts the
/// settled ones, and a list of ticks says nothing more.
fn open_checks(out: &mut Vec<String>, rows: &[panel::ChecklistRow], entries: &[PanelEntry]) {
    let settled = |status: &Option<Status>| {
        matches!(status, Some(Status::Checked) | Some(Status::NotApplicable))
    };
    let mut open = Vec::new();
    for row in rows {
        let by: Vec<String> = row
            .statuses
            .iter()
            .zip(entries)
            .filter(|(status, entry)| entry.report().is_some() && !settled(status))
            .map(|(_, entry)| ui::safe(&entry.label))
            .collect();
        if !by.is_empty() {
            open.push((row, by));
        }
    }
    if open.is_empty() {
        return;
    }
    heading(
        out,
        &format!(
            "Checklist items left open ({} of {})",
            open.len(),
            rows.len()
        ),
    );
    let reported = entries.iter().filter(|e| e.report().is_some()).count();
    for (row, by) in open {
        let first = format!("    {:<4}", ui::safe(&row.id));
        out.push(ui::paragraph(&first, "        ", &row.text, str::to_owned));
        if reported > 1 {
            let by = format!("by {}", by.join(", "));
            out.push(ui::paragraph("        ", "        ", &by, theme::muted));
        }
    }
}

fn summary(out: &mut Vec<String>, entry: &PanelEntry, named: bool) {
    if named {
        out.push(format!("    {}", theme::accent(&ui::safe(&entry.label))));
    }
    let indent = if named { "      " } else { "    " };
    let (text, notes) = match &entry.outcome {
        PanelOutcome::Accepted(report) => (report.summary.clone(), report.problems.join("; ")),
        PanelOutcome::Incomplete(reason) => (format!("Incomplete: {reason}"), String::new()),
        PanelOutcome::Failed(reason) => (format!("Failed: {reason}"), String::new()),
    };
    out.push(ui::paragraph(indent, indent, &text, str::to_owned));
    if !notes.is_empty() {
        let notes = format!("Notes: {notes}");
        out.push(ui::paragraph(indent, indent, &notes, theme::muted));
    }
}

fn paint_severity(severity: Severity, text: &str) -> String {
    match severity {
        Severity::Blocker => theme::danger(text),
        Severity::Major => theme::warning(text),
        Severity::Minor => theme::accent(text),
        Severity::Nit => theme::muted(text),
    }
}

fn check_words(check: &Check) -> &'static str {
    match check {
        Check::Supported(_) => "confirmed",
        Check::Unsupported(_) => "not confirmed",
        Check::NotRun(_) => "not double-checked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::review::{
        Item, Source,
        report::{AcceptedItem, AcceptedReport},
    };
    use std::time::Duration;

    fn entry(label: &str, outcome: PanelOutcome) -> PanelEntry {
        PanelEntry {
            label: label.into(),
            profile: "local".into(),
            model: label.into(),
            elapsed: Duration::from_secs(62),
            outcome,
        }
    }

    fn accepted(summary: &str, findings: Vec<AcceptedFinding>, settled: bool) -> PanelOutcome {
        PanelOutcome::Accepted(AcceptedReport {
            summary: summary.into(),
            items: vec![AcceptedItem {
                id: "B1".into(),
                text: String::new(),
                status: settled.then_some(Status::Checked),
                evidence_call_ids: Vec::new(),
                note: String::new(),
            }],
            findings,
            problems: Vec::new(),
            label: "uncommitted changes".into(),
            rendered: String::new(),
        })
    }

    fn found(severity: Severity, title: &str, claim: &str, location: &str) -> AcceptedFinding {
        AcceptedFinding {
            title: title.into(),
            severity,
            claim: claim.into(),
            location: location.into(),
            evidence_call_ids: vec!["call_1".into()],
            check: Check::Supported("yes".into()),
        }
    }

    #[test]
    fn a_comparison_wraps_and_numbers_findings_once() {
        let brief = Brief {
            label: "uncommitted changes".into(),
            items: vec![Item {
                id: "B1".into(),
                text: "Error paths are read on both branches. ".repeat(6),
                source: Source::Builtin,
            }],
        };
        let long = "The marker is cleared before the embedding loop finishes. ".repeat(8);
        let entries = [
            entry(
                "first",
                accepted(
                    &long,
                    vec![
                        found(Severity::Major, "Marker cleared early", &long, "a.rs:4"),
                        found(Severity::Nit, "Help text typo", "Says teh.", "b.rs:9"),
                    ],
                    true,
                ),
            ),
            entry(
                "second",
                accepted(
                    "Fine.",
                    vec![found(
                        Severity::Minor,
                        "Marker cleared early",
                        &long,
                        "a.rs:5",
                    )],
                    false,
                ),
            ),
            entry("third", PanelOutcome::Failed("no answer".into())),
        ];
        let text = console::strip_ansi_codes(&comparison(&brief, &entries).join("\n")).into_owned();
        for line in text.lines() {
            assert!(cells(line) <= 100, "too wide: {line}");
            assert!(
                line.is_empty() || line.starts_with("  "),
                "no indent: {line}"
            );
        }
        assert!(text.contains("✓ first   1 major, 1 nit · 2 of 2 confirmed · 1/1 checks"));
        assert!(text.contains("1  Major Marker cleared early"), "{text}");
        assert!(text.contains("[2/2 ●●]"), "{text}");
        assert!(text.contains("+ second (minor, confirmed): Marker cleared early"));
        assert!(text.contains("2  Nit Help text typo"), "{text}");
        assert!(text.contains("[1/2 ●○]"), "{text}");
        assert!(text.contains("Checklist items left open (1 of 1)"));
        assert!(text.contains("by second"));
        assert!(text.contains("Failed: no answer"));
        assert_eq!(text.matches("Says teh.").count(), 1);
    }
}
