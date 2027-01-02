//! Sequential isolated reviewer execution with real `llama-gate` model
//! switching, shared checkout lifecycle, and parent-session synthesis recording.

use super::{DIFF_BYTES, render::print_styled_comparison, select::resolve_members};
use crate::interactive::{
    driver::{Paused, drive_isolated},
    overrides::{StashedKeys, await_gate_swap_with_label, poll_cancel_key},
    permissions::{Refusal, prompt_subagent_approval},
    start_idle_work,
};
use anyhow::{Context, Result, bail, ensure};
use builder::terminal::{
    input::review_panel::PanelMember,
    ui::{self, theme},
};
use builder_app::{
    agent::{Agent, ApprovalMode, SubagentManager, pending, permissions::PermissionPolicy},
    maintenance::{self, IdleWorker},
    review::{
        self, Brief, checklist, derive, intake,
        panel::{self, PanelEntry, PanelOutcome},
    },
    session,
};
use builder_config::Profile;
use builder_core::domain::{
    protocol::{Message, Role},
    session::{JournalRepository, SessionRepository, TurnRepository},
    subagent::{SubagentFinishMeta, SubagentRepository, SubagentStatus},
};
use builder_provider::{Endpoint, Provider, is_model_mismatch};
use builder_store::Store;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Result of preparing a reviewer's `llama-gate` host before the turn starts.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum GatePreparation {
    /// Host is ready to serve the reviewer's model. `shared_host_model` is set
    /// whenever the reviewer ran on a `llama-gate` sharing the parent session's
    /// physical host.
    Ready { shared_host_model: Option<String> },
    /// User pressed Ctrl+C while waiting for `llama-gate` to load the model.
    Interrupted { on_parent_host: bool },
}

/// The session a panel runs under, as far as switching its server's model
/// concerns it.
#[derive(Clone, Copy)]
pub(super) struct Parent<'a> {
    pub(super) session: &'a str,
    pub(super) profile: &'a Profile,
    pub(super) endpoint: &'a Endpoint,
    pub(super) subagents: &'a SubagentManager,
    pub(super) plain: bool,
}

/// Wait until no subagent runs on the `llama-gate` server whose model is about
/// to be switched. What they ask to run is put to the user here, since the chat
/// does not read it meanwhile. `false` when the user pressed Ctrl+C (either as
/// a process signal in plain mode or as a raw-mode key event in the TUI).
async fn wait_for_subagents(
    parent: Parent<'_>,
    target_profile: &Profile,
    same_host: bool,
    plain: bool,
) -> Result<bool> {
    let target_key = target_profile.endpoint_key();
    let parent_key = same_host.then(|| parent.profile.endpoint_key());
    let extra_parent_key = parent_key
        .as_deref()
        .filter(|key| *key != target_key.as_str());
    let mut said = false;
    let mut stashed = StashedKeys::new();
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    loop {
        let running = parent.subagents.active_on_endpoint(&target_key)
            + extra_parent_key.map_or(0, |key| parent.subagents.active_on_endpoint(key));
        if running == 0 {
            return Ok(true);
        }
        if !said {
            said = true;
            say(&format!(
                "Waiting for {running} subagent{} on this server to finish before switching its model (Ctrl+C to stop)…",
                if running == 1 { "" } else { "s" }
            ));
        }
        if let Some(request) = parent.subagents.take_approval(Some(parent.session))
            && !request.is_cancelled()
        {
            // Return any stashed keys before the synchronous approval prompt reads stdin.
            stashed.flush();
            let mut refusal = Refusal::default();
            let allowed = prompt_subagent_approval(&request, plain, &mut refusal);
            let _ = request.respond(allowed);
            if refusal.pause {
                return Ok(false);
            }
            continue;
        }
        if builder::terminal::tui::is_active() {
            tokio::select! {
                biased;
                signal = &mut interrupt => {
                    signal?;
                    return Ok(false);
                }
                cancelled = poll_cancel_key(Duration::from_millis(60), &mut stashed) => {
                    if cancelled {
                        return Ok(false);
                    }
                }
            }
        } else {
            tokio::select! {
                biased;
                signal = &mut interrupt => {
                    signal?;
                    return Ok(false);
                }
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }
}

/// The approval mode a reviewer runs under: the session's, or read-only in
/// plan mode. Plan mode lives in the session's router, which a reviewer's own
/// run does not have, so its ban on commands has to come from here.
pub(super) fn reviewer_approval(state: &session::Session, approval: ApprovalMode) -> ApprovalMode {
    if state.router.plan_mode() {
        ApprovalMode::ReadOnly
    } else {
        approval
    }
}

/// Ensure `provider`'s `llama-gate` (if any) is serving `run_profile.model`.
///
/// Whenever a host has already been observed as a `llama-gate` (either on
/// `parent_endpoint` or via an earlier reviewer in `known_gate_hosts`), a
/// transient `/gate/status` error fails loudly instead of silently running the
/// reviewer on whichever model happens to be loaded.
///
/// Whenever a switch targets the same physical host as `parent_endpoint`, marks
/// `parent_endpoint`'s host state unknown *before* awaiting the swap so even a
/// Ctrl+C or failed swap causes the parent session to verify and restore its
/// own model before its next request. Such a switch first waits for the
/// session's subagents on that host, whose model it would unload.
pub(super) async fn prepare_reviewer_gate(
    provider: &Endpoint,
    run_profile: &Profile,
    parent: Parent<'_>,
    known_gate_hosts: &mut HashSet<String>,
) -> Result<GatePreparation> {
    let Parent {
        profile: parent_profile,
        endpoint: parent_endpoint,
        ..
    } = parent;
    let host_key = provider.gate_host_key();
    let same_host = provider.same_gate_host(parent_endpoint);
    let require_known_gate = (same_host && parent_endpoint.has_seen_gate())
        || host_key
            .as_deref()
            .is_some_and(|key| known_gate_hosts.contains(key));

    let Some(gate) = provider.probe_gate_for_switch(require_known_gate).await? else {
        return Ok(GatePreparation::Ready {
            shared_host_model: None,
        });
    };
    if let Some(key) = host_key {
        known_gate_hosts.insert(key);
    }

    // The loaded model may go by another name than the switcher's: the gate
    // lists its aliases, and `/v1/models` offers them.
    let serves_alias = gate.active_model.is_some()
        && !gate.switcher_models.is_empty()
        && !is_model_mismatch(&gate, &run_profile.model);
    if gate.serves(&run_profile.model) || serves_alias {
        if same_host
            && !run_profile
                .model
                .eq_ignore_ascii_case(&parent_profile.model)
        {
            parent_endpoint.mark_host_model_unknown();
        }
        return Ok(GatePreparation::Ready {
            shared_host_model: same_host.then(|| run_profile.model.clone()),
        });
    }
    if !gate.would_load(&run_profile.model) {
        if !gate.switcher_models.is_empty() {
            bail!(
                "llama-gate does not offer model '{}' (available: {})",
                run_profile.model,
                gate.switcher_models.join(", ")
            );
        }
        return Ok(GatePreparation::Ready {
            shared_host_model: None,
        });
    }

    if !wait_for_subagents(parent, run_profile, same_host, parent.plain).await? {
        return Ok(GatePreparation::Interrupted {
            on_parent_host: false,
        });
    }
    if same_host {
        parent_endpoint.mark_host_model_unknown();
    }
    let started = Instant::now();
    match await_gate_swap_with_label(
        &run_profile.model,
        "stop",
        provider.switch_model(&run_profile.model),
    )
    .await?
    {
        None => Ok(GatePreparation::Interrupted {
            on_parent_host: same_host,
        }),
        Some(Ok(moved)) => {
            if moved {
                say(&format!(
                    "Switched llama-gate to '{}' in {:.1}s",
                    run_profile.model,
                    started.elapsed().as_secs_f64()
                ));
            }
            Ok(GatePreparation::Ready {
                shared_host_model: same_host.then(|| run_profile.model.clone()),
            })
        }
        Some(Err(err)) => {
            Err(err).with_context(|| format!("llama-gate switch to '{}' failed", run_profile.model))
        }
    }
}

/// What may be running beside the chat when a panel starts.
pub(super) struct Background<'a> {
    pub(super) idle_work: &'a mut Option<IdleWorker>,
    pub(super) subagents: &'a SubagentManager,
}

pub(super) async fn run_panel_review(
    target: intake::Target,
    members: Vec<PanelMember>,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    background: Background<'_>,
) -> Result<()> {
    let Background {
        idle_work,
        subagents,
    } = background;
    ensure!(
        !members.is_empty(),
        "Select at least one model for /review --panel"
    );
    let resolved = resolve_members(&members, state)?;
    let distinct_profiles: BTreeSet<&str> = resolved.iter().map(|(p, _)| p.as_str()).collect();
    let multi_profile = distinct_profiles.len() > 1;
    let total = resolved.len();

    maintenance::stop(idle_work).await;
    let prep_msg = if total == 1 {
        format!("Reviewing {target} with {}", resolved[0].1.model)
    } else {
        format!("Reviewing {target} with {total} models")
    };
    tui_eprintln!();
    say(&prep_msg);
    let root = agent.workspace.root().to_path_buf();
    let gathered = tokio::task::spawn_blocking(move || intake::prepare(&root, &target)).await??;
    let (brief, prompt) = prepare_brief(&gathered, agent.workspace.root())?;
    let checkout = gathered
        .worktree
        .as_ref()
        .map(|worktree| worktree.workspace_root());

    let mut entries = Vec::with_capacity(total);
    let mut known_gate_hosts = HashSet::new();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    if total > 1 {
        say("Ctrl+C stops the panel and compares the reviews that are done");
    }

    let mut stopped = false;
    let mut last_shared_host_model: Option<String> = None;
    let mut parent_host_interrupted = false;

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
        tui_println!(
            "\n  {}  {}",
            theme::accent(&format!("Reviewer {} of {total}", index + 1)),
            theme::title(&ui::safe(&label))
        );

        let started = Instant::now();
        let approval = reviewer_approval(state, agent.approval);
        // Keep session grants isolated across endpoint boundaries (e.g. local
        // <-> cloud) since `drive_isolated` does not emit `PhaseRouted`.
        let mut isolated_permissions;
        let permissions = if agent.provider.can_reuse_transport(&profile) {
            &mut state.permissions
        } else {
            isolated_permissions = PermissionPolicy::from_config(&state.stack.config().permissions)
                .with_workspace_root(agent.workspace.root().to_path_buf());
            &mut isolated_permissions
        };
        let run = ReviewerRun {
            profile,
            call_id: format!("review_panel_{nonce}_{}", index + 1),
            title: format!("Review panel ({}/{}): {label}", index + 1, total),
            brief: &brief,
            prompt: &prompt,
            checkout: checkout.as_deref(),
            approval,
            plain,
        };
        // One reviewer that cannot run must not cost the others' reviews.
        let outcome = match run_reviewer(
            run,
            agent,
            store,
            permissions,
            subagents,
            &mut known_gate_hosts,
        )
        .await
        {
            Ok(result) => {
                stopped = result.interrupted;
                if result.parent_host_interrupted {
                    parent_host_interrupted = true;
                    last_shared_host_model = None;
                } else if let Some(model) = result.shared_host_model {
                    parent_host_interrupted = false;
                    last_shared_host_model = Some(model);
                }
                result.outcome
            }
            Err(error) => PanelOutcome::Failed(format!("{error:#}")),
        };
        let elapsed = started.elapsed();
        let time = panel::format_duration(elapsed);
        let (mark, result) = match &outcome {
            PanelOutcome::Accepted(report) => (
                theme::success("✓"),
                match report.findings.len() {
                    0 => "no findings".to_owned(),
                    1 => "1 finding".to_owned(),
                    count => format!("{count} findings"),
                },
            ),
            PanelOutcome::Incomplete(reason) => {
                (theme::warning("!"), format!("incomplete: {reason}"))
            }
            PanelOutcome::Failed(reason) => (theme::danger("✗"), format!("failed: {reason}")),
        };
        tui_eprintln!(
            "\n{}",
            ui::paragraph(
                &format!("  {mark} "),
                "    ",
                &format!("{label} · {result} · {time}"),
                theme::muted,
            )
        );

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
    let any_accepted = entries.iter().any(|entry| entry.report().is_some());
    let recorded = if !any_accepted {
        if stopped {
            tui_eprintln!(
                "  {} The review stopped before any reviewer finished.",
                theme::warning("!")
            );
        } else {
            let markdown = panel::render_markdown(&brief, &entries);
            if plain {
                tui_println!("\n{markdown}");
            } else {
                print_styled_comparison(&brief, &entries);
            }
        }
        Ok(())
    } else {
        let markdown = panel::render_markdown(&brief, &entries);
        let heatmap = build_review_heatmap(&brief, &entries);
        if !heatmap.is_empty() {
            builder::terminal::tui::set_review_heatmap(heatmap);
        }
        if plain {
            tui_println!("\n{markdown}");
        } else {
            print_styled_comparison(&brief, &entries);
        }
        let reviewers: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
        let note = if entries.len() == 1 {
            format!("/review of {} ({})", brief.label, reviewers[0])
        } else {
            format!(
                "Multi-model /review panel of {} ({})",
                brief.label,
                reviewers.join(", ")
            )
        };
        state.router.end_workflow();
        record_panel(store, &agent.session, note, markdown)
    };
    if parent_host_interrupted {
        agent.provider.mark_host_model_unknown();
        say(&format!(
            "The llama-gate switch was interrupted; your next message makes sure '{}' is loaded.",
            agent.profile.model
        ));
    } else if let Some(served) = last_shared_host_model
        && !served.eq_ignore_ascii_case(&agent.profile.model)
    {
        agent.provider.mark_host_model_unknown();
        say(&format!(
            "llama-gate is serving '{served}'; your next message switches back to '{}'.",
            agent.profile.model
        ));
    }
    if idle_work.is_none() {
        *idle_work = start_idle_work(agent, state);
    }
    recorded
}

/// Put the comparison into the conversation, so the user can follow up on it
/// ("fix consensus finding 1"). Like a message the user sends, it ends a turn
/// that was still open: every tool call of that turn gets its result first.
pub(super) fn record_panel(
    store: &mut Store,
    session: &str,
    note: String,
    comparison: String,
) -> Result<()> {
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
    approval: ApprovalMode,
    plain: bool,
}

struct ReviewerOutcome {
    outcome: PanelOutcome,
    interrupted: bool,
    shared_host_model: Option<String>,
    parent_host_interrupted: bool,
}

/// Prepare a profile for an isolated panel reviewer.
///
/// Panel reviewers run inside child sessions (`store.create_subagent`), which
/// cannot nest subagents, and must cite their own primary reads/searches in
/// `review_report`. Keep `auto_compact` and `todos` enabled for long reviews.
pub(super) fn reviewer_profile(mut profile: Profile) -> Profile {
    profile.pipeline.subagents = false;
    profile
}

/// Run one reviewer in a fresh session of its own under `agent`'s session.
///
/// Switches `llama-gate` to the reviewer's model before starting, runs under
/// [`reviewer_approval`]'s mode (while [`review::enter`] mechanically blocks
/// all file writes, patches, and worktree/write-capable subagents in every
/// mode), and records the subagent status cleanly in `store`.
async fn run_reviewer(
    run: ReviewerRun<'_>,
    agent: &Agent<Endpoint>,
    store: &mut Store,
    permissions: &mut PermissionPolicy,
    subagents: &SubagentManager,
    known_gate_hosts: &mut HashSet<String>,
) -> Result<ReviewerOutcome> {
    let started = Instant::now();
    let provider = agent
        .provider
        .child_for_profile(run.profile.clone())
        .context("Could not initialize the endpoint")?;

    let shared_host_model = match prepare_reviewer_gate(
        &provider,
        &run.profile,
        Parent {
            session: &agent.session,
            profile: &agent.profile,
            endpoint: &agent.provider,
            subagents,
            plain: run.plain,
        },
        known_gate_hosts,
    )
    .await?
    {
        GatePreparation::Interrupted { on_parent_host } => {
            return Ok(ReviewerOutcome {
                outcome: PanelOutcome::Incomplete(
                    "stopped with ctrl+c before its model was loaded".to_owned(),
                ),
                interrupted: true,
                shared_host_model: None,
                parent_host_interrupted: on_parent_host,
            });
        }
        GatePreparation::Ready { shared_host_model } => shared_host_model,
    };

    let workspace = match run.checkout {
        Some(path) => agent.workspace.child_at(path)?,
        None => agent.workspace.clone(),
    };
    let session = store
        .create_subagent(
            &agent.session,
            &run.call_id,
            &run.title,
            builder_app::agent::SYSTEM_WITHOUT_SUBAGENTS,
        )
        .context("Could not create the review session")?;
    let mut reviewer = Agent::new(
        provider,
        reviewer_profile(run.profile),
        workspace,
        session.clone(),
        run.approval,
        agent.max_rounds,
    );
    // The workspace is already the detached checkout when there is one, so
    // `enter` attaches the brief (which mechanically refuses all file writes in
    // every approval mode).
    let (report, driven) = match review::enter(&mut reviewer, run.brief.clone(), None) {
        Ok(saved) => {
            let mode = builder::terminal::FrontendMode::resolve(!run.plain, run.plain);
            let driven = match reviewer.submit(store, run.prompt) {
                Ok(()) => drive_isolated(&mut reviewer, store, mode, permissions).await,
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
    Ok(ReviewerOutcome {
        outcome,
        interrupted,
        shared_host_model,
        parent_host_interrupted: false,
    })
}

/// A muted line about the review itself, indented like everything around it.
fn say(text: &str) {
    tui_eprintln!("{}", ui::paragraph("  ", "  ", text, theme::muted));
}

pub(super) fn prepare_brief(
    gathered: &intake::Intake,
    workspace_root: &Path,
) -> Result<(Brief, String)> {
    let mut notices = Vec::new();
    let items = checklist::items(workspace_root, derive::items(&gathered.diff), &mut notices)?;
    for notice in notices {
        let mark = format!("  {} ", theme::warning("!"));
        tui_eprintln!("{}", ui::paragraph(&mark, "    ", &notice, str::to_owned));
    }
    let counts = |source| items.iter().filter(|item| item.source == source).count();
    let sources = [
        (counts(review::Source::Builtin), "built in".to_owned()),
        (
            counts(review::Source::Project),
            format!("from {}", checklist::PROJECT_FILE),
        ),
        (counts(review::Source::Diff), "from the diff".to_owned()),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, source)| format!("{count} {source}"))
    .collect::<Vec<_>>()
    .join(", ");
    say(&format!("Checklist: {} items ({sources})", items.len()));
    if let Some(worktree) = &gathered.worktree {
        say(&format!("Checked out in {}", worktree.path().display()));
    }
    let brief = Brief {
        label: gathered.label.clone(),
        items,
    };
    let prompt = brief.prompt(gathered, DIFF_BYTES);
    Ok((brief, prompt))
}

/// Convert `/review --panel` consensus & unique findings into per-file/line
/// Consensus Diff Heatmap markers for inline diff cards.
pub(super) fn build_review_heatmap(
    brief: &Brief,
    entries: &[PanelEntry],
) -> Vec<builder::terminal::tui::state::ReviewHeatMarker> {
    let total_reviewers = entries.iter().filter(|e| e.report().is_some()).count();
    if total_reviewers == 0 {
        return Vec::new();
    }
    let analysis = panel::analyze(brief, entries);
    let mut markers = Vec::new();

    for group in &analysis.consensus {
        let Some(lead) = group.members.first() else {
            continue;
        };
        let mut distinct = HashSet::new();
        for m in &group.members {
            distinct.insert(m.reviewer_index);
        }
        if let Some((path, line)) = parse_finding_location(&lead.finding.location) {
            markers.push(builder::terminal::tui::state::ReviewHeatMarker {
                path,
                line,
                reviewers_flagged: distinct.len(),
                reviewers_total: total_reviewers,
                severity: lead.finding.severity.label().to_owned(),
                summary: lead.finding.title.clone(),
            });
        }
    }
    for item in &analysis.unique {
        if let Some((path, line)) = parse_finding_location(&item.finding.location) {
            markers.push(builder::terminal::tui::state::ReviewHeatMarker {
                path,
                line,
                reviewers_flagged: 1,
                reviewers_total: total_reviewers,
                severity: item.finding.severity.label().to_owned(),
                summary: item.finding.title.clone(),
            });
        }
    }
    markers
}

fn parse_finding_location(raw: &str) -> Option<(String, Option<usize>)> {
    let trimmed = raw.trim().trim_matches('`');
    if trimmed.is_empty() {
        return None;
    }
    let token = trimmed.split_whitespace().next().unwrap_or(trimmed);
    let (path, rest) = match token.split_once(':') {
        Some((p, r)) => (p, Some(r)),
        None => (token, None),
    };
    let path = path.trim_start_matches("./").trim();
    if path.is_empty() {
        return None;
    }
    let line = rest.and_then(|r| {
        let digits: String = r.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<usize>().ok()
    });
    Some((path.to_owned(), line))
}
