//! `/review`: Builder gathers the change and checks it out where the user's
//! checkout cannot be touched, then runs the review until its report is
//! accepted (see [`builder_app::review`]).
//!
//! Supports:
//! - `/review [PR|URL|BRANCH]` — single-model review on the active model
//! - `/review --panel [PR|URL|BRANCH]` (or `/review panel ...`) — interactive
//!   multi-select model picker to run 2, 3, or more models sequentially on the
//!   same change and present a side-by-side consensus report
//! - `/review --models m1,m2,m3 [PR|URL|BRANCH]` — direct multi-model review
//! - `/review lesson TEXT` — adds a rule to `.builder/review.md`

use super::{
    TerminalSession,
    driver::{Paused, drive_foreground, drive_isolated},
    model_menu,
    overrides::split_args,
    start_idle_work,
};
use anyhow::{Context, Result, bail, ensure};
use builder::terminal::{
    input::{model::Current, review_panel::PanelMember},
    ui::{self, theme},
};
use builder_app::maintenance::{self, IdleWorker};
use builder_app::{
    agent::{Agent, ApprovalMode, pending, permissions::PermissionPolicy},
    review::{
        self, Brief, checklist, derive, intake,
        panel::{self, PanelEntry, PanelOutcome},
        report::{Check, Severity, Status},
    },
    session,
};
use builder_config::{Profile, RoleTarget};
use builder_core::domain::{
    protocol::{Message, Role},
    session::{JournalRepository, SessionRepository, TurnRepository},
    subagent::{SubagentFinishMeta, SubagentRepository, SubagentStatus},
};
use builder_provider::{Endpoint, ModelCatalog, ModelEntry};
use builder_store::Store;
use console::style;
use std::collections::BTreeSet;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The diff the review's request carries, at most; the model reads the
/// rest from the checkout.
const DIFF_BYTES: usize = 48 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum ReviewInvocation {
    Lesson(String),
    Single {
        target: intake::Target,
    },
    PanelPicker {
        target: intake::Target,
    },
    PanelExplicit {
        models: Vec<String>,
        target: intake::Target,
    },
}

pub(super) async fn handle_review_command(
    arguments: &str,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    idle_work: &mut Option<IdleWorker>,
) -> Result<()> {
    let invocation = parse_invocation(arguments)?;
    match invocation {
        ReviewInvocation::Lesson(lesson) => {
            let path = checklist::append_lesson(agent.workspace.root(), &lesson)?;
            println!(
                "{} Added to {}; every /review checks it from now on.",
                style("✓").green(),
                ui::safe(&path.display().to_string())
            );
            Ok(())
        }
        ReviewInvocation::Single { target } => {
            run_single_review(arguments.trim(), target, agent, store, state, idle_work).await
        }
        ReviewInvocation::PanelPicker { target } => {
            ensure!(
                agent.profile.tools,
                "/review needs tools, and this profile has them off"
            );
            state.refresh_config_from_disk();
            let members = select_panel_members(plain, agent, state).await?;
            let Some(members) = members else {
                println!("Cancelled /review panel.");
                return Ok(());
            };
            run_panel_review(target, members, plain, agent, store, state, idle_work).await
        }
        ReviewInvocation::PanelExplicit { models, target } => {
            ensure!(
                agent.profile.tools,
                "/review needs tools, and this profile has them off"
            );
            state.refresh_config_from_disk();
            let members = parse_explicit_members(&models, state)?;
            run_panel_review(target, members, plain, agent, store, state, idle_work).await
        }
    }
}

async fn run_single_review(
    raw_arguments: &str,
    target: intake::Target,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    idle_work: &mut Option<IdleWorker>,
) -> Result<()> {
    ensure!(
        agent.profile.tools,
        "/review needs tools, and this profile has them off"
    );
    maintenance::stop(idle_work).await;
    eprintln!(
        "{}",
        style(format!(
            "Preparing a review of {}…",
            ui::safe(&target.to_string())
        ))
        .dim()
    );
    let root = agent.workspace.root().to_path_buf();
    let gathered = tokio::task::spawn_blocking(move || intake::prepare(&root, &target)).await??;
    let (brief, prompt) = prepare_brief(&gathered, agent.workspace.root())?;
    let checkout = gathered
        .worktree
        .as_ref()
        .map(|worktree| worktree.workspace_root());
    let saved = review::enter(agent, brief, checkout.as_deref())?;
    let submitted = agent.submit(store, &prompt);
    state.person_sent(&submitted);
    let result = match submitted {
        Ok(()) => {
            // No subagent manager: a managed subagent may go on in the
            // background, past the checkout this review removes when it
            // ends. Without one each subagent runs inside the turn.
            drive_foreground(agent, store, true, state, idle_work, None).await
        }
        Err(error) => Err(error),
    };
    review::leave(agent, saved);
    // Dropping the intake removes the review's checkout.
    let had_checkout = gathered.worktree.is_some();
    drop(gathered);
    // A review paused or stopped before its end must not go on as an
    // ordinary turn: with a checkout of its own, its tools would read the
    // user's checkout, not the change.
    if pending(&store.messages(&agent.session)?) {
        store.interrupt_turn(&agent.session, None)?;
        let command = if raw_arguments.is_empty() {
            "/review".to_owned()
        } else {
            format!("/review {raw_arguments}")
        };
        eprintln!(
            "{} The review stopped before its report{}. Run {} again to restart it.",
            style("!").yellow(),
            if had_checkout {
                ", and its checkout is removed"
            } else {
                ""
            },
            ui::safe(&command)
        );
    }
    if idle_work.is_none() {
        *idle_work = start_idle_work(agent, state);
    }
    result
}

async fn run_panel_review(
    target: intake::Target,
    members: Vec<PanelMember>,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    idle_work: &mut Option<IdleWorker>,
) -> Result<()> {
    ensure!(
        !members.is_empty(),
        "Select at least one model for /review --panel"
    );
    let home = state.home_profile()?;
    // Validate and resolve every panelist upfront before creating a worktree or
    // running the first model so typos fail immediately.
    let mut resolved = Vec::with_capacity(members.len());
    for member in &members {
        let role_target = RoleTarget {
            profile: Some(member.profile.clone()),
            model: Some(member.model.clone()),
        };
        let (profile_name, profile) =
            role_target.resolve(&state.profile_name, &home, &state.config.profiles)?;
        ensure!(
            profile.tools,
            "Reviewer '{}/{}' has tools disabled; /review needs tools",
            profile_name,
            profile.model
        );
        resolved.push((profile_name, profile));
    }

    let distinct_profiles: BTreeSet<&str> = resolved.iter().map(|(p, _)| p.as_str()).collect();
    let multi_profile = distinct_profiles.len() > 1;

    maintenance::stop(idle_work).await;
    eprintln!(
        "{}",
        style(format!(
            "Preparing a {}-model review panel of {target}…",
            resolved.len()
        ))
        .dim()
    );
    let root = agent.workspace.root().to_path_buf();
    let gathered = tokio::task::spawn_blocking(move || intake::prepare(&root, &target)).await??;
    let (brief, prompt) = prepare_brief(&gathered, agent.workspace.root())?;
    let checkout = gathered
        .worktree
        .as_ref()
        .map(|worktree| worktree.workspace_root());

    let mut entries = Vec::with_capacity(resolved.len());
    let total = resolved.len();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    eprintln!(
        "{}",
        style("ctrl+c stops the panel and compares the reviews that are done.").dim()
    );

    let mut stopped = false;
    for (index, (profile_name, profile)) in resolved.into_iter().enumerate() {
        let model_name = profile.model.clone();
        let label = if multi_profile {
            format!("{profile_name}/{model_name}")
        } else {
            model_name.clone()
        };
        if stopped {
            entries.push(PanelEntry {
                label,
                profile: profile_name,
                model: model_name,
                elapsed: Duration::ZERO,
                outcome: PanelOutcome::Incomplete("not run: the panel was stopped".to_owned()),
            });
            continue;
        }
        println!(
            "\n{} {}",
            theme::accent(&format!("━━ Reviewer {}/{total}", index + 1)),
            theme::title(&format!("{} ({profile_name}) ━━", ui::safe(&model_name)))
        );

        let started = Instant::now();
        let run = ReviewerRun {
            profile,
            call_id: format!("review_panel_{nonce}_{}", index + 1),
            title: format!("Review panel ({}/{}): {label}", index + 1, total),
            brief: &brief,
            prompt: &prompt,
            checkout: checkout.as_deref(),
            plain,
        };
        // One reviewer that cannot run must not cost the others' reviews.
        let outcome = match run_reviewer(run, agent, store, &mut state.permissions).await {
            Ok((outcome, interrupted)) => {
                stopped = interrupted;
                outcome
            }
            Err(error) => PanelOutcome::Failed(format!("{error:#}")),
        };
        let elapsed = started.elapsed();
        let summary_line = match &outcome {
            PanelOutcome::Accepted(report) => format!(
                "✓ {} accepted ({} findings) in {}",
                ui::safe(&label),
                report.findings.len(),
                panel::format_duration(elapsed)
            ),
            PanelOutcome::Incomplete(reason) => format!(
                "! {} incomplete ({}) in {}",
                ui::safe(&label),
                ui::safe(reason),
                panel::format_duration(elapsed)
            ),
            PanelOutcome::Failed(reason) => format!(
                "✗ {} failed ({}) in {}",
                ui::safe(&label),
                ui::safe(reason),
                panel::format_duration(elapsed)
            ),
        };
        eprintln!("{}", style(summary_line).dim());

        entries.push(PanelEntry {
            label,
            profile: profile_name,
            model: model_name,
            elapsed,
            outcome,
        });
    }

    // Drop the intake now so the temporary review worktree is cleaned up before
    // printing the final synthesis and restarting background upkeep.
    drop(gathered);
    let recorded = if stopped && entries.iter().all(|entry| entry.report().is_none()) {
        eprintln!(
            "{} The review panel stopped before any reviewer finished.",
            style("!").yellow()
        );
        Ok(())
    } else {
        let markdown = panel::render_markdown(&brief, &entries);
        if plain {
            println!("\n{markdown}");
        } else {
            print_styled_comparison(&brief, &entries);
        }
        let reviewers: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
        let note = format!(
            "Multi-model /review panel of {} ({})",
            brief.label,
            reviewers.join(", ")
        );
        record_panel(store, &agent.session, note, markdown)
    };
    if idle_work.is_none() {
        *idle_work = start_idle_work(agent, state);
    }
    recorded
}

/// Put the comparison into the conversation, so the user can follow up on it
/// ("fix consensus finding 1"). Like a message the user sends, it ends a turn
/// that was still open: every tool call of that turn gets its result first.
fn record_panel(store: &mut Store, session: &str, note: String, comparison: String) -> Result<()> {
    store.interrupt_with(session, Some(Message::text(Role::User, note)), None)?;
    store.append(session, &Message::text(Role::Assistant, comparison))?;
    Ok(())
}

/// One reviewer of a panel and what it is to review.
struct ReviewerRun<'a> {
    profile: Profile,
    call_id: String,
    title: String,
    brief: &'a Brief,
    prompt: &'a str,
    checkout: Option<&'a Path>,
    plain: bool,
}

/// Run one reviewer in a session of its own, under `agent`'s. Returns how it
/// ended, and whether the user stopped it with Ctrl+C.
async fn run_reviewer(
    run: ReviewerRun<'_>,
    agent: &Agent<Endpoint>,
    store: &mut Store,
    permissions: &mut PermissionPolicy,
) -> Result<(PanelOutcome, bool)> {
    let started = Instant::now();
    let provider =
        Endpoint::new(run.profile.clone()).context("Could not initialize the endpoint")?;
    let workspace = match run.checkout {
        Some(path) => agent.workspace.child_at(path)?,
        None => agent.workspace.clone(),
    };
    let session = store
        .create_subagent(
            &agent.session,
            &run.call_id,
            &run.title,
            builder_app::agent::SYSTEM,
        )
        .context("Could not create the review session")?;
    let mut reviewer = Agent::new(
        provider,
        run.profile,
        workspace,
        session.clone(),
        ApprovalMode::ReadOnly,
        agent.max_rounds,
    );
    // The workspace is already the detached checkout when there is one, so
    // `enter` only attaches the brief.
    let (report, driven) = match review::enter(&mut reviewer, run.brief.clone(), None) {
        Ok(saved) => {
            let driven = match reviewer.submit(store, run.prompt) {
                Ok(()) => drive_isolated(&mut reviewer, store, !run.plain, permissions).await,
                Err(error) => Err(error),
            };
            let report = review::take_report(&reviewer);
            review::leave(&mut reviewer, saved);
            (report, driven)
        }
        Err(error) => (None, Err(error)),
    };
    let interrupted = driven.as_ref().is_err_and(|error| error.is::<Paused>());
    let outcome = match (report, driven) {
        (Some(report), _) => PanelOutcome::Accepted(report),
        (None, _) if interrupted => PanelOutcome::Incomplete("stopped with ctrl+c".to_owned()),
        (None, Ok(())) => {
            PanelOutcome::Incomplete("finished without an accepted review_report".to_owned())
        }
        (None, Err(error)) => PanelOutcome::Failed(format!("{error:#}")),
    };
    if pending(&store.messages(&session).unwrap_or_default()) {
        let _ = store.interrupt_turn(&session, None);
    }
    let (status, summary, error) = match &outcome {
        PanelOutcome::Accepted(report) => (
            SubagentStatus::Completed,
            Some(report.summary.as_str()),
            None,
        ),
        PanelOutcome::Incomplete(reason) => (SubagentStatus::Stopped, None, Some(reason.as_str())),
        PanelOutcome::Failed(reason) => (SubagentStatus::Failed, None, Some(reason.as_str())),
    };
    let _ = store.finish_subagent(
        &session,
        &SubagentFinishMeta {
            status,
            actions: 0,
            context_used: 0,
            context_window: None,
            total_tokens: 0,
            elapsed_ms: started.elapsed().as_millis() as u64,
            summary,
            error,
            report: None,
        },
    );
    let _ = store.set_subagents_delivered(std::slice::from_ref(&session), true);
    Ok((outcome, interrupted))
}

fn prepare_brief(gathered: &intake::Intake, workspace_root: &Path) -> Result<(Brief, String)> {
    let mut notices = Vec::new();
    let items = checklist::items(workspace_root, derive::items(&gathered.diff), &mut notices)?;
    for notice in notices {
        eprintln!("{} {}", style("!").yellow(), ui::safe(&notice));
    }
    let counts = |source| items.iter().filter(|item| item.source == source).count();
    eprintln!(
        "{}",
        style(format!(
            "Reviewing {} with {} checklist items ({} built in, {} from {}, {} from the diff){}.",
            ui::safe(&gathered.label),
            items.len(),
            counts(review::Source::Builtin),
            counts(review::Source::Project),
            checklist::PROJECT_FILE,
            counts(review::Source::Diff),
            match &gathered.worktree {
                Some(worktree) =>
                    format!(" in {}", ui::safe(&worktree.path().display().to_string())),
                None => String::new(),
            }
        ))
        .dim()
    );
    let brief = Brief {
        label: gathered.label.clone(),
        items,
    };
    let prompt = brief.prompt(gathered, DIFF_BYTES);
    Ok((brief, prompt))
}

async fn select_panel_members(
    plain: bool,
    agent: &Agent<Endpoint>,
    state: &mut session::Session,
) -> Result<Option<Vec<PanelMember>>> {
    let saved_members = initial_panel_members(state);
    if plain || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        if saved_members.is_empty() {
            bail!(
                "No saved review_panel in config.toml. Pass --models m1,m2,... or run /review --panel in an interactive terminal."
            );
        }
        return Ok(Some(saved_members));
    }

    let home = state.home_profile()?;
    let active_catalog = match Endpoint::new(home.clone()) {
        Ok(endpoint) => match endpoint.discover_models().await {
            Ok(catalog) if !catalog.models.is_empty() => catalog,
            _ => fallback_catalog(&home),
        },
        Err(_) => fallback_catalog(&home),
    };
    let initial = if !saved_members.is_empty() {
        saved_members
    } else {
        default_initial_members(state, &agent.profile.model)
    };
    let config_snapshot = state.config.clone();
    let active_profile = state.profile_name.clone();
    let current = Current {
        profile: &active_profile,
        model: &agent.profile.model,
    };
    model_menu::pick_review_panel(
        &config_snapshot,
        &active_profile,
        &active_catalog,
        current,
        initial,
        |entries| state.save_review_panel(entries),
    )
    .await
}

fn fallback_catalog(profile: &builder_config::Profile) -> ModelCatalog {
    let models = profile
        .known_models()
        .into_iter()
        .map(|id| ModelEntry {
            active: id.eq_ignore_ascii_case(&profile.model),
            context_tokens: profile.effective_for_model(&id).context_tokens,
            max_output_tokens: Some(profile.max_output_tokens),
            id,
            owned_by: None,
            switching: false,
            switchable: false,
        })
        .collect();
    ModelCatalog { models, gate: None }
}

fn initial_panel_members(state: &session::Session) -> Vec<PanelMember> {
    state
        .config
        .review_panel
        .iter()
        .filter_map(|raw| {
            let (profile, model) = raw.split_once('/')?;
            let (profile, model) = (profile.trim(), model.trim());
            (!profile.is_empty() && !model.is_empty()).then(|| PanelMember {
                profile: profile.to_owned(),
                model: model.to_owned(),
            })
        })
        .collect()
}

fn default_initial_members(state: &session::Session, current_model: &str) -> Vec<PanelMember> {
    let mut members = vec![PanelMember {
        profile: state.profile_name.clone(),
        model: current_model.to_owned(),
    }];
    let table = state.router.role_table();
    for role_name in ["reviewer", "planner"] {
        if let Some(row) = table.rows.iter().find(|r| r.role == role_name)
            && let Some(resolved) = &row.resolved
        {
            let candidate = PanelMember {
                profile: resolved.profile.clone(),
                model: resolved.model.clone(),
            };
            if !members.iter().any(|m| {
                m.profile == candidate.profile && m.model.eq_ignore_ascii_case(&candidate.model)
            }) {
                members.push(candidate);
            }
        }
    }
    members
}

fn parse_explicit_members(specs: &[String], state: &session::Session) -> Result<Vec<PanelMember>> {
    let mut members = Vec::with_capacity(specs.len());
    for raw in specs {
        let target = match state.config.resolve_alias(raw)? {
            Some(aliased) => aliased,
            None => RoleTarget::parse(raw).with_context(|| format!("Invalid reviewer '{raw}'"))?,
        };
        let profile = target.profile.unwrap_or_else(|| state.profile_name.clone());
        let model = match target.model {
            Some(model) => model,
            None => state
                .config
                .profiles
                .get(&profile)
                .with_context(|| format!("Unknown profile '{profile}'"))?
                .model
                .clone(),
        };
        if !members
            .iter()
            .any(|m: &PanelMember| m.profile == profile && m.model.eq_ignore_ascii_case(&model))
        {
            members.push(PanelMember { profile, model });
        }
    }
    ensure!(
        !members.is_empty(),
        "Pass at least one model to /review --models m1,m2,..."
    );
    Ok(members)
}

fn print_styled_comparison(brief: &Brief, entries: &[PanelEntry]) {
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

fn parse_invocation(arguments: &str) -> Result<ReviewInvocation> {
    let trimmed = arguments.trim();
    if let Some(text) = lesson(trimmed) {
        return Ok(ReviewInvocation::Lesson(text.to_owned()));
    }
    if trimmed.is_empty() {
        return Ok(ReviewInvocation::Single {
            target: intake::Target::Working,
        });
    }
    let tokens = split_args(trimmed)?;
    let mut panel_picker = false;
    let mut explicit_models: Vec<String> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut idx = 0;

    while idx < tokens.len() {
        let token = tokens[idx].as_str();
        match token {
            "--panel" | "panel"
                if !panel_picker && explicit_models.is_empty() && positionals.is_empty() =>
            {
                panel_picker = true;
            }
            "--panel" => {
                panel_picker = true;
            }
            "--models" | "-m" => {
                idx += 1;
                let value = tokens
                    .get(idx)
                    .context("Usage: /review --models m1,m2,... [PR|URL|BRANCH]")?;
                push_model_list(value, &mut explicit_models);
            }
            _ if let Some(value) = token.strip_prefix("--models=") => {
                push_model_list(value, &mut explicit_models);
            }
            _ if let Some(value) = token.strip_prefix("-m=") => {
                push_model_list(value, &mut explicit_models);
            }
            _ => positionals.push(token.to_owned()),
        }
        idx += 1;
    }

    ensure!(
        !(panel_picker && !explicit_models.is_empty()),
        "Use either --panel or --models, not both"
    );
    ensure!(
        positionals.len() <= 1,
        "Usage: /review [--panel|--models m1,m2,...] [PR|URL|BRANCH] or /review lesson <text>"
    );
    let target = match positionals.first() {
        Some(arg) => intake::Target::parse(arg)?,
        None => intake::Target::Working,
    };
    if panel_picker {
        Ok(ReviewInvocation::PanelPicker { target })
    } else if !explicit_models.is_empty() {
        Ok(ReviewInvocation::PanelExplicit {
            models: explicit_models,
            target,
        })
    } else {
        Ok(ReviewInvocation::Single { target })
    }
}

fn push_model_list(raw: &str, out: &mut Vec<String>) {
    for part in raw.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    }
}

/// The text of `/review lesson TEXT`, quotes around it dropped.
fn lesson(arguments: &str) -> Option<&str> {
    let rest = arguments.strip_prefix("lesson")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let text = rest.trim();
    Some(
        text.strip_prefix('"')
            .and_then(|inner| inner.strip_suffix('"'))
            .unwrap_or(text),
    )
}

#[cfg(test)]
mod tests {
    use super::{ReviewInvocation, lesson, parse_invocation, record_panel};
    use builder_app::{agent::pending, review::intake::Target};
    use builder_core::domain::{
        protocol::{Function, Message, Role, ToolCall},
        session::{JournalRepository, SessionRepository},
    };
    use builder_store::Store;

    #[test]
    fn a_comparison_after_a_paused_turn_leaves_no_call_unanswered() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let id = store
            .create("paused", "local", home.path(), "instructions")
            .unwrap();
        store
            .append(&id, &Message::text(Role::User, "Fix the bug"))
            .unwrap();
        let mut asked = Message::text(Role::Assistant, "");
        asked.tool_calls = vec![ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: "{\"path\":\"a.rs\"}".into(),
            },
        }];
        store.append(&id, &asked).unwrap();
        assert!(pending(&store.messages(&id).unwrap()));

        record_panel(&mut store, &id, "Panel".into(), "Comparison".into()).unwrap();
        let messages = store.messages(&id).unwrap();
        let at = |text: &str| {
            let found = |message: &Message| message.content.as_deref() == Some(text);
            messages.iter().position(found).unwrap()
        };
        let answered = messages
            .iter()
            .position(|message| message.tool_call_id.as_deref() == Some("call_1"))
            .expect("the paused call has a result");
        assert!(answered < at("Panel") && at("Panel") < at("Comparison"));
        assert!(!pending(&messages));
    }

    #[test]
    fn a_lesson_is_the_text_after_the_word_with_its_quotes_dropped() {
        assert_eq!(
            lesson("lesson \"check the timezone\""),
            Some("check the timezone")
        );
        assert_eq!(lesson("lesson check callers"), Some("check callers"));
        assert_eq!(lesson("lesson"), Some(""));
        assert_eq!(lesson("lessons-branch"), None);
        assert_eq!(lesson("42"), None);
    }

    #[test]
    fn parses_panel_and_explicit_three_model_invocations() {
        assert_eq!(
            parse_invocation("").unwrap(),
            ReviewInvocation::Single {
                target: Target::Working
            }
        );
        assert_eq!(
            parse_invocation("--panel").unwrap(),
            ReviewInvocation::PanelPicker {
                target: Target::Working
            }
        );
        assert_eq!(
            parse_invocation("panel #75").unwrap(),
            ReviewInvocation::PanelPicker {
                target: Target::PullRequest(75)
            }
        );
        assert_eq!(
            parse_invocation("--models glimmer,27b,nano").unwrap(),
            ReviewInvocation::PanelExplicit {
                models: vec!["glimmer".into(), "27b".into(), "nano".into()],
                target: Target::Working
            }
        );
        assert_eq!(
            parse_invocation("feat/demo -m workstation/glimmer,workstation/27b,workstation/nano")
                .unwrap(),
            ReviewInvocation::PanelExplicit {
                models: vec![
                    "workstation/glimmer".into(),
                    "workstation/27b".into(),
                    "workstation/nano".into()
                ],
                target: Target::Revision("feat/demo".into())
            }
        );
        assert!(parse_invocation("--panel --models a,b").is_err());
    }
}
