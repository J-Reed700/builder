use super::{
    ReviewInvocation, lesson,
    panel::{
        GatePreparation, Parent, prepare_reviewer_gate, record_panel, reviewer_approval,
        reviewer_profile,
    },
    parse_invocation,
    select::{parse_member_specs, resolve_default_members, resolve_members},
};
use builder::terminal::input::review_panel::PanelMember;
use builder_app::{
    agent::{ApprovalMode, SubagentManager, pending, subagent_manager::SpawnSubagentRequest},
    review::intake::Target,
};
use builder_config::{Config, Profile, ProfileOverrides, RoleTarget};
use builder_core::domain::{
    protocol::{Function, Message, Role, ToolCall},
    session::{JournalRepository, SessionRepository},
    subagent::{SubagentIsolation, SubagentMode},
};
use builder_provider::Endpoint;
use builder_store::Store;
use std::collections::{BTreeMap, HashSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

#[test]
fn a_comparison_after_a_paused_turn_leaves_no_call_unanswered() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("paused", "local", home.path(), "instructions")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "Fix the bug"))
        .unwrap();
    let mut asked = Message::text(Role::Assistant, "");
    asked.tool_calls = vec![ToolCall {
        id: "call_1".into(),
        kind: "function".into(),
        function: Function {
            name: "read_file".into(),
            arguments: "{\"path\":\"a.rs\"}".into(),
        },
    }];
    store.append(&id, &asked).unwrap();
    assert!(pending(&store.messages(&id).unwrap()));

    record_panel(&mut store, &id, "Panel".into(), "Comparison".into()).unwrap();
    let messages = store.messages(&id).unwrap();
    let at = |text: &str| {
        let found = |message: &Message| message.content.as_deref() == Some(text);
        messages.iter().position(found).unwrap()
    };
    let answered = messages
        .iter()
        .position(|message| message.tool_call_id.as_deref() == Some("call_1"))
        .expect("the paused call has a result");
    assert!(answered < at("Panel") && at("Panel") < at("Comparison"));
    assert!(!pending(&messages));
}

#[test]
fn a_lesson_is_the_text_after_the_word_with_its_quotes_dropped() {
    assert_eq!(
        lesson("lesson \"check the timezone\""),
        Some("check the timezone")
    );
    assert_eq!(lesson("lesson check callers"), Some("check callers"));
    assert_eq!(lesson("lesson"), Some(""));
    assert_eq!(lesson("lessons-branch"), None);
    assert_eq!(lesson("42"), None);
}

#[test]
fn parses_auto_current_panel_and_explicit_invocations_and_rejects_empty_models() {
    assert_eq!(
        parse_invocation("").unwrap(),
        ReviewInvocation::Auto {
            target: Target::Working
        }
    );
    assert_eq!(
        parse_invocation("42").unwrap(),
        ReviewInvocation::Auto {
            target: Target::PullRequest(42)
        }
    );
    assert_eq!(
        parse_invocation("--current").unwrap(),
        ReviewInvocation::Current {
            target: Target::Working
        }
    );
    assert_eq!(
        parse_invocation("--single #75").unwrap(),
        ReviewInvocation::Current {
            target: Target::PullRequest(75)
        }
    );
    assert_eq!(
        parse_invocation("--panel").unwrap(),
        ReviewInvocation::PanelPicker {
            target: Target::Working
        }
    );
    assert_eq!(
        parse_invocation("panel #75").unwrap(),
        ReviewInvocation::PanelPicker {
            target: Target::PullRequest(75)
        }
    );
    assert_eq!(
        parse_invocation("--models glimmer,27b,nano").unwrap(),
        ReviewInvocation::PanelExplicit {
            models: vec!["glimmer".into(), "27b".into(), "nano".into()],
            target: Target::Working
        }
    );
    assert_eq!(
        parse_invocation("feat/demo -m workstation/glimmer,workstation/27b,workstation/nano")
            .unwrap(),
        ReviewInvocation::PanelExplicit {
            models: vec![
                "workstation/glimmer".into(),
                "workstation/27b".into(),
                "workstation/nano".into()
            ],
            target: Target::Revision("feat/demo".into())
        }
    );
    assert!(parse_invocation("--panel --models a,b").is_err());
    assert!(parse_invocation("--current --panel").is_err());
    assert!(parse_invocation("--current --models a").is_err());
    assert!(parse_invocation("--models \"\"").is_err());
    assert!(parse_invocation("--models=,").is_err());
    assert!(parse_invocation("-m ,").is_err());
    assert!(parse_invocation("--panel --models=").is_err());
}

#[test]
fn plain_review_prefers_review_panel_then_routing_reviewer_then_fallback() {
    let home = tempfile::tempdir().unwrap();
    let local = Profile {
        model: "qwen4-35b".into(),
        ..Profile::default()
    };
    let mut config = Config {
        default_profile: "local".into(),
        profiles: BTreeMap::from([("local".into(), local)]),
        ..Config::default()
    };

    // 1. Neither configured -> None (falls back to current session model).
    let state = crate::interactive::session_for_tests(
        home.path(),
        config.clone(),
        "local",
        ProfileOverrides::default(),
    );
    assert_eq!(resolve_default_members(&state).unwrap(), None);

    // 2. Only routing.reviewer configured -> single isolated reviewer.
    config.profiles.get_mut("local").unwrap().routing.reviewer =
        Some(RoleTarget::parse("qwen3.8-27b").unwrap());
    let state = crate::interactive::session_for_tests(
        home.path(),
        config.clone(),
        "local",
        ProfileOverrides::default(),
    );
    let members = resolve_default_members(&state).unwrap().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].profile, "local");
    assert_eq!(members[0].model, "qwen3.8-27b");

    // 3. review_panel configured -> runs ordered panel, overriding single reviewer.
    config.review_panel = vec![
        "local/muse-glimmer".into(),
        "local/nemotron".into(),
        "local/qwen3.8-27b".into(),
    ];
    let state = crate::interactive::session_for_tests(
        home.path(),
        config.clone(),
        "local",
        ProfileOverrides::default(),
    );
    let members = resolve_default_members(&state).unwrap().unwrap();
    let names: Vec<&str> = members.iter().map(|m| m.model.as_str()).collect();
    assert_eq!(names, ["muse-glimmer", "nemotron", "qwen3.8-27b"]);

    // 4. Malformed review_panel entry fails loudly instead of silently falling back.
    config.review_panel = vec!["bare-typo".into()];
    let state = crate::interactive::session_for_tests(
        home.path(),
        config,
        "local",
        ProfileOverrides::default(),
    );
    assert!(resolve_default_members(&state).is_err());
}

#[test]
fn resolve_members_rejects_tool_disabled_profiles_and_never_splices_escalated_urls() {
    let home = tempfile::tempdir().unwrap();
    let local = Profile {
        base_url: "http://127.0.0.1:8080/v1".into(),
        model: "qwen4-35b".into(),
        ..Profile::default()
    };
    let mut cloud = Profile {
        base_url: "https://cloud.example/v1".into(),
        model: "claude-opus".into(),
        ..Profile::default()
    };
    cloud.routing.reviewer = Some(RoleTarget::parse("local/qwen3.8-27b").unwrap());
    let chat_only = Profile {
        base_url: "http://127.0.0.1:8080/v1".into(),
        model: "chat-only".into(),
        tools: false,
        ..Profile::default()
    };
    let mut local_with_reviewer = local;
    local_with_reviewer.routing.reviewer = Some(RoleTarget::parse("cloud/").unwrap());
    let config = Config {
        default_profile: "local".into(),
        profiles: BTreeMap::from([
            ("local".into(), local_with_reviewer),
            ("cloud".into(), cloud),
            ("chat".into(), chat_only),
        ]),
        ..Config::default()
    };
    let mut state = crate::interactive::session_for_tests(
        home.path(),
        config,
        "local",
        ProfileOverrides::default(),
    );
    // Simulate cross-profile escalation (`local` -> `cloud`): `state.profile_name`
    // moves to `"cloud"` while `router.home_profile_name()` remains `"local"`.
    let proposal = state.router.propose_escalation(None).unwrap();
    state.router.commit(proposal).unwrap();
    state.profile_name = "cloud".into();
    state.stack = builder_config::Stack::open(&state.config, &[], Some("cloud")).unwrap();

    // Resolving `local/muse-glimmer` must still use `local`'s URL, never `cloud`'s.
    let resolved = resolve_members(
        &[PanelMember {
            profile: "local".into(),
            model: "muse-glimmer".into(),
        }],
        &state,
    )
    .unwrap();
    assert_eq!(resolved[0].0, "local");
    assert_eq!(resolved[0].1.base_url, "http://127.0.0.1:8080/v1");
    assert_eq!(resolved[0].1.model, "muse-glimmer");

    // Tool-disabled reviewer is rejected cleanly.
    let err = resolve_members(
        &[PanelMember {
            profile: "chat".into(),
            model: "chat-only".into(),
        }],
        &state,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("tools disabled"), "{err:#}");
}

#[test]
fn parse_member_specs_deduplicates_and_resolves_bare_models_to_home_profile() {
    let home = tempfile::tempdir().unwrap();
    let local = Profile {
        model: "qwen4-35b".into(),
        ..Profile::default()
    };
    let cloud = Profile {
        model: "claude-opus".into(),
        base_url: "https://cloud.example/v1".into(),
        ..Profile::default()
    };
    let config = Config {
        default_profile: "local".into(),
        profiles: BTreeMap::from([("local".into(), local), ("cloud".into(), cloud)]),
        ..Config::default()
    };
    let state = crate::interactive::session_for_tests(
        home.path(),
        config,
        "local",
        ProfileOverrides::default(),
    );
    let specs = vec![
        "muse-glimmer".into(),
        "nemotron".into(),
        "MUSE-GLIMMER".into(),
        "cloud/".into(),
    ];
    let members = parse_member_specs(&specs, &state).unwrap();
    let keys: Vec<String> = members.iter().map(|m| m.key()).collect();
    assert_eq!(
        keys,
        ["local/muse-glimmer", "local/nemotron", "cloud/claude-opus"]
    );
}

struct MockGate {
    base_url: String,
    switches: Arc<Mutex<Vec<String>>>,
    fail_status: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

/// Spawn a minimal local mock `llama-gate` server that tracks the active model,
/// records every `POST /gate/switch` in exact order, and can inject 503 on
/// `GET /gate/status` to test transient failure handling.
async fn spawn_mock_gate(initial_active: &str, available: Vec<&str>) -> MockGate {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let active = Arc::new(Mutex::new(initial_active.to_owned()));
    let switches = Arc::new(Mutex::new(Vec::<String>::new()));
    let fail_status = Arc::new(AtomicBool::new(false));
    let switcher_models: Vec<String> = available.into_iter().map(str::to_owned).collect();

    let switches_for_task = Arc::clone(&switches);
    let fail_for_task = Arc::clone(&fail_status);
    let handle = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let active = Arc::clone(&active);
            let switches = Arc::clone(&switches_for_task);
            let fail_status = Arc::clone(&fail_for_task);
            let models = switcher_models.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("GET /gate/status ") {
                    if fail_status.load(Ordering::Relaxed) {
                        ("503 Service Unavailable", "{}".to_owned())
                    } else {
                        let cur = active.lock().unwrap().clone();
                        let payload = serde_json::json!({
                            "models": [{"aliases": [cur, format!("{cur}-alias")]}],
                            "switcher": {
                                "active_model": cur,
                                "models": models,
                            }
                        });
                        ("200 OK", payload.to_string())
                    }
                } else if first_line.starts_with("POST /gate/switch ") {
                    let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let requested = serde_json::from_str::<serde_json::Value>(body_str)
                        .ok()
                        .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(str::to_owned))
                        .unwrap_or_default();
                    switches.lock().unwrap().push(requested.clone());
                    *active.lock().unwrap() = requested.clone();
                    let payload = serde_json::json!({
                        "status": "switched",
                        "model": requested,
                    });
                    ("200 OK", payload.to_string())
                } else {
                    ("404 Not Found", "{}".to_owned())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    MockGate {
        base_url: format!("http://{addr}/v1"),
        switches,
        fail_status,
        handle,
    }
}

#[tokio::test]
async fn prepare_reviewer_gate_switches_in_sequence_marks_parent_and_fails_on_transient_503() {
    let gate = spawn_mock_gate(
        "qwen4-35b",
        vec!["qwen4-35b", "muse-glimmer", "nemotron", "qwen3.8-27b"],
    )
    .await;
    let parent_profile = Profile {
        base_url: gate.base_url.clone(),
        model: "qwen4-35b".into(),
        ..Profile::default()
    };
    let parent_endpoint = Endpoint::new(parent_profile.clone()).unwrap();
    let subagents = SubagentManager::new(true);
    let parent = Parent {
        session: "parent",
        profile: &parent_profile,
        endpoint: &parent_endpoint,
        subagents: &subagents,
        plain: true,
    };
    assert!(!parent_endpoint.has_seen_gate());

    let mut known_gate_hosts = HashSet::new();

    // 1. Run 3 reviewers in exact order: muse-glimmer -> nemotron -> qwen3.8-27b.
    for model in ["muse-glimmer", "nemotron", "qwen3.8-27b"] {
        let profile = Profile {
            base_url: gate.base_url.clone(),
            model: model.into(),
            ..Profile::default()
        };
        let child = parent_endpoint.child_for_profile(profile.clone()).unwrap();
        let prep = prepare_reviewer_gate(&child, &profile, parent, &mut known_gate_hosts)
            .await
            .unwrap();
        assert_eq!(
            prep,
            GatePreparation::Ready {
                shared_host_model: Some(model.to_owned())
            }
        );
    }

    // Parent endpoint now knows the host is a gate and its model is unknown.
    assert!(parent_endpoint.has_seen_gate());

    // 2. Re-running the currently loaded model must NOT fire a redundant switch.
    let same = Profile {
        base_url: gate.base_url.clone(),
        model: "qwen3.8-27b".into(),
        ..Profile::default()
    };
    let child = parent_endpoint.child_for_profile(same.clone()).unwrap();
    let prep = prepare_reviewer_gate(&child, &same, parent, &mut known_gate_hosts)
        .await
        .unwrap();
    assert_eq!(
        prep,
        GatePreparation::Ready {
            shared_host_model: Some("qwen3.8-27b".into())
        }
    );

    assert_eq!(
        *gate.switches.lock().unwrap(),
        vec!["muse-glimmer", "nemotron", "qwen3.8-27b"]
    );

    // 3. Unknown model fails fast naming the available gate models.
    let typo = Profile {
        base_url: gate.base_url.clone(),
        model: "nonexistent-model".into(),
        ..Profile::default()
    };
    let child = parent_endpoint.child_for_profile(typo.clone()).unwrap();
    let err = prepare_reviewer_gate(&child, &typo, parent, &mut known_gate_hosts)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("nonexistent-model"), "{msg}");
    assert!(msg.contains("muse-glimmer"), "{msg}");

    // 4. Transient 503 on a known gate host fails loudly instead of silently
    //    running the next reviewer on the wrong loaded model.
    gate.fail_status.store(true, Ordering::Relaxed);
    let next = Profile {
        base_url: gate.base_url.clone(),
        model: "nemotron".into(),
        ..Profile::default()
    };
    let child = parent_endpoint.child_for_profile(next.clone()).unwrap();
    let err = prepare_reviewer_gate(&child, &next, parent, &mut known_gate_hosts)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("llama-gate did not report"),
        "{err:#}"
    );

    gate.handle.abort();
}

/// `llama-gate` lists other names for a loaded model under `models[].aliases`,
/// and `/v1/models` offers them, so a saved panel may use one.
#[tokio::test]
async fn a_reviewer_named_by_an_alias_of_the_loaded_model_runs_without_a_switch() {
    let gate = spawn_mock_gate(
        "qwen3.8-flash-next",
        vec!["qwen4-35b", "qwen3.8-flash-next"],
    )
    .await;
    let parent_profile = Profile {
        base_url: gate.base_url.clone(),
        model: "qwen4-35b".into(),
        ..Profile::default()
    };
    let parent_endpoint = Endpoint::new(parent_profile.clone()).unwrap();
    let subagents = SubagentManager::new(true);
    let parent = Parent {
        session: "parent",
        profile: &parent_profile,
        endpoint: &parent_endpoint,
        subagents: &subagents,
        plain: true,
    };
    let alias = Profile {
        model: "qwen3.8-flash-next-alias".into(),
        ..parent_profile.clone()
    };
    let child = parent_endpoint.child_for_profile(alias.clone()).unwrap();
    let prep = prepare_reviewer_gate(&child, &alias, parent, &mut HashSet::new())
        .await
        .unwrap();
    assert_eq!(
        prep,
        GatePreparation::Ready {
            shared_host_model: Some("qwen3.8-flash-next-alias".into())
        }
    );
    assert!(gate.switches.lock().unwrap().is_empty());
    gate.handle.abort();
}

/// Plan mode refuses commands through the session's router, which a reviewer
/// run on its own does not have.
#[test]
fn reviewers_only_read_while_the_session_is_in_plan_mode() {
    let home = tempfile::tempdir().unwrap();
    let mut state = crate::interactive::session_for_tests(
        home.path(),
        Config::default(),
        "local",
        ProfileOverrides::default(),
    );
    assert_eq!(
        reviewer_approval(&state, ApprovalMode::Trust),
        ApprovalMode::Trust
    );
    let proposal = state.router.propose_plan_mode(true).unwrap();
    state.router.commit(proposal).unwrap();
    assert_eq!(
        reviewer_approval(&state, ApprovalMode::Trust),
        ApprovalMode::ReadOnly
    );
}

/// A switch unloads the model a subagent in the background is running on.
#[tokio::test]
async fn a_switch_on_the_sessions_server_waits_for_its_subagents() {
    let gate = spawn_mock_gate("qwen4-35b", vec!["qwen4-35b", "nemotron"]).await;
    let parent_profile = Profile {
        base_url: gate.base_url.clone(),
        model: "qwen4-35b".into(),
        ..Profile::default()
    };
    let parent_endpoint = Endpoint::new(parent_profile.clone()).unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("parent", "local", home.path(), "instructions")
        .unwrap();

    // A server that takes the subagent's request and never answers it.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled = Endpoint::new(Profile {
        base_url: format!("http://{}/v1", silent.local_addr().unwrap()),
        ..parent_profile.clone()
    })
    .unwrap();
    let subagents = SubagentManager::new(true);
    subagents
        .spawn_subagent(
            store,
            SpawnSubagentRequest {
                parent_session: session.clone(),
                call_id: "background".into(),
                description: "look around".into(),
                prompt: "Look around.".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: parent_profile.clone(),
                requested_model: None,
                workspace: builder_tools::Workspace::unenforced(home.path()).unwrap(),
                tool_filter: None,
                provider: Box::new(stalled),
                parallel_capacity: None,
                gate_active: true,
            },
        )
        .unwrap();
    let endpoint_key = parent_profile.endpoint_key();
    while subagents.active_on_endpoint(&endpoint_key) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let reviewer = Profile {
        model: "nemotron".into(),
        ..parent_profile.clone()
    };
    let child = parent_endpoint.child_for_profile(reviewer.clone()).unwrap();
    let parent = Parent {
        session: &session,
        profile: &parent_profile,
        endpoint: &parent_endpoint,
        subagents: &subagents,
        plain: true,
    };
    let mut known_gate_hosts = HashSet::new();
    let prepared = prepare_reviewer_gate(&child, &reviewer, parent, &mut known_gate_hosts);
    tokio::pin!(prepared);
    tokio::select! {
        early = &mut prepared => panic!("switched under a running subagent: {early:?}"),
        () = tokio::time::sleep(Duration::from_millis(600)) => {}
    }
    assert!(gate.switches.lock().unwrap().is_empty());

    assert!(subagents.stop(&session, "background"));
    let ready = tokio::time::timeout(Duration::from_secs(10), prepared)
        .await
        .expect("the switch goes ahead once the subagent has ended")
        .unwrap();
    assert!(matches!(ready, GatePreparation::Ready { .. }));
    assert_eq!(*gate.switches.lock().unwrap(), ["nemotron"]);
    gate.handle.abort();
}

#[test]
fn reviewer_profile_disables_nested_subagents_while_keeping_compaction_and_todos() {
    let mut base = Profile::default();
    base.pipeline.subagents = true;
    base.pipeline.todos = true;
    base.auto_compact = true;

    let prepared = reviewer_profile(base);
    assert!(!prepared.pipeline.subagents);
    assert!(prepared.pipeline.todos);
    assert!(prepared.auto_compact);
}
