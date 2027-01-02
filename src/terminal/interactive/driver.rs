use super::{
    TerminalSession,
    permissions::{PermissionPolicy, Refusal, TerminalPolicy, prompt_subagent_approval},
    start_idle_work,
};
use anyhow::{Result, ensure};
use builder::presentation::authorize_approval;
use builder::terminal::{
    FrontendMode,
    input::{close_turn_palette, toggle_turn_palette, type_ahead},
    tui, ui,
};
use builder_app::maintenance::{self, IdleWorker};
use builder_app::{
    agent::{
        Agent, AgentEvent, Approval, ApprovalMode, MacroPhaseRouter, RunOptions, SubagentManager,
        pending, permissions::PolicyDecision,
    },
    session,
};
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::session::JournalRepository;
use builder_provider::Endpoint;
use builder_store::Store;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub(super) async fn drive_foreground(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    mode: FrontendMode,
    state: &mut session::Session,
    idle_work: &mut Option<IdleWorker>,
    subagents: Option<Arc<SubagentManager>>,
) -> Result<()> {
    maintenance::stop(idle_work).await;
    let result = drive_session(agent, store, mode, state, subagents).await;
    maintenance::reap(idle_work);
    // A `/review` runs in a checkout it removes when it ends: background
    // upkeep starts again once the session is back in the user's checkout.
    if idle_work.is_none()
        && agent.review.is_none()
        && store
            .messages(&agent.session)
            .is_ok_and(|messages| !pending(&messages))
    {
        *idle_work = start_idle_work(agent, state);
    }
    result
}

/// Drive the session's run to its end, then bring the session into line with
/// where its routing left the agent ([`session::Session::sync_after_run`]) and
/// show what it had to say.
pub(super) async fn drive_session(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    mode: FrontendMode,
    state: &mut session::Session,
    subagents: Option<Arc<SubagentManager>>,
) -> Result<()> {
    let switches_before = state.router.profile_switches();
    let (router, permissions) = (&mut state.router, &mut state.permissions);
    let result = drive_with_options(agent, store, mode, permissions, Some(router), subagents).await;
    state.sync_after_run(agent, store, switches_before).await;
    state.tell();
    result
}

/// Ctrl+C stopped the response. The turn is saved as it stood.
#[derive(Debug)]
pub(super) struct Paused;

impl std::fmt::Display for Paused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Paused. Send a follow-up to change direction, /retry to continue, /cancel to end the response, or /rewind to edit your previous message.")
    }
}

impl std::error::Error for Paused {}

/// Set when the user presses Ctrl+C at a prompt, where no signal arrives.
#[derive(Default)]
struct PauseRequest {
    asked: AtomicBool,
    wake: tokio::sync::Notify,
}

impl PauseRequest {
    fn ask(&self) {
        self.asked.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    fn is_asked(&self) -> bool {
        self.asked.load(Ordering::Acquire)
    }
}

/// Drive an isolated child agent (such as one reviewer inside `/review --panel`)
/// without macro-phase routing or background subagents. Ctrl+C ends it with
/// [`Paused`].
pub(super) async fn drive_isolated(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    mode: FrontendMode,
    permissions: &mut PermissionPolicy,
) -> Result<()> {
    drive_with_options(agent, store, mode, permissions, None, None).await
}

async fn drive_with_options(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    mode: FrontendMode,
    permissions: &mut PermissionPolicy,
    router: Option<&mut MacroPhaseRouter>,
    subagents: Option<Arc<SubagentManager>>,
) -> Result<()> {
    let interactive = mode.is_interactive();
    let plain = mode.is_plain();
    let tui_mode = mode.is_tui();
    // Without a router this is a panel's reviewer, under the panel's heading.
    let renderer = std::cell::RefCell::new(if router.is_some() {
        ui::Renderer::for_mode(mode)
    } else {
        ui::Renderer::headed_for_mode(mode)
    });
    // The approval callback and the event callback both need the policy; they
    // never run inside one another.
    let permissions = std::cell::RefCell::new(permissions);
    let pause = Arc::new(PauseRequest::default());
    let approval_mode = agent.approval;
    let mut interrupted = false;
    let subagents_for_poll = subagents.clone();
    let parent_session = agent.session.clone();
    if interactive {
        // The panels under the composer show this turn, not the last one.
        ui::timeline::clear_session_timeline();
        ui::subagent_dock::drop_finished();
    }
    if tui_mode {
        tui::start_turn();
    }
    let result = {
        let mut emit = |event: AgentEvent| {
            permissions.borrow_mut().end_grants_on(&event);
            if tui_mode {
                tui::on_agent_event(event);
            } else {
                renderer.borrow_mut().event(event);
            }
        };
        let mut approve = |approval: &Approval<'_>| {
            // Ctrl+C at one prompt answers every other call of the round.
            if pause.is_asked() {
                return false;
            }
            let prompts = will_prompt(&permissions.borrow(), approval_mode, approval);
            if prompts && !tui_mode {
                renderer.borrow_mut().suspend();
                renderer.borrow_mut().pause_progress();
            }
            let refusal = std::cell::RefCell::new(Refusal::default());
            let answer = authorize_approval(
                &mut permissions.borrow_mut(),
                approval_mode,
                approval,
                |permissions, approval, reason| {
                    if let Some(reason) = reason {
                        // The prompt that follows shows the call; this says why it
                        // is being asked about.
                        tui::out::eprintln(ui::reveal(&format!("Asking because {reason}.")));
                    }
                    permissions.ask_interactive_approval(approval, plain, &mut refusal.borrow_mut())
                },
            );
            let Refusal {
                feedback,
                pause: paused,
            } = refusal.into_inner();
            if let Some(feedback) = feedback {
                approval.explain_refusal(feedback);
            }
            if paused {
                pause.ask();
            }
            if prompts && !tui_mode {
                renderer.borrow_mut().resume();
            }
            answer
        };
        let task = agent.run_with_options(
            store,
            &mut emit,
            &mut approve,
            RunOptions { router, subagents },
        );
        tokio::pin!(task);
        let mut frames = tokio::time::interval(std::time::Duration::from_millis(16));
        frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_subagent_version: Option<u64> = None;
        let mut last_subagent_poll = std::time::Instant::now();
        let mut last_tui_tick = std::time::Instant::now();
        // One listener for the whole turn: with a new one for each frame, a
        // Ctrl+C that arrived together with a frame was lost.
        let interrupt = tokio::signal::ctrl_c();
        tokio::pin!(interrupt);
        loop {
            tokio::select! {
                // In this order, so Ctrl+C is listened for before the turn starts.
                biased;
                signal = &mut interrupt => {
                    signal?;
                    interrupted = true;
                    break Err(Paused.into());
                }
                () = pause.wake.notified() => {
                    interrupted = true;
                    break Err(Paused.into());
                }
                result = &mut task => break result,
                _ = frames.tick(), if interactive => {
                    if !tui_mode {
                        renderer.borrow_mut().flush();
                    }
                    if tui_mode
                        && let Some(manager) = &subagents_for_poll
                    {
                        let ver = manager.version();
                        let active = manager.active_count(Some(&parent_session)) > 0;
                        if last_subagent_version != Some(ver)
                            || (active
                                && last_subagent_poll.elapsed()
                                    >= std::time::Duration::from_millis(100))
                        {
                            last_subagent_version = Some(ver);
                            last_subagent_poll = std::time::Instant::now();
                            let rows: Vec<_> = manager
                                .snapshots_for_parent(&parent_session)
                                .into_iter()
                                .map(super::tasks::snapshot_to_row)
                                .collect();
                            let slots = super::tasks::slot_summary_rows(manager);
                            ui::subagent_dock::sync_slot_summary(&slots);
                            ui::subagent_dock::sync_panel_rows(&rows);
                            tui::tick_turn();
                        }
                    }
                    if tui_mode {
                        let polled = poll_tui_turn_events();
                        if polled.toggle_panel {
                            ui::subagent_dock::toggle_session_collapsed();
                            last_subagent_version = None;
                            tui::tick_turn();
                        }
                        if polled.interrupt {
                            interrupted = true;
                            break Err(Paused.into());
                        }
                        let tick_cadence =
                            if ui::fx::reduced_motion() || !console::colors_enabled() {
                                std::time::Duration::from_millis(80)
                            } else {
                                std::time::Duration::from_millis(16)
                            };
                        if last_tui_tick.elapsed() >= tick_cadence {
                            last_tui_tick = std::time::Instant::now();
                            tui::tick_turn();
                        }
                    }
                    if let Some(manager) = &subagents_for_poll
                        && let Some(req) = manager.take_approval(Some(&parent_session))
                        && !req.is_cancelled()
                    {
                        if !tui_mode {
                            renderer.borrow_mut().suspend();
                            renderer.borrow_mut().pause_progress();
                        }
                        let mut refusal = Refusal::default();
                        let allowed = prompt_subagent_approval(&req, plain, &mut refusal);
                        if !tui_mode {
                            renderer.borrow_mut().resume();
                        }
                        let _ = req.respond(allowed);
                        if refusal.pause {
                            interrupted = true;
                            break Err(Paused.into());
                        }
                    }
                }
            }
        }
    };
    if tui_mode && let Some(manager) = &subagents_for_poll {
        let rows: Vec<_> = manager
            .snapshots_for_parent(&parent_session)
            .into_iter()
            .map(super::tasks::snapshot_to_row)
            .collect();
        let slots = super::tasks::slot_summary_rows(manager);
        ui::subagent_dock::sync_slot_summary(&slots);
        ui::subagent_dock::sync_panel_rows(&rows);
    }
    if interactive {
        ui::subagent_dock::end_calls();
    }
    if tui_mode {
        tui::finish_turn(interrupted);
    } else {
        renderer.borrow_mut().finish();
    }
    if interrupted {
        store.interrupt_attempts(&agent.session)?;
    }
    result?;
    ensure_complete(agent, store, interactive)
}

/// An error unless the task that just ended may count as done: see
/// [`builder_app::agent::completion::Assessment::requires_attention`]. What
/// failed along the way without deciding it is said on stderr.
pub(super) fn ensure_complete(
    agent: &Agent<Endpoint>,
    store: &Store,
    interactive: bool,
) -> Result<()> {
    let assessment = builder_app::agent::completion::assess_in_detail(
        store,
        &agent.session,
        &agent.workspace,
        &agent.profile.pipeline,
    )?;
    let note = assessment.note();
    ensure!(
        !assessment.requires_attention(interactive),
        "Task {} ended with {:?}{}; review the result before treating it as complete",
        agent.session.chars().take(8).collect::<String>(),
        assessment.outcome,
        note.as_deref()
            .map(|note| format!(": {note}"))
            .unwrap_or_default()
    );
    if let Some(note) = note {
        if tui::is_active() {
            tui::out::warning(format!("! {note}"));
        } else {
            // The interactive footer has already left a blank line.
            let gap = if interactive { "" } else { "\n" };
            eprintln!(
                "{gap}{}",
                ui::paragraph("  ! ", "    ", &note, ui::theme::warning)
            );
        }
    }
    Ok(())
}

#[derive(Default)]
struct TuiTurnPoll {
    interrupt: bool,
    toggle_panel: bool,
    typeahead_changed: bool,
}

/// Drain non-blocking crossterm events while a turn is running inside the
/// full-screen Ratatui workspace (scroll, sidebar/panel toggle, Esc/Ctrl+C
/// pause, and type-ahead prompt queueing).
fn poll_tui_turn_events() -> TuiTurnPoll {
    let mut out = TuiTurnPoll::default();
    let mut repaint = false;
    while tui::events::poll(Duration::ZERO).unwrap_or(false) {
        let ev = match tui::events::read() {
            Ok(Some(ev)) => ev,
            Ok(None) => continue,
            Err(_) => break,
        };
        match &ev {
            Event::Mouse(mouse) => {
                if let Some(target) = tui::handle_mouse(*mouse) {
                    match target {
                        tui::state::ClickTarget::TogglePalette => {
                            toggle_turn_palette();
                            out.typeahead_changed = true;
                        }
                        tui::state::ClickTarget::ToggleTools => {
                            ui::timeline::toggle_session_collapsed();
                            tui::tick_turn();
                        }
                        tui::state::ClickTarget::ToggleAgents => {
                            out.toggle_panel = true;
                        }
                        tui::state::ClickTarget::SidebarFile(idx) => {
                            if let Some(path) = tui::modified_file_path(idx) {
                                let _ = builder::terminal::input::clipboard::write_osc_52(&path);
                                tui::set_toast(format!("✓ Copied {path}"));
                            }
                        }
                        _ => {}
                    }
                }
                repaint = true;
            }
            Event::Resize(_, _) => {
                tui::force_redraw();
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Esc => {
                        if close_turn_palette() {
                            out.typeahead_changed = true;
                        } else {
                            out.interrupt = true;
                            break;
                        }
                    }
                    KeyCode::Char('c' | 'C') if ctrl => {
                        if close_turn_palette() {
                            out.typeahead_changed = true;
                        } else {
                            out.interrupt = true;
                            break;
                        }
                    }
                    KeyCode::Char('k' | 'K') if ctrl => {
                        toggle_turn_palette();
                        out.typeahead_changed = true;
                    }
                    KeyCode::PageUp => {
                        tui::scroll_up(10);
                        repaint = true;
                    }
                    KeyCode::PageDown => {
                        tui::scroll_down(10);
                        repaint = true;
                    }
                    KeyCode::Char('b' | 'B') if ctrl => tui::toggle_sidebar(),
                    KeyCode::Char('t' | 'T') if ctrl => out.toggle_panel = true,
                    KeyCode::Char('o' | 'O') if ctrl => {
                        ui::timeline::toggle_session_collapsed();
                        tui::tick_turn();
                    }
                    KeyCode::Char(']' | '5') if ctrl => {
                        tui::toggle_split_diff();
                    }
                    _ => {
                        out.typeahead_changed = true;
                        type_ahead(&ev);
                    }
                }
            }
            Event::Paste(_) => {
                out.typeahead_changed = true;
                type_ahead(&ev);
            }
            _ => {}
        }
    }
    if out.typeahead_changed {
        tui::sync_turn_typeahead();
    }
    if repaint {
        tui::redraw();
    }
    out
}

/// Handle the input that is waiting outside a turn, and tell whether it asked
/// to stop.
pub(super) fn poll_full_screen() -> bool {
    let polled = poll_tui_turn_events();
    if polled.toggle_panel {
        ui::subagent_dock::toggle_session_collapsed();
    }
    polled.interrupt
}

fn will_prompt(
    permissions: &PermissionPolicy,
    mode: ApprovalMode,
    approval: &Approval<'_>,
) -> bool {
    approval.ask_reason.is_some()
        || permissions.evaluate(mode, approval.action) == PolicyDecision::Prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::agent::ApprovalMode;
    use builder_app::agent::permissions::ApprovalChoice;
    use builder_config::PermissionsConfig;
    use builder_tools::Action;

    /// The agent says whether a `[permissions]` ask applies; `authorize_approval`
    /// sends an asked call straight to the prompt (bypassing grants) and routes
    /// everything else through the policy.
    #[test]
    fn an_asked_call_goes_to_the_ask_prompt_and_any_other_to_the_policy() {
        let shell = Action::Shell {
            command: "git push".into(),
            timeout_secs: None,
        };
        let mut policy = PermissionPolicy::from_config(&PermissionsConfig::default());
        let approval = Approval::new(&shell, Some("a rule"));
        let mut seen_reason = None;
        let answer = authorize_approval(
            &mut policy,
            ApprovalMode::Trust,
            &approval,
            |_, _, reason| {
                seen_reason = reason.map(str::to_owned);
                true
            },
        );
        assert_eq!(seen_reason.as_deref(), Some("a rule"));
        assert!(answer);

        let auto_allowed = authorize_approval(
            &mut policy,
            ApprovalMode::Trust,
            &Approval::new(&shell, None),
            |_, _, _| panic!("Trust mode should allow without prompting"),
        );
        assert!(auto_allowed);
    }

    #[test]
    fn a_session_grant_does_not_answer_a_configured_ask() {
        let shell = Action::Shell {
            command: "git push".into(),
            timeout_secs: None,
        };
        let mut policy = PermissionPolicy::from_config(&PermissionsConfig::default());
        policy.authorize_with(ApprovalMode::Ask, &shell, |_, _| ApprovalChoice::Prefix);
        assert!(
            policy.authorize_with(ApprovalMode::Ask, &shell, |_, _| {
                panic!("a grant covers it")
            }),
            "granted"
        );
        let mut prompted = false;
        let approval = Approval::new(&shell, Some("a rule"));
        authorize_approval(
            &mut policy,
            ApprovalMode::Ask,
            &approval,
            |policy, approval, reason| {
                assert_eq!(reason, Some("a rule"));
                policy.ask_with(approval.action, |_, _| {
                    prompted = true;
                    ApprovalChoice::No
                })
            },
        );
        assert!(prompted, "the user was not asked");
    }

    #[test]
    fn will_prompt_matches_policy_and_ask_rules() {
        let policy = PermissionPolicy::from_config(&PermissionsConfig::default());
        let read = Action::ReadFile {
            path: "src/lib.rs".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        };
        let shell = Action::Shell {
            command: "git status".into(),
            timeout_secs: None,
        };
        assert!(!will_prompt(
            &policy,
            ApprovalMode::Ask,
            &Approval::new(&read, None)
        ));
        assert!(!will_prompt(
            &policy,
            ApprovalMode::Trust,
            &Approval::new(&shell, None)
        ));
        assert!(will_prompt(
            &policy,
            ApprovalMode::Ask,
            &Approval::new(&shell, None)
        ));
        assert!(will_prompt(
            &policy,
            ApprovalMode::Trust,
            &Approval::new(&shell, Some("ask rule"))
        ));
    }
}
