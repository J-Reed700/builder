//! Remote host API for background subagents: listing running and finished
//! tasks (`/tasks`), stopping a running subagent, sending follow-up messages
//! to a child session, and bridging subagent approvals & completion turns.

mod pump;
mod routes;

pub(super) use pump::{
    DeliverySlots, SubagentApprovalPending, SubagentApprovalView, ensure_background_pump,
    try_answer_approval,
};
pub(super) use routes::router;

#[cfg(test)]
mod tests {
    use super::pump::{DELIVERY_RETRY, Delivery, DeliverySlots, dispatch_completions};
    use crate::remote::{RemoteControl, RemoteOptions, execution, locked};
    use axum::http::StatusCode;
    use builder_app::agent::ApprovalMode;
    use builder_core::domain::{
        session::{ChatListRepository, SessionRepository},
        subagent::SubagentRepository,
    };
    use builder_store::Store;
    use serde_json::json;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    #[test]
    fn a_delivery_that_panics_frees_its_chat_for_the_next_one() {
        let home = tempfile::tempdir().unwrap();
        let control = RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: home.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        })
        .unwrap();
        let shared = control.shared.clone();
        assert!(locked(&shared.delivering).begin("chat", Instant::now()));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _delivery = Delivery::for_test(Arc::clone(&shared), "chat", vec!["child".into()]);
            panic!("the delivery panicked");
        }));
        assert!(panicked.is_err());
        assert!(locked(&shared.delivering).begin("chat", Instant::now()));
    }

    #[tokio::test]
    async fn message_subagent_loads_config_home_and_enforces_admission_and_status_codes() {
        use axum::body::Body;
        use axum::http::Request;
        use builder_core::domain::subagent::{
            SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentStartMeta, SubagentStatus,
        };
        use tower::ServiceExt;

        let data_home = tempfile::tempdir().unwrap();
        let config_home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();

        let mut config = builder_config::Config::default();
        let mut custom = config.profiles["local"].clone();
        custom.model = "custom-config-model".into();
        config.profiles.insert("custom".into(), custom);
        let mut embed = config.profiles["local"].clone();
        embed.roles = vec![builder_config::ModelRole::Embed];
        config.profiles.insert("embed".into(), embed);
        config.save(config_home.path()).unwrap();

        let control = RemoteControl::new(RemoteOptions {
            home: data_home.path().into(),
            config_home: config_home.path().into(),
            workspace: workspace.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        })
        .unwrap();
        let token = control.token().to_owned();
        let app = control.router();

        let mut store = Store::open(data_home.path()).unwrap();
        let parent_ok = store
            .create("hi", "custom", workspace.path(), "system")
            .unwrap();
        let parent_archived = store
            .create("archived", "custom", workspace.path(), "system")
            .unwrap();
        store.archive_chat(&parent_archived, true).unwrap();
        let parent_embed = store
            .create("embed", "embed", workspace.path(), "system")
            .unwrap();

        let register_child = |store: &mut Store, parent_id: &str, call_id: &str| -> String {
            let child_id = store
                .create_subagent(parent_id, call_id, "helper", "system")
                .unwrap();
            store
                .record_subagent_start(
                    &child_id,
                    &SubagentStartMeta {
                        description: "helper",
                        model: "custom-config-model",
                        isolation: SubagentIsolation::ReadOnly,
                        mode: SubagentMode::Background,
                        context_window: None,
                    },
                )
                .unwrap();
            store
                .finish_subagent(
                    &child_id,
                    &SubagentFinishMeta {
                        status: SubagentStatus::Completed,
                        actions: 1,
                        context_used: 0,
                        context_window: None,
                        total_tokens: 0,
                        elapsed_ms: 10,
                        summary: Some("done"),
                        error: None,
                        report: None,
                    },
                )
                .unwrap();
            child_id
        };
        let child_ok = register_child(&mut store, &parent_ok, "call-ok");
        let child_archived = register_child(&mut store, &parent_archived, "call-arch");
        let child_embed = register_child(&mut store, &parent_embed, "call-embed");

        let send = |parent: &str, child: &str, message: String| {
            let app = app.clone();
            let token = token.clone();
            let uri = format!("/api/sessions/{parent}/subagents/{child}/message");
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("x-buildog-token", token)
                    .header("origin", "http://127.0.0.1:7432")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"message": message}).to_string()))
                    .unwrap();
                app.oneshot(req).await.unwrap().status()
            }
        };

        assert_eq!(
            send(&parent_ok, &child_ok, "   ".into()).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            send(
                &parent_ok,
                &child_ok,
                "a".repeat(execution::MAX_PROMPT_BYTES + 1)
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            send("missing", &child_ok, "hi".into()).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&parent_ok, "missing", "hi".into()).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&parent_ok, &child_archived, "hi".into()).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&parent_archived, &child_archived, "hi".into()).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(&parent_embed, &child_embed, "hi".into()).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(&parent_ok, &child_ok, "follow up".into()).await,
            StatusCode::OK
        );
        control
            .shared
            .closing
            .store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(
            send(&parent_ok, &child_ok, "during shutdown".into()).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        control.shutdown().await;
    }

    #[tokio::test]
    async fn get_subagents_is_read_only_and_explicit_recover_marks_orphaned_tasks() {
        use axum::body::Body;
        use axum::http::Request;
        use builder_core::domain::subagent::{
            SubagentIsolation, SubagentMode, SubagentStartMeta, SubagentStatus,
        };
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let control = RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        })
        .unwrap();
        let token = control.token().to_owned();
        let app = control.router();

        let mut store = Store::open(home.path()).unwrap();
        let parent = store
            .create("hi", "local", workspace.path(), "system")
            .unwrap();
        let child = store
            .create_subagent(&parent, "call-orphan", "orphan", "system")
            .unwrap();
        store
            .record_subagent_start(
                &child,
                &SubagentStartMeta {
                    description: "orphan",
                    model: "local-model",
                    isolation: SubagentIsolation::ReadOnly,
                    mode: SubagentMode::Background,
                    context_window: None,
                },
            )
            .unwrap();

        let get_req = Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{parent}/subagents"))
            .header("x-buildog-token", &token)
            .header("origin", "http://127.0.0.1:7432")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(get_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            store.subagent(&child).unwrap().unwrap().status,
            SubagentStatus::Running
        );
        assert!(
            control
                .shared
                .subagents
                .parents_awaiting_delivery()
                .is_empty()
        );

        let recover_req = Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{parent}/subagents/recover"))
            .header("x-buildog-token", &token)
            .header("origin", "http://127.0.0.1:7432")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(recover_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            store.subagent(&child).unwrap().unwrap().status,
            SubagentStatus::Failed
        );
        control.shutdown().await;
    }

    fn host_with_a_queued_report(
        home: &std::path::Path,
        workspace: &std::path::Path,
    ) -> (RemoteControl, Store, String) {
        use builder_core::domain::subagent::{
            SavedReport, SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentStartMeta,
            SubagentStatus,
        };

        let control = RemoteControl::new(RemoteOptions {
            home: home.into(),
            config_home: home.into(),
            workspace: workspace.into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        })
        .unwrap();
        let _ = control.shared.shutdown_tx.send(true);

        let mut store = Store::open(home).unwrap();
        let parent = store.create("hi", "local", workspace, "system").unwrap();
        let child = store
            .create_subagent(&parent, "call-done", "done", "system")
            .unwrap();
        store
            .record_subagent_start(
                &child,
                &SubagentStartMeta {
                    description: "done",
                    model: "local-model",
                    isolation: SubagentIsolation::ReadOnly,
                    mode: SubagentMode::Background,
                    context_window: None,
                },
            )
            .unwrap();
        store
            .finish_subagent(
                &child,
                &SubagentFinishMeta {
                    status: SubagentStatus::Completed,
                    actions: 1,
                    context_used: 0,
                    context_window: None,
                    total_tokens: 0,
                    elapsed_ms: 5,
                    summary: Some("finished"),
                    error: None,
                    report: Some(SavedReport {
                        text: "report body",
                        delivered: false,
                    }),
                },
            )
            .unwrap();
        assert_eq!(
            control
                .shared
                .subagents
                .recover(&mut store, &parent)
                .unwrap(),
            1
        );
        (control, store, parent)
    }

    #[tokio::test]
    async fn get_status_is_read_only_and_does_not_dispatch_deliveries() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let (control, _store, parent) = host_with_a_queued_report(home.path(), workspace.path());
        let token = control.token().to_owned();
        let app = control.router();
        let version_before = control.shared.subagents.version();

        let req = Request::builder()
            .method("GET")
            .uri("/api/status")
            .header("x-buildog-token", &token)
            .header("origin", "http://127.0.0.1:7432")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(control.shared.subagents.version(), version_before);
        assert_eq!(
            control.shared.subagents.parents_awaiting_delivery(),
            vec![parent]
        );
        assert!(locked(&control.shared.delivering).under_way_is_empty());
        control.shutdown().await;
    }

    #[tokio::test]
    async fn a_report_for_an_archived_chat_waits_without_being_tried_again_at_once() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let (control, mut store, parent) = host_with_a_queued_report(home.path(), workspace.path());
        store.archive_chat(&parent, true).unwrap();

        dispatch_completions(&control.shared);
        assert!(locked(&control.shared.delivering).contains_under_way(&parent));
        tokio::time::timeout(Duration::from_secs(20), async {
            while !locked(&control.shared.delivering).under_way_is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            control.shared.subagents.parents_awaiting_delivery(),
            vec![parent.clone()],
            "the report stays queued"
        );
        let retry_at = locked(&control.shared.delivering)
            .retry_at_for(&parent)
            .unwrap();
        assert!(retry_at <= Instant::now() + DELIVERY_RETRY);
        assert!(
            !locked(&control.shared.delivering).begin(&parent, retry_at - Duration::from_millis(1))
        );
        assert!(locked(&control.shared.delivering).begin(&parent, retry_at));
        control.shutdown().await;
    }

    #[test]
    fn delivery_slots_hold_one_delivery_a_chat_and_forget_retries_no_longer_needed() {
        let now = Instant::now();
        let mut slots = DeliverySlots::default();
        assert!(slots.begin("chat", now));
        assert!(!slots.begin("chat", now), "one delivery at a time");
        slots.end("chat", None);
        assert!(slots.begin("chat", now), "a finished delivery frees it");

        let later = now + DELIVERY_RETRY;
        slots.end("chat", Some(later));
        assert!(!slots.begin("chat", now));
        assert!(slots.begin("other", now), "only the refusing chat waits");
        slots.forget_all_but(&["chat".into()]);
        assert!(!slots.begin("chat", now));
        slots.forget_all_but(&[]);
        assert!(slots.begin("chat", now), "its reports were taken since");
    }

    #[tokio::test]
    async fn subagent_messages_route_returns_tool_calls_reasoning_and_paginates() {
        use axum::{body::Body, http::Request};
        use builder_core::domain::{
            protocol::{Function, Message, Role, ToolCall},
            session::JournalRepository,
        };
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let control = RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        })
        .unwrap();
        let token = control.token().to_owned();
        let app = control.router();

        let mut store = Store::open(home.path()).unwrap();
        let parent = store
            .create("parent", "local", workspace.path(), "system")
            .unwrap();
        let other_parent = store
            .create("other", "local", workspace.path(), "system")
            .unwrap();
        let child = store
            .create_subagent(&parent, "call-1", "inspect code", "system")
            .unwrap();
        store
            .append(&child, &Message::text(Role::User, "Check src/lib.rs"))
            .unwrap();
        store
            .append(
                &child,
                &Message {
                    role: Role::Assistant,
                    content: Some("Reading now".into()),
                    reasoning: Some("Inspecting lib.rs first".into()),
                    tool_calls: vec![ToolCall {
                        id: "tc-1".into(),
                        kind: "function".into(),
                        function: Function {
                            name: "read_file".into(),
                            arguments: r#"{"path":"src/lib.rs"}"#.into(),
                        },
                    }],
                    tool_call_id: None,
                    provider_state: None,
                    images: vec![],
                },
            )
            .unwrap();
        store
            .append(&child, &Message::tool("tc-1", "pub fn main() {}".into()))
            .unwrap();

        let req = Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{parent}/subagents/{child}/messages"))
            .header("x-buildog-token", &token)
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 65536).await.unwrap())
                .unwrap();
        let entries = body["entries"].as_array().unwrap();
        let assistant = entries
            .iter()
            .find(|e| e["message"]["role"] == "assistant")
            .unwrap();
        assert_eq!(assistant["message"]["reasoning"], "Inspecting lib.rs first");
        assert_eq!(
            assistant["message"]["tool_calls"][0]["function"]["name"],
            "read_file"
        );
        assert!(!assistant["call_summaries"].as_array().unwrap().is_empty());
        let tool = entries
            .iter()
            .find(|e| e["message"]["role"] == "tool")
            .unwrap();
        assert_eq!(tool["tool_outcome"], "ok");

        // Optional `before` pagination returns strictly older entries.
        let tool_seq = tool["seq"].as_i64().unwrap();
        let paged_req = Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{parent}/subagents/{child}/messages?before={tool_seq}"
            ))
            .header("x-buildog-token", &token)
            .body(Body::empty())
            .unwrap();
        let paged_resp = app.clone().oneshot(paged_req).await.unwrap();
        assert_eq!(paged_resp.status(), StatusCode::OK);
        let paged_body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(paged_resp.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            paged_body["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["seq"].as_i64().unwrap() < tool_seq)
        );

        // Cross-parent access is denied with 404.
        let wrong_parent = Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{other_parent}/subagents/{child}/messages"
            ))
            .header("x-buildog-token", &token)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(wrong_parent).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        control.shutdown().await;
    }
}
