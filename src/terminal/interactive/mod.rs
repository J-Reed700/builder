mod compaction;
mod cost;
mod driver;
#[cfg(all(test, unix))]
#[path = "../../../tests/support/mod.rs"]
mod gate_support;
mod images;
mod maintenance;
mod model_menu;
mod once;
mod overrides;
mod permissions;
mod review;
mod routing;
mod session_commands;
mod tasks;

pub(crate) use model_menu::pick as pick_model;
pub(crate) use once::run_once;
pub(crate) use overrides::{prewarm_gate_if_needed, served_ids};

use self::{
    compaction::{CompactionTask, start_compaction, wait_for_compaction},
    driver::drive_foreground,
    maintenance::{reap_memory_task, start_memory_task, stop_memory_task},
    overrides::{handle_effort_command, handle_model_command, handle_set_command},
    permissions::prompt_subagent_approval,
    routing::handle_routing_command,
    session_commands::{
        handle_approval_command, handle_connect_command, handle_escalate_command,
        handle_plan_command, handle_profile_command, handle_rewind_command, handle_undo_command,
        print_status_panel,
    },
    tasks::{InteractivePoll, handle_tasks_command, inspect_subagent_transcript},
};
use crate::commands;
use anyhow::{Context, Result, ensure};
use builder::terminal::ui;
use builder_app::{
    agent::{
        Agent, ApprovalMode, SubagentManager, estimate_history_tokens,
        format_subagent_completion_prompt, pending,
    },
    session::{self, Notice},
};
use builder_config::{self as config, Config, ProfileOverrides, Stack, TypedFlags};
use builder_core::domain::protocol::{Message, Role};
use builder_core::domain::session::{JournalRepository, TurnRepository};
use builder_core::domain::subagent::SubagentRepository;
use builder_provider::Endpoint;
use builder_store::Store;
use console::style;
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
};

pub(crate) struct SessionOptions {
    pub(crate) home: PathBuf,
    pub(crate) config_home: PathBuf,
    /// The user's config.
    pub(crate) config: Config,
    /// The stack the session started on: the profile, the trusted project's
    /// settings over the user's config, and the permissions they leave. Every
    /// switch of profile opens it again on the new profile.
    pub(crate) stack: Stack,
    /// This invocation's command-line flags as typed, with the endpoint they
    /// were typed for: a switch to another endpoint keeps only the portable
    /// part of them.
    pub(crate) typed: TypedFlags,
    /// The session's overrides with the project's values and the flags
    /// attached ([`builder_config::Resolved::overrides`]).
    pub(crate) overrides: ProfileOverrides,
    pub(crate) plain_requested: bool,
    /// The session is locked read-only ([`session::starting_approval`]).
    pub(crate) approval_locked: bool,
}

pub(crate) async fn run(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    initial_prompt: Option<String>,
    initial_images: Vec<String>,
    options: SessionOptions,
) -> Result<()> {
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
    ui::banner(
        &state.profile_name,
        &agent.profile.model,
        agent.workspace.root(),
        &agent.session,
        approval_label(agent.approval),
    );
    if let Some(line) = session_routing(state.overrides()) {
        eprintln!("  {}", style(ui::safe(&line)).dim());
    }
    let existing = store.messages(&agent.session)?;
    if existing.len() > 1 {
        eprintln!(
            "  {}",
            style(format!("Restored {} messages from disk", existing.len())).dim()
        );
        if let Some(answer) = restored_answer(&existing) {
            println!("\n{}\n", ui::safe(answer));
        }
        if let Some(list) = store
            .todos(&agent.session)?
            .filter(|list| !list.is_finished())
        {
            ui::print_todos(&list);
        }
    }
    if pending(&existing) {
        eprintln!("  Paused turn restored. Send a follow-up, /retry, /cancel, or /rewind.");
    }
    let mut memory_task = None;
    let mut compaction_task = None;
    let subagents = SubagentManager::new(true);
    // Subagents the last process left running are interrupted, and reports
    // this session never received are queued; they are delivered as the
    // composer goes idle, like any background report.
    match subagents.recover(store, &agent.session) {
        Ok(0) => {}
        Ok(waiting) => eprintln!(
            "  {waiting} subagent report{} from before the restart will be delivered.",
            if waiting == 1 { "" } else { "s" }
        ),
        Err(error) => report(&error),
    }
    if let Some(prompt) = initial_prompt {
        // The first prompt came from the command line or a pipe, so only
        // `--image` attaches; a file that cannot be used leaves it unsent, and
        // the session opens.
        let sent = prepare_images(agent, &prompt, Attach::Flags(&initial_images))
            .and_then(|prepared| submit_prepared(agent, store, prepared));
        if in_journal(&sent) {
            state.router.end_workflow();
        }
        match sent {
            Ok(()) => {
                if let Err(error) = drive_foreground(
                    agent,
                    store,
                    true,
                    &mut state,
                    &mut memory_task,
                    Some(std::sync::Arc::clone(&subagents)),
                )
                .await
                {
                    report(&error);
                }
            }
            Err(error) => report(&error),
        }
    }
    let mut editor = builder::terminal::input::Composer::default();
    if let Some(draft) = store.composer_draft(&agent.session)? {
        editor.set_draft(&draft)?;
        eprintln!("  Previous message restored as a draft; Enter sends it.");
    }
    let plain = plain_requested
        || std::env::var("TERM").is_ok_and(|term| term == "dumb")
        || !io::stdout().is_terminal();
    // A delivery of subagent reports that failed waits for the person's next
    // input before it is tried again, rather than failing at every prompt.
    let mut deliveries_held = false;
    loop {
        reap_memory_task(&mut memory_task);
        if let Err(error) = state.save_state(store, agent) {
            report(&error);
        }
        if let Some(req) = subagents.take_approval(Some(&agent.session)) {
            if !req.is_cancelled() {
                let allowed = prompt_subagent_approval(&req);
                let _ = req.respond(allowed);
            }
            continue;
        }
        let messages = store.messages(&agent.session)?;
        if memory_task.is_none()
            && compaction_task.is_none()
            && subagents.active_count(Some(&agent.session)) == 0
            && !pending(&messages)
        {
            memory_task =
                start_memory_task(agent, &state.home, &state.config, state.extraction_target());
        }
        let window = agent.effective_context().await;
        let status = composer_status(agent, &state, window, &messages, compaction_task.as_ref());
        let main_context_used = estimate_history_tokens(&messages, &agent.profile);
        // A paused turn waits for the person's /retry, /cancel, /rewind or
        // follow-up; a report is none of those.
        let deliver = !deliveries_held && !pending(&messages);
        let input = if plain && deliver && subagents.has_pending_completions(Some(&agent.session)) {
            // A line prompt cannot be interrupted while it waits, so a report
            // that arrived since is delivered before the next one.
            builder::terminal::input::Input::SubagentCompleted
        } else if plain {
            editor.read_plain()?
        } else {
            let mut poll = InteractivePoll {
                parent_session: agent.session.clone(),
                main_context_used,
                main_context_window: window,
                compaction: compaction_task.as_ref(),
                subagents: std::sync::Arc::clone(&subagents),
                deliver,
            };
            editor.read_interactive(&status, &mut poll)?
        };
        let prompt = match input {
            builder::terminal::input::Input::Submit(prompt) => {
                deliveries_held = false;
                prompt
            }
            builder::terminal::input::Input::SubagentApproval => {
                if let Some(req) = subagents.take_approval(Some(&agent.session))
                    && !req.is_cancelled()
                {
                    let allowed = prompt_subagent_approval(&req);
                    let _ = req.respond(allowed);
                }
                continue;
            }
            builder::terminal::input::Input::SubagentCompleted => {
                let completed = subagents.take_completions(Some(&agent.session));
                if !completed.is_empty() {
                    stop_memory_task(&mut memory_task).await;
                    let note = format_subagent_completion_prompt(&completed);
                    println!(
                        "\n  {} {}",
                        style("◐").cyan(),
                        style(format!(
                            "{} background subagent{} finished — delivering report…",
                            completed.len(),
                            if completed.len() == 1 { "" } else { "s" }
                        ))
                        .dim()
                    );
                    let ids: Vec<String> = completed
                        .iter()
                        .map(|item| item.session_id.clone())
                        .collect();
                    let submitted = agent.submit(store, &note);
                    if let Err(error) = &submitted
                        && !error.is::<builder_app::agent::SavedAwaitingInspection>()
                    {
                        // Not saved: queued again, for after the next input.
                        subagents.requeue(completed);
                        deliveries_held = true;
                        report(error);
                        continue;
                    }
                    // In the journal now, so delivered, even when the turn
                    // waits for an inspection.
                    let marked = store.set_subagents_delivered(&ids, true);
                    subagents.settle(&ids);
                    if let Err(error) = marked {
                        report(&error.context(
                            "The reports were delivered but could not be marked so; a restart may deliver them again",
                        ));
                    }
                    if let Err(error) = submitted {
                        report(&error);
                    } else if let Err(error) = drive_foreground(
                        agent,
                        store,
                        true,
                        &mut state,
                        &mut memory_task,
                        Some(std::sync::Arc::clone(&subagents)),
                    )
                    .await
                    {
                        report(&error);
                    }
                }
                continue;
            }
            builder::terminal::input::Input::InspectSubagent(session_id) => {
                if let Err(error) =
                    inspect_subagent_transcript(agent, store, &subagents, &session_id, plain)
                {
                    report(&error);
                }
                continue;
            }
            builder::terminal::input::Input::StopSubagent(call_id) => {
                if subagents.stop(&agent.session, &call_id) {
                    println!("\n  Stopped subagent.");
                }
                continue;
            }
            builder::terminal::input::Input::Exit => {
                if let Some(task) = compaction_task.as_mut() {
                    task.cancel();
                }
                if compaction_task.is_some()
                    && let Err(error) = wait_for_compaction(&mut compaction_task).await
                {
                    report(&error);
                }
                break;
            }
            builder::terminal::input::Input::Interrupt => {
                if compaction_task.is_none() {
                    break;
                }
                if let Some(task) = compaction_task.as_mut() {
                    task.cancel();
                }
                if let Err(error) = wait_for_compaction(&mut compaction_task).await {
                    report(&error);
                }
                continue;
            }
        };
        let line = prompt.trim();
        if line.is_empty() {
            continue;
        }
        // Any help request (`/help`, `/help <cmd>`, `<cmd> help|--help|-h`,
        // `<cmd> <subcmd> --help|-h`) renders immediately without queuing behind
        // compaction or running the command.
        if let Some(request) = ui::parse_help_request(line) {
            print_help_request(request);
            continue;
        }
        if compaction_task.is_some() {
            println!("\n  Message queued until context compaction finishes.");
            match wait_for_compaction(&mut compaction_task).await {
                Ok(true) => println!("  Context compacted · sending queued message."),
                Ok(false) => println!("  Compaction finished · sending queued message."),
                Err(error) => {
                    report(&error);
                    eprintln!("  Sending the queued message with the original context.");
                }
            }
        }
        match line {
            "/exit" | "/quit" => break,
            "/tasks" => {
                if let Err(error) = handle_tasks_command(agent, store, &subagents, plain) {
                    report(&error);
                }
            }
            command if command == "/help" || command.starts_with("/help ") => {
                print_help_request(
                    ui::parse_help_request(command).unwrap_or(ui::HelpRequest::Overview),
                );
            }
            command if command == "/schedule" || command.starts_with("/schedule ") => {
                let result = crate::commands::schedules::parse_slash(command).and_then(|args| {
                    crate::commands::schedules::handle(
                        &args,
                        store,
                        &state.config,
                        agent.workspace.root(),
                        Some(&state.profile_name),
                    )
                });
                if let Err(error) = result {
                    report(&error);
                }
            }
            "/trust" => {
                // The same review and question as `builder trust`.
                let said = crate::commands::trust::grant(
                    &mut state.config,
                    None,
                    &state.config_home,
                    agent.workspace.root(),
                    &mut crate::commands::trust::Prompt {
                        yes: false,
                        can_prompt: crate::commands::trust::may_prompt(
                            io::stdin().is_terminal(),
                            io::stderr().is_terminal(),
                        ),
                        input: &mut io::stdin().lock(),
                        output: &mut io::stderr(),
                    },
                );
                match said {
                    Ok(crate::commands::trust::Granted::Declined) => {
                        println!("{}", crate::commands::trust::Granted::Declined.message())
                    }
                    Ok(pinned) => println!("{} It applies at the next start.", pinned.message()),
                    Err(error) => report(&error),
                }
            }
            command if command == "/memory" || command.starts_with("/memory ") => {
                stop_memory_task(&mut memory_task).await;
                let args = command.strip_prefix("/memory").unwrap_or("").trim();
                handle_memory_command(args, agent, store, &mut state, plain).await;
            }
            "/settings" | "/pipeline" => {
                stop_memory_task(&mut memory_task).await;
                if let Err(error) = handle_settings_command(agent, store, &mut state, plain).await {
                    report(&error);
                }
            }
            command if command == "/model" || command.starts_with("/model ") => {
                stop_memory_task(&mut memory_task).await;
                let arg_str = command.strip_prefix("/model").unwrap_or("");
                let model_before = agent.profile.model.clone();
                if let Err(error) =
                    handle_model_command(arg_str, plain, agent, store, &mut state).await
                {
                    report(&error);
                } else {
                    state.note_model_choice(&model_before, &agent.profile.model);
                }
            }
            command if command == "/profile" || command.starts_with("/profile ") => {
                stop_memory_task(&mut memory_task).await;
                let arg_str = command.strip_prefix("/profile").unwrap_or("");
                if let Err(error) = handle_profile_command(arg_str, agent, store, &mut state).await
                {
                    report(&error);
                }
            }
            command if command == "/connect" || command.starts_with("/connect ") => {
                let arg_str = command.strip_prefix("/connect").unwrap_or("");
                if let Err(error) = handle_connect_command(arg_str, &mut state) {
                    report(&error);
                }
            }
            command if command == "/approval" || command.starts_with("/approval ") => {
                let arg_str = command.strip_prefix("/approval").unwrap_or("");
                if let Err(error) = handle_approval_command(arg_str, agent, &state) {
                    report(&error);
                }
            }
            command if command == "/plan" || command.starts_with("/plan ") => {
                stop_memory_task(&mut memory_task).await;
                let arg_str = command.strip_prefix("/plan").unwrap_or("");
                match handle_plan_command(arg_str, agent, store, &mut state).await {
                    Ok(Some(auto)) => {
                        let sent = agent.submit(store, &auto.prompt);
                        // The workflow is the router's: it lasts through a
                        // pause and `/retry`, and is saved with the routing,
                        // until its turn ends.
                        if in_journal(&sent) {
                            state.router.start_workflow(auto.workflow);
                        }
                        if let Err(error) = sent {
                            report(&error);
                        } else {
                            if let Err(error) = drive_foreground(
                                agent,
                                store,
                                true,
                                &mut state,
                                &mut memory_task,
                                Some(std::sync::Arc::clone(&subagents)),
                            )
                            .await
                            {
                                report(&error);
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => report(&error),
                }
            }
            command if command == "/escalate" || command.starts_with("/escalate ") => {
                stop_memory_task(&mut memory_task).await;
                let arg_str = command.strip_prefix("/escalate").unwrap_or("");
                if let Err(error) = handle_escalate_command(arg_str, agent, store, &mut state).await
                {
                    report(&error);
                }
            }
            command if command == "/effort" || command.starts_with("/effort ") => {
                stop_memory_task(&mut memory_task).await;
                let arg_str = command.strip_prefix("/effort").unwrap_or("");
                if let Err(error) = handle_effort_command(arg_str, agent, store, &mut state).await {
                    report(&error);
                }
            }
            command if command == "/routing" || command.starts_with("/routing ") => {
                stop_memory_task(&mut memory_task).await;
                let arg_str = command.strip_prefix("/routing").unwrap_or("");
                if let Err(error) = handle_routing_command(arg_str, agent, store, &mut state).await
                {
                    report(&error);
                }
            }
            command if command == "/set" || command.starts_with("/set ") => {
                stop_memory_task(&mut memory_task).await;
                let arg_str = command.strip_prefix("/set").unwrap_or("");
                let model_before = agent.profile.model.clone();
                if let Err(error) = handle_set_command(arg_str, agent, store, &mut state).await {
                    report(&error);
                } else {
                    state.note_model_choice(&model_before, &agent.profile.model);
                }
            }
            "/status" => {
                if let Err(error) =
                    print_status_panel(agent, store, &state, memory_task.as_ref()).await
                {
                    report(&error);
                }
            }
            "/cost" => {
                if let Err(error) = cost::print_cost_panel(agent, store) {
                    report(&error);
                }
            }
            "/history" | "/history archived" => {
                let history = if line == "/history archived" {
                    store.archived_messages(&agent.session)?
                } else {
                    store.history_messages(&agent.session)?
                };
                for message in history.iter().filter(|m| m.role != Role::System) {
                    println!(
                        "\n{}\n{}",
                        style(&message.role).bold(),
                        ui::safe(message.content.as_deref().unwrap_or("[tool call]"))
                    );
                }
            }
            "/todo" => match store.todos(&agent.session)? {
                Some(list) => ui::print_todos(&list),
                None => println!(
                    "No todo list yet. The agent writes one when it is ready to implement multi-step work."
                ),
            },
            "/cancel" => {
                stop_memory_task(&mut memory_task).await;
                match store.interrupt_turn(&agent.session, None) {
                    Ok(uncertain) => {
                        // The turn the workflow drove is over.
                        state.router.end_workflow();
                        println!(
                            "Pending response cancelled. Send your next instruction when ready."
                        );
                        if uncertain > 0 {
                            eprintln!(
                                "An interrupted tool has an uncertain outcome. Inspect the workspace before continuing."
                            );
                        }
                    }
                    Err(error) => report(&error),
                }
            }
            command if command == "/rewind" || command.starts_with("/rewind ") => {
                stop_memory_task(&mut memory_task).await;
                match handle_rewind_command(command, agent, store, &mut editor) {
                    // The turn the workflow drove was taken back.
                    Ok(()) => state.router.end_workflow(),
                    Err(error) => report(&error),
                }
            }
            command if command == "/undo" || command.starts_with("/undo ") => {
                stop_memory_task(&mut memory_task).await;
                match handle_undo_command(command, agent, store) {
                    // The turn the workflow drove was undone.
                    Ok(()) => state.router.end_workflow(),
                    Err(error) => report(&error),
                }
            }
            "/compact" => {
                stop_memory_task(&mut memory_task).await;
                match start_compaction(agent, &state.home, &state.config) {
                    Ok(task) => {
                        compaction_task = Some(task);
                        println!("Compaction started · enter a message to queue it.");
                    }
                    Err(error) => report(&error),
                }
            }
            "/clear" => {
                stop_memory_task(&mut memory_task).await;
                let uncertain = store.close_pending_turn(&agent.session)?;
                match store.clear(&agent.session) {
                    Ok(archived) => {
                        state.reset_for_new_conversation();
                        // The new conversation's model has seen no file.
                        agent.workspace.restore_observed(Default::default());
                        // `/plan` outlives the conversation; saved now, not
                        // at the next run.
                        if let Err(error) = state.save_state(store, agent) {
                            report(&error);
                        }
                        if !plain {
                            use crossterm::{
                                cursor, execute,
                                terminal::{Clear, ClearType},
                            };
                            let _ =
                                execute!(io::stdout(), cursor::MoveTo(0, 0), Clear(ClearType::All));
                        }
                        println!(
                            "Conversation cleared ({} messages archived); starting fresh. The transcript remains in /history archived. Workspace changes are not undone.",
                            archived
                        );
                        if uncertain > 0 {
                            eprintln!(
                                "An interrupted tool has an uncertain outcome. Inspect the workspace before continuing."
                            );
                        }
                    }
                    Err(error) => report(&error),
                }
            }
            "/retry" => {
                // An automated workflow the paused turn was in goes on.
                if let Err(error) = drive_foreground(
                    agent,
                    store,
                    true,
                    &mut state,
                    &mut memory_task,
                    Some(std::sync::Arc::clone(&subagents)),
                )
                .await
                {
                    report(&error);
                }
            }
            _ if line.starts_with("/attach ") && !line.contains('\n') => {
                stop_memory_task(&mut memory_task).await;
                let path = line.trim_start_matches("/attach ").trim();
                match agent
                    .workspace
                    .execute(&builder_tools::Action::ReadFile {
                        path: path.into(),
                        start_line: None,
                        end_line: None,
                    })
                    .await
                {
                    Ok(content) => {
                        let text = format!(
                            "{}{path}\n\n{content}\n\nPlease acknowledge this file; I will send my task next.",
                            builder_core::domain::markers::ATTACHMENT_HEADER
                        );
                        let sent = agent.submit(store, &text);
                        if in_journal(&sent) {
                            state.router.end_workflow();
                        }
                        match sent {
                            Ok(()) => {
                                if let Err(error) = drive_foreground(
                                    agent,
                                    store,
                                    true,
                                    &mut state,
                                    &mut memory_task,
                                    Some(std::sync::Arc::clone(&subagents)),
                                )
                                .await
                                {
                                    report(&error);
                                }
                            }
                            Err(error) => report(&error),
                        }
                    }
                    Err(error) => report(&error),
                }
            }
            command if command == "/review" || command.starts_with("/review ") => {
                let arguments = command.strip_prefix("/review").unwrap_or("");
                if let Err(error) = review::handle_review_command(
                    arguments,
                    agent,
                    store,
                    &mut state,
                    &mut memory_task,
                )
                .await
                {
                    report(&error);
                }
            }
            command if command == "/image" || command.starts_with("/image ") => {
                stop_memory_task(&mut memory_task).await;
                let args = command.strip_prefix("/image").unwrap_or("");
                let sent = prepare_images(agent, args, Attach::Command)
                    .and_then(|prepared| submit_prepared(agent, store, prepared));
                if in_journal(&sent) {
                    state.router.end_workflow();
                }
                match sent {
                    Ok(()) => {
                        if let Err(error) = drive_foreground(
                            agent,
                            store,
                            true,
                            &mut state,
                            &mut memory_task,
                            Some(std::sync::Arc::clone(&subagents)),
                        )
                        .await
                        {
                            report(&error);
                        }
                    }
                    Err(error) => report(&error),
                }
            }
            _ if let Some(problem) = builder::terminal::input::unknown_command(line) => {
                eprintln!("{problem}")
            }
            _ => {
                stop_memory_task(&mut memory_task).await;
                let sent = prepare_images(agent, &prompt, Attach::Composer)
                    .and_then(|prepared| submit_prepared(agent, store, prepared));
                if in_journal(&sent) {
                    state.router.end_workflow();
                }
                match sent {
                    Ok(()) => {
                        if let Err(error) = drive_foreground(
                            agent,
                            store,
                            true,
                            &mut state,
                            &mut memory_task,
                            Some(std::sync::Arc::clone(&subagents)),
                        )
                        .await
                        {
                            report(&error);
                        }
                    }
                    Err(error) => report(&error),
                }
            }
        }
    }
    subagents.stop_all();
    subagents
        .wait_until_idle(std::time::Duration::from_secs(5))
        .await;
    stop_memory_task(&mut memory_task).await;
    if let Err(error) = state.save_state(store, agent) {
        report(&error);
    }
    eprintln!(
        "\n  {} builder resume {}\n",
        style("Saved. Continue with").dim(),
        &agent.session[..8]
    );
    Ok(())
}

fn print_help_request(request: ui::HelpRequest) {
    match request {
        ui::HelpRequest::Overview => println!("\n{}", ui::help(ui::panel::width())),
        ui::HelpRequest::Detail(command) => {
            println!("\n{}", ui::command_detail(command, ui::panel::width()))
        }
        ui::HelpRequest::Unknown(name) => {
            println!("Unknown command {name:?}. Type /help for the full list.")
        }
    }
}

fn approval_label(mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::Ask => "approve changes",
        ApprovalMode::ReadOnly => "read only",
        ApprovalMode::Trust => "auto · all tools approved",
    }
}

fn composer_status(
    agent: &Agent<Endpoint>,
    state: &session::Session,
    window: usize,
    messages: &[Message],
    compaction_task: Option<&CompactionTask>,
) -> String {
    if let Some(task) = compaction_task {
        return task.status();
    }
    let used = estimate_history_tokens(messages, &agent.profile);
    let percent = used.saturating_mul(100) / window.max(1);
    let state_label = if pending(messages) {
        "Paused: send a follow-up or /retry"
    } else {
        "Saved"
    };
    let mode_prefix = if state.router.plan_mode() {
        "PLAN ON · "
    } else {
        ""
    };
    format!(
        "{mode_prefix}{state_label} · {} · {} · {percent}% context",
        state.profile_name,
        approval_label(agent.approval),
    )
}

async fn handle_memory_command(
    args: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    plain: bool,
) {
    use builder::terminal::input::memory::{Choice, Setting};
    use builder_app::memory::ops::StoreMemories;
    if !args.is_empty() {
        let result = match commands::memory::parse_repl(args) {
            Ok((command, json)) => {
                commands::memory::execute(&command, &agent.workspace, &state.config, store, plain)
                    .await
                    .and_then(|output| output.map_or(Ok(()), |output| output.print(json)))
            }
            Err(usage) => {
                eprintln!("{}", usage.render());
                return;
            }
        };
        if let Err(error) = result {
            report(&error);
        }
        return;
    }
    let counts = StoreMemories::new(store, &agent.workspace).counts().ok();
    let setting = match builder::terminal::input::memory::choose_with_counts(
        &state.config.memory,
        counts,
        plain,
    ) {
        Ok(None) => return println!("Memory settings unchanged."),
        Err(error) => return report(&anyhow::anyhow!("{error}")),
        Ok(Some(Choice::Browse)) => {
            let mut notes = StoreMemories::new(store, &agent.workspace);
            if let Err(error) =
                builder::terminal::input::memory::manage(&mut notes, &state.config.memory, plain)
            {
                report(&anyhow::anyhow!("{error}"));
            }
            return;
        }
        Ok(Some(Choice::Consolidate)) => {
            let result = commands::memory::execute(
                &crate::cli::MemoryCommand::Consolidate,
                &agent.workspace,
                &state.config,
                store,
                plain,
            )
            .await
            .and_then(|output| output.map_or(Ok(()), |output| output.print(false)));
            if let Err(error) = result {
                report(&error);
            }
            return;
        }
        Ok(Some(Choice::Setting(setting))) => setting,
    };
    let update = async {
        // Set up on a copy, then save only if the settings the menu
        // showed are still the ones on disk.
        let shown = state.config.memory.clone();
        let mut staged = state.config.clone();
        match setting {
            Setting::Local => {
                commands::memory::setup_local_memory(&mut staged, &state.home).await?
            }
            Setting::Lexical => {
                staged.memory.enabled = true;
                staged.memory.embedding_backend = config::EmbeddingBackend::Lexical;
            }
            Setting::Disabled => staged.memory.enabled = false,
        }
        let memory = builder_app::memory::MemoryRuntime::from_config(&staged)?;
        let ((), warning) = state.config.update(&state.config_home, None, |latest| {
            ensure!(
                latest.memory == shown,
                "Memory settings changed during setup; reopen /memory before saving"
            );
            latest.memory = staged.memory;
            Ok(())
        })?;
        commands::config::report_unflushed(warning);
        agent.memory = memory;
        println!("Memory settings saved and applied to this session.");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = update {
        report(&error);
    }
}

async fn handle_settings_command(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    plain: bool,
) -> Result<()> {
    let shown = Config::load(&state.config_home)?
        .profiles
        .get(&state.profile_name)
        .context("Session profile no longer exists")?
        .pipeline
        .clone();
    let config_home = state.config_home.clone();
    let profile_name = state.profile_name.clone();
    let mut unflushed = None;
    let changed = builder::terminal::input::pipeline::edit(
        &agent.profile.pipeline,
        &state.profile_name,
        plain,
        |settings| {
            state
                .config
                .update(&config_home, None, |latest| {
                    let profile = latest
                        .profiles
                        .get_mut(&profile_name)
                        .context("Session profile no longer exists")?;
                    ensure!(
                        profile.pipeline == shown,
                        "Pipeline settings changed elsewhere. Cancel and reopen this menu to reload them."
                    );
                    profile.pipeline = settings.clone();
                    profile.validate()
                })
                .map(|((), warning)| unflushed = warning)
                .map_err(|e| format!("Could not save: {e}"))
        },
    );
    commands::config::report_unflushed(unflushed);
    match changed {
        Ok(Some(settings)) => {
            // Saved already: failing to apply them is reported as such.
            state
                .apply_pipeline(settings, agent, store)
                .await
                .context("Pipeline settings were saved but could not be applied to this session")?;
            println!(
                "Pipeline settings saved for {} and applied to this session.",
                ui::safe(&state.profile_name)
            );
        }
        Ok(None) => println!("Settings unchanged."),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// The routing roles a session set for itself (`/routing`, `/set routing.*`),
/// for the banner: they are saved with the session and swap models when its
/// phase changes, and nothing else on screen says they are in force.
fn session_routing(overrides: &builder_config::ProfileOverrides) -> Option<String> {
    let roles = overrides
        .iter()
        .filter_map(|(key, action)| {
            let role = key.strip_prefix("routing.")?.to_owned();
            Some(match action {
                builder_config::OverrideAction::Set(value) => format!("{role} {value}"),
                builder_config::OverrideAction::Unset => format!("{role} unset"),
            })
        })
        .collect::<Vec<_>>();
    (!roles.is_empty()).then(|| {
        format!(
            "Routing set in this session: {} (/routing shows it, /routing reset drops it)",
            roles.join(" · ")
        )
    })
}

fn restored_answer(messages: &[Message]) -> Option<&str> {
    if pending(messages) {
        return None;
    }
    messages
        .last()
        .filter(|message| message.role == Role::Assistant && message.tool_calls.is_empty())
        .and_then(|message| message.content.as_deref())
}

/// What the terminal shows of the session service, which returns data and
/// never prints.
pub(crate) trait TerminalSession {
    /// [`session::Session::reload_config`] for a command about to read the
    /// config: a failure is shown, and the command goes on with the last good
    /// copy.
    fn refresh_config_from_disk(&mut self);
    /// Show what the session's use cases had to say since the last time, in
    /// order.
    fn tell(&mut self);
}

impl TerminalSession for session::Session {
    fn refresh_config_from_disk(&mut self) {
        if let Err(error) = self.reload_config() {
            report(&error.context("Config could not be reloaded"));
        }
    }

    fn tell(&mut self) {
        for notice in self.take_notices() {
            match notice {
                Notice::Note(note) => eprintln!("  {}", ui::safe(&note)),
                Notice::Problem(error) => report(&error),
            }
        }
    }
}

/// A session on `profile` of `config`, for tests: its stack has no project
/// layer, and the agent runs `overrides` over the profile.
#[cfg(test)]
pub(crate) fn session_for_tests(
    home: &std::path::Path,
    config: Config,
    profile: &str,
    overrides: ProfileOverrides,
) -> session::Session {
    let stack = Stack::open(&config, &[], Some(profile)).unwrap();
    let running = overrides.apply_to(stack.base()).unwrap();
    let typed = TypedFlags::for_stack(ProfileOverrides::default(), &stack);
    session::Session::new(
        home.into(),
        home.into(),
        config,
        stack,
        typed,
        overrides,
        &running,
    )
}

fn report(error: &anyhow::Error) {
    eprintln!(
        "\n{} {}\n",
        style("!").yellow(),
        ui::safe(&format!("{error:#}"))
    );
}

/// How a message's pictures are found.
pub(crate) enum Attach<'a> {
    /// Typed or dropped into the composer: an existing image file named by an
    /// image extension is attached, anything else stays text.
    Composer,
    /// `/image PATH [text]`: the first token must be an image, and why not is said.
    Command,
    /// `--image PATH`: only the named files, each checked; the text is never searched.
    Flags(&'a [String]),
}

/// Find the pictures of a message and attach their bytes. An error means
/// nothing is sent.
pub(crate) fn prepare_images<P>(
    agent: &Agent<P>,
    text: &str,
    attach: Attach<'_>,
) -> Result<images::Prepared> {
    use images as input;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let origin = input::Origin {
        cwd: agent.workspace.root(),
        home: home.as_deref(),
    };
    match attach {
        Attach::Composer => Ok(input::extract(text, &origin)),
        Attach::Command => input::extract_explicit(text, &origin),
        Attach::Flags([]) => Ok(input::Prepared::plain(text)),
        Attach::Flags(paths) => input::attach_paths(text, paths, &origin),
    }
}

/// Send the message, one transcript line per attached picture.
/// Whether a message is in the journal: sent, or saved while its turn waits
/// for an inspection ([`builder_app::agent::SavedAwaitingInspection`]). A
/// message from the person ends an automated workflow left paused from then.
pub(crate) fn in_journal(sent: &Result<()>) -> bool {
    match sent {
        Ok(()) => true,
        Err(error) => error.is::<builder_app::agent::SavedAwaitingInspection>(),
    }
}

pub(crate) fn submit_prepared<P: builder_provider::Provider>(
    agent: &Agent<P>,
    store: &mut Store,
    prepared: images::Prepared,
) -> Result<()> {
    agent.submit_with_images(store, &prepared.text, prepared.images.clone())?;
    for image in &prepared.images {
        eprintln!(
            "  {} {}",
            style("attached").dim(),
            ui::safe(&image.summary())
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::Profile;
    use builder_core::domain::session::SessionRepository;

    #[test]
    fn the_banner_names_the_routing_roles_a_session_set() {
        let mut overrides = builder_config::ProfileOverrides::default();
        assert_eq!(session_routing(&overrides), None);
        overrides
            .apply_assignments(&["model=qwen3.8-27b".into()])
            .unwrap();
        assert_eq!(session_routing(&overrides), None, "only routing is named");
        overrides
            .apply_assignments(&[
                "routing.planner=qwen3.8-27b".into(),
                "routing.implementer=qwen4-35b-a3b".into(),
            ])
            .unwrap();
        let line = session_routing(&overrides).unwrap();
        assert!(
            line.contains("implementer qwen4-35b-a3b · planner qwen3.8-27b")
                && line.contains("/routing reset"),
            "{line}"
        );
    }

    /// The names the REPL's dispatch `match` handles, read from its own source.
    fn dispatched_commands() -> std::collections::BTreeSet<String> {
        dispatched_in(include_str!("mod.rs"))
    }

    fn dispatched_in(source: &str) -> std::collections::BTreeSet<String> {
        let start = source.find("match line {").expect("dispatch match");
        let end = source[start..]
            .find("unknown_command(line)")
            .expect("end of dispatch")
            + start;
        let mut names = std::collections::BTreeSet::new();
        for piece in source[start..end].split("\"/").skip(1) {
            let name: String = piece.chars().take_while(char::is_ascii_lowercase).collect();
            if !name.is_empty() {
                names.insert(format!("/{name}"));
            }
        }
        names
    }

    #[test]
    fn every_command_the_repl_dispatches_is_in_the_command_table() {
        use builder::presentation::command_table::{ALIASES, find};
        let dispatched = dispatched_commands();
        assert!(dispatched.contains("/memory"), "{dispatched:?}");
        for name in &dispatched {
            assert!(
                find(name).is_some() || ALIASES.iter().any(|(alias, _)| alias == name),
                "{name} is dispatched by the REPL but missing from the command table"
            );
        }
    }

    #[test]
    fn an_arm_missing_from_the_table_is_what_the_scan_would_report() {
        let source = "match line {\n  \"/status\" => {}\n  \"/zzz-new\" | \"/zzz\" => {}\n}\nunknown_command(line)";
        let dispatched = dispatched_in(source);
        assert!(dispatched.contains("/zzz"), "{dispatched:?}");
        assert!(builder::presentation::command_table::find("/zzz").is_none());
        assert!(builder::presentation::command_table::find("/status").is_some());
    }

    #[test]
    fn every_command_in_the_table_is_dispatched_by_the_repl() {
        let dispatched = dispatched_commands();
        for command in builder::presentation::command_table::COMMANDS {
            assert!(
                dispatched.contains(command.name),
                "{} is in the command table but the REPL does not dispatch it",
                command.name
            );
        }
    }

    #[tokio::test]
    async fn settings_sync_keeps_applying_the_servers_context_window() {
        use axum::{Json, Router, routing::get};

        let app = Router::new().route(
            "/props",
            get(|| async {
                Json(serde_json::json!({
                    "total_slots": 2,
                    "default_generation_settings": {"n_ctx": 16_384}
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let base_profile = Profile {
            base_url: format!("http://{addr}/v1"),
            context_tokens: 196_608,
            max_output_tokens: 8_192,
            ..Profile::default()
        };
        let config = Config {
            memory: Default::default(),
            permissions: Default::default(),
            trusted_workspaces: Default::default(),
            default_profile: "local".into(),
            profiles: std::collections::BTreeMap::from([("local".into(), base_profile.clone())]),
            ..Default::default()
        };
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_pipeline_assignments(&["subagents=false".into()])
            .unwrap();
        let effective = overrides.apply_to(&base_profile).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("test", "local", workspace.path(), "sys")
            .unwrap();
        let mut agent = Agent::new(
            Endpoint::new(effective.clone()).unwrap(),
            effective,
            builder_tools::Workspace::unenforced(workspace.path()).unwrap(),
            session,
            ApprovalMode::ReadOnly,
            None,
        );

        let fit = agent.context_fit().await.expect("server props should fit");
        assert_eq!(fit.server, 16_384);
        assert_eq!(agent.effective_context().await, 16_384);

        let mut updated_pipeline = base_profile.pipeline.clone();
        updated_pipeline.planning = false;
        let mut state =
            crate::interactive::session_for_tests(home.path(), config, "local", overrides);
        state
            .apply_pipeline(updated_pipeline, &mut agent, &mut store)
            .await
            .unwrap();

        // The profile keeps the configured window; the server's is applied on
        // top of it however the profile is rebuilt.
        assert_eq!(agent.profile.context_tokens, 196_608);
        assert_eq!(agent.effective_context().await, 16_384);
        assert!(!agent.profile.pipeline.planning);
        assert!(state.overrides().get("pipeline.subagents").is_none());
        assert!(!state.stack.base().pipeline.planning);
        server.abort();
    }

    #[test]
    fn restore_never_presents_an_older_answer_as_the_pending_turn() {
        let completed = Message::text(Role::Assistant, "old clarification");
        assert_eq!(
            restored_answer(std::slice::from_ref(&completed)),
            Some("old clarification")
        );

        let pending_turn = vec![
            Message::text(Role::User, "first request"),
            completed,
            Message::text(Role::User, "current instruction"),
        ];
        assert_eq!(restored_answer(&pending_turn), None);
    }
}
