use builder_core::domain::memory::{MemoryReader, MemoryWriter};
use builder_core::domain::{
    execution::ExecutionRepository,
    memory::{Memory, MemoryKind, TaskState, vector_similarity},
    protocol::{Message, Role},
    session::{JournalRepository, SessionRepository, TurnRepository},
};
use builder_store::Store;

/// Take back the last turn as `/rewind` does, its prompt kept as the draft:
/// the prompt, and how many of its tools have an uncertain outcome.
fn rewind(store: &mut Store, id: &str) -> anyhow::Result<(String, usize)> {
    let outcome = store.rewind_turns(id, 1, false, true)?;
    Ok((outcome.prompt, outcome.uncertain))
}

fn fixture() -> (tempfile::TempDir, Store, String, Memory) {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("memory", "local", home.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "Investigate rates"))
        .unwrap();
    let seq = store.memory_latest_seq(&session).unwrap();
    let memory = Memory {
        key: "rates".into(),
        revision: 0,
        kind: MemoryKind::Finding,
        text: "rates.json controls shield chance".into(),
        evidence: vec![],
        origin_session: session.clone(),
        origin_seq: seq,
        created_at: String::new(),
        pinned: false,
        confidence: None,
        last_verified_at: None,
    };
    (home, store, session, memory)
}

#[test]
fn revisions_scope_conflicts_forgetting_and_restart() {
    let (home, mut store, _, memory) = fixture();
    let first = store.memory_put("checkout-a", 0, memory.clone()).unwrap();
    assert!(
        store
            .memory_get("checkout-b", "rates", None)
            .unwrap()
            .is_none()
    );
    let mut updated = memory.clone();
    updated.text = "new value".into();
    store.memory_put("checkout-a", 1, updated.clone()).unwrap();
    assert!(store.memory_put("checkout-a", 1, updated).is_err());
    assert_eq!(
        store
            .memory_get("checkout-a", "rates", Some(1))
            .unwrap()
            .unwrap()
            .text,
        first.text
    );
    assert!(
        store
            .memory_set_vector("checkout-a", "rates", 1, "model-a", &[1., 2.])
            .is_err()
    );
    store
        .memory_set_vector("checkout-a", "rates", 2, "model-a", &[1., 2.])
        .unwrap();
    assert!(
        store
            .memory_vector("checkout-a", "rates", 2, "model-b")
            .unwrap()
            .is_none()
    );
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(
        store
            .memory_get("checkout-a", "rates", None)
            .unwrap()
            .unwrap()
            .revision,
        2
    );
    assert!(store.memory_forget("checkout-a", "rates", 1).is_err());
    store.memory_forget("checkout-a", "rates", 2).unwrap();
    assert!(
        store
            .memory_get("checkout-a", "rates", None)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .memory_vector("checkout-a", "rates", 2, "model-a")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .memory_keywords("checkout-a", "rates")
            .unwrap()
            .is_empty()
    );
    assert!(store.memory_put("checkout-a", 2, memory).is_err());
}

#[test]
fn task_and_evidence_origins_cannot_survive_rewind_as_current() {
    let (_, mut store, session, memory) = fixture();
    let task = TaskState {
        next_action: "inspect rate".into(),
        questions: vec![],
        source_seq: memory.origin_seq,
    };
    store.memory_save_task(&session, &task).unwrap();
    assert!(store.memory_task(&session).unwrap().is_some());
    rewind(&mut store, &session).unwrap();
    assert!(store.memory_task(&session).unwrap().is_none());
    assert!(store.memory_put("checkout", 0, memory).is_err());
    assert!(store.memory_save_task(&session, &task).is_err());
}

#[test]
fn vectors_are_finite_dimension_checked_and_model_separated() {
    let (_, mut store, _, memory) = fixture();
    store.memory_put("a", 0, memory).unwrap();
    for bad in [
        vec![],
        vec![0., 0.],
        vec![f32::NAN],
        vec![f32::INFINITY],
        vec![1.; 8193],
    ] {
        assert!(store.memory_set_vector("a", "rates", 1, "m", &bad).is_err());
    }
    assert!(vector_similarity(&[1., 0.], &[1.]).is_err());
    assert!((vector_similarity(&[1., 0.], &[2., 0.]).unwrap() - 1.).abs() < 1e-6);
    store
        .memory_set_vector("a", "rates", 1, "m1", &[1., 2.])
        .unwrap();
    store
        .memory_set_vector("a", "rates", 1, "m2", &[1., 2., 3.])
        .unwrap();
    assert_eq!(
        store
            .memory_vector("a", "rates", 1, "m1")
            .unwrap()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn keyword_queries_are_literal_and_preferences_are_explicitly_scoped() {
    let (_, mut store, _, mut memory) = fixture();
    store.memory_put("a", 0, memory.clone()).unwrap();
    assert_eq!(
        store
            .memory_keywords("a", "\"rates\" OR shield --")
            .unwrap(),
        vec!["rates"]
    );
    assert!(store.memory_keywords("b", "rates").unwrap().is_empty());
    // `@user` scope accepts only preferences, never repository findings.
    assert!(store.memory_put("@user", 0, memory.clone()).is_err());
    memory.kind = MemoryKind::Preference;
    memory.origin_session.clear();
    memory.origin_seq = 0;
    // Both project scope and `@user` scope accept manual preference notes.
    store.memory_put("a", 1, memory.clone()).unwrap();
    store.memory_put("@user", 0, memory).unwrap();
    assert_eq!(store.memory_list("@user").unwrap().len(), 1);
}

#[test]
fn concurrent_connections_cannot_overwrite_newer_revision() {
    let (home, mut first, _, memory) = fixture();
    first.memory_put("a", 0, memory.clone()).unwrap();
    let mut second = Store::open(home.path()).unwrap();
    second.memory_put("a", 1, memory.clone()).unwrap();
    assert!(first.memory_put("a", 1, memory).is_err());
    assert_eq!(
        first
            .memory_get("a", "rates", None)
            .unwrap()
            .unwrap()
            .revision,
        2
    );
}

#[test]
fn latest_user_survives_long_tool_runs_without_reloading_all_history() {
    let (_home, mut store, session, _) = fixture();
    for _ in 0..70 {
        store
            .append(
                &session,
                &Message::text(Role::Assistant, "another observation"),
            )
            .unwrap();
    }
    assert_eq!(
        store
            .memory_latest_user(&session)
            .unwrap()
            .unwrap()
            .1
            .content
            .as_deref(),
        Some("Investigate rates")
    );
    store
        .append(&session, &Message::text(Role::User, "Corrected request"))
        .unwrap();
    assert_eq!(
        store
            .memory_latest_user(&session)
            .unwrap()
            .unwrap()
            .1
            .content
            .as_deref(),
        Some("Corrected request")
    );
    rewind(&mut store, &session).unwrap();
    assert_eq!(
        store
            .memory_latest_user(&session)
            .unwrap()
            .unwrap()
            .1
            .content
            .as_deref(),
        Some("Investigate rates")
    );
}

fn request(calls: &[(&str, &str)]) -> Message {
    let mut message = Message::text(Role::Assistant, "");
    for (id, name) in calls {
        message
            .tool_calls
            .push(builder_core::domain::protocol::ToolCall {
                id: (*id).into(),
                kind: "function".into(),
                function: builder_core::domain::protocol::Function {
                    name: (*name).into(),
                    arguments: "{}".into(),
                },
            });
    }
    message
}

#[test]
fn tool_exchange_queries_filter_by_tool_cursor_call_and_limit() {
    let (_home, mut store, session, _) = fixture();
    store
        .append(&session, &request(&[("r1", "read_file"), ("s1", "shell")]))
        .unwrap();
    for call in ["r1", "s1"] {
        assert!(store.claim_tool(&session, call).unwrap());
        store.complete_tool(&session, call, "out").unwrap();
    }
    let first_shell_seq = store.memory_latest_seq(&session).unwrap();
    store
        .append(&session, &request(&[("s2", "shell")]))
        .unwrap();
    assert!(store.claim_tool(&session, "s2").unwrap());
    store.complete_tool(&session, "s2", "out").unwrap();
    // Requested and claimed, but never finished: not an exchange yet.
    store
        .append(&session, &request(&[("s3", "shell")]))
        .unwrap();
    assert!(store.claim_tool(&session, "s3").unwrap());

    let ids = |runs: Vec<(i64, Message, builder_core::domain::protocol::ToolCall)>| {
        runs.into_iter()
            .map(|(_, _, call)| call.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(store.memory_shell_runs(&session, 0, None, 10).unwrap()),
        ["s1", "s2"],
        "oldest first"
    );
    assert_eq!(
        ids(store.memory_source_reads(&session, 0, None, 10).unwrap()),
        ["r1"]
    );
    assert_eq!(
        ids(store
            .memory_shell_runs(&session, first_shell_seq, None, 10)
            .unwrap()),
        ["s2"],
        "only results after the cursor"
    );
    assert_eq!(
        ids(store
            .memory_shell_runs(&session, 0, Some("s2"), 10)
            .unwrap()),
        ["s2"]
    );
    assert_eq!(
        ids(store.memory_shell_runs(&session, 0, None, 1).unwrap()),
        ["s2"],
        "the newest rows win the limit"
    );

    // Rewinding archives the exchanges.
    rewind(&mut store, &session).unwrap();
    assert!(
        store
            .memory_shell_runs(&session, 0, None, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn tool_exchange_queries_never_return_more_than_the_row_ceiling() {
    let (_home, mut store, session, _) = fixture();
    for n in 0..70 {
        let id = format!("s{n}");
        store
            .append(&session, &request(&[(id.as_str(), "shell")]))
            .unwrap();
        assert!(store.claim_tool(&session, &id).unwrap());
        store.complete_tool(&session, &id, "out").unwrap();
    }
    let runs = store.memory_shell_runs(&session, 0, None, 1000).unwrap();
    assert_eq!(runs.len(), 64);
    assert_eq!(runs.last().unwrap().2.id, "s69");
}
