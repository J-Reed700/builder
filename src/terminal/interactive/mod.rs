/// Print a line into the full-screen TUI transcript when active, or stdout otherwise.
macro_rules! tui_println {
    () => {
        if !builder::terminal::tui::is_active() {
            println!();
        }
    };
    ($($arg:tt)*) => {
        builder::terminal::tui::out::println(format!($($arg)*))
    };
}

/// Print a diagnostic/status line into the full-screen TUI transcript when active, or stderr otherwise.
macro_rules! tui_eprintln {
    () => {
        if !builder::terminal::tui::is_active() {
            eprintln!();
        }
    };
    ($($arg:tt)*) => {
        builder::terminal::tui::out::eprintln(format!($($arg)*))
    };
}

mod ask_user;
mod chat;
mod compaction;
mod cost;
mod driver;
#[cfg(all(test, unix))]
#[path = "../../../tests/support/mod.rs"]
mod gate_support;
mod images;
mod model_menu;
mod once;
mod overrides;
mod permissions;
mod review;
mod routing;
pub(crate) mod sdk;
mod session_commands;
mod tasks;

pub(crate) use model_menu::pick as pick_model;
pub(crate) use once::run_once;
pub(crate) use overrides::{prewarm_gate_if_needed, served_ids};
pub(crate) use sdk::{Failure, Reported, RunSdkOptions};

use crate::commands;
use anyhow::{Context, Result, ensure};
use builder::terminal::{input::file_picker::ATTACHED_FILE, tui, ui};
use builder_app::maintenance::{self, IdleWorker};
use builder_app::{
    agent::{Agent, pending},
    session::{self, Notice},
};
use builder_config::{self as config, Config, ProfileOverrides, Stack, TypedFlags};
use builder_core::domain::protocol::{Message, Role};
use builder_core::domain::session::TurnRepository;
use builder_provider::Endpoint;
use builder_store::Store;
use console::style;
use std::path::PathBuf;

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
    let _composer_context = builder::terminal::input::enter_session_context(
        agent.workspace.root().to_path_buf(),
        options.home.clone(),
    );
    let mut chat = chat::Chat::open(agent, store, options).await?;
    let start_outcome = chat.run_session_start().await;
    if let Some(ctx) = start_outcome.joined_context() {
        tui::out::notice(&ctx);
    }
    if let Some(prompt) = initial_prompt {
        chat.send_initial(&prompt, &initial_images).await;
    }
    let result = match chat.restore_draft() {
        Ok(()) => chat.converse().await,
        Err(error) => Err(error),
    };
    chat.close().await;
    result
}

fn print_help_request(request: ui::HelpRequest) {
    let w = tui::panel_width();
    match request {
        ui::HelpRequest::Overview => {
            tui::out::card("Help", tui::state::SystemTone::Accent, &ui::help(w));
        }
        ui::HelpRequest::Detail(command) => {
            tui::out::card(
                format!("Help · {}", command.name),
                tui::state::SystemTone::Accent,
                &ui::command_detail(command, w),
            );
        }
        ui::HelpRequest::Unknown(name) => {
            tui::out::warning(format!(
                "Unknown command {name:?}. Type /help for the full list."
            ));
        }
    }
}

pub(crate) use ui::approval_label;

/// Idle maintenance for `agent`'s session until its next turn, on stores
/// opened on the session's home.
fn start_idle_work(agent: &Agent<Endpoint>, state: &session::Session) -> Option<IdleWorker> {
    let home = state.home.clone();
    maintenance::start(agent, &state.config, state.extraction_target(), move || {
        Store::open(&home)
    })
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
                tui::out::eprintln(usage.render().to_string());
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
        Ok(None) => return tui::out::println("Memory settings unchanged."),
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
        tui::out::println("Memory settings saved and applied to this session.");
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
            tui::out::println(format!(
                "Pipeline settings saved for {} and applied to this session.",
                ui::safe(&state.profile_name)
            ));
        }
        Ok(None) => tui::out::println("Settings unchanged."),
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
            "Routing in this session: {} (/routing reset drops it)",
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
                Notice::Note(note) => tui::out::eprintln(format!("  {}", ui::safe(&note))),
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
    if tui::is_active() {
        tui::out::warning(format!("! {}", ui::safe(&format!("{error:#}"))));
    } else {
        eprintln!(
            "\n{} {}\n",
            style("!").yellow(),
            ui::safe(&format!("{error:#}"))
        );
    }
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
        Attach::Composer => {
            // Only what the person typed: a path inside a file attached with
            // `@` is that file's text, not a picture they chose to send.
            let typed = text.find(ATTACHED_FILE).unwrap_or(text.len());
            let mut prepared = input::extract(&text[..typed], &origin);
            prepared.text.push_str(&text[typed..]);
            Ok(prepared)
        }
        Attach::Command => input::extract_explicit(text, &origin),
        Attach::Flags([]) => Ok(input::Prepared::plain(text)),
        Attach::Flags(paths) => input::attach_paths(text, paths, &origin),
    }
}

/// The turn the session's latest message from a user started, for the
/// full-screen transcript: what is shown from here on is taken back with it.
pub(crate) fn mark_turn(store: &Store, session: &str) {
    if tui::is_active()
        && let Ok(seq) = store.rewind_cutoff_seq(session, 1)
    {
        tui::mark_turn(seq);
    }
}

/// The card of a saved message the composer did not show itself, such as a
/// queued one: hides raw expanded `<attached_file>` bodies behind a compact
/// badge while keeping the person's prompt text intact.
fn user_card_text(prepared: &images::Prepared) -> String {
    let typed = prepared
        .text
        .find(ATTACHED_FILE)
        .map_or(prepared.text.as_str(), |idx| &prepared.text[..idx])
        .trim_end();
    let attached_files = prepared.text.matches(ATTACHED_FILE).count();
    let mut badges = Vec::new();
    if attached_files > 0 {
        badges.push(format!(
            "{attached_files} {} attached",
            if attached_files == 1 { "file" } else { "files" }
        ));
    }
    if !prepared.images.is_empty() {
        badges.push(format!(
            "{} {}",
            prepared.images.len(),
            if prepared.images.len() == 1 {
                "image"
            } else {
                "images"
            }
        ));
    }
    if badges.is_empty() {
        typed.to_owned()
    } else if typed.is_empty() {
        format!("[{}]", badges.join(" · "))
    } else {
        format!("{typed}\n[{}]", badges.join(" · "))
    }
}

/// Send the message with optional per-turn runtime context (e.g. from
/// `UserPromptSubmit` hooks), pushing the user card in TUI mode once durably
/// committed and printing one transcript line per attached picture. `shown` is
/// the card's text when the person saw something shorter than what is sent.
pub(crate) fn submit_prepared_with_context<P: builder_provider::Provider>(
    agent: &Agent<P>,
    store: &mut Store,
    prepared: images::Prepared,
    context: Option<&str>,
    shown: Option<&str>,
) -> Result<()> {
    let submitted = agent.submit_with_images_and_context(
        store,
        &prepared.text,
        prepared.images.clone(),
        context,
    );
    if builder_app::agent::in_journal(&submitted) {
        if tui::is_active() {
            mark_turn(store, &agent.session);
            tui::push_user_message(shown.map_or_else(|| user_card_text(&prepared), str::to_owned));
        }
        for image in &prepared.images {
            if tui::is_active() {
                tui::out::notice(format!("attached {}", ui::safe(&image.summary())));
                continue;
            }
            eprintln!(
                "  {} {}",
                style("attached").dim(),
                ui::safe(&image.summary())
            );
            eprintln!(
                "{}",
                images::render_attachment_preview(
                    image,
                    builder::terminal::input::is_plain_terminal(false)
                )
            );
        }
    }
    submitted
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::agent::ApprovalMode;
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

    #[test]
    fn a_picture_is_attached_only_where_the_person_named_it() {
        let dir = tempfile::tempdir().unwrap();
        let png: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
            0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, b'I',
            b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0, 5, 0, 1, 0xff,
            0x89, 0x99, 0x3d, 0x1d, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ];
        for name in ["typed.png", "quoted.png"] {
            std::fs::write(dir.path().join(name), png).unwrap();
        }
        let agent = Agent::new(
            (),
            Profile::default(),
            builder_tools::Workspace::unenforced(dir.path()).unwrap(),
            "session".to_owned(),
            ApprovalMode::Ask,
            None,
        );
        let attached = format!("{ATTACHED_FILE}\"notes.md\">\nsee ./quoted.png\n</attached_file>");
        let text = format!("compare ./typed.png{attached}");
        let prepared = prepare_images(&agent, &text, Attach::Composer).unwrap();
        assert_eq!(prepared.images.len(), 1, "{}", prepared.text);
        assert!(prepared.text.ends_with(&attached), "{}", prepared.text);
    }

    /// The names the REPL's dispatch `match` handles, read from its own source.
    fn dispatched_commands() -> std::collections::BTreeSet<String> {
        dispatched_in(include_str!("chat.rs"))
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
            // Help is answered as a line is read, before the line waits for a
            // compaction or reaches the dispatch (`ui::parse_help_request`).
            if command.name == "/help" {
                continue;
            }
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
            context_tokens: Some(196_608),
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
        assert_eq!(fit.window, 16_384);
        assert_eq!(fit.lowered_from, Some(196_608));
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
        assert_eq!(agent.profile.context_tokens, Some(196_608));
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
