use crate::cli::{Cli, MemoryCommand};
use anyhow::{Context, Result};
use builder::terminal::{
    tui,
    ui::{self, memory as memory_ui, panel},
};
use builder_app::memory::{
    MemoryRuntime,
    ops::{Memories, MemoryError, Scope, StoreMemories},
};
use builder_config::{
    self as config, Config, ConfigBaseline, Profile, ProfileOverrides, SessionInputs,
};
use builder_core::domain::memory::MemoryReader;
use builder_core::domain::session::{SessionLocks, SessionRepository};
use builder_store::Store;
use builder_tools::Workspace;
use std::{io::IsTerminal, path::Path};

/// What a memory command produced: the JSON `--json` prints and the panel a
/// terminal shows. Both are built from the same result.
pub(crate) struct Output {
    json: serde_json::Value,
    panel: String,
}

impl Output {
    fn new(json: serde_json::Value, panel: String) -> Self {
        Self { json, panel }
    }

    pub(crate) fn print(&self, json: bool) -> Result<()> {
        if json {
            tui::out::println(ui::safe(&serde_json::to_string_pretty(&self.json)?));
        } else if tui::is_active() {
            tui::out::card("Memory", tui::state::SystemTone::Accent, &self.panel);
        } else {
            tui::out::println(format!("\n{}", self.panel.trim_end_matches('\n')));
        }
        Ok(())
    }
}

/// Commands that read or change stored notes. `builder memory` and `/memory`
/// both run these, so they cannot disagree about scope or wording.
pub(crate) async fn execute(
    command: &MemoryCommand,
    workspace: &Workspace,
    config: &Config,
    store: &mut Store,
    plain: bool,
) -> Result<Option<Output>> {
    let width = if tui::is_active() {
        tui::panel_width()
    } else {
        panel::width()
    };
    let mut notes = StoreMemories::new(store, workspace);
    let output = match command {
        MemoryCommand::Status => {
            let (project, user) = notes.counts()?;
            Output::new(
                serde_json::json!({"settings":config.memory,"checkout_records":project,"user_preferences":user,"storage":"SQLite; revisions retained; memory never grants permissions"}),
                memory_ui::status(&config.memory, project, user, width),
            )
        }
        MemoryCommand::List { user } => {
            let scope = Scope::from_user_flag(*user);
            let entries = notes.list(scope)?;
            Output::new(
                serde_json::json!(entries.iter().map(|e| &e.memory).collect::<Vec<_>>()),
                memory_ui::list(scope, &entries, width),
            )
        }
        MemoryCommand::Get {
            key,
            revision,
            user,
        } => {
            let scope = Scope::from_user_flag(*user);
            match notes.get(scope, key, *revision) {
                Ok(entry) => Output::new(
                    serde_json::json!(&entry.memory),
                    memory_ui::get(&entry, width),
                ),
                Err(MemoryError::NotFound { .. }) => Output::new(
                    serde_json::Value::Null,
                    memory_ui::missing(scope, key, width),
                ),
                Err(error) => return Err(error.into()),
            }
        }
        MemoryCommand::Search { query, user } => {
            let query = query.join(" ");
            let runtime =
                MemoryRuntime::from_config(config)?.unwrap_or_else(MemoryRuntime::lexical);
            let result = notes
                .search(&runtime, Scope::from_user_flag(*user), &query)
                .await?;
            Output::new(
                result.raw.clone(),
                memory_ui::search(&query, &result, width),
            )
        }
        MemoryCommand::Remember { key, text, user: _ } => {
            let saved = notes.remember(key, &text.join(" "))?;
            Output::new(
                serde_json::json!(&saved),
                memory_ui::remembered(&saved, width),
            )
        }
        MemoryCommand::Forget { key, user } => {
            let scope = Scope::from_user_flag(*user);
            let gone = notes.forget(scope, key)?;
            Output::new(
                serde_json::json!({"forgotten":key,"note":"Original transcript and revision audit remain"}),
                memory_ui::forgotten(scope, &gone, width),
            )
        }
        MemoryCommand::Pin { key, user } | MemoryCommand::Unpin { key, user } => {
            let scope = Scope::from_user_flag(*user);
            let pinned = matches!(command, MemoryCommand::Pin { .. });
            let memory = notes.set_pinned(scope, key, pinned)?;
            Output::new(
                serde_json::json!(&memory),
                memory_ui::pinned(scope, &memory, width),
            )
        }
        MemoryCommand::Consolidate => {
            let report = notes.consolidate()?;
            Output::new(
                serde_json::json!(&report),
                memory_ui::consolidated(&report, width),
            )
        }
        MemoryCommand::Browse => {
            builder::terminal::input::memory::manage(&mut notes, &config.memory, plain)?;
            return Ok(None);
        }
        MemoryCommand::Enable { .. }
        | MemoryCommand::Disable
        | MemoryCommand::Task { .. }
        | MemoryCommand::Refresh { .. }
        | MemoryCommand::Index => {
            anyhow::bail!("This memory command runs from the command line: buildog memory ...")
        }
    };
    Ok(Some(output))
}

/// `/memory <words>` is parsed as `builder memory <words>`, so the two accept
/// the same commands and flags.
pub(crate) fn parse_repl(args: &str) -> Result<(MemoryCommand, bool), clap::Error> {
    #[derive(clap::Parser)]
    #[command(no_binary_name = true, name = "/memory")]
    struct Repl {
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: MemoryCommand,
    }
    let parsed = <Repl as clap::Parser>::try_parse_from(args.split_whitespace())?;
    Ok((parsed.command, parsed.json))
}

pub(crate) async fn run(
    command: &MemoryCommand,
    cli: &Cli,
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
    home: &Path,
    store: &mut Store,
) -> Result<()> {
    let workspace = Workspace::read_only(&cli.workspace)?;
    let asked = matches!(
        cli.command,
        Some(crate::cli::Command::Memory { json: true, .. })
    );
    let json = asked || !std::io::stdout().is_terminal();
    let width = if tui::is_active() {
        tui::panel_width()
    } else {
        panel::width()
    };
    let output = match command {
        MemoryCommand::Enable {
            local: _,
            lexical,
            embedding_profile,
            query_prefix,
            document_prefix,
            embedding_revision,
        } => {
            // Set up on a copy: nothing is saved unless the result is usable.
            let mut staged = config.clone();
            staged.memory.enabled = true;
            if let Some(value) = query_prefix {
                staged.memory.query_prefix = value.clone();
            }
            if let Some(value) = document_prefix {
                staged.memory.document_prefix = value.clone();
            }
            if let Some(value) = embedding_revision {
                staged.memory.embedding_revision = value.clone();
            }
            if *lexical {
                staged.memory.embedding_backend = config::EmbeddingBackend::Lexical;
            } else if let Some(name) = embedding_profile {
                staged.memory.embedding_backend = config::EmbeddingBackend::Remote;
                staged.memory.embedding_profile = Some(name.clone());
            } else {
                setup_local_memory(&mut staged, home).await?;
            }
            MemoryRuntime::from_config(&staged)?;
            let ((), warning) = config.update(config_home, Some(baseline), |latest| {
                latest.memory = staged.memory;
                Ok(())
            })?;
            super::config::report_unflushed(warning);
            Output::new(
                serde_json::json!({"enabled":true,"backend":config.memory.embedding_backend,"local_model_dir":config.memory.local_model_dir,"note":"Restart running sessions to load memory settings"}),
                memory_ui::enabled(&config.memory, width),
            )
        }
        MemoryCommand::Disable => {
            let ((), warning) = config.update(config_home, Some(baseline), |latest| {
                latest.memory.enabled = false;
                Ok(())
            })?;
            super::config::report_unflushed(warning);
            Output::new(
                serde_json::json!({"enabled":false}),
                memory_ui::disabled(width),
            )
        }
        MemoryCommand::Task { session } => {
            let task = store.memory_task(&store.resolve(session)?.id)?;
            Output::new(
                serde_json::json!(task),
                memory_ui::task(task.as_ref(), width),
            )
        }
        MemoryCommand::Refresh { session } => {
            let saved = store.resolve(session)?;
            let _guard = store.lock(&saved.id)?;
            let workspace = Workspace::read_only(Path::new(&saved.workspace))?;
            let gate = config::Gate::read(workspace.root(), &config.trusted_workspaces)?;
            let profile = extraction_profile(
                config,
                &gate,
                cli.profile.as_deref().or(Some(&saved.profile)),
            )?;
            let provider = MemoryRuntime::extraction_provider(&profile)?;
            let runtime = MemoryRuntime::from_config(config)?.context("Enable memory first")?;
            let extracted = runtime
                .extract(
                    &provider,
                    store,
                    &saved.id,
                    &workspace,
                    true,
                    (&profile, &mut |_| {}),
                )
                .await?;
            runtime.index_pending(store, &workspace).await?;
            let records = store.memory_list(&MemoryRuntime::scope(&workspace))?.len();
            Output::new(
                serde_json::json!({"session":saved.id,"workspace":workspace.root(),"extracted":extracted,"checkout_records":records}),
                memory_ui::refreshed(&saved.id, extracted, records, width),
            )
        }
        MemoryCommand::Index => {
            let runtime = MemoryRuntime::from_config(config)?.context("Enable memory first")?;
            runtime.index_pending(store, &workspace).await?;
            Output::new(
                serde_json::json!({"processed":"up to two missing vectors; repeat to drain queue"}),
                memory_ui::indexed(width),
            )
        }
        other => match execute(other, &workspace, config, store, cli.plain).await? {
            Some(output) => output,
            None => return Ok(()),
        },
    };
    output.print(json)
}

/// The profile `memory refresh` extracts with, derived as a running session
/// derives it, so [`Config::check_run`] applies:
/// `memory.extraction_profile`, else `routing.small`, else the profile `requested`
/// names.
fn extraction_profile(
    config: &Config,
    gate: &config::Gate,
    requested: Option<&str>,
) -> Result<Profile> {
    let (stack, running) = builder_app::bootstrap::startup::start_profile(
        config,
        gate,
        requested,
        &ProfileOverrides::default(),
    )?;
    let inputs = SessionInputs::default();
    let target = match stack.extraction_target(config, &inputs)? {
        Some(profile) => Some(profile),
        None => stack.utility_target(config, &running.profile, &inputs)?,
    };
    Ok(target.unwrap_or(running.profile))
}

pub(crate) async fn setup_local_memory(config: &mut Config, home: &Path) -> Result<()> {
    let directory = home.join("models").join("all-MiniLM-L6-v2");
    tui::out::eprintln("Preparing local embeddings (~91 MB download on first setup)…");
    tokio::time::timeout(
        std::time::Duration::from_secs(300),
        builder_embedding::install(&directory),
    )
    .await
    .context("Local model setup deadline exceeded; rerun to resume completed files")??;
    let local = builder_embedding::LocalEmbedding::new(Some(directory.clone()));
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        local.embed("Local embedding readiness check"),
    )
    .await
    .context("Local model readiness deadline exceeded")??;
    config.memory.enabled = true;
    config.memory.embedding_backend = config::EmbeddingBackend::Local;
    config.memory.local_model_dir = Some(directory);
    config.memory.embedding_profile = None;
    config.memory.query_prefix.clear();
    config.memory.document_prefix.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Home {
        _dir: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
    }

    impl Home {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                workspace: Workspace::unenforced(dir.path()).unwrap(),
                store: Store::open(dir.path()).unwrap(),
                _dir: dir,
            }
        }

        /// What typing `/memory <args>` in a session does.
        async fn repl(&mut self, args: &str) -> Result<Option<Output>> {
            let (command, _) = parse_repl(args).map_err(|e| anyhow::anyhow!("{e}"))?;
            execute(
                &command,
                &self.workspace,
                &Config::default(),
                &mut self.store,
                true,
            )
            .await
        }

        fn user_notes(&self) -> usize {
            self.store.memory_list("@user").unwrap().len()
        }
    }

    #[tokio::test]
    async fn repl_forget_needs_user_for_a_user_preference_exactly_like_the_cli() {
        let mut home = Home::new();
        home.repl("remember indent four spaces please")
            .await
            .unwrap();
        assert_eq!(home.user_notes(), 1);
        let saved = home
            .store
            .memory_get("@user", "indent", None)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.text, "four spaces please",
            "the text is the rest of the line"
        );

        // A typo that matches a user preference must not delete it.
        let error = home.repl("forget indent").await.err().unwrap();
        assert!(error.to_string().contains("Memory not found"), "{error}");
        assert_eq!(home.user_notes(), 1);

        home.repl("forget indent --user").await.unwrap();
        assert_eq!(home.user_notes(), 0);
    }

    #[tokio::test]
    async fn repl_and_cli_parse_one_grammar_and_refuse_what_only_the_cli_runs() {
        let mut home = Home::new();
        let (_, json) = parse_repl("list --user --json").unwrap();
        assert!(json);
        assert!(parse_repl("forget").is_err(), "a key is required");
        for command in ["enable --lexical", "disable", "index"] {
            let error = home.repl(command).await.err().unwrap();
            assert!(
                error.to_string().contains("command line"),
                "{command}: {error}"
            );
        }
        home.repl("remember k v").await.unwrap();
        home.repl("pin k --user").await.unwrap();
        home.repl("unpin k --user").await.unwrap();
        home.repl("list").await.unwrap();
        home.repl("get k --user").await.unwrap();
        home.repl("search v").await.unwrap();
        home.repl("status").await.unwrap();
        home.repl("consolidate").await.unwrap();
    }

    /// The `/memory` help row must stay in step with the grammar this REPL
    /// parses: every documented subcommand parses here, and the row documents
    /// exactly the subcommands a session runs. The CLI-only variants
    /// (enable, disable, task, refresh, index) are absent on purpose; they
    /// run from the command line, not from a session.
    #[test]
    fn the_help_row_documents_exactly_the_subcommands_this_repl_runs() {
        let row = builder::presentation::command_table::COMMANDS
            .iter()
            .find(|command| command.name == "/memory")
            .expect("the /memory row is in the command table");
        let documented: Vec<&str> = row
            .options
            .iter()
            .map(|option| option.term.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(
            documented,
            [
                "status",
                "list",
                "get",
                "search",
                "remember",
                "forget",
                "pin",
                "unpin",
                "consolidate",
                "browse",
                "--user",
                "--revision",
                "--json"
            ],
            "the /memory help row and the REPL grammar drifted apart"
        );
        // Each documented subcommand and flag parses here in a session-shaped invocation.
        for (term, sample) in [
            ("status", "status"),
            ("list", "list --user --json"),
            ("get", "get a-key --revision 1 --user"),
            ("search", "search words"),
            ("remember", "remember a-key text"),
            ("forget", "forget a-key --user"),
            ("pin", "pin a-key --user"),
            ("unpin", "unpin a-key --user"),
            ("consolidate", "consolidate"),
            ("browse", "browse"),
        ] {
            assert!(
                documented.contains(&term),
                "{term} parses in the REPL but is not documented"
            );
            parse_repl(sample)
                .unwrap_or_else(|error| panic!("`/memory {sample}` does not parse: {error}"));
        }
    }

    #[test]
    fn refresh_extracts_with_the_extraction_profile_else_the_small_one_else_the_chat_profile() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let profile = |model: &str| Profile {
            base_url: format!("https://{model}.example.test/v1"),
            model: model.into(),
            ..Profile::default()
        };
        config
            .profiles
            .insert("cheap".into(), profile("cheap-model"));
        config.profiles.insert("tiny".into(), profile("tiny-model"));
        let default = config.default_profile.clone();
        let gate = config::Gate::read(dir.path(), &config.trusted_workspaces).unwrap();
        let model = |config: &Config| extraction_profile(config, &gate, None).unwrap().model;

        // Neither is set: the chat's own profile.
        assert_eq!(model(&config), Profile::default().model);

        // `routing.small` is the next choice...
        config.profiles.get_mut(&default).unwrap().routing.small =
            Some(builder_config::RoleTarget {
                profile: Some("tiny".into()),
                model: None,
            });
        assert_eq!(model(&config), "tiny-model");

        // ...and `memory.extraction_profile` beats it.
        config.memory.extraction_profile = Some("cheap".into());
        assert_eq!(model(&config), "cheap-model");
    }
}
