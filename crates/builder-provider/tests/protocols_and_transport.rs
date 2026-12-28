//! The Responses and Gemini APIs, and per-profile transport (env headers,
//! proxy, CA certificate), driven through `Endpoint` over real sockets.
mod support;

use builder_config::{Api, Profile, ReasoningEffort, Secret, ToolChoice, TransportOptions};
use builder_core::domain::protocol::{Message, Role};
use builder_provider::{Endpoint, Event, Provider, TransientFailure, discover_profile_models};
use serde_json::{Value, json};
use support::{CERT_A, CERT_B, Reply, Server};

fn profile(api: Api, server: &Server, base: &str, model: &str, key: &str) -> Profile {
    Profile {
        api,
        base_url: server.url(base),
        model: model.into(),
        api_key: Some(Secret::Literal(key.into())),
        max_attempts: 1,
        ..Profile::default()
    }
}

fn user(text: &str) -> Message {
    Message::text(Role::User, text)
}

fn tools() -> Vec<Value> {
    vec![json!({"type": "function", "function": {
        "name": "read_file", "description": "Read a file",
        "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
    }})]
}

async fn complete(endpoint: &Endpoint, messages: &[Message]) -> (Message, Vec<Event>) {
    let mut events = Vec::new();
    let message = endpoint
        .complete(messages, &tools(), &mut |event| events.push(event))
        .await
        .unwrap();
    (message, events)
}

#[tokio::test]
async fn responses_round_trips_encrypted_reasoning_over_a_streamed_tool_turn() {
    let server = Server::start(|request| {
        let first = request.json()["input"].as_array().is_some_and(|input| input.len() == 1);
        if first {
            Reply::sse(&[
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "item_id": "rs_1", "delta": "plan "}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": []}}),
                json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "{\"path\":\"a\"}"}}),
                json!({"type": "response.completed", "response": {"usage": {"input_tokens": 20, "output_tokens": 5}}}),
            ])
        } else {
            Reply::sse(&[
                json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "m", "delta": "done"}),
                json!({"type": "response.completed", "response": {"usage": {"input_tokens": 40, "output_tokens": 2}}}),
            ])
        }
    })
    .await;
    let mut profile = profile(Api::OpenAiResponses, &server, "/v1", "o3", "sk-resp-test");
    profile.reasoning_effort = Some(ReasoningEffort::Medium);
    let endpoint = Endpoint::new(profile).unwrap();

    let mut history = vec![user("read a")];
    let (turn, events) = complete(&endpoint, &history).await;
    assert_eq!(turn.reasoning.as_deref(), Some("plan "));
    assert_eq!(turn.tool_calls[0].id, "call_1");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Usage(u) if u.prompt_tokens == Some(20)))
    );
    history.push(turn);
    history.push(Message::tool("call_1", "contents".into()));
    let (answer, _) = complete(&endpoint, &history).await;
    assert_eq!(answer.content.as_deref(), Some("done"));

    let requests = server.requests();
    assert_eq!(requests[0].target, "/v1/responses");
    assert_eq!(requests[0].headers["authorization"], "Bearer sk-resp-test");
    let first = requests[0].json();
    assert_eq!(first["store"], false);
    assert_eq!(first["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(
        first["reasoning"],
        json!({"effort": "medium", "summary": "auto"})
    );
    // The second request carries the reasoning item, then the call, then its result.
    let kinds: Vec<Value> = requests[1].json()["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].clone())
        .collect();
    assert_eq!(
        kinds,
        [
            "message",
            "reasoning",
            "function_call",
            "function_call_output"
        ]
    );
    assert_eq!(requests[1].json()["input"][1]["encrypted_content"], "ENC");
}

/// A model switch on the same API through `Provider::switch_profile` (what
/// `Agent::switch_profile` calls): the encrypted reasoning the first model made
/// is replayed to it and never to the second.
#[tokio::test]
async fn provider_state_is_not_replayed_after_a_model_switch_on_the_same_api() {
    let server = Server::start(|request| {
        let first = request.json()["input"].as_array().is_some_and(|input| input.len() == 1);
        if first {
            Reply::sse(&[
                json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": []}}),
                json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "{}"}}),
                json!({"type": "response.completed", "response": {}}),
            ])
        } else {
            Reply::sse(&[
                json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "m", "delta": "ok"}),
                json!({"type": "response.completed", "response": {}}),
            ])
        }
    })
    .await;
    let mut endpoint =
        Endpoint::new(profile(Api::OpenAiResponses, &server, "/v1", "o3", "k")).unwrap();
    let mut history = vec![user("go")];
    let (turn, _) = complete(&endpoint, &history).await;
    let state = turn.provider_state.as_ref().unwrap();
    assert_eq!(state.model.as_deref(), Some("o3"));
    assert_eq!(
        state.endpoint,
        Some(profile(Api::OpenAiResponses, &server, "/v1", "o3", "k").endpoint_key())
    );
    history.push(turn);
    history.push(Message::tool("call_1", "r".into()));
    // Same model: replayed.
    complete(&endpoint, &history).await;
    // Another model on the same API: not.
    endpoint
        .switch_profile(&profile(Api::OpenAiResponses, &server, "/v1", "gpt-5", "k"))
        .await
        .unwrap();
    complete(&endpoint, &history).await;
    let requests = server.requests();
    assert!(requests[1].json().to_string().contains("ENC"));
    assert!(!requests[2].json().to_string().contains("ENC"));
    assert!(requests[2].json().to_string().contains("call_1"));
}

/// The same model id on another server is another server's business: its
/// signatures and encrypted items are checked there on other terms.
#[tokio::test]
async fn provider_state_is_not_replayed_to_the_same_model_on_another_endpoint() {
    let reply = |_: &support::Recorded| {
        Reply::sse(&[
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": []}}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "{}"}}),
            json!({"type": "response.completed", "response": {}}),
        ])
    };
    let first = Server::start(reply).await;
    let second = Server::start(|request| {
        let _ = request;
        Reply::sse(&[
            json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "m", "delta": "ok"}),
            json!({"type": "response.completed", "response": {}}),
        ])
    })
    .await;
    let a = Endpoint::new(profile(Api::OpenAiResponses, &first, "/v1", "o3", "k")).unwrap();
    let mut history = vec![user("go")];
    let (turn, _) = complete(&a, &history).await;
    history.push(turn);
    history.push(Message::tool("call_1", "r".into()));
    // The same model id, another server.
    let b = Endpoint::new(profile(Api::OpenAiResponses, &second, "/v1", "o3", "k")).unwrap();
    complete(&b, &history).await;
    let sent = second.requests()[0].json().to_string();
    assert!(!sent.contains("ENC") && sent.contains("call_1"), "{sent}");
}

/// A server that refuses the replayed state gets the history again without
/// it, once, and the endpoint stops sending it; the session is not bricked.
#[tokio::test]
async fn a_rejected_signature_is_recovered_by_resending_without_provider_state() {
    let server = Server::start(|request| {
        let body = request.json().to_string();
        if body.contains("ENC") {
            return Reply {
                status: 400,
                content_type: "application/json",
                body: r#"{"error":{"message":"Invalid encrypted_content: could not verify signature"}}"#.into(),
            };
        }
        if request.json()["input"].as_array().is_some_and(|input| input.len() == 1) {
            return Reply::sse(&[
                json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": []}}),
                json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "{}"}}),
                json!({"type": "response.completed", "response": {}}),
            ]);
        }
        Reply::sse(&[
            json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "m", "delta": "ok"}),
            json!({"type": "response.completed", "response": {}}),
        ])
    })
    .await;
    let endpoint = Endpoint::new(profile(Api::OpenAiResponses, &server, "/v1", "o3", "k")).unwrap();
    let mut history = vec![user("go")];
    let (turn, _) = complete(&endpoint, &history).await;
    history.push(turn);
    history.push(Message::tool("call_1", "r".into()));
    let (answer, events) = complete(&endpoint, &history).await;
    assert_eq!(answer.content.as_deref(), Some("ok"));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Retry { reason, .. } if reason.contains("without it")))
    );
    let sent: Vec<String> = server
        .requests()
        .iter()
        .map(|r| r.json().to_string())
        .collect();
    assert_eq!(sent.len(), 3, "first turn, the refused request, the retry");
    assert!(sent[1].contains("ENC") && !sent[2].contains("ENC"));
    // The next request starts without it: no further refusal.
    complete(&endpoint, &history).await;
    let sent = server.requests();
    assert_eq!(sent.len(), 4);
    assert!(!sent[3].json().to_string().contains("ENC"));
    // A refusal that does not name the state is not retried.
    let other = Server::start(|_| Reply {
        status: 400,
        content_type: "application/json",
        body: r#"{"error":{"message":"bad temperature"}}"#.into(),
    })
    .await;
    let endpoint = Endpoint::new(profile(Api::OpenAiResponses, &other, "/v1", "o3", "k")).unwrap();
    let mut with_state = history.clone();
    with_state[1].provider_state = Some(builder_core::domain::protocol::ProviderState {
        api: Api::OpenAiResponses,
        model: Some("o3".into()),
        endpoint: Some(profile(Api::OpenAiResponses, &other, "/v1", "o3", "k").endpoint_key()),
        data: json!({"reasoning": [{"type": "reasoning", "id": "rs", "encrypted_content": "ENC2", "summary": []}]}),
    });
    assert!(
        endpoint
            .complete(&with_state, &tools(), &mut |_| {})
            .await
            .is_err()
    );
    assert_eq!(other.requests().len(), 1);
}

#[tokio::test]
async fn responses_buffered_replies_and_tool_choice_none() {
    let server = Server::start(|_| {
        Reply::json(&json!({"status": "completed",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "buffered"}]}],
            "usage": {"input_tokens": 10, "output_tokens": 3}}))
    })
    .await;
    let mut profile = profile(Api::OpenAiResponses, &server, "/v1", "o3", "k");
    profile.stream = false;
    let endpoint = Endpoint::new(profile).unwrap();
    let mut runtime = endpoint.runtime();
    runtime.tool_choice = ToolChoice::None;
    let reply = endpoint
        .complete_with_runtime(
            &runtime,
            &[user("hi")],
            &tools(),
            runtime.max_output_tokens,
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reply.content.as_deref(), Some("buffered"));
    assert_eq!(server.requests()[0].json()["tool_choice"], "none");
}

#[tokio::test]
async fn gemini_streams_with_signatures_unique_call_ids_and_a_listed_model_catalog() {
    let server = Server::start(|request| {
        if request.method == "GET" {
            return Reply::json(&json!({"models": [
                {"name": "models/gemini-2.5-pro", "inputTokenLimit": 1_048_576, "outputTokenLimit": 65_536, "supportedGenerationMethods": ["generateContent"]},
                {"name": "models/embedding-001", "inputTokenLimit": 2048, "supportedGenerationMethods": ["embedContent"]}
            ]}));
        }
        let turns = request.json()["contents"].as_array().unwrap().len();
        let call = |name: &str, signature: Option<&str>| {
            let mut part = json!({"functionCall": {"name": name, "args": {"path": "a"}}});
            if let Some(signature) = signature {
                part["thoughtSignature"] = json!(signature);
            }
            Reply::sse(&[
                json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "plan", "thought": true}]}}]}),
                json!({"candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}],
                    "usageMetadata": {"promptTokenCount": 40, "candidatesTokenCount": 10}}),
            ])
        };
        match turns {
            1 => call("read_file", Some("SIG-1")),
            3 => call("list_files", None),
            _ => Reply::sse(&[json!({"candidates": [{"content": {"parts": [{"text": "all done"}]}, "finishReason": "STOP"}]})]),
        }
    })
    .await;
    let mut profile = profile(
        Api::Gemini,
        &server,
        "/v1beta",
        "gemini-2.5-pro",
        "AIza-mock",
    );
    profile.reasoning_effort = Some(ReasoningEffort::Low);
    let endpoint = Endpoint::new(profile).unwrap();

    let catalog = endpoint.discover_models().await.unwrap();
    assert_eq!(catalog.models.len(), 1, "embedding models are not offered");
    assert_eq!(catalog.models[0].id, "gemini-2.5-pro");
    assert_eq!(catalog.models[0].context_tokens, Some(1_048_576));
    assert_eq!(catalog.models[0].max_output_tokens, Some(65_536));

    let mut history = vec![user("go")];
    for result in ["first", "second"] {
        let (turn, _) = complete(&endpoint, &history).await;
        let id = turn.tool_calls[0].id.clone();
        history.push(turn);
        history.push(Message::tool(&id, result.into()));
    }
    let (answer, _) = complete(&endpoint, &history).await;
    assert_eq!(answer.content.as_deref(), Some("all done"));
    let ids: Vec<&str> = history
        .iter()
        .flat_map(|m| m.tool_calls.iter().map(|c| c.id.as_str()))
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1], "ids from separate turns never collide");

    let posts: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .collect();
    assert_eq!(
        posts[0].target,
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(posts[0].headers["x-goog-api-key"], "AIza-mock");
    assert_eq!(
        posts[0].json()["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        4096
    );
    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.target == "/v1beta/models?pageSize=1000")
    );
    // Turn three replays turn one's signature and answers each call by its name.
    let third = posts[2].json();
    assert_eq!(
        third["contents"][1]["parts"][0]["thoughtSignature"],
        "SIG-1"
    );
    let answered: Vec<&str> = third["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|turn| turn["parts"].as_array().unwrap())
        .filter_map(|part| part["functionResponse"]["name"].as_str())
        .collect();
    assert_eq!(answered, ["read_file", "list_files"]);
}

#[tokio::test]
async fn gemini_buffered_replies_and_tool_choice_none() {
    let server = Server::start(|_| {
        Reply::json(&json!({"candidates": [{"content": {"parts": [{"text": "sync done"}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 4}}))
    })
    .await;
    let mut profile = profile(Api::Gemini, &server, "/v1beta", "gemini-2.5-flash", "k");
    profile.stream = false;
    let endpoint = Endpoint::new(profile).unwrap();
    let mut runtime = endpoint.runtime();
    runtime.tool_choice = ToolChoice::None;
    let reply = endpoint
        .complete_with_runtime(
            &runtime,
            &[user("hi")],
            &tools(),
            runtime.max_output_tokens,
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reply.content.as_deref(), Some("sync done"));
    let sent = &server.requests()[0];
    assert_eq!(
        sent.target,
        "/v1beta/models/gemini-2.5-flash:generateContent"
    );
    assert_eq!(
        sent.json()["toolConfig"],
        json!({"functionCallingConfig": {"mode": "NONE"}})
    );
}

#[tokio::test]
async fn extra_body_cannot_replace_what_a_protocol_sets_and_the_request_is_never_sent() {
    let server = Server::start(|_| Reply::not_found()).await;
    let mut profile = profile(Api::Gemini, &server, "/v1beta", "gemini-2.5-pro", "k");
    let endpoint = Endpoint::new(profile.clone()).unwrap();
    let mut runtime = endpoint.runtime();
    runtime
        .extra_body
        .insert("generationConfig".into(), json!({"maxOutputTokens": 1}));
    let error = endpoint
        .complete_with_runtime(
            &runtime,
            &[user("hi")],
            &[],
            runtime.max_output_tokens,
            &mut |_| {},
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("generationConfig"), "{error}");
    assert!(server.requests().is_empty());
    // The same key is rejected when the profile is loaded.
    profile.extra_body.insert("toolConfig".into(), json!({}));
    assert!(Endpoint::new(profile).is_err());
}

#[test]
fn a_header_read_from_the_environment_is_resolved_and_a_missing_variable_is_named() {
    let mut profile = Profile::default();
    profile
        .env_headers
        .insert("X-Env-Test".into(), "PATH".into());
    let endpoint = Endpoint::new(profile.clone()).unwrap();
    // The same variable under another header name is a different transport.
    let mut renamed = profile.clone();
    renamed.env_headers.clear();
    renamed.env_headers.insert("X-Other".into(), "PATH".into());
    assert!(endpoint.can_reuse_transport(&profile));
    assert!(!endpoint.can_reuse_transport(&renamed));

    profile
        .env_headers
        .insert("X-Tenant".into(), "BUILDER_TEST_MISSING_ENV_VAR_999".into());
    let error = format!(
        "{:#}",
        Endpoint::new(profile)
            .err()
            .expect("a missing variable fails")
    );
    assert!(
        error.contains("BUILDER_TEST_MISSING_ENV_VAR_999") && error.contains("X-Tenant"),
        "{error}"
    );
}

#[test]
fn a_changed_credential_field_forces_a_new_transport() {
    let mut base = Profile {
        api_key: Some(Secret::Literal("key-one".into())),
        ..Profile::default()
    };
    base.headers
        .insert("X-A".into(), Secret::Literal("one".into()));
    let endpoint = Endpoint::new(base.clone()).unwrap();
    assert!(endpoint.can_reuse_transport(&base));
    let mut changed = base.clone();
    changed.api_key = Some(Secret::Literal("key-two".into()));
    assert!(!endpoint.can_reuse_transport(&changed));
    let mut changed = base.clone();
    changed
        .headers
        .insert("X-A".into(), Secret::Literal("two".into()));
    assert!(!endpoint.can_reuse_transport(&changed));
    let mut changed = base.clone();
    changed.transport.proxy_url = Some("http://127.0.0.1:9".into());
    assert!(!endpoint.can_reuse_transport(&changed));
    // The model is not part of the transport.
    let mut same = base.clone();
    same.model = "other".into();
    assert!(endpoint.can_reuse_transport(&same));
}

#[tokio::test]
async fn requests_go_through_the_configured_proxy_with_its_credentials() {
    let proxy = Server::start(|_| {
        Reply::json(&json!({"choices": [{"message": {"role": "assistant", "content": "via proxy"}, "finish_reason": "stop"}]}))
    })
    .await;
    let mut profile = Profile {
        // Never resolvable: only the proxy can answer.
        base_url: "http://upstream.invalid:8080/v1".into(),
        stream: false,
        max_attempts: 1,
        ..Profile::default()
    };
    profile.transport.proxy_url = Some(format!("http://user:s3cret-pw@{}", proxy.addr));
    let endpoint = Endpoint::new(profile).unwrap();
    let reply = endpoint
        .complete(&[user("hi")], &[], &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reply.content.as_deref(), Some("via proxy"));
    let seen = &proxy.requests()[0];
    assert_eq!(
        seen.target,
        "http://upstream.invalid:8080/v1/chat/completions"
    );
    assert!(seen.headers["proxy-authorization"].starts_with("Basic "));
}

#[test]
fn a_proxy_password_never_appears_in_errors_or_debug_output() {
    let mut profile = Profile {
        transport: TransportOptions {
            proxy_url: Some("http://user:s3cret-pw@127.0.0.1:3128".into()),
            ca_cert_path: Some("/nonexistent/ca.pem".into()),
        },
        ..Profile::default()
    };
    // Whichever way it fails or is shown, the password stays out.
    let error = format!("{:#}", Endpoint::new(profile.clone()).err().unwrap());
    assert!(
        error.contains("/nonexistent/ca.pem") && !error.contains("s3cret"),
        "{error}"
    );
    assert!(!format!("{profile:?}").contains("s3cret"));
    profile.transport.ca_cert_path = None;
    assert!(Endpoint::new(profile).is_ok());
}

#[test]
fn only_http_proxies_are_accepted_and_the_certificate_must_parse() {
    let with = |transport: TransportOptions| {
        Endpoint::new(Profile {
            transport,
            ..Profile::default()
        })
    };
    let socks = with(TransportOptions {
        proxy_url: Some("socks5h://127.0.0.1:1080".into()),
        ca_cert_path: None,
    });
    assert!(
        socks
            .err()
            .unwrap()
            .to_string()
            .contains("http:// or https://")
    );

    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.pem");
    std::fs::write(&bad, "not a certificate").unwrap();
    let error = with(TransportOptions {
        proxy_url: None,
        ca_cert_path: Some(bad.display().to_string()),
    });
    assert!(
        error
            .err()
            .unwrap()
            .to_string()
            .contains("Invalid PEM CA certificate")
    );
}

#[test]
fn replacing_the_certificate_file_forces_a_new_transport() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ca.pem");
    std::fs::write(&path, CERT_A).unwrap();
    let profile = Profile {
        transport: TransportOptions {
            proxy_url: None,
            ca_cert_path: Some(path.display().to_string()),
        },
        ..Profile::default()
    };
    let endpoint = Endpoint::new(profile.clone()).unwrap();
    assert!(endpoint.can_reuse_transport(&profile));
    std::fs::write(&path, CERT_B).unwrap();
    assert!(
        !endpoint.can_reuse_transport(&profile),
        "same path, new bytes"
    );
    std::fs::remove_file(&path).unwrap();
    assert!(
        !endpoint.can_reuse_transport(&profile),
        "an unreadable file is not reusable"
    );
}

#[tokio::test]
async fn discovery_lists_what_each_chosen_profile_serves_and_falls_back_to_its_configured_model() {
    let live = Server::start(|request| {
        if request.target == "/v1/models" {
            Reply::json(
                &json!({"object": "list", "data": [{"id": "qwen-live", "context_length": 65536}]}),
            )
        } else {
            Reply::not_found()
        }
    })
    .await;
    let gemini = Server::start(|_| {
        Reply::json(&json!({"models": [{"name": "models/gemini-2.5-pro", "inputTokenLimit": 1000, "outputTokenLimit": 500}]}))
    })
    .await;
    let local = Profile {
        base_url: live.url("/v1"),
        model: "qwen-cold".into(),
        context_tokens: Some(32_768),
        max_output_tokens: 8_192,
        ..Profile::default()
    };
    let cloud = profile(Api::Gemini, &gemini, "/v1beta", "gemini-2.5-pro", "k");
    let dead = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        Profile {
            api: Api::OpenAiResponses,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            model: "o3".into(),
            context_tokens: Some(200_000),
            max_output_tokens: 32_768,
            ..Profile::default()
        }
    };

    let catalog =
        discover_profile_models(&[("local", &local), ("cloud", &cloud), ("offline", &dead)]).await;
    let entry = |profile: &str, model: &str| {
        catalog
            .models
            .iter()
            .find(|m| m.profile == profile && m.model == model)
            .unwrap_or_else(|| panic!("{profile}/{model} listed: {:?}", catalog.models))
    };
    // The profile's window is a ceiling on what the server lists.
    assert_eq!(entry("local", "qwen-live").context_tokens, Some(32_768));
    // The profile's own model is always offered, listed or not.
    assert_eq!(entry("local", "qwen-cold").context_tokens, Some(32_768));
    assert_eq!(
        entry("cloud", "gemini-2.5-pro").max_output_tokens,
        Some(500)
    );
    assert_eq!(entry("offline", "o3").context_tokens, Some(200_000));
    assert_eq!(catalog.warnings.len(), 1);
    assert!(
        catalog.warnings[0].starts_with("profile 'offline'"),
        "{:?}",
        catalog.warnings
    );
    // Only the profiles passed in are asked: nothing else was contacted.
    assert!(discover_profile_models(&[]).await.models.is_empty());
}

#[tokio::test]
async fn only_a_failure_another_attempt_could_cure_is_transient_once_attempts_run_out() {
    for (status, transient) in [
        (503u16, true),
        (429, true),
        (400, false),
        (401, false),
        (404, false),
    ] {
        let server = Server::start(move |_| Reply {
            status,
            content_type: "application/json",
            body: r#"{"error":{"message":"no"}}"#.into(),
        })
        .await;
        let mut profile = profile(Api::OpenAi, &server, "/v1", "m", "sk-test");
        profile.max_attempts = 2;
        let endpoint = Endpoint::new(profile).unwrap();
        let error = endpoint
            .complete(&[user("hi")], &[], &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(
            error.is::<TransientFailure>(),
            transient,
            "HTTP {status}: {error:#}"
        );
        assert!(error.to_string().contains(&status.to_string()), "{error:#}");
    }
}

fn answer(text: &str) -> Reply {
    Reply::json(&json!({"choices": [{"index": 0, "finish_reason": "stop",
        "message": {"role": "assistant", "content": text}}]}))
}

/// The outcome of asking `endpoint`, and why each retry was made.
async fn ask(endpoint: &Endpoint) -> (anyhow::Result<Message>, Vec<String>) {
    let mut retries = Vec::new();
    let outcome = endpoint
        .complete(&[user("hi")], &tools(), &mut |event| {
            if let Event::Retry { reason, .. } = event {
                retries.push(reason);
            }
        })
        .await;
    (outcome, retries)
}

/// A server that needs longer than the deadline needs it every time: asked
/// again with the same one, it is cut off at the same place. The second reply
/// comes at once, so a slow test machine cannot use up the longer deadline.
#[tokio::test]
async fn a_reply_that_timed_out_is_given_longer_the_next_time() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let server = Server::start_slow(move |_| {
        let delay = match calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
            0 => std::time::Duration::from_secs(60),
            _ => std::time::Duration::ZERO,
        };
        (delay, answer("done"))
    })
    .await;
    let mut profile = profile(Api::OpenAi, &server, "/v1", "m", "sk-test");
    profile.stream = false;
    profile.idle_timeout_secs = 1;
    profile.request_timeout_secs = 60;
    profile.max_attempts = 2;
    let (outcome, retries) = ask(&Endpoint::new(profile).unwrap()).await;
    assert_eq!(outcome.unwrap().content.as_deref(), Some("done"));
    assert_eq!(
        retries,
        [
            "Timed out: the server sent nothing for 1s. Allowing 2s of silence and 120s in all this time"
        ]
    );
}

/// Once the deadline has grown as far as it goes, the same wait is not repeated
/// for the attempts left. The failure stays one a fallback can take over from.
#[tokio::test]
async fn a_reply_that_cannot_be_given_longer_is_not_waited_for_again() {
    let server =
        Server::start_slow(|_| (std::time::Duration::from_secs(60), answer("too late"))).await;
    let mut profile = profile(Api::OpenAi, &server, "/v1", "m", "sk-test");
    profile.stream = false;
    profile.idle_timeout_secs = 1;
    profile.request_timeout_secs = 3600;
    profile.max_attempts = 5;
    let (outcome, retries) = ask(&Endpoint::new(profile).unwrap()).await;
    let error = outcome.unwrap_err();
    assert!(error.is::<TransientFailure>(), "{error:#}");
    let error = error.to_string();
    assert!(error.contains("sent nothing for 2s"), "{error}");
    assert!(error.contains("attempt 2/5"), "{error}");
    assert_eq!(retries.len(), 1, "{retries:?}");
    assert_eq!(server.requests().len(), 2);
}

/// Five tries at a server that was away for a minute each gave up after the
/// same ten seconds, and the turn was lost. Each now waits longer than the
/// last. The listener takes the connection and never finishes the TLS
/// handshake, which is part of connecting.
#[tokio::test]
async fn a_connection_that_timed_out_is_given_longer_the_next_time() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let held = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let endpoint = Endpoint::new(Profile {
        base_url: format!("https://{addr}/v1"),
        model: "m".into(),
        stream: false,
        connect_timeout_secs: 1,
        max_attempts: 2,
        ..Profile::default()
    })
    .unwrap();
    let (outcome, retries) = ask(&endpoint).await;
    held.abort();
    let error = outcome.unwrap_err();
    assert!(error.is::<TransientFailure>(), "{error:#}");
    assert!(error.to_string().contains("within 2s"), "{error:#}");
    assert!(!error.to_string().contains("127.0.0.1"), "{error:#}");
    assert_eq!(
        retries,
        ["Connection timed out: the server did not answer within 1s. Allowing 2s this time"]
    );
}

/// A server that is busy or failing is not cured by another request: the same
/// one goes out again after the wait.
#[tokio::test]
async fn a_busy_server_is_sent_the_same_request_again() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let server =
        Server::start(
            move |_| match calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                0 => Reply {
                    status: 429,
                    content_type: "application/json",
                    body: r#"{"error":{"message":"model switch is on cooldown"}}"#.into(),
                },
                _ => answer("done"),
            },
        )
        .await;
    let mut profile = profile(Api::OpenAi, &server, "/v1", "m", "sk-test");
    profile.stream = false;
    profile.max_attempts = 2;
    let (outcome, retries) = ask(&Endpoint::new(profile).unwrap()).await;
    outcome.unwrap();
    assert_eq!(retries.len(), 1, "{retries:?}");
    let requests = server.requests();
    assert_eq!(requests[0].body, requests[1].body);
}

/// Every retry of a reply that could not be used differs from the request
/// before it, and says what was wrong. Thinking stays on: it was not at fault.
#[tokio::test]
async fn empty_and_malformed_replies_are_asked_for_again_with_what_was_wrong() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let server = Server::start(move |_| {
        let message = match calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
            0 | 1 => json!({"role": "assistant", "content": null}),
            2 => json!({"role": "assistant", "content": null, "tool_calls": [{
                "id": "c1", "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\": \"a"}}]}),
            _ => return answer("done"),
        };
        Reply::json(&json!({"choices": [
            {"index": 0, "finish_reason": "stop", "message": message}]}))
    })
    .await;
    let mut profile = profile(Api::OpenAi, &server, "/v1", "m", "sk-test");
    profile.stream = false;
    profile.max_attempts = 4;
    let (outcome, retries) = ask(&Endpoint::new(profile).unwrap()).await;
    assert_eq!(outcome.unwrap().content.as_deref(), Some("done"));
    for (retry, ending) in retries.iter().zip([
        "Asking it to answer",
        "Asking it to answer",
        "Asking it to make the call again",
    ]) {
        assert!(retry.ends_with(ending), "{retries:?}");
    }

    let bodies: Vec<Value> = server.requests().iter().map(|r| r.json()).collect();
    assert_eq!(bodies.len(), 4);
    let notes: Vec<&str> = bodies[1..]
        .iter()
        .map(|body| {
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 2, "one note, never a pile of them");
            assert_eq!(messages[0], bodies[0]["messages"][0]);
            assert_eq!(
                body["chat_template_kwargs"],
                bodies[0]["chat_template_kwargs"]
            );
            messages[1]["content"].as_str().unwrap()
        })
        .collect();
    assert!(notes[0].contains("Your last reply was empty"), "{notes:?}");
    assert!(
        notes[1].contains("Your last 2 replies were discarded"),
        "{notes:?}"
    );
    assert!(
        notes[2].contains("(read_file: incomplete or invalid JSON"),
        "{notes:?}"
    );
    assert!(notes[2].contains("make the call again"), "{notes:?}");
}

/// A local reasoning model that thinks and stops, with no answer and no tool
/// call, does the same again when asked the same way: a session lost its turn
/// to five such replies in a row. The retry tells it to act on what it worked
/// out, with thinking off for that response only.
#[tokio::test]
async fn a_reply_of_only_reasoning_is_not_asked_for_again_unchanged() {
    let thought = format!("{}Now write judge.rs.", "é long design. ".repeat(600));
    let sent = thought.clone();
    let server = Server::start(move |request| {
        if request.target.starts_with("/props") {
            return Reply::json(
                &json!({"total_slots": 1, "default_generation_settings": {"n_ctx": 32768}}),
            );
        }
        let body = request.json();
        let delta = if body["chat_template_kwargs"]["enable_thinking"] == json!(false) {
            json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\":\"a\"}"}}]})
        } else {
            json!({"reasoning_content": sent})
        };
        Reply::sse(&[
            json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ])
    })
    .await;
    let mut profile = profile(Api::OpenAi, &server, "/v1", "qwen", "sk-test");
    profile.max_attempts = 5;
    profile.extra_body.insert(
        "chat_template_kwargs".into(),
        json!({"enable_thinking": true, "preserve_thinking": false}),
    );
    let endpoint = Endpoint::new(profile).unwrap();

    let history = [user("implement")];
    let (reply, events) = complete(&endpoint, &history).await;
    assert_eq!(reply.tool_calls[0].function.name, "read_file");
    let retries: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Retry { reason, .. } => Some(reason.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(retries.len(), 1, "{retries:?}");
    assert!(retries[0].contains("only reasoning"), "{retries:?}");

    // The next response starts from the profile again: thinking is on.
    complete(&endpoint, &history).await;
    let bodies: Vec<Value> = server
        .requests()
        .iter()
        .filter(|request| request.target.ends_with("/chat/completions"))
        .map(|request| request.json())
        .collect();
    assert_eq!(bodies.len(), 4);
    assert_eq!(bodies[0], bodies[2]);
    assert_eq!(bodies[0]["chat_template_kwargs"]["enable_thinking"], true);
    assert_eq!(
        bodies[1]["chat_template_kwargs"]["preserve_thinking"],
        false
    );
    assert_eq!(bodies[1]["tools"], bodies[0]["tools"]);
    let note = bodies[1]["messages"][1]["content"].as_str().unwrap();
    assert!(note.contains("make the next tool call"), "{note}");
    assert!(note.ends_with("Now write judge.rs."), "{note}");
    assert!(
        note.len() < 4_000,
        "only the end is carried: {}",
        note.len()
    );
}

#[tokio::test]
async fn reasoning_only_retry_omits_tool_prompt_when_tools_disabled_or_none() {
    for (tools_enabled, tool_choice) in [(false, ToolChoice::Auto), (true, ToolChoice::None)] {
        let server = Server::start(|request| {
            let body = request.json();
            let first = body["messages"].as_array().is_some_and(|m| m.len() == 1);
            let delta = if first {
                json!({"reasoning_content": "settled on final answer"})
            } else {
                json!({"content": "final answer"})
            };
            Reply::sse(&[
                json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]}),
                json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
            ])
        })
        .await;
        let mut profile = profile(Api::OpenAi, &server, "/v1", "qwen", "sk-test");
        profile.max_attempts = 2;
        profile.tools = tools_enabled;
        let endpoint = Endpoint::new(profile.clone()).unwrap();
        let mut runtime = builder_config::SessionRuntimeConfig::from_profile(&profile);
        runtime.tool_choice = tool_choice;

        let reply = endpoint
            .complete_with_runtime(&runtime, &[user("summarize")], &tools(), 512, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("final answer"));
        let bodies: Vec<Value> = server
            .requests()
            .iter()
            .filter(|request| request.target.ends_with("/chat/completions"))
            .map(|request| request.json())
            .collect();
        assert_eq!(bodies.len(), 2);
        let note = bodies[1]["messages"][1]["content"].as_str().unwrap();
        assert!(note.contains("give your answer"), "{note}");
        assert!(!note.contains("make the next tool call"), "{note}");
    }
}

/// A model whose reasoning was cut off answered with an error body it made up,
/// and the turn ended as complete with most of its work undone.
#[tokio::test]
async fn an_error_message_as_the_answer_is_questioned_once() {
    const ERROR: &str =
        r#"{"message":"Too many tokens per request, please reduce the task size."}"#;
    for repeats in [false, true] {
        let server = Server::start(move |request| {
            let asked_again = request
                .json()
                .to_string()
                .contains("only an error message (Too many tokens per request");
            let delta = if asked_again && !repeats {
                json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                    "function": {"name": "read_file", "arguments": "{\"path\":\"a\"}"}}]})
            } else {
                json!({"reasoning_content": "Next, write checks.py.", "content": ERROR})
            };
            Reply::sse(&[
                json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]}),
                json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
            ])
        })
        .await;
        let mut profile = profile(Api::OpenAi, &server, "/v1", "qwen", "sk-test");
        profile.max_attempts = 5;
        let endpoint = Endpoint::new(profile).unwrap();
        let chats = || -> Vec<Value> {
            let requests = server.requests();
            let chats = requests
                .iter()
                .filter(|request| request.target.ends_with("/chat/completions"));
            chats.map(|request| request.json()).collect()
        };

        let (reply, events) = complete(&endpoint, &[user("implement")]).await;
        let sent = chats();
        assert_eq!(sent.len(), 2, "asked about once, never more");
        let note = sent[1]["messages"][1]["content"].as_str().unwrap();
        assert!(note.ends_with("Next, write checks.py."), "{note}");
        assert!(events.iter().any(|event| matches!(event,
            Event::Retry { reason, .. } if reason.contains("error message instead of an answer"))));
        if repeats {
            assert_eq!(reply.content.as_deref(), Some(ERROR));
        } else {
            assert_eq!(reply.tool_calls[0].function.name, "read_file");
        }

        // Without tools there is no work to carry on with: it is the answer.
        let reply = endpoint
            .complete(&[user("show the body")], &[], &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some(ERROR));
        assert_eq!(chats().len(), 3);

        // Structured JSON mode and tool_choice=none also accept it unchanged.
        let reply = endpoint
            .complete_json(&[user("show the body")], 512, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some(ERROR));
        assert_eq!(chats().len(), 4);
    }
}

fn with_picture() -> Message {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend([0, 0, 0, 4, 0, 0, 0, 3, 8, 6, 0, 0, 0]);
    let mut image = builder_core::domain::image::ImageRef::describe("shot.png", &png).unwrap();
    image.data = Some(std::sync::Arc::new(png));
    user("what is this?").with_images(vec![image])
}

/// What an error looks like on the wire, through each protocol's own parsing.
#[tokio::test]
async fn a_server_that_cannot_see_is_told_apart_from_one_that_dislikes_a_picture() {
    let openai = |message: &str| json!({"error": {"message": message}}).to_string();
    let anthropic = |message: &str| {
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}})
            .to_string()
    };
    // (api, status, body, a refusal of images?)
    let cases = [
        (
            Api::OpenAi,
            400,
            openai("Invalid content type. image_url is only supported by certain models."),
            true,
        ),
        (
            Api::OpenAi,
            400,
            openai("unknown variant `image_url`, expected `text`"),
            true,
        ),
        (
            Api::OpenAi,
            400,
            openai("At most 0 image(s) may be provided in one request."),
            true,
        ),
        (
            Api::OpenAi,
            500,
            openai(
                "image input is not supported - hint: if this is unexpected, you may need to provide the mmproj",
            ),
            true,
        ),
        (
            Api::OpenAi,
            500,
            openai("this model is missing data required for image input"),
            true,
        ),
        (
            Api::OpenAi,
            501,
            openai("image input is not supported"),
            true,
        ),
        (
            Api::OpenAiResponses,
            400,
            openai("This model does not support image input"),
            true,
        ),
        (
            Api::Anthropic,
            400,
            anthropic("This model does not support vision"),
            true,
        ),
        // The model sees; this request is too big, or a picture is bad.
        (Api::Anthropic, 413, anthropic("request_too_large"), false),
        (
            Api::Anthropic,
            400,
            anthropic("image exceeds 5 MB maximum: 7340032 bytes"),
            false,
        ),
        (
            Api::OpenAi,
            400,
            openai("Too many images in request: at most 20 images may be provided"),
            false,
        ),
        (Api::OpenAi, 413, openai("Request entity too large"), false),
        (
            Api::OpenAi,
            400,
            openai("ZeroDivisionError: division by zero"),
            false,
        ),
        (
            Api::OpenAi,
            400,
            openai("Invalid revision for model"),
            false,
        ),
    ];
    for (api, status, body, refused) in cases {
        let body_text = body.clone();
        let server = Server::start(move |_| Reply {
            status,
            content_type: "application/json",
            body: body_text.clone(),
        })
        .await;
        let mut profile = profile(api, &server, "/v1", "m", "k");
        // A 500 is retryable by status: a refusal must not wait out backoff.
        profile.max_attempts = 3;
        let endpoint = Endpoint::new(profile).unwrap();
        let error = endpoint
            .complete(&[with_picture()], &tools(), &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(
            error.is::<builder_provider::ImagesRejected>(),
            refused,
            "{api:?} {status} {body}: {error}"
        );
        if refused || status == 400 || status == 413 {
            // Capability probes are GETs; the completion is the one POST.
            let completions = server
                .requests()
                .iter()
                .filter(|request| request.method == "POST")
                .count();
            assert_eq!(completions, 1, "{status} {body} was retried");
        }
    }
}

#[tokio::test]
async fn an_image_refusal_needs_images_in_the_request() {
    let server = Server::start(|_| Reply {
        status: 400,
        content_type: "application/json",
        body: json!({"error": {"message": "image input is not supported"}}).to_string(),
    })
    .await;
    let endpoint = Endpoint::new(profile(Api::OpenAi, &server, "/v1", "m", "k")).unwrap();
    let error = endpoint
        .complete(&[user("hi")], &tools(), &mut |_| {})
        .await
        .unwrap_err();
    assert!(!error.is::<builder_provider::ImagesRejected>());
}
