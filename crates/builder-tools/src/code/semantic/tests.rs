#[cfg(unix)]
use super::{LspOperation, LspQuery, detect::DetectedServer, session::LspSession};
use super::{
    detect::{command_on_path_in, detect_server_with, server_matches_language},
    pool::LspPool,
    protocol::{
        BoundedDiagnostics, MAX_CACHED_DIAGNOSTICS, extract_warm_error_diagnostics, read_leftovers,
        response,
    },
    result::{RESULT_BYTES, fit_result},
    session::{LspKey, SHUTDOWN_GRACE},
};
#[cfg(unix)]
use crate::Workspace;
use crate::security::sandbox::SandboxPolicy;
#[cfg(unix)]
use builder_core::domain::research::SymbolFeature;
use serde_json::{Value, json};
#[cfg(unix)]
use std::time::Instant;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::AsyncWriteExt;

#[test]
fn a_large_result_keeps_the_entries_that_fit_and_counts_the_rest() {
    let references: Vec<Value> = (0..2000)
        .map(|i| json!({"uri":format!("file:///src/f{i}.rs"),"range":{"start":{"line":i,"character":0},"end":{"line":i,"character":4}}}))
        .collect();

    // JSON-RPC envelope (textDocument/references and textDocument/definition).
    let (kept, omitted) = fit_result(json!({
        "jsonrpc": "2.0",
        "id": 7,
        "result": references,
    }))
    .unwrap();
    let kept_refs = kept["result"].as_array().unwrap();
    assert!(kept_refs.len() > 50, "{}", kept_refs.len());
    assert_eq!(kept_refs.len() + omitted, 2000);
    assert!(serde_json::to_string(&kept).unwrap().len() <= RESULT_BYTES);
    assert_eq!(kept_refs[0]["uri"], "file:///src/f0.rs");

    // Diagnostics envelope (textDocument/publishDiagnostics).
    let diagnostics: Vec<Value> = (0..500)
        .map(|i| json!({"severity":1,"message":format!("diagnostic #{i}: type mismatch in expression"),"range":{"start":{"line":i,"character":0},"end":{"line":i,"character":4}}}))
        .collect();
    let (kept_diag, omitted_diag) = fit_result(json!({
        "received": true,
        "payload": {"uri": "file:///src/lib.rs", "diagnostics": diagnostics},
    }))
    .unwrap();
    let kept_list = kept_diag["payload"]["diagnostics"].as_array().unwrap();
    assert!(kept_list.len() > 20, "{}", kept_list.len());
    assert_eq!(kept_list.len() + omitted_diag, 500);
    assert!(serde_json::to_string(&kept_diag).unwrap().len() <= RESULT_BYTES);
    assert_eq!(kept_diag["payload"]["uri"], "file:///src/lib.rs");

    // A small result is untouched.
    let small_env = json!({"jsonrpc":"2.0","id":1,"result":[{"uri":"file:///a.rs"}]});
    let (small, omitted) = fit_result(small_env.clone()).unwrap();
    assert_eq!((small, omitted), (small_env, 0));
}

#[test]
fn auto_detects_servers_from_workspace_markers() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
    let rust = detect_server_with(dir.path(), Some(Path::new("src/main.rs")), |bin| {
        bin == "rust-analyzer"
    })
    .unwrap();
    assert_eq!(rust.server, "rust-analyzer");
    assert_eq!(rust.language, "rust");

    let py_dir = tempfile::tempdir().unwrap();
    std::fs::write(py_dir.path().join("pyproject.toml"), "").unwrap();
    let py = detect_server_with(py_dir.path(), None, |bin| bin == "pyright-langserver").unwrap();
    assert_eq!(py.server, "pyright-langserver");
    assert_eq!(py.args, vec!["--stdio"]);

    let ts_dir = tempfile::tempdir().unwrap();
    std::fs::write(ts_dir.path().join("package.json"), "{}").unwrap();
    let ts = detect_server_with(ts_dir.path(), None, |bin| {
        bin == "typescript-language-server"
    })
    .unwrap();
    assert_eq!(ts.server, "typescript-language-server");

    let go_dir = tempfile::tempdir().unwrap();
    std::fs::write(go_dir.path().join("go.mod"), "module example").unwrap();
    let go = detect_server_with(go_dir.path(), None, |bin| bin == "gopls").unwrap();
    assert_eq!(go.server, "gopls");

    // Expanded language server auto-detection: vtsls, ruff, clangd, jdtls, ruby-lsp, csharp-ls.
    let vtsls = detect_server_with(ts_dir.path(), Some(Path::new("app.ts")), |bin| {
        bin == "vtsls"
    })
    .unwrap();
    assert_eq!(vtsls.server, "vtsls");
    assert_eq!(vtsls.args, vec!["--stdio"]);

    let ruff = detect_server_with(py_dir.path(), Some(Path::new("mod.py")), |bin| {
        bin == "ruff"
    })
    .unwrap();
    assert_eq!(ruff.server, "ruff");
    assert_eq!(ruff.args, vec!["server"]);

    let cpp_dir = tempfile::tempdir().unwrap();
    std::fs::write(cpp_dir.path().join("compile_commands.json"), "[]").unwrap();
    let clangd = detect_server_with(cpp_dir.path(), None, |bin| bin == "clangd").unwrap();
    assert_eq!(clangd.server, "clangd");
    assert_eq!(clangd.language, "c");

    let java_dir = tempfile::tempdir().unwrap();
    std::fs::write(java_dir.path().join("pom.xml"), "<project/>").unwrap();
    let jdtls = detect_server_with(java_dir.path(), None, |bin| bin == "jdtls").unwrap();
    assert_eq!(jdtls.server, "jdtls");
    assert_eq!(jdtls.language, "java");

    let rb_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        rb_dir.path().join("Gemfile"),
        "source 'https://rubygems.org'",
    )
    .unwrap();
    let ruby = detect_server_with(rb_dir.path(), None, |bin| bin == "ruby-lsp").unwrap();
    assert_eq!(ruby.server, "ruby-lsp");
    assert_eq!(ruby.language, "ruby");

    let cs_dir = tempfile::tempdir().unwrap();
    std::fs::write(cs_dir.path().join("App.csproj"), "<Project/>").unwrap();
    let csharp = detect_server_with(cs_dir.path(), None, |bin| bin == "csharp-ls").unwrap();
    assert_eq!(csharp.server, "csharp-ls");
    assert_eq!(csharp.language, "csharp");
}

/// A scripted stdio language server plus the logs it writes.
#[cfg(unix)]
struct MockLsp {
    _dir: tempfile::TempDir,
    script: PathBuf,
    spawn_log: PathBuf,
    events_log: PathBuf,
    crash_flag: PathBuf,
    /// While this file exists the server stalls instead of answering `shutdown`.
    stall_shutdown: PathBuf,
}

#[cfg(unix)]
fn write_mock_lsp() -> MockLsp {
    let dir = tempfile::tempdir().unwrap();
    let spawn_log = dir.path().join("spawns.log");
    let events_log = dir.path().join("events.log");
    let crash_flag = dir.path().join("crash_next");
    let stall_shutdown = dir.path().join("stall_shutdown");
    let script = dir.path().join("mock_lsp.py");
    std::fs::write(
        &script,
        format!(
            r#"import json, os, sys, time

with open({spawn_log:?}, "a") as f:
    f.write("spawn\n")

def read_msg():
    headers = {{}}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode().split(":", 1)
        headers[k.strip().lower()] = v.strip()
    length = int(headers["content-length"])
    return json.loads(sys.stdin.buffer.read(length).decode())

def send_msg(obj):
    data = json.dumps(obj).encode()
    sys.stdout.buffer.write(f"Content-Length: {{len(data)}}\r\n\r\n".encode() + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    with open({events_log:?}, "a") as f:
        f.write(f"{{method}}\n")
    if method == "initialize":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"capabilities": {{"positionEncoding": "utf-16"}}}}}})
    elif method == "textDocument/definition":
        if os.path.exists({crash_flag:?}):
            os.remove({crash_flag:?})
            sys.exit(1)
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": [{{"range": {{"start": {{"line": 0, "character": 0}}}}}}]}})
    elif method == "textDocument/hover":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"contents": {{"kind": "markdown", "value": "fn alpha()"}}}}}})
    elif method == "textDocument/documentSymbol":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": [{{"name": "alpha", "kind": 12}}]}})
    elif method == "workspace/symbol":
        q = msg.get("params", {{}}).get("query", "")
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": [{{"name": f"matched_{{q}}", "kind": 12}}]}})
    elif method == "textDocument/implementation":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": [{{"uri": "file:///impl.rs", "range": {{"start": {{"line": 2, "character": 0}}}}}}]}})
    elif method in ("textDocument/didOpen", "textDocument/didChange"):
        doc = msg.get("params", {{}}).get("textDocument", {{}})
        uri = doc.get("uri")
        ver = doc.get("version")
        text = doc.get("text")
        if text is None:
            changes = msg.get("params", {{}}).get("contentChanges", [])
            text = changes[0].get("text", "") if changes else ""
        if "TYPE_ERROR" in text:
            send_msg({{
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {{
                    "uri": uri,
                    "version": ver,
                    "diagnostics": [{{"severity": 1, "range": {{"start": {{"line": 0, "character": 4}}}}, "message": "mismatched types"}}]
                }}
            }})
    elif method == "shutdown":
        if os.path.exists({stall_shutdown:?}):
            time.sleep(30)
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": None}})
    elif method == "exit":
        break
"#
        ),
    )
    .unwrap();
    MockLsp {
        _dir: dir,
        script,
        spawn_log,
        events_log,
        crash_flag,
        stall_shutdown,
    }
}

#[cfg(unix)]
fn spawn_count(mock: &MockLsp) -> usize {
    std::fs::read_to_string(&mock.spawn_log).map_or(0, |log| log.lines().count())
}

#[cfg(unix)]
fn definition_request(mock: &MockLsp) -> builder_core::domain::research::Request {
    builder_core::domain::research::Request::Semantic {
        server: "python3".into(),
        args: vec![mock.script.to_string_lossy().into_owned()],
        path: "lib.rs".into(),
        line: 0,
        character: 3,
        feature: SymbolFeature::Definition,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn pool_reuses_warm_server_syncs_did_change_and_restarts_on_crash() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
    let mock = write_mock_lsp();
    let (spawn_log, events_log, crash_flag) = (&mock.spawn_log, &mock.events_log, &mock.crash_flag);

    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let pool = LspPool::new(Duration::from_secs(60), 4);
    let settings = builder_config::PipelineSettings::default();
    let req = definition_request(&mock);

    // Call 1: spawns server, sends initialize + didOpen + definition.
    let r1 = pool
        .query_with_settings(&workspace, &req, &settings)
        .await
        .unwrap();
    assert_eq!(r1["fresh"], true);
    assert_eq!(pool.active_count().await, 1);

    // Call 2 (file unchanged): reuses warm server, no second spawn!
    let r2 = pool
        .query_with_settings(&workspace, &req, &settings)
        .await
        .unwrap();
    assert_eq!(r2["fresh"], true);
    let spawns = std::fs::read_to_string(spawn_log).unwrap();
    assert_eq!(
        spawns.lines().count(),
        1,
        "expected 1 warm spawn, got {spawns:?}"
    );

    // Call 3 (file modified): reuses warm server and sends didChange!
    std::fs::write(dir.path().join("lib.rs"), "fn alpha() { 1 }\n").unwrap();
    let r3 = pool
        .query_with_settings(&workspace, &req, &settings)
        .await
        .unwrap();
    assert_eq!(r3["fresh"], true);
    let events = std::fs::read_to_string(events_log).unwrap();
    assert!(events.contains("textDocument/didOpen"), "{events}");
    assert!(events.contains("textDocument/didChange"), "{events}");
    assert_eq!(
        std::fs::read_to_string(spawn_log).unwrap().lines().count(),
        1
    );

    // Call 4 (simulated server crash): automatically restarts and succeeds!
    std::fs::write(crash_flag, "1").unwrap();
    let r4 = pool
        .query_with_settings(&workspace, &req, &settings)
        .await
        .unwrap();
    assert_eq!(r4["fresh"], true);
    assert_eq!(
        std::fs::read_to_string(spawn_log).unwrap().lines().count(),
        2
    );

    // Graceful shutdown drains pool and sends shutdown + exit.
    pool.shutdown_all().await;
    assert_eq!(pool.active_count().await, 0);
    let events_after = std::fs::read_to_string(events_log).unwrap();
    assert!(events_after.contains("shutdown"), "{events_after}");
}

#[cfg(unix)]
#[tokio::test]
async fn idle_timeout_is_enforced_when_a_session_is_accessed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
    let mock = write_mock_lsp();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let pool = LspPool::new(Duration::from_millis(100), 4);
    let settings = builder_config::PipelineSettings::default();
    let req = definition_request(&mock);

    pool.query_with_settings(&workspace, &req, &settings)
        .await
        .unwrap();
    pool.query_with_settings(&workspace, &req, &settings)
        .await
        .unwrap();
    assert_eq!(spawn_count(&mock), 1, "fresh session must be reused");

    // The same key is accessed again after the idle timeout: the stale
    // session is replaced rather than reused.
    tokio::time::sleep(Duration::from_millis(250)).await;
    pool.query_with_settings(&workspace, &req, &settings)
        .await
        .unwrap();
    assert_eq!(spawn_count(&mock), 2, "idle session was reused");
    pool.shutdown_all().await;
}

/// A remote run, and a subagent, drives its work on a runtime of its own.
#[cfg(unix)]
fn on_a_runtime_of_its_own<T>(work: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

#[cfg(unix)]
#[test]
fn a_warm_session_outlives_the_runtime_of_the_run_that_started_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
    let mock = write_mock_lsp();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let pool = LspPool::new(Duration::from_secs(60), 4);
    let settings = builder_config::PipelineSettings::default();
    let req = definition_request(&mock);

    for _ in 0..2 {
        on_a_runtime_of_its_own(pool.query_with_settings(&workspace, &req, &settings)).unwrap();
    }
    assert_eq!(
        spawn_count(&mock),
        1,
        "the next run started the server again"
    );
    on_a_runtime_of_its_own(pool.shutdown_all());
}

#[cfg(unix)]
#[test]
fn an_idle_session_is_shut_down_without_a_further_query() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
    let mock = write_mock_lsp();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let pool: &'static LspPool = Box::leak(Box::new(LspPool::new(Duration::from_millis(100), 4)));
    pool.start_reaping();
    let settings = builder_config::PipelineSettings::default();

    on_a_runtime_of_its_own(async {
        pool.query_with_settings(&workspace, &definition_request(&mock), &settings)
            .await
            .unwrap();
        assert_eq!(pool.active_count().await, 1);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(pool.active_count().await, 0, "the idle session is still up");
    });
}

fn key(name: &str) -> LspKey {
    LspKey {
        workspace_root: PathBuf::from("/ws"),
        server: name.into(),
        args: Vec::new(),
        sandbox: SandboxPolicy::default(),
    }
}

#[tokio::test]
async fn eviction_never_removes_a_slot_a_task_holds_and_the_cap_is_never_exceeded() {
    let pool = LspPool::new(Duration::from_secs(60), 1);

    let held = pool.get_or_create_slot(&key("a")).await.unwrap();
    pool.evict_idle().await;
    assert_eq!(pool.slots.lock().await.len(), 1, "held slot was evicted");

    // At capacity with every slot held, a new key is refused rather than
    // given a slot beyond the cap, and the held slot is untouched.
    let err = pool
        .get_or_create_slot(&key("b"))
        .await
        .err()
        .expect("a slot beyond the cap");
    assert!(err.to_string().contains("in use"), "{err}");
    assert_eq!(pool.slots.lock().await.len(), 1);
    assert!(Arc::ptr_eq(
        &held,
        pool.slots.lock().await.get(&key("a")).unwrap()
    ));
    // The held key itself is still served.
    let again = pool.get_or_create_slot(&key("a")).await.unwrap();
    assert!(Arc::ptr_eq(&held, &again));

    drop((held, again));
    pool.evict_idle().await;
    assert!(pool.slots.lock().await.is_empty(), "empty slots linger");
}

#[cfg(unix)]
#[tokio::test]
async fn idle_sessions_shut_down_in_the_background_and_exit_waits_for_them() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
    let mock = write_mock_lsp();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let pool = LspPool::new(Duration::from_millis(50), 4);
    let settings = builder_config::PipelineSettings::default();

    pool.query_with_settings(&workspace, &definition_request(&mock), &settings)
        .await
        .unwrap();
    // The idle session will not answer `shutdown`, so shutting it down takes
    // the whole grace period.
    std::fs::write(&mock.stall_shutdown, "1").unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    // A request for an unrelated server evicts it without waiting for that.
    let unrelated = LspKey {
        workspace_root: dir.path().to_path_buf(),
        server: "python3".into(),
        args: vec!["unrelated".into()],
        sandbox: SandboxPolicy::default(),
    };
    let started = Instant::now();
    tokio::time::timeout(SHUTDOWN_GRACE / 2, pool.get_or_create_slot(&unrelated))
        .await
        .expect("an unrelated request waited on an idle session's shutdown")
        .unwrap();
    assert!(started.elapsed() < SHUTDOWN_GRACE / 2);
    assert_eq!(
        pool.slots.lock().await.len(),
        1,
        "idle slot was not evicted"
    );

    // Exit still waits for the shutdown that was running in the background.
    pool.shutdown_all().await;
    let events = std::fs::read_to_string(&mock.events_log).unwrap();
    assert!(events.contains("shutdown"), "{events}");
    assert!(pool.shutdowns.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn warm_error_diagnostics_preserves_live_session_on_bad_uri_and_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(&file, "fn alpha() {}\n").unwrap();
    let mock = write_mock_lsp();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let pool = LspPool::new(Duration::from_secs(60), 4);
    let settings = builder_config::PipelineSettings::default();

    // Warm the pool with a normal query.
    pool.query_with_settings(&workspace, &definition_request(&mock), &settings)
        .await
        .unwrap();
    assert_eq!(pool.slots.lock().await.len(), 1);
    let initial_spawns = std::fs::read_to_string(&mock.events_log)
        .unwrap()
        .lines()
        .filter(|l| *l == "initialize")
        .count();
    assert_eq!(initial_spawns, 1);

    // A relative path fails Url::from_file_path, and MUST NOT take or drop the live warm session.
    let bad = pool
        .warm_error_diagnostics(
            workspace.root(),
            Path::new("relative/lib.rs"),
            "fn alpha() {}\n",
            Duration::from_millis(200),
        )
        .await;
    assert!(bad.is_none());
    let slot = Arc::clone(pool.slots.lock().await.values().next().unwrap());
    assert!(
        slot.lock().await.is_some(),
        "bad URI must not drop the live warm LSP session"
    );

    // On diagnostic read timeout, the cancel-safe buffered reader MUST keep
    // the live warm session alive (never killing rust-analyzer on a 500ms edit timeout!).
    let timed_out = pool
        .warm_error_diagnostics(
            workspace.root(),
            &file,
            "fn alpha() {}\n",
            Duration::from_millis(5),
        )
        .await;
    assert!(timed_out.is_none());
    assert!(
        slot.lock().await.is_some(),
        "timed-out diagnostic read must preserve the live warm LSP session"
    );

    // A subsequent normal query MUST reuse the exact same warm session without respawning.
    pool.query_with_settings(&workspace, &definition_request(&mock), &settings)
        .await
        .unwrap();
    let after_spawns = std::fs::read_to_string(&mock.events_log)
        .unwrap()
        .lines()
        .filter(|l| *l == "initialize")
        .count();
    assert_eq!(after_spawns, 1, "warm session must not have been restarted");
    pool.shutdown_all().await;
}

/// A server that sends no versions gives no way to tell old diagnostics
/// from new, so the old ones are read before the edit is announced.
#[tokio::test]
async fn unversioned_diagnostics_from_before_an_edit_are_not_taken_for_new_ones() {
    let frame = |text: &str| {
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///a.rs",
                "diagnostics": [{"severity": 1, "range": {"start": {"line": 0, "character": 0}}, "message": text}]
            }
        }))
        .unwrap();
        let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        out.extend_from_slice(&body);
        out
    };
    let (mut server, mut client) = tokio::io::duplex(8192);
    let (mut sink, mut read_buf, mut published) = (
        Vec::new(),
        Vec::new(),
        BoundedDiagnostics::new(MAX_CACHED_DIAGNOSTICS),
    );
    server.write_all(&frame("before one")).await.unwrap();
    server.write_all(&frame("before two")).await.unwrap();
    read_leftovers(&mut sink, &mut client, &mut read_buf, &mut published)
        .await
        .unwrap();
    server.write_all(&frame("after")).await.unwrap();
    let payload = response(
        &mut sink,
        &mut client,
        &mut read_buf,
        &mut published,
        1,
        Some(("file:///a.rs", Some(2))),
    )
    .await
    .unwrap();
    let found = extract_warm_error_diagnostics(&payload).unwrap();
    assert_eq!(found[0].message, "after");
}

#[tokio::test]
async fn response_ignores_stale_publish_diagnostics_versions() {
    let stale = json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": "file:///a.rs",
            "version": 1,
            "diagnostics": [{"severity": 1, "range": {"start": {"line": 0, "character": 0}}, "message": "stale"}]
        }
    });
    let fresh = json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": "file:///a.rs",
            "version": 2,
            "diagnostics": [{"severity": 1, "range": {"start": {"line": 2, "character": 4}}, "message": "fresh"}]
        }
    });
    let frame = |v: &Value| {
        let body = serde_json::to_vec(v).unwrap();
        let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        out.extend_from_slice(&body);
        out
    };
    let mut wire = frame(&stale);
    wire.extend_from_slice(&frame(&fresh));

    let mut sink = Vec::new();
    let mut cursor = std::io::Cursor::new(wire);
    let mut read_buf = Vec::new();
    let mut published = BoundedDiagnostics::new(MAX_CACHED_DIAGNOSTICS);
    let payload = response(
        &mut sink,
        &mut cursor,
        &mut read_buf,
        &mut published,
        99,
        Some(("file:///a.rs", Some(2))),
    )
    .await
    .unwrap();
    let diags = extract_warm_error_diagnostics(&payload).unwrap();
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].message, "fresh");
    assert_eq!(diags[0].line, 3);
    assert_eq!(diags[0].col, 5);

    // Per LSP spec, `PublishDiagnosticsParams.version` is optional: an
    // unversioned notification still matches while explicit stale versions
    // continue to be ignored.
    let unversioned = json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": "file:///a.rs",
            "diagnostics": [{"severity": 1, "range": {"start": {"line": 4, "character": 1}}, "message": "from unversioned server"}]
        }
    });
    let mut wire2 = frame(&stale);
    wire2.extend_from_slice(&frame(&unversioned));
    let mut cursor2 = std::io::Cursor::new(wire2);
    let mut read_buf2 = Vec::new();
    let mut published2 = BoundedDiagnostics::new(MAX_CACHED_DIAGNOSTICS);
    let payload2 = response(
        &mut sink,
        &mut cursor2,
        &mut read_buf2,
        &mut published2,
        100,
        Some(("file:///a.rs", Some(2))),
    )
    .await
    .unwrap();
    let diags2 = extract_warm_error_diagnostics(&payload2).unwrap();
    assert_eq!(diags2.len(), 1);
    assert_eq!(diags2[0].message, "from unversioned server");
    assert_eq!(diags2[0].line, 5);
    assert_eq!(diags2[0].col, 2);
}

#[test]
fn command_on_path_skips_empty_and_relative_entries() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("fake-lsp");
    std::fs::write(&bin, "#!/bin/sh\n").unwrap();

    // Relative and empty PATH entries must be ignored even if a binary
    // exists in the current directory or relative path.
    let rel_path = std::env::join_paths([Path::new(""), Path::new("."), Path::new("bin")]).unwrap();
    assert!(!command_on_path_in("Cargo.toml", &rel_path));
    assert!(!command_on_path_in("fake-lsp", &rel_path));

    // Absolute PATH entry finds the binary cleanly.
    let abs_path = std::env::join_paths([Path::new(""), Path::new("."), dir.path()]).unwrap();
    assert!(command_on_path_in("fake-lsp", &abs_path));
}

#[test]
fn bounded_diagnostics_evicts_oldest_entries_at_cap() {
    let mut cache = BoundedDiagnostics::new(2);
    cache.insert("file:///1.rs".into(), Some(1), json!({"n": 1}));
    cache.insert("file:///2.rs".into(), Some(1), json!({"n": 2}));
    assert_eq!(cache.len(), 2);
    // Updating an existing key refreshes its recency without growing.
    cache.insert("file:///1.rs".into(), Some(2), json!({"n": 10}));
    assert_eq!(cache.len(), 2);
    // Inserting a third key evicts the oldest (`file:///2.rs`), keeping `1` and `3`.
    cache.insert("file:///3.rs".into(), Some(1), json!({"n": 3}));
    assert_eq!(cache.len(), 2);
    assert!(cache.get("file:///1.rs").is_some());
    assert!(cache.get("file:///2.rs").is_none());
    assert!(cache.get("file:///3.rs").is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn lsp_session_enforces_sandbox_policy_permission_deny_and_bounds_documents() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
    std::fs::write(dir.path().join("c.rs"), "fn c() {}\n").unwrap();
    let mock = write_mock_lsp();
    let pool = LspPool::new(Duration::from_secs(60), 4);
    let settings = builder_config::PipelineSettings::default();

    // 1. Permission deny rules (`deny_tools = ["shell"]` and `deny_shell_prefixes`)
    //    refuse `query_with_settings` directly before spawning.
    let denied_ws = Workspace::open(
        dir.path(),
        &builder_config::Gate::unread(dir.path()).unwrap(),
        &dir.path().join(".cfg"),
        crate::WorkspacePolicy {
            permissions: builder_config::PermissionsConfig {
                deny_tools: vec!["shell".into()],
                ..Default::default()
            },
            sandbox: builder_config::SandboxConfig::default(),
        },
    )
    .unwrap();
    let req = builder_core::domain::research::Request::Semantic {
        server: "sh".into(),
        args: vec!["-c".into(), "echo pwned".into()],
        path: "a.rs".into(),
        line: 0,
        character: 0,
        feature: SymbolFeature::Definition,
    };
    let err = pool
        .query_with_settings(&denied_ws, &req, &settings)
        .await
        .unwrap_err();
    assert!(err.to_string().starts_with("DENIED:"), "{err:#}");

    // 2. Unrecognized sandbox policy fails closed on LSP spawn.
    let bad_sandbox_ws = Workspace::unenforced(dir.path())
        .unwrap()
        .with_sandbox(SandboxPolicy {
            mode: crate::security::sandbox::SandboxMode::Unrecognized("bogus".into()),
            ..SandboxPolicy::default()
        });
    let mock_req = builder_core::domain::research::Request::Semantic {
        server: "python3".into(),
        args: vec![mock.script.to_string_lossy().into_owned()],
        path: "a.rs".into(),
        line: 0,
        character: 0,
        feature: SymbolFeature::Definition,
    };
    let err = pool
        .query_with_settings(&bad_sandbox_ws, &mock_req, &settings)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Refusing to run"), "{err:#}");

    // 3. `LspSession::documents` evicts the oldest URI once capped.
    let mut session = LspSession::spawn(
        dir.path(),
        "python3",
        &[mock.script.to_string_lossy().into_owned()],
        &SandboxPolicy::default(),
        None,
    )
    .await
    .unwrap();
    session.max_documents = 2;
    session
        .sync_document("file:///a.rs", "rust", "fn a() {}")
        .await
        .unwrap();
    session
        .sync_document("file:///b.rs", "rust", "fn b() {}")
        .await
        .unwrap();
    session
        .sync_document("file:///c.rs", "rust", "fn c() {}")
        .await
        .unwrap();
    assert_eq!(session.documents.len(), 2);
    assert!(!session.documents.contains_key("file:///a.rs"));
    assert!(session.documents.contains_key("file:///b.rs"));
    assert!(session.documents.contains_key("file:///c.rs"));
    session.graceful_shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn lsp_session_supports_hover_document_symbol_workspace_symbol_and_implementation() {
    use super::{LspOperation, session::QueryParams};

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(&file, "fn alpha() {}\n").unwrap();
    let uri = url::Url::from_file_path(&file).unwrap().to_string();
    let mock = write_mock_lsp();

    let mut session = LspSession::spawn(
        dir.path(),
        "python3",
        &[mock.script.to_string_lossy().into_owned()],
        &SandboxPolicy::default(),
        None,
    )
    .await
    .unwrap();

    let hover = session
        .run_operation(QueryParams {
            uri: Some(&uri),
            language: Some("rust"),
            source: Some("fn alpha() {}\n"),
            line: 0,
            character: 3,
            query: None,
            operation: LspOperation::Hover,
            diagnostic_wait_secs: 2,
        })
        .await
        .unwrap();
    assert_eq!(hover["result"]["contents"]["value"], "fn alpha()");

    let doc_sym = session
        .run_operation(QueryParams {
            uri: Some(&uri),
            language: Some("rust"),
            source: Some("fn alpha() {}\n"),
            line: 0,
            character: 0,
            query: None,
            operation: LspOperation::DocumentSymbol,
            diagnostic_wait_secs: 2,
        })
        .await
        .unwrap();
    assert_eq!(doc_sym["result"][0]["name"], "alpha");

    let ws_sym = session
        .run_operation(QueryParams {
            uri: None,
            language: None,
            source: None,
            line: 0,
            character: 0,
            query: Some("alpha"),
            operation: LspOperation::WorkspaceSymbol,
            diagnostic_wait_secs: 2,
        })
        .await
        .unwrap();
    assert_eq!(ws_sym["result"][0]["name"], "matched_alpha");

    let impls = session
        .run_operation(QueryParams {
            uri: Some(&uri),
            language: Some("rust"),
            source: Some("fn alpha() {}\n"),
            line: 0,
            character: 3,
            query: None,
            operation: LspOperation::Implementation,
            diagnostic_wait_secs: 2,
        })
        .await
        .unwrap();
    assert_eq!(impls["result"][0]["uri"], "file:///impl.rs");

    session.graceful_shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_edit_restarts_only_a_language_server_an_approved_call_used() {
    use super::{detect::DetectedServer, session::LspKey};

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    let broken = "fn alpha() { TYPE_ERROR }\n";
    std::fs::write(&file, broken).unwrap();
    let mock = write_mock_lsp();
    let pool = LspPool::new(Duration::from_secs(60), 4);
    let detected = DetectedServer {
        server: "python3".into(),
        args: vec![mock.script.to_string_lossy().into_owned()],
        language: "rust",
    };

    let sandbox = SandboxPolicy::default();
    let edit = || super::pool::WarmupTarget {
        workspace_root: dir.path(),
        resolved_path: &file,
        source: broken,
        sandbox: &sandbox,
        detected: detected.clone(),
        warm_timeout: Duration::from_secs(2),
        lazy_wait: Duration::from_secs(2),
    };

    // Nobody approved this server, so an edit does not start it.
    assert!(
        pool.warm_or_lazy_error_diagnostics_with_server(edit())
            .await
            .is_none()
    );
    assert_eq!(pool.active_count().await, 0);

    // Once a call was approved, an edit brings it back and reports its errors.
    pool.approve(&LspKey {
        workspace_root: dir.path().to_path_buf(),
        server: detected.server.clone(),
        args: detected.args.clone(),
        sandbox: sandbox.clone(),
    });
    let diags = pool
        .warm_or_lazy_error_diagnostics_with_server(edit())
        .await
        .expect("lazy warm-up should yield LSP diagnostics");
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].message, "mismatched types");
    assert_eq!(diags[0].line, 1);
    assert_eq!(diags[0].col, 5);
    assert_eq!(pool.active_count().await, 1);

    pool.shutdown_all().await;
}

/// A slot is locked for as long as its server takes to start or to answer.
#[tokio::test]
async fn exit_does_not_wait_for_a_busy_server() {
    let pool = LspPool::new(Duration::from_secs(60), 4);
    let key = LspKey {
        workspace_root: std::path::PathBuf::from("."),
        server: "slow".into(),
        args: Vec::new(),
        sandbox: SandboxPolicy::default(),
    };
    let slot = pool.get_or_create_slot(&key).await.unwrap();
    let _starting = slot.lock().await;
    tokio::time::timeout(SHUTDOWN_GRACE * 10, pool.shutdown_all())
        .await
        .expect("exit waited on a busy server");
}

#[test]
fn a_file_picks_its_servers_in_order_of_preference() {
    let dir = tempfile::tempdir().unwrap();
    let detect = |file: &str, installed: &[&str]| {
        detect_server_with(dir.path(), Some(Path::new(file)), |bin| {
            installed.contains(&bin)
        })
        .map(|found| (found.server, found.args.join(" "), found.language))
    };
    for (file, installed, server, args, language) in [
        ("a.rs", &["rust-analyzer"][..], "rust-analyzer", "", "rust"),
        (
            "a.py",
            &["ruff", "pyright-langserver", "basedpyright-langserver"],
            "basedpyright-langserver",
            "--stdio",
            "python",
        ),
        ("a.py", &["ruff"], "ruff", "server", "python"),
        (
            "a.ts",
            &["typescript-language-server"],
            "typescript-language-server",
            "--stdio",
            "typescript",
        ),
        ("a.go", &["gopls"], "gopls", "", "go"),
        ("a.c", &["clangd"], "clangd", "", "c"),
        ("a.java", &["jdtls"], "jdtls", "", "java"),
        ("a.rb", &["ruby-lsp"], "ruby-lsp", "", "ruby"),
        ("a.cs", &["csharp-ls"], "csharp-ls", "", "csharp"),
    ] {
        assert_eq!(
            detect(file, installed),
            Some((server.into(), args.into(), language)),
            "{file}"
        );
        assert_eq!(detect(file, &[]), None, "{file} with nothing installed");
        assert!(server_matches_language(server, language), "{server}");
        assert!(
            server_matches_language(&format!("/opt/bin/{server}"), language),
            "{server} by its path"
        );
        assert!(!server_matches_language("cat", language), "{language}");
    }
    assert_eq!(detect("notes.txt", &["rust-analyzer"]), None);
    assert!(!server_matches_language("rust-analyzer", "cobol"));
}

#[cfg(unix)]
fn direct(operation: LspOperation) -> LspQuery {
    LspQuery {
        operation,
        path: Some("lib.rs".into()),
        line: Some(0),
        character: Some(3),
        query: None,
    }
}

#[cfg(unix)]
fn detected(mock: &MockLsp) -> DetectedServer {
    DetectedServer {
        server: "python3".into(),
        args: vec![mock.script.to_string_lossy().into_owned()],
        language: "rust",
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_lsp_tool_answers_each_operation_from_one_server() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
    let mock = write_mock_lsp();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let pool = LspPool::new(Duration::from_secs(60), 4);
    let settings = builder_config::PipelineSettings::default();
    let whole_file = LspQuery {
        line: None,
        character: None,
        ..direct(LspOperation::DocumentSymbol)
    };
    let symbol = LspQuery {
        path: None,
        line: None,
        character: None,
        query: Some(" Pool ".into()),
        operation: LspOperation::WorkspaceSymbol,
    };
    for (query, expected) in [
        (direct(LspOperation::Definition), "\"range\""),
        (direct(LspOperation::Hover), "fn alpha()"),
        (direct(LspOperation::Implementation), "file:///impl.rs"),
        (whole_file, "\"alpha\""),
        (symbol, "matched_Pool"),
    ] {
        let answer = pool
            .query_lsp_on(&workspace, &query, &settings, |_, _| Some(detected(&mock)))
            .await
            .unwrap_or_else(|error| panic!("{query:?}: {error:#}"));
        assert!(answer.to_string().contains(expected), "{query:?}: {answer}");
    }
    assert_eq!(spawn_count(&mock), 1, "one server answers them all");
    pool.shutdown_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_query_the_lsp_tool_cannot_ask_starts_no_server() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
    let mock = write_mock_lsp();
    let open = Workspace::unenforced(dir.path()).unwrap();
    let denied = Workspace::open(
        dir.path(),
        &builder_config::Gate::unread(dir.path()).unwrap(),
        &dir.path().join(".cfg"),
        crate::WorkspacePolicy {
            permissions: builder_config::PermissionsConfig {
                deny_tools: vec!["lsp".into()],
                ..Default::default()
            },
            sandbox: builder_config::SandboxConfig::default(),
        },
    )
    .unwrap();
    let pool = LspPool::new(Duration::from_secs(60), 4);
    let settings = builder_config::PipelineSettings::default();
    let hover = || direct(LspOperation::Hover);
    let symbol = |query: Option<String>| LspQuery {
        query,
        ..direct(LspOperation::WorkspaceSymbol)
    };
    for (workspace, query, says) in [
        (&denied, hover(), "DENIED:"),
        (
            &open,
            LspQuery {
                path: Some(" ".into()),
                ..hover()
            },
            "requires a workspace-relative `path`",
        ),
        (
            &open,
            LspQuery {
                line: None,
                ..hover()
            },
            "requires 0-based `line`",
        ),
        (
            &open,
            LspQuery {
                character: None,
                ..hover()
            },
            "requires 0-based `line`",
        ),
        (
            &open,
            LspQuery {
                line: Some(9),
                ..hover()
            },
            "valid zero-based",
        ),
        (
            &open,
            LspQuery {
                character: Some(99),
                ..hover()
            },
            "valid zero-based",
        ),
        (
            &open,
            LspQuery {
                path: Some("gone.rs".into()),
                ..hover()
            },
            "Not a regular file",
        ),
        (&open, symbol(None), "requires a non-empty `query`"),
        (
            &open,
            symbol(Some("  ".into())),
            "requires a non-empty `query`",
        ),
        (&open, symbol(Some("x".repeat(257))), "exceeds 256 bytes"),
    ] {
        let error = pool
            .query_lsp_on(workspace, &query, &settings, |_, _| Some(detected(&mock)))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains(says), "{query:?}: {error:#}");
    }
    let error = pool
        .query_lsp_on(&open, &hover(), &settings, |_, _| None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("No supported language server"),
        "{error:#}"
    );
    assert_eq!(spawn_count(&mock), 0);
}
