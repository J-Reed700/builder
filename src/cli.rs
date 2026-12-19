use builder_app::agent::ApprovalMode;
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "builder",
    version,
    about = "A terminal coding agent for OpenAI-compatible model servers."
)]
pub struct Cli {
    #[arg(
        long,
        global = true,
        env = "BUILDER_HOME",
        help = "Configuration and session storage directory"
    )]
    pub home: Option<PathBuf>,
    #[arg(short, long, global = true, help = "Endpoint profile")]
    pub profile: Option<String>,
    /// Override the configured model for this run without modifying config.toml.
    #[arg(short = 'm', long, global = true)]
    pub model: Option<String>,
    /// Query the server for available models and choose one interactively before starting.
    #[arg(long, global = true)]
    pub pick_model: bool,
    /// Override the configured API base URL for this run without modifying config.toml.
    #[arg(long, global = true, value_name = "URL")]
    pub base_url: Option<String>,
    /// Reasoning effort for this run: none, minimal, low, medium, high, xhigh
    /// or max. `/effort` in a session shows what a level sends.
    #[arg(long, global = true, value_name = "LEVEL")]
    pub effort: Option<builder_config::ReasoningEffort>,
    /// Override a profile, completion, extra_body, or pipeline setting for this run.
    #[arg(long = "set", global = true, value_name = "KEY=VALUE")]
    pub set: Vec<String>,
    /// Override a pipeline setting for this invocation; repeat for multiple settings.
    #[arg(long = "pipeline", global = true, value_name = "KEY=VALUE")]
    pub pipeline: Vec<String>,
    #[arg(short = 'C', long, global = true, default_value = ".")]
    pub workspace: PathBuf,
    /// How actions that need approval are treated (default: ask). A resumed
    /// session keeps the mode it was left in unless this is given, except
    /// trust, which it never resumes unasked.
    #[arg(long, global = true, value_enum)]
    pub approval: Option<Approval>,
    /// Automatically approve file edits and shell commands (same as --approval trust).
    #[arg(long = "auto", global = true, conflicts_with = "approval")]
    pub auto: bool,
    /// Use a simple line prompt for terminals without cursor/paste support.
    #[arg(long, global = true)]
    pub plain: bool,
    /// Stop after this many model rounds. By default a run continues until
    /// its work is done; loop guards still stop a run that stalls.
    #[arg(long, global=true, value_parser=clap::value_parser!(u16).range(1..=1000))]
    pub max_rounds: Option<u16>,
    #[command(subcommand)]
    pub command: Option<Command>,
}
#[derive(Clone, Copy, ValueEnum)]
pub enum Approval {
    Ask,
    ReadOnly,
    Trust,
}
impl From<Approval> for ApprovalMode {
    fn from(value: Approval) -> Self {
        match value {
            Approval::Ask => Self::Ask,
            Approval::ReadOnly => Self::ReadOnly,
            Approval::Trust => Self::Trust,
        }
    }
}

#[cfg(test)]
mod approval_tests {
    use super::{Approval, ApprovalMode};
    use clap::ValueEnum;

    /// `--approval` takes the names every other frontend reads.
    #[test]
    fn each_approval_flag_value_is_the_mode_of_that_name() {
        for flag in Approval::value_variants() {
            let name = flag.to_possible_value().unwrap();
            let mode = ApprovalMode::from(*flag);
            assert_eq!(name.get_name(), mode.name());
            assert_eq!(name.get_name().parse::<ApprovalMode>(), Ok(mode));
        }
        assert_eq!(Approval::value_variants().len(), ApprovalMode::ALL.len());
    }
}
#[derive(Subcommand)]
pub enum Command {
    /// Create and manage persistent local automations.
    Schedule(crate::commands::schedules::ScheduleArgs),
    /// Run saved automations independently of any terminal conversation.
    Daemon {
        /// Execute at most one due or queued job, then exit.
        #[arg(long)]
        once: bool,
        /// Print a service definition for installation with the OS service manager.
        #[arg(long, value_enum, conflicts_with = "once")]
        service: Option<crate::commands::service::ServiceFormat>,
    },
    /// Control this workspace from a browser directly or through Builder Gateway.
    Remote {
        #[command(subcommand)]
        command: Option<RemoteCommand>,
        #[arg(long, default_value = "127.0.0.1:7432")]
        listen: std::net::SocketAddr,
        /// Exact browser origin, e.g. https://builder.example.com (no trailing slash).
        #[arg(long)]
        origin: Option<String>,
    },
    /// Start interactive chat (also the default command).
    Chat {
        prompt: Option<String>,
        /// Attach an image file to the first prompt; repeatable.
        #[arg(long = "image", value_name = "PATH", requires = "prompt")]
        images: Vec<String>,
    },
    /// Run one task. Use '-' to read the prompt from stdin.
    Run {
        prompt: String,
        #[arg(long)]
        session: Option<String>,
        /// Attach an image file; repeatable. Paths written in the prompt are
        /// never attached on their own.
        #[arg(long = "image", value_name = "PATH")]
        images: Vec<String>,
    },
    /// Reopen a saved session and retry any unfinished turn. Without SESSION,
    /// pick one from a list (the most recent when not run at a terminal).
    Resume { session: Option<String> },
    /// List durable sessions.
    Sessions,
    /// Export a complete conversation as JSON or Markdown.
    Export {
        session: String,
        #[arg(long)]
        json: bool,
    },
    /// Manage local and hosted endpoint profiles.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Inspect, enable, update, or forget persistent memory.
    Memory {
        /// Print JSON even on a terminal (output that is not a terminal is always JSON).
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: MemoryCommand,
    },
    /// Trust a workspace's own hooks, MCP servers and project settings,
    /// pinned to the files as they are now (default: the current workspace).
    /// Shows what they would do and asks first.
    Trust {
        path: Option<PathBuf>,
        /// Trust without the review and the question, for scripts. Read the
        /// files first: this pins them as they are.
        #[arg(long)]
        yes: bool,
    },
    /// Stop trusting a workspace (default: the current workspace).
    Untrust { path: Option<PathBuf> },
    /// Check configuration, storage, and endpoint model discovery.
    Doctor,
    /// List models advertised by the active endpoint.
    Models {
        /// Ask every chat profile's server, not only the active one. Each
        /// profile's credentials are sent to its own endpoint.
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
pub enum RemoteCommand {
    /// Connect this workspace to a Builder Gateway over an outbound WebSocket.
    Connect {
        /// Exact public gateway origin, e.g. https://builder.example.com.
        gateway: String,
        /// Single-use code generated by the authenticated gateway dashboard.
        #[arg(long)]
        code: Option<String>,
        /// Pair successfully and exit; intended for background-service installers.
        #[arg(long)]
        pair_only: bool,
    },
}
#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Inspect or configure the selected profile's research pipeline.
    Pipeline {
        #[command(subcommand)]
        command: PipelineCommand,
    },
    /// Create a default config if one does not exist.
    Init,
    /// Import custom endpoint models from Continue YAML or OpenCode JSON/JSONC.
    Import {
        path: PathBuf,
        #[arg(long, value_enum)]
        format: ImportFormat,
        /// Replace profiles with matching names.
        #[arg(long)]
        replace: bool,
        /// Select the imported chat model as the default.
        #[arg(long)]
        activate: bool,
    },
    /// Update the selected profile's server model ID, preserving all other settings.
    Model {
        #[arg(id = "profile_model", value_name = "MODEL")]
        model: String,
    },
    /// Print configuration with API keys and header values redacted. With
    /// `--effective`, print the profile a session would run instead.
    Show {
        /// Print the effective profile and where each setting came from: your
        /// profile, the trusted project's files, and this command's flags.
        #[arg(long)]
        effective: bool,
    },
    /// Check the whole configuration, project files included, for settings
    /// that name profiles that do not exist, invalid values and unset
    /// credential variables.
    Validate,
    /// Save one or more KEY=VALUE settings (the keys `--set` takes) into the
    /// selected profile in config.toml.
    Set {
        #[arg(required = true, value_name = "KEY=VALUE")]
        assignments: Vec<String>,
    },
    /// Remove a profile, unless it is the default or something still uses it.
    Remove { name: String },
    /// List the built-in provider presets `connect` takes.
    Presets,
    /// Add a profile from a built-in provider preset (see `presets`); an
    /// existing profile is never replaced.
    Connect {
        /// A preset id or alias.
        preset: String,
        /// Profile name; defaults to the preset's id.
        #[arg(long)]
        name: Option<String>,
        /// Make the new profile the default.
        #[arg(long)]
        default: bool,
    },
    /// Add a profile; an existing one is never replaced. URL includes /v1 if
    /// required by your server.
    /// `--api anthropic` talks to Claude directly (base URL defaults to
    /// https://api.anthropic.com/v1).
    Add {
        name: String,
        /// Wire protocol: openai (any OpenAI-compatible server), openai-responses,
        /// anthropic (Claude) or gemini.
        #[arg(long, value_enum, default_value_t = ApiArg::Openai)]
        api: ApiArg,
        /// Required except for anthropic profiles, which default to Anthropic.
        #[arg(long)]
        base_url: Option<String>,
        #[arg(long)]
        model: String,
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long)]
        no_stream: bool,
        #[arg(long)]
        no_tools: bool,
        /// The most context a request may fill. Left out, it is what the
        /// server reports for its loaded model (65536 when it reports none).
        #[arg(long)]
        context_tokens: Option<usize>,
        #[arg(long, default_value_t = 16384)]
        max_output_tokens: usize,
    },
    /// Choose the default endpoint profile.
    Use { name: String },
    /// Store a credential override on the selected profile (read from stdin,
    /// never from argv). Accepts a Claude API key (sk-ant-api…) or a Claude
    /// Pro/Max OAuth token (sk-ant-oat…, from `claude setup-token`). Overrides
    /// ANTHROPIC_OAUTH_TOKEN / ANTHROPIC_API_KEY and any api_key_env.
    Token {
        /// Remove the stored override and fall back to environment variables.
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ApiArg {
    Openai,
    OpenaiResponses,
    Anthropic,
    Gemini,
}
impl From<ApiArg> for builder_config::Api {
    fn from(value: ApiArg) -> Self {
        match value {
            ApiArg::Openai => Self::OpenAi,
            ApiArg::OpenaiResponses => Self::OpenAiResponses,
            ApiArg::Anthropic => Self::Anthropic,
            ApiArg::Gemini => Self::Gemini,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ImportFormat {
    Continue,
    Opencode,
}
impl From<ImportFormat> for builder_config::import::Format {
    fn from(value: ImportFormat) -> Self {
        match value {
            ImportFormat::Continue => Self::Continue,
            ImportFormat::Opencode => Self::OpenCode,
        }
    }
}

impl Cli {
    /// Whether this invocation starts a conversation at a terminal, the only
    /// kind that may stop to ask the user anything (such as whether to trust
    /// the workspace). `run`, `doctor`, `models` and every other command
    /// never prompt.
    pub fn is_interactive(&self) -> bool {
        matches!(
            self.command,
            None | Some(Command::Chat { .. } | Command::Resume { .. })
        )
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.typed_approval().unwrap_or(ApprovalMode::Ask)
    }

    /// The approval mode typed on the command line (`--approval`, or `--auto`
    /// for trust), if one was.
    pub fn typed_approval(&self) -> Option<ApprovalMode> {
        if self.auto {
            Some(ApprovalMode::Trust)
        } else {
            self.approval.map(Into::into)
        }
    }

    /// Build validated runtime profile overrides from CLI flags
    /// (`--pipeline`, `--set`, `--base-url`, `--effort`). `--model` is not
    /// among them: its text is resolved against the config first (see
    /// `commands::config::open_selected_stack`).
    pub fn profile_overrides(&self) -> anyhow::Result<builder_config::ProfileOverrides> {
        let mut overrides = builder_config::ProfileOverrides::default();
        overrides.apply_pipeline_assignments(&self.pipeline)?;
        overrides.apply_assignments(&self.set)?;
        if let Some(url) = &self.base_url {
            overrides.set_base_url(url)?;
        }
        if let Some(effort) = self.effort {
            overrides.parse_and_apply(&format!("reasoning_effort={effort}"))?;
        }
        Ok(overrides)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_is_global_and_maps_to_trust_without_changing_the_default() {
        assert_eq!(
            Cli::try_parse_from(["builder"]).unwrap().approval_mode(),
            ApprovalMode::Ask
        );
        for args in [
            vec!["builder", "--auto"],
            vec!["builder", "run", "hello", "--auto"],
            vec!["builder", "resume", "--auto"],
        ] {
            assert_eq!(
                Cli::try_parse_from(args).unwrap().approval_mode(),
                ApprovalMode::Trust
            );
        }
        assert!(Cli::try_parse_from(["builder", "--auto", "--approval", "read-only"]).is_err());
    }

    #[test]
    fn memory_json_is_one_global_flag_accepted_before_or_after_any_subcommand() {
        for argv in [
            ["builder", "memory", "--json", "status"].as_slice(),
            &["builder", "memory", "status", "--json"],
            &["builder", "memory", "list", "--user", "--json"],
            &["builder", "memory", "forget", "k", "--user", "--json"],
            &["builder", "memory", "consolidate", "--json"],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap();
            let Some(Command::Memory { json, .. }) = cli.command else {
                panic!("{argv:?}");
            };
            assert!(json, "{argv:?}");
        }
        let cli = Cli::try_parse_from(["builder", "memory", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Memory { json: false, .. })
        ));
        let cli =
            Cli::try_parse_from(["builder", "memory", "remember", "k", "two", "words"]).unwrap();
        let Some(Command::Memory {
            command: MemoryCommand::Remember { text, .. },
            ..
        }) = cli.command
        else {
            panic!()
        };
        assert_eq!(text, ["two", "words"]);
    }

    #[test]
    fn only_a_conversation_is_interactive() {
        let interactive = |args: &[&str]| {
            let mut argv = vec!["builder"];
            argv.extend_from_slice(args);
            Cli::try_parse_from(argv).unwrap().is_interactive()
        };
        for args in [&[][..], &["chat"], &["chat", "hi"], &["resume"]] {
            assert!(interactive(args), "{args:?}");
        }
        for args in [
            &["run", "hi"][..],
            &["doctor"],
            &["models"],
            &["daemon"],
            &["remote"],
            &["sessions"],
            &["trust"],
            &["untrust"],
        ] {
            assert!(!interactive(args), "{args:?}");
        }
    }

    #[test]
    fn remote_keeps_direct_mode_and_adds_gateway_pairing() {
        let direct = Cli::try_parse_from(["builder", "remote"]).unwrap();
        assert!(matches!(
            direct.command,
            Some(Command::Remote { command: None, .. })
        ));
        let connected = Cli::try_parse_from([
            "builder",
            "-C",
            "project",
            "remote",
            "connect",
            "https://builder.example.com",
            "--code",
            "abc",
        ])
        .unwrap();
        assert!(matches!(
            connected.command,
            Some(Command::Remote {
                command: Some(RemoteCommand::Connect { .. }),
                ..
            })
        ));
    }

    #[test]
    fn effort_flag_is_a_reasoning_override_and_rejects_unknown_levels() {
        let cli = Cli::try_parse_from(["builder", "--effort", "xhigh", "run", "hi"]).unwrap();
        let overrides = cli.profile_overrides().unwrap();
        let profile = overrides
            .apply_to(&builder_config::Profile::default())
            .unwrap();
        assert_eq!(
            profile.reasoning_effort,
            Some(builder_config::ReasoningEffort::Xhigh)
        );
        let error = Cli::try_parse_from(["builder", "--effort", "turbo", "run", "hi"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("must be one of"), "{error}");
    }

    #[test]
    fn runtime_override_flags_parse_with_short_model_and_repeatable_set() {
        let cli = Cli::try_parse_from([
            "builder",
            "-m",
            "qwen4",
            "--base-url",
            "http://127.0.0.1:11435/v1",
            "--set",
            "completion=auto",
            "--set",
            "reasoning_effort=none",
            "--pick-model",
            "run",
            "hello",
        ])
        .unwrap();
        assert_eq!(cli.model.as_deref(), Some("qwen4"));
        assert_eq!(cli.base_url.as_deref(), Some("http://127.0.0.1:11435/v1"));
        assert_eq!(cli.set, vec!["completion=auto", "reasoning_effort=none"]);
        assert!(cli.pick_model);
    }
}

#[derive(Subcommand)]
pub enum MemoryCommand {
    /// Enable local memory; download the local model once, or explicitly opt into a remote profile.
    Enable {
        #[arg(long, conflicts_with_all = ["embedding_profile", "lexical"])]
        local: bool,
        #[arg(long, conflicts_with = "embedding_profile")]
        lexical: bool,
        #[arg(long)]
        embedding_profile: Option<String>,
        #[arg(long)]
        query_prefix: Option<String>,
        #[arg(long)]
        document_prefix: Option<String>,
        #[arg(long)]
        embedding_revision: Option<String>,
    },
    Disable,
    Status,
    List {
        #[arg(long)]
        user: bool,
    },
    Get {
        key: String,
        #[arg(long)]
        revision: Option<i64>,
        #[arg(long)]
        user: bool,
    },
    Search {
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
    },
    /// Save an explicit user preference. Use the same key to revise it.
    Remember {
        key: String,
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Remove a memory from retrieval, retaining audit history.
    Forget {
        key: String,
        /// The key names an `@user` preference, not a project note.
        #[arg(long)]
        user: bool,
    },
    /// Keep a memory through consolidation and decay.
    Pin {
        key: String,
        #[arg(long)]
        user: bool,
    },
    /// Let a pinned memory be consolidated and decay again.
    Unpin {
        key: String,
        #[arg(long)]
        user: bool,
    },
    /// Merge near-duplicate project notes and prune stale ones; pins are kept.
    Consolidate,
    /// Open the interactive memory manager.
    Browse,
    Task {
        session: String,
    },
    /// Extract fresh findings from a saved session's durable source reads.
    Refresh {
        session: String,
    },
    /// Index up to two pending findings; safe to repeat or interrupt.
    Index,
}

#[derive(Subcommand)]
pub enum PipelineCommand {
    /// Show all saved settings and effective enabled operations (applies --pipeline overrides).
    Show,
    /// Persist one or more KEY=VALUE settings atomically for the selected profile.
    Set {
        #[arg(required=true, num_args=1.., value_name="KEY=VALUE")]
        settings: Vec<String>,
    },
    /// Restore the selected profile's pipeline defaults.
    Reset,
}
