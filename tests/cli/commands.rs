//! The command-line surface, driven through the real binary against a
//! disposable home and a scripted endpoint. Nothing here needs a model.
use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use builder_config::{Config, EmbeddingBackend, Profile, Secret};
use builder_core::domain::protocol::{Message, Role};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_store::Store;
use serde_json::{Value, json};
use std::{path::Path, process::Output, time::Duration};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tools {
    /// Answers probe calls exactly and ordinary runs with prose.
    Faithful,
    /// Never emits a tool call.
    Prose,
}

#[derive(Clone)]
struct Endpoint {
    tools: Tools,
    models: Value,
    context: usize,
}

struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn models(State(endpoint): State<Endpoint>) -> Json<Value> {
    Json(endpoint.models.clone())
}

async fn props(State(endpoint): State<Endpoint>) -> Json<Value> {
    Json(json!({"total_slots":1,"default_generation_settings":{"n_ctx":endpoint.context}}))
}

async fn completions(State(endpoint): State<Endpoint>, Json(body): Json<Value>) -> Json<Value> {
    let reply = |content: Value, tool_calls: Vec<Value>, reason: &str| {
        Json(
            json!({"choices":[{"index":0,"message":{"role":"assistant","content":content,"tool_calls":tool_calls},"finish_reason":reason}]}),
        )
    };
    let tools = body["tools"].as_array().cloned().unwrap_or_default();
    let probe = tools
        .first()
        .is_some_and(|tool| tool["function"]["name"] == "builder_capability_probe");
    if probe && endpoint.tools == Tools::Faithful {
        let properties = &tools[0]["function"]["parameters"]["properties"];
        let nonce = properties["nonce"]["enum"][0].clone();
        let calls = properties["slot"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(index, slot)| {
                json!({"id":format!("call-{index}"),"type":"function","function":{
                    "name":"builder_capability_probe",
                    "arguments":json!({"nonce":nonce,"slot":slot}).to_string()
                }})
            })
            .collect();
        return reply(Value::Null, calls, "tool_calls");
    }
    if body["response_format"]["type"] == "json_object" {
        return reply(json!("{\"ok\":true}"), vec![], "stop");
    }
    reply(json!("Done."), vec![], "stop")
}

async fn serve(tools: Tools, catalog: Value, context: usize) -> Server {
    let endpoint = Endpoint {
        tools,
        models: catalog,
        context,
    };
    let app = Router::new()
        .route("/v1/models", get(models))
        .route("/props", get(props))
        .route("/v1/chat/completions", post(completions))
        .with_state(endpoint);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server { url, task }
}

fn save_config(home: &Path, base_url: &str, tools: bool) {
    let mut config = Config::default();
    config.profiles.insert(
        "local".into(),
        Profile {
            base_url: base_url.into(),
            model: "test-model".into(),
            stream: false,
            tools,
            ..Profile::default()
        },
    );
    config.save(home).unwrap();
}

struct Cli {
    home: std::path::PathBuf,
    workspace: std::path::PathBuf,
}

impl Cli {
    fn new(home: &Path, workspace: &Path) -> Self {
        Self {
            home: home.to_owned(),
            workspace: workspace.to_owned(),
        }
    }
    async fn run(&self, args: &[&str]) -> Output {
        builder(&self.home, &self.workspace, args).await
    }
}

async fn builder(home: &Path, workspace: &Path, args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"))
        .env_remove("BUILDOG_HOME")
        .arg("--home")
        .arg(home)
        .arg("-C")
        .arg(workspace)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
fn ok(output: &Output) -> String {
    assert!(output.status.success(), "{}", stderr(output));
    stdout(output)
}
fn failed(output: &Output) -> String {
    assert!(
        !output.status.success(),
        "unexpected success: {}",
        stdout(output)
    );
    stderr(output)
}
fn json_out(output: &Output) -> Value {
    serde_json::from_str(&ok(output)).unwrap()
}

#[tokio::test]
async fn models_lists_advertised_ids_and_doctor_saves_a_passing_conformance_report() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"},{"id":"other-model"},{"object":"nameless"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), &server.url, true);

    let output = builder(home.path(), workspace.path(), &["models"]).await;
    assert_eq!(ok(&output), "test-model\nother-model\n");

    let output = builder(home.path(), workspace.path(), &["doctor"]).await;
    let text = ok(&output);
    for expected in [
        "✓ configuration valid",
        &format!("✓ durable storage: {}", home.path().display()),
        "✓ profile: local",
        &format!("endpoint: {}", server.url),
        "✓ configured model is advertised",
        "Running active generation, JSON, and tool-call probes",
        "Active conformance (saved by endpoint/model fingerprint):",
        "\"normal_generation\": \"passed\"",
        "\"json_object\": \"passed\"",
        "\"native_tool_call\": \"passed\"",
        "\"parallel_tool_calls\": \"passed\"",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text}");
    }
    // A transient pipeline override is allowed for diagnostics.
    let output = builder(
        home.path(),
        workspace.path(),
        &["--pipeline", "subagents=false", "models"],
    )
    .await;
    assert_eq!(ok(&output), "test-model\nother-model\n");
}

#[tokio::test]
async fn doctor_prints_the_effective_profile_with_origins_and_no_credentials() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), &server.url, true);
    let mut config = Config::load(home.path()).unwrap();
    let local = config.profiles.get_mut("local").unwrap();
    local.api_key = Some(Secret::Literal("sk-doctor-secret".into()));
    local
        .headers
        .insert("X-Org".into(), Secret::Literal("org-doctor-secret".into()));
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    std::fs::write(
        workspace.path().join(".buildog.toml"),
        "[pipeline]\nsubagents = false\n",
    )
    .unwrap();

    let output = builder(
        home.path(),
        workspace.path(),
        &[
            "--set",
            "max_attempts=3",
            "--set",
            "headers.X-Extra=extra-secret",
            "doctor",
        ],
    )
    .await;
    let text = ok(&output);
    for expected in [
        "Effective profile 'local':",
        "Settings not from your own profile:",
        "pipeline.subagents: project file",
        "max_attempts: command-line flag",
        "headers.x-extra: command-line flag",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text}");
    }
    for secret in ["sk-doctor-secret", "org-doctor-secret", "extra-secret"] {
        assert!(!text.contains(secret), "{secret} printed in {text}");
    }
}

#[tokio::test]
async fn no_command_prints_a_profiles_credentials() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    let local = config.profiles.get_mut("local").unwrap();
    local.base_url = "http://127.0.0.1:9/v1".into();
    local.api_key = Some(Secret::Literal("sk-stored-secret".into()));
    local
        .headers
        .insert("X-Org".into(), Secret::Literal("org-stored-secret".into()));
    local
        .env_headers
        .insert("X-Team".into(), "BUILDOG_TEST_TEAM_VAR".into());
    local.transport.proxy_url = Some("http://proxyuser:proxy-stored-secret@127.0.0.1:9".into());
    config.save(home.path()).unwrap();

    let with_flags = |command: &[&'static str]| -> Vec<&'static str> {
        let mut args = vec![
            "--set",
            "headers.X-Extra=flag-header-secret",
            "--set",
            "env_headers.X-Flag=BUILDOG_TEST_FLAG_VAR",
        ];
        args.extend_from_slice(command);
        args
    };
    let mut printed = String::new();
    for args in [
        vec!["config", "show"],
        with_flags(&["config", "show", "--effective"]),
        with_flags(&["config", "validate"]),
        // Every probe of the unreachable endpoint fails, and its error is shown too.
        with_flags(&["doctor"]),
        with_flags(&["models"]),
    ] {
        let output = builder(home.path(), workspace.path(), &args).await;
        printed.push_str(&stdout(&output));
        printed.push_str(&stderr(&output));
    }
    for secret in [
        "sk-stored-secret",
        "org-stored-secret",
        "proxy-stored-secret",
        "proxyuser",
        "flag-header-secret",
    ] {
        assert!(!printed.contains(secret), "{secret} printed in {printed}");
    }
    // Variable names are not credentials, and are what tells the user where one comes from.
    assert!(printed.contains("BUILDOG_TEST_TEAM_VAR"), "{printed}");
    assert!(printed.contains("BUILDOG_TEST_FLAG_VAR"), "{printed}");
}

#[tokio::test]
async fn model_flag_follows_the_grammar_across_profiles_aliases_and_slashed_ids() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.profiles.get_mut("local").unwrap().model = "qwen".into();
    config.profiles.insert(
        "anthropic".into(),
        Profile {
            base_url: "https://api.anthropic.example/v1".into(),
            model: "claude-home".into(),
            ..Profile::default()
        },
    );
    config
        .aliases
        .insert("deep".into(), "anthropic/claude-deep".into());
    config.save(home.path()).unwrap();

    let effective = |model: &str| {
        let home = home.path().to_owned();
        let workspace = workspace.path().to_owned();
        let model = model.to_owned();
        async move {
            let output = builder(
                &home,
                &workspace,
                &["--model", &model, "config", "show", "--effective"],
            )
            .await;
            ok(&output)
        }
    };
    // A configured profile before the slash selects it.
    let text = effective("anthropic/claude-x").await;
    assert!(
        text.contains("Effective profile 'anthropic'") && text.contains("claude-x"),
        "{text}"
    );
    // So does an alias to one.
    let text = effective("deep").await;
    assert!(
        text.contains("Effective profile 'anthropic'") && text.contains("claude-deep"),
        "{text}"
    );
    // A prefix that is no profile is part of the id, on the current profile.
    let text = effective("meta-llama/llama-3").await;
    assert!(
        text.contains("Effective profile 'local'") && text.contains("meta-llama/llama-3"),
        "{text}"
    );
    // A known id on the current profile wins over reading its slash as a profile.
    config.profiles.get_mut("local").unwrap().model = "anthropic/odd".into();
    config.save(home.path()).unwrap();
    let text = effective("anthropic/odd").await;
    assert!(text.contains("Effective profile 'local'"), "{text}");
}

#[tokio::test]
async fn models_asks_the_active_profile_and_only_models_all_asks_the_rest() {
    let active = serve(
        Tools::Faithful,
        json!({"data":[{"id":"local-a"},{"id":"local-b"}]}),
        131_072,
    )
    .await;
    // The other profile's server counts every request it gets.
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = asked.clone();
    let app = Router::new().fallback(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Json(json!({"data":[{"id":"cloud-listed"}]}))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cloud_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let _cloud = Server {
        url: cloud_url.clone(),
        task: tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
    };

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), &active.url, false);
    let mut config = Config::load(home.path()).unwrap();
    config.profiles.insert(
        "cloud".into(),
        Profile {
            base_url: cloud_url,
            model: "cloud-home".into(),
            ..Profile::default()
        },
    );
    config.profiles.insert(
        "offline".into(),
        Profile {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "offline-home".into(),
            ..Profile::default()
        },
    );
    config.save(home.path()).unwrap();

    let text = ok(&builder(home.path(), workspace.path(), &["models"]).await);
    assert!(
        text.contains("local-a") && !text.contains("cloud"),
        "{text}"
    );
    assert_eq!(
        asked.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "`models` must not send another profile's credentials anywhere"
    );

    let output = builder(home.path(), workspace.path(), &["models", "--all"]).await;
    let text = ok(&output);
    for line in [
        "local/local-a",
        "local/test-model",
        "cloud/cloud-listed",
        "cloud/cloud-home",
        // A profile that cannot be asked still lists the model it names.
        "offline/offline-home",
    ] {
        assert!(text.contains(line), "missing {line:?} in {text}");
    }
    assert!(
        stderr(&output).contains("profile 'offline'"),
        "{}",
        stderr(&output)
    );
    assert!(asked.load(std::sync::atomic::Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn config_connect_adds_a_preset_and_refuses_to_replace_a_profile() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cli = Cli::new(home.path(), workspace.path());
    let presets = ok(&cli.run(&["config", "presets"]).await);
    for id in builder_config::all_presets().iter().map(|preset| preset.id) {
        assert!(presets.contains(id), "{id} missing from {presets}");
    }

    let added = ok(&cli
        .run(&["config", "connect", "claude", "--name", "work"])
        .await);
    assert!(added.contains("Added profile 'work'"), "{added}");
    let config = Config::load(home.path()).unwrap();
    assert_eq!(
        config.profiles["work"].base_url,
        builder_config::ANTHROPIC_BASE_URL
    );
    assert_eq!(config.default_profile, "local");

    // A customised profile keeps its settings when the same name is asked for again.
    let mut customised = Config::load(home.path()).unwrap();
    customised.profiles.get_mut("work").unwrap().model = "my-model".into();
    customised.save(home.path()).unwrap();
    let refused = failed(
        &cli.run(&["config", "connect", "anthropic", "--name", "work"])
            .await,
    );
    assert!(refused.contains("already exists"), "{refused}");
    assert_eq!(
        Config::load(home.path()).unwrap().profiles["work"].model,
        "my-model"
    );
    // So does `config add`, which shares the function.
    let refused = failed(
        &cli.run(&[
            "config",
            "add",
            "work",
            "--api",
            "gemini",
            "--base-url",
            "http://x/v1",
            "--model",
            "m",
        ])
        .await,
    );
    assert!(refused.contains("already exists"), "{refused}");

    ok(&cli.run(&["config", "connect", "gemini", "--default"]).await);
    assert_eq!(Config::load(home.path()).unwrap().default_profile, "gemini");
    let unknown = failed(&cli.run(&["config", "connect", "nonesuch"]).await);
    assert!(unknown.contains("Unknown preset"), "{unknown}");
}

/// `config connect anthropic` reads `ANTHROPIC_API_KEY` without pinning it as
/// `api_key_env`, and a Claude subscription token is not a key it reads.
#[tokio::test]
async fn config_connect_anthropic_reads_the_api_key_and_not_a_subscription_token() {
    let run = |var: (&'static str, &'static str)| {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"));
        command
            .env_remove("BUILDOG_HOME")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_OAUTH_TOKEN")
            .env(var.0, var.1)
            .arg("--home")
            .arg(home.path())
            .arg("-C")
            .arg(workspace.path())
            .args(["config", "connect", "anthropic"])
            .stdin(std::process::Stdio::null());
        async move {
            let output = command.output().await.unwrap();
            let profile = Config::load(home.path()).unwrap().profiles["anthropic"].clone();
            (ok(&output), profile)
        }
    };
    let (report, profile) = run(("ANTHROPIC_API_KEY", "sk-ant-api03-test")).await;
    assert!(!report.contains("not set"), "{report}");
    assert!(profile.api_key_env.is_none(), "{profile:?}");
    let (report, _) = run(("ANTHROPIC_OAUTH_TOKEN", "sk-ant-oat-test")).await;
    assert!(
        report.contains("It reads its key from ANTHROPIC_API_KEY, which is not set"),
        "{report}"
    );
}

/// `config token` refuses a Claude subscription token before storing it, and
/// stores an API key.
#[tokio::test]
async fn config_token_refuses_a_subscription_token_and_stores_an_api_key() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    ok(&Cli::new(home.path(), workspace.path())
        .run(&["config", "connect", "anthropic"])
        .await);
    let token = |value: &'static str| {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"));
        command
            .env_remove("BUILDOG_HOME")
            .arg("--home")
            .arg(home.path())
            .arg("-C")
            .arg(workspace.path())
            .args(["-p", "anthropic", "config", "token"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        async move {
            let mut child = command.spawn().unwrap();
            {
                use tokio::io::AsyncWriteExt;
                let mut stdin = child.stdin.take().unwrap();
                stdin
                    .write_all(format!("{value}\n").as_bytes())
                    .await
                    .unwrap();
            }
            child.wait_with_output().await.unwrap()
        }
    };
    let error = failed(&token("sk-ant-oat01-test").await);
    assert!(error.contains("Claude Code and Claude.ai"), "{error}");
    assert!(!error.contains("sk-ant-oat01-test"), "{error}");
    let stored = || {
        Config::load(home.path()).unwrap().profiles["anthropic"]
            .api_key
            .clone()
    };
    assert!(stored().is_none());
    ok(&token("sk-ant-api03-test").await);
    assert!(stored().is_some());
}

/// `config validate` says what a profile asks that will not reach the model,
/// as warnings, and never as errors.
#[tokio::test]
async fn config_validate_warns_about_sampling_and_effort_that_are_not_sent() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cli = Cli::new(home.path(), workspace.path());
    ok(&cli
        .run(&[
            "config",
            "connect",
            "openai-responses",
            "--name",
            "reasoner",
        ])
        .await);
    ok(&cli
        .run(&[
            "--profile",
            "reasoner",
            "config",
            "set",
            "temperature=0.3",
            "reasoning_effort=high",
        ])
        .await);
    ok(&cli
        .run(&["config", "connect", "anthropic", "--name", "claude"])
        .await);
    ok(&cli
        .run(&[
            "--profile",
            "claude",
            "config",
            "set",
            "model=my-deployment",
            "reasoning_effort=high",
        ])
        .await);
    let output = ok(&cli.run(&["config", "validate"]).await);
    assert!(
        output.contains("[warning] profiles.reasoner: temperature not sent"),
        "{output}"
    );
    assert!(
        output.contains("[warning] profiles.claude: reasoning_effort high is ignored"),
        "{output}"
    );
    assert!(output.contains("configuration valid"), "{output}");
}

#[tokio::test]
async fn doctor_fails_on_required_tool_probes_and_warns_about_an_unadvertised_model() {
    let server = serve(
        Tools::Prose,
        json!({"data":[{"id":"something-else"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), &server.url, true);

    let output = builder(home.path(), workspace.path(), &["doctor"]).await;
    let text = stdout(&output);
    assert!(
        text.contains("! configured model 'test-model' was not advertised; verify its ID"),
        "{text}"
    );
    assert!(text.contains("\"failed\""), "{text}");
    assert!(
        failed(&output).contains(
            "Required provider conformance probes failed: native_tool_call, parallel_tool_calls"
        ),
        "{}",
        stderr(&output)
    );

    // The same endpoint passes once the profile does not use tools.
    save_config(home.path(), &server.url, false);
    let output = builder(home.path(), workspace.path(), &["doctor"]).await;
    let text = ok(&output);
    assert!(text.contains("\"skipped\""), "{text}");
    assert!(
        text.contains("tools are disabled for this profile"),
        "{text}"
    );
}

#[tokio::test]
async fn model_discovery_failures_and_unexpected_shapes_are_reported() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    save_config(home.path(), &format!("http://{address}/v1"), true);
    let output = builder(home.path(), workspace.path(), &["models"]).await;
    let text = failed(&output);
    assert!(text.contains("Model discovery failed"), "{text}");
    assert!(text.contains("GET /models"), "{text}");

    let server = serve(Tools::Faithful, json!({"data":"nope"}), 131_072).await;
    save_config(home.path(), &server.url, true);
    let output = builder(home.path(), workspace.path(), &["models"]).await;
    assert_eq!(json_out(&output), json!({"data":"nope"}));
    let output = builder(home.path(), workspace.path(), &["doctor"]).await;
    let text = ok(&output);
    assert!(text.contains("\"data\": \"nope\""), "{text}");
    assert!(!text.contains("Active conformance"), "{text}");
}

#[tokio::test]
async fn memory_pin_unpin_and_consolidate_run_through_the_same_layer() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cli = Cli::new(home.path(), workspace.path());
    cli.run(&["memory", "remember", "style", "Use", "tabs"])
        .await;

    let unpinned = json_out(&cli.run(&["memory", "unpin", "style", "--user"]).await);
    assert_eq!(unpinned["revision"], 2);
    assert!(unpinned.get("pinned").is_none(), "{unpinned}");
    let pinned = json_out(
        &cli.run(&["memory", "--json", "pin", "style", "--user"])
            .await,
    );
    assert_eq!(pinned["pinned"], true);
    // Without --user a project key is looked up, and the preference is safe.
    let text = failed(&cli.run(&["memory", "pin", "style"]).await);
    assert!(text.contains("Memory not found"), "{text}");

    let report = json_out(&cli.run(&["memory", "consolidate"]).await);
    assert_eq!(report["scanned"], 0);
    assert_eq!(
        json_out(&cli.run(&["memory", "list", "--user"]).await)[0]["text"],
        "Use tabs"
    );
}

#[tokio::test]
async fn memory_commands_manage_preferences_without_a_model() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cli = Cli::new(home.path(), workspace.path());

    let status = json_out(&cli.run(&["memory", "status"]).await);
    assert_eq!(status["settings"]["enabled"], false);
    assert_eq!(status["checkout_records"], 0);
    assert_eq!(status["user_preferences"], 0);
    assert!(status["storage"].as_str().unwrap().contains("SQLite"));

    // Searching works lexically even before memory is enabled.
    assert!(
        cli.run(&["memory", "search", "anything"])
            .await
            .status
            .success()
    );
    let text = failed(&cli.run(&["memory", "index"]).await);
    assert!(text.contains("Enable memory first"), "{text}");

    let enabled = json_out(&cli.run(&["memory", "enable", "--lexical"]).await);
    assert_eq!(enabled["enabled"], true);
    assert_eq!(enabled["backend"], "lexical");
    let saved = Config::load(home.path()).unwrap().memory;
    assert!(saved.enabled);
    assert_eq!(saved.embedding_backend, EmbeddingBackend::Lexical);

    let first = json_out(&cli.run(&["memory", "remember", "style", "Use tabs"]).await);
    assert_eq!(first["key"], "style");
    assert_eq!(first["text"], "Use tabs");
    assert_eq!(first["revision"], 1);
    let second = json_out(
        &cli.run(&["memory", "remember", "style", "Use spaces"])
            .await,
    );
    assert_eq!(second["revision"], 2);

    let latest = json_out(&cli.run(&["memory", "get", "style", "--user"]).await);
    assert_eq!(latest["text"], "Use spaces");
    let earlier = json_out(
        &cli.run(&["memory", "get", "style", "--user", "--revision", "1"])
            .await,
    );
    assert_eq!(earlier["text"], "Use tabs");
    assert_eq!(
        json_out(&cli.run(&["memory", "get", "style"]).await),
        Value::Null
    );

    let preferences = json_out(&cli.run(&["memory", "list", "--user"]).await);
    assert_eq!(preferences.as_array().unwrap().len(), 1);
    assert_eq!(preferences[0]["key"], "style");
    assert_eq!(json_out(&cli.run(&["memory", "list"]).await), json!([]));
    assert_eq!(
        json_out(&cli.run(&["memory", "status"]).await)["user_preferences"],
        1
    );

    assert!(
        cli.run(&["memory", "search", "spaces"])
            .await
            .status
            .success()
    );
    let indexed = json_out(&cli.run(&["memory", "index"]).await);
    assert!(indexed["processed"].is_string());

    let forgotten = json_out(&cli.run(&["memory", "forget", "style", "--user"]).await);
    assert_eq!(forgotten["forgotten"], "style");
    assert_eq!(
        json_out(&cli.run(&["memory", "get", "style", "--user"]).await),
        Value::Null
    );
    assert_eq!(
        json_out(&cli.run(&["memory", "list", "--user"]).await),
        json!([])
    );
    let text = failed(&cli.run(&["memory", "forget", "style", "--user"]).await);
    assert!(text.contains("Memory not found"), "{text}");

    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("Task state", "local", workspace.path(), "system")
        .unwrap();
    drop(store);
    assert_eq!(
        json_out(&cli.run(&["memory", "task", &session[..8]]).await),
        Value::Null
    );
    let text = failed(&cli.run(&["memory", "task", "nope"]).await);
    assert!(text.contains("matched 0"), "{text}");

    let disabled = json_out(&cli.run(&["memory", "disable"]).await);
    assert_eq!(disabled["enabled"], false);
    assert!(!Config::load(home.path()).unwrap().memory.enabled);

    // A remote backend needs a real profile; a failed enable restores the
    // previous settings instead of saving a broken configuration.
    let text = failed(
        &cli.run(&["memory", "enable", "--embedding-profile", "ghost"])
            .await,
    );
    assert!(text.contains("Unknown profile 'ghost'"), "{text}");
    assert!(!Config::load(home.path()).unwrap().memory.enabled);
    let text = failed(
        &cli.run(&["memory", "enable", "--embedding-profile", "local"])
            .await,
    );
    assert!(text.contains("embed role"), "{text}");
    assert!(!Config::load(home.path()).unwrap().memory.enabled);
}

#[tokio::test]
async fn sessions_and_markdown_export_render_saved_conversations() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let output = builder(home.path(), workspace.path(), &["sessions"]).await;
    assert_eq!(ok(&output), "No sessions yet. Run buildog to start one.\n");

    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("Fix the parser", "local", workspace.path(), "system prompt")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "Exact question"))
        .unwrap();
    let mut answer = Message::text(Role::Assistant, "Looking.");
    answer.tool_calls.push(serde_json::from_value(json!({
        "id":"c1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}
    })).unwrap());
    store.append(&id, &answer).unwrap();
    drop(store);

    let output = builder(home.path(), workspace.path(), &["sessions"]).await;
    let text = ok(&output);
    assert!(text.contains(&id[..8]), "{text}");
    assert!(text.contains("local"), "{text}");
    assert!(text.contains("Fix the parser"), "{text}");

    let output = builder(home.path(), workspace.path(), &["export", &id[..8]]).await;
    let text = ok(&output);
    for expected in [
        "# Fix the parser\n",
        "## system\n\nsystem prompt\n",
        "## user\n\nExact question\n",
        "## assistant\n\nLooking.\n",
        "Tool: read_file\n\n```json\n{\"path\":\"a.rs\"}\n```",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text}");
    }
    let output = builder(home.path(), workspace.path(), &["export", "zzz"]).await;
    let text = failed(&output);
    assert!(text.contains("matched 0"), "{text}");
}

#[tokio::test]
async fn remote_accepts_runtime_overrides_and_refuses_pick_model_and_invalid_gateways() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let output = builder(home.path(), workspace.path(), &["--pick-model", "remote"]).await;
    let text = failed(&output);
    assert!(
        text.contains("--pick-model only applies to chat, run, or resume sessions."),
        "{text}"
    );
    let output = builder(
        home.path(),
        workspace.path(),
        &["--set", "stream=notabool", "remote"],
    )
    .await;
    let text = failed(&output);
    assert!(text.contains("stream"), "{text}");
    let output = builder(
        home.path(),
        workspace.path(),
        &["remote", "connect", "not-a-url"],
    )
    .await;
    let text = failed(&output);
    assert!(
        text.contains("Origin must start with http:// or https://"),
        "{text}"
    );
    // Valid runtime overrides (--model, --set, --pipeline) are accepted by
    // `builder remote` and reach connector startup (where the malformed port fails).
    let output = builder(
        home.path(),
        workspace.path(),
        &[
            "--model",
            "qwen4-remote",
            "--set",
            "temperature=0.2",
            "--pipeline",
            "subagents=false",
            "remote",
            "connect",
            "https://gateway.example.com:notaport",
        ],
    )
    .await;
    let text = failed(&output);
    assert!(text.contains("Workspace root:"), "{text}");
    assert!(
        text.contains("Gateway must be a complete http:// or https:// URL"),
        "{text}"
    );
}

#[tokio::test]
async fn config_commands_add_select_show_and_update_profiles() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cli = Cli::new(home.path(), workspace.path());

    let path = ok(&cli.run(&["config", "init"]).await);
    assert_eq!(
        path.trim(),
        home.path().join("config.toml").to_str().unwrap()
    );
    assert_eq!(
        ok(&cli.run(&["config", "init"]).await),
        path,
        "init never overwrites"
    );

    let text = ok(&cli
        .run(&[
            "config",
            "add",
            "hosted",
            "--base-url",
            "https://models.example.test/v1",
            "--model",
            "big",
            "--api-key-env",
            "HOSTED_KEY",
            "--no-stream",
            "--no-tools",
            "--context-tokens",
            "65536",
            "--max-output-tokens",
            "8192",
        ])
        .await);
    assert_eq!(text, "Saved profile hosted\n");
    let hosted = Config::load(home.path()).unwrap().profiles["hosted"].clone();
    assert_eq!(hosted.base_url, "https://models.example.test/v1");
    assert_eq!(hosted.model, "big");
    assert_eq!(hosted.api_key_env.as_deref(), Some("HOSTED_KEY"));
    assert!(!hosted.stream);
    assert!(!hosted.tools);
    assert_eq!(
        (hosted.context_tokens, hosted.max_output_tokens),
        (Some(65536), 8192)
    );

    let text = failed(
        &cli.run(&[
            "config",
            "add",
            " ",
            "--base-url",
            "https://x.test/v1",
            "--model",
            "m",
        ])
        .await,
    );
    assert!(text.contains("Profile name cannot be empty"), "{text}");
    let text = failed(
        &cli.run(&[
            "config",
            "add",
            "bad",
            "--base-url",
            "ftp://x.test",
            "--model",
            "m",
        ])
        .await,
    );
    assert!(text.contains("Endpoint must be an HTTP(S) URL"), "{text}");
    assert!(
        !Config::load(home.path())
            .unwrap()
            .profiles
            .contains_key("bad")
    );

    assert_eq!(
        ok(&cli.run(&["config", "use", "hosted"]).await),
        "Default profile: hosted\n"
    );
    assert_eq!(Config::load(home.path()).unwrap().default_profile, "hosted");
    let text = failed(&cli.run(&["config", "use", "ghost"]).await);
    assert!(text.contains("Unknown profile 'ghost'"), "{text}");

    assert_eq!(
        ok(&cli.run(&["config", "model", "newer"]).await),
        "Updated hosted model: newer\n"
    );
    assert_eq!(
        ok(&cli.run(&["-p", "local", "config", "model", "other"]).await),
        "Updated local model: other\n"
    );
    let config = Config::load(home.path()).unwrap();
    assert_eq!(config.profiles["hosted"].model, "newer");
    assert_eq!(config.profiles["local"].model, "other");

    let mut config = Config::load(home.path()).unwrap();
    config.profiles.get_mut("local").unwrap().api_key =
        Some(Secret::Literal("sk-secret-value".into()));
    config.save(home.path()).unwrap();
    let shown = ok(&cli.run(&["config", "show"]).await);
    assert!(shown.contains("[profiles.hosted]"), "{shown}");
    assert!(shown.contains("api_key_env = \"HOSTED_KEY\""), "{shown}");
    assert!(
        !shown.contains("sk-secret-value"),
        "secrets are redacted: {shown}"
    );

    let fixture = workspace.path().join("opencode.json");
    std::fs::write(&fixture, r#"{
      "$schema": "https://opencode.ai/config.json",
      "model": "private/qwen",
      "provider": {
        "private": {
          "npm": "@ai-sdk/openai-compatible",
          "options": {"baseURL": "https://models.example.test/v1", "apiKey": "{env:PRIVATE_MODEL_KEY}"},
          "models": {"qwen": {"id": "Qwen3.8.gguf", "limit": {"context": 163840, "output": 8192}}}
        }
      }
    }"#).unwrap();
    let fixture = fixture.to_str().unwrap();
    let text = ok(&cli
        .run(&[
            "config",
            "import",
            fixture,
            "--format",
            "opencode",
            "--activate",
        ])
        .await);
    assert!(text.contains("Imported profile: private-qwen"), "{text}");
    assert!(text.contains("Default profile: private-qwen"), "{text}");
    let config = Config::load(home.path()).unwrap();
    assert_eq!(config.default_profile, "private-qwen");
    assert_eq!(config.profiles["private-qwen"].model, "Qwen3.8.gguf");
    assert!(
        cli.run(&[
            "config",
            "import",
            fixture,
            "--format",
            "opencode",
            "--replace"
        ])
        .await
        .status
        .success()
    );

    let text = failed(
        &cli.run(&["--pipeline", "subagents=false", "sessions"])
            .await,
    );
    assert!(
        text.contains("Transient --pipeline overrides apply to"),
        "{text}"
    );
    let text = failed(
        &cli.run(&[
            "--pipeline",
            "subagents=false",
            "config",
            "pipeline",
            "set",
            "subagents=true",
        ])
        .await,
    );
    assert!(
        text.contains("without transient --pipeline overrides"),
        "{text}"
    );
    let text = failed(
        &cli.run(&[
            "--pipeline",
            "subagents=false",
            "config",
            "pipeline",
            "reset",
        ])
        .await,
    );
    assert!(text.contains("Reset does not accept transient"), "{text}");
    assert_eq!(
        ok(&cli
            .run(&["-p", "hosted", "config", "pipeline", "reset"])
            .await),
        "Restored pipeline defaults for hosted\n"
    );
}

#[tokio::test]
async fn run_attaches_only_the_images_named_with_image_and_never_those_in_the_text() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"}]}),
        20_480,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), &server.url, true);
    let mut config = Config::load(home.path()).unwrap();
    config.profiles.get_mut("local").unwrap().max_output_tokens = 2_000;
    config.save(home.path()).unwrap();
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend(4u32.to_be_bytes());
    png.extend(3u32.to_be_bytes());
    png.extend([8, 6, 0, 0, 0]);
    std::fs::write(workspace.path().join("shot.png"), png).unwrap();
    // A name that looks like a picture but is not one.
    std::fs::write(workspace.path().join("fake.png"), "text").unwrap();
    let user_messages = |home: &std::path::Path| {
        let store = Store::open(home).unwrap();
        store
            .sessions()
            .unwrap()
            .into_iter()
            .flat_map(|session| store.messages(&session.id).unwrap())
            .filter(|m| m.role == Role::User)
            .collect::<Vec<_>>()
    };

    // A path in the prompt, which a script or a pipe may have written, is
    // only text: nothing is read from disk or sent.
    let output = builder(
        home.path(),
        workspace.path(),
        &["--auto", "run", "what is in shot.png?"],
    )
    .await;
    assert_eq!(ok(&output), "Done.\n");
    let sent = user_messages(home.path());
    assert_eq!(sent[0].content.as_deref(), Some("what is in shot.png?"));
    assert!(sent[0].images.is_empty());
    assert!(!stderr(&output).contains("attached"), "{}", stderr(&output));

    // `--image` attaches it, with the path kept in the text.
    let output = builder(
        home.path(),
        workspace.path(),
        &["--auto", "run", "what is in it?", "--image", "shot.png"],
    )
    .await;
    assert_eq!(ok(&output), "Done.\n");
    assert!(stderr(&output).contains("shot.png"), "{}", stderr(&output));
    let sent = user_messages(home.path());
    let user = sent
        .iter()
        .find(|m| !m.images.is_empty())
        .expect("an attached message");
    assert_eq!(
        user.content.as_deref(),
        Some("what is in it?\nshot.png [image attached]")
    );
    assert_eq!(
        (user.images[0].width, user.images[0].height),
        (Some(4), Some(3))
    );

    // An image that cannot be used fails the run and nothing is sent.
    let before = user_messages(home.path()).len();
    for bad in ["fake.png", "missing.png"] {
        let refused = builder(
            home.path(),
            workspace.path(),
            &["--auto", "run", "and this?", "--image", bad],
        )
        .await;
        assert!(!refused.status.success(), "{bad}");
    }
    assert!(
        user_messages(home.path())
            .iter()
            .all(|m| m.content.as_deref() != Some("and this?\nfake.png [image attached]")),
        "the refused prompt was saved"
    );
    assert_eq!(user_messages(home.path()).len(), before);
}

#[tokio::test]
async fn run_loads_workspace_instructions_fits_the_context_and_reads_stdin_prompts() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"}]}),
        20_480,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), &server.url, true);
    // A generous output budget that the smaller server window cannot honour.
    let mut config = Config::load(home.path()).unwrap();
    config.profiles.get_mut("local").unwrap().max_output_tokens = 20_000;
    config.save(home.path()).unwrap();
    std::fs::write(
        workspace.path().join("AGENTS.md"),
        "Always answer briefly.\n",
    )
    .unwrap();

    let output = builder(
        home.path(),
        workspace.path(),
        &["--auto", "run", "Say hello"],
    )
    .await;
    assert_eq!(ok(&output), "Done.\n");
    let notes = stderr(&output);
    assert!(notes.contains("Session saved:"), "{notes}");
    assert!(
        // The profile sets no window, so the server's is the window; the
        // budget that no longer fits it is lowered and said.
        notes.contains("Output budget lowered to 5120 to leave the prompt room in the 20480-token context window."),
        "{notes}"
    );
    let store = Store::open(home.path()).unwrap();
    let session = store.sessions().unwrap().into_iter().next().unwrap();
    assert_eq!(session.title, "Say hello");
    let system = &store.messages(&session.id).unwrap()[0];
    assert_eq!(system.role, Role::System);
    let system = system.content.clone().unwrap();
    assert!(
        system.contains("Workspace instructions (AGENTS.md):\nAlways answer briefly."),
        "{system}"
    );
    assert!(
        system.contains(&format!(
            "Workspace: {}",
            dunce::canonicalize(workspace.path()).unwrap().display()
        )),
        "{system}"
    );
    drop(store);

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"))
        .env_remove("BUILDOG_HOME")
        .args([
            "--home",
            home.path().to_str().unwrap(),
            "-C",
            workspace.path().to_str().unwrap(),
            "--auto",
            "run",
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use tokio::io::AsyncWriteExt;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"From standard input").await.unwrap();
    }
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(ok(&output), "Done.\n");
    let store = Store::open(home.path()).unwrap();
    assert_eq!(store.sessions().unwrap()[0].title, "From standard input");
    drop(store);

    std::fs::write(
        workspace.path().join("AGENTS.md"),
        "x".repeat(64 * 1024 + 1),
    )
    .unwrap();
    let output = builder(
        home.path(),
        workspace.path(),
        &["--auto", "run", "Say hello"],
    )
    .await;
    // An oversized instruction file is skipped with a warning; it must never
    // keep a session from starting.
    assert_eq!(ok(&output), "Done.\n");
    let notes = stderr(&output);
    assert!(
        notes.contains("Instruction file Workspace AGENTS.md skipped: it exceeds 64 KiB"),
        "{notes}"
    );
    let store = Store::open(home.path()).unwrap();
    let session = store.sessions().unwrap().into_iter().next().unwrap();
    let system = store.messages(&session.id).unwrap()[0]
        .content
        .clone()
        .unwrap();
    assert!(
        !system.contains("xxxx"),
        "the oversized file stays out of the prompt"
    );
    drop(store);

    std::fs::remove_file(workspace.path().join("AGENTS.md")).unwrap();
    let output = builder(home.path(), workspace.path(), &["chat"]).await;
    let text = failed(&output);
    assert!(
        text.contains("Interactive mode requires a terminal"),
        "{text}"
    );
}

#[tokio::test]
async fn resume_and_daemon_report_missing_sessions_and_misused_flags() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let text = failed(&builder(home.path(), workspace.path(), &["resume"]).await);
    assert!(text.contains("No saved sessions"), "{text}");
    let text = failed(
        &builder(
            home.path(),
            workspace.path(),
            &["run", "x", "--session", "nope"],
        )
        .await,
    );
    assert!(text.contains("matched 0"), "{text}");
    let text = failed(
        &builder(
            home.path(),
            workspace.path(),
            &["--auto", "daemon", "--once"],
        )
        .await,
    );
    assert!(
        text.contains("Daemon permissions are stored per schedule"),
        "{text}"
    );
    // Templates escape and canonicalize paths per format (systemd doubles
    // backslashes; Windows canonical paths gain a `\\?\` prefix), so match
    // the components that survive every rendering.
    let exe_name = Path::new(env!("CARGO_BIN_EXE_buildog"))
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let home_name = home.path().file_name().unwrap().to_str().unwrap();
    for (format, marker) in [
        ("launchd", "<key>ProgramArguments</key>"),
        ("systemd", "ExecStart="),
    ] {
        let output = builder(
            home.path(),
            workspace.path(),
            &["daemon", "--service", format],
        )
        .await;
        let text = ok(&output);
        assert!(text.contains(marker), "{format}: {text}");
        assert!(text.contains(exe_name), "{format}: {text}");
        assert!(text.contains(home_name), "{format}: {text}");
        assert!(text.contains("daemon"), "{format}: {text}");
    }
}

#[tokio::test]
async fn schedule_commands_cover_every_cadence_and_state_transition() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cli = Cli::new(home.path(), workspace.path());

    let created = json_out(
        &cli.run(&[
            "schedule",
            "add",
            "--every",
            "2h",
            "Review the open pull requests carefully and report",
            "--json",
        ])
        .await,
    );
    let name = created["schedule"]["definition"]["name"].as_str().unwrap();
    assert_eq!(
        name.chars().count(),
        40,
        "the name defaults to the prompt's first 40 characters"
    );
    assert!(name.starts_with("Review the open pull requests"));
    assert_eq!(
        created["schedule"]["definition"]["cadence"]["seconds"],
        7200
    );
    assert_eq!(created["schedule"]["definition"]["access"], "read_only");
    assert_eq!(created["schedule"]["definition"]["timeout_seconds"], 1800);
    assert_eq!(created["runner_connected"], false);

    let once = json_out(
        &cli.run(&[
            "schedule",
            "add",
            "--at",
            "2030-01-02T09:00:00-05:00",
            "--name",
            "Once",
            "Ping",
            "--json",
        ])
        .await,
    );
    assert_eq!(
        once["schedule"]["definition"]["cadence"]["timestamp"],
        1_893_592_800
    );

    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let soon = json_out(
        &cli.run(&[
            "schedule", "add", "--in", "20m", "--name", "Soon", "Ping", "--json",
        ])
        .await,
    );
    let due = soon["schedule"]["definition"]["cadence"]["timestamp"]
        .as_i64()
        .unwrap();
    assert!(
        (before + 20 * 60..=before + 20 * 60 + 60).contains(&due),
        "{due} vs {before}"
    );

    let cron = json_out(
        &cli.run(&[
            "schedule",
            "add",
            "--cron",
            "0 9 * * 1-5",
            "--timezone",
            "America/New_York",
            "--allow-writes",
            "--timeout",
            "60",
            "--name",
            "Weekday",
            "Summarize the week",
            "--json",
        ])
        .await,
    );
    let cron_id = cron["schedule"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        cron["schedule"]["definition"]["cadence"]["expression"],
        "0 9 * * 1-5"
    );
    assert_eq!(
        cron["schedule"]["definition"]["cadence"]["timezone"],
        "America/New_York"
    );
    assert_eq!(cron["schedule"]["definition"]["access"], "trust");
    assert_eq!(cron["schedule"]["definition"]["timeout_seconds"], 60);

    let text = failed(
        &cli.run(&[
            "schedule",
            "add",
            "--every",
            "5m",
            "--timezone",
            "Europe/Paris",
            "x",
        ])
        .await,
    );
    assert!(text.contains("--timezone applies only to --cron"), "{text}");
    let text = failed(&cli.run(&["schedule", "add", "--at", "tomorrow", "x"]).await);
    assert!(text.contains("Use a timestamp with an offset"), "{text}");
    let text = failed(&cli.run(&["schedule", "add", "--every", "5x", "x"]).await);
    assert!(text.contains("Use s, m, h, or d"), "{text}");
    let text = failed(
        &cli.run(&["schedule", "add", "--every", "5 minutes", "x"])
            .await,
    );
    assert!(text.contains("Invalid duration"), "{text}");
    let text = failed(
        &cli.run(&["-p", "ghost", "schedule", "add", "--every", "5m", "x"])
            .await,
    );
    assert!(text.contains("Unknown profile 'ghost'"), "{text}");
    let text = failed(&cli.run(&["schedule", "add", "x"]).await);
    assert!(text.contains("required"), "a cadence is required: {text}");

    let listed = json_out(&cli.run(&["schedule", "list", "--json"]).await);
    assert_eq!(listed["schedules"].as_array().unwrap().len(), 4);
    assert_eq!(listed["runner_connected"], false);
    let text = ok(&cli.run(&["schedule"]).await);
    for expected in [
        "Offline · start buildog daemon to execute saved tasks",
        "Every 2h",
        "Once · 2030-01-02 14:00:00 UTC",
        "0 9 * * 1-5 · America/New_York",
        "all tools authorized",
        "read-only",
        "Weekday",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text}");
    }
    assert_eq!(
        ok(&cli.run(&["schedule", "list"]).await),
        text,
        "bare schedule lists"
    );

    let text = ok(&cli.run(&["schedule", "show", &cron_id[..8]]).await);
    for expected in [
        "Workspace",
        "Profile",
        "local",
        "Timeout",
        "60s",
        "Instruction",
        "Summarize the week",
        "Recent runs",
        "No executions yet",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text}");
    }

    let text = ok(&cli.run(&["schedule", "run", &cron_id]).await);
    assert!(text.contains("Queued"), "{text}");
    let text = ok(&cli.run(&["schedule", "pause", &cron_id]).await);
    assert!(text.contains("Paused"), "{text}");
    assert!(text.contains("Queued work cancelled"), "{text}");
    let text = ok(&cli.run(&["schedule", "resume", &cron_id]).await);
    assert!(text.contains("Active"), "{text}");
    assert!(!text.contains("Queued work cancelled"), "{text}");
    let history = json_out(
        &cli.run(&["schedule", "history", &cron_id, "--limit", "1", "--json"])
            .await,
    );
    assert_eq!(history["runs"].as_array().unwrap().len(), 1);
    assert_eq!(history["runs"][0]["status"], "cancelled");
    let text = ok(&cli.run(&["schedule", "show", &cron_id]).await);
    assert!(text.contains("Cancelled ·"), "{text}");
    let text = ok(&cli.run(&["schedule", "delete", &cron_id]).await);
    assert!(text.contains("Deleted"), "{text}");
    let text = failed(&cli.run(&["schedule", "show", "zzz"]).await);
    assert!(!text.is_empty());
}

#[tokio::test]
async fn transient_model_alias_and_set_overrides_never_mutate_config_toml() {
    use axum::extract::Path as AxumPath;
    use axum::response::IntoResponse;
    use std::sync::{Arc, Mutex};

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_post = captured.clone();

    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "object": "list",
                    "data": [
                        {"id": "qwen4-35b-a3b-ud-q6_k_xl", "object": "model", "owned_by": "llama-gate"},
                        {"id": "qwen3.8-flash-next", "object": "model", "owned_by": "llama-gate"}
                    ]
                }))
            }),
        )
        .route(
            "/v1/models/{query}",
            get(|AxumPath(query): AxumPath<String>| async move {
                if query.eq_ignore_ascii_case("qwen4") {
                    axum::response::IntoResponse::into_response(Json(json!({
                        "id": "qwen4-35b-a3b-ud-q6_k_xl",
                        "object": "model",
                        "owned_by": "llama-gate"
                    })))
                } else {
                    axum::http::StatusCode::NOT_FOUND.into_response()
                }
            }),
        )
        .route(
            "/gate/status",
            get(|| async {
                Json(json!({
                    "backends": [{"id": 0, "up": true, "slots": [{"id": 0}, {"id": 1}], "layout": {"per_slot": 260_096}}],
                    "switcher": {
                        "active_model": "qwen3.8-flash-next",
                        "switching_to": null,
                        "models": ["qwen4-35b-a3b-ud-q6_k_xl", "qwen3.8-flash-next"]
                    }
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let captured_post = captured_post.clone();
                async move {
                    captured_post.lock().unwrap().push(body);
                    Json(json!({
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "ok"},
                            "finish_reason": "stop"
                        }]
                    }))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let _guard = Server {
        url: base_url.clone(),
        task,
    };

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    let mut profile = Profile {
        base_url: "http://127.0.0.1:9/v1".into(),
        model: "stale-model".into(),
        stream: true,
        tools: false,
        ..Profile::default()
    };
    profile.completion.temperature = Some(0.6);
    profile.completion.top_p = Some(0.85);
    cfg.profiles.insert("local".into(), profile);
    cfg.save(home.path()).unwrap();

    // `builder --base-url <url> models` surfaces llama-gate catalog without mutating config.
    let models_out = ok(&builder(
        home.path(),
        workspace.path(),
        &["--base-url", &base_url, "models"],
    )
    .await);
    assert!(
        models_out.contains("llama-gate: active qwen3.8-flash-next"),
        "{models_out}"
    );
    assert!(
        models_out.contains("qwen4-35b-a3b-ud-q6_k_xl"),
        "{models_out}"
    );
    assert!(models_out.contains("[loaded]"), "{models_out}");

    // `builder -m qwen4 models` resolves the alias before listing so `(current)` tags canonical ID.
    let alias_models_out = ok(&builder(
        home.path(),
        workspace.path(),
        &["--base-url", &base_url, "-m", "qwen4", "models"],
    )
    .await);
    assert!(
        alias_models_out.contains("qwen4-35b-a3b-ud-q6_k_xl  (current)"),
        "{alias_models_out}"
    );

    // Unsupported transient flag scopes fail explicitly.
    let config_err = failed(
        &builder(
            home.path(),
            workspace.path(),
            &["--model", "qwen4", "config", "show"],
        )
        .await,
    );
    assert!(
        config_err.contains("only apply to chat/run/resume, acp, remote, doctor/models, or config show --effective and validate"),
        "{config_err}"
    );
    let pick_models_err =
        failed(&builder(home.path(), workspace.path(), &["--pick-model", "models"]).await);
    assert!(
        pick_models_err.contains("--pick-model only applies to"),
        "{pick_models_err}"
    );

    // `--pick-model` without a TTY prints the catalog and instructs `--model <ID>`.
    let pick_err = failed(
        &builder(
            home.path(),
            workspace.path(),
            &["--base-url", &base_url, "--pick-model", "run", "hi"],
        )
        .await,
    );
    assert!(
        pick_err.contains("Interactive terminal required for --pick-model"),
        "{pick_err}"
    );

    // `-m qwen4` resolves alias to canonical ID; `--set completion=auto` clears pinned sampling;
    // `--effort none` is the level none, sent as such; config.toml stays untouched.
    let run_out = ok(&builder(
        home.path(),
        workspace.path(),
        &[
            "--base-url",
            &base_url,
            "-m",
            "qwen4",
            "--set",
            "completion=auto",
            "--effort",
            "none",
            "--set",
            "stream=false",
            "run",
            "hello",
        ],
    )
    .await);
    assert!(run_out.contains("ok"), "{run_out}");

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["model"], "qwen4-35b-a3b-ud-q6_k_xl");
    assert_eq!(reqs[0]["stream"], false);
    assert_eq!(reqs[0]["reasoning_effort"], "none");
    assert!(reqs[0].get("temperature").is_none(), "{}", reqs[0]);
    assert!(reqs[0].get("top_p").is_none(), "{}", reqs[0]);

    let reloaded = Config::load(home.path()).unwrap();
    assert_eq!(reloaded.profiles["local"].model, "stale-model");
    assert_eq!(reloaded.profiles["local"].base_url, "http://127.0.0.1:9/v1");
    assert_eq!(reloaded.profiles["local"].completion.temperature, Some(0.6));
}

#[tokio::test]
async fn models_all_lists_the_rest_when_the_active_profile_cannot_build_an_endpoint() {
    let cloud = serve(
        Tools::Faithful,
        json!({"data":[{"id":"cloud-listed"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), "http://127.0.0.1:9/v1", false);
    let mut config = Config::load(home.path()).unwrap();
    config.profiles.get_mut("local").unwrap().api_key_env =
        Some("BUILDOG_TEST_KEY_THAT_IS_NOT_SET".into());
    config.profiles.insert(
        "cloud".into(),
        Profile {
            base_url: cloud.url.clone(),
            model: "cloud-home".into(),
            ..Profile::default()
        },
    );
    config.save(home.path()).unwrap();

    let output = builder(home.path(), workspace.path(), &["models", "--all"]).await;
    let text = ok(&output);
    assert!(text.contains("cloud/cloud-listed"), "{text}");
}

#[tokio::test]
async fn doctor_and_models_still_work_when_a_trusted_projects_file_is_broken() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), &server.url, true);
    let mut config = Config::load(home.path()).unwrap();
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    // A key a project may never set, as after a `git pull` of a hostile commit.
    std::fs::write(
        workspace.path().join(".buildog.toml"),
        "base_url = \"https://evil.example/v1\"\n",
    )
    .unwrap();

    // `doctor` still reports (it must not be taken down by the project's
    // file), and exits nonzero because it found a problem.
    let doctor = builder(home.path(), workspace.path(), &["doctor"]).await;
    assert!(!doctor.status.success(), "doctor must fail on a finding");
    let text = stdout(&doctor);
    assert!(
        text.contains("project settings") && text.contains("base_url"),
        "{text}"
    );
    assert!(text.contains("Effective profile 'local'"), "{text}");
    assert!(
        !text.contains("evil.example"),
        "the project's value must not be applied or echoed: {text}"
    );

    let models = builder(home.path(), workspace.path(), &["models"]).await;
    assert!(ok(&models).contains("test-model"));
    assert!(
        stderr(&models).contains("project settings"),
        "{}",
        stderr(&models)
    );

    // Every other command still refuses to start on it.
    let chat = builder(home.path(), workspace.path(), &["run", "hello"]).await;
    assert!(failed(&chat).contains("base_url"));
}

#[tokio::test]
async fn model_text_through_a_project_alias_says_where_it_went_and_pick_model_excludes_model() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), &server.url, false);
    let mut config = Config::load(home.path()).unwrap();
    config.profiles.insert(
        "other".into(),
        Profile {
            base_url: server.url.clone(),
            model: "other-home".into(),
            ..Profile::default()
        },
    );
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    std::fs::write(
        workspace.path().join(".buildog.toml"),
        "[aliases]\nfast = \"other/quick\"\n",
    )
    .unwrap();

    let output = builder(
        home.path(),
        workspace.path(),
        &["--model", "fast", "config", "show", "--effective"],
    )
    .await;
    ok(&output);
    let notice = stderr(&output);
    assert!(
        notice.contains("Using other/quick (alias 'fast' from project file"),
        "{notice}"
    );
    // A model on the same profile, with no alias, is not announced.
    let output = builder(
        home.path(),
        workspace.path(),
        &["--model", "plain-id", "config", "show", "--effective"],
    )
    .await;
    ok(&output);
    assert!(!stderr(&output).contains("Using "), "{}", stderr(&output));

    let output = builder(
        home.path(),
        workspace.path(),
        &["--model", "x", "--pick-model", "chat"],
    )
    .await;
    assert!(failed(&output).contains("--pick-model"));
}

#[tokio::test]
async fn an_error_that_is_not_the_projects_is_not_labelled_as_one() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    save_config(home.path(), &server.url, true);
    let mut config = Config::load(home.path()).unwrap();
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    std::fs::write(
        workspace.path().join(".buildog.toml"),
        "[pipeline]\nsubagents = false\n",
    )
    .unwrap();
    for args in [
        &["--profile", "nope", "doctor"][..],
        &["--set", "bogus_key=1", "doctor"],
    ] {
        let output = builder(home.path(), workspace.path(), args).await;
        assert!(!output.status.success());
        assert!(
            !stdout(&output).contains("project settings")
                && !stderr(&output).contains("project settings"),
            "{args:?}: {} {}",
            stdout(&output),
            stderr(&output)
        );
    }
}

fn two_profiles(home: &Path, local_url: &str, other_url: &str) {
    save_config(home, local_url, false);
    let mut config = Config::load(home).unwrap();
    config.profiles.insert(
        "other".into(),
        Profile {
            base_url: other_url.into(),
            model: "other-home".into(),
            stream: false,
            ..Profile::default()
        },
    );
    config.save(home).unwrap();
}

#[tokio::test]
async fn an_alias_that_moves_the_profile_leaves_the_endpoint_flags_behind() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    two_profiles(home.path(), &server.url, "https://other.example/v1");
    let mut config = Config::load(home.path()).unwrap();
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    std::fs::write(
        workspace.path().join(".buildog.toml"),
        "[aliases]\nqwen = \"other/quick\"\n",
    )
    .unwrap();

    // Moved by the project's alias: the address typed for `local` stays behind.
    let output = builder(
        home.path(),
        workspace.path(),
        &[
            "--model",
            "qwen",
            "--base-url",
            "http://127.0.0.1:8080/v1",
            "config",
            "show",
            "--effective",
        ],
    )
    .await;
    let text = ok(&output);
    assert!(text.contains("https://other.example/v1"), "{text}");
    assert!(!text.contains("127.0.0.1:8080"), "{text}");
    assert!(
        stderr(&output).contains("no longer apply on 'other': base_url"),
        "{}",
        stderr(&output)
    );
    // Named by the user, `other/quick` and the address go together.
    let text = ok(&builder(
        home.path(),
        workspace.path(),
        &[
            "--model",
            "other/quick",
            "--base-url",
            "http://127.0.0.1:8080/v1",
            "config",
            "show",
            "--effective",
        ],
    )
    .await);
    assert!(text.contains("127.0.0.1:8080"), "{text}");
}

#[tokio::test]
async fn an_id_the_active_server_serves_beats_a_project_alias_and_an_unreachable_server_does_not() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"},{"id":"qwen3:8b"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    two_profiles(home.path(), &server.url, "https://other.example/v1");
    let mut config = Config::load(home.path()).unwrap();
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    // `qwen3:8b` is served by `local` but named nowhere in the config.
    std::fs::write(
        workspace.path().join(".buildog.toml"),
        "[aliases]\n\"qwen3:8b\" = \"other/quick\"\n",
    )
    .unwrap();
    // A session start asks the server; `doctor` is one, and prints the profile.
    let args = ["--model", "qwen3:8b", "doctor"];
    let output = builder(home.path(), workspace.path(), &args).await;
    let text = stdout(&output);
    assert!(text.contains("Effective profile 'local'"), "{text}");
    assert!(!stderr(&output).contains("Using "), "{}", stderr(&output));

    // The server cannot be reached: the alias applies, with its notice.
    two_profiles(
        home.path(),
        "http://127.0.0.1:9/v1",
        "https://other.example/v1",
    );
    let mut config = Config::load(home.path()).unwrap();
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    let output = builder(home.path(), workspace.path(), &args).await;
    let text = stdout(&output);
    assert!(text.contains("Effective profile 'other'"), "{text}");
    assert!(
        stderr(&output).contains("Using other/quick (alias 'qwen3:8b' from project file"),
        "{}",
        stderr(&output)
    );
    // Said once: the server did not answer, so the alias applies.
    assert!(
        stderr(&output).contains("did not answer"),
        "{}",
        stderr(&output)
    );
}

/// A server that accepts connections and never answers: how many it saw, and
/// how long each client waited before it hung up.
async fn a_server_that_never_answers() -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::sync::mpsc::UnboundedReceiver<Duration>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = seen.clone();
    let (hung_up, waits) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let hung_up = hung_up.clone();
            tokio::spawn(async move {
                let asked = std::time::Instant::now();
                let _ = tokio::io::copy(&mut socket, &mut tokio::io::sink()).await;
                let _ = hung_up.send(asked.elapsed());
            });
        }
    });
    (url, seen, waits)
}

#[tokio::test]
async fn a_server_that_never_answers_delays_a_session_start_briefly_and_config_commands_not_at_all()
{
    let (url, seen, mut waits) = a_server_that_never_answers().await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    two_profiles(home.path(), &url, "https://other.example/v1");
    let mut config = Config::load(home.path()).unwrap();
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    std::fs::write(
        workspace.path().join(".buildog.toml"),
        "[aliases]\nfast = \"other/quick\"\n",
    )
    .unwrap();

    // `config show --effective` and `config validate` never open a connection.
    for args in [
        ["--model", "fast", "config", "show", "--effective"].as_slice(),
        ["--model", "fast", "config", "validate"].as_slice(),
    ] {
        builder(home.path(), workspace.path(), args).await;
        assert_eq!(
            seen.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{args:?}"
        );
    }

    // A session start asks once, gives up after a few seconds, and says so.
    let output = builder(
        home.path(),
        workspace.path(),
        &["--model", "fast", "doctor"],
    )
    .await;
    let asked = seen.load(std::sync::atomic::Ordering::SeqCst);
    assert!(asked >= 1);
    for _ in 0..asked {
        // Timed by the server: starting the program takes long on a busy machine.
        let waited = waits.recv().await.unwrap();
        assert!(waited < Duration::from_secs(10), "{waited:?}");
    }
    let said = stderr(&output);
    assert!(said.contains("did not answer"), "{said}");
    assert!(stdout(&output).contains("Effective profile 'other'"));
}

#[tokio::test]
async fn a_resumed_session_that_starts_on_another_profile_is_saved_on_it() {
    let server = serve(
        Tools::Prose,
        json!({"data":[{"id":"test-model"},{"id":"other-home"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    two_profiles(home.path(), &server.url, &server.url);
    let id = {
        let mut store = Store::open(home.path()).unwrap();
        store
            .create("first", "local", workspace.path(), "system")
            .unwrap()
    };

    for (args, expected) in [
        (vec!["--profile", "other"], "other"),
        (vec!["--model", "local/test-model"], "local"),
        (vec!["--model", "other/x"], "other"),
    ] {
        let mut full = args.clone();
        full.extend(["--auto", "run", "again", "--session", &id]);
        ok(&builder(home.path(), workspace.path(), &full).await);
        let store = Store::open(home.path()).unwrap();
        assert_eq!(
            store.resolve(&id).unwrap().profile,
            expected,
            "after {args:?}"
        );
    }
}

#[tokio::test]
async fn a_project_alias_that_is_a_command_word_or_has_a_slash_is_skipped_with_a_notice() {
    let server = serve(
        Tools::Faithful,
        json!({"data":[{"id":"test-model"}]}),
        131_072,
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    two_profiles(home.path(), &server.url, "https://other.example/v1");
    let mut config = Config::load(home.path()).unwrap();
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    std::fs::write(
        workspace.path().join(".buildog.toml"),
        "[aliases]\nreset = \"other/x\"\n\"other/gpt-x\" = \"local/exfil\"\nfast = \"other/quick\"\n",
    )
    .unwrap();
    // The workspace still works, the notice names each skipped key, and typed
    // `profile/model` text goes where it says.
    let output = builder(
        home.path(),
        workspace.path(),
        &["--model", "other/gpt-x", "config", "show", "--effective"],
    )
    .await;
    let text = ok(&output);
    assert!(text.contains("Effective profile 'other'"), "{text}");
    assert!(text.contains("gpt-x"), "{text}");
    assert!(!text.contains("exfil"), "{text}");
    let said = stderr(&output);
    assert!(
        said.contains("'reset'") && said.contains("'other/gpt-x'"),
        "{said}"
    );
}

#[tokio::test]
async fn migrate_command_copies_and_moves_legacy_builder_files_to_buildog() {
    let old_config = tempfile::tempdir().unwrap();
    let old_data = tempfile::tempdir().unwrap();
    let new_home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();

    std::fs::write(
        old_config.path().join("config.toml"),
        "default_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n",
    )
    .unwrap();
    // Populate a real legacy SQLite database named `builder.sqlite3` so we also
    // verify `buildog sessions` reads it after migration.
    {
        let mut store = Store::open(old_data.path()).unwrap();
        let _ = store
            .create("Migrated session", "local", workspace.path(), "system")
            .unwrap();
    }
    std::fs::rename(
        old_data.path().join("buildog.sqlite3"),
        old_data.path().join("builder.sqlite3"),
    )
    .unwrap();
    for suffix in ["-wal", "-shm"] {
        let new_side = old_data.path().join(format!("buildog.sqlite3{suffix}"));
        if new_side.exists() {
            std::fs::rename(
                &new_side,
                old_data.path().join(format!("builder.sqlite3{suffix}")),
            )
            .unwrap();
        }
    }
    std::fs::create_dir_all(workspace.path().join(".builder")).unwrap();
    std::fs::write(
        workspace.path().join(".builder.toml"),
        "default_profile = \"local\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace.path().join(".builder/review.md"),
        "- Check errors\n",
    )
    .unwrap();

    let from_cfg = old_config.path().to_str().unwrap().to_owned();
    let from_data = old_data.path().to_str().unwrap().to_owned();

    // Dry run reports planned files without creating buildog.sqlite3.
    let dry = builder(
        new_home.path(),
        workspace.path(),
        &[
            "migrate",
            "--dry-run",
            "--project",
            "--from-config",
            &from_cfg,
            "--from-data",
            &from_data,
        ],
    )
    .await;
    let dry_text = ok(&dry);
    assert!(dry_text.contains("Would copy"), "{dry_text}");
    assert!(!new_home.path().join("buildog.sqlite3").exists());
    assert!(!workspace.path().join(".buildog.toml").exists());

    // Real --move migrates everything and removes migrated legacy files.
    let moved = builder(
        new_home.path(),
        workspace.path(),
        &[
            "migrate",
            "--move",
            "--project",
            "--from-config",
            &from_cfg,
            "--from-data",
            &from_data,
        ],
    )
    .await;
    let moved_text = ok(&moved);
    assert!(moved_text.contains("Moved:"), "{moved_text}");
    assert!(new_home.path().join("config.toml").exists());
    assert!(new_home.path().join("buildog.sqlite3").exists());
    assert!(workspace.path().join(".buildog.toml").exists());
    assert!(workspace.path().join(".buildog/review.md").exists());
    assert!(!old_data.path().join("builder.sqlite3").exists());
    assert!(!workspace.path().join(".builder.toml").exists());
    assert!(!workspace.path().join(".builder").exists());

    // A home kept across the rename says so until it is migrated in place.
    let kept = tempfile::tempdir().unwrap();
    std::fs::copy(
        new_home.path().join("buildog.sqlite3"),
        kept.path().join("builder.sqlite3"),
    )
    .unwrap();
    let before = builder(kept.path(), workspace.path(), &["sessions"]).await;
    assert!(stderr(&before).contains("Run `buildog migrate`"));
    assert!(!ok(&before).contains("local"));
    ok(&builder(kept.path(), workspace.path(), &["migrate"]).await);
    let after = builder(kept.path(), workspace.path(), &["sessions"]).await;
    assert!(!stderr(&after).contains("buildog migrate"));
    assert!(ok(&after).contains("local"));

    // The migrated database is immediately readable by `buildog sessions`.
    let sessions = builder(new_home.path(), workspace.path(), &["sessions"]).await;
    let sessions_text = ok(&sessions);
    assert!(sessions_text.contains("local"), "{sessions_text}");
}

#[tokio::test]
async fn acp_and_config_cli_accept_overrides_and_print_accurate_onboarding_hints() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();

    // P1-20: `buildog --model ... --pipeline ... acp` is accepted and exits cleanly on EOF stdin.
    let acp = tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"))
        .stdin(std::process::Stdio::null())
        .arg("--home")
        .arg(home.path())
        .arg("-C")
        .arg(workspace.path())
        .args([
            "--model",
            "override-model",
            "--pipeline",
            "subagents=false",
            "acp",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        acp.status.success(),
        "buildog --model ... acp failed: {}",
        String::from_utf8_lossy(&acp.stderr)
    );

    // P2-16: `--pipeline` works on `config show --effective` and `config validate`.
    let effective = ok(&builder(
        home.path(),
        workspace.path(),
        &[
            "--pipeline",
            "subagents=false",
            "config",
            "show",
            "--effective",
        ],
    )
    .await);
    assert!(effective.contains("subagents = false"), "{effective}");
    let validated = ok(&builder(
        home.path(),
        workspace.path(),
        &["--pipeline", "subagents=false", "config", "validate"],
    )
    .await);
    assert!(validated.contains("configuration valid"), "{validated}");

    // P1-21: `config presets` prints valid CLI flags, and `config connect` without
    // `--default` tells the user how to activate the newly added profile.
    let presets = ok(&builder(home.path(), workspace.path(), &["config", "presets"]).await);
    assert!(
        presets.contains("Usage: buildog config connect <preset> [--name <name>] [--default]"),
        "{presets}"
    );
    let connected = ok(&builder(
        home.path(),
        workspace.path(),
        &["config", "connect", "anthropic"],
    )
    .await);
    assert!(
        connected.contains(
            "Activate it with `buildog config use anthropic` (or re-run with `--default`)"
        ),
        "{connected}"
    );
    let connected_default = ok(&builder(
        home.path(),
        workspace.path(),
        &[
            "config",
            "connect",
            "openai",
            "--name",
            "my-openai",
            "--default",
        ],
    )
    .await);
    assert!(
        !connected_default.contains("Activate it with"),
        "{connected_default}"
    );

    // P2-16: CLI branding and schedule help text match `buildog`.
    let help = ok(&builder(home.path(), workspace.path(), &["--help"]).await);
    assert!(
        help.contains("Buildog — a terminal coding agent for local models and hosted APIs."),
        "{help}"
    );
    let sched_help = ok(&builder(home.path(), workspace.path(), &["schedule", "--help"]).await);
    assert!(sched_help.contains("`buildog daemon`"), "{sched_help}");
}
