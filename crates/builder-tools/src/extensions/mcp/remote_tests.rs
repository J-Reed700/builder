//! How the client deals with what remote servers answer, good and bad.
use super::{
    MCP_PROTOCOL_VERSION, McpClient, McpConfig, McpManager, McpOAuthConfig, McpServerConfig,
    McpTransportKind,
    tests::{ParsedHttpReq, read_http_request, write_http_response},
};
use crate::security::sandbox::SandboxPolicy;
use builder_config::{Gated, Secret};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::{io::AsyncWriteExt, net::TcpListener, sync::mpsc};

/// One HTTP answer of a scripted server.
struct Reply {
    status: &'static str,
    headers: Vec<(&'static str, &'static str)>,
    body: String,
}

fn reply(status: &'static str, body: impl Into<String>) -> Reply {
    Reply {
        status,
        headers: vec![("Content-Type", "application/json")],
        body: body.into(),
    }
}

fn events(body: impl Into<String>) -> Reply {
    Reply {
        status: "200 OK",
        headers: vec![("Content-Type", "text/event-stream")],
        body: body.into(),
    }
}

fn answer(call: &Value, result: &Value) -> Reply {
    let body = json!({"jsonrpc": "2.0", "id": call["id"], "result": result});
    reply("200 OK", body.to_string())
}

/// What a server with one of everything returns for `call`.
fn healthy(call: &Value) -> Reply {
    let result = match call["method"].as_str().unwrap_or("") {
        "initialize" => json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": "docs", "version": "2.1"},
        }),
        // Two pages, with entries that name nothing.
        "tools/list" if call["params"]["cursor"].is_null() => json!({
            "tools": [{"description": "no name"}, {"name": " "}, {"name": "find", "inputSchema": {}}],
            "nextCursor": "2",
        }),
        "tools/list" => json!({"tools": [{"name": "add", "description": "Adds."}]}),
        "resources/list" if call["params"]["cursor"].is_null() => json!({
            "resources": [{"name": "no uri"}, {"uri": " "}, {"uri": "doc://b", "mimeType": "text/plain"}],
            "nextCursor": "2",
        }),
        "resources/list" => json!({
            "resources": [{"uri": "doc://a", "name": "A", "description": "First."}],
        }),
        "resources/read" => json!({"contents": [
            {"uri": call["params"]["uri"], "text": "body"},
            {"blob": "aGk="},
        ]}),
        "prompts/list" if call["params"]["cursor"].is_null() => json!({
            "prompts": [{"description": "no name"}, {"name": " "}, {
                "name": "review",
                "description": "Reviews.",
                "arguments": [{"name": "file", "required": true}, {"description": "no name"}],
            }],
            "nextCursor": "2",
        }),
        "prompts/list" => json!({"prompts": [{"name": "ask"}]}),
        "prompts/get" => json!({
            "description": "Reviews.",
            "messages": [
                {"role": "assistant", "content": "plain"},
                {"content": {"type": "text", "text": call["params"]["arguments"].to_string()}},
                {"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]},
                {"content": 7},
            ],
        }),
        "tools/call" => json!({"content": [{"type": "text", "text": "called"}]}),
        _ => return reply("202 Accepted", ""),
    };
    answer(call, &result)
}

/// Serve `script` on a local port until the test ends. A request it returns
/// nothing for gets the [`healthy`] answer.
async fn serve<F>(script: F) -> String
where
    F: Fn(&ParsedHttpReq, &Value) -> Option<Reply> + Send + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let Some(request) = read_http_request(&mut socket).await else {
                continue;
            };
            let call = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            let sent = script(&request, &call).unwrap_or_else(|| healthy(&call));
            write_http_response(
                &mut socket,
                sent.status,
                &sent.headers,
                sent.body.as_bytes(),
            )
            .await;
        }
    });
    url
}

/// [`serve`], where only `method` gets `script`'s answer.
async fn serve_method<F>(method: &'static str, script: F) -> String
where
    F: Fn(&Value) -> Reply + Send + 'static,
{
    serve(move |_, call| (call["method"] == method).then(|| script(call))).await
}

fn remote(url: &str) -> McpServerConfig {
    McpServerConfig {
        url: Some(url.to_owned()),
        timeout_secs: Some(2),
        ..McpServerConfig::default()
    }
}

fn manager<const N: usize>(servers: [(&str, McpServerConfig); N]) -> McpManager {
    let mcp_servers = servers
        .into_iter()
        .map(|(name, config)| (name.to_owned(), config))
        .collect();
    McpManager::new(
        std::env::temp_dir(),
        McpConfig {
            mcp_servers,
            ..Default::default()
        },
    )
}

async fn connect(config: &McpServerConfig) -> anyhow::Result<McpClient> {
    McpClient::connect(
        "docs",
        config,
        &std::env::temp_dir(),
        &SandboxPolicy::default(),
    )
    .await
}

async fn connect_error(config: &McpServerConfig) -> String {
    let error = connect(config).await.err().expect("must not connect");
    format!("{error:#}")
}

/// What `tools/call` fails with when the server answers it with `script`.
async fn call_error<F>(script: F) -> String
where
    F: Fn(&Value) -> Reply + Send + 'static,
{
    let url = serve_method("tools/call", script).await;
    let mut client = connect(&remote(&url)).await.unwrap();
    let error = client.call_tool("find", Value::Null).await.unwrap_err();
    format!("{error:#}")
}

#[tokio::test]
async fn everything_the_servers_offer_is_listed_and_a_broken_one_hides_nothing() {
    let docs = serve(|_, _| None).await;
    let broken = serve(|_, _| Some(reply("500 Internal Server Error", "down"))).await;
    let off = McpServerConfig {
        enabled: false,
        ..remote("http://127.0.0.1:9/")
    };
    let manager = manager([
        ("broken", remote(&broken)),
        ("docs", remote(&docs)),
        ("off", off),
    ]);
    let only_broken = |errors: &[(String, String)]| {
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].0, "broken");
        assert!(errors[0].1.contains("HTTP 500"), "{errors:?}");
    };

    let (tools, errors) = manager.discover_all_tools().await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["add", "find"]);
    only_broken(&errors);

    let (resources, errors) = manager.discover_all_resources().await;
    let uris: Vec<_> = resources.iter().map(|r| r.uri.as_str()).collect();
    assert_eq!(uris, ["doc://a", "doc://b"]);
    assert_eq!(resources[1].name, "doc://b", "an unnamed one shows its URI");
    assert_eq!(resources[1].mime_type.as_deref(), Some("text/plain"));
    only_broken(&errors);

    let (prompts, errors) = manager.discover_all_prompts().await;
    let names: Vec<_> = prompts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["ask", "review"]);
    assert_eq!(prompts[1].arguments.len(), 1);
    assert!(prompts[1].arguments[0].required);
    only_broken(&errors);

    let read = manager.read_resource("docs", "doc://a").await.unwrap();
    assert_eq!(read[0].text.as_deref(), Some("body"));
    assert_eq!(
        (read[1].uri.as_str(), read[1].blob_bytes),
        ("doc://a", Some(4))
    );

    let arguments = BTreeMap::from([("file".to_owned(), "a.rs".to_owned())]);
    let prompt = manager
        .get_prompt("docs", "review", arguments)
        .await
        .unwrap();
    let messages: Vec<_> = prompt
        .messages
        .iter()
        .map(|m| (m.role.as_str(), m.content.as_str()))
        .collect();
    assert_eq!(
        messages,
        [
            ("assistant", "plain"),
            ("user", r#"{"file":"a.rs"}"#),
            ("user", "a\nb"),
            ("user", ""),
        ]
    );

    let statuses = manager.server_statuses().await;
    assert!(
        statuses[0]
            .last_error
            .as_deref()
            .unwrap()
            .contains("HTTP 500")
    );
    assert!(statuses[1].connected && statuses[1].last_error.is_none());
    assert_eq!(statuses[1].tool_count, 2);
    manager.shutdown_server("docs").await;
    manager.shutdown_server("never-started").await;
    assert!(!manager.server_statuses().await[1].connected);

    for (server, says) in [("off", "is disabled"), ("nobody", "Unknown MCP server")] {
        let error = manager.list_tools(server).await.unwrap_err();
        assert!(error.to_string().contains(says), "{error}");
    }
}

#[tokio::test]
async fn an_answer_that_is_not_a_result_is_an_error_that_says_why() {
    let own_error =
        |call: &Value| json!({"id": call["id"], "error": {"code": -7, "message": "no"}});
    for (script, says) in [
        (
            Box::new(move |call: &Value| reply("400 Bad Request", own_error(call).to_string()))
                as Box<dyn Fn(&Value) -> Reply + Send>,
            "(code -7): no",
        ),
        (
            Box::new(move |call: &Value| reply("200 OK", own_error(call).to_string())),
            "(code -7): no",
        ),
        (
            Box::new(|_| reply("200 OK", r#"{"error": {}}"#)),
            "(code -32000): unknown MCP error",
        ),
        (
            Box::new(|_| reply("503 Service Unavailable", "try later")),
            "HTTP 503 on 'tools/call': try later",
        ),
        (
            Box::new(|_| {
                reply(
                    "403 Forbidden",
                    "key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789 refused",
                )
            }),
            "refused",
        ),
        (
            Box::new(|_| reply("200 OK", "<html>")),
            "returned invalid JSON",
        ),
        (Box::new(|_| events(": hello\n\n")), "ended before replying"),
        (
            Box::new(|_| events("data: {oops\n\n")),
            "emitted invalid JSON-RPC event",
        ),
        (
            Box::new(|_| events("data: {\"method\":\"notifications/progress\"}\n\n".repeat(300))),
            "exceeded 256 SSE events",
        ),
    ] {
        let error = call_error(script).await;
        assert!(error.contains(says), "{says}: {error}");
        assert!(!error.contains("abcdefghijklmnop"), "{error}");
    }
}

#[tokio::test]
async fn a_streamed_answer_counts_even_without_a_final_blank_line() {
    let url = serve_method("tools/call", |call| {
        let ping = json!({"jsonrpc": "2.0", "id": "s1", "method": "ping"});
        let result = json!({"content": [{"type": "text", "text": "late"}]});
        let done = json!({"jsonrpc": "2.0", "id": call["id"], "result": result});
        events(format!(
            ": keepalive\n\nid: 1\ndata: {ping}\n\ndata: {done}"
        ))
    })
    .await;
    let mut client = connect(&remote(&url)).await.unwrap();
    assert_eq!(client.pid(), None);
    let output = client.call_tool("find", json!({"q": 1})).await.unwrap();
    assert_eq!(output.text, "late");
    client.shutdown().await;
}

#[tokio::test]
async fn a_list_without_its_items_is_an_error() {
    let url = serve(|_, call| {
        let method = call["method"].as_str().unwrap_or("");
        (method.contains('/') && !method.starts_with("notifications"))
            .then(|| answer(call, &json!({})))
    })
    .await;
    let mut client = connect(&remote(&url)).await.unwrap();
    let missing = [
        client.list_tools().await.err(),
        client.list_resources().await.err(),
        client.read_resource("doc://a").await.err(),
        client.list_prompts().await.err(),
        client.get_prompt("ask", BTreeMap::new()).await.err(),
    ];
    for error in missing {
        let error = error.expect("no items is not an empty list");
        assert!(error.to_string().contains("missing '"), "{error}");
    }
    assert!(client.read_resource(" ").await.is_err());
    assert!(client.get_prompt(" ", BTreeMap::new()).await.is_err());
}

#[tokio::test]
async fn a_tool_result_becomes_text_whatever_it_holds() {
    for (result, text) in [
        (
            json!({"content": [{"type": "image", "mimeType": "image/png", "data": "aGk="}]}),
            "[image: image/png, 4 base64 chars]",
        ),
        (
            json!({"content": [{"type": "audio"}]}),
            "[audio: application/octet-stream, 0 base64 chars]",
        ),
        (
            json!({"content": [
                {"type": "resource", "resource": {"uri": "doc://a", "text": "x"}},
                {"type": "resource", "resource": {"text": "y"}},
                {"type": "resource", "resource": {"uri": "doc://b"}},
            ]}),
            "[resource: doc://a]\nx\ny\n[resource: doc://b]",
        ),
        (json!({"content": [{"type": "new"}]}), r#"{"type":"new"}"#),
        (
            json!({"content": [], "structuredContent": {"ok": true}}),
            "{\n  \"ok\": true\n}",
        ),
        (json!({"ok": true}), r#"{"ok":true}"#),
        (Value::Null, ""),
    ] {
        let sent = result.clone();
        let url = serve_method("tools/call", move |call| answer(call, &sent)).await;
        let mut client = connect(&remote(&url)).await.unwrap();
        let output = client.call_tool("find", json!({})).await.unwrap();
        assert_eq!(output.text, text, "{result}");
        assert!(!output.is_error);
    }
}

#[tokio::test]
async fn a_long_result_is_kept_in_the_workspace_and_a_failed_one_is_an_error() {
    let url = serve_method("tools/call", |call| {
        let failed = call["params"]["name"] == "fail";
        let text = if failed {
            "nope".into()
        } else {
            "line\n".repeat(40_000)
        };
        answer(
            call,
            &json!({"content": [{"type": "text", "text": text}], "isError": failed}),
        )
    })
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let config = McpConfig {
        mcp_servers: BTreeMap::from([("docs".to_owned(), remote(&url))]),
        ..Default::default()
    };
    let manager = McpManager::new(workspace.path().to_path_buf(), config);
    let output = manager.call_tool("docs", "dump", json!({})).await.unwrap();
    assert!(output.text.len() < 40_000, "{}", output.text.len());
    let kept = workspace.path().join(output.spilled_path.unwrap());
    assert!(std::fs::read_to_string(kept).unwrap().len() >= 200_000);

    let error = manager.call_namespaced_tool("mcp__docs__fail", json!({}));
    let error = error.await.unwrap_err().to_string();
    assert!(error.contains("returned an error: nope"), "{error}");
    for (name, arguments, says) in [
        ("docs__fail", json!({}), "Invalid MCP tool name"),
        ("mcp__docs__ ", json!({}), "name cannot be empty"),
        ("mcp__docs__find", json!([1]), "got array"),
        ("mcp__docs__find", json!("x"), "got string"),
        ("mcp__docs__find", json!(1), "got number"),
        ("mcp__docs__find", json!(true), "got boolean"),
    ] {
        let error = manager.call_namespaced_tool(name, arguments).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains(says), "{name}: {error}");
    }
}

#[tokio::test]
async fn a_read_after_the_session_ended_opens_a_new_one() {
    let sessions = Arc::new(Mutex::new(0));
    let opened = Arc::clone(&sessions);
    let url = serve(move |request, call| {
        let mut sessions = sessions.lock().unwrap();
        if call["method"] == "initialize" {
            *sessions += 1;
            let mut started = healthy(call);
            let id = if *sessions == 1 { "one" } else { "two" };
            started.headers.push(("Mcp-Session-Id", id));
            return Some(started);
        }
        // The first session answers one listing, then it is gone.
        let ended =
            call["method"] == "resources/list" && request.headers["mcp-session-id"] == "one";
        ended.then(|| reply("404 Not Found", ""))
    })
    .await;
    let manager = manager([("docs", remote(&url))]);
    assert_eq!(manager.list_tools("docs").await.unwrap().len(), 2);
    assert_eq!(manager.list_resources("docs").await.unwrap().len(), 2);
    assert_eq!(manager.list_prompts("docs").await.unwrap().len(), 2);
    assert_eq!(*opened.lock().unwrap(), 2);
    manager.shutdown_all().await;
}

fn with_header(url: &str, name: &str, value: Secret) -> McpServerConfig {
    McpServerConfig {
        headers: BTreeMap::from([(name.to_owned(), value)]),
        ..remote(url)
    }
}

fn token(value: &str) -> McpOAuthConfig {
    McpOAuthConfig {
        access_token: Some(Secret::Literal(value.into())),
        ..McpOAuthConfig::default()
    }
}

fn with_oauth(url: &str, oauth: McpOAuthConfig) -> McpServerConfig {
    McpServerConfig {
        oauth: Some(oauth),
        ..remote(url)
    }
}

#[tokio::test]
async fn a_connection_that_cannot_be_made_says_what_is_wrong() {
    let url = serve(|_, _| None).await;
    let unset = Secret::Environment {
        env: "BUILDER_TEST_NO_SUCH_VARIABLE".into(),
    };
    let refused = serve_method("notifications/initialized", |_| {
        reply("500 Internal Server Error", "not now")
    })
    .await;
    for (config, says) in [
        (
            with_header(&url, "bad name", Secret::Literal("x".into())),
            "invalid header name 'bad name'",
        ),
        (
            with_header(&url, "x-key", unset),
            "failed to resolve header 'x-key'",
        ),
        (
            with_header(&url, "x-key", Secret::Literal("hidden\nvalue".into())),
            "'x-key' contains invalid HTTP header bytes",
        ),
        (
            with_oauth(&url, token("hidden\nvalue")),
            "bearer token contains invalid HTTP header bytes",
        ),
        (with_oauth(&url, token(" ")), "resolved to an empty string"),
        (
            with_oauth(&url, McpOAuthConfig::default()),
            "neither an access_token nor a refreshable grant",
        ),
        (
            remote(&refused),
            "notification failed with HTTP 500: not now",
        ),
        (remote("http://127.0.0.1:1/"), "HTTP request failed"),
        (
            McpServerConfig {
                transport: Some(McpTransportKind::StreamableHttp),
                ..McpServerConfig::default()
            },
            "missing 'url'",
        ),
        (
            McpServerConfig {
                transport: Some(McpTransportKind::Sse),
                ..McpServerConfig::default()
            },
            "missing 'url'",
        ),
    ] {
        let error = connect_error(&config).await;
        assert!(error.contains(says), "{says}: {error}");
        assert!(!error.contains("hidden"), "{error}");
    }
}

/// An OAuth setup that gets its tokens from `url`.
fn exchange(url: &str) -> McpOAuthConfig {
    McpOAuthConfig {
        token_url: Some(format!("{url}/token")),
        client_id: Some(Secret::Literal("me".into())),
        client_secret: Some(Secret::Literal("mine".into())),
        scopes: vec!["read".into(), "write".into()],
        ..McpOAuthConfig::default()
    }
}

/// A server whose token endpoint gives `t1`, then `t2`, and which takes only
/// `accepted`. The forms the token endpoint got are kept.
async fn serve_tokens(accepted: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let forms = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&forms);
    let url = serve(move |request, _| {
        if request.path == "/token" {
            let mut forms = seen.lock().unwrap();
            forms.push(String::from_utf8_lossy(&request.body).into_owned());
            let body = json!({
                "access_token": format!("t{}", forms.len()),
                "expires_in": 3600,
                "refresh_token": "next",
            });
            return Some(reply("200 OK", body.to_string()));
        }
        let authorized = request.headers.get("authorization");
        (authorized.map(String::as_str) != Some(accepted))
            .then(|| reply("401 Unauthorized", "who are you"))
    })
    .await;
    (url, forms)
}

#[tokio::test]
async fn a_refused_token_is_exchanged_once_and_kept() {
    let (url, forms) = serve_tokens("Bearer t2").await;
    let mut client = connect(&with_oauth(&url, exchange(&url))).await.unwrap();
    assert_eq!(client.list_tools().await.unwrap().tools.len(), 2);
    let forms = forms.lock().unwrap().clone();
    assert_eq!(forms.len(), 2, "{forms:?}");
    assert!(
        forms[0].contains("grant_type=client_credentials"),
        "{forms:?}"
    );
    assert!(forms[0].contains("scope=read+write"), "{forms:?}");
    assert!(forms[1].contains("grant_type=refresh_token"), "{forms:?}");
    assert!(forms[1].contains("refresh_token=next"), "{forms:?}");

    // A token that is never taken ends in an error, not in a loop.
    let (url, forms) = serve_tokens("Bearer never").await;
    let error = connect_error(&with_oauth(&url, exchange(&url))).await;
    assert!(error.contains("HTTP 401"), "{error}");
    assert!(forms.lock().unwrap().len() <= 4);

    // One that cannot be exchanged is sent as it is.
    let (url, forms) = serve_tokens("Bearer fixed").await;
    connect(&with_oauth(&url, token(" fixed "))).await.unwrap();
    assert!(forms.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_token_endpoint_that_gives_no_token_is_an_error_without_the_secret() {
    for (status, body, says) in [
        (
            "400 Bad Request",
            "bad key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789",
            "returned HTTP 400",
        ),
        ("200 OK", "<html>", "invalid OAuth token JSON"),
        ("200 OK", r#"{"access_token":" "}"#, "empty access_token"),
    ] {
        let url =
            serve(move |request, _| (request.path == "/token").then(|| reply(status, body))).await;
        let error = connect_error(&with_oauth(&url, exchange(&url))).await;
        assert!(error.contains(says), "{says}: {error}");
        assert!(!error.contains("abcdefghijklmnop"), "{error}");
    }
    let nowhere = with_oauth("http://127.0.0.1:1", exchange("http://127.0.0.1:1"));
    let error = connect_error(&nowhere).await;
    assert!(error.contains("OAuth token request failed"), "{error}");
}

/// A server of the older transport: `GET` gets `opening` and then every
/// answer `script` has for a posted call. The stream ends when `script` has
/// nothing to say to a call that has an id. Only `Bearer t2` is let in when
/// `locked`.
async fn serve_sse<F>(opening: &'static str, locked: bool, script: F) -> String
where
    F: Fn(&Value) -> Option<String> + Send + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut stream: Option<mpsc::UnboundedSender<String>> = None;
        let mut tokens = 0;
        while let Ok((mut socket, _)) = listener.accept().await {
            let Some(request) = read_http_request(&mut socket).await else {
                continue;
            };
            if request.path == "/token" {
                tokens += 1;
                let body = json!({"access_token": format!("t{tokens}")}).to_string();
                write_http_response(&mut socket, "200 OK", &[], body.as_bytes()).await;
            } else if locked && request.headers["authorization"] != "Bearer t2" {
                write_http_response(&mut socket, "401 Unauthorized", &[], b"who").await;
            } else if request.method == "GET" {
                let (tx, mut rx) = mpsc::unbounded_channel::<String>();
                stream = Some(tx);
                tokio::spawn(async move {
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
                    let _ = socket
                        .write_all(format!("{head}{opening}").as_bytes())
                        .await;
                    while let Some(event) = rx.recv().await {
                        let _ = socket.write_all(event.as_bytes()).await;
                    }
                });
            } else {
                let call: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                match script(&call) {
                    Some(refused) if refused.starts_with("HTTP ") => {
                        let status = refused.trim_start_matches("HTTP ").to_owned();
                        write_http_response(&mut socket, &status, &[], b"cannot").await;
                        continue;
                    }
                    Some(event) => {
                        if let Some(stream) = &stream {
                            let _ = stream.send(event);
                        }
                    }
                    None if call["id"].is_null() || call["method"].is_null() => {}
                    None => stream = None,
                }
                write_http_response(&mut socket, "202 Accepted", &[], b"").await;
            }
        }
    });
    url
}

const ENDPOINT: &str = "event: endpoint\ndata: /messages\n\n";

fn sse(url: &str) -> McpServerConfig {
    McpServerConfig {
        transport: Some(McpTransportKind::Sse),
        ..remote(url)
    }
}

/// The event that answers `call` as a [`healthy`] server does.
fn healthy_event(call: &Value) -> Option<String> {
    let sent = healthy(call).body;
    (!sent.is_empty()).then(|| format!("data: {sent}\n\n"))
}

#[tokio::test]
async fn the_older_transport_reports_a_stream_that_cannot_be_used() {
    for (opening, says) in [
        (
            "event: endpoint\ndata: https://evil.example/x\n\n",
            "origin must match",
        ),
        (
            "event: endpoint\ndata: ftp://127.0.0.1/x\n\n",
            "must use http",
        ),
        ("event: endpoint\ndata: http://[\n\n", "not a valid URL"),
    ] {
        let url = serve_sse(opening, false, healthy_event).await;
        let error = connect_error(&sse(&url)).await;
        assert!(error.contains(says), "{says}: {error}");
    }
    let closed = serve(|_, _| Some(events(": bye\n\n"))).await;
    let error = connect_error(&sse(&closed)).await;
    assert!(error.contains("closed before sending endpoint"), "{error}");
    let not_text = serve(|_, _| Some(reply("404 Not Found", "nothing here"))).await;
    let error = connect_error(&sse(&not_text)).await;
    assert!(error.contains("returned HTTP 404: nothing here"), "{error}");
    let error = connect_error(&sse("http://127.0.0.1:1/")).await;
    assert!(error.contains("connect failed"), "{error}");
    let error = connect_error(&sse("nonsense")).await;
    assert!(error.contains("invalid SSE url"), "{error}");
}

#[tokio::test]
async fn the_older_transport_answers_the_server_and_reports_failures() {
    let url = serve_sse(ENDPOINT, false, |call| {
        match call["params"]["name"].as_str() {
            // The server asks something itself first, and says something unasked.
            Some("ask") => {
                let roots = json!({"jsonrpc": "2.0", "id": "r1", "method": "roots/list"});
                let log = json!({"jsonrpc": "2.0", "method": "notifications/message"});
                let done = healthy(call).body;
                Some(format!("data: {log}\n\ndata: {roots}\n\ndata: {done}\n\n"))
            }
            Some("refuse") => Some("HTTP 500 Internal Server Error".into()),
            Some("garble") => Some("data: {oops\n\n".into()),
            Some("hang up") => None,
            _ => healthy_event(call),
        }
    })
    .await;
    let mut client = connect(&sse(&url)).await.unwrap();
    assert_eq!((client.pid(), client.session_id()), (None, None));
    let output = client.call_tool("ask", json!({})).await.unwrap();
    assert_eq!(output.text, "called");
    for (tool, says) in [
        ("refuse", "POST returned HTTP 500: cannot"),
        ("garble", "emitted invalid JSON"),
        ("hang up", "closed before replying to 'tools/call'"),
    ] {
        let error = client.call_tool(tool, json!({})).await.unwrap_err();
        assert!(error.to_string().contains(says), "{tool}: {error:#}");
    }
    client.shutdown().await;
}

#[tokio::test]
async fn the_older_transport_exchanges_a_refused_token_once() {
    let url = serve_sse(ENDPOINT, true, healthy_event).await;
    let config = McpServerConfig {
        oauth: Some(exchange(&url)),
        ..sse(&url)
    };
    let mut client = connect(&config).await.unwrap();
    assert_eq!(client.list_tools().await.unwrap().tools.len(), 2);
}

#[test]
fn a_changed_server_entry_is_seen_as_changed() {
    let full = || McpServerConfig {
        headers: BTreeMap::from([("x-key".to_owned(), Secret::Literal("a".into()))]),
        oauth: Some(exchange("https://a.example")),
        ..remote("https://a.example")
    };
    assert!(full() == full());
    let from_env = || Secret::Environment { env: "KEY".into() };
    let oauth = |change: fn(&mut McpOAuthConfig)| {
        let mut config = full();
        change(config.oauth.as_mut().unwrap());
        config
    };
    for changed in [
        with_header("https://a.example", "x-key", Secret::Literal("a".into())),
        McpServerConfig {
            headers: BTreeMap::from([("x-key".to_owned(), from_env())]),
            ..full()
        },
        McpServerConfig {
            headers: BTreeMap::from([("x-other".to_owned(), Secret::Literal("a".into()))]),
            ..full()
        },
        McpServerConfig {
            enabled: false,
            ..full()
        },
        oauth(|o| o.client_secret = None),
        oauth(|o| o.client_id = Some(Secret::Literal("you".into()))),
        oauth(|o| o.scopes.clear()),
    ] {
        assert!(full() != changed, "{changed:?}");
    }
    let named = with_header("https://a.example", "x-key", from_env());
    assert!(named == named.clone());
}

#[test]
fn a_server_entry_that_cannot_work_is_refused_when_it_is_read() {
    let headers: BTreeMap<_, _> = (0..100).map(|i| (format!("x-{i}"), "v")).collect();
    for (entry, says) in [
        (json!({"command": " "}), "command must be non-empty"),
        (
            json!({"command": "a", "args": vec!["x"; 65]}),
            "arguments exceed bounds",
        ),
        (
            json!({"command": "a", "url": "https://a.example", "transport": "stdio"}),
            "cannot set both stdio transport and 'url'",
        ),
        (
            json!({"command": "a", "url": "https://a.example"}),
            "cannot specify both 'url' and 'command'",
        ),
        (json!({"transport": "sse"}), "requires a 'url' for sse"),
        (
            json!({"url": "ftp://a.example"}),
            "must use http:// or https://",
        ),
        (json!({"url": "nonsense"}), "is not a valid URL"),
        (
            json!({"url": "https://a.example", "headers": headers}),
            "custom headers",
        ),
        (
            json!({"url": "https://a.example", "headers": {"bad name": "x"}}),
            "invalid HTTP header name",
        ),
        (
            json!({"url": "https://a.example", "oauth": {"access_token": "t", "token_url": "x"}}),
            "oauth.token_url is not a valid URL",
        ),
        (
            json!({"url": "https://a.example", "oauth": {"client_id": "me"}}),
            "must provide access_token",
        ),
    ] {
        let document = json!({"mcpServers": {"docs": entry}}).to_string();
        let error = McpConfig::from_json(&document).unwrap_err();
        assert!(format!("{error:#}").contains(says), "{says}: {error:#}");
    }
    for name in ["", "a__b", "a b"] {
        let document = json!({"mcpServers": {name: {"command": "a"}}}).to_string();
        let error = McpConfig::from_json(&document).unwrap_err();
        assert!(error.to_string().contains("MCP server name"), "{error}");
    }
}

#[test]
fn the_users_own_file_is_read_unless_it_is_not_a_plain_file() {
    let directory = tempfile::tempdir().unwrap();
    let load = || McpConfig::load(Some(directory.path()), &Gated::Absent);
    let file = directory.path().join("mcp.json");
    assert!(load().unwrap().is_empty());
    std::fs::write(&file, r#"{"mcpServers":{"docs":{"command":"docs"}}}"#).unwrap();
    assert_eq!(load().unwrap().enabled_servers().count(), 1);
    std::fs::write(&file, "{").unwrap();
    let error = format!("{:#}", load().unwrap_err());
    assert!(error.contains("Failed to parse MCP config"), "{error}");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let error = format!("{:#}", load().unwrap_err());
    assert!(error.contains("not a regular file"), "{error}");
}

#[cfg(unix)]
#[test]
fn a_linked_configuration_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("mcp.json"), "{}").unwrap();
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let error = McpConfig::load(Some(&link), &Gated::Absent).unwrap_err();
    assert!(
        error.to_string().contains("directory cannot be a symlink"),
        "{error}"
    );
    let other = directory.path().join("other");
    std::fs::create_dir(&other).unwrap();
    std::os::unix::fs::symlink(real.join("mcp.json"), other.join("mcp.json")).unwrap();
    let error = McpConfig::load(Some(&other), &Gated::Absent).unwrap_err();
    assert!(
        format!("{error:#}").contains("file cannot be a symlink"),
        "{error:#}"
    );
}
