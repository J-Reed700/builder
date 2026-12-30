//! End-to-end tests for dynamic `/model`, `/set`, CLI overrides, and `llama-gate` integration.
use axum::{
    Json, Router,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_config::{CompletionOptions, Config, Profile, SessionProfileRepository};
use builder_core::domain::session::SessionRepository;
use serde_json::{Value, json};
#[cfg(unix)]
use std::time::Duration;
use std::{
    collections::VecDeque,
    path::Path,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
};
use tempfile::TempDir;
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(unix)]
const PTY_BRIDGE_PY: &str = r#"
import os, pty, select, subprocess, sys, termios

master, slave = pty.openpty()
attrs = termios.tcgetattr(slave)
attrs[3] &= ~termios.ECHO
termios.tcsetattr(slave, termios.TCSANOW, attrs)

proc = subprocess.Popen(
    sys.argv[1:],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    start_new_session=True,
    close_fds=True,
)
os.close(slave)

stdin_fd = sys.stdin.fileno()
stdout_fd = sys.stdout.fileno()
os.set_blocking(stdin_fd, False)
os.set_blocking(master, False)

stdin_open = True
master_open = True

while master_open:
    rlist = [master] + ([stdin_fd] if stdin_open else [])
    readable, _, _ = select.select(rlist, [], [], 0.2)
    if master in readable:
        try:
            data = os.read(master, 4096)
        except OSError:
            data = b""
        if not data:
            master_open = False
        else:
            os.write(stdout_fd, data)
    if stdin_open and stdin_fd in readable:
        try:
            inp = os.read(stdin_fd, 4096)
        except OSError:
            inp = b""
        if not inp:
            stdin_open = False
        else:
            os.write(master, inp)
    if proc.poll() is not None and not master_open:
        break

try:
    os.close(master)
except OSError:
    pass
sys.exit(proc.wait())
"#;

#[derive(Clone, Debug)]
struct ModelSpec {
    id: String,
    aliases: Vec<String>,
    live_id: String,
    n_ctx: usize,
    per_slot: usize,
    slots: usize,
}

#[derive(Debug)]
struct GateMockState {
    models: Vec<ModelSpec>,
    active_index: usize,
    switch_calls: Vec<String>,
    props_calls: usize,
    chat_requests: Vec<Value>,
    queued_chat_errors: VecDeque<(u16, Option<&'static str>)>,
}

impl GateMockState {
    fn active(&self) -> &ModelSpec {
        &self.models[self.active_index]
    }

    fn find_index(&self, query: &str) -> Option<usize> {
        self.models.iter().position(|m| {
            m.id.eq_ignore_ascii_case(query)
                || m.live_id.eq_ignore_ascii_case(query)
                || m.aliases.iter().any(|a| a.eq_ignore_ascii_case(query))
        })
    }
}

struct GateServer {
    base_url: String,
    state: Arc<Mutex<GateMockState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for GateServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn gate_v1_models(State(state): State<Arc<Mutex<GateMockState>>>) -> Json<Value> {
    let guard = state.lock().unwrap();
    let active = guard.active();
    let mut data = vec![json!({
        "id": active.live_id,
        "object": "model",
        "created": 1796587402,
        "owned_by": "strata",
        "status": {"value": "loaded"},
        "context_length": active.n_ctx,
        "max_context_length": active.n_ctx,
        "max_model_len": active.n_ctx,
        "limit": {"context": active.n_ctx, "output": active.n_ctx.saturating_sub(8)},
        "meta": {"n_ctx": active.n_ctx, "llamaswap": {"max_output_tokens": active.n_ctx.saturating_sub(8)}},
    })];
    for m in &guard.models {
        data.push(json!({
            "id": m.id,
            "object": "model",
            "created": 0,
            "owned_by": "llama-gate",
        }));
    }
    Json(json!({"object": "list", "data": data}))
}

async fn gate_v1_model_info(
    State(state): State<Arc<Mutex<GateMockState>>>,
    AxumPath(query): AxumPath<String>,
) -> Response {
    let guard = state.lock().unwrap();
    match guard.find_index(&query) {
        Some(idx) => Json(json!({
            "id": guard.models[idx].id,
            "object": "model",
            "created": 0,
            "owned_by": "llama-gate",
        }))
        .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": {
                    "message": format!("the model '{query}' does not exist"),
                    "type": "invalid_request_error",
                    "code": 404
                }
            })),
        )
            .into_response(),
    }
}

async fn gate_status(State(state): State<Arc<Mutex<GateMockState>>>) -> Json<Value> {
    let guard = state.lock().unwrap();
    let active = guard.active();
    let slots: Vec<Value> = (0..active.slots)
        .map(|i| json!({"index": i, "state": "idle"}))
        .collect();
    let all_aliases: Vec<String> = guard
        .models
        .iter()
        .flat_map(|m| std::iter::once(m.live_id.clone()).chain(std::iter::once(m.id.clone())))
        .collect();
    let switcher_models: Vec<&str> = guard.models.iter().map(|m| m.id.as_str()).collect();
    Json(json!({
        "backends": [{
            "build": "Strata 0.1.73",
            "capacity": active.per_slot * active.slots,
            "id": 0,
            "layout": {"kind": "split", "per_slot": active.per_slot},
            "model": "default",
            "name": "default",
            "reported_model": active.live_id,
            "slots": slots,
            "up": true,
        }],
        "models": [{
            "id": 0,
            "name": "default",
            "aliases": all_aliases,
        }],
        "switcher": {
            "active_model": active.id,
            "models": switcher_models,
            "switching_to": null,
        }
    }))
}

async fn gate_props(State(state): State<Arc<Mutex<GateMockState>>>) -> Json<Value> {
    let mut guard = state.lock().unwrap();
    guard.props_calls += 1;
    let active = guard.active().clone();
    Json(json!({
        "total_slots": active.slots,
        "default_generation_settings": {"n_ctx": active.n_ctx},
    }))
}

async fn gate_switch(
    State(state): State<Arc<Mutex<GateMockState>>>,
    Json(body): Json<Value>,
) -> Response {
    let requested = body["model"].as_str().unwrap_or("");
    let mut guard = state.lock().unwrap();
    guard.switch_calls.push(requested.to_owned());
    let Some(idx) = guard.find_index(requested) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "message": format!("unknown switchable model {requested:?}"),
                    "type": "invalid_request_error",
                    "code": 400
                }
            })),
        )
            .into_response();
    };
    let already = idx == guard.active_index;
    guard.active_index = idx;
    let target = guard.models[idx].clone();
    Json(json!({
        "status": if already { "already_active" } else { "switched" },
        "model": target.id,
        "live_id": target.live_id,
        "elapsed_s": if already { 0.0 } else { 0.05 },
    }))
    .into_response()
}

async fn gate_chat_completions(
    State(state): State<Arc<Mutex<GateMockState>>>,
    Json(body): Json<Value>,
) -> Response {
    let mut guard = state.lock().unwrap();
    guard.chat_requests.push(body);
    if let Some((code, retry_after)) = guard.queued_chat_errors.pop_front() {
        let mut headers = HeaderMap::new();
        if let Some(ra) = retry_after {
            headers.insert(header::RETRY_AFTER, HeaderValue::from_static(ra));
        }
        let status = StatusCode::from_u16(code).unwrap();
        return (
            status,
            headers,
            Json(json!({
                "error": {
                    "message": "temporary gate busy / cooldown",
                    "type": "rate_limit_error",
                    "code": code
                }
            })),
        )
            .into_response();
    }
    Json(json!({
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "OK."},
            "finish_reason": "stop"
        }]
    }))
    .into_response()
}

async fn spawn_gate(initial_state: GateMockState) -> GateServer {
    let state = Arc::new(Mutex::new(initial_state));
    let app = Router::new()
        .route("/v1/models", get(gate_v1_models))
        .route("/v1/models/{model}", get(gate_v1_model_info))
        .route("/gate/status", get(gate_status))
        .route("/gate/switch", post(gate_switch))
        .route("/props", get(gate_props))
        .route("/v1/chat/completions", post(gate_chat_completions))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    GateServer {
        base_url,
        state,
        task,
    }
}

fn default_gate_state() -> GateMockState {
    GateMockState {
        models: vec![
            ModelSpec {
                id: "qwen3.8-flash-next".into(),
                aliases: vec!["flash-next".into(), "planner".into(), "architect".into()],
                live_id:
                    "qwen3.8-flash-next-unsloth-custom-qwen3-8-flash-next-abliterated-ud-iq3-xx"
                        .into(),
                n_ctx: 262144,
                per_slot: 260096,
                slots: 3,
            },
            ModelSpec {
                id: "qwen4-35b-a3b-ud-q6_k_xl".into(),
                aliases: vec!["qwen4".into(), "implementer".into(), "default".into()],
                live_id: "qwen4-35b-a3b-ud-q6_k_xl".into(),
                n_ctx: 262144,
                per_slot: 260096,
                slots: 2,
            },
        ],
        active_index: 0,
        switch_calls: Vec::new(),
        props_calls: 0,
        chat_requests: Vec::new(),
        queued_chat_errors: VecDeque::new(),
    }
}

fn write_config(
    home: &Path,
    base_url: &str,
    model: &str,
    context_tokens: usize,
    idle_timeout_secs: u64,
    temperature: Option<f64>,
    top_p: Option<f64>,
) {
    let mut config = Config::default();
    config.profiles.insert(
        "local".into(),
        Profile {
            base_url: base_url.into(),
            model: model.into(),
            stream: false,
            tools: false,
            context_tokens: Some(context_tokens),
            max_output_tokens: 4096,
            idle_timeout_secs,
            completion: CompletionOptions {
                temperature,
                top_p,
                ..CompletionOptions::default()
            },
            ..Profile::default()
        },
    );
    config.save(home).unwrap();
}

async fn run_cli(home: &Path, workspace: &Path, args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_builder"))
        .env_remove("BUILDER_HOME")
        .arg("--home")
        .arg(home)
        .arg("-C")
        .arg(workspace)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap()
}

#[cfg(unix)]
struct PtySession {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    captured: String,
    prompt_count: usize,
}

#[cfg(unix)]
impl PtySession {
    async fn spawn(home: &Path, workspace: &Path, args: &[&str]) -> Self {
        let mut child = tokio::process::Command::new("python3")
            .env_remove("BUILDER_HOME")
            .arg("-u")
            .arg("-c")
            .arg(PTY_BRIDGE_PY)
            .arg(env!("CARGO_BIN_EXE_builder"))
            .arg("--home")
            .arg(home)
            .arg("-C")
            .arg(workspace)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut session = Self {
            child,
            stdin,
            stdout,
            captured: String::new(),
            prompt_count: 0,
        };
        session.wait_for_next_prompt().await;
        session
    }

    async fn wait_for_next_prompt(&mut self) {
        let marker = "builder › ";
        let target_count = self.prompt_count + 1;
        let mut buf = [0u8; 4096];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let count = self.captured.matches(marker).count();
            if count >= target_count {
                self.prompt_count = count;
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for prompt #{target_count}; captured:\n{}",
                self.captured
            );
            let n = tokio::time::timeout(remaining, self.stdout.read(&mut buf))
                .await
                .expect("timed out reading PTY")
                .unwrap();
            assert!(
                n > 0,
                "PTY closed before prompt #{target_count}; captured:\n{}",
                self.captured
            );
            self.captured.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }

    async fn send_line(&mut self, line: &str) {
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        self.stdin.flush().await.unwrap();
        self.wait_for_next_prompt().await;
    }

    async fn finish(mut self) -> (std::process::ExitStatus, String) {
        self.stdin.write_all(b"/exit\n").await.unwrap();
        self.stdin.flush().await.unwrap();
        drop(self.stdin);
        let mut rest = Vec::new();
        self.stdout.read_to_end(&mut rest).await.unwrap();
        self.captured.push_str(&String::from_utf8_lossy(&rest));
        let status = self.child.wait().await.unwrap();
        (status, self.captured)
    }
}

#[tokio::test]
async fn builder_models_and_pick_model_plain_against_mock_llama_gate() {
    let server = spawn_gate(default_gate_state()).await;
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    write_config(
        home.path(),
        &server.base_url,
        "qwen3.8-flash-next",
        262144,
        90,
        Some(0.6),
        Some(0.85),
    );

    let out = run_cli(home.path(), workspace.path(), &["models"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("llama-gate: active qwen3.8-flash-next"));
    assert!(stdout.contains("3 slots"));
    assert!(stdout.contains("254k ctx"));
    assert!(stdout.contains("qwen3.8-flash-next"));
    assert!(stdout.contains("[loaded]"));
    assert!(stdout.contains("(current)"));
    assert!(stdout.contains("qwen4-35b-a3b-ud-q6_k_xl"));
    // Raw live Strata model_name duplicate is deduplicated from the list.
    assert!(
        !stdout.contains("abliterated-UD-IQ3_XXS")
            && !stdout.contains("unsloth-custom-qwen3-8-flash-next"),
        "expected live runtime duplicate to be deduplicated:\n{stdout}"
    );

    // --pick-model --plain prints available models and exits cleanly with guidance.
    let pick_out = run_cli(home.path(), workspace.path(), &["--pick-model", "--plain"]).await;
    assert!(!pick_out.status.success());
    let pick_stdout = String::from_utf8_lossy(&pick_out.stdout);
    let pick_stderr = String::from_utf8_lossy(&pick_out.stderr);
    assert!(pick_stdout.contains("qwen3.8-flash-next  [loaded] (current) 254k ctx"));
    assert!(pick_stdout.contains("qwen4-35b-a3b-ud-q6_k_xl"));
    assert!(pick_stderr.contains("pass --model <ID> instead"));
}

#[cfg(unix)]
#[tokio::test]
async fn interactive_model_and_set_overrides_never_mutate_config_toml() {
    let server = spawn_gate(default_gate_state()).await;
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    write_config(
        home.path(),
        &server.base_url,
        "qwen3.8-flash-next",
        262144,
        90,
        Some(0.6),
        Some(0.85),
    );
    let config_path = home.path().join("config.toml");
    let before_bytes = std::fs::read(&config_path).unwrap();

    let mut repl = PtySession::spawn(home.path(), workspace.path(), &["--plain"]).await;
    for cmd in [
        "/model",
        "/model qwen4",
        "/status",
        "hello one",
        "/model qwen3.8-flash-next --lazy",
        "/set completion=auto reasoning_effort=high",
        "hello two",
        "/set reset",
        "hello three",
    ] {
        repl.send_line(cmd).await;
    }
    let (status, output) = repl.finish().await;
    assert!(status.success(), "output:\n{output}");

    // /model listed loaded/current models, and /model qwen4 resolved + switched + warned on timeout.
    assert!(
        output.contains("llama-gate: active qwen3.8-flash-next · 3 slots · 254k ctx"),
        "output:\n{output}"
    );
    assert!(
        output.contains("Model: qwen4-35b-a3b-ud-q6_k_xl (session override)"),
        "output:\n{output}"
    );
    assert!(
        output.contains("idle_timeout_secs is 90s"),
        "output:\n{output}"
    );

    // /status displays active model override, llama-gate info, and timeout tip.
    // A long field wraps onto a row whose empty label is still styled, so
    // strip the styling before joining wrapped rows.
    let collapsed = console::strip_ansi_codes(&output)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        collapsed
            .contains("local · qwen4-35b-a3b-ud-q6_k_xl (override; config: qwen3.8-flash-next)"),
        "output:\n{output}"
    );
    assert!(
        collapsed.contains("active: qwen4-35b-a3b-ud-q6_k_xl · 2 switchable · 2 slots · 254k ctx"),
        "output:\n{output}"
    );
    assert!(
        collapsed.contains("idle_timeout_secs=90s (< 240s)"),
        "output:\n{output}"
    );

    // config.toml stayed byte-for-byte untouched through all transient overrides.
    let after_bytes = std::fs::read(&config_path).unwrap();
    assert_eq!(before_bytes, after_bytes);

    // Inspect recorded mock server traffic.
    let guard = server.state.lock().unwrap();
    assert_eq!(guard.switch_calls, vec!["qwen4-35b-a3b-ud-q6_k_xl"]);
    assert_eq!(guard.chat_requests.len(), 3);

    // 1. After `/model qwen4`: sends resolved canonical model + pinned completion defaults.
    let req1 = &guard.chat_requests[0];
    assert_eq!(req1["model"], "qwen4-35b-a3b-ud-q6_k_xl");
    assert_eq!(req1["temperature"], 0.6);
    assert_eq!(req1["top_p"], 0.85);
    assert!(req1.get("reasoning_effort").is_none());

    // 2. After `/model qwen3.8-flash-next --lazy` and `/set completion=auto reasoning_effort=high`:
    //    no extra /gate/switch call, pinned sampling cleared, reasoning_effort injected.
    let req2 = &guard.chat_requests[1];
    assert_eq!(req2["model"], "qwen3.8-flash-next");
    assert!(req2.get("temperature").is_none(), "req2: {req2}");
    assert!(req2.get("top_p").is_none(), "req2: {req2}");
    assert_eq!(req2["reasoning_effort"], "high");

    // 3. After `/set reset`: restores config.toml defaults.
    let req3 = &guard.chat_requests[2];
    assert_eq!(req3["model"], "qwen3.8-flash-next");
    assert_eq!(req3["temperature"], 0.6);
    assert_eq!(req3["top_p"], 0.85);
    assert!(req3.get("reasoning_effort").is_none(), "req3: {req3}");
}

#[cfg(unix)]
#[tokio::test]
async fn set_save_persists_and_respects_optimistic_baseline_check() {
    let server = spawn_gate(default_gate_state()).await;
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    write_config(
        home.path(),
        &server.base_url,
        "qwen3.8-flash-next",
        262144,
        300,
        Some(0.6),
        Some(0.85),
    );

    let mut repl1 = PtySession::spawn(home.path(), workspace.path(), &["--plain"]).await;
    repl1.send_line("/set temperature=0.9").await;
    repl1.send_line("/set save").await;
    let (status1, output1) = repl1.finish().await;
    assert!(status1.success(), "output:\n{output1}");
    let saved = Config::load(home.path()).unwrap();
    assert_eq!(saved.profiles["local"].completion.temperature, Some(0.9));

    // Optimistic conflict: external edit after REPL startup blocks `/set save`.
    let mut repl2 = PtySession::spawn(home.path(), workspace.path(), &["--plain"]).await;
    repl2.send_line("/status").await;
    assert!(repl2.captured.contains("llama-gate"));

    // Mutate config.toml externally behind the running REPL.
    let mut external = Config::load(home.path()).unwrap();
    external
        .profiles
        .get_mut("local")
        .unwrap()
        .max_output_tokens = 8192;
    external.save(home.path()).unwrap();

    repl2.send_line("/set temperature=0.5").await;
    repl2.send_line("/set save").await;
    let (status2, output2) = repl2.finish().await;
    assert!(status2.success(), "output:\n{output2}");
    assert!(
        output2.contains("changed elsewhere"),
        "expected optimistic baseline refusal; output:\n{output2}"
    );
    let after_conflict = Config::load(home.path()).unwrap();
    assert_eq!(after_conflict.profiles["local"].max_output_tokens, 8192);
    assert_eq!(
        after_conflict.profiles["local"].completion.temperature,
        Some(0.9)
    );
}

/// With a trusted project layer and a flag in force, `/set` and `/set save`
/// still write only the user's own profile: the project's values and the flag
/// are not saved to `config.toml` or into the session, and a header's value is
/// never printed.
#[cfg(unix)]
#[tokio::test]
async fn set_save_writes_only_the_session_overrides_when_project_and_flag_layers_apply() {
    let server = spawn_gate(default_gate_state()).await;
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    write_config(
        home.path(),
        &server.base_url,
        "qwen3.8-flash-next",
        262144,
        300,
        Some(0.6),
        Some(0.85),
    );
    let mut config = Config::load(home.path()).unwrap();
    config.trusted_workspaces = vec![builder_config::TrustedWorkspace::Path(
        dunce::canonicalize(workspace.path()).unwrap(),
    )];
    config.save(home.path()).unwrap();
    std::fs::write(
        workspace.path().join(".builder.toml"),
        "[pipeline]\nsubagents = false\n[aliases]\nfast = \"local/qwen4\"\n",
    )
    .unwrap();

    let mut repl = PtySession::spawn(
        home.path(),
        workspace.path(),
        &["--plain", "--set", "max_attempts=7"],
    )
    .await;
    // A literal header value is accepted and shown redacted; a reference to
    // the environment that replaces it is shown as the variable it reads.
    repl.send_line("/set temperature=0.4 headers.X-Org=pty-header-secret")
        .await;
    repl.send_line("/set temperature=0.9 headers.X-Org=env:PATH")
        .await;
    repl.send_line("/set save").await;
    repl.send_line("/status").await;
    let (status, output) = repl.finish().await;
    assert!(status.success(), "output:\n{output}");
    assert!(!output.contains("pty-header-secret"), "output:\n{output}");
    assert!(
        output.contains("headers.x-org=[redacted]"),
        "output:\n{output}"
    );
    assert!(
        output.contains("headers.x-org=<env:PATH>"),
        "output:\n{output}"
    );

    let saved = Config::load(home.path()).unwrap();
    let local = &saved.profiles["local"];
    assert_eq!(local.completion.temperature, Some(0.9));
    assert!(local.headers.contains_key("x-org"));
    assert!(local.pipeline.subagents, "the project's value is not saved");
    assert_eq!(local.max_attempts, 5, "the flag's value is not saved");
    assert!(saved.aliases.is_empty(), "the project's alias is not saved");
}

#[cfg(unix)]
#[tokio::test]
async fn context_fit_unratchets_when_switching_from_small_to_large_model() {
    let mut state = default_gate_state();
    // Initial model has a 32k context; second model has 260096 per-slot context.
    state.models[0].n_ctx = 32768;
    state.models[0].per_slot = 32768;
    let server = spawn_gate(state).await;
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    write_config(
        home.path(),
        &server.base_url,
        "qwen3.8-flash-next",
        262144,
        300,
        None,
        None,
    );

    let mut repl = PtySession::spawn(home.path(), workspace.path(), &["--plain"]).await;
    repl.send_line("/status").await;
    repl.send_line("/model qwen4").await;
    repl.send_line("/status").await;
    let (status, output) = repl.finish().await;
    assert!(status.success(), "output:\n{output}");

    // Before switch: fitted down from 262,144 to 32,768.
    assert!(output.contains("of 32,768 tokens"), "output:\n{output}");
    // After switching to qwen4: un-ratcheted back up to 260,096 instead of staying at 32,768.
    assert!(output.contains("of 260,096 tokens"), "output:\n{output}");
    assert!(
        // The line can wrap between the two.
        output.contains("260,096 ctx") && output.contains("(server-fitted)"),
        "output:\n{output}"
    );
}

#[tokio::test]
async fn retries_cold_swap_429_and_503_before_succeeding() {
    let mut state = default_gate_state();
    state.queued_chat_errors.push_back((429, Some("0")));
    state.queued_chat_errors.push_back((503, Some("0")));
    let server = spawn_gate(state).await;
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    write_config(
        home.path(),
        &server.base_url,
        "qwen3.8-flash-next",
        262144,
        300,
        None,
        None,
    );

    let out = run_cli(home.path(), workspace.path(), &["run", "ping"]).await;
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("OK."), "stdout:\n{stdout}");
    let guard = server.state.lock().unwrap();
    assert_eq!(guard.chat_requests.len(), 3);
}

/// Save `assignments` as the session's own overrides, as `/set` does.
fn save_session_overrides(home: &std::path::Path, session: &str, assignments: &[&str]) {
    let mut overrides = builder_config::ProfileOverrides::default();
    overrides
        .apply_assignments(
            &assignments
                .iter()
                .map(|assignment| (*assignment).into())
                .collect::<Vec<String>>(),
        )
        .unwrap();
    let mut store = builder_store::Store::open(home).unwrap();
    let profile = store
        .sessions()
        .unwrap()
        .into_iter()
        .find(|saved| saved.id == session)
        .unwrap()
        .profile;
    store
        .save_session_profile(session, &profile, "", &overrides)
        .unwrap();
}

#[tokio::test]
async fn session_overrides_persist_and_flags_do_not() {
    let server = spawn_gate(default_gate_state()).await;
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    write_config(
        home.path(),
        &server.base_url,
        "qwen3.8-flash-next",
        262144,
        300,
        Some(0.6),
        Some(0.85),
    );

    // Flags apply to the run they are given to and are not saved with the session.
    let first = run_cli(
        home.path(),
        workspace.path(),
        &[
            "--model",
            "qwen4",
            "--set",
            "temperature=0.25",
            "run",
            "first turn",
        ],
    )
    .await;
    assert!(
        first.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let store = builder_store::Store::open(home.path()).unwrap();
    let session_id = store.sessions().unwrap()[0].id.clone();
    assert!(
        store
            .session_overrides(&session_id, &builder_config::Profile::default())
            .unwrap()
            .0
            .is_empty(),
        "flags are not session overrides"
    );
    drop(store);

    // The session's own overrides, as `/set` saves them, are restored on resume
    // without any flag.
    save_session_overrides(
        home.path(),
        &session_id,
        &[
            "model=qwen4-35b-a3b-ud-q6_k_xl",
            "temperature=0.25",
            "reasoning_effort=high",
            "headers.X-Org=env:PATH",
        ],
    );
    let second = run_cli(
        home.path(),
        workspace.path(),
        &["run", "--session", &session_id, "second turn"],
    )
    .await;
    assert!(
        second.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&second.stderr)
    );
    // A flag given on resume wins for that run and leaves what was saved alone.
    let third = run_cli(
        home.path(),
        workspace.path(),
        &[
            "--set",
            "temperature=0.9",
            "run",
            "--session",
            &session_id,
            "third turn",
        ],
    )
    .await;
    assert!(
        third.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&third.stderr)
    );

    let guard = server.state.lock().unwrap();
    assert_eq!(guard.chat_requests.len(), 3);
    let first_request = &guard.chat_requests[0];
    assert_eq!(first_request["model"], "qwen4-35b-a3b-ud-q6_k_xl");
    assert_eq!(first_request["temperature"], 0.25);
    for (idx, temperature) in [(1, 0.25), (2, 0.9)] {
        let req = &guard.chat_requests[idx];
        assert_eq!(
            req["model"], "qwen4-35b-a3b-ud-q6_k_xl",
            "turn {idx} reverted to config default: {req}"
        );
        assert_eq!(req["reasoning_effort"], "high", "turn {idx}: {req}");
        // Chat Completions to a model that is not an OpenAI reasoning family
        // keeps the sampling asked for, beside the effort.
        assert_eq!(req["temperature"], temperature, "turn {idx}: {req}");
    }
    drop(guard);
    let (saved, _) = builder_store::Store::open(home.path())
        .unwrap()
        .session_overrides(&session_id, &builder_config::Profile::default())
        .unwrap();
    assert_eq!(
        saved.get("temperature"),
        Some(builder_config::OverrideAction::Set("0.25".into())),
        "the flag on the third turn was not saved"
    );
}

#[tokio::test]
async fn resume_drops_a_saved_override_that_no_longer_validates_and_keeps_the_rest() {
    let server = spawn_gate(default_gate_state()).await;
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    write_config(
        home.path(),
        &server.base_url,
        "qwen3.8-flash-next",
        262144,
        300,
        Some(0.6),
        Some(0.85),
    );
    let first = run_cli(home.path(), workspace.path(), &["run", "first turn"]).await;
    assert!(first.status.success());
    let store = builder_store::Store::open(home.path()).unwrap();
    let session_id = store.sessions().unwrap()[0].id.clone();
    drop(store);
    save_session_overrides(home.path(), &session_id, &["temperature=0.25"]);

    // A later Builder version removed one setting and tightened another's range.
    let conn = rusqlite::Connection::open(home.path().join("builder.sqlite3")).unwrap();
    let saved: String = conn
        .query_row("SELECT overrides FROM session_overrides", [], |r| r.get(0))
        .unwrap();
    let mut saved: Value = serde_json::from_str(&saved).unwrap();
    saved["entries"]["retired_setting"] = json!({"action": "set", "value": "1"});
    saved["entries"]["compact_at_percent"] = json!({"action": "set", "value": "999"});
    conn.execute(
        "UPDATE session_overrides SET overrides=?1",
        [saved.to_string()],
    )
    .unwrap();
    drop(conn);

    let resumed = run_cli(
        home.path(),
        workspace.path(),
        &["run", "--session", &session_id, "second turn"],
    )
    .await;
    let stderr = String::from_utf8_lossy(&resumed.stderr);
    assert!(resumed.status.success(), "stderr:\n{stderr}");
    assert!(
        stderr.contains("dropped saved override retired_setting")
            && stderr.contains("dropped saved override compact_at_percent"),
        "each dropped override is named: {stderr}"
    );
    let guard = server.state.lock().unwrap();
    assert_eq!(
        guard.chat_requests.last().unwrap()["temperature"],
        0.25,
        "the still-valid override applies"
    );
}
