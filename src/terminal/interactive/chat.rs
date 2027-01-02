//! An interactive session from its start to the person leaving it: what the
//! composer reads between turns, and what each line asks for.

use super::{
    Attach, SessionOptions, approval_label,
    compaction::{CompactionTask, start_compaction, wait_for_compaction},
    cost,
    driver::drive_foreground,
    handle_memory_command, handle_settings_command, mark_turn,
    overrides::{handle_effort_command, handle_model_command, handle_set_command},
    permissions::{Refusal, prompt_subagent_approval},
    prepare_images, print_help_request, report, restored_answer, review,
    routing::handle_routing_command,
    session_commands::{
        handle_approval_command, handle_connect_command, handle_escalate_command,
        handle_fork_command, handle_plan_command, handle_profile_command, handle_rewind_command,
        handle_undo_command, print_status_panel, resolve_custom_command,
    },
    session_routing, start_idle_work, submit_prepared_with_context,
    tasks::{InteractivePoll, handle_tasks_command, inspect_subagent_transcript},
};
use anyhow::Result;
use builder::presentation::command_table::SlashCommand;
use builder::terminal::{
    FrontendMode,
    input::{Composer, Input, unknown_command},
    tui, ui,
};
use builder_app::{
    agent::{Agent, SubagentManager, format_subagent_completion_prompt, in_journal, pending},
    maintenance::{self, IdleWorker},
    session,
};
use builder_core::domain::context::ContextAccounting;
use builder_core::domain::protocol::Role;
use builder_core::domain::session::{JournalRepository, TurnRepository};
use builder_core::domain::subagent::SubagentRepository;
use builder_provider::Endpoint;
use builder_store::Store;
use console::style;
use std::{
    io::{self, IsTerminal},
    sync::{Arc, atomic::Ordering},
};

/// Said when a turn closed with a tool whose outcome is not known.
const UNCERTAIN_TOOL: &str =
    "An interrupted tool has an uncertain outcome. Inspect the workspace before continuing.";

/// An interactive session between its start and the person leaving it.
pub(super) struct Chat<'a> {
    agent: &'a mut Agent<Endpoint>,
    store: &'a mut Store,
    state: session::Session,
    /// Idle maintenance running until the next turn ([`maintenance`]).
    idle_work: Option<IdleWorker>,
    /// A `/compact` running in the background; a message waits for it.
    compaction: Option<CompactionTask>,
    subagents: Arc<SubagentManager>,
    editor: Composer,
    /// Lines are read without the full-screen composer.
    plain: bool,
    /// A delivery of subagent reports that failed waits for the person's next
    /// input before it is tried again, rather than failing at every prompt.
    deliveries_held: bool,
    /// The theme saved for later starts ([`Self::save_theme`]).
    theme: &'static str,
    /// Session locks acquired for sessions created via `/fork` during this chat.
    fork_locks: Vec<builder_store::SessionGuard>,
    /// Full-screen Ratatui + TachyonFX workspace guard (active whenever `!plain`).
    tui_session: Option<tui::TuiSession>,
}

/// Whether the chat goes on after a line.
enum Flow {
    Continue,
    Leave,
}

impl<'a> Chat<'a> {
    /// Open the session where it was left, and say what it holds.
    pub(super) async fn open(
        agent: &'a mut Agent<Endpoint>,
        store: &'a mut Store,
        options: SessionOptions,
    ) -> Result<Self> {
        let SessionOptions {
            home,
            config_home,
            config,
            stack,
            typed,
            overrides,
            plain_requested,
            approval_locked,
        } = options;
        let mut state = session::Session::new(
            home,
            config_home,
            config,
            stack,
            typed,
            overrides,
            &agent.profile,
        )
        .locked_read_only(approval_locked);
        // Where the routing stood and which files the model had seen, as the
        // session was left.
        state.resume_state(store, agent)?;
        let existing = store.messages(&agent.session)?;
        let window = agent.effective_context().await;
        let accounting = agent.context_accounting(&*store, &existing, window);
        let effort = agent
            .profile
            .reasoning_effort
            .map(|level| level.to_string());
        let mut plain = plain_requested
            || std::env::var("TERM").is_ok_and(|term| term == "dumb")
            || !io::stdout().is_terminal()
            || !io::stdin().is_terminal();

        let tui_session = if !plain {
            let meta = build_session_meta(agent, &state, accounting, pending(&existing));
            match tui::TuiSession::enter(meta) {
                Ok(session) => Some(session),
                Err(_) => {
                    plain = true;
                    None
                }
            }
        } else {
            None
        };

        if tui_session.is_none() {
            let banner_meta = ui::BannerMeta {
                effort: effort.as_deref(),
                context_used: Some(accounting.budget_used()),
                context_limit: Some(accounting.window),
                context_level: Some(accounting.level()),
            };
            ui::banner_with_meta(
                &state.profile_name,
                &agent.profile.model,
                agent.workspace.root(),
                &agent.session,
                approval_label(agent.approval),
                &banner_meta,
            );
        }
        if let Some(line) = session_routing(state.overrides()) {
            if tui_session.is_some() {
                tui::out::notice(&line);
            } else {
                eprintln!("{}", ui::paragraph("  ", "  ", &line, ui::theme::muted));
            }
        }
        show_restored(agent, store, &existing)?;
        let subagents = SubagentManager::new(true);
        // Subagents the last process left running are interrupted, and
        // reports this session never received are queued; they are delivered
        // as the composer goes idle, like any background report.
        match subagents.recover(store, &agent.session) {
            Ok(0) => {}
            Ok(waiting) => tui::out::eprintln(format!(
                "  {waiting} subagent report{} from before the restart will be delivered.",
                if waiting == 1 { "" } else { "s" }
            )),
            Err(error) => report(&error),
        }
        if io::stdin().is_terminal() {
            agent.set_question_handler(Some(Arc::new(super::ask_user::TerminalQuestionHandler {
                plain,
            })));
        }
        Ok(Self {
            agent,
            store,
            state,
            idle_work: None,
            compaction: None,
            subagents,
            editor: Composer::default(),
            plain,
            deliveries_held: false,
            theme: ui::theme::current_preset().name(),
            fork_locks: Vec::new(),
            tui_session,
        })
    }

    /// Run `SessionStart` hooks when the interactive chat opens.
    pub(super) async fn run_session_start(&self) -> builder_tools::LifecycleOutcome {
        self.agent.run_session_start_hooks().await
    }

    /// Send the prompt the session was started with. It came from the command
    /// line or a pipe, so only `--image` attaches; a file that cannot be used
    /// leaves it unsent, and the session opens.
    pub(super) async fn send_initial(&mut self, prompt: &str, images: &[String]) {
        self.say(prompt, Attach::Flags(images), None).await;
    }

    /// Put back in the composer a message the last process left there.
    pub(super) fn restore_draft(&mut self) -> Result<()> {
        if let Some(draft) = self.store.composer_draft(&self.agent.session)? {
            self.editor.set_draft(&draft)?;
            tui::out::eprintln("  Previous message restored as a draft; Enter sends it.");
        }
        Ok(())
    }

    /// Read and carry out lines until the person leaves.
    pub(super) async fn converse(&mut self) -> Result<()> {
        while let Some(prompt) = self.next_prompt().await? {
            if let Flow::Leave = self.carry_out(&prompt).await? {
                break;
            }
        }
        Ok(())
    }

    /// Stop what runs in the background, and save where the session stands.
    pub(super) async fn close(mut self) {
        self.agent.set_question_handler(None);
        self.cancel_compaction().await;
        self.subagents.stop_all();
        self.subagents
            .wait_until_idle(std::time::Duration::from_secs(5))
            .await;
        maintenance::stop(&mut self.idle_work).await;
        // A click on the theme's name changes it without a command.
        self.save_theme();
        let _ = self.agent.run_session_end_hooks().await;
        if let Err(error) = self.state.save_state(self.store, self.agent) {
            report(&error);
        }
        if let Some(session) = self.tui_session.take() {
            session.leave();
        }
        eprintln!(
            "\n  {} buildog resume {}\n",
            style("Saved. Continue with").dim(),
            ui::short_id(&self.agent.session)
        );
    }

    /// The next line the person sends, once what waits for them is done:
    /// approvals subagents ask for, reports to deliver, help, and a
    /// compaction the line has to wait for. `None` once they leave.
    async fn next_prompt(&mut self) -> Result<Option<String>> {
        loop {
            // What was queued behind a turn that stopped goes back to the
            // composer: whether it still applies is the person's to say.
            if self
                .store
                .messages(&self.agent.session)
                .is_ok_and(|messages| pending(&messages))
            {
                builder::terminal::input::recall_queued_prompts();
            }
            let prompt = if let Some(queued) = builder::terminal::input::pop_queued_prompt() {
                self.deliveries_held = false;
                self.editor.remember_text(&queued);
                let preview = ui::safe(&queued.split_whitespace().collect::<Vec<_>>().join(" "));
                if tui::is_active() {
                    tui::out::notice(format!("↳ Running queued: {preview}"));
                } else {
                    eprintln!("\n  {} {}", style("↳ Running queued:").cyan(), preview);
                }
                queued
            } else {
                match self.read().await? {
                    Input::Submit(prompt) => {
                        self.deliveries_held = false;
                        prompt
                    }
                    Input::SubagentApproval => {
                        self.answer_approval();
                        continue;
                    }
                    Input::SubagentCompleted => {
                        self.deliver_reports().await;
                        continue;
                    }
                    Input::InspectSubagent(session_id) => {
                        if let Err(error) = inspect_subagent_transcript(
                            self.agent,
                            self.store,
                            &self.subagents,
                            &session_id,
                            self.plain,
                        ) {
                            report(&error);
                        }
                        continue;
                    }
                    Input::StopSubagent(call_id) => {
                        if self.subagents.stop(&self.agent.session, &call_id) {
                            tui::out::println("  Stopped subagent.");
                        }
                        continue;
                    }
                    Input::Exit => {
                        self.cancel_compaction().await;
                        return Ok(None);
                    }
                    // An interrupt stops a running compaction, or else leaves.
                    Input::Interrupt => {
                        if self
                            .compaction
                            .as_ref()
                            .is_none_or(CompactionTask::finished)
                        {
                            self.cancel_compaction().await;
                            return Ok(None);
                        }
                        self.cancel_compaction().await;
                        continue;
                    }
                }
            };
            let line = prompt.trim();
            if line.is_empty() {
                continue;
            }
            // Any help request (`/help`, `/help <cmd>`, `<cmd> help|--help|-h`,
            // `<cmd> <subcmd> --help|-h`) renders immediately without queuing
            // behind compaction or running the command.
            if let Some(request) = ui::parse_help_request(line) {
                print_help_request(request);
                continue;
            }
            self.await_compaction().await;
            return Ok(Some(prompt));
        }
    }

    /// What the person does next, once the session is saved, a subagent's
    /// approval is answered and idle work started.
    async fn read(&mut self) -> Result<Input> {
        loop {
            maintenance::reap(&mut self.idle_work);
            if let Err(error) = self.state.save_state(self.store, self.agent) {
                report(&error);
            }
            if self.answer_approval() {
                continue;
            }
            if self
                .compaction
                .as_mut()
                .is_some_and(CompactionTask::take_finished_success)
            {
                self.sync_after_manual_compaction();
            }
            let session = &self.agent.session;
            let messages = self.store.messages(session)?;
            if self.idle_work.is_none()
                && self
                    .compaction
                    .as_ref()
                    .is_none_or(CompactionTask::finished)
                && self.subagents.active_count(Some(session)) == 0
                && !pending(&messages)
            {
                self.idle_work = start_idle_work(self.agent, &self.state);
            }
            let window = self.agent.effective_context().await;
            let accounting = self
                .agent
                .context_accounting(&*self.store, &messages, window);
            if self.tui_session.is_some() {
                tui::sync_meta(build_session_meta(
                    self.agent,
                    &self.state,
                    accounting,
                    pending(&messages),
                ));
            }
            let status = self
                .compaction
                .as_ref()
                .map(CompactionTask::status)
                .unwrap_or_default();
            // A paused turn waits for the person's /retry, /cancel, /rewind
            // or follow-up; a report is none of those.
            let deliver = !self.deliveries_held && !pending(&messages);
            if self.plain {
                // A line prompt cannot be interrupted while it waits, so a
                // report that arrived since is delivered before the next one.
                if deliver && self.subagents.has_pending_completions(Some(session)) {
                    return Ok(Input::SubagentCompleted);
                }
                return Ok(self.editor.read_plain()?);
            }
            let mut poll = InteractivePoll {
                parent_session: session.clone(),
                main_context_used: accounting.budget_used(),
                main_context_window: accounting.window,
                compaction: self.compaction.as_mut(),
                subagents: Arc::clone(&self.subagents),
                deliver,
            };
            return Ok(self.editor.read_interactive(&status, &mut poll)?);
        }
    }

    /// Carry out one line from the person: a command, or a message.
    async fn carry_out(&mut self, prompt: &str) -> Result<Flow> {
        tui::set_composer_active(false);
        let line = prompt.trim();
        if let Some(command) = SlashCommand::parse(line) {
            match command {
                SlashCommand::Help(args) => {
                    let request = ui::parse_help_request(&format!("/help{args}"))
                        .unwrap_or(ui::HelpRequest::Overview);
                    print_help_request(request);
                }
                SlashCommand::Exit => return Ok(Flow::Leave),
                SlashCommand::Tasks => {
                    reported(handle_tasks_command(
                        self.agent,
                        self.store,
                        &self.subagents,
                        self.plain,
                    ));
                }
                SlashCommand::Trust => {
                    let _ext = tui::suspend_for_external();
                    self.trust();
                }
                SlashCommand::Settings => {
                    self.pause_upkeep().await;
                    reported(
                        handle_settings_command(
                            self.agent,
                            self.store,
                            &mut self.state,
                            self.plain,
                        )
                        .await,
                    );
                }
                SlashCommand::Status => reported(
                    print_status_panel(
                        self.agent,
                        self.store,
                        &self.state,
                        self.idle_work.as_ref(),
                    )
                    .await,
                ),
                SlashCommand::Cost => reported(cost::print_cost_panel(self.agent, self.store)),
                SlashCommand::History { archived } => reported(self.history(archived)),
                SlashCommand::Todo => reported(self.store.todos(&self.agent.session).map(
                    |todos| match todos {
                        Some(list) => {
                            if tui::is_active() {
                                tui::set_todos(Some(list.clone()));
                                let rows: Vec<String> = list
                                    .items
                                    .iter()
                                    .map(|item| {
                                        let g = match item.status {
                                            builder_core::domain::todo::Status::Completed => "✓",
                                            builder_core::domain::todo::Status::InProgress => "▸",
                                            builder_core::domain::todo::Status::Pending => "○",
                                        };
                                        format!("{g} {}", ui::safe(&item.content))
                                    })
                                    .collect();
                                tui::push_system_card(
                                    Some(format!("Tasks ({})", list.items.len())),
                                    tui::state::SystemTone::Accent,
                                    rows,
                                );
                            } else {
                                ui::print_todos(&list);
                            }
                        }
                        None => tui::out::println("No todo list yet."),
                    },
                )),
                SlashCommand::Cancel => self.cancel().await,
                SlashCommand::Compact => self.compact().await,
                SlashCommand::Clear => self.clear().await,
                // An automated workflow the paused turn was in goes on.
                SlashCommand::Retry => match self.turn_waits() {
                    Ok(true) => self.drive().await,
                    Ok(false) => tui::out::println("There is no paused turn to retry."),
                    Err(error) => report(&error),
                },
                SlashCommand::Schedule(raw) => {
                    use crate::commands::schedules;
                    reported(schedules::parse_slash(raw).and_then(|args| {
                        schedules::handle(
                            &args,
                            self.store,
                            &self.state.config,
                            self.agent.workspace.root(),
                            Some(&self.state.profile_name),
                        )
                    }));
                }
                SlashCommand::Memory(args) => {
                    self.pause_upkeep().await;
                    handle_memory_command(
                        args.trim(),
                        self.agent,
                        self.store,
                        &mut self.state,
                        self.plain,
                    )
                    .await;
                }
                SlashCommand::Model(args) => {
                    self.pause_upkeep().await;
                    let before = self.agent.profile.model.clone();
                    let chosen = handle_model_command(
                        args,
                        self.plain,
                        self.agent,
                        self.store,
                        &mut self.state,
                    )
                    .await;
                    self.chose_model(&before, chosen);
                }
                SlashCommand::Set(args) => {
                    self.pause_upkeep().await;
                    let before = self.agent.profile.model.clone();
                    let chosen =
                        handle_set_command(args, self.agent, self.store, &mut self.state).await;
                    self.chose_model(&before, chosen);
                }
                SlashCommand::Profile(args) => {
                    self.pause_upkeep().await;
                    reported(
                        handle_profile_command(args, self.agent, self.store, &mut self.state).await,
                    );
                }
                SlashCommand::Connect(args) => {
                    reported(handle_connect_command(args, &mut self.state));
                }
                SlashCommand::Approval(args) => {
                    reported(handle_approval_command(
                        args,
                        self.agent,
                        self.store,
                        &mut self.state,
                    ));
                }
                SlashCommand::Plan(args) => self.plan(args).await,
                SlashCommand::Escalate(args) => {
                    self.pause_upkeep().await;
                    reported(
                        handle_escalate_command(args, self.agent, self.store, &mut self.state)
                            .await,
                    );
                }
                SlashCommand::Effort(args) => {
                    self.pause_upkeep().await;
                    reported(
                        handle_effort_command(args, self.agent, self.store, &mut self.state).await,
                    );
                }
                SlashCommand::Routing(args) => {
                    self.pause_upkeep().await;
                    reported(
                        handle_routing_command(
                            args,
                            self.plain,
                            self.agent,
                            self.store,
                            &mut self.state,
                        )
                        .await,
                    );
                }
                SlashCommand::Theme(args) => self.handle_theme_command(args),
                SlashCommand::Rewind(raw) => {
                    self.pause_upkeep().await;
                    let rewound =
                        handle_rewind_command(raw, self.agent, self.store, &mut self.editor);
                    let ok = rewound.is_ok();
                    self.took_back(rewound);
                    if ok {
                        self.sync_tui_after_rewind().await;
                    }
                }
                SlashCommand::Undo(raw) => {
                    self.pause_upkeep().await;
                    let undone = handle_undo_command(raw, self.agent, self.store);
                    let ok = undone.is_ok();
                    self.took_back(undone);
                    if ok {
                        self.sync_tui_after_rewind().await;
                    }
                }
                SlashCommand::Fork(args) => {
                    self.pause_upkeep().await;
                    match handle_fork_command(args, self.agent, self.store, &mut self.state) {
                        Ok(guard) => {
                            self.fork_locks.push(guard);
                            self.sync_tui_meta().await;
                        }
                        Err(error) => report(&error),
                    }
                }
                SlashCommand::Attach(path) => self.attach(path).await,
                SlashCommand::Review(args) => reported(
                    review::handle_review_command(
                        args,
                        self.plain,
                        self.agent,
                        self.store,
                        &mut self.state,
                        &mut self.idle_work,
                        &self.subagents,
                    )
                    .await,
                ),
                SlashCommand::Image(args) => {
                    self.pause_upkeep().await;
                    self.say(args, Attach::Command, None).await;
                }
            }
            return Ok(Flow::Continue);
        }
        if let Some((name, expanded)) = resolve_custom_command(self.agent, line) {
            tui::out::notice(format!("command {}", ui::safe(&name)));
            self.pause_upkeep().await;
            // What the person typed, not the prompt it stands for.
            let shown = self.editor.shown(prompt).unwrap_or(line).to_owned();
            self.say(&expanded, Attach::Composer, Some(&shown)).await;
        } else if let Some(problem) = unknown_command(line) {
            tui::out::warning(&problem);
        } else {
            self.pause_upkeep().await;
            let shown = self.editor.shown(prompt).map(str::to_owned);
            self.say(prompt, Attach::Composer, shown.as_deref()).await;
        }
        Ok(Flow::Continue)
    }

    /// Save `text` as the person's message, with the pictures `attach` finds
    /// in it, and drive the turn it starts. `shown` is what the person saw of
    /// it, when that is not all of it.
    async fn say(&mut self, text: &str, attach: Attach<'_>, shown: Option<&str>) {
        let prepared = match prepare_images(self.agent, text, attach) {
            Ok(prepared) => prepared,
            Err(error) => return report(&error),
        };
        let hook_context = match self.agent.run_user_prompt_hooks(&prepared.text).await {
            Ok(ctx) => ctx,
            Err(error) => return report(&error),
        };
        let sent = submit_prepared_with_context(
            self.agent,
            self.store,
            prepared,
            hook_context.as_deref(),
            shown,
        );
        self.send(sent).await;
    }

    /// Drive the turn a message from the person started, as saving it went
    /// ([`session::Session::person_sent`]).
    async fn send(&mut self, sent: Result<()>) {
        self.state.person_sent(&sent);
        match sent {
            Ok(()) => self.drive().await,
            Err(error) => report(&error),
        }
    }

    /// Drive the session's turn to its end; a failure is shown, and the chat
    /// goes on.
    async fn drive(&mut self) {
        let mode = FrontendMode::resolve(true, self.plain);
        reported(
            drive_foreground(
                self.agent,
                self.store,
                mode,
                &mut self.state,
                &mut self.idle_work,
                Some(Arc::clone(&self.subagents)),
            )
            .await,
        );
    }

    /// Stop idle maintenance before a command that changes the session or
    /// reaches its model.
    async fn pause_upkeep(&mut self) {
        maintenance::stop(&mut self.idle_work).await;
    }

    /// Put a subagent's request for approval to the person; whether there was
    /// one.
    fn answer_approval(&self) -> bool {
        let Some(request) = self.subagents.take_approval(Some(&self.agent.session)) else {
            return false;
        };
        if !request.is_cancelled() {
            let allowed = prompt_subagent_approval(&request, self.plain, &mut Refusal::default());
            let _ = request.respond(allowed);
        }
        true
    }

    /// Deliver the reports of subagents that finished in the background, as
    /// a message that starts a turn.
    async fn deliver_reports(&mut self) {
        let completed = self.subagents.take_completions(Some(&self.agent.session));
        if completed.is_empty() {
            return;
        }
        self.pause_upkeep().await;
        let note = format_subagent_completion_prompt(&completed);
        let ids: Vec<String> = completed
            .iter()
            .map(|item| item.session_id.clone())
            .collect();
        let submitted = self.agent.submit(self.store, &note);
        if !in_journal(&submitted) {
            // Not saved: queued again, for after the next input.
            self.subagents.requeue(completed);
            self.deliveries_held = true;
            reported(submitted);
            return;
        }
        mark_turn(self.store, &self.agent.session);
        tui::out::notice(format!(
            "{} background subagent{} finished — delivering report…",
            ids.len(),
            if ids.len() == 1 { "" } else { "s" }
        ));
        // In the journal now, so delivered, even when the turn waits for an
        // inspection.
        let marked = self.store.set_subagents_delivered(&ids, true);
        self.subagents.settle(&ids);
        if let Err(error) = marked {
            report(&error.context(
                "The reports were delivered but could not be marked so; a restart may deliver them again",
            ));
        }
        match submitted {
            Ok(()) => self.drive().await,
            Err(error) => report(&error),
        }
    }

    /// Stop a running compaction and wait for it to end.
    async fn cancel_compaction(&mut self) {
        let Some(task) = self.compaction.as_mut() else {
            return;
        };
        task.cancel();
        if let Err(error) = wait_for_compaction(&mut self.compaction, self.plain).await {
            report(&error);
        }
    }

    /// Hold a line until a running compaction ends.
    async fn await_compaction(&mut self) {
        let Some(task) = self.compaction.as_ref() else {
            return;
        };
        let queued = !task.finished();
        if queued {
            tui::out::println("  Message queued until context compaction finishes.");
        }
        match wait_for_compaction(&mut self.compaction, self.plain).await {
            Ok(compacted) => {
                if compacted {
                    self.sync_after_manual_compaction();
                    self.sync_tui_meta().await;
                }
                if queued {
                    if compacted {
                        tui::out::println("  Context compacted · sending queued message.");
                    } else {
                        tui::out::println("  Compaction finished · sending queued message.");
                    }
                }
            }
            Err(error) => {
                report(&error);
                if queued {
                    tui::out::eprintln("  Sending the queued message with the original context.");
                }
            }
        }
    }

    /// Reset agent compaction latches and reload the (now empty) persisted
    /// mask watermark after a background `/compact` worker finishes.
    fn sync_after_manual_compaction(&self) {
        self.agent.checkpoint_failed.store(false, Ordering::Relaxed);
        self.agent.trim_reported.store(false, Ordering::Relaxed);
        let _ = self.agent.reload_mask_watermark(self.store);
    }

    /// Refresh full-screen TUI metadata and context accounting immediately.
    async fn sync_tui_meta(&self) {
        if self.tui_session.is_none() {
            return;
        }
        let Ok(messages) = self.store.messages(&self.agent.session) else {
            return;
        };
        let window = self.agent.effective_context().await;
        let accounting = self
            .agent
            .context_accounting(&*self.store, &messages, window);
        tui::sync_meta(build_session_meta(
            self.agent,
            &self.state,
            accounting,
            pending(&messages),
        ));
        tui::redraw();
    }

    /// Refresh TUI todos and context accounting after `/undo` or `/rewind`,
    /// which took their turns out of the transcript themselves.
    async fn sync_tui_after_rewind(&self) {
        if self.tui_session.is_none() {
            return;
        }
        if let Ok(todos) = self.store.todos(&self.agent.session) {
            tui::set_todos(todos);
        }
        self.sync_tui_meta().await;
    }

    /// `/trust`: the same review and question as `buildog trust`.
    fn trust(&mut self) {
        use crate::commands::trust;
        let said = trust::grant(
            &mut self.state.config,
            None,
            &self.state.config_home,
            self.agent.workspace.root(),
            &mut trust::Prompt {
                yes: false,
                can_prompt: trust::may_prompt(
                    io::stdin().is_terminal(),
                    io::stderr().is_terminal(),
                ),
                input: &mut io::stdin().lock(),
                output: &mut io::stderr(),
            },
        );
        match said {
            Ok(trust::Granted::Declined) => tui::out::println(trust::Granted::Declined.message()),
            Ok(pinned) => tui::out::println(format!(
                "{} It applies at the next start.",
                pinned.message()
            )),
            Err(error) => report(&error),
        }
    }

    /// `/history`: the conversation's messages, or with `archived` those
    /// `/clear` archived.
    fn history(&self, archived: bool) -> Result<()> {
        let history = if archived {
            self.store.archived_messages(&self.agent.session)?
        } else {
            self.store.history_messages(&self.agent.session)?
        };
        let width = ui::markdown_width();
        let mut collected = Vec::new();
        for message in history.iter().filter(|m| m.role != Role::System) {
            let header = match message.role {
                Role::Assistant => ui::theme::accent("Buildog"),
                Role::User if message.is_from_user() => ui::theme::title("You"),
                Role::User => ui::theme::muted("note"),
                _ => ui::theme::muted(&message.role.to_string()),
            };
            match (&message.role, message.content.as_deref()) {
                (Role::Assistant, Some(content)) if !content.trim().is_empty() => {
                    let rendered = ui::render_markdown(content, width);
                    if tui::is_active() {
                        collected.push(header);
                        collected.extend(rendered.lines().map(str::to_owned));
                        collected.push(String::new());
                    } else {
                        println!("\n  {header}\n{rendered}");
                    }
                }
                (_, Some(content)) => {
                    if tui::is_active() {
                        collected.push(format!("{header}: {}", ui::safe(content)));
                    } else {
                        println!("\n  {header}\n  {}", ui::safe(content));
                    }
                }
                (_, None) => {
                    if tui::is_active() {
                        collected.push(format!("{header}: [tool call]"));
                    } else {
                        println!("\n  {header}\n  {}", ui::theme::muted("[tool call]"));
                    }
                }
            }
        }
        if tui::is_active() {
            let title = if archived {
                "Archived history"
            } else {
                "History"
            };
            if collected.is_empty() {
                collected.push("No messages yet.".to_owned());
            }
            tui::push_system_card(
                Some(title.to_owned()),
                tui::state::SystemTone::Info,
                collected,
            );
        }
        Ok(())
    }

    /// `/plan`: plan mode on or off, or the plan executed in an automated
    /// workflow.
    async fn plan(&mut self, args: &str) {
        self.pause_upkeep().await;
        match handle_plan_command(args, self.agent, self.store, &mut self.state).await {
            Ok(Some(auto)) => {
                let sent = self.agent.submit(self.store, &auto.prompt);
                // The workflow is the router's: it lasts through a pause and
                // `/retry`, and is saved with the routing, until its turn ends.
                if in_journal(&sent) {
                    if tui::is_active() {
                        mark_turn(self.store, &self.agent.session);
                        tui::push_user_message(&auto.prompt);
                    }
                    self.state.router.start_workflow(auto.workflow);
                }
                match sent {
                    Ok(()) => self.drive().await,
                    Err(error) => report(&error),
                }
            }
            Ok(None) => {}
            Err(error) => report(&error),
        }
    }

    /// A model the person chose (`/model`, `/set model`), once `chosen`
    /// succeeded, is the one the router keeps to.
    fn chose_model(&mut self, before: &str, chosen: Result<()>) {
        match chosen {
            Ok(()) => self
                .state
                .note_model_choice(before, &self.agent.profile.model),
            Err(error) => report(&error),
        }
    }

    /// Whether the conversation ends in a turn that is not finished.
    fn turn_waits(&self) -> Result<bool> {
        let messages = self.store.messages(&self.agent.session)?;
        Ok(builder_app::agent::pending(&messages))
    }

    /// `/cancel`: the turn left pending is closed.
    async fn cancel(&mut self) {
        self.pause_upkeep().await;
        match self.turn_waits() {
            Ok(true) => {}
            Ok(false) => return tui::out::println("There is no paused turn to cancel."),
            Err(error) => return report(&error),
        }
        let cancelled = self.store.interrupt_turn(&self.agent.session, None);
        if let Ok(uncertain) = &cancelled {
            if tui::is_active() {
                tui::discard_cancelled_turn();
            }
            tui::out::println("Pending turn cancelled.");
            if *uncertain > 0 {
                tui::out::warning(UNCERTAIN_TOOL);
            }
        }
        self.took_back(cancelled.map(|_| ()));
    }

    /// The turn an automated workflow drove was cancelled or taken back, once
    /// `taken` succeeded: the workflow ends.
    fn took_back(&mut self, taken: Result<()>) {
        match taken {
            Ok(()) => self.state.router.end_workflow(),
            Err(error) => report(&error),
        }
    }

    /// `/compact`: the conversation compacted in the background.
    async fn compact(&mut self) {
        self.pause_upkeep().await;
        match start_compaction(self.agent, &self.state.home, &self.state.config, self.plain) {
            Ok(task) => {
                self.compaction = Some(task);
                tui::out::println("Compaction started · enter a message to queue it.");
            }
            Err(error) => report(&error),
        }
    }

    /// `/clear`: a fresh conversation on the same session
    /// ([`session::Session::clear`]).
    async fn clear(&mut self) {
        self.pause_upkeep().await;
        ui::timeline::clear_session_timeline();
        ui::subagent_dock::clear_session_monitor();
        let session::Cleared {
            archived,
            uncertain,
        } = match self.state.clear(self.store, &self.agent.session) {
            Ok(cleared) => cleared,
            Err(error) => return report(&error),
        };
        // The new conversation's model has seen no file.
        self.agent.workspace.restore_observed(Default::default());
        self.agent.clear_mask_watermark();
        self.agent.checkpoint_failed.store(false, Ordering::Relaxed);
        self.agent.trim_reported.store(false, Ordering::Relaxed);
        if tui::is_active() {
            tui::clear_transcript();
            self.sync_tui_meta().await;
        } else if !self.plain {
            use crossterm::{
                cursor, execute,
                terminal::{Clear, ClearType},
            };
            let _ = execute!(io::stdout(), cursor::MoveTo(0, 0), Clear(ClearType::All));
        }
        tui::out::println(format!(
            "Cleared ({archived} messages archived in /history archived). Workspace files unchanged."
        ));
        if uncertain > 0 {
            tui::out::warning(UNCERTAIN_TOOL);
        }
    }

    /// `/attach PATH`: the file sent as a message for the model to
    /// acknowledge before the task.
    async fn attach(&mut self, path: &str) {
        self.pause_upkeep().await;
        let read = self
            .agent
            .workspace
            .execute(&builder_tools::Action::ReadFile {
                path: path.into(),
                start_line: None,
                end_line: None,
                hashline: false,
            })
            .await;
        let content = match read {
            Ok(content) => content,
            Err(error) => return report(&error),
        };
        let text = format!(
            "{}{path}\n\n{content}\n\nPlease acknowledge this file; I will send my task next.",
            builder_core::domain::markers::ATTACHMENT_HEADER
        );
        let sent = self.agent.submit(self.store, &text);
        if in_journal(&sent) && tui::is_active() {
            mark_turn(self.store, &self.agent.session);
            tui::push_user_message(format!("Attached {}", ui::safe(path)));
        }
        self.send(sent).await;
    }

    /// Keep the theme chosen here, by `/theme` or by its key, for later starts.
    fn save_theme(&mut self) {
        let theme = ui::theme::current_preset().name();
        if self.theme == theme {
            return;
        }
        self.theme = theme;
        let saved = self
            .state
            .config
            .update(&self.state.config_home, None, |latest| {
                latest.theme = Some(theme.to_owned());
                Ok(())
            });
        match saved {
            Ok(((), warning)) => crate::commands::config::report_unflushed(warning),
            Err(error) => report(&error.context("The theme is not saved for later starts")),
        }
    }

    fn handle_theme_command(&mut self, args: &str) {
        let name = args.trim();
        if name.is_empty() {
            let active = ui::theme::current_preset();
            let list: Vec<String> = ui::theme::ThemePreset::ALL
                .iter()
                .map(|p| {
                    let mark = if *p == active { "●" } else { "○" };
                    format!("{mark} {:<12} {}", p.name(), p.label())
                })
                .collect();
            if tui::is_active() {
                tui::push_system_card(
                    Some("Themes · /theme <name>".to_owned()),
                    tui::state::SystemTone::Accent,
                    list,
                );
            } else {
                println!(
                    "Active theme: {} ({})\n{}",
                    active.name(),
                    active.label(),
                    list.join("\n")
                );
            }
            return;
        }
        match ui::theme::ThemePreset::parse(name) {
            Some(preset) => {
                tui::set_theme_preset(preset);
                tui::out::notice(format!(
                    "Theme switched to {} ({}).",
                    preset.label(),
                    preset.name()
                ));
                self.save_theme();
            }
            None => {
                let available = ui::theme::ThemePreset::ALL
                    .iter()
                    .map(|p| p.name())
                    .collect::<Vec<_>>()
                    .join(", ");
                tui::out::warning(format!("Unknown theme {name:?}. Available: {available}."));
            }
        }
    }
}

fn build_session_meta(
    agent: &Agent<Endpoint>,
    state: &session::Session,
    context: ContextAccounting,
    paused: bool,
) -> tui::state::SessionMeta {
    let routing = state.router.routing();
    let routing_summary = [
        ("Plan", routing.planner.as_ref()),
        ("Impl", routing.implementer.as_ref()),
        ("Rev", routing.reviewer.as_ref()),
        ("Small", routing.small.as_ref()),
    ]
    .into_iter()
    .filter_map(|(label, target)| target.map(|t| (label.to_owned(), t.to_string())))
    .collect();
    let review_panel = state
        .config
        .review_panel
        .iter()
        .map(|entry| {
            entry
                .split_once('/')
                .and_then(|(profile, model)| (profile == state.profile_name).then_some(model))
                .unwrap_or(entry.as_str())
                .to_owned()
        })
        .collect();
    tui::state::SessionMeta {
        profile: state.profile_name.clone(),
        model: agent.profile.model.clone(),
        effort: agent.profile.reasoning_effort.map(|e| e.to_string()),
        workspace: agent.workspace.root().to_path_buf(),
        workspace_short: ui::short_path(agent.workspace.root()),
        branch: ui::git_branch(agent.workspace.root()),
        session_id: agent.session.clone(),
        approval: Some(agent.approval),
        approval_label: approval_label(agent.approval).to_owned(),
        plan_mode: state.router.plan_mode(),
        paused,
        context: Some(context),
        context_used: context.budget_used(),
        context_limit: Some(context.window),
        routing_summary,
        review_panel,
    }
}

/// What the session held when it was left: how many messages, the last
/// answer, an unfinished todo list and a paused turn.
fn show_restored(
    agent: &Agent<Endpoint>,
    store: &Store,
    existing: &[builder_core::domain::protocol::Message],
) -> Result<()> {
    if existing.len() > 1 {
        if tui::is_active() {
            tui::out::notice(format!("Restored {} messages from disk", existing.len()));
            if let Some(answer) = restored_answer(existing) {
                // A paused turn has no answer yet: this one is an earlier turn's.
                if !pending(existing) {
                    mark_turn(store, &agent.session);
                }
                tui::push_restored_assistant(answer);
            }
            if let Some(list) = store
                .todos(&agent.session)?
                .filter(|list| !list.is_finished())
            {
                tui::set_todos(Some(list));
            }
        } else {
            eprintln!(
                "  {}",
                ui::theme::muted(&format!("Restored {} messages from disk", existing.len()))
            );
            if let Some(answer) = restored_answer(existing) {
                let rendered = ui::render_markdown(answer, ui::markdown_width());
                println!("\n{rendered}\n");
            }
            if let Some(list) = store
                .todos(&agent.session)?
                .filter(|list| !list.is_finished())
            {
                ui::print_todos(&list);
            }
        }
    }
    if pending(existing) {
        tui::out::warning("Paused turn restored. Send a follow-up, /retry, /cancel, or /rewind.");
    }
    Ok(())
}

/// Show a command's failure; the chat goes on.
fn reported<T>(result: Result<T>) {
    if let Err(error) = result {
        report(&error);
    }
}
