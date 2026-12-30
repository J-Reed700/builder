use builder_config::{Api, Profile, Secret};
use builder_provider::{Endpoint, Provider};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: String,
}

#[derive(Clone, Debug)]
struct MockReply {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: String,
    delay: Duration,
}

impl MockReply {
    fn json(status: u16, reason: &'static str, value: &Value) -> Self {
        Self {
            status,
            reason,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: value.to_string(),
            delay: Duration::ZERO,
        }
    }

    fn not_found() -> Self {
        Self::json(
            404,
            "Not Found",
            &json!({"error": {"message": "not found"}}),
        )
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let head = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let val = value.trim().to_owned();
            if lower == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(lower, val);
        }
    }

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body =
        String::from_utf8_lossy(&buf[header_end..buf.len().min(header_end + content_length)])
            .into_owned();

    Some(RecordedRequest {
        method,
        target,
        headers,
        body,
    })
}

async fn spawn_mock<F>(handler: F) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>)
where
    F: Fn(RecordedRequest) -> MockReply + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let handler = handler.clone();
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                let reply = handler(req);
                if !reply.delay.is_zero() {
                    tokio::time::sleep(reply.delay).await;
                }
                let mut raw = format!(
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    reply.reason,
                    reply.body.len()
                );
                for (k, v) in reply.headers {
                    raw.push_str(&format!("{k}: {v}\r\n"));
                }
                raw.push_str("\r\n");
                raw.push_str(&reply.body);
                let _ = stream.write_all(raw.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, handle)
}

fn live_gate_status_json() -> Value {
    json!({
        "backends": [{
            "build": "Strata 0.1.73",
            "capacity": 780288,
            "id": 0,
            "layout": {"kind": "split", "per_slot": 260096},
            "model": "default",
            "name": "default",
            "reported_model": "/mnt/nvme/strata-data/models/abliterated-UD-IQ3_XXS/Qwen3.8-Flash-Next-abliterated-UD-IQ3_XXS-00001-of-00004.gguf",
            "slots": [{"index": 0}, {"index": 1}, {"index": 2}],
            "up": true
        }],
        "models": [{
            "id": 0,
            "name": "default",
            "aliases": [
                "qwen4-35b-a3b-ud-q6_k_xl",
                "qwen3.8-flash-next-unsloth-custom-qwen3-8-flash-next-abliterated-ud-iq3-xx"
            ]
        }],
        "switcher": {
            "active_model": "qwen3.8-flash-next",
            "models": ["qwen4-35b-a3b-ud-q6_k_xl", "qwen3.8-flash-next"],
            "switching_to": null
        }
    })
}

fn live_models_json() -> Value {
    json!({
        "object": "list",
        "data": [
            {
                "id": "qwen3.8-flash-next-unsloth-custom-qwen3-8-flash-next-abliterated-ud-iq3-xx",
                "object": "model",
                "owned_by": "strata",
                "status": {"value": "loaded"},
                "context_length": 262144,
                "limit": {"context": 262144, "output": 262136}
            },
            {
                "id": "qwen4-35b-a3b-ud-q6_k_xl",
                "object": "model",
                "owned_by": "llama-gate"
            },
            {
                "id": "qwen3.8-flash-next",
                "object": "model",
                "owned_by": "llama-gate"
            }
        ]
    })
}

#[tokio::test]
async fn discover_models_merges_live_gate_and_plain_endpoints() {
    let (addr, server) = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("GET", "/proxy/v1/models") => MockReply::json(200, "OK", &live_models_json()),
        ("GET", "/proxy/gate/status") => MockReply::json(200, "OK", &live_gate_status_json()),
        _ => MockReply::not_found(),
    })
    .await;

    let profile = Profile {
        base_url: format!("http://{addr}/proxy/v1/"),
        model: "qwen3.8-flash-next".into(),
        ..Profile::default()
    };
    let endpoint = Endpoint::new(profile).unwrap();
    assert_eq!(endpoint.runtime().model, "qwen3.8-flash-next");

    let catalog = endpoint.discover_models().await.unwrap();
    assert!(catalog.gate.is_some());
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.models[0].id, "qwen4-35b-a3b-ud-q6_k_xl");
    assert!(!catalog.models[0].active);
    assert!(catalog.models[0].switchable);
    assert_eq!(catalog.models[1].id, "qwen3.8-flash-next");
    assert!(catalog.models[1].active);
    assert!(catalog.models[1].switchable);
    assert_eq!(catalog.models[1].context_tokens, Some(260096));
    assert_eq!(catalog.models[1].max_output_tokens, Some(262136));
    server.abort();

    // Non-gate standard OpenAI /v1/models fallback.
    let (addr2, server2) = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("GET", "/v1/models") => MockReply::json(
            200,
            "OK",
            &json!({
                "object": "list",
                "data": [{"id": "gpt-local", "owned_by": "vllm", "max_model_len": 32768}]
            }),
        ),
        _ => MockReply::not_found(),
    })
    .await;
    let plain = Endpoint::new(Profile {
        base_url: format!("http://{addr2}/v1"),
        ..Profile::default()
    })
    .unwrap();
    let plain_catalog = plain.discover_models().await.unwrap();
    assert!(plain_catalog.gate.is_none());
    assert_eq!(plain_catalog.models.len(), 1);
    assert_eq!(plain_catalog.models[0].id, "gpt-local");
    assert_eq!(plain_catalog.models[0].context_tokens, Some(32768));
    assert!(!plain_catalog.models[0].switchable);
    server2.abort();
}

#[tokio::test]
async fn resolve_model_encodes_segments_and_handles_missing_and_anthropic() {
    let (addr, server) = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("GET", "/v1/models/planner") => MockReply::json(
            200,
            "OK",
            &json!({"id": "qwen3.8-flash-next", "object": "model"}),
        ),
        ("GET", "/v1/models/org%2Fmodel:q4%3Fx=1%23y") => MockReply::json(
            200,
            "OK",
            &json!({"id": "org/model:q4?x=1#y", "object": "model"}),
        ),
        _ => MockReply::not_found(),
    })
    .await;

    let endpoint = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        ..Profile::default()
    })
    .unwrap();
    assert_eq!(
        endpoint.resolve_model(" planner ").await.as_deref(),
        Some("qwen3.8-flash-next")
    );
    assert_eq!(
        endpoint
            .resolve_model("org/model:q4?x=1#y")
            .await
            .as_deref(),
        Some("org/model:q4?x=1#y")
    );
    assert_eq!(endpoint.resolve_model("missing").await, None);
    assert_eq!(endpoint.resolve_model("   ").await, None);
    assert_eq!(endpoint.resolve_model("..").await, None);

    let anthropic = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        api: Api::Anthropic,
        api_key: Some(Secret::Literal("sk-ant-test".into())),
        ..Profile::default()
    })
    .unwrap();
    assert_eq!(anthropic.resolve_model("planner").await, None);
    assert!(anthropic.gate_status().await.is_none());
    server.abort();
}

#[tokio::test]
async fn switch_gate_model_handles_success_status_errors_and_short_idle_timeout() {
    let (addr, server) = spawn_mock(|req| {
        if req.method == "POST" && req.target == "/proxy/gate/switch" {
            assert_eq!(req.headers.get("x-test").map(String::as_str), Some("abc"));
            let body: Value = serde_json::from_str(&req.body).unwrap();
            match body["model"].as_str().unwrap() {
                "qwen4" => {
                    let mut reply = MockReply::json(
                        200,
                        "OK",
                        &json!({
                            "status": "switched",
                            "model": "qwen4-35b-a3b-ud-q6_k_xl",
                            "live_id": "qwen4-35b-a3b-ud-q6_k_xl",
                            "elapsed_s": 1.25
                        }),
                    );
                    // Exceeds profile.idle_timeout_secs (1s) to verify swap client upgrades read_timeout.
                    reply.delay = Duration::from_millis(1200);
                    reply
                }
                "qwen3.8-flash-next" => MockReply::json(
                    200,
                    "OK",
                    &json!({
                        "status": "already_active",
                        "model": "qwen3.8-flash-next",
                        "elapsed_s": 0.0
                    }),
                ),
                "busy" => {
                    let mut reply = MockReply::json(
                        503,
                        "Service Unavailable",
                        &json!({
                            "error": {
                                "message": "cannot switch: 1 in-flight request(s) did not drain",
                                "type": "server_error",
                                "code": 503
                            }
                        }),
                    );
                    reply.headers.push(("Retry-After".into(), "5".into()));
                    reply
                }
                "unknown" => MockReply::json(
                    400,
                    "Bad Request",
                    &json!({
                        "error": {
                            "message": "unknown switchable model \"unknown\"",
                            "type": "invalid_request_error",
                            "code": 400
                        }
                    }),
                ),
                _ => MockReply::not_found(),
            }
        } else {
            MockReply::not_found()
        }
    })
    .await;

    let mut profile = Profile {
        base_url: format!("http://{addr}/proxy/v1"),
        idle_timeout_secs: 1,
        request_timeout_secs: 5,
        ..Profile::default()
    };
    profile
        .headers
        .insert("X-Test".into(), Secret::Literal("abc".into()));
    let endpoint = Endpoint::new(profile).unwrap();

    let switched = endpoint
        .switch_gate_model("qwen4")
        .await
        .unwrap()
        .expect("switched outcome");
    assert_eq!(switched.status, "switched");
    assert_eq!(switched.model, "qwen4-35b-a3b-ud-q6_k_xl");
    assert_eq!(
        switched.live_id.as_deref(),
        Some("qwen4-35b-a3b-ud-q6_k_xl")
    );
    assert_eq!(switched.elapsed_s, 1.25);

    let active = endpoint
        .switch_gate_model("qwen3.8-flash-next")
        .await
        .unwrap()
        .expect("already_active outcome");
    assert_eq!(active.status, "already_active");
    assert_eq!(active.live_id, None);

    let missing = endpoint.switch_gate_model("no-switcher").await.unwrap();
    assert_eq!(missing, None);

    let busy_err = endpoint.switch_gate_model("busy").await.unwrap_err();
    let busy_msg = busy_err.to_string();
    assert!(busy_msg.contains("1 in-flight"), "{busy_msg}");
    assert!(busy_msg.contains("retry after 5s"), "{busy_msg}");

    let bad_err = endpoint.switch_gate_model("unknown").await.unwrap_err();
    assert!(
        bad_err
            .to_string()
            .contains("unknown switchable model \"unknown\""),
        "{bad_err}"
    );

    let anthropic = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        api: Api::Anthropic,
        api_key: Some(Secret::Literal("sk-ant-test".into())),
        ..Profile::default()
    })
    .unwrap();
    assert_eq!(anthropic.switch_gate_model("qwen4").await.unwrap(), None);
    server.abort();
}

#[tokio::test]
async fn props_clamps_to_gate_per_slot_and_guards_model_mismatch() {
    let saw_switch = Arc::new(AtomicBool::new(false));
    let saw_switch_flag = saw_switch.clone();
    let (addr, server) = spawn_mock(move |req| {
        if req.target == "/gate/switch" {
            saw_switch_flag.store(true, Ordering::SeqCst);
            return MockReply::not_found();
        }
        if req.target.starts_with("/props?") {
            return MockReply::json(
                200,
                "OK",
                &json!({
                    "total_slots": 3,
                    "default_generation_settings": {"n_ctx": 262144}
                }),
            );
        }
        if req.target == "/gate/status" {
            return MockReply::json(200, "OK", &live_gate_status_json());
        }
        MockReply::not_found()
    })
    .await;

    // Active match: clamps Strata's 262144 to gate per_slot 260096 and reports 3 slots.
    let active_ep = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        model: "qwen3.8-flash-next".into(),
        ..Profile::default()
    })
    .unwrap();
    assert_eq!(active_ep.context_capacity().await, Some(260096));
    assert_eq!(active_ep.parallel_capacity().await, Some(3));

    // Active mismatch: configured model differs from active_model -> do NOT misreport
    // the wrong loaded model's slots or per_slot_context, and do NOT poison the cache!
    let mismatch_ep = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        model: "qwen4-35b-a3b-ud-q6_k_xl".into(),
        ..Profile::default()
    })
    .unwrap();
    assert_eq!(mismatch_ep.parallel_capacity().await, Some(1));
    assert_eq!(mismatch_ep.context_capacity().await, None);
    assert!(
        !saw_switch.load(Ordering::SeqCst),
        "props probe must never trigger POST /gate/switch"
    );
    server.abort();
}

#[tokio::test]
async fn lazy_swap_does_not_poison_props_and_reprobes_automatically_after_swap() {
    use std::sync::atomic::AtomicUsize;

    let swapped = Arc::new(AtomicBool::new(false));
    let swapped_flag = swapped.clone();
    let status_hits = Arc::new(AtomicUsize::new(0));
    let status_counter = status_hits.clone();

    let (addr, server) = spawn_mock(move |req| {
        let is_swapped = swapped_flag.load(Ordering::SeqCst);
        if req.target == "/gate/status" {
            status_counter.fetch_add(1, Ordering::SeqCst);
            let (active, per_slot, slots) = if is_swapped {
                ("qwen4-35b-a3b-ud-q6_k_xl", 260_096usize, 2usize)
            } else {
                ("qwen4-27b", 65_536usize, 1usize)
            };
            let slot_arr: Vec<Value> = (0..slots).map(|i| json!({"index": i})).collect();
            return MockReply::json(
                200,
                "OK",
                &json!({
                    "backends": [{
                        "id": 0,
                        "up": true,
                        "capacity": per_slot * slots,
                        "layout": {"kind": "split", "per_slot": per_slot},
                        "slots": slot_arr,
                        "reported_model": active
                    }],
                    "switcher": {
                        "active_model": active,
                        "models": ["qwen4-27b", "qwen4-35b-a3b-ud-q6_k_xl"],
                        "switching_to": null
                    }
                }),
            );
        }
        if req.target.starts_with("/props?") {
            let (n_ctx, slots) = if is_swapped {
                (262_144usize, 2usize)
            } else {
                (65_536usize, 1usize)
            };
            return MockReply::json(
                200,
                "OK",
                &json!({
                    "total_slots": slots,
                    "default_generation_settings": {"n_ctx": n_ctx}
                }),
            );
        }
        MockReply::not_found()
    })
    .await;

    let mut ep = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        model: "qwen4-35b-a3b-ud-q6_k_xl".into(),
        ..Profile::default()
    })
    .unwrap();

    // Before swap: 27B (64K) is active while profile targets 35B-A3B (260K).
    // Must return None instead of caching 64K, and take one request at a time!
    assert_eq!(ep.context_capacity().await, None);
    assert_eq!(ep.parallel_capacity().await, Some(1));

    // Once lazy swap finishes on the server, the SAME Endpoint re-probes and gets 260K / 2 slots!
    swapped.store(true, Ordering::SeqCst);
    assert_eq!(ep.context_capacity().await, Some(260_096));
    assert_eq!(ep.parallel_capacity().await, Some(2));
    let hits_after_match = status_hits.load(Ordering::SeqCst);
    // Subsequent calls hit the cache for the matched model.
    assert_eq!(ep.context_capacity().await, Some(260_096));
    assert_eq!(status_hits.load(Ordering::SeqCst), hits_after_match);

    // Updating model in-place reuses transport (no reqwest::Client rebuild) and invalidates cache.
    let mut switched_profile = Profile {
        base_url: format!("http://{addr}/v1"),
        model: "qwen4-27b".into(),
        ..Profile::default()
    };
    assert!(ep.reconfigure_in_place(&switched_profile).await.unwrap());
    // Now 35B-A3B is active while profile targets 27B -> mismatch returns None!
    assert_eq!(ep.context_capacity().await, None);
    // Swapping back to 27B yields 65536 / 1 slot.
    swapped.store(false, Ordering::SeqCst);
    assert_eq!(ep.context_capacity().await, Some(65_536));
    assert_eq!(ep.parallel_capacity().await, Some(1));

    // Changing only sampling keeps transport reused AND cache valid for same model.
    switched_profile.completion.temperature = Some(0.4);
    assert!(ep.reconfigure_in_place(&switched_profile).await.unwrap());
    assert_eq!(ep.runtime().completion.temperature, Some(0.4));
    server.abort();
}

#[tokio::test]
async fn a_gate_reply_over_a_mebibyte_is_refused() {
    use builder_provider::GateSwitchError;

    let (addr, server) = spawn_mock(|req| {
        if req.target == "/gate/switch" {
            let mut reply = MockReply::json(200, "OK", &json!({"status": "switched"}));
            reply.body = format!("{{\"pad\":\"{}\"}}", "x".repeat(1024 * 1024));
            return reply;
        }
        MockReply::not_found()
    })
    .await;
    let ep = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        ..Profile::default()
    })
    .unwrap();
    let error = ep.switch_gate_model("big").await.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<GateSwitchError>(),
            Some(GateSwitchError::Protocol { detail }) if detail.contains("exceeds 1 MiB")
        ),
        "{error:#}"
    );
    server.abort();
}

#[tokio::test]
async fn a_swap_goes_through_the_profiles_proxy_like_any_other_request() {
    let (proxy, server) = spawn_mock(|req| {
        if req.method == "POST" && req.target.ends_with("/gate/switch") {
            return MockReply::json(
                200,
                "OK",
                &json!({"status": "switched", "model": "big", "elapsed_s": 0.1}),
            );
        }
        MockReply::not_found()
    })
    .await;
    // Timeouts shorter than a swap needs, so the swap has a client of its own.
    let ep = Endpoint::new(Profile {
        base_url: "http://gate.invalid/v1".into(),
        idle_timeout_secs: 1,
        request_timeout_secs: 5,
        transport: builder_config::TransportOptions {
            proxy_url: Some(format!("http://{proxy}")),
            ca_cert_path: None,
        },
        ..Profile::default()
    })
    .unwrap();
    let switched = ep.switch_gate_model("big").await.unwrap();
    assert_eq!(
        switched.map(|result| result.status).as_deref(),
        Some("switched")
    );
    server.abort();
}

#[tokio::test]
async fn switch_gate_model_retries_transient_errors_and_returns_typed_invalid_model() {
    use builder_provider::GateSwitchError;
    use std::sync::atomic::AtomicUsize;

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempt_counter = attempts.clone();
    let (addr, server) = spawn_mock(move |req| {
        if req.method == "POST" && req.target == "/gate/switch" {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            match body["model"].as_str().unwrap() {
                "flaky-model" => {
                    let n = attempt_counter.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        let mut reply = MockReply::json(
                            429,
                            "Too Many Requests",
                            &json!({"error": {"message": "cooldown active"}}),
                        );
                        reply
                            .headers
                            .push(("Retry-After".into(), "Wed, 21 Oct 2015 07:28:00 GMT".into()));
                        return reply;
                    }
                    if n == 1 {
                        let mut reply = MockReply::json(
                            503,
                            "Service Unavailable",
                            &json!({"error": {"message": "draining"}}),
                        );
                        reply.headers.push(("Retry-After".into(), "0".into()));
                        return reply;
                    }
                    return MockReply::json(
                        200,
                        "OK",
                        &json!({
                            "status": "switched",
                            "model": "flaky-model",
                            "elapsed_s": 0.42
                        }),
                    );
                }
                "bad-model" => {
                    return MockReply::json(
                        400,
                        "Bad Request",
                        &json!({"error": {"message": "unknown model bad-model"}}),
                    );
                }
                _ => {}
            }
        }
        if req.method == "POST" && req.target == "/v1/chat/completions" {
            return MockReply::json(
                400,
                "Bad Request",
                &json!({"error": {"message": "context length exceeded 65536"}}),
            );
        }
        MockReply::not_found()
    })
    .await;

    let ep = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        max_attempts: 3,
        stream: false,
        ..Profile::default()
    })
    .unwrap();

    let switched = ep
        .switch_gate_model("flaky-model")
        .await
        .unwrap()
        .expect("retried switch succeeded");
    assert_eq!(switched.status, "switched");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    let err = ep.switch_gate_model("bad-model").await.unwrap_err();
    assert!(matches!(
        err.downcast_ref::<GateSwitchError>(),
        Some(GateSwitchError::InvalidModel { detail }) if detail.contains("unknown model bad-model")
    ));

    // Endpoint::attempt preserves sanitized JSON error diagnostics on non-2xx.
    let chat_err = ep
        .complete(
            &[builder_core::domain::protocol::Message::text(
                builder_core::domain::protocol::Role::User,
                "hi",
            )],
            &[],
            &mut |_| {},
        )
        .await
        .unwrap_err();
    assert!(
        chat_err
            .to_string()
            .contains("context length exceeded 65536"),
        "{chat_err}"
    );
    server.abort();
}

#[tokio::test]
async fn transient_props_timeout_is_not_cached_permanently() {
    use std::sync::atomic::AtomicUsize;

    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let (addr, server) = spawn_mock(move |req| {
        if req.target.starts_with("/props?") {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return MockReply::json(503, "Service Unavailable", &json!({"error": "starting"}));
            }
            return MockReply::json(
                200,
                "OK",
                &json!({
                    "total_slots": 2,
                    "default_generation_settings": {"n_ctx": 98304}
                }),
            );
        }
        MockReply::not_found()
    })
    .await;

    let ep = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        ..Profile::default()
    })
    .unwrap();

    // First probe returns 503 (transient) -> None, NOT cached.
    assert_eq!(ep.context_capacity().await, None);
    // Second probe succeeds and caches the real props.
    assert_eq!(ep.context_capacity().await, Some(98_304));
    assert_eq!(ep.parallel_capacity().await, Some(2));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn transport_reuse_compares_resolved_credentials_not_their_config() {
    // The process environment cannot be mutated here, so the resolved value
    // is varied through which env var the profile names. Cargo sets both.
    let name = std::env::var("CARGO_PKG_NAME").unwrap();
    let by_env = |var: &str| Profile {
        base_url: "http://127.0.0.1:9/v1".into(),
        api_key_env: Some(var.into()),
        ..Profile::default()
    };
    let ep = Endpoint::new(by_env("CARGO_PKG_NAME")).unwrap();

    // Same config: reusable. Different config resolving to the same secret:
    // reusable, because the credential on the wire is unchanged.
    assert!(ep.can_reuse_transport(&by_env("CARGO_PKG_NAME")));
    assert!(ep.can_reuse_transport(&Profile {
        api_key: Some(Secret::Literal(name.clone())),
        api_key_env: None,
        ..by_env("")
    }));
    // A different resolved credential is not, nor is a header secret change.
    assert!(!ep.can_reuse_transport(&by_env("CARGO_PKG_VERSION")));
    let header = |var: &str| Profile {
        headers: [(
            "x-team".to_string(),
            Secret::Environment { env: var.into() },
        )]
        .into(),
        ..by_env("CARGO_PKG_NAME")
    };
    let with_header = Endpoint::new(header("CARGO_PKG_NAME")).unwrap();
    assert!(with_header.can_reuse_transport(&header("CARGO_PKG_NAME")));
    assert!(!with_header.can_reuse_transport(&header("CARGO_PKG_VERSION")));
}

#[tokio::test]
async fn model_list_errors_never_embed_the_request_url() {
    let (addr, server) =
        spawn_mock(|_| MockReply::json(401, "Unauthorized", &json!({"error": "nope"}))).await;
    let ep = Endpoint::new(Profile {
        base_url: format!("http://{addr}/v1"),
        ..Profile::default()
    })
    .unwrap();
    let message = ep.models().await.unwrap_err().to_string();
    assert!(message.contains("401"), "{message}");
    assert!(!message.contains(&addr.to_string()), "{message}");
    server.abort();
}
