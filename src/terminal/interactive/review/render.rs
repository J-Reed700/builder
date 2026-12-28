//! Styled terminal rendering for isolated single-reviewer and multi-model
//! panel comparison reports.

use builder::terminal::ui::{self, theme};
use builder_app::review::{
    Brief,
    panel::{self, PanelEntry, PanelOutcome},
    report::{Check, Severity, Status},
};

pub(super) fn print_styled_comparison(brief: &Brief, entries: &[PanelEntry]) {
    if let [single] = entries {
        print_styled_single(brief, single);
        return;
    }
    let analysis = panel::analyze(brief, entries);
    let rule = theme::border(&"─".repeat(78));

    println!("\n{rule}");
    println!(
        "{} {}",
        theme::accent("Multi-model review comparison ·"),
        theme::title(&ui::safe(&brief.label))
    );
    println!("{rule}");

    // 1. Scoreboard
    let name_width = entries
        .iter()
        .map(|e| e.label.len())
        .max()
        .unwrap_or(10)
        .clamp(10, 32);
    println!(
        "  {:<name_width$}  {:<10}  {:>4} {:>4} {:>4} {:>4}  {:>6}  {:>6}  {:>7}",
        "Reviewer", "Status", "Blk", "Maj", "Min", "Nit", "Conf", "Check", "Time"
    );
    println!("  {}", theme::muted(&"─".repeat(name_width + 57)));
    for entry in entries {
        let c = entry.counts();
        let status = match &entry.outcome {
            PanelOutcome::Accepted(_) => theme::success("accepted  "),
            PanelOutcome::Incomplete(_) => theme::warning("incomplete"),
            PanelOutcome::Failed(_) => theme::danger("failed    "),
        };
        let conf = if entry.report().is_some() {
            format!("{}/{}", c.confirmed, c.total_findings)
        } else {
            "-".to_owned()
        };
        let check = if entry.report().is_some() {
            format!("{}/{}", c.checklist_settled, c.checklist_total)
        } else {
            "-".to_owned()
        };
        let label = ui::safe(&entry.label);
        println!(
            "  {:<name_width$}  {}  {:>4} {:>4} {:>4} {:>4}  {:>6}  {:>6}  {:>7}",
            label,
            status,
            c.blockers,
            c.majors,
            c.minors,
            c.nits,
            conf,
            check,
            panel::format_duration(entry.elapsed),
        );
    }

    // 2. Consensus findings
    println!(
        "\n{}",
        theme::title(&format!(
            "Consensus findings ({} flagged by 2+ reviewers)",
            analysis.consensus.len()
        ))
    );
    if analysis.consensus.is_empty() {
        println!(
            "  {}",
            theme::muted("None — no overlapping findings across multiple reviewers.")
        );
    } else {
        for (idx, group) in analysis.consensus.iter().enumerate() {
            let loc = if group.location.is_empty() {
                String::new()
            } else {
                format!(" ({})", ui::safe(&group.location))
            };
            println!(
                "  {}. {} {}{}",
                idx + 1,
                theme::success(&format!(
                    "[{}/{} agree]",
                    group.members.len(),
                    entries.len()
                )),
                paint_severity(group.highest_severity),
                loc
            );
            for member in &group.members {
                let check = paint_check(&member.finding.check);
                println!(
                    "     {} {} {} — {}",
                    theme::accent(&format!("[{}]", ui::safe(&member.reviewer_label))),
                    paint_severity(member.finding.severity),
                    theme::title(&ui::safe(&member.finding.title)),
                    check
                );
                println!("       {}", ui::safe(&member.finding.claim));
            }
        }
    }

    // 3. Unique findings
    println!(
        "\n{}",
        theme::title(&format!(
            "Unique findings ({} flagged by 1 reviewer)",
            analysis.unique.len()
        ))
    );
    if analysis.unique.is_empty() {
        println!("  {}", theme::muted("None."));
    } else {
        for (idx, item) in analysis.unique.iter().enumerate() {
            let loc = if item.finding.location.is_empty() {
                String::new()
            } else {
                format!(" ({})", ui::safe(&item.finding.location))
            };
            println!(
                "  {}. {} {} {}{} — {}",
                idx + 1,
                theme::muted(&format!("[{}]", ui::safe(&item.reviewer_label))),
                paint_severity(item.finding.severity),
                theme::title(&ui::safe(&item.finding.title)),
                loc,
                paint_check(&item.finding.check),
            );
            println!("     {}", ui::safe(&item.finding.claim));
        }
    }

    // 4. Checklist matrix
    if !analysis.checklist.is_empty() {
        println!("\n{}", theme::title("Checklist coverage (side-by-side)"));
        let col_labels: Vec<String> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                format!("#{}", i + 1).chars().take(4).collect::<String>() + &short_tag(&e.label)
            })
            .collect();
        print!("  {:<4}", "Item");
        for col in &col_labels {
            print!("  {:^10}", ui::safe(col));
        }
        println!("  Requirement");
        for row in &analysis.checklist {
            print!("  {:<4}", row.id);
            for status in &row.statuses {
                let mark = match status {
                    Some(Status::Checked) => theme::success("    ✓     "),
                    Some(Status::NotApplicable) => theme::muted("    –     "),
                    Some(Status::NotChecked) => theme::warning("    ✗     "),
                    None => theme::muted("    ?     "),
                };
                print!("  {mark}");
            }
            println!("  {}", ui::safe(&row.text));
        }
    }

    // 5. Reviewer verdicts
    println!("\n{}", theme::title("Reviewer verdicts"));
    for entry in entries {
        match &entry.outcome {
            PanelOutcome::Accepted(report) => {
                println!(
                    "  • {}: {}",
                    theme::accent(&ui::safe(&entry.label)),
                    ui::safe(&report.summary)
                );
                if !report.problems.is_empty() {
                    println!(
                        "    {} {}",
                        theme::warning("Notes:"),
                        ui::safe(&report.problems.join("; "))
                    );
                }
            }
            PanelOutcome::Incomplete(reason) => {
                println!(
                    "  • {} {}: {}",
                    theme::accent(&ui::safe(&entry.label)),
                    theme::warning("(incomplete)"),
                    ui::safe(reason)
                );
            }
            PanelOutcome::Failed(reason) => {
                println!(
                    "  • {} {}: {}",
                    theme::accent(&ui::safe(&entry.label)),
                    theme::danger("(failed)"),
                    ui::safe(reason)
                );
            }
        }
    }
    println!("{rule}\n");
}

fn print_styled_single(brief: &Brief, entry: &PanelEntry) {
    let rule = theme::border(&"─".repeat(78));
    println!("\n{rule}");
    println!(
        "{} {} · {} ({})",
        theme::accent("Code review ·"),
        theme::title(&ui::safe(&brief.label)),
        theme::accent(&ui::safe(&entry.label)),
        panel::format_duration(entry.elapsed),
    );
    println!("{rule}");
    match &entry.outcome {
        PanelOutcome::Accepted(report) => {
            println!("  {}", ui::safe(&report.summary));
            if !report.problems.is_empty() {
                println!(
                    "  {} {}",
                    theme::warning("Notes:"),
                    ui::safe(&report.problems.join("; "))
                );
            }
            println!(
                "\n{}",
                theme::title(&format!("Findings ({})", report.findings.len()))
            );
            if report.findings.is_empty() {
                println!("  {}", theme::muted("None."));
            } else {
                for (idx, finding) in report.findings.iter().enumerate() {
                    let loc = if finding.location.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", ui::safe(&finding.location))
                    };
                    println!(
                        "  {}. {} {}{} — {}",
                        idx + 1,
                        paint_severity(finding.severity),
                        theme::title(&ui::safe(&finding.title)),
                        loc,
                        paint_check(&finding.check),
                    );
                    println!("     {}", ui::safe(&finding.claim));
                }
            }
            if !brief.items.is_empty() {
                println!("\n{}", theme::title("Checklist"));
                for item in &brief.items {
                    let status = report
                        .items
                        .iter()
                        .find(|settled| settled.id.eq_ignore_ascii_case(&item.id))
                        .and_then(|settled| settled.status);
                    let mark = match status {
                        Some(Status::Checked) => theme::success("✓"),
                        Some(Status::NotApplicable) => theme::muted("–"),
                        Some(Status::NotChecked) => theme::warning("✗"),
                        None => theme::muted("?"),
                    };
                    println!("  {:<4} {}  {}", item.id, mark, ui::safe(&item.text));
                }
            }
        }
        PanelOutcome::Incomplete(reason) => {
            println!("  {} {}", theme::warning("Incomplete:"), ui::safe(reason));
        }
        PanelOutcome::Failed(reason) => {
            println!("  {} {}", theme::danger("Failed:"), ui::safe(reason));
        }
    }
    println!("{rule}\n");
}

fn short_tag(label: &str) -> String {
    let base = label.rsplit('/').next().unwrap_or(label);
    let compact: String = base.chars().take(7).collect();
    format!(" {compact}")
}

fn paint_severity(severity: Severity) -> String {
    match severity {
        Severity::Blocker => theme::danger("[Blocker]"),
        Severity::Major => theme::warning("[Major]"),
        Severity::Minor => theme::accent("[Minor]"),
        Severity::Nit => theme::muted("[Nit]"),
    }
}

fn paint_check(check: &Check) -> String {
    match check {
        Check::Supported(_) => theme::success("confirmed"),
        Check::Unsupported(_) => theme::danger("UNCONFIRMED"),
        Check::NotRun(_) => theme::muted("not checked"),
    }
}
