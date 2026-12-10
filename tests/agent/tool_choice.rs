//! A forced conclusion asks the server not to call tools with `tool_choice`;
//! a server that rejects that optional field must not lose the response.
use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post};
use builder_core::{
    config::{Profile, SessionRuntimeConfig, ToolChoice},
    domain::protocol::{Message, Role},
};
use builder_provider::{Endpoint, Provider};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

#[derive(Clone, Default)]
struct Mock {
    replies: Arc<Mutex<VecDeque<(StatusCode, String)>>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

fn sse(text: &str) -> (StatusCode, String) {
    let delta = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]});
    let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
    (
        StatusCode::OK,
        format!("data: {delta}\n\ndata: {finish}\n\ndata: [DONE]\n\n"),
    )
}

async fn start(replies: Vec<(StatusCode, String)>) -> (Mock, Profile) {
    let mock = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Default::default(),
    };
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(mock): State<Mock>, Json(body): Json<Value>| async move {
                    mock.requests.lock().unwrap().push(body);
                    let (status, body) = mock
                        .replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or((StatusCode::INTERNAL_SERVER_ERROR, "{}".into()));
                    (status, [("content-type", "text/event-stream")], body).into_response()
                },
            ),
        )
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let profile = Profile {
        base_url: format!("http://{address}/v1"),
        model: "test-model".into(),
        tools: true,
        ..Profile::default()
    };
    (mock, profile)
}

/// One request with `tool_choice: none` against a server answering `replies`.
async fn conclude(replies: Vec<(StatusCode, String)>) -> (Mock, anyhow::Result<Message>) {
    let (mock, profile) = start(replies).await;
    let endpoint = Endpoint::new(profile.clone()).unwrap();
    let mut runtime = SessionRuntimeConfig::from_profile(&profile);
    runtime.tool_choice = ToolChoice::None;
    let tools = vec![
        json!({"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}),
    ];
    let result = endpoint
        .complete_with_runtime(
            &runtime,
            &[Message::text(Role::User, "conclude")],
            &tools,
            256,
            &mut |_| {},
        )
        .await;
    (mock, result)
}

#[tokio::test]
async fn only_a_bad_request_or_an_unprocessable_one_blames_tool_choice() {
    let message = json!({"error": {"message": "tool_choice is not accepted"}}).to_string();
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
        StatusCode::PAYLOAD_TOO_LARGE,
    ] {
        let (mock, result) = conclude(vec![(status, message.clone()), sse("never")]).await;
        assert!(result.is_err(), "{status} must fail the request");
        assert_eq!(
            mock.requests.lock().unwrap().len(),
            1,
            "{status} says nothing about tool_choice"
        );
    }
    let (mock, result) = conclude(vec![
        (StatusCode::UNPROCESSABLE_ENTITY, message),
        sse("accepted"),
    ])
    .await;
    assert_eq!(result.unwrap().content.as_deref(), Some("accepted"));
    assert!(
        mock.requests.lock().unwrap()[1]
            .get("tool_choice")
            .is_none()
    );
}

#[tokio::test]
async fn a_server_that_rejects_tool_choice_gets_the_request_without_it_and_is_remembered() {
    let rejection = (
        StatusCode::BAD_REQUEST,
        json!({"error": {"message": "Unrecognized request argument supplied: tool_choice"}})
            .to_string(),
    );
    let (mock, profile) = start(vec![rejection, sse("one"), sse("two")]).await;
    let endpoint = Endpoint::new(profile.clone()).unwrap();
    let mut runtime = SessionRuntimeConfig::from_profile(&profile);
    runtime.tool_choice = ToolChoice::None;
    let tools = vec![
        json!({"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}),
    ];
    let messages = [Message::text(Role::User, "conclude")];
    for expected in ["one", "two"] {
        let reply = endpoint
            .complete_with_runtime(&runtime, &messages, &tools, 256, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some(expected));
    }
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["tool_choice"], "none");
    assert!(
        requests[1].get("tool_choice").is_none(),
        "retried without it"
    );
    assert!(requests[2].get("tool_choice").is_none(), "and remembered");
    assert_eq!(requests[1]["tools"], requests[0]["tools"]);
}

#[tokio::test]
async fn an_unrelated_rejection_is_not_blamed_on_tool_choice() {
    let rejection = (
        StatusCode::BAD_REQUEST,
        json!({"error": {"message": "model not found"}}).to_string(),
    );
    let (mock, profile) = start(vec![rejection]).await;
    let endpoint = Endpoint::new(profile.clone()).unwrap();
    let mut runtime = SessionRuntimeConfig::from_profile(&profile);
    runtime.tool_choice = ToolChoice::None;
    let tools = vec![
        json!({"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}),
    ];
    let error = endpoint
        .complete_with_runtime(
            &runtime,
            &[Message::text(Role::User, "x")],
            &tools,
            256,
            &mut |_| {},
        )
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("model not found"),
        "{error:#}"
    );
    assert_eq!(mock.requests.lock().unwrap().len(), 1, "no second attempt");
}
