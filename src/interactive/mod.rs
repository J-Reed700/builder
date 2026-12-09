mod compaction;
mod driver;
mod maintenance;
mod overrides;
mod permissions;
mod session_commands;

pub(crate) use driver::drive;
pub(crate) use overrides::{picker_catalog, picker_option, prewarm_gate_if_needed};

use self::{
    compaction::{CompactionTask, start_compaction, wait_for_compaction},
    driver::drive_foreground,
    maintenance::{reap_memory_task, start_memory_task, stop_memory_task},
    overrides::{handle_model_command, handle_set_command},
    session_commands::{
        SessionState, handle_escalate_command, handle_plan_command, handle_profile_command,
        print_status_panel,
    },
};
use crate::commands;
use anyhow::{Context, Result, ensure};
use builder::{
    agent::{Agent, ApprovalMode, estimate_history_tokens, pending},
    ui,
};
use builder_core::{
    config::{self, Config, Profile, ProfileOverrides},
    protocol::{Message, Role},
    store::Store,
};
use builder_provider::Endpoint;
use console::style;
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
};

pub(crate) struct SessionOptions {
    pub(crate) profile_name: String,
    pub(crate) home: PathBuf,
    pub(crate) config_home: PathBuf,
    pub(crate) config: Config,
    pub(crate) base_profile: Profile,
    pub(crate) overrides: ProfileOverrides,
    pub(crate) plain_requested: bool,
}

pub(crate) async fn run(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    initial_prompt: Option<String>,
    options: SessionOptions,
) -> Result<()> {
    let SessionOptions {
        profile_name,
        home,
        config_home,
        config,
        base_profile,
        overrides,
        plain_requested,
    } = options;
    let mut state = SessionState::new(
        profile_name,
        home,
        config_home,
        config,
        base_profile,
        overrides,
    );
    ui::banner(
        &state.profile_name,
        &agent.profile.model,
        agent.workspace.root(),
        &agent.session,
        approval_label(agent.approval),
    );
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
    if let Some(prompt) = initial_prompt {
        agent.submit(store, &prompt)?;
        if let Err(error) = drive_foreground(agent, store, true, &mut state, &mut memory_task).await
        {
            report(&error);
        }
    }
    let mut editor = builder::input::Composer::default();
    if let Some(draft) = store.composer_draft(&agent.session)? {
        editor.set_draft(&draft)?;
        eprintln!("  Previous message restored as a draft; Enter sends it.");
    }
    let plain = plain_requested
        || std::env::var("TERM").is_ok_and(|term| term == "dumb")
        || !io::stdout().is_terminal();
    loop {
        reap_memory_task(&mut memory_task);
        let messages = store.messages(&agent.session)?;
        if memory_task.is_none() && compaction_task.is_none() && !pending(&messages) {
            memory_task = start_memory_task(agent, &state.home, &state.config);
        }
        let status = composer_status(agent, &state, &messages, compaction_task.as_ref());
        let input = if plain {
            editor.read_plain()?
        } else if compaction_task.is_some() {
            let initial_status = status.clone();
            editor.read_with_status(&initial_status, || {
                compaction_task.as_ref().map(CompactionTask::status)
            })?
        } else {
            editor.read(&status)?
        };
        let prompt = match input {
            builder::input::Input::Submit(prompt) => prompt,
            builder::input::Input::Exit => {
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
            builder::input::Input::Interrupt => {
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
            "/help" => println!("\n{}", ui::help(ui::panel::width())),
            command if command == "/schedule" || command.starts_with("/schedule ") => {
                let result = builder::scheduler::commands::parse_slash(command).and_then(|args| {
                    builder::scheduler::commands::handle(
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
            "/memory" => {
                stop_memory_task(&mut memory_task).await;
                handle_memory_command(agent, &mut state, plain).await;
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
                if let Err(error) = handle_model_command(
                    arg_str,
                    plain,
                    agent,
                    store,
                    &state.config_home,
                    &state.profile_name,
                    &mut state.config,
                    &mut state.base_profile,
                    &mut state.overrides,
                )
                .await
                {
                    report(&error);
                } else {
                    state
                        .router
                        .sync_external_model(agent.profile.model.clone());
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
            command if command == "/plan" || command.starts_with("/plan ") => {
                stop_memory_task(&mut memory_task).await;
                let arg_str = command.strip_prefix("/plan").unwrap_or("");
                if let Err(error) = handle_plan_command(arg_str, agent, store, &mut state).await {
                    report(&error);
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
            command if command == "/set" || command.starts_with("/set ") => {
                stop_memory_task(&mut memory_task).await;
                let arg_str = command.strip_prefix("/set").unwrap_or("");
                if let Err(error) = handle_set_command(
                    arg_str,
                    agent,
                    store,
                    &state.config_home,
                    &state.profile_name,
                    &mut state.config,
                    &mut state.base_profile,
                    &mut state.overrides,
                )
                .await
                {
                    report(&error);
                } else {
                    state
                        .router
                        .sync_external_model(agent.profile.model.clone());
                }
            }
            "/status" => {
                if let Err(error) =
                    print_status_panel(agent, store, &state, memory_task.as_ref()).await
                {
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
                if let Err(error) =
                    compaction::handle_rewind_command(command, agent, store, &mut editor)
                {
                    report(&error);
                }
            }
            command if command == "/undo" || command.starts_with("/undo ") => {
                stop_memory_task(&mut memory_task).await;
                if let Err(error) = compaction::handle_undo_command(command, agent, store) {
                    report(&error);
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
                        state.router.reset_for_new_conversation();
                        state.permissions.clear_session_grants();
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
                if let Err(error) =
                    drive_foreground(agent, store, true, &mut state, &mut memory_task).await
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
                            builder_core::markers::ATTACHMENT_HEADER
                        );
                        match agent.submit(store, &text) {
                            Ok(()) => {
                                if let Err(error) = drive_foreground(
                                    agent,
                                    store,
                                    true,
                                    &mut state,
                                    &mut memory_task,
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
            _ if builder::input::is_unknown_command(line) => {
                eprintln!("Unknown command. Type /help.")
            }
            _ => {
                stop_memory_task(&mut memory_task).await;
                match agent.submit(store, &prompt) {
                    Ok(()) => {
                        if let Err(error) =
                            drive_foreground(agent, store, true, &mut state, &mut memory_task).await
                        {
                            report(&error);
                        }
                    }
                    Err(error) => report(&error),
                }
            }
        }
    }
    stop_memory_task(&mut memory_task).await;
    eprintln!(
        "\n  {} builder resume {}\n",
        style("Saved. Continue with").dim(),
        &agent.session[..8]
    );
    Ok(())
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
    state: &SessionState,
    messages: &[Message],
    compaction_task: Option<&CompactionTask>,
) -> String {
    if let Some(task) = compaction_task {
        return task.status();
    }
    let used = estimate_history_tokens(messages, &agent.profile);
    let percent = used.saturating_mul(100) / agent.profile.context_tokens.max(1);
    let state_label = if pending(messages) {
        "Paused: send a follow-up or /retry"
    } else {
        "Saved"
    };
    let mode_prefix = if state.plan_mode { "PLAN · " } else { "" };
    format!(
        "{mode_prefix}{state_label} · {} · {} · {percent}% context",
        state.profile_name,
        approval_label(agent.approval),
    )
}

async fn handle_memory_command(agent: &mut Agent<Endpoint>, state: &mut SessionState, plain: bool) {
    let chosen = builder::input::memory::choose(&state.config.memory, plain);
    match chosen {
        Ok(None) => println!("Memory settings unchanged."),
        Err(error) => report(&anyhow::anyhow!("{error}")),
        Ok(Some(mode)) => {
            let update = async {
                let mut latest = Config::load(&state.config_home)?;
                let baseline = latest.memory.clone();
                match mode {
                    builder::input::memory::Mode::Local => {
                        commands::memory::setup_local_memory(&mut latest, &state.home).await?
                    }
                    builder::input::memory::Mode::Lexical => {
                        latest.memory.enabled = true;
                        latest.memory.embedding_backend = config::EmbeddingBackend::Lexical;
                    }
                    builder::input::memory::Mode::Disabled => latest.memory.enabled = false,
                }
                let mut current = Config::load(&state.config_home)?;
                ensure!(
                    current.memory == baseline,
                    "Memory settings changed during setup; reopen /memory before saving"
                );
                current.memory = latest.memory;
                let memory = builder::memory::MemoryRuntime::from_config(&current)?;
                current.save(&state.config_home)?;
                agent.memory = memory;
                state.config = current;
                println!("Memory settings saved and applied to this session.");
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(error) = update {
                report(&error);
            }
        }
    }
}

async fn handle_settings_command(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
    plain: bool,
) -> Result<()> {
    let baseline = Config::load(&state.config_home)?
        .profiles
        .get(&state.profile_name)
        .context("Session profile no longer exists")?
        .pipeline
        .clone();
    let config_home = state.config_home.clone();
    let profile_name = state.profile_name.clone();
    let changed = builder::input::pipeline::edit(
        &agent.profile.pipeline,
        &state.profile_name,
        plain,
        |settings| {
            let persist = || -> Result<()> {
                let mut latest = Config::load(&config_home)?;
                let profile = latest
                    .profiles
                    .get_mut(&profile_name)
                    .context("Session profile no longer exists")?;
                ensure!(
                    profile.pipeline == baseline,
                    "Pipeline settings changed elsewhere. Cancel and reopen this menu to reload them."
                );
                profile.pipeline = settings.clone();
                profile.validate()?;
                latest.save(&config_home)?;
                Ok(())
            };
            persist().map_err(|e| format!("Could not save: {e}"))
        },
    );
    match changed {
        Ok(Some(settings)) => {
            sync_pipeline_settings(
                settings,
                &state.profile_name,
                &mut state.config,
                &mut state.base_profile,
                &mut state.overrides,
                agent,
                store,
            )
            .await;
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

fn restored_answer(messages: &[Message]) -> Option<&str> {
    if pending(messages) {
        return None;
    }
    messages
        .last()
        .filter(|message| message.role == Role::Assistant && message.tool_calls.is_empty())
        .and_then(|message| message.content.as_deref())
}

fn report(error: &anyhow::Error) {
    eprintln!(
        "\n{} {}\n",
        style("!").yellow(),
        ui::safe(&format!("{error:#}"))
    );
}

async fn sync_pipeline_settings(
    settings: builder_core::config::PipelineSettings,
    profile_name: &str,
    config: &mut Config,
    base_profile: &mut Profile,
    overrides: &mut ProfileOverrides,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
) {
    base_profile.pipeline = settings.clone();
    if let Some(profile) = config.profiles.get_mut(profile_name) {
        profile.pipeline = settings.clone();
    }
    let _ = overrides.reset_key("pipeline");
    let _ = store.save_session_overrides(&agent.session, overrides);
    if let Ok(effective) = overrides.apply_to(base_profile) {
        if agent.reconfigure_endpoint(effective.clone()).await.is_err() {
            agent.profile = effective;
            let _ = agent.fit_context().await;
        }
    } else {
        agent.profile.pipeline = settings;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn settings_sync_preserves_server_fitted_context_window() {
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
        let mut base_profile = Profile {
            base_url: format!("http://{addr}/v1"),
            context_tokens: 196_608,
            max_output_tokens: 8_192,
            ..Profile::default()
        };
        let mut config = Config {
            memory: Default::default(),
            permissions: Default::default(),
            trusted_workspaces: Default::default(),
            default_profile: "local".into(),
            profiles: std::collections::BTreeMap::from([("local".into(), base_profile.clone())]),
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
        let mut agent = Agent {
            extensions: None,
            provider: Endpoint::new(effective.clone()).unwrap(),
            memory: None,
            profile: effective,
            workspace: builder_tools::Workspace::new(workspace.path()).unwrap(),
            session,
            approval: ApprovalMode::ReadOnly,
            max_rounds: None,
        };

        let fit = agent.fit_context().await.expect("server props should fit");
        assert_eq!(fit.server, 16_384);
        assert_eq!(agent.profile.context_tokens, 16_384);
        assert_eq!(agent.provider.runtime().context_tokens, 16_384);

        let mut updated_pipeline = base_profile.pipeline.clone();
        updated_pipeline.planning = false;
        sync_pipeline_settings(
            updated_pipeline,
            "local",
            &mut config,
            &mut base_profile,
            &mut overrides,
            &mut agent,
            &mut store,
        )
        .await;

        assert_eq!(agent.profile.context_tokens, 16_384);
        assert_eq!(agent.provider.runtime().context_tokens, 16_384);
        assert!(!agent.profile.pipeline.planning);
        assert!(overrides.get("pipeline.subagents").is_none());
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
