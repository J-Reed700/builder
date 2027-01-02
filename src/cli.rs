use builder_app::agent::ApprovalMode;
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "buildog",
    version,
    about = "Buildog — a terminal coding agent for local models and hosted APIs."
)]
pub struct Cli {
    #[arg(
        long,
        global = true,
        env = "BUILDOG_HOME",
        help = "Config and session storage directory"
    )]
    pub home: Option<PathBuf>,
    #[arg(short, long, global = true, help = "Profile name")]
    pub profile: Option<String>,
    /// Override the model for this run.
    #[arg(short = 'm', long, global = true)]
    pub model: Option<String>,
    /// Pick a model from the server interactively before starting.
    #[arg(long, global = true)]
    pub pick_model: bool,
    /// Override the API base URL for this run.
    #[arg(long, global = true, value_name = "URL")]
    pub base_url: Option<String>,
    /// Reasoning effort: none, minimal, low, medium, high, xhigh, or max.
    #[arg(long, global = true, value_name = "LEVEL")]
    pub effort: Option<builder_config::ReasoningEffort>,
    /// Override a setting for this run (KEY=VALUE; repeatable).
    #[arg(long = "set", global = true, value_name = "KEY=VALUE")]
    pub set: Vec<String>,
    /// Override a pipeline setting (KEY=VALUE; repeatable).
    #[arg(long = "pipeline", global = true, value_name = "KEY=VALUE")]
    pub pipeline: Vec<String>,
    #[arg(short = 'C', long, global = true, default_value = ".")]
    pub workspace: PathBuf,
    /// Approval mode: ask, read-only, or trust (default: ask; a resumed
    /// session keeps its own, except trust).
    #[arg(long, global = true, value_enum)]
    pub approval: Option<Approval>,
    /// Approve all edits and commands (same as --approval trust).
    #[arg(long = "auto", global = true, conflicts_with = "approval")]
    pub auto: bool,
    /// Use a plain line prompt.
    #[arg(long, global = true)]
    pub plain: bool,
    /// Stop after this many model rounds.
    #[arg(long, global=true, value_parser=clap::value_parser!(u16).range(1..=1000))]
    pub max_rounds: Option<u16>,
    #[command(subcommand)]
    pub command: Option<Command>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
    StreamJson,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum InputFormat {
    #[default]
    Text,
    StreamJson,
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
    /// Manage scheduled tasks.
    Schedule(crate::commands::schedules::ScheduleArgs),
    /// Run scheduled tasks in the background.
    Daemon {
        /// Run at most one due job, then exit.
        #[arg(long)]
        once: bool,
        /// Print a service config for systemd or launchd.
        #[arg(long, value_enum, conflicts_with = "once")]
        service: Option<crate::commands::service::ServiceFormat>,
    },
    /// Serve this workspace in a browser or connect to Buildog Gateway.
    Remote {
        #[command(subcommand)]
        command: Option<RemoteCommand>,
        #[arg(long, default_value = "127.0.0.1:7432")]
        listen: std::net::SocketAddr,
        /// Allowed browser origin (e.g. https://buildog.example.com).
        #[arg(long)]
        origin: Option<String>,
    },
    /// Start interactive chat (default).
    Chat {
        prompt: Option<String>,
        /// Attach an image to the first prompt (repeatable).
        #[arg(long = "image", value_name = "PATH", requires = "prompt")]
        images: Vec<String>,
    },
    /// Run a single task ('-' reads prompt from stdin).
    Run {
        prompt: String,
        #[arg(long)]
        session: Option<String>,
        /// Attach an image file (repeatable).
        #[arg(long = "image", value_name = "PATH")]
        images: Vec<String>,
        /// Output format for headless CI/SDK execution.
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        output_format: OutputFormat,
        /// Input format for stdin prompts ('text' or 'stream-json').
        #[arg(long, value_enum, default_value_t = InputFormat::Text)]
        input_format: InputFormat,
        /// Path to a JSON Schema file or inline JSON Schema string for structured output.
        #[arg(long, value_name = "PATH_OR_JSON")]
        json_schema: Option<String>,
        /// Allow only these tools (comma-separated or repeatable).
        #[arg(long, value_delimiter = ',', value_name = "TOOL")]
        allowed_tools: Vec<String>,
        /// Disallow these tools (comma-separated or repeatable).
        #[arg(long, value_delimiter = ',', value_name = "TOOL")]
        disallowed_tools: Vec<String>,
        /// Extra instructions appended to the session system prompt.
        #[arg(long, value_name = "TEXT")]
        append_system_prompt: Option<String>,
        /// Stop the run if estimated model spend exceeds this USD budget.
        #[arg(long, value_name = "AMOUNT")]
        max_budget_usd: Option<f64>,
    },
    /// Start an Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server for IDEs.
    Acp,
    /// Reopen a saved session (opens a picker if SESSION is omitted).
    Resume {
        session: Option<String>,
        /// Fork the session into a brand-new session without mutating the original.
        #[arg(long)]
        fork: bool,
    },
    /// List saved sessions.
    Sessions,
    /// Export a session as JSON or Markdown.
    Export {
        session: String,
        #[arg(long)]
        json: bool,
    },
    /// Manage endpoint profiles and settings.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Manage saved project and user memory.
    Memory {
        /// Print JSON output (always JSON when piped).
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: MemoryCommand,
    },
    /// Review and trust a workspace's hooks, MCP servers, and project
    /// settings as they are now.
    Trust {
        path: Option<PathBuf>,
        /// Trust without the review prompt, for scripts (read the files first).
        #[arg(long)]
        yes: bool,
    },
    /// Revoke trust for a workspace.
    Untrust { path: Option<PathBuf> },
    /// Check config, storage, and endpoint connectivity.
    Doctor,
    /// List models available on the endpoint.
    Models {
        /// Query every chat profile's server (sends each its own credentials).
        #[arg(long)]
        all: bool,
    },
    /// Manage Buildog's shared local llama-server daemon and local GGUF profiles.
    Local {
        #[command(subcommand)]
        command: Option<LocalCommand>,
    },
    /// Migrate legacy Builder config, sessions, and project files to Buildog.
    Migrate(crate::commands::migrate::MigrateArgs),
}

#[derive(Subcommand)]
pub enum LocalCommand {
    /// Show whether the managed local llama-server daemon is running (default).
    Status,
    /// Start (or reuse) the managed local llama-server daemon for a profile.
    Start,
    /// Gracefully stop the managed local llama-server daemon.
    Stop,
    /// Print recent lines from the local llama-server log file.
    Logs {
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
    /// Scan standard local model directories for .gguf files and llama-server.
    Models,
    /// Configure a profile backed by a managed local llama-server: `local`, or
    /// the one --profile names. Run again, it changes only what you pass.
    Setup(LocalSetupArgs),
}

#[derive(clap::Args)]
pub struct LocalSetupArgs {
    /// Path to a .gguf model file (omit for an interactive picker).
    // Not `model`: that is the global `--model`, and clap keeps one value per name.
    #[arg(value_name = "MODEL_GGUF")]
    pub gguf: Option<PathBuf>,
    /// Model alias exposed by llama-server (defaults to the .gguf file stem).
    #[arg(long)]
    pub name: Option<String>,
    /// Explicit path to the llama-server executable.
    #[arg(long, value_name = "PATH")]
    pub binary: Option<PathBuf>,
    /// Optional multimodal projector .gguf for vision models (--mmproj).
    #[arg(long, value_name = "PATH")]
    pub mmproj: Option<PathBuf>,
    /// Context window passed to --ctx-size (32768 when the profile sets none).
    #[arg(long)]
    pub ctx_size: Option<usize>,
    /// GPU offload layers (-ngl; defaults to 99, 0 for CPU-only).
    #[arg(long)]
    pub gpu_layers: Option<i32>,
    /// Parallel slots (-np; values > 1 enable unified KV).
    #[arg(long)]
    pub slots: Option<u16>,
    /// Keep f16 KV cache instead of default q8_0 quantization.
    #[arg(long)]
    pub no_kv_quant: bool,
    /// Fixed loopback port on 127.0.0.1 (omit it and Buildog picks a free one).
    #[arg(long)]
    pub port: Option<u16>,
    /// Set this profile as default_profile in config.toml.
    #[arg(long)]
    pub default: bool,
}

#[derive(Subcommand)]
pub enum RemoteCommand {
    /// Pair and connect this workspace to a Buildog Gateway.
    Connect {
        /// Gateway origin (e.g. https://buildog.example.com).
        gateway: String,
        /// One-time pairing code from the gateway dashboard.
        #[arg(long)]
        code: Option<String>,
        /// Pair and exit (for service installers).
        #[arg(long)]
        pair_only: bool,
    },
}
#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Manage the selected profile's pipeline settings.
    Pipeline {
        #[command(subcommand)]
        command: PipelineCommand,
    },
    /// Create a default config if none exists.
    Init,
    /// Import profiles from Continue YAML or OpenCode JSON/JSONC.
    Import {
        path: PathBuf,
        #[arg(long, value_enum)]
        format: ImportFormat,
        /// Replace profiles with matching names.
        #[arg(long)]
        replace: bool,
        /// Set the imported chat profile as default.
        #[arg(long)]
        activate: bool,
    },
    /// Change the selected profile's model ID.
    Model {
        #[arg(id = "profile_model", value_name = "MODEL")]
        model: String,
    },
    /// Print configuration (secrets redacted).
    Show {
        /// Show the resolved profile with project files and flags applied.
        #[arg(long)]
        effective: bool,
    },
    /// Check config and project files for errors.
    Validate,
    /// Save KEY=VALUE settings to the selected profile.
    Set {
        #[arg(required = true, value_name = "KEY=VALUE")]
        assignments: Vec<String>,
    },
    /// Remove an unused, non-default profile.
    Remove { name: String },
    /// List built-in provider presets.
    Presets,
    /// Add a profile from a built-in preset.
    Connect {
        /// Preset ID or alias.
        preset: String,
        /// Profile name (defaults to preset ID).
        #[arg(long)]
        name: Option<String>,
        /// Set as default profile.
        #[arg(long)]
        default: bool,
    },
    /// Add a new profile.
    Add {
        name: String,
        /// Protocol: openai, openai-responses, anthropic, or gemini.
        #[arg(long, value_enum, default_value_t = ApiArg::Openai)]
        api: ApiArg,
        /// API base URL (optional for anthropic).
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
        /// Context window cap (defaults to server limit, or 65536).
        #[arg(long)]
        context_tokens: Option<usize>,
        #[arg(long, default_value_t = 16384)]
        max_output_tokens: usize,
    },
    /// Set the default profile.
    Use { name: String },
    /// Store an API key on the selected profile (read from stdin).
    Token {
        /// Clear the stored key and use env vars instead.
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

    /// How `run` prints its result; text for every other command.
    pub fn output_format(&self) -> OutputFormat {
        match self.command {
            Some(Command::Run { output_format, .. }) => output_format,
            _ => OutputFormat::Text,
        }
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
            Cli::try_parse_from(["buildog"]).unwrap().approval_mode(),
            ApprovalMode::Ask
        );
        for args in [
            vec!["buildog", "--auto"],
            vec!["buildog", "run", "hello", "--auto"],
            vec!["buildog", "resume", "--auto"],
        ] {
            assert_eq!(
                Cli::try_parse_from(args).unwrap().approval_mode(),
                ApprovalMode::Trust
            );
        }
        assert!(Cli::try_parse_from(["buildog", "--auto", "--approval", "read-only"]).is_err());
    }

    #[test]
    fn local_setup_takes_a_model_file_beside_the_global_flags() {
        for argv in [
            ["buildog", "--profile", "mine", "local", "setup", "/x.gguf"],
            ["buildog", "local", "setup", "/x.gguf", "--profile", "mine"],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap();
            assert_eq!(cli.profile.as_deref(), Some("mine"));
            assert_eq!(cli.model, None);
            let Some(Command::Local {
                command: Some(LocalCommand::Setup(args)),
            }) = cli.command
            else {
                panic!("not a setup");
            };
            assert_eq!(args.gguf, Some(PathBuf::from("/x.gguf")));
        }
    }

    #[test]
    fn memory_json_is_one_global_flag_accepted_before_or_after_any_subcommand() {
        for argv in [
            ["buildog", "memory", "--json", "status"].as_slice(),
            &["buildog", "memory", "status", "--json"],
            &["buildog", "memory", "list", "--user", "--json"],
            &["buildog", "memory", "forget", "k", "--user", "--json"],
            &["buildog", "memory", "consolidate", "--json"],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap();
            let Some(Command::Memory { json, .. }) = cli.command else {
                panic!("{argv:?}");
            };
            assert!(json, "{argv:?}");
        }
        let cli = Cli::try_parse_from(["buildog", "memory", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Memory { json: false, .. })
        ));
        let cli =
            Cli::try_parse_from(["buildog", "memory", "remember", "k", "two", "words"]).unwrap();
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
            let mut argv = vec!["buildog"];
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
        let direct = Cli::try_parse_from(["buildog", "remote"]).unwrap();
        assert!(matches!(
            direct.command,
            Some(Command::Remote { command: None, .. })
        ));
        let connected = Cli::try_parse_from([
            "buildog",
            "-C",
            "project",
            "remote",
            "connect",
            "https://buildog.example.com",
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
        let cli = Cli::try_parse_from(["buildog", "--effort", "xhigh", "run", "hi"]).unwrap();
        let overrides = cli.profile_overrides().unwrap();
        let profile = overrides
            .apply_to(&builder_config::Profile::default())
            .unwrap();
        assert_eq!(
            profile.reasoning_effort,
            Some(builder_config::ReasoningEffort::Xhigh)
        );
        let error = Cli::try_parse_from(["buildog", "--effort", "turbo", "run", "hi"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("must be one of"), "{error}");
    }

    #[test]
    fn runtime_override_flags_parse_with_short_model_and_repeatable_set() {
        let cli = Cli::try_parse_from([
            "buildog",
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

    #[test]
    fn headless_sdk_flags_fork_and_acp_parse_cleanly() {
        let sdk = Cli::try_parse_from([
            "buildog",
            "run",
            "summarize",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--json-schema",
            r#"{"type":"object"}"#,
            "--allowed-tools",
            "read_file,search",
            "--disallowed-tools",
            "shell",
            "--append-system-prompt",
            "Be brief.",
            "--max-budget-usd",
            "1.5",
        ])
        .unwrap();
        assert!(!sdk.is_interactive());
        let Some(Command::Run {
            output_format,
            input_format,
            json_schema,
            allowed_tools,
            disallowed_tools,
            append_system_prompt,
            max_budget_usd,
            ..
        }) = sdk.command
        else {
            panic!("expected run");
        };
        assert_eq!(output_format, OutputFormat::StreamJson);
        assert_eq!(input_format, InputFormat::StreamJson);
        assert_eq!(json_schema.as_deref(), Some(r#"{"type":"object"}"#));
        assert_eq!(allowed_tools, vec!["read_file", "search"]);
        assert_eq!(disallowed_tools, vec!["shell"]);
        assert_eq!(append_system_prompt.as_deref(), Some("Be brief."));
        assert_eq!(max_budget_usd, Some(1.5));

        let fork = Cli::try_parse_from(["buildog", "resume", "--fork", "abc123"]).unwrap();
        assert!(fork.is_interactive());
        assert!(matches!(
            fork.command,
            Some(Command::Resume {
                session: Some(_),
                fork: true
            })
        ));

        let acp = Cli::try_parse_from(["buildog", "acp"]).unwrap();
        assert!(!acp.is_interactive());
        assert!(matches!(acp.command, Some(Command::Acp)));
    }
}

#[derive(Subcommand)]
pub enum MemoryCommand {
    /// Enable memory (local embeddings by default, or --lexical / --embedding-profile).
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
        /// Search your @user preferences instead of project notes.
        #[arg(long)]
        user: bool,
    },
    /// Save a @user preference (reusing a key updates it).
    Remember {
        key: String,
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// Accepted for symmetry: what you save here is always a @user preference.
        #[arg(long, hide = true)]
        user: bool,
    },
    /// Forget a memory (keeps audit history).
    Forget {
        key: String,
        /// Target a @user preference instead of a project note.
        #[arg(long)]
        user: bool,
    },
    /// Pin a memory so it won't decay or merge.
    Pin {
        key: String,
        #[arg(long)]
        user: bool,
    },
    /// Unpin a memory.
    Unpin {
        key: String,
        #[arg(long)]
        user: bool,
    },
    /// Merge duplicate project notes and prune stale ones (keeps pins).
    Consolidate,
    /// Open the memory manager.
    Browse,
    Task {
        session: String,
    },
    /// Extract findings from a saved session.
    Refresh {
        session: String,
    },
    /// Index up to two pending findings.
    Index,
}

#[derive(Subcommand)]
pub enum PipelineCommand {
    /// Show saved and effective pipeline settings.
    Show,
    /// Save KEY=VALUE pipeline settings to the selected profile.
    Set {
        #[arg(required=true, num_args=1.., value_name="KEY=VALUE")]
        settings: Vec<String>,
    },
    /// Reset pipeline settings to defaults.
    Reset,
}
