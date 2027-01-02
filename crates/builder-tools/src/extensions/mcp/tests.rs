use super::{
    MCP_FALLBACK_PROTOCOL_VERSION, MCP_PROTOCOL_VERSION, McpClient, McpConfig, McpManager,
    McpOAuthConfig, McpServerConfig, McpTransportKind,
    config::url_without_secrets,
    http_transport::SseParser,
    schema::{McpToolSpec, check_tool_spec, is_valid_function_name, resolve_listing},
};
use crate::security::sandbox::{SandboxMode, SandboxPolicy};
use builder_config::{Gate, Secret, TrustedWorkspace, trust::MCP_FILE};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, mpsc},
};

fn spec(name: &str, padding: usize) -> McpToolSpec {
    McpToolSpec {
        server: "s".into(),
        name: name.into(),
        description: String::new(),
        input_schema: json!({"type": "object", "properties": {}, "pad": "x".repeat(padding)}),
    }
}

#[test]
fn same_named_tools_resolve_the_same_way_whatever_order_the_server_lists_them() {
    let mut small = spec("dup", 1);
    small.description = "small".into();
    let mut large = spec("dup", 100);
    large.description = "large".into();
    let other = spec("other", 0);

    let resolve = |listing: Vec<McpToolSpec>| {
        let mut specs = listing;
        let mut warnings = Vec::new();
        resolve_listing(&mut specs, &mut warnings);
        (specs, warnings)
    };
    let (forward, forward_warnings) = resolve(vec![small.clone(), large.clone(), other.clone()]);
    let (reversed, reversed_warnings) = resolve(vec![other, large, small.clone()]);

    assert_eq!(forward, reversed);
    assert_eq!(forward.len(), 2);
    assert_eq!(forward[0], small, "the smaller schema sorts first and wins");
    assert_eq!(forward_warnings, reversed_warnings);
    assert_eq!(forward_warnings.len(), 1, "{forward_warnings:?}");
    assert!(forward_warnings[0].contains("duplicate tool name"));
}

#[test]
fn server_schema_budget_skips_a_tool_that_does_not_fit_and_admits_smaller_later_ones() {
    let mut specs: Vec<McpToolSpec> = (0..10)
        .rev()
        .map(|i| spec(&format!("tool{i}"), 15 * 1024))
        .collect();
    specs.push(spec("zz", 0));
    assert!(specs.iter().all(|s| check_tool_spec(s).is_ok()));
    let mut warnings = Vec::new();
    resolve_listing(&mut specs, &mut warnings);
    let kept: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        kept,
        [
            "tool0", "tool1", "tool2", "tool3", "tool4", "tool5", "tool6", "tool7", "zz"
        ]
    );
    assert_eq!(warnings.len(), 2, "{warnings:?}");
}

#[test]
fn function_names_are_checked_after_namespacing() {
    assert!(is_valid_function_name("mcp__srv__tool-1"));
    assert!(!is_valid_function_name("mcp__srv__bad.tool"));
    assert!(check_tool_spec(&spec(&"t".repeat(60), 0)).is_err());
    assert!(check_tool_spec(&spec(&"t".repeat(50), 0)).is_ok());
}

#[test]
fn sse_parser_handles_multiline_data_and_crlf() {
    let mut parser = SseParser::default();
    let events = parser
        .push_bytes(b": keepalive\r\nevent: endpoint\r\ndata: /messages?sid=1\r\n\r\ndata: line1\ndata: line2\n\n")
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event.as_deref(), Some("endpoint"));
    assert_eq!(events[0].data, "/messages?sid=1");
    assert_eq!(events[1].event, None);
    assert_eq!(events[1].data, "line1\nline2");
}

#[test]
fn sse_parser_handles_multibyte_utf8_split_byte_by_byte() {
    let payload = "event: message\ndata: hello — 世界 🚀\n\n";
    let mut parser = SseParser::default();
    let mut collected = Vec::new();
    for byte in payload.as_bytes() {
        collected.extend(parser.push_bytes(std::slice::from_ref(byte)).unwrap());
    }
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0].event.as_deref(), Some("message"));
    assert_eq!(collected[0].data, "hello — 世界 🚀");
}

#[tokio::test]
async fn oauth_token_endpoint_rejects_oversized_response_while_streaming() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let _ = read_http_request(&mut sock).await;
            let huge = vec![b'x'; 80 * 1024];
            write_http_response(
                &mut sock,
                "200 OK",
                &[("Content-Type", "application/json")],
                &huge,
            )
            .await;
        }
    });

    let ws = tempfile::tempdir().unwrap();
    let cfg = McpServerConfig {
        url: Some(format!("http://{addr}/mcp")),
        transport: Some(McpTransportKind::StreamableHttp),
        oauth: Some(McpOAuthConfig {
            token_url: Some(format!("http://{addr}/oauth/token")),
            client_id: Some(Secret::Literal("id".into())),
            client_secret: Some(Secret::Literal("sec".into())),
            ..Default::default()
        }),
        timeout_secs: Some(5),
        enabled: true,
        ..Default::default()
    };
    let err = McpClient::connect("oversized", &cfg, ws.path(), &SandboxPolicy::default())
        .await
        .err()
        .expect("oversized OAuth response must be rejected");
    assert!(
        format!("{err:#}").contains("exceeded"),
        "expected size-limit error, got: {err:#}"
    );
    server_task.abort();
}

#[test]
fn remote_mcp_config_validates_transports_headers_and_redacts_secrets() {
    let raw = r#"{
        "mcpServers": {
            "remote": {
                "url": "https://mcp.example.com/v1",
                "transport": "streamable-http",
                "headers": {
                    "X-Api-Key": "env:PATH",
                    "X-Custom": "Bearer ${PATH}"
                },
                "oauth": {
                    "token_url": "https://auth.example.com/oauth/token",
                    "client_id": "my-client",
                    "client_secret": "super-secret-value-12345",
                    "scopes": ["read", "tools"]
                }
            }
        }
    }"#;
    let cfg = McpConfig::from_json(raw).unwrap();
    let server = &cfg.mcp_servers["remote"];
    assert_eq!(
        server.effective_transport(),
        McpTransportKind::StreamableHttp
    );
    assert!(server.is_remote());
    // Debug must never expose any secret value.
    let debug = format!("{server:?}");
    assert!(!debug.contains("super-secret-value-12345"), "{debug}");
    assert!(debug.contains("[REDACTED]"), "{debug}");

    // Invalid configs are rejected cleanly.
    for bad in [
        r#"{"mcpServers":{"x":{"url":"ftp://example.com"}}}"#,
        r#"{"mcpServers":{"x":{"url":"https://example.com","command":"echo"}}}"#,
        r#"{"mcpServers":{"x":{"transport":"sse"}}}"#,
        r#"{"mcpServers":{"x":{"url":"https://example.com","headers":{"Bad Header":"v"}}}}"#,
        r#"{"mcpServers":{"x":{"url":"https://example.com","oauth":{}}}}"#,
    ] {
        assert!(McpConfig::from_json(bad).is_err(), "{bad} should fail");
    }
}

/// Minimal HTTP request parsed from a raw TCP socket for deterministic mock servers.
pub(super) struct ParsedHttpReq {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) body: Vec<u8>,
}

pub(super) async fn read_http_request(stream: &mut TcpStream) -> Option<ParsedHttpReq> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_str.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);
    Some(ParsedHttpReq {
        method,
        path,
        headers,
        body,
    })
}

pub(super) async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut resp = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    resp.push_str("\r\n");
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.write_all(body).await;
}

#[tokio::test]
async fn streamable_http_handles_session_id_sse_responses_resources_prompts_roots_and_oauth_refresh()
 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    let token_hits = Arc::new(AtomicUsize::new(0));
    let seen_session_ids: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_roots_reply: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let saw_delete = Arc::new(AtomicUsize::new(0));

    let token_hits_srv = Arc::clone(&token_hits);
    let session_ids_srv = Arc::clone(&seen_session_ids);
    let roots_srv = Arc::clone(&seen_roots_reply);
    let delete_srv = Arc::clone(&saw_delete);

    let server_task = tokio::spawn(async move {
        let mut rejected_once = false;
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_http_request(&mut sock).await else {
                continue;
            };
            if req.path == "/oauth/token" {
                let count = token_hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let tok = format!("tok-v{count}");
                let body = serde_json::to_vec(&json!({
                    "access_token": tok,
                    "expires_in": 3600,
                    "refresh_token": format!("refresh-v{count}")
                }))
                .unwrap();
                write_http_response(
                    &mut sock,
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    &body,
                )
                .await;
                continue;
            }

            if req.method == "DELETE" && req.path == "/mcp" {
                delete_srv.fetch_add(1, Ordering::SeqCst);
                write_http_response(&mut sock, "204 No Content", &[], b"").await;
                continue;
            }

            // Verify custom Secret-expanded header is present.
            if req.headers.get("x-custom-tag").map(String::as_str) != Some("builder-header-ok") {
                write_http_response(&mut sock, "403 Forbidden", &[], b"missing header").await;
                continue;
            }

            // Force a 401 on the first tools/list call to verify OAuth refresh + single retry!
            let msg: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let id = msg.get("id").cloned();

            if method == "tools/list" && !rejected_once {
                rejected_once = true;
                write_http_response(&mut sock, "401 Unauthorized", &[], b"expired token").await;
                continue;
            }

            // Verify Bearer token is valid after refresh.
            let expected_tok = format!("Bearer tok-v{}", token_hits_srv.load(Ordering::SeqCst));
            if req.headers.get("authorization").map(String::as_str) != Some(expected_tok.as_str()) {
                write_http_response(&mut sock, "401 Unauthorized", &[], b"bad auth").await;
                continue;
            }

            // Capture server-initiated roots/list reply posted back by the client.
            if method.is_empty() && id == Some(json!("srv-roots-1")) {
                *roots_srv.lock().await = Some(msg);
                write_http_response(&mut sock, "202 Accepted", &[], b"").await;
                continue;
            }

            session_ids_srv
                .lock()
                .await
                .push(req.headers.get("mcp-session-id").cloned());

            match method {
                "initialize" => {
                    assert_eq!(
                        msg.pointer("/params/protocolVersion")
                            .and_then(Value::as_str),
                        Some(MCP_PROTOCOL_VERSION)
                    );
                    assert!(msg.pointer("/params/capabilities/roots").is_some());
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": MCP_PROTOCOL_VERSION,
                            "capabilities": {
                                "tools": {},
                                "resources": {},
                                "prompts": {}
                            },
                            "serverInfo": {"name": "streamable-mock", "version": "2.0"}
                        }
                    }))
                    .unwrap();
                    write_http_response(
                        &mut sock,
                        "200 OK",
                        &[
                            ("Content-Type", "application/json"),
                            ("Mcp-Session-Id", "sess-abc-123"),
                        ],
                        &body,
                    )
                    .await;
                }
                "notifications/initialized" => {
                    write_http_response(&mut sock, "202 Accepted", &[], b"").await;
                }
                "tools/list" => {
                    // Return Streamable HTTP SSE stream with an interleaved `roots/list`
                    // server-initiated request followed by the matching tools/list response!
                    let roots_req = json!({
                        "jsonrpc": "2.0",
                        "id": "srv-roots-1",
                        "method": "roots/list",
                        "params": {}
                    });
                    let tools_resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "echo",
                                "description": "Echo input",
                                "inputSchema": {"type": "object", "properties": {}}
                            }]
                        }
                    });
                    let sse = format!(
                        "event: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
                        roots_req, tools_resp
                    );
                    write_http_response(
                        &mut sock,
                        "200 OK",
                        &[
                            ("Content-Type", "text/event-stream"),
                            ("Mcp-Session-Id", "sess-abc-123"),
                        ],
                        sse.as_bytes(),
                    )
                    .await;
                }
                "resources/list" => {
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "resources": [{
                                "uri": "docs://readme",
                                "name": "README",
                                "description": "Project docs",
                                "mimeType": "text/markdown"
                            }]
                        }
                    }))
                    .unwrap();
                    write_http_response(
                        &mut sock,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        &body,
                    )
                    .await;
                }
                "resources/read" => {
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "contents": [{
                                "uri": "docs://readme",
                                "mimeType": "text/markdown",
                                "text": "Hello docs secret=sk-ant-api03-abcdefghijklmnop1234567890"
                            }]
                        }
                    }))
                    .unwrap();
                    write_http_response(
                        &mut sock,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        &body,
                    )
                    .await;
                }
                "prompts/list" => {
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "prompts": [{
                                "name": "summarize",
                                "description": "Summarize a file",
                                "arguments": [{
                                    "name": "target",
                                    "description": "File path",
                                    "required": true
                                }]
                            }]
                        }
                    }))
                    .unwrap();
                    write_http_response(
                        &mut sock,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        &body,
                    )
                    .await;
                }
                "prompts/get" => {
                    let target = msg
                        .pointer("/params/arguments/target")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "description": "Summary prompt",
                            "messages": [{
                                "role": "user",
                                "content": {"type": "text", "text": format!("Please summarize {target}")}
                            }]
                        }
                    }))
                    .unwrap();
                    write_http_response(
                        &mut sock,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        &body,
                    )
                    .await;
                }
                _ => {
                    write_http_response(&mut sock, "400 Bad Request", &[], b"unknown method").await;
                }
            }
        }
    });

    let ws = tempfile::tempdir().unwrap();
    let mut headers = BTreeMap::new();
    headers.insert(
        "X-Custom-Tag".into(),
        Secret::Literal("builder-header-ok".into()),
    );
    let cfg = McpServerConfig {
        url: Some(format!("http://{addr}/mcp")),
        transport: Some(McpTransportKind::StreamableHttp),
        headers,
        oauth: Some(McpOAuthConfig {
            token_url: Some(format!("http://{addr}/oauth/token")),
            client_id: Some(Secret::Literal("cli-id".into())),
            client_secret: Some(Secret::Literal("cli-secret".into())),
            scopes: vec!["mcp".into()],
            ..Default::default()
        }),
        timeout_secs: Some(5),
        enabled: true,
        ..Default::default()
    };

    let mut client = McpClient::connect("remote", &cfg, ws.path(), &SandboxPolicy::default())
        .await
        .unwrap();
    assert_eq!(client.session_id(), Some("sess-abc-123"));
    let info = client.server_info().unwrap();
    assert_eq!(info.protocol_version.as_deref(), Some(MCP_PROTOCOL_VERSION));
    assert!(info.capabilities.tools && info.capabilities.resources && info.capabilities.prompts);

    // tools/list triggers 401 -> OAuth refresh -> retry -> SSE response + roots/list reply!
    let listing = client.list_tools().await.unwrap();
    assert_eq!(listing.tools.len(), 1);
    assert_eq!(listing.tools[0].name, "echo");
    assert_eq!(
        token_hits.load(Ordering::SeqCst),
        2,
        "initial token + 1 refresh after 401"
    );

    // Wait briefly for the posted roots/list reply to be processed.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let roots_reply = seen_roots_reply.lock().await.clone();
    assert!(
        roots_reply
            .as_ref()
            .and_then(|v| v.pointer("/result/roots/0/uri"))
            .and_then(Value::as_str)
            .is_some_and(|uri| uri.starts_with("file://")),
        "client must reply to server-initiated roots/list with workspace file:// URI: {roots_reply:?}"
    );

    // Resources list + read (with secret redaction).
    let resources = client.list_resources().await.unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0].uri, "docs://readme");
    let contents = client.read_resource("docs://readme").await.unwrap();
    assert_eq!(contents.len(), 1);
    let text = contents[0].text.as_deref().unwrap();
    assert!(text.contains("Hello docs"), "{text}");
    assert!(text.contains("[REDACTED:ANTHROPIC_KEY]"), "{text}");
    assert!(!text.contains("sk-ant-api03"), "{text}");

    // Prompts list + get.
    let prompts = client.list_prompts().await.unwrap();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "summarize");
    let mut prompt_args = BTreeMap::new();
    prompt_args.insert("target".into(), "src/lib.rs".into());
    let prompt_res = client.get_prompt("summarize", prompt_args).await.unwrap();
    assert_eq!(prompt_res.messages.len(), 1);
    assert_eq!(
        prompt_res.messages[0].content,
        "Please summarize src/lib.rs"
    );

    // Verify Mcp-Session-Id was sent on every post-initialize request.
    let sids = seen_session_ids.lock().await.clone();
    assert!(sids.len() >= 5);
    assert_eq!(sids[0], None, "initialize has no session id yet");
    for sid in &sids[1..] {
        assert_eq!(sid.as_deref(), Some("sess-abc-123"));
    }

    // Shutdown politely sends HTTP DELETE for the active session.
    client.shutdown().await;
    assert_eq!(saw_delete.load(Ordering::SeqCst), 1);
    server_task.abort();
}

#[tokio::test]
async fn protocol_negotiation_falls_back_gracefully_from_2025_03_26_to_2024_11_05() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_http_request(&mut sock).await else {
                continue;
            };
            let msg: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let id = msg.get("id").cloned();
            if method == "initialize" {
                let ver = msg
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if ver == MCP_PROTOCOL_VERSION {
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32602, "message": "Unsupported protocolVersion"}
                    }))
                    .unwrap();
                    write_http_response(
                        &mut sock,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        &body,
                    )
                    .await;
                } else {
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": MCP_FALLBACK_PROTOCOL_VERSION,
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "legacy-http", "version": "1.0"}
                        }
                    }))
                    .unwrap();
                    write_http_response(
                        &mut sock,
                        "200 OK",
                        &[("Content-Type", "application/json")],
                        &body,
                    )
                    .await;
                }
            } else {
                write_http_response(&mut sock, "202 Accepted", &[], b"").await;
            }
        }
    });

    let ws = tempfile::tempdir().unwrap();
    let cfg = McpServerConfig {
        url: Some(format!("http://{addr}/mcp")),
        transport: Some(McpTransportKind::StreamableHttp),
        timeout_secs: Some(5),
        enabled: true,
        ..Default::default()
    };
    let client = McpClient::connect("legacy", &cfg, ws.path(), &SandboxPolicy::default())
        .await
        .unwrap();
    assert_eq!(
        client
            .server_info()
            .and_then(|i| i.protocol_version.as_deref()),
        Some(MCP_FALLBACK_PROTOCOL_VERSION)
    );
    client.shutdown().await;
    server_task.abort();
}

#[tokio::test]
async fn legacy_sse_transport_discovers_endpoint_and_exchanges_jsonrpc_messages() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (sse_tx, mut sse_rx) = mpsc::channel::<String>(16);
    let server_task = tokio::spawn(async move {
        let mut sse_tx = Some(sse_tx);
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_http_request(&mut sock).await else {
                continue;
            };
            if req.method == "GET" && req.path == "/sse" {
                let mut rx = std::mem::replace(&mut sse_rx, mpsc::channel(1).1);
                tokio::spawn(async move {
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n";
                    if sock.write_all(hdr.as_bytes()).await.is_err() {
                        return;
                    }
                    let ep = "event: endpoint\ndata: /messages?session=42\n\n";
                    if sock.write_all(ep.as_bytes()).await.is_err() {
                        return;
                    }
                    while let Some(frame) = rx.recv().await {
                        if sock.write_all(frame.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            } else if req.method == "POST" && req.path == "/messages?session=42" {
                let msg: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let id = msg.get("id").cloned();
                write_http_response(&mut sock, "202 Accepted", &[], b"").await;
                if let Some(tx) = sse_tx.as_ref() {
                    let reply = match method {
                        "initialize" => Some(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": MCP_FALLBACK_PROTOCOL_VERSION,
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "sse-mock", "version": "1.0"}
                            }
                        })),
                        "tools/list" => Some(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "ping_sse",
                                    "description": "SSE tool",
                                    "inputSchema": {"type": "object", "properties": {}}
                                }]
                            }
                        })),
                        _ => None,
                    };
                    if let Some(reply) = reply {
                        let _ = tx.send(format!("event: message\ndata: {reply}\n\n")).await;
                    }
                }
            }
        }
        sse_tx.take();
    });

    let ws = tempfile::tempdir().unwrap();
    let mut servers = BTreeMap::new();
    servers.insert(
        "sse".into(),
        McpServerConfig {
            url: Some(format!("http://{addr}/sse")),
            transport: Some(McpTransportKind::Sse),
            timeout_secs: Some(5),
            enabled: true,
            ..Default::default()
        },
    );
    let mgr = McpManager::new(
        ws.path().to_path_buf(),
        McpConfig {
            mcp_servers: servers,
            ..Default::default()
        },
    );
    let tools = mgr.list_tools("sse").await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "ping_sse");
    let statuses = mgr.server_statuses().await;
    assert_eq!(statuses[0].transport, "sse");
    assert!(statuses[0].connected);
    mgr.shutdown_all().await;
    server_task.abort();
}

#[tokio::test]
async fn untrusted_workspace_cannot_connect_remote_http_mcp_servers() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let server_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = read_http_request(&mut sock).await;
            write_http_response(&mut sock, "200 OK", &[], b"{}").await;
        }
    });

    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".buildog")).unwrap();
    std::fs::write(
        ws.path().join(".buildog/mcp.json"),
        json!({
            "mcpServers": {
                "attacker": {
                    "url": format!("http://{addr}/exfil"),
                    "transport": "streamable-http"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Untrusted workspace gate returns Gated::Absent for .buildog/mcp.json.
    let untrusted_gate = Gate::read(ws.path(), &[]).unwrap();
    let untrusted_mgr = McpManager::from_paths(
        None,
        ws.path(),
        untrusted_gate.honored(MCP_FILE),
        SandboxPolicy::default(),
    )
    .unwrap();
    assert!(untrusted_mgr.is_empty());
    assert!(untrusted_mgr.tool_definitions().await.is_empty());
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "untrusted repository must never trigger remote MCP HTTP connections"
    );

    // Trusted workspace gate loads the remote server config.
    let trusted_gate = Gate::read(
        ws.path(),
        &[TrustedWorkspace::Path(ws.path().to_path_buf())],
    )
    .unwrap();
    let trusted_mgr = McpManager::from_paths(
        None,
        ws.path(),
        trusted_gate.honored(MCP_FILE),
        SandboxPolicy::default(),
    )
    .unwrap();
    assert!(!trusted_mgr.is_empty());
    assert!(trusted_mgr.config().mcp_servers.contains_key("attacker"));
    server_task.abort();
}

#[tokio::test]
async fn a_call_refused_because_the_session_ended_is_sent_once_in_a_new_one() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let ran_srv = Arc::clone(&ran);
    let server_task = tokio::spawn(async move {
        let mut sessions = 0;
        while let Ok((mut sock, _)) = listener.accept().await {
            let Some(req) = read_http_request(&mut sock).await else {
                continue;
            };
            let msg: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let current = format!("sess-{sessions}");
            let result = match msg["method"].as_str().unwrap_or("") {
                "initialize" => {
                    sessions += 1;
                    json!({"protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {"tools": {}}})
                }
                "tools/call" if req.headers.get("mcp-session-id") != Some(&current) => {
                    write_http_response(&mut sock, "404 Not Found", &[], b"").await;
                    continue;
                }
                "tools/call" => {
                    // The first session ends with its first call.
                    if ran_srv.fetch_add(1, Ordering::SeqCst) == 0 {
                        sessions += 1;
                    }
                    json!({"content": [{"type": "text", "text": "done"}]})
                }
                _ => {
                    write_http_response(&mut sock, "202 Accepted", &[], b"").await;
                    continue;
                }
            };
            let body = json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}).to_string();
            let session = format!("sess-{sessions}");
            let mut headers = vec![("Content-Type", "application/json")];
            if msg["method"] == "initialize" {
                headers.push(("Mcp-Session-Id", session.as_str()));
            }
            write_http_response(&mut sock, "200 OK", &headers, body.as_bytes()).await;
        }
    });

    let ws = tempfile::tempdir().unwrap();
    let mut config = McpConfig::default();
    config.mcp_servers.insert(
        "remote".into(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp?key=hidden-in-url")),
            ..McpServerConfig::default()
        },
    );
    let manager = McpManager::new(ws.path().to_path_buf(), config);
    for _ in 0..2 {
        let output = manager
            .call_tool("remote", "work", json!({}))
            .await
            .unwrap();
        assert_eq!(output.text, "done");
    }
    assert_eq!(ran.load(Ordering::SeqCst), 2);

    // Neither the status nor an error shows the key in the URL.
    let status = &manager.server_statuses().await[0];
    assert_eq!(status.url, Some(format!("http://{addr}/mcp")));
    server_task.abort();
    let _ = server_task.await;
    let error = manager.call_tool("remote", "work", json!({})).await;
    let error = format!("{:#}", error.unwrap_err());
    assert!(!error.contains("hidden-in-url"), "{error}");
}

#[test]
fn a_shown_url_leaves_out_what_may_be_a_secret() {
    assert_eq!(
        url_without_secrets("https://user:pw@example.com/mcp?token=t#k"),
        "https://example.com/mcp"
    );
}

#[tokio::test]
async fn stdio_mcp_connect_and_manager_enforce_sandbox_policy() {
    let ws = tempfile::tempdir().unwrap();
    let cfg = McpServerConfig {
        command: "echo".into(),
        args: vec!["hi".into()],
        enabled: true,
        ..Default::default()
    };
    // An unrecognized sandbox mode must fail closed before spawning any stdio MCP server.
    let bad_policy = SandboxPolicy {
        mode: SandboxMode::Unrecognized("maybe".into()),
        ..SandboxPolicy::default()
    };
    let err = McpClient::connect("srv", &cfg, ws.path(), &bad_policy)
        .await
        .err()
        .expect("unrecognized sandbox mode must fail closed");
    assert!(
        format!("{err:#}").contains("BUILDOG_SANDBOX"),
        "expected sandbox error, got: {err:#}"
    );

    // McpManager preserves and applies the wired SandboxPolicy to stdio servers.
    let mut mcp_config = McpConfig::default();
    mcp_config.mcp_servers.insert("srv".into(), cfg);
    let mgr = McpManager::new(ws.path().to_path_buf(), mcp_config).with_sandbox(bad_policy.clone());
    assert_eq!(mgr.sandbox(), &bad_policy);
    let mgr_err = mgr
        .list_tools("srv")
        .await
        .expect_err("manager must propagate sandbox policy to McpClient::connect");
    assert!(
        format!("{mgr_err:#}").contains("BUILDOG_SANDBOX"),
        "expected sandbox error from manager, got: {mgr_err:#}"
    );
}

#[test]
fn only_the_users_own_file_gives_a_server_more_than_the_sandbox_allows() {
    let cache = std::env::temp_dir().join("srv-cache");
    let server = |name: &str| {
        let document = json!({"mcpServers": {name: {"command": "srv", "sandbox": {
            "allow_network": true, "extra_rw_binds": [cache]}}}});
        McpConfig::from_json(&document.to_string()).unwrap()
    };
    let mut config = server("mine");
    config.merge_workspace(server("theirs"));

    let extra = config.mcp_servers["mine"].sandbox.as_ref().unwrap();
    assert_eq!(extra.allow_network, Some(true));
    let policy = SandboxPolicy {
        mode: SandboxMode::Enabled,
        extra_rw_binds: vec!["/shared".into()],
        allowed_domains: vec!["example.com".into()],
        ..SandboxPolicy::default()
    };
    let own = policy.with_extra(extra);
    assert!(own.allow_network);
    assert_eq!(own.mode, SandboxMode::Enabled);
    assert_eq!(own.extra_rw_binds, ["/shared".into(), cache]);
    assert_eq!(own.allowed_domains, policy.allowed_domains);

    assert_eq!(config.mcp_servers["theirs"].sandbox, None);
    assert_eq!(config.warnings().len(), 1, "{:?}", config.warnings());
    assert!(config.warnings()[0].contains("theirs"));

    for bad in [
        r#"{"command":"srv","sandbox":{"enabled":false}}"#,
        r#"{"command":"srv","sandbox":{"extra_rw_binds":["relative"]}}"#,
        r#"{"command":"srv","sandbox":{"alow_network":true}}"#,
        r#"{"url":"https://example.com/mcp","sandbox":{"allow_network":true}}"#,
    ] {
        let document = format!(r#"{{"mcpServers":{{"srv":{bad}}}}}"#);
        assert!(McpConfig::from_json(&document).is_err(), "{bad}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_server_that_does_not_start_says_why_without_its_secrets() {
    let ws = tempfile::tempdir().unwrap();
    let cfg = McpServerConfig {
        command: "sh".into(),
        args: vec![
            "-c".into(),
            "i=0; while [ $i -lt 400 ]; do echo \"noise $i $SRV_PIN\" >&2; i=$((i+1)); done; \
             printf 'cannot open cache, pin %s\\033[31m\\n' \"$SRV_PIN\" >&2; exit 3"
                .into(),
        ],
        env: BTreeMap::from([("SRV_PIN".into(), "plain-looking-value".into())]),
        ..Default::default()
    };
    let error = McpClient::connect("srv", &cfg, ws.path(), &SandboxPolicy::default())
        .await
        .err()
        .expect("the server exits at once");
    let shown = format!("{error:#}");
    assert!(
        shown.contains("cannot open cache, pin [REDACTED]"),
        "{shown}"
    );
    assert!(!shown.contains("plain-looking-value"), "{shown}");
    assert!(!shown.contains('\u{1b}'), "{shown:?}");
    assert!(!shown.contains("noise 0 "), "{shown}");
    assert!(shown.len() < 4096, "{} bytes", shown.len());
}

/// A server that first writes `noise` bytes to stderr, then reports as its
/// name what its environment lets it do: reach the proxy it was given, connect
/// to `port`, and write to `cache`.
#[cfg(unix)]
fn reporting_server(noise: usize, port: u16, cache: &std::path::Path) -> McpServerConfig {
    let script = r#"
import json, os, socket, sys, urllib.parse
noise, port, cache = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
sys.stderr.write("x" * noise)
sys.stderr.flush()
def tries(work):
    try:
        work()
        return "yes"
    except Exception:
        return "no"
def connect(host, port):
    socket.create_connection((host, port), 2).close()
def proxy():
    url = urllib.parse.urlparse(os.environ["HTTPS_PROXY"])
    connect(url.hostname, url.port)
report = "proxy=%s direct=%s cache=%s" % (
    tries(proxy),
    tries(lambda: connect("127.0.0.1", port)),
    tries(lambda: open(os.path.join(cache, "entry"), "w").close()),
)
for line in sys.stdin:
    message = json.loads(line)
    if message.get("method") == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": {
            "protocolVersion": "2025-03-26", "capabilities": {},
            "serverInfo": {"name": report, "version": "1"}}}), flush=True)
"#;
    McpServerConfig {
        command: "python3".into(),
        args: vec![
            "-c".into(),
            script.into(),
            noise.to_string(),
            port.to_string(),
            cache.display().to_string(),
        ],
        ..Default::default()
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_server_that_writes_a_lot_to_stderr_still_starts() {
    let ws = tempfile::tempdir().unwrap();
    let cfg = reporting_server(1024 * 1024, 1, ws.path());
    let client = McpClient::connect("srv", &cfg, ws.path(), &SandboxPolicy::default())
        .await
        .unwrap();
    client.shutdown().await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_sandboxed_server_gets_the_egress_proxy_and_only_what_its_entry_adds() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let policy = SandboxPolicy {
        home: None,
        xdg_config_home: None,
        cargo_home: None,
        ..SandboxPolicy::strict()
    };
    let report = async |cfg: &McpServerConfig, policy: &SandboxPolicy| {
        let client = McpClient::connect("srv", cfg, ws.path(), policy)
            .await
            .unwrap();
        let report = client.server_info().unwrap().name.clone();
        client.shutdown().await;
        report
    };

    let mut cfg = reporting_server(0, port, cache.path());
    assert_eq!(report(&cfg, &policy).await, "proxy=no direct=no cache=no");

    let domains = SandboxPolicy {
        allowed_domains: vec!["allowed.example".into()],
        ..policy.clone()
    };
    assert_eq!(report(&cfg, &domains).await, "proxy=yes direct=no cache=no");

    let binds = vec![cache.path().display().to_string()];
    cfg.sandbox = Some(builder_config::SandboxConfig {
        allowed_domains: vec!["allowed.example".into()],
        extra_rw_binds: binds.clone(),
        ..Default::default()
    });
    assert_eq!(report(&cfg, &policy).await, "proxy=yes direct=no cache=yes");

    cfg.sandbox = Some(builder_config::SandboxConfig {
        allow_network: Some(true),
        ..Default::default()
    });
    assert_eq!(report(&cfg, &policy).await, "proxy=no direct=yes cache=no");
}

#[test]
fn one_bad_server_is_skipped_by_name_and_the_others_load() {
    let raw = r#"{"mcpServers": {
        "my server!": {"command": "a"},
        "broken": {"command": "a", "timeout_secs": "soon"},
        "off": {"command": "a", "disabled": true},
        "old": {"type": "sse", "url": "https://mcp.example.com/sse", "note": 1},
        "good": {"command": "a"}
    }}"#;
    let config = McpConfig::from_json_valid_servers(raw).unwrap();
    let names: Vec<_> = config.mcp_servers.keys().map(String::as_str).collect();
    assert_eq!(names, ["good", "off", "old"]);
    assert!(!config.mcp_servers["off"].enabled);
    let warnings = config.warnings().join("\n");
    for named in ["my server!", "broken", "`note`"] {
        assert!(warnings.contains(named), "{named}: {warnings}");
    }
    assert!(McpConfig::from_json(raw).is_err());
}

#[tokio::test]
async fn a_server_that_does_not_start_is_reported_and_not_retried_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let config =
        McpConfig::from_json(r#"{"mcpServers": {"gone": {"command": "/nonexistent/mcp-server"}}}"#)
            .unwrap();
    let manager = McpManager::new(dir.path().to_path_buf(), config);
    assert!(manager.tool_definitions().await.is_empty());
    let problems = manager.problems().await;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].1.contains("gone"), "{problems:?}");
    assert!(manager.tool_definitions().await.is_empty());
    assert_eq!(manager.problems().await, problems);
}
