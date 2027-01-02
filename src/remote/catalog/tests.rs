use super::{
    mutations::{ChatChange, apply, escalate},
    queries::override_schema_value,
};
use crate::remote::{RemoteControl, RemoteOptions, session::model_on};
use axum::http::StatusCode;
use builder_app::agent::{
    ApprovalMode,
    permissions::{ApprovalChoice, PolicyDecision},
};
use builder_config::{Config, ProfileOverrides, RoleTarget, SessionProfileRepository};
use builder_core::domain::session::SessionRepository;
use builder_store::Store;
use builder_tools::Action;

struct Fixture {
    _home: tempfile::TempDir,
    _workspace: tempfile::TempDir,
    control: RemoteControl,
    store: Store,
    id: String,
}

/// `local` has a reviewer: the profile `cloud` (another endpoint) or, when
/// `same_endpoint`, a bigger model on `local` itself.
fn fixture(same_endpoint: bool) -> Fixture {
    fixture_on(same_endpoint, None)
}

/// [`fixture`] on a host that fixes the profile `fixed`, if any.
fn fixture_on(same_endpoint: bool, fixed: Option<&str>) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    let mut cloud = config.profiles["local"].clone();
    cloud.base_url = "https://api.example.com/v1".into();
    cloud.model = "cloud-model".into();
    config.profiles.insert("cloud".into(), cloud);
    config.profiles.get_mut("local").unwrap().routing.reviewer = Some(if same_endpoint {
        RoleTarget {
            profile: None,
            model: Some("big".into()),
        }
    } else {
        RoleTarget {
            profile: Some("cloud".into()),
            model: None,
        }
    });
    config.save(home.path()).unwrap();
    let control = RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        profile: fixed.map(str::to_owned),
        flags: Default::default(),
        approval: ApprovalMode::Ask,
        max_rounds: None,
        origin: "http://127.0.0.1:1".into(),
    })
    .unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("hi", "local", control.workspace(), "system")
        .unwrap();
    Fixture {
        _home: home,
        _workspace: workspace,
        control,
        store,
        id,
    }
}

fn echo() -> Action {
    Action::Shell {
        command: "echo hi".into(),
        timeout_secs: None,
    }
}

/// Record a prefix grant for `echo` in the chat's policy.
fn grant(f: &Fixture) {
    let policy = f.control.shared.policy(&f.id, &Default::default());
    policy
        .lock()
        .unwrap()
        .ask_with(&echo(), |_, _| ApprovalChoice::Prefix);
}

fn granted(f: &Fixture) -> bool {
    let policy = f.control.shared.policy(&f.id, &Default::default());
    let decision = policy.lock().unwrap().evaluate(ApprovalMode::Ask, &echo());
    decision == PolicyDecision::Allow
}

#[test]
fn a_chats_allow_lists_follow_the_config_while_its_grants_stay() {
    let f = fixture(false);
    let allowing = |prefix: &str| builder_config::PermissionsConfig {
        allow_shell_prefixes: vec![prefix.to_owned()],
        ..Default::default()
    };
    let shell = |command: &str| Action::Shell {
        command: command.into(),
        timeout_secs: None,
    };
    let decision = |permissions: &builder_config::PermissionsConfig, command: &str| {
        let policy = f.control.shared.policy(&f.id, permissions);
        let policy = policy.lock().unwrap();
        policy.evaluate(ApprovalMode::Ask, &shell(command))
    };
    assert_eq!(
        decision(&allowing("echo"), "echo hi"),
        PolicyDecision::Allow
    );
    grant(&f);
    // The entry is gone from the config the next run reads, the chat's own
    // grant is not.
    let none = Default::default();
    assert_eq!(decision(&none, "echo hi"), PolicyDecision::Allow);
    assert_eq!(decision(&allowing("ls"), "ls -l"), PolicyDecision::Allow);
    assert_ne!(decision(&none, "ls -l"), PolicyDecision::Allow);
    f.control.shared.forget_grants(&f.id);
    assert_ne!(decision(&none, "echo hi"), PolicyDecision::Allow);
}

#[test]
fn escalation_goes_through_the_admission_every_other_run_uses() {
    let mut f = fixture(false);
    // `cloud` routes its planner to a profile that does not exist: the
    // session could not start on it, so the router must not propose it.
    let home = f._home.path().to_owned();
    let mut config = Config::load(&home).unwrap();
    config.profiles.get_mut("cloud").unwrap().routing.planner = Some(RoleTarget {
        profile: Some("clod".into()),
        model: None,
    });
    config.save(&home).unwrap();
    let error = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
    assert_eq!(f.store.session(&f.id).unwrap().profile, "local");
    drop(error);
}

#[test]
fn a_host_that_fixes_its_profile_refuses_a_reviewer_on_another_with_403() {
    let mut f = fixture_on(false, Some("local"));
    grant(&f);
    let error = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(f.store.session(&f.id).unwrap().profile, "local");
    assert!(granted(&f));
}

#[test]
fn a_chat_saved_on_another_profile_escalates_from_the_one_the_host_fixes() {
    let mut f = fixture_on(true, Some("local"));
    let cloud = Config::load(f._home.path()).unwrap().profiles["cloud"].clone();
    let mut saved = ProfileOverrides::default();
    saved.apply_assignments(&["stream=false".into()]).unwrap();
    f.store
        .save_session_profile(&f.id, "cloud", &cloud.endpoint_key(), &saved)
        .unwrap();
    // `local`'s reviewer, a bigger model there: `cloud` has none.
    let value = escalate(&f.control.shared, &mut f.store, &f.id).unwrap();
    assert_eq!(value["profile"], "local");
    assert_eq!(value["model"], "big");
    assert_eq!(f.store.session(&f.id).unwrap().profile, "local");
    let (kept, _) = f
        .store
        .session_overrides(&f.id, &Config::default().profiles["local"])
        .unwrap();
    assert!(
        kept.get("stream").is_none(),
        "cloud's override stays behind"
    );
}

#[test]
fn escalating_to_another_endpoint_takes_the_profile_whole_and_ends_grants() {
    let mut f = fixture(false);
    f.store
        .save_session_profile(&f.id, "local", "", &{
            let mut overrides = ProfileOverrides::default();
            overrides
                .apply_assignments(&["stream=false".into()])
                .unwrap();
            overrides
        })
        .unwrap();
    grant(&f);
    assert!(granted(&f));
    let value = escalate(&f.control.shared, &mut f.store, &f.id).unwrap();
    assert_eq!(value["profile"], "cloud");
    assert_eq!(value["model"], "cloud-model");
    assert_eq!(value["overrides_cleared"], true);
    assert_eq!(f.store.session(&f.id).unwrap().profile, "cloud");
    assert!(
        f.store
            .session_overrides(&f.id, &Config::default().profiles["local"])
            .unwrap()
            .0
            .is_empty()
    );
    assert!(!granted(&f), "a trust boundary ends grants");
}

#[test]
fn escalating_to_a_bigger_model_keeps_overrides_and_grants() {
    let mut f = fixture(true);
    f.store
        .save_session_profile(&f.id, "local", "", &{
            let mut overrides = ProfileOverrides::default();
            overrides
                .apply_assignments(&["stream=false".into()])
                .unwrap();
            overrides
        })
        .unwrap();
    grant(&f);
    let value = escalate(&f.control.shared, &mut f.store, &f.id).unwrap();
    assert_eq!(value["profile"], "local");
    assert_eq!(value["model"], "big");
    assert_eq!(value["overrides_cleared"], false);
    let (overrides, _) = f
        .store
        .session_overrides(&f.id, &Config::default().profiles["local"])
        .unwrap();
    assert!(
        overrides.get("stream").is_some(),
        "the user's setting stays"
    );
    // The reviewer's model is the routing's, as a terminal escalation's
    // is: the chat's next run takes the review up on it.
    assert!(
        overrides.get("model").is_none(),
        "never the user's override"
    );
    let routing = builder_core::domain::routing::RoutingRepository::routing(&f.store, &f.id)
        .unwrap()
        .unwrap();
    assert!(routing.escalated && routing.reviewing);
    assert!(granted(&f), "a model swap keeps approvals");
    // The next escalation has nothing further to do.
    let again = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
    assert_eq!(again.status, StatusCode::CONFLICT);
}

#[test]
fn switching_or_archiving_ends_grants() {
    let mut f = fixture(false);
    grant(&f);
    apply(
        &f.control.shared,
        &mut f.store,
        &f.id,
        ChatChange::SwitchProfile {
            profile: "cloud".into(),
            model: None,
        },
    )
    .unwrap();
    assert!(!granted(&f));
    grant(&f);
    assert!(granted(&f));
    apply(
        &f.control.shared,
        &mut f.store,
        &f.id,
        ChatChange::Archive { archived: true },
    )
    .unwrap();
    assert!(f.control.shared.policies.lock().unwrap().is_empty());
}

#[test]
fn no_reviewer_is_a_conflict_with_the_routers_message() {
    let mut f = fixture(false);
    let mut config = Config::load(&f.control.shared.options.config_home).unwrap();
    config.profiles.get_mut("local").unwrap().routing.reviewer = None;
    config.save(&f.control.shared.options.config_home).unwrap();
    let error = escalate(&f.control.shared, &mut f.store, &f.id).unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(error.message.contains("No reviewer role"), "{error:?}");
}

#[test]
fn classify_tool_outcome_distinguishes_denied_failed_uncertain_and_ok() {
    use super::queries::classify_tool_outcome;
    use builder_core::domain::execution::ToolOutcome as Durable;
    use builder_remote_protocol::ToolOutcome;

    assert_eq!(
        classify_tool_outcome(Some(Durable::Denied), "ok"),
        ToolOutcome::Denied
    );
    assert_eq!(
        classify_tool_outcome(Some(Durable::Uncertain), "ok"),
        ToolOutcome::Uncertain
    );
    assert_eq!(
        classify_tool_outcome(Some(Durable::Succeeded), "DENIED: quoted in output"),
        ToolOutcome::Ok
    );
    assert_eq!(
        classify_tool_outcome(None, "DENIED: user refused shell command"),
        ToolOutcome::Denied
    );
    assert_eq!(
        classify_tool_outcome(None, "NOT RUN: plan mode active"),
        ToolOutcome::Failed
    );
    assert_eq!(
        classify_tool_outcome(None, "ERROR: Execution uncertain after interruption."),
        ToolOutcome::Uncertain
    );
    assert_eq!(
        classify_tool_outcome(None, "exit 2\nfailed"),
        ToolOutcome::Failed
    );
    assert_eq!(
        classify_tool_outcome(None, "exit 0\nall tests passed"),
        ToolOutcome::Ok
    );
}

#[tokio::test]
async fn folder_error_403_consistency_and_folders_picker_hides_forbidden_dirs() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join("builder-data");
    let visible = ws.path().join("visible-app");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&visible).unwrap();
    std::fs::create_dir_all(ws.path().join(".git")).unwrap();
    builder_config::Config::default().save(&data).unwrap();

    let control = RemoteControl::new(RemoteOptions {
        home: data.clone(),
        config_home: data.clone(),
        workspace: ws.path().into(),
        profile: None,
        flags: Default::default(),
        approval: ApprovalMode::Ask,
        max_rounds: None,
        origin: "http://127.0.0.1:7432".into(),
    })
    .unwrap();
    let token = control.token().to_owned();
    let app = control.router();

    // GET /api/folders must hide the excluded data dir (same predicate as resolve_chat_folder).
    let req = Request::builder()
        .method("GET")
        .uri("/api/folders")
        .header("x-buildog-token", &token)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 8192).await.unwrap())
            .unwrap();
    assert_eq!(body["folders"], serde_json::json!(["visible-app"]));

    // Forbidden folders (.git, builder-data) consistently return 403 across routes.
    for uri in [
        "/api/folders?path=.git",
        "/api/folders?path=builder-data",
        "/api/files?workspace=.git",
        "/api/memories?workspace=.git",
        "/api/schedules?workspace=.git",
    ] {
        let req = Request::builder()
            .method("GET")
            .uri(uri)
            .header("x-buildog-token", &token)
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 Forbidden for {uri}"
        );
    }

    // The client joins relative paths to the full workspace path.
    let ws_canon = dunce::canonicalize(ws.path()).unwrap();
    let ws_abs = ws_canon.to_string_lossy().into_owned();
    let status_req = Request::builder()
        .method("GET")
        .uri("/api/status")
        .header("x-buildog-token", &token)
        .body(Body::empty())
        .unwrap();
    let status_resp = app.clone().oneshot(status_req).await.unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_text = String::from_utf8(
        axum::body::to_bytes(status_resp.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let status_json: serde_json::Value = serde_json::from_str(&status_text).unwrap();
    assert_eq!(status_json["workspace"], ws_abs.as_str());
    control.shutdown().await;
}

#[test]
fn override_schema_fields_are_remotely_settable_and_round_trip_through_apply_assignments() {
    let schema = override_schema_value();
    let fields = schema["fields"].as_array().unwrap();
    assert!(!fields.is_empty());
    for field in fields {
        let key = field["key"].as_str().unwrap();
        assert!(
            ProfileOverrides::is_remotely_settable(key),
            "{key} must be remotely settable"
        );
        assert!(
            field["label"].is_string()
                && field["group"].is_string()
                && field["kind"].is_string()
                && field["description"].is_string(),
            "missing required metadata on {field}"
        );

        let mut samples = Vec::new();
        match field["kind"].as_str().unwrap() {
            "boolean" => {
                samples.push("true".to_owned());
                samples.push("false".to_owned());
            }
            "enum" => {
                for option in field["options"].as_array().unwrap() {
                    samples.push(option.as_str().unwrap().to_owned());
                }
            }
            "slider" | "number" => {
                samples.push(field["min"].to_string());
                samples.push(field["max"].to_string());
            }
            other => panic!("unexpected field kind {other}"),
        }

        for sample in samples {
            let mut overrides = ProfileOverrides::default();
            overrides
                .apply_assignments(&[format!("{key}={sample}")])
                .unwrap_or_else(|e| panic!("{key}={sample} failed: {e:#}"));
            assert!(
                overrides.get(key).is_some(),
                "canonical key {key} was not stored in ProfileOverrides"
            );
            assert!(
                overrides.reset_key(key).unwrap(),
                "reset_key({key}) must succeed"
            );
        }
    }
}

#[test]
fn model_on_preserves_slash_model_ids_on_active_profile_and_rejects_cross_profile_aliases() {
    let mut config = Config::default();
    let mut cloud = config.profiles["local"].clone();
    cloud.base_url = "https://api.example.com/v1".into();
    cloud.model = "cloud-default".into();
    config.profiles.insert("cloud".into(), cloud);
    config.aliases.insert("fast".into(), "qwen3-fast".into());
    config
        .aliases
        .insert("cloud-fast".into(), "cloud/gpt-5".into());

    let stack = builder_config::Stack::open(&config, &[], Some("local")).unwrap();
    for literal in [
        "Qwen/Qwen3-32B",
        "local/foo",
        "cloud/gpt-oss-120b",
        "anthropic/claude-sonnet-4",
    ] {
        assert_eq!(model_on(&stack, "local", literal).unwrap(), literal);
    }
    assert_eq!(model_on(&stack, "local", "fast").unwrap(), "qwen3-fast");
    let err = model_on(&stack, "local", "cloud-fast").unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("switch_profile"), "{}", err.message);
}

#[tokio::test]
async fn models_discovery_uses_cache_ttl_and_honors_refresh_query() {
    use axum::{Router, body::Body, http::Request, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tower::ServiceExt;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_route = Arc::clone(&hits);
    let model_app = Router::new().route(
        "/v1/models",
        get(move || {
            let count = hits_route.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                axum::Json(serde_json::json!({
                    "data": [{ "id": format!("model-v{count}"), "context_length": 32768 }]
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let model_server = tokio::spawn(async move {
        axum::serve(listener, model_app).await.unwrap();
    });

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.profiles.get_mut("local").unwrap().base_url = format!("http://{addr}/v1");
    config.save(home.path()).unwrap();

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

    let fetch = |uri: &'static str| {
        let app = app.clone();
        let token = token.clone();
        async move {
            let req = Request::builder()
                .method("GET")
                .uri(uri)
                .header("x-buildog-token", token)
                .body(Body::empty())
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            serde_json::from_slice::<serde_json::Value>(
                &axum::body::to_bytes(resp.into_body(), 16384).await.unwrap(),
            )
            .unwrap()
        }
    };

    let first = fetch("/api/models").await;
    let second = fetch("/api/models").await;
    assert_eq!(first["models"][0]["id"], "model-v1");
    assert_eq!(second["models"][0]["id"], "model-v1");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "second /api/models call within TTL must hit cache"
    );

    let refreshed = fetch("/api/models?refresh=true").await;
    assert_eq!(refreshed["models"][0]["id"], "model-v2");
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    model_server.abort();
    control.shutdown().await;
}
