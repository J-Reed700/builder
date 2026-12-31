use super::{
    TerminalSession,
    ask_user::QuestionInterrupted,
    permissions::{PermissionPolicy, Refusal, TerminalPolicy, prompt_subagent_approval},
    start_idle_work,
};
use anyhow::{Result, ensure};
use builder::terminal::{
    input::{close_turn_palette, toggle_turn_palette, type_ahead},
    tui, ui,
};
use builder_app::maintenance::{self, IdleWorker};
use builder_app::{
    agent::{
        Agent, AgentEvent, Approval, ApprovalMode, MacroPhaseRouter, RunOptions, SubagentManager,
        UserQuestionHandler, pending, permissions::PolicyDecision,
    },
    session,
};
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::session::JournalRepository;
use builder_provider::Endpoint;
use builder_store::Store;
use builder_tools::Action;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::{
    io::{self, IsTerminal},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub(super) async fn drive_foreground(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    plain: bool,
    state: &mut session::Session,
    idle_work: &mut Option<IdleWorker>,
    subagents: Option<Arc<SubagentManager>>,
) -> Result<()> {
    maintenance::stop(idle_work).await;
    let result = drive_session(agent, store, interactive, plain, state, subagents).await;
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
    interactive: bool,
    plain: bool,
    state: &mut session::Session,
    subagents: Option<Arc<SubagentManager>>,
) -> Result<()> {
    let switches_before = state.router.profile_switches();
    let (router, permissions) = (&mut state.router, &mut state.permissions);
    let result = drive_with_options(
        agent,
        store,
        interactive,
        plain,
        permissions,
        Some(router),
        subagents,
    )
    .await;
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
    interactive: bool,
    permissions: &mut PermissionPolicy,
) -> Result<()> {
    drive_with_options(
        agent,
        store,
        interactive,
        !interactive,
        permissions,
        None,
        None,
    )
    .await
}

async fn drive_with_options(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    plain: bool,
    permissions: &mut PermissionPolicy,
    router: Option<&mut MacroPhaseRouter>,
    subagents: Option<Arc<SubagentManager>>,
) -> Result<()> {
    let tui_mode = interactive && !plain && tui::is_active();
    // Without a router this is a panel's reviewer, under the panel's heading.
    let renderer = std::cell::RefCell::new(if router.is_some() {
        ui::Renderer::new(interactive && !tui_mode)
    } else {
        ui::Renderer::headed(interactive && !tui_mode)
    });
    // The approval callback and the event callback both need the policy; they
    // never run inside one another.
    let permissions = std::cell::RefCell::new(permissions);
    // Allow standalone `Esc` to pause interactive (non-plain) runs alongside
    // Ctrl+C without disabling output post-processing (OPOST) or SIGINT
    // delivery (ISIG), and suspend it cleanly while approval prompts or
    // `ask_user` read stdin. When full-screen TUI mode is active, the TUI
    // already owns crossterm raw mode directly.
    let esc_guard = Arc::new(std::sync::Mutex::new(EscInterruptGuard::enter(
        interactive && !plain && !tui_mode,
    )));
    let esc_owner = EscGuardOwner(Arc::clone(&esc_guard));
    let pause = Arc::new(PauseRequest::default());
    let saved_question_handler = if interactive && !plain && !tui_mode {
        let original = agent.question_handler.clone();
        if let Some(inner) = original.clone() {
            agent.set_question_handler(Some(Arc::new(SuspendingQuestionHandler {
                inner,
                esc_guard: Arc::clone(&esc_guard),
                pause: Arc::clone(&pause),
            })));
        }
        Some(original)
    } else {
        None
    };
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
                esc_guard
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .suspend();
            }
            let refusal = std::cell::RefCell::new(Refusal::default());
            let answer = dispatch_approval(
                &mut permissions.borrow_mut(),
                approval,
                |permissions, _action, reason| {
                    // The prompt that follows shows the call; this says why it
                    // is being asked about.
                    tui::out::eprintln(ui::reveal(&format!("Asking because {reason}.")));
                    permissions.ask_interactive_approval(approval, plain, &mut refusal.borrow_mut())
                },
                |permissions, _action| {
                    permissions.authorize_interactive_approval(
                        approval_mode,
                        approval,
                        plain,
                        &mut refusal.borrow_mut(),
                    )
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
                esc_guard.lock().unwrap_or_else(|e| e.into_inner()).resume();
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
                    if let Some(manager) = &subagents_for_poll {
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
                            if tui_mode {
                                ui::subagent_dock::sync_slot_summary(&slots);
                                ui::subagent_dock::sync_panel_rows(&rows);
                                tui::tick_turn();
                            } else {
                                renderer.borrow_mut().sync_manager_snapshots(&rows, &slots);
                            }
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
                        if last_tui_tick.elapsed() >= std::time::Duration::from_millis(80) {
                            last_tui_tick = std::time::Instant::now();
                            tui::tick_turn();
                        }
                    } else {
                        let typed = esc_guard
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .poll_interrupt();
                        for queued in typed.queued {
                            let preview = ui::safe(&queued.split_whitespace().collect::<Vec<_>>().join(" "));
                            renderer.borrow_mut().notice(&format!("↳ Queued: {preview} · next turn"));
                        }
                        if typed.toggle_panel {
                            ui::subagent_dock::toggle_session_collapsed();
                            last_subagent_version = None;
                        }
                        if typed.interrupt {
                            interrupted = true;
                            break Err(Paused.into());
                        }
                    }
                    if let Some(manager) = &subagents_for_poll
                        && let Some(req) = manager.take_approval(Some(&parent_session))
                        && !req.is_cancelled()
                    {
                        if !tui_mode {
                            renderer.borrow_mut().suspend();
                            renderer.borrow_mut().pause_progress();
                            esc_guard.lock().unwrap_or_else(|e| e.into_inner()).suspend();
                        }
                        let mut refusal = Refusal::default();
                        let allowed = prompt_subagent_approval(&req, plain, &mut refusal);
                        if !tui_mode {
                            esc_guard.lock().unwrap_or_else(|e| e.into_inner()).resume();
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
    if let Some(original) = saved_question_handler {
        agent.set_question_handler(original);
    }
    if interactive && let Some(manager) = &subagents_for_poll {
        let rows: Vec<_> = manager
            .snapshots_for_parent(&parent_session)
            .into_iter()
            .map(super::tasks::snapshot_to_row)
            .collect();
        let slots = super::tasks::slot_summary_rows(manager);
        if tui_mode {
            ui::subagent_dock::sync_slot_summary(&slots);
            ui::subagent_dock::sync_panel_rows(&rows);
        } else {
            renderer.borrow_mut().sync_manager_snapshots(&rows, &slots);
        }
    }
    if interactive {
        ui::subagent_dock::end_calls();
    }
    if tui_mode {
        tui::finish_turn(interrupted);
    } else {
        renderer.borrow_mut().finish();
    }
    // After the last of the answer, which its control codes would split.
    drop(esc_owner);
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

/// Answer one call the agent put to the user. The agent decided at admission
/// whether a `[permissions]` ask applies ([`Approval::ask_reason`]), and that is not
/// judged again here: a configured ask is put to the user whatever the grants
/// say, and any other call is authorized by the policy: grants, allow entries
/// and the approval mode. `ask` and `authorize` are the terminal prompts, so a
/// test can stand in for them.
fn dispatch_approval(
    permissions: &mut PermissionPolicy,
    approval: &Approval<'_>,
    ask: impl FnOnce(&mut PermissionPolicy, &Action, &str) -> bool,
    authorize: impl FnOnce(&mut PermissionPolicy, &Action) -> bool,
) -> bool {
    if let Some(reason) = approval.ask_reason {
        ask(permissions, approval.action, reason)
    } else {
        authorize(permissions, approval.action)
    }
}

fn will_prompt(
    permissions: &PermissionPolicy,
    mode: ApprovalMode,
    approval: &Approval<'_>,
) -> bool {
    approval.ask_reason.is_some()
        || permissions.evaluate(mode, approval.action) == PolicyDecision::Prompt
}

fn should_enable_esc_interrupt(
    interactive: bool,
    term: Option<&str>,
    stdin_tty: bool,
    stdout_tty: bool,
) -> bool {
    interactive && term != Some("dumb") && stdin_tty && stdout_tty
}

/// Safe cbreak-mode listener for standalone `Esc` interrupts during streaming
/// runs. Keeps `OPOST` (so `println!`/`eprintln!` never staircase) and `ISIG`
/// (so `Ctrl+C` still delivers `SIGINT`), suspends cleanly around approval
/// prompts, and restores the terminal on drop.
struct EscInterruptGuard {
    enabled: bool,
    active: bool,
    #[cfg(unix)]
    saved_stty: Option<String>,
}

impl EscInterruptGuard {
    fn disable_and_restore(&mut self) {
        self.suspend();
        self.enabled = false;
    }

    fn enter(interactive: bool) -> Self {
        let enabled = should_enable_esc_interrupt(
            interactive,
            std::env::var("TERM").ok().as_deref(),
            io::stdin().is_terminal(),
            io::stdout().is_terminal(),
        );
        if !enabled {
            return Self {
                enabled: false,
                active: false,
                #[cfg(unix)]
                saved_stty: None,
            };
        }
        #[cfg(unix)]
        {
            let saved = read_stty_state();
            let active = saved.is_some() && apply_cbreak();
            if active {
                mark_pastes(true);
            }
            Self {
                enabled: active,
                active,
                saved_stty: saved,
            }
        }
        #[cfg(not(unix))]
        {
            mark_pastes(true);
            Self {
                enabled: true,
                active: true,
            }
        }
    }

    fn suspend(&mut self) {
        if !self.active {
            return;
        }
        // A prompt that follows ignores what was typed before it.
        self.poll_interrupt();
        self.active = false;
        mark_pastes(false);
        #[cfg(unix)]
        if let Some(state) = &self.saved_stty {
            restore_stty_state(state);
        }
    }

    fn resume(&mut self) {
        if !self.enabled || self.active {
            return;
        }
        #[cfg(unix)]
        if self.saved_stty.is_some() {
            self.active = apply_cbreak();
        }
        #[cfg(not(unix))]
        {
            self.active = true;
        }
        if self.active {
            mark_pastes(true);
        }
    }

    /// Whether the user asked to stop, plus any mid-stream prompts committed
    /// with `Enter`. What else they typed stays in the partial draft.
    fn poll_interrupt(&self) -> TypedOutcome {
        if self.active {
            read_typed(&mut TerminalKeys)
        } else {
            TypedOutcome::default()
        }
    }
}

/// Have the terminal say what is pasted, so that the lines of a paste are one
/// prompt rather than one each.
fn mark_pastes(on: bool) {
    let _ = if on {
        crossterm::execute!(io::stdout(), event::EnableBracketedPaste)
    } else {
        crossterm::execute!(io::stdout(), event::DisableBracketedPaste)
    };
}

#[derive(Default)]
struct TypedOutcome {
    interrupt: bool,
    /// Ctrl+T, which collapses or expands the subagent panel.
    toggle_panel: bool,
    queued: Vec<String>,
}

/// Where typed keys come from.
trait Keys {
    /// The next one, if it arrives within `wait`.
    fn next(&mut self, wait: Duration) -> Option<Event>;
}

struct TerminalKeys;

impl Keys for TerminalKeys {
    fn next(&mut self, wait: Duration) -> Option<Event> {
        event::poll(wait)
            .unwrap_or(false)
            .then(|| event::read().ok())
            .flatten()
    }
}

/// How long the rest of a key's escape sequence may take to follow its Esc.
const ESCAPE_GAP: Duration = Duration::from_millis(50);

/// Take in what was typed; `interrupt` is `true` at Ctrl+C or a press of Esc alone.
fn read_typed(keys: &mut impl Keys) -> TypedOutcome {
    let mut outcome = TypedOutcome::default();
    while let Some(event) = keys.next(Duration::ZERO) {
        if is_ctrl_t(&event) {
            outcome.toggle_panel = !outcome.toggle_panel;
        } else if !is_interrupt_event(&event) {
            if let Some(queued) = type_ahead(&event) {
                outcome.queued.push(queued);
            }
        } else if !is_escape(&event) || !skip_escape_sequence(keys) {
            outcome.interrupt = true;
            return outcome;
        }
    }
    outcome
}

fn is_ctrl_t(event: &Event) -> bool {
    matches!(event, Event::Key(key)
        if key.code == KeyCode::Char('t')
            && key.modifiers == KeyModifiers::CONTROL
            && key.kind != KeyEventKind::Release)
}

fn is_escape(event: &Event) -> bool {
    matches!(event, Event::Key(key) if key.code == KeyCode::Esc)
}

/// An arrow or Alt key can arrive in two reads, its Esc first: take in the
/// rest. `false` when nothing follows, so it was the Esc key.
fn skip_escape_sequence(keys: &mut impl Keys) -> bool {
    let mut next = || match keys.next(ESCAPE_GAP) {
        Some(Event::Key(KeyEvent {
            code: KeyCode::Char(c),
            ..
        })) => Some(c),
        _ => None,
    };
    match next() {
        Some('[') => while next().is_some_and(|c| !('@'..='~').contains(&c)) {},
        Some('O') => {
            next();
        }
        // Alt and a letter.
        Some(_) => {}
        None => return false,
    }
    true
}

impl Drop for EscInterruptGuard {
    fn drop(&mut self) {
        self.suspend();
    }
}

/// Ensures [`EscInterruptGuard`] restores terminal settings as soon as
/// [`drive_with_options`] exits or is cancelled, even while a wrapped
/// [`UserQuestionHandler`] holds an `Arc` handle.
struct EscGuardOwner(Arc<std::sync::Mutex<EscInterruptGuard>>);

impl Drop for EscGuardOwner {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .disable_and_restore();
    }
}

/// Suspends [`EscInterruptGuard`] (restoring cooked line-editing + echo) while
/// `ask_user` reads clarification responses from stdin, and resumes it on
/// return or panic.
struct SuspendingQuestionHandler {
    inner: Arc<dyn UserQuestionHandler>,
    esc_guard: Arc<std::sync::Mutex<EscInterruptGuard>>,
    pause: Arc<PauseRequest>,
}

impl UserQuestionHandler for SuspendingQuestionHandler {
    fn ask_user(
        &self,
        questions: &[builder_tools::UserQuestion],
    ) -> Result<Vec<builder_tools::UserQuestionAnswer>> {
        struct ResumeGuard<'a>(&'a std::sync::Mutex<EscInterruptGuard>);
        impl Drop for ResumeGuard<'_> {
            fn drop(&mut self) {
                self.0.lock().unwrap_or_else(|e| e.into_inner()).resume();
            }
        }
        self.esc_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suspend();
        let _resume = ResumeGuard(&self.esc_guard);
        let answers = self.inner.ask_user(questions);
        if answers
            .as_ref()
            .is_err_and(|error| error.is::<QuestionInterrupted>())
        {
            self.pause.ask();
        }
        answers
    }
}

fn is_interrupt_event(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(KeyEvent {
            code: KeyCode::Esc,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            ..
        })
    ) || matches!(
        event,
        Event::Key(KeyEvent {
            code: KeyCode::Char('c'),
            modifiers,
            kind: KeyEventKind::Press,
            ..
        }) if modifiers.contains(KeyModifiers::CONTROL)
    )
}

#[cfg(unix)]
fn read_stty_state() -> Option<String> {
    use std::process::{Command, Stdio};
    let out = Command::new("stty")
        .arg("-g")
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let state = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (!state.is_empty()).then_some(state)
}

#[cfg(unix)]
fn apply_cbreak() -> bool {
    use std::process::{Command, Stdio};
    Command::new("stty")
        .args(["-icanon", "-echo", "min", "1", "time", "0"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(unix)]
fn restore_stty_state(state: &str) {
    use std::process::{Command, Stdio};
    let _ = Command::new("stty")
        .arg(state)
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::agent::ApprovalMode;
    use builder_app::agent::permissions::ApprovalChoice;
    use builder_config::PermissionsConfig;
    use builder_tools::Action;

    /// The agent says whether a `[permissions]` ask applies; the driver sends an
    /// asked call to the unconditional prompt and anything else to the policy,
    /// without consulting the rules itself.
    #[test]
    fn an_asked_call_goes_to_the_ask_prompt_and_any_other_to_the_policy() {
        let shell = Action::Shell {
            command: "git push".into(),
            timeout_secs: None,
        };
        for (asked, expect) in [(true, "ask"), (false, "authorize")] {
            let mut policy = PermissionPolicy::from_config(&PermissionsConfig::default());
            let called = std::cell::RefCell::new(Vec::new());
            let approval = Approval::new(&shell, asked.then_some("a rule"));
            let answer = dispatch_approval(
                &mut policy,
                &approval,
                |_, _, _| {
                    called.borrow_mut().push("ask");
                    true
                },
                |_, _| {
                    called.borrow_mut().push("authorize");
                    false
                },
            );
            assert_eq!(*called.borrow(), [expect], "asked = {asked}");
            assert_eq!(answer, asked, "the answer is the one prompt's");
        }
    }

    /// A grant never answers an ask: the asked path does not consult grants.
    #[test]
    fn the_prompt_is_given_the_reason_the_agent_computed() {
        let shell = Action::Shell {
            command: "git push".into(),
            timeout_secs: None,
        };
        let mut policy = PermissionPolicy::from_config(&PermissionsConfig::default());
        let approval = Approval::new(
            &shell,
            Some("it matches ask_shell_prefixes entry `git push`"),
        );
        let mut seen = String::new();
        dispatch_approval(
            &mut policy,
            &approval,
            |_, _, reason| {
                seen = reason.to_owned();
                true
            },
            |_, _| false,
        );
        assert_eq!(seen, "it matches ask_shell_prefixes entry `git push`");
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
        dispatch_approval(
            &mut policy,
            &approval,
            |policy, action, _| {
                policy.ask_with(action, |_, _| {
                    prompted = true;
                    ApprovalChoice::No
                })
            },
            |_, _| panic!("an asked call reached the grants"),
        );
        assert!(prompted, "the user was not asked");
    }

    #[test]
    fn esc_interrupt_matches_bare_esc_and_ctrl_c_presses_only() {
        assert!(is_interrupt_event(&Event::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE
        ))));
        assert!(is_interrupt_event(&Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        ))));
        assert!(!is_interrupt_event(&Event::Key(KeyEvent::new(
            KeyCode::Up,
            KeyModifiers::NONE
        ))));
        assert!(!is_interrupt_event(&Event::Key(KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::NONE
        ))));
        let mut release = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert!(!is_interrupt_event(&Event::Key(release)));
    }

    #[test]
    fn a_key_whose_escape_sequence_arrives_in_two_reads_does_not_stop_the_turn() {
        struct Script(std::collections::VecDeque<Event>);
        impl Keys for Script {
            fn next(&mut self, _: Duration) -> Option<Event> {
                self.0.pop_front()
            }
        }
        let stops = |codes: &[KeyCode]| {
            read_typed(&mut Script(
                codes
                    .iter()
                    .map(|code| Event::Key(KeyEvent::new(*code, KeyModifiers::NONE)))
                    .collect(),
            ))
            .interrupt
        };
        let c = KeyCode::Char;
        assert!(!stops(&[KeyCode::Esc, c('['), c('A')]));
        assert!(!stops(&[
            KeyCode::Esc,
            c('['),
            c('1'),
            c(';'),
            c('5'),
            c('C')
        ]));
        assert!(!stops(&[KeyCode::Esc, c('O'), c('P')]));
        assert!(!stops(&[KeyCode::Esc, c('b')]));
        assert!(stops(&[KeyCode::Esc]));
        assert!(stops(&[KeyCode::Esc, c('['), c('A'), KeyCode::Esc]));
    }

    #[test]
    fn esc_guard_checks_term_dumb_and_only_suspends_when_approval_will_prompt() {
        assert!(should_enable_esc_interrupt(
            true,
            Some("xterm-256color"),
            true,
            true
        ));
        assert!(!should_enable_esc_interrupt(true, Some("dumb"), true, true));
        assert!(!should_enable_esc_interrupt(
            false,
            Some("xterm-256color"),
            true,
            true
        ));
        assert!(!should_enable_esc_interrupt(
            true,
            Some("xterm-256color"),
            false,
            true
        ));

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

    #[test]
    fn suspending_question_handler_suspends_and_resumes_esc_guard_on_ok_and_err() {
        struct CheckingHandler {
            esc_guard: Arc<std::sync::Mutex<EscInterruptGuard>>,
            fail: bool,
        }
        impl UserQuestionHandler for CheckingHandler {
            fn ask_user(
                &self,
                _: &[builder_tools::UserQuestion],
            ) -> Result<Vec<builder_tools::UserQuestionAnswer>> {
                assert!(
                    !self.esc_guard.lock().unwrap().active,
                    "EscInterruptGuard must be suspended while ask_user reads stdin"
                );
                if self.fail {
                    anyhow::bail!("cancelled");
                }
                Ok(Vec::new())
            }
        }

        let guard = Arc::new(std::sync::Mutex::new(EscInterruptGuard {
            enabled: true,
            active: true,
            #[cfg(unix)]
            saved_stty: None,
        }));
        let ok_handler = SuspendingQuestionHandler {
            inner: Arc::new(CheckingHandler {
                esc_guard: Arc::clone(&guard),
                fail: false,
            }),
            esc_guard: Arc::clone(&guard),
            pause: Arc::default(),
        };
        assert!(ok_handler.ask_user(&[]).is_ok());

        let err_handler = SuspendingQuestionHandler {
            inner: Arc::new(CheckingHandler {
                esc_guard: Arc::clone(&guard),
                fail: true,
            }),
            esc_guard: Arc::clone(&guard),
            pause: Arc::default(),
        };
        assert!(err_handler.ask_user(&[]).is_err());

        // Dropping EscGuardOwner always disables the guard.
        let owner = EscGuardOwner(Arc::clone(&guard));
        drop(owner);
        assert!(!guard.lock().unwrap().enabled);
        assert!(!guard.lock().unwrap().active);
    }
}
