use builder_config::SessionProfileRepository;
use builder_core::domain::code_index::CodeIndexRepository;
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::image::{ImageRef, ImageRepository};
use builder_core::domain::session::{
    ChatListRepository, FileCheckpointRepository, JournalRepository, Reopen, SessionRepository,
    TurnRepository,
};
use builder_core::domain::usage::UsageRepository;
use builder_store::{Store, ToolRunState, UsageSample};

/// Take back the last turn as `/rewind` does, its prompt kept as the draft:
/// the prompt, and how many of its tools have an uncertain outcome.
fn rewind(store: &mut Store, id: &str) -> anyhow::Result<(String, usize)> {
    let outcome = store.rewind_turns(id, 1, false, true)?;
    Ok((outcome.prompt, outcome.uncertain))
}

/// The one per-checkout index database in a test home.
fn index_database(home: &std::path::Path) -> std::path::PathBuf {
    let mut databases = std::fs::read_dir(home.join("code-index"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sqlite3"))
        .collect::<Vec<_>>();
    assert_eq!(databases.len(), 1);
    databases.pop().unwrap()
}

#[test]
fn tool_completion_is_idempotent_and_requires_a_claim() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("atomic", "local", home.path(), "system")
        .unwrap();
    assert_eq!(
        store.tool_run_state(&id, "call").unwrap(),
        ToolRunState::Unclaimed
    );
    assert!(store.complete_tool(&id, "missing", "invalid").is_err());
    assert!(store.claim_tool(&id, "call").unwrap());
    assert_eq!(
        store.tool_run_state(&id, "call").unwrap(),
        ToolRunState::Started
    );
    store.complete_tool(&id, "call", "first result").unwrap();
    assert_eq!(
        store.tool_run_state(&id, "call").unwrap(),
        ToolRunState::Finished
    );
    store
        .complete_tool(&id, "call", "duplicate result")
        .unwrap();
    assert_eq!(store.messages(&id).unwrap().len(), 2);
    assert_eq!(
        store.tool_result(&id, "call").unwrap().as_deref(),
        Some("first result")
    );
}

#[test]
fn missing_finished_result_repairs_to_typed_uncertainty() {
    use builder_core::domain::protocol::{Message, Role};
    use builder_store::ToolOutcome;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("repair", "local", home.path(), "system")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "run command"))
        .unwrap();
    assert!(store.claim_tool(&id, "missing_result").unwrap());
    store
        .complete_tool_with_outcome(
            &id,
            "missing_result",
            "temporary result",
            ToolOutcome::Succeeded,
        )
        .unwrap();
    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute(
        "UPDATE tool_runs SET result=NULL,outcome=NULL WHERE session_id=?1 AND call_id=?2",
        rusqlite::params![id, "missing_result"],
    )
    .unwrap();
    drop(conn);

    assert!(
        store
            .restore_finished_tool_message(&id, "missing_result")
            .unwrap()
    );
    assert_eq!(
        store.tool_outcomes(&id).unwrap()["missing_result"],
        ToolOutcome::Uncertain
    );
    assert!(
        store
            .messages(&id)
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .contains("Execution uncertain")
    );
}

#[test]
fn future_database_schema_is_rejected_without_downgrading() {
    let home = tempfile::tempdir().unwrap();
    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute_batch("PRAGMA user_version=999;").unwrap();
    assert!(Store::open(home.path()).is_err());
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 999);
}

#[cfg(unix)]
#[test]
fn database_is_private_without_changing_existing_directory_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let store = Store::open(home.path()).unwrap();
    assert!(store.code_index_status("repo").unwrap().is_none());
    assert_eq!(
        std::fs::metadata(home.path()).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        std::fs::metadata(home.path().join("code-index"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(home.path().join("buildog.sqlite3"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(index_database(home.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn bulk_index_writer_cannot_block_conversation_persistence() {
    use builder_core::{
        domain::code_index::{CodeChunk, CodeIndexFile, CodeIndexSnapshot},
        domain::protocol::{Message, Role},
    };

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("independent journal", "local", home.path(), "system")
        .unwrap();
    let snapshot = CodeIndexSnapshot {
        snapshot_hash: "snapshot".into(),
        files: vec![CodeIndexFile {
            path: "main.rs".into(),
            hash: "file".into(),
            source_bytes: 12,
            language: "rust".into(),
        }],
        chunks: vec![CodeChunk {
            id: "chunk".into(),
            path: "main.rs".into(),
            file_hash: "file".into(),
            content_hash: "content".into(),
            language: "rust".into(),
            kind: "declaration".into(),
            start_line: 1,
            end_line: 1,
            symbols: vec!["main".into()],
            references: vec![],
            content: "fn main() {}".into(),
        }],
        source_bytes: 12,
        skipped: 0,
    };
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    store.code_index_replace(&writer, &snapshot).unwrap();

    let main = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    let legacy_tables: usize = main
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='code_index_state'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_tables, 0);

    let index = rusqlite::Connection::open(index_database(home.path())).unwrap();
    assert_eq!(
        index
            .query_row("SELECT COUNT(*) FROM code_index_chunks", [], |row| {
                row.get::<_, usize>(0)
            })
            .unwrap(),
        1
    );
    index.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let started = std::time::Instant::now();
    let mut concurrent = Store::open(home.path()).unwrap();
    concurrent
        .append(&session, &Message::text(Role::User, "save while indexing"))
        .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(concurrent.messages(&session).unwrap().len(), 2);
    index.execute_batch("ROLLBACK;").unwrap();
}

#[test]
fn opening_a_current_journal_does_not_request_the_writer_lock() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(home.path()).unwrap();
    drop(store);

    let writer = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let started = std::time::Instant::now();
    let concurrent = Store::open(home.path()).unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    assert!(concurrent.sessions().unwrap().is_empty());
    writer.execute_batch("ROLLBACK;").unwrap();
}

#[test]
fn read_then_write_transaction_waits_before_taking_a_snapshot() {
    use builder_store::ToolOutcome;

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("writer contention", "local", home.path(), "system")
        .unwrap();
    assert!(store.claim_tool(&session, "call").unwrap());

    let path = home.path().join("buildog.sqlite3");
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        let connection = rusqlite::Connection::open(path).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE;").unwrap();
        locked_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        connection.execute_batch("ROLLBACK;").unwrap();
    });
    locked_rx.recv().unwrap();

    store
        .complete_tool_with_outcome(&session, "call", "finished", ToolOutcome::Succeeded)
        .unwrap();
    writer.join().unwrap();
    assert_eq!(
        store.tool_result(&session, "call").unwrap().unwrap(),
        "finished"
    );
}

#[test]
fn broken_derived_index_does_not_make_the_journal_unavailable() {
    use builder_core::domain::protocol::{Message, Role};

    let home = tempfile::tempdir().unwrap();
    let store = Store::open(home.path()).unwrap();
    assert!(store.code_index_status("repo").unwrap().is_none());
    drop(store);
    std::fs::write(index_database(home.path()), b"not sqlite").unwrap();

    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("degraded index", "local", home.path(), "system")
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "the journal still works"),
        )
        .unwrap();
    assert_eq!(store.messages(&session).unwrap().len(), 2);
    assert!(store.code_index_status("repo").is_err());
}

#[test]
fn code_index_maintenance_lock_is_scoped_and_raii_released() {
    let home = tempfile::tempdir().unwrap();
    let first = Store::open(home.path()).unwrap();
    let second = Store::open(home.path()).unwrap();

    let guard = first.try_code_index_lock("repo-a").unwrap().unwrap();
    assert!(second.try_code_index_lock("repo-a").unwrap().is_none());
    assert!(second.try_code_index_lock("repo-b").unwrap().is_some());
    drop(guard);
    assert!(second.try_code_index_lock("repo-a").unwrap().is_some());
}

#[test]
fn v11_upgrade_preserves_journal_and_archives_legacy_index_in_place() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("schema twelve", "local", home.path(), "system")
        .unwrap();
    drop(store);

    let main = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    main.execute_batch(
        "CREATE TABLE code_index_state (
         scope TEXT PRIMARY KEY, generation INTEGER NOT NULL, snapshot_hash TEXT NOT NULL,
         status TEXT NOT NULL, completed_at TEXT NOT NULL, files INTEGER NOT NULL,
         chunks INTEGER NOT NULL, source_bytes INTEGER NOT NULL, skipped INTEGER NOT NULL);
         INSERT INTO code_index_state VALUES ('legacy',1,'old','ready','before',1,1,1,0);
         PRAGMA user_version=11;",
    )
    .unwrap();
    drop(main);

    let store = Store::open(home.path()).unwrap();
    assert_eq!(store.session(&session).unwrap().title, "schema twelve");
    assert!(store.code_index_status("legacy").unwrap().is_none());
    let main = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    assert_eq!(
        main.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        28
    );
    assert_eq!(
        main.query_row("SELECT COUNT(*) FROM code_index_state", [], |row| {
            row.get::<_, usize>(0)
        })
        .unwrap(),
        1
    );
}

#[test]
fn v1_migration_preserves_messages_claims_and_session_identity() {
    let home = tempfile::tempdir().unwrap();
    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute_batch("CREATE TABLE sessions (
        id TEXT PRIMARY KEY,title TEXT NOT NULL,profile TEXT NOT NULL,
        workspace TEXT NOT NULL,updated_at TEXT NOT NULL);
        CREATE TABLE messages (seq INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id TEXT NOT NULL REFERENCES sessions(id),body TEXT NOT NULL);
        INSERT INTO sessions VALUES ('old','Original','local','/tmp','before');
        INSERT INTO messages(session_id,body) VALUES ('old','{\"role\":\"user\",\"content\":\"keep me\"}');
        CREATE TABLE tool_runs (session_id TEXT NOT NULL,call_id TEXT NOT NULL,
        state TEXT NOT NULL,result TEXT,PRIMARY KEY(session_id,call_id));
        INSERT INTO tool_runs VALUES ('old','claimed','started',NULL);
        PRAGMA user_version=1;").unwrap();
    drop(conn);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(
        store.messages("old").unwrap()[0].content.as_deref(),
        Some("keep me")
    );
    assert_eq!(store.sessions().unwrap()[0].title, "Original");
    assert!(!store.claim_tool("old", "claimed").unwrap());
    assert!(store.archived_messages("old").unwrap().is_empty());
    drop(store);
    assert!(Store::open(home.path()).is_ok());
}

#[test]
fn redirect_is_atomic_if_saving_the_new_instruction_fails() {
    use builder_core::domain::protocol::{Message, Role};
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("atomic redirect", "local", home.path(), "system")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "original"))
        .unwrap();
    let call: Message = serde_json::from_value(serde_json::json!({"role":"assistant",
        "tool_calls":[{"id":"queued","type":"function","function":{"name":"shell","arguments":"{}"}}]})).unwrap();
    store.append(&id, &call).unwrap();
    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_redirect BEFORE INSERT ON messages
        WHEN json_extract(NEW.body, '$.content')='replacement'
        BEGIN SELECT RAISE(ABORT, 'simulated storage failure'); END;",
    )
    .unwrap();
    assert!(store.interrupt_turn(&id, Some("replacement")).is_err());
    assert_eq!(store.messages(&id).unwrap().len(), 3);
    // The cancelled result/claim also rolled back.
    assert!(store.claim_tool(&id, "queued").unwrap());
}

#[test]
fn interrupt_records_claimed_uncertainty_as_a_typed_atomic_outcome() {
    use builder_core::domain::protocol::{Message, Role};
    use builder_store::ToolOutcome;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("typed interruption", "local", home.path(), "system")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "run commands"))
        .unwrap();
    let calls: Message = serde_json::from_value(serde_json::json!({
        "role":"assistant",
        "tool_calls":[
            {"id":"started","type":"function","function":{"name":"shell","arguments":"{\"command\":\"one\"}"}},
            {"id":"queued","type":"function","function":{"name":"shell","arguments":"{\"command\":\"two\"}"}}
        ]
    }))
    .unwrap();
    store.append(&id, &calls).unwrap();
    assert!(store.claim_tool(&id, "started").unwrap());
    assert_eq!(store.interrupt_turn(&id, None).unwrap(), 1);
    let outcomes = store.tool_outcomes(&id).unwrap();
    assert_eq!(outcomes["started"], ToolOutcome::Uncertain);
    assert!(!outcomes.contains_key("queued"));
    assert_eq!(
        store.tool_run_state(&id, "started").unwrap(),
        ToolRunState::Finished
    );
    assert_eq!(
        store.tool_run_state(&id, "queued").unwrap(),
        ToolRunState::Finished
    );
}

#[test]
fn rewind_preserves_originals_and_draft_across_restart() {
    use builder_core::domain::protocol::{Message, Role};
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("rewind", "local", home.path(), "system")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "first task"))
        .unwrap();
    store
        .append(&id, &Message::text(Role::Assistant, "first answer"))
        .unwrap();
    let prompt = "  revise this 🦀\r\nkeep whitespace\n";
    store
        .append(&id, &Message::text(Role::User, prompt))
        .unwrap();
    store
        .append(&id, &Message::text(Role::Assistant, "answer to discard"))
        .unwrap();
    assert_eq!(rewind(&mut store, &id).unwrap(), (prompt.into(), 0));
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(store.composer_draft(&id).unwrap().as_deref(), Some(prompt));
    assert_eq!(store.messages(&id).unwrap().len(), 3);
    let archive = store.archived_messages(&id).unwrap();
    assert_eq!(archive.len(), 2);
    assert_eq!(archive[0].content.as_deref(), Some(prompt));
    assert_eq!(archive[1].content.as_deref(), Some("answer to discard"));
    store.interrupt_turn(&id, Some("replacement")).unwrap();
    assert!(store.composer_draft(&id).unwrap().is_none());
    assert_eq!(store.archived_messages(&id).unwrap().len(), 2);
    assert_eq!(rewind(&mut store, &id).unwrap().0, "replacement");
    assert_eq!(rewind(&mut store, &id).unwrap().0, "first task");
    assert!(rewind(&mut store, &id).is_err());
}

#[test]
fn v2_upgrade_preserves_rewind_draft_and_originals_and_checkpoints_reject_stale_context() {
    use builder_core::domain::protocol::{Message, Role};
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("upgrade", "local", home.path(), "system")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "original"))
        .unwrap();
    rewind(&mut store, &id).unwrap();
    drop(store);
    // v2 had active message flags and drafts, but no context checkpoints.
    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute_batch("DROP TABLE context_checkpoints; ALTER TABLE tool_runs DROP COLUMN outcome; PRAGMA user_version=2;")
        .unwrap();
    drop(conn);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(
        store.composer_draft(&id).unwrap().as_deref(),
        Some("original")
    );
    assert_eq!(
        store.archived_messages(&id).unwrap()[0].content.as_deref(),
        Some("original")
    );
    let stale = store.messages(&id).unwrap();
    store.interrupt_turn(&id, Some("replacement")).unwrap();
    let current = store.messages(&id).unwrap();
    assert!(store.checkpoint(&id, &stale, &stale).is_err());
    assert_eq!(store.messages(&id).unwrap(), current);
}

#[test]
fn tool_outcomes_are_durable_atomic_and_independent_of_display_text() {
    use builder_store::ToolOutcome;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("typed outcomes", "local", home.path(), "system")
        .unwrap();
    for (id, text, outcome) in [
        ("failed", "All good", ToolOutcome::Failed),
        (
            "source",
            "ERROR: literal source content",
            ToolOutcome::Succeeded,
        ),
        ("edit", "DENIED: literal filename", ToolOutcome::Changed),
    ] {
        store.claim_tool(&session, id).unwrap();
        store
            .complete_tool_with_outcome(&session, id, text, outcome)
            .unwrap();
        // A retry cannot replace either half of the durable result.
        store
            .complete_tool_with_outcome(&session, id, "replacement", ToolOutcome::Unknown)
            .unwrap();
        assert_eq!(
            store.tool_result(&session, id).unwrap().as_deref(),
            Some(text)
        );
        assert_eq!(
            store.tool_outcomes(&session).unwrap().get(id),
            Some(&outcome)
        );
    }
    store.claim_tool(&session, "legacy").unwrap();
    store
        .complete_tool(&session, "legacy", "ERROR: historical output")
        .unwrap();
    drop(store);
    let store = Store::open(home.path()).unwrap();
    let outcomes = store.tool_outcomes(&session).unwrap();
    assert_eq!(outcomes["failed"], ToolOutcome::Failed);
    assert_eq!(outcomes["source"], ToolOutcome::Succeeded);
    assert_eq!(outcomes["edit"], ToolOutcome::Changed);
    assert_eq!(outcomes["legacy"], ToolOutcome::Unknown);
    assert_eq!(store.messages(&session).unwrap().len(), 5);
}

#[test]
fn chat_metadata_migration_preserves_transcript_claims_and_archive_state() {
    use builder_core::domain::protocol::{Message, Role};
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("Existing chat", "local", home.path(), "system")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "Original instruction"))
        .unwrap();
    assert!(store.claim_tool(&id, "uncertain").unwrap());
    drop(store);
    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute_batch("DROP TABLE chat_metadata; PRAGMA user_version=5;")
        .unwrap();
    drop(conn);
    let mut store = Store::open(home.path()).unwrap();
    assert!(!store.chat_archived(&id).unwrap());
    assert_eq!(store.history_messages(&id).unwrap().len(), 2);
    assert_eq!(
        store.tool_run_state(&id, "uncertain").unwrap(),
        ToolRunState::Started
    );
    store.archive_chat(&id, true).unwrap();
    store.rename_chat(&id, "Renamed").unwrap();
    drop(store);
    let store = Store::open(home.path()).unwrap();
    assert!(store.chat_archived(&id).unwrap());
    assert_eq!(store.session(&id).unwrap().title, "Renamed");
    assert_eq!(store.history_messages(&id).unwrap().len(), 2);
    assert_eq!(
        store
            .chat_sessions_page(home.path(), 0, true, "named")
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .chat_sessions_page(home.path(), 0, false, "")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn provider_conformance_is_bounded_and_replaced_by_fingerprint() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    store
        .save_provider_conformance(
            "fingerprint",
            "local",
            "http://localhost:11434/v1",
            "model",
            &serde_json::json!({"normal_generation":"passed"}),
        )
        .unwrap();
    store
        .save_provider_conformance(
            "fingerprint",
            "local",
            "http://localhost:11434/v1",
            "model",
            &serde_json::json!({"normal_generation":"failed"}),
        )
        .unwrap();
    let connection = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    let (count, report): (usize, String) = connection
        .query_row(
            "SELECT COUNT(*),MAX(report) FROM provider_conformance WHERE fingerprint='fingerprint'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&report).unwrap()["normal_generation"],
        "failed"
    );
}

#[test]
fn v12_upgrade_adds_subagent_links_and_side_effect_free_claims() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let parent = store
        .create("parent", "p", workspace.path(), "system")
        .unwrap();
    assert!(store.claim_tool(&parent, "legacy").unwrap());
    drop(store);
    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute_batch(
        "DROP TABLE subagent_sessions; ALTER TABLE tool_runs DROP COLUMN side_effect_free; PRAGMA user_version=12;",
    )
    .unwrap();
    drop(conn);

    let mut store = Store::open(home.path()).unwrap();
    // A legacy claim is conservatively not side-effect free.
    assert!(
        !store
            .close_interrupted_side_effect_free_tool(&parent, "legacy")
            .unwrap()
    );
    let child = store
        .create_subagent(&parent, "call", "subagent · look", "child system")
        .unwrap();
    assert!(store.is_subagent(&child).unwrap());
    assert!(!store.is_subagent(&parent).unwrap());
    assert_eq!(
        store
            .sessions()
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect::<Vec<_>>(),
        std::slice::from_ref(&parent)
    );
    assert_eq!(store.resolve(&child[..8]).unwrap().profile, "p");
    assert!(
        store
            .create_subagent(&parent, "call", "again", "child system")
            .is_err(),
        "one call starts at most one subagent"
    );
    assert!(
        store
            .create_subagent(&child, "nested", "deeper", "child system")
            .unwrap_err()
            .to_string()
            .contains("cannot start another subagent")
    );
}

#[test]
fn clear_archives_the_conversation_and_deactivates_checkpoints() {
    use builder_core::domain::protocol::{Message, Role};
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("clear", "p", workspace.path(), "system")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "first task"))
        .unwrap();
    store
        .append(&id, &Message::text(Role::Assistant, "first answer"))
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "second task"))
        .unwrap();
    // A pending turn is closed before the archive so no claim stays started.
    assert_eq!(store.close_pending_turn(&id).unwrap(), 0);
    assert_eq!(store.clear(&id).unwrap(), 4);
    let messages = store.messages(&id).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, Role::System);
    let archived = store.archived_messages(&id).unwrap();
    assert!(
        archived
            .iter()
            .any(|m| m.content.as_deref() == Some("first task"))
    );
    assert!(
        archived
            .iter()
            .any(|m| m.content.as_deref() == Some("first answer"))
    );
    // A cleared session starts fresh, and checkpoints no longer project context.
    store
        .append(&id, &Message::text(Role::User, "fresh start"))
        .unwrap();
    let current = store.messages(&id).unwrap();
    store.checkpoint(&id, &current, &current).unwrap();
    store
        .append(&id, &Message::text(Role::User, "after checkpoint"))
        .unwrap();
    assert_eq!(store.messages(&id).unwrap().len(), 3);
    assert_eq!(store.clear(&id).unwrap(), 2);
    let messages = store.messages(&id).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, Role::System);
}

#[test]
fn checkout_indexes_are_isolated_databases_so_one_writer_cannot_block_another() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let busy = store.try_code_index_lock("repo-a").unwrap().unwrap();
    store.code_index_record_failure(&busy, "seed").unwrap();
    let blocker = rusqlite::Connection::open(index_database(home.path())).unwrap();
    // Creating repo-b's database is file I/O that repo-a's writer cannot
    // influence, and it is slow on Windows CI; keep it out of the timed
    // section so a slow disk is never mistaken for a blocked writer.
    let other = store.try_code_index_lock("repo-b").unwrap().unwrap();
    assert!(store.code_index_status("repo-b").unwrap().is_none());
    blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let started = std::time::Instant::now();
    store
        .code_index_record_failure(&other, "independent")
        .unwrap();
    assert!(store.code_index_status("repo-a").unwrap().is_some());
    assert!(started.elapsed() < std::time::Duration::from_millis(500));
    assert!(
        store
            .code_index_status("repo-b")
            .unwrap()
            .unwrap()
            .status
            .contains("independent")
    );
    blocker.execute_batch("ROLLBACK;").unwrap();
}

#[test]
fn legacy_shared_index_is_removed_on_open() {
    let home = tempfile::tempdir().unwrap();
    for suffix in ["", "-wal", "-shm"] {
        std::fs::write(
            home.path().join(format!("builder-index.sqlite3{suffix}")),
            b"legacy",
        )
        .unwrap();
    }
    let _store = Store::open(home.path()).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        assert!(
            !home
                .path()
                .join(format!("builder-index.sqlite3{suffix}"))
                .exists()
        );
    }
}

#[test]
fn v15_upgrade_and_session_overrides_roundtrip() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("v15 session", "local", home.path(), "system")
        .unwrap();
    drop(store);

    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute_batch("DROP TABLE session_overrides; PRAGMA user_version=15;")
        .unwrap();
    drop(conn);

    let mut migrated = Store::open(home.path()).unwrap();
    assert_eq!(migrated.session(&session).unwrap().title, "v15 session");
    let base = builder_config::Profile::default();
    assert!(
        migrated
            .session_overrides(&session, &base)
            .unwrap()
            .0
            .is_empty()
    );

    let mut overrides = builder_config::ProfileOverrides::default();
    overrides.set_model("qwen4-35b-a3b-ud-q6_k_xl").unwrap();
    overrides
        .apply_assignments(&["temperature=0.3".into(), "reasoning_effort=high".into()])
        .unwrap();
    migrated
        .save_session_profile(&session, "local", "", &overrides)
        .unwrap();
    drop(migrated);

    let mut reopened = Store::open(home.path()).unwrap();
    let (restored, dropped) = reopened.session_overrides(&session, &base).unwrap();
    assert_eq!(restored, overrides);
    assert!(dropped.is_empty(), "{dropped:?}");
    reopened
        .save_session_profile(
            &session,
            "local",
            "",
            &builder_config::ProfileOverrides::default(),
        )
        .unwrap();
    assert!(
        reopened
            .session_overrides(&session, &base)
            .unwrap()
            .0
            .is_empty()
    );
}

#[test]
fn a_session_changes_profile_and_overrides_together_or_not_at_all() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("moving", "local", home.path(), "system")
        .unwrap();
    let mut overrides = builder_config::ProfileOverrides::default();
    overrides.set_model("cloud-model").unwrap();
    store
        .save_session_profile(
            &session,
            "local",
            "",
            &builder_config::ProfileOverrides::default(),
        )
        .unwrap();

    store
        .save_session_profile(&session, "cloud", "", &overrides)
        .unwrap();
    let saved = store.session(&session).unwrap();
    assert_eq!(saved.profile, "cloud");
    let base = builder_config::Profile::default();
    assert_eq!(
        store.session_overrides(&session, &base).unwrap().0,
        overrides
    );
    // No overrides for the new profile removes the old profile's row.
    store
        .save_session_profile(
            &session,
            "local",
            "openai http://old.example/v1",
            &builder_config::ProfileOverrides::default(),
        )
        .unwrap();
    assert_eq!(store.session(&session).unwrap().profile, "local");
    // The endpoint the profile pointed at is saved with it.
    assert_eq!(
        store.session_endpoint(&session).unwrap(),
        "openai http://old.example/v1"
    );
    assert_eq!(store.session_endpoint("no-such-session").unwrap(), "");
    assert!(
        store
            .session_overrides(&session, &base)
            .unwrap()
            .0
            .is_empty()
    );

    // If the overrides cannot be written, the profile does not move either.
    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute_batch("DROP TABLE session_overrides").unwrap();
    drop(conn);
    assert!(
        store
            .save_session_profile(&session, "cloud", "", &overrides)
            .is_err()
    );
    assert_eq!(store.session(&session).unwrap().profile, "local");

    let error = store
        .save_session_profile("no-such-session", "cloud", "", &overrides)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("Unknown session"),
        "{error:#}"
    );
    assert!(
        store
            .save_session_profile(&session, "  ", "", &overrides)
            .is_err()
    );
}

#[test]
fn v16_upgrade_adds_turn_file_checkpoints_and_keeps_earliest_pre_turn_state() {
    use builder_store::TurnFileCheckpointInput;

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("v16 session", "local", home.path(), "system")
        .unwrap();
    drop(store);

    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    conn.execute_batch("DROP TABLE turn_file_checkpoints; PRAGMA user_version=16;")
        .unwrap();
    drop(conn);

    let mut migrated = Store::open(home.path()).unwrap();
    assert!(
        migrated
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &session,
                turn_id: 2,
                path: "src/lib.rs",
                existed: true,
                backup_path: Some(".buildog/backups/first"),
                before_sha256: Some("hash0"),
                after_sha256: Some("hash1"),
            })
            .unwrap()
    );
    // Second edit in the same turn preserves earliest backup/before_sha256 and updates after_sha256.
    assert!(
        !migrated
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &session,
                turn_id: 2,
                path: "src/lib.rs",
                existed: true,
                backup_path: Some(".buildog/backups/second"),
                before_sha256: Some("hash1"),
                after_sha256: Some("hash2"),
            })
            .unwrap()
    );

    let cps = migrated.turn_file_checkpoints_from(&session, 2).unwrap();
    assert_eq!(cps.len(), 1);
    assert!(cps[0].existed);
    assert_eq!(
        cps[0].backup_path.as_deref(),
        Some(".buildog/backups/first")
    );
    assert_eq!(cps[0].before_sha256.as_deref(), Some("hash0"));
    assert_eq!(cps[0].after_sha256.as_deref(), Some("hash2"));
    let kept = migrated.backups_to_keep(&session).unwrap();
    assert!(kept.contains(".buildog/backups/first"));
    assert!(!kept.contains(".buildog/backups/second"));
    // A later turn that changes files is the one whose backups are kept.
    migrated
        .record_turn_file_checkpoint(&TurnFileCheckpointInput {
            session_id: &session,
            turn_id: 5,
            path: "src/main.rs",
            existed: true,
            backup_path: Some(".buildog/backups/third"),
            before_sha256: Some("hash3"),
            after_sha256: Some("hash4"),
        })
        .unwrap();
    let kept = migrated.backups_to_keep(&session).unwrap();
    assert_eq!(kept, [".buildog/backups/third".to_owned()].into());
}

fn sample(conversation: usize, overhead: usize, accepted: usize) -> UsageSample {
    UsageSample {
        conversation,
        overhead,
        accepted,
    }
}

#[test]
fn usage_sample_round_trips_for_its_source() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("usage", "local", home.path(), "system")
        .unwrap();
    store
        .save_usage_sample(&id, "endpoint|model", sample(1200, 300, 700))
        .unwrap();
    drop(store);
    let store = Store::open(home.path()).unwrap();
    assert_eq!(
        store.usage_sample(&id, "endpoint|model").unwrap(),
        Some(sample(1200, 300, 700))
    );
}

#[test]
fn saving_a_usage_sample_replaces_the_previous_one_of_its_source() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("usage", "local", home.path(), "system")
        .unwrap();
    store.save_usage_sample(&id, "a", sample(1, 2, 3)).unwrap();
    store
        .save_usage_sample(&id, "a", sample(10, 20, 30))
        .unwrap();
    assert_eq!(
        store.usage_sample(&id, "a").unwrap(),
        Some(sample(10, 20, 30))
    );
}

#[test]
fn a_session_keeps_one_usage_sample_per_source() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("usage", "local", home.path(), "system")
        .unwrap();
    store.save_usage_sample(&id, "a", sample(1, 2, 3)).unwrap();
    store
        .save_usage_sample(&id, "b", sample(10, 20, 30))
        .unwrap();
    assert_eq!(store.usage_sample(&id, "a").unwrap(), Some(sample(1, 2, 3)));
    assert_eq!(
        store.usage_sample(&id, "b").unwrap(),
        Some(sample(10, 20, 30))
    );
}

#[test]
fn usage_sample_from_another_source_reads_as_none() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("usage", "local", home.path(), "system")
        .unwrap();
    store
        .save_usage_sample(&id, "endpoint|old-model", sample(1, 2, 3))
        .unwrap();
    assert_eq!(store.usage_sample(&id, "endpoint|new-model").unwrap(), None);
}

#[test]
fn session_without_a_usage_sample_reads_as_none() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("usage", "local", home.path(), "system")
        .unwrap();
    let other = store
        .create("other", "local", home.path(), "system")
        .unwrap();
    store
        .save_usage_sample(&other, "a", sample(1, 2, 3))
        .unwrap();
    assert_eq!(store.usage_sample(&id, "a").unwrap(), None);
    assert_eq!(store.usage_sample("missing", "a").unwrap(), None);
}

#[test]
fn usage_sample_source_must_be_bounded_and_non_empty() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("usage", "local", home.path(), "system")
        .unwrap();
    assert!(store.save_usage_sample(&id, "", sample(1, 2, 3)).is_err());
    assert!(store.usage_sample(&id, "").is_err());
    let long = "x".repeat(257);
    assert!(
        store
            .save_usage_sample(&id, &long, sample(1, 2, 3))
            .is_err()
    );
    let max = "x".repeat(256);
    store.save_usage_sample(&id, &max, sample(1, 2, 3)).unwrap();
}

#[test]
fn oversized_usage_sample_is_rejected_and_a_negative_row_reads_as_none() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("usage", "local", home.path(), "system")
        .unwrap();
    assert!(
        store
            .save_usage_sample(&id, "a", sample(usize::MAX, 0, 0))
            .is_err()
    );
    store.save_usage_sample(&id, "a", sample(1, 2, 3)).unwrap();
    let db = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    db.execute("UPDATE usage_samples SET accepted=-1", [])
        .unwrap();
    assert_eq!(store.usage_sample(&id, "a").unwrap(), None);
}

#[test]
fn an_unreadable_usage_sample_row_is_an_error_not_an_absent_sample() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("usage", "local", home.path(), "system")
        .unwrap();
    store.save_usage_sample(&id, "a", sample(1, 2, 3)).unwrap();
    let db = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    db.execute("UPDATE usage_samples SET accepted='unreadable'", [])
        .unwrap();
    assert!(store.usage_sample(&id, "a").is_err());
}

#[test]
fn v17_upgrade_adds_usage_samples_and_keeps_conversations() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("keep me", "local", home.path(), "system")
        .unwrap();
    drop(store);
    let db = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    db.execute_batch("DROP TABLE model_costs; DROP TABLE usage_samples; PRAGMA user_version=17;")
        .unwrap();
    drop(db);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(store.session(&id).unwrap().title, "keep me");
    assert_eq!(store.usage_sample(&id, "a").unwrap(), None);
    store.save_usage_sample(&id, "a", sample(1, 2, 3)).unwrap();
    drop(store);
    let db = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    let version: u32 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 28);
}

/// What resuming a session does to its record: read the overrides and, when
/// any were dropped, write back what was kept.
fn resume_overrides(
    store: &mut Store,
    session: &str,
    profile: &str,
    base: &builder_config::Profile,
) -> (builder_config::ProfileOverrides, Vec<String>) {
    let (restored, dropped) = store.session_overrides(session, base).unwrap();
    if !dropped.is_empty() {
        store
            .save_session_profile(session, profile, &base.endpoint_key(), &restored)
            .unwrap();
    }
    (restored, dropped)
}

#[test]
fn resuming_rewrites_saved_overrides_after_dropping_entries() {
    use builder_config::{OverrideAction, Profile};

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("resume", "local", home.path(), "system")
        .unwrap();
    let base = Profile::default();
    let row = || -> Option<String> {
        rusqlite::Connection::open(home.path().join("buildog.sqlite3"))
            .unwrap()
            .query_row(
                "SELECT overrides FROM session_overrides WHERE session_id=?1",
                [&session],
                |r| r.get(0),
            )
            .ok()
    };
    let write_row = |json: &str| {
        let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO session_overrides(session_id, overrides, updated_at) VALUES (?1, ?2, 'now')",
            rusqlite::params![&session, json],
        )
        .unwrap();
    };

    // Some entries survive: the row keeps exactly those.
    write_row(
        r#"{"entries":{"retired_setting":{"action":"set","value":"1"},"model":{"action":"set","value":"qwen4"}}}"#,
    );
    let (restored, dropped) = resume_overrides(&mut store, &session, "local", &base);
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert_eq!(
        restored.get("model"),
        Some(OverrideAction::Set("qwen4".into()))
    );
    let saved = row().expect("surviving entries stay saved");
    assert!(!saved.contains("retired_setting"), "{saved}");
    assert!(
        resume_overrides(&mut store, &session, "local", &base)
            .1
            .is_empty()
    );

    // Every entry dropped: the row is deleted, so the next resume is silent.
    write_row(r#"{"entries":{"retired_setting":{"action":"set","value":"1"}}}"#);
    let (restored, dropped) = resume_overrides(&mut store, &session, "local", &base);
    assert!(restored.is_empty());
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert_eq!(row(), None, "a stale row would warn on every resume");
    assert!(
        resume_overrides(&mut store, &session, "local", &base)
            .1
            .is_empty()
    );
}

#[test]
fn provider_state_survives_the_journal_and_a_checkpoint() {
    use builder_config::Api;
    use builder_core::domain::protocol::{Message, ProviderState, Role};
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("state", "local", home.path(), "system")
        .unwrap();
    let assistant = Message {
        provider_state: Some(ProviderState {
            api: Api::Gemini,
            model: Some("m".into()),
            endpoint: Some("https://e".into()),
            data: serde_json::json!({"text": null, "calls": {"call_1": "sig"}}),
        }),
        ..Message::text(Role::Assistant, "answer")
    };
    store
        .append(&id, &Message::text(Role::User, "question"))
        .unwrap();
    store.append(&id, &assistant).unwrap();
    // A reopened store, as on resume, returns the state unchanged.
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(store.messages(&id).unwrap().last(), Some(&assistant));
    // The context a checkpoint keeps is the same messages, state included.
    let kept = store.messages(&id).unwrap();
    store.checkpoint(&id, &kept, &kept).unwrap();
    assert_eq!(
        store.checkpoint_messages(&id).unwrap().unwrap().last(),
        Some(&assistant)
    );
}

fn reported(prompt: u64, output: u64) -> builder_core::domain::protocol::Usage {
    builder_core::domain::protocol::Usage {
        prompt_tokens: Some(prompt),
        completion_tokens: Some(output),
        cached_tokens: Some(10),
        ..Default::default()
    }
}

#[test]
fn the_usage_ledger_adds_each_response_to_its_model() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store.create("t", "p", home.path(), "s").unwrap();
    assert!(store.session_usage(&id).unwrap().is_empty());
    store.record_usage(&id, "big", &reported(100, 5)).unwrap();
    store.record_usage(&id, "big", &reported(200, 7)).unwrap();
    store.record_usage(&id, "local", &reported(50, 1)).unwrap();
    let usage = store.session_usage(&id).unwrap();
    let big = usage.iter().find(|u| u.model == "big").unwrap();
    assert_eq!(
        (
            big.calls,
            big.prompt_tokens,
            big.cached_tokens,
            big.output_tokens
        ),
        (2, 300, 20, 12)
    );
    let local = usage.iter().find(|u| u.model == "local").unwrap();
    assert_eq!((local.calls, local.prompt_tokens), (1, 50));
}

#[test]
fn a_subagent_records_into_its_parents_ledger_and_survives_reopening() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let parent = store.create("t", "p", home.path(), "s").unwrap();
    let child = store
        .create_subagent(&parent, "call-1", "child", "s")
        .unwrap();
    store.record_usage(&parent, "m", &reported(1, 1)).unwrap();
    let mut other_connection = store.reopen().unwrap();
    other_connection
        .record_usage(&child, "m", &reported(1, 1))
        .unwrap();
    drop(other_connection);
    drop(store);
    let store = Store::open(home.path()).unwrap();
    assert_eq!(store.session_usage(&parent).unwrap()[0].calls, 2);
    assert_eq!(store.session_usage(&child).unwrap()[0].calls, 2);
}

/// A journal the build that still priced calls wrote has `usd` columns in its
/// ledger. It opens, its sessions load and resume, and its token counts read.
#[test]
fn a_journal_from_the_build_that_priced_calls_still_opens_and_resumes() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store.create("keep me", "p", home.path(), "s").unwrap();
    drop(store);
    let db = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    db.execute_batch(
        "DROP TABLE model_costs;
         CREATE TABLE model_costs (
            session_id TEXT NOT NULL REFERENCES sessions(id),
            model TEXT NOT NULL,
            calls INTEGER NOT NULL,
            unpriced_calls INTEGER NOT NULL,
            prompt_tokens INTEGER NOT NULL,
            cached_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            usd REAL NOT NULL,
            PRIMARY KEY(session_id, model));",
    )
    .unwrap();
    db.execute(
        "INSERT INTO model_costs VALUES (?1,'big',2,0,300,20,12,0.75)",
        [&id],
    )
    .unwrap();
    drop(db);
    let store = Store::open(home.path()).unwrap();
    assert_eq!(store.session(&id).unwrap().title, "keep me");
    let usage = store.session_usage(&id).unwrap();
    assert_eq!(
        (
            usage[0].calls,
            usage[0].prompt_tokens,
            usage[0].output_tokens
        ),
        (2, 300, 12)
    );
}

#[test]
fn a_runtime_note_belongs_to_the_turn_it_arrives_in() {
    use builder_core::domain::{
        markers::{ATTACHMENT_HEADER, RUNTIME_PREFIX},
        memory::MemoryReader,
        protocol::{Message, Role},
        research::ResearchRepository,
    };
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("note", "local", home.path(), "system")
        .unwrap();
    let mut sent = vec![
        Message::text(Role::User, format!("{ATTACHMENT_HEADER}a.rs")),
        Message {
            content: None,
            ..Message::text(Role::User, "")
        },
    ];
    for message in &sent {
        store.append(&id, message).unwrap();
    }
    store
        .interrupt_turn_with_context(&id, Some("fix the lock"), Some("[Attached file: a.rs]"))
        .unwrap();
    sent.push(Message::text(Role::User, "fix the lock"));
    let request = store.latest_user_seq(&id).unwrap();
    let note = Message::text(
        Role::User,
        format!("{RUNTIME_PREFIX}, not a new request] a report"),
    );
    store.append(&id, &note).unwrap();
    // A note saved before the rename, in a migrated chat.
    let old_note = Message::text(Role::User, "[Builder runtime, not a new request] a report");
    store.append(&id, &old_note).unwrap();

    // Every query agrees with `Message::is_from_user`.
    assert!(sent.iter().all(Message::is_from_user));
    assert!(!note.is_from_user() && !old_note.is_from_user());
    let said: Vec<Message> = store
        .user_sources(&id)
        .unwrap()
        .into_iter()
        .map(|(_, message)| message)
        .collect();
    assert_eq!(said, sent);
    assert_eq!(store.memory_user_messages(&id, 0, 8).unwrap().len(), 3);
    assert_eq!(store.memory_latest_user(&id).unwrap().unwrap().0, request);
    assert_eq!(store.research_user_query(&id).unwrap(), "fix the lock");
    assert_eq!(store.latest_user_seq(&id).unwrap(), request);
    assert!(store.turn_context(&id).unwrap().is_some());
    assert_eq!(store.active_user_turn_seqs(&id).unwrap().len(), 3);

    // The model still has to answer it, and a rewind takes it with its turn.
    assert!(store.chat_pending(&id).unwrap());
    assert_eq!(rewind(&mut store, &id).unwrap().0, "fix the lock");
    assert!(!store.messages(&id).unwrap().contains(&note));
}

#[test]
fn turn_context_follows_its_turn_and_never_becomes_the_prompt() {
    use builder_core::domain::protocol::{Message, Role};
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("context", "local", home.path(), "system")
        .unwrap();
    assert_eq!(store.turn_context(&id).unwrap(), None);
    store
        .interrupt_turn_with_context(&id, Some("explain this"), Some("[Attached file: a.rs]"))
        .unwrap();
    assert_eq!(
        store.turn_context(&id).unwrap().as_deref(),
        Some("[Attached file: a.rs]")
    );
    // The saved message is the prompt alone, and so is what a rewind returns.
    let messages = store.messages(&id).unwrap();
    assert_eq!(messages.len(), 2, "the system message and the prompt");
    assert_eq!(messages[1].content.as_deref(), Some("explain this"));
    store
        .append(&id, &Message::text(Role::Assistant, "an answer"))
        .unwrap();
    // The next turn has none of the previous turn's context.
    store
        .interrupt_turn(&id, Some("and another thing"))
        .unwrap();
    assert_eq!(store.turn_context(&id).unwrap(), None);
    assert_eq!(rewind(&mut store, &id).unwrap().0, "and another thing");
    assert!(store.turn_context(&id).unwrap().is_some());
    // Rewinding the turn the context belongs to takes it away; it survives a restart before that.
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    assert!(store.turn_context(&id).unwrap().is_some());
    assert_eq!(rewind(&mut store, &id).unwrap().0, "explain this");
    assert_eq!(store.turn_context(&id).unwrap(), None);
    // A replacement turn is a new message and starts without it.
    store.interrupt_turn(&id, Some("replacement")).unwrap();
    assert_eq!(store.turn_context(&id).unwrap(), None);
}

#[test]
fn a_version_19_journal_upgrades_with_turn_context_and_schedule_requests() {
    let home = tempfile::tempdir().unwrap();
    drop(Store::open(home.path()).unwrap());
    let db = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    db.execute_batch(
        "DROP TABLE turn_context; DROP TABLE schedule_requests; PRAGMA user_version=19;",
    )
    .unwrap();
    drop(db);
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("keep me", "local", home.path(), "system")
        .unwrap();
    store
        .interrupt_turn_with_context(&id, Some("prompt"), Some("context"))
        .unwrap();
    assert_eq!(store.turn_context(&id).unwrap().as_deref(), Some("context"));
    let db = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        28
    );
    db.query_row("SELECT COUNT(*) FROM schedule_requests", [], |r| {
        r.get::<_, u32>(0)
    })
    .unwrap();
}

fn tiny_png() -> Vec<u8> {
    let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    data.extend(4u32.to_be_bytes());
    data.extend(3u32.to_be_bytes());
    data.extend([8, 6, 0, 0, 0]);
    data
}

#[test]
fn an_image_is_stored_once_and_the_journal_holds_only_the_reference() {
    use builder_core::domain::protocol::{Message, Role};
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store.create("img", "local", home.path(), "system").unwrap();
    let data = tiny_png();
    let first = ImageRef::attach("a.png", &data).unwrap();
    let second = ImageRef::attach("copy.png", &data).unwrap();
    assert_eq!(first.hash, second.hash);
    // Attaching keeps the bytes with the reference and stores nothing.
    assert_eq!(store.image_count().unwrap(), 0);
    assert_eq!(store.image_data(&first).unwrap(), None);

    let message = Message::text(Role::User, "look [image: a.png]").with_images(vec![first.clone()]);
    store.append(&id, &message).unwrap();
    assert_eq!(store.image_count().unwrap(), 1);
    assert_eq!(store.image_data(&first).unwrap(), Some(data));
    let saved = store.messages(&id).unwrap().pop().unwrap();
    assert_eq!(saved.images, vec![first]);
    assert!(saved.images[0].data.is_none());
    // A text-only message serializes without an `images` key.
    let plain = serde_json::to_string(&Message::text(Role::User, "hi")).unwrap();
    assert!(!plain.contains("images"));
    assert!(ImageRef::attach("x.png", b"not an image").is_err());
}

#[test]
fn the_same_picture_under_two_names_keeps_a_marker_for_each() {
    use builder_core::domain::protocol::{Message, Role};
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store.create("img", "local", home.path(), "system").unwrap();
    let a = ImageRef::attach("a.png", &tiny_png()).unwrap();
    let b = ImageRef::attach("b.png", &tiny_png()).unwrap();
    assert_eq!(a.hash, b.hash);
    store
        .append(
            &id,
            &Message::text(Role::User, "two").with_images(vec![a, b]),
        )
        .unwrap();
    rusqlite::Connection::open(home.path().join("buildog.sqlite3"))
        .unwrap()
        .execute("UPDATE image_blobs SET last_used=1", [])
        .unwrap();
    assert_eq!(store.expire_images(30).unwrap(), 1);
    let page = serde_json::to_value(store.history_page(&id, i64::MAX, false).unwrap()).unwrap();
    assert_eq!(
        page["entries"].as_array().unwrap().last().unwrap()["image_markers"],
        serde_json::json!({
            "0": "[image no longer stored: a.png]",
            "1": "[image no longer stored: b.png]",
        })
    );
}

#[test]
fn the_transcript_names_each_picture_whose_bytes_expired() {
    use builder_core::domain::protocol::{Message, Role};
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store.create("img", "local", home.path(), "system").unwrap();
    let kept = ImageRef::attach("kept.png", &tiny_png()).unwrap();
    let mut other = tiny_png();
    other.push(1);
    let gone = ImageRef::attach("gone.png", &other).unwrap();
    let message = Message::text(Role::User, "two").with_images(vec![kept.clone(), gone.clone()]);
    store.append(&id, &message).unwrap();
    let page = |store: &Store| {
        serde_json::to_value(store.history_page(&id, i64::MAX, false).unwrap()).unwrap()
    };
    assert!(
        page(&store)["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e.get("image_markers").is_none())
    );
    // `gone.png` was last used long ago; the other is used now.
    rusqlite::Connection::open(home.path().join("buildog.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE image_blobs SET last_used=1 WHERE hash=?1",
            [&gone.hash],
        )
        .unwrap();
    assert_eq!(store.expire_images(30).unwrap(), 1);
    let all = page(&store);
    let entry = all["entries"].as_array().unwrap().last().unwrap();
    assert_eq!(
        entry["image_markers"],
        serde_json::json!({ "1": "[image no longer stored: gone.png]" })
    );
    // The reference stays on the message; only the bytes are gone.
    assert_eq!(entry["message"]["images"].as_array().unwrap().len(), 2);
    assert_eq!(store.image_data(&gone).unwrap(), None);
    assert!(store.image_data(&kept).unwrap().is_some());
}

#[test]
fn session_state_round_trips_and_belongs_to_a_session() {
    use builder_core::domain::routing::{
        MacroPhase, RoutingRecord, RoutingRepository, WorkflowRecord, WorkflowStage,
    };
    use builder_core::domain::session::{ApprovalMode, SessionApproval, SessionStateRepository};
    use std::collections::BTreeMap;

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("state", "local", home.path(), "system")
        .unwrap();
    assert_eq!(store.routing(&id).unwrap(), None);
    assert_eq!(store.approval(&id).unwrap(), None);
    assert!(store.observed(&id).unwrap().is_empty());

    let routing = RoutingRecord {
        home: Some("local".into()),
        phase: MacroPhase::Review,
        plan_mode: false,
        escalated: true,
        reviewing: true,
        review_profile: Some("claude".into()),
        role_pending: false,
        stall_handoff: 7,
        unavailable: vec![("local".into(), "qwen".into())],
        home_model: Some("other".into()),
        superseded_model: Some("chosen".into()),
        workflow: Some(WorkflowRecord {
            stage: WorkflowStage::Reviewing { cycle: 2 },
            max_review_cycles: 3,
            has_reviewer: true,
        }),
    };
    let approval = SessionApproval {
        mode: ApprovalMode::ReadOnly,
        locked: true,
    };
    let observed = BTreeMap::from([(home.path().join("src/lib.rs"), "abc".to_owned())]);
    store.save_routing(&id, &routing).unwrap();
    store.save_approval(&id, &approval).unwrap();
    store.save_observed(&id, &observed).unwrap();

    // Each column is written alone: saving one leaves the others as they were,
    // and a reopened store reads all three back.
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(store.routing(&id).unwrap(), Some(routing.clone()));
    assert_eq!(store.approval(&id).unwrap(), Some(approval));
    assert_eq!(store.observed(&id).unwrap(), observed);

    store.forget_routing(&id).unwrap();
    assert_eq!(store.routing(&id).unwrap(), None);
    assert_eq!(store.approval(&id).unwrap(), Some(approval));
    assert_eq!(store.observed(&id).unwrap(), observed);

    // A cleared conversation takes its routing and seen files with it; the
    // session's approval mode stays.
    store.save_routing(&id, &routing).unwrap();
    store.clear(&id).unwrap();
    assert_eq!(store.routing(&id).unwrap(), None);
    assert!(store.observed(&id).unwrap().is_empty());
    assert_eq!(store.approval(&id).unwrap(), Some(approval));

    assert!(store.save_routing("no-such-session", &routing).is_err());
    assert!(store.save_approval("no-such-session", &approval).is_err());
}

#[test]
fn subagent_reports_wait_for_delivery_and_a_restart_interrupts_the_running() {
    use builder_core::domain::session::SessionLocks;
    use builder_core::domain::subagent::{
        INTERRUPTED_REPORT, SavedReport, SubagentFinishMeta, SubagentMode, SubagentRepository,
        SubagentStartMeta, SubagentStatus,
    };

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let parent = store
        .create("parent", "local", home.path(), "system")
        .unwrap();
    let done = store
        .create_subagent(&parent, "a", "done", "system")
        .unwrap();
    let live = store
        .create_subagent(&parent, "b", "live", "system")
        .unwrap();
    let cut = store
        .create_subagent(&parent, "c", "cut", "system")
        .unwrap();
    let elsewhere = store
        .create_subagent(&parent, "d", "elsewhere", "system")
        .unwrap();
    let foreground = store
        .create_subagent(&parent, "e", "foreground", "system")
        .unwrap();
    for (id, mode) in [
        (&done, SubagentMode::Background),
        (&live, SubagentMode::Background),
        (&cut, SubagentMode::Background),
        (&elsewhere, SubagentMode::Background),
        (&foreground, SubagentMode::Foreground),
    ] {
        store
            .record_subagent_start(
                id,
                &SubagentStartMeta {
                    description: "task",
                    model: "m",
                    isolation: builder_core::domain::subagent::SubagentIsolation::ReadOnly,
                    mode,
                    context_window: None,
                },
            )
            .unwrap();
    }
    let finish = |report: Option<SavedReport<'static>>| SubagentFinishMeta {
        status: SubagentStatus::Completed,
        actions: 3,
        context_used: 10,
        context_window: Some(100),
        total_tokens: 50,
        elapsed_ms: 5,
        summary: Some("summary"),
        error: None,
        report,
    };

    // A report handed straight to a waiting call is saved delivered; one
    // queued waits for delivery from the same write.
    store
        .finish_subagent(
            &done,
            &finish(Some(SavedReport {
                text: "the report",
                delivered: true,
            })),
        )
        .unwrap();
    assert!(store.undelivered_reports(&parent).unwrap().is_empty());
    store
        .finish_subagent(
            &done,
            &finish(Some(SavedReport {
                text: "the report",
                delivered: false,
            })),
        )
        .unwrap();
    assert_eq!(store.undelivered_reports(&parent).unwrap().len(), 1);
    store
        .set_subagents_delivered(std::slice::from_ref(&done), true)
        .unwrap();
    assert!(store.undelivered_reports(&parent).unwrap().is_empty());
    store
        .set_subagents_delivered(std::slice::from_ref(&done), false)
        .unwrap();

    // A restart: `live` is still run by this process, `elsewhere` by another
    // one (which holds its session), `cut` and `foreground` by none. The
    // foreground one's interruption is its parent's interrupted call, so it
    // is not delivered again.
    let other_process = Store::open(home.path()).unwrap().lock(&elsewhere).unwrap();
    assert_eq!(
        store
            .interrupt_subagents(&parent, std::slice::from_ref(&live))
            .unwrap(),
        2
    );
    assert_eq!(
        store.subagent(&foreground).unwrap().unwrap().status,
        SubagentStatus::Failed
    );
    assert_eq!(
        store.subagent(&elsewhere).unwrap().unwrap().status,
        SubagentStatus::Running
    );
    drop(other_process);
    let reports = store.undelivered_reports(&parent).unwrap();
    let got: Vec<(&str, &str)> = reports
        .iter()
        .map(|r| (r.record.session_id.as_str(), r.report.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            (done.as_str(), "the report"),
            (cut.as_str(), INTERRUPTED_REPORT)
        ]
    );
    assert_eq!(
        store.subagent(&cut).unwrap().unwrap().status,
        SubagentStatus::Failed
    );
    assert_eq!(
        store.subagent(&live).unwrap().unwrap().status,
        SubagentStatus::Running
    );
    // Once that process is gone, its subagent is interrupted too.
    assert_eq!(
        store
            .interrupt_subagents(&parent, std::slice::from_ref(&live))
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .interrupt_subagents(&parent, std::slice::from_ref(&live))
            .unwrap(),
        0
    );
    store
        .set_subagents_delivered(std::slice::from_ref(&elsewhere), true)
        .unwrap();

    // A finish without a report keeps the one saved, and its delivery.
    store.finish_subagent(&done, &finish(None)).unwrap();
    assert_eq!(
        store.undelivered_reports(&parent).unwrap()[0].report,
        "the report"
    );

    store
        .set_subagents_delivered(&[done.clone(), cut.clone()], true)
        .unwrap();
    assert!(store.undelivered_reports(&parent).unwrap().is_empty());
}

#[test]
fn resolve_handles_prefix_edge_cases_and_literal_like_metacharacters() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = Store::open(home.path()).unwrap();
    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    let seed = |id: &str, title: &str| {
        conn.execute(
            "INSERT INTO sessions(id, title, profile, workspace, updated_at) VALUES (?1,?2,?3,?4,?5)",
            rusqlite::params![
                id,
                title,
                "local",
                workspace.path().to_string_lossy(),
                "2026-01-01T00:00:00Z",
            ],
        )
        .unwrap();
    };

    // Empty prefix is always rejected before querying the sessions table.
    assert!(store.resolve("").unwrap_err().to_string().contains("empty"));
    assert!(
        store
            .resolve("missing")
            .unwrap_err()
            .to_string()
            .contains("matched 0")
    );

    // 1 session: unique prefix and exact ID resolve; empty prefix still refused.
    seed("aaaa-1111", "first");
    assert!(store.resolve("").unwrap_err().to_string().contains("empty"));
    assert_eq!(store.resolve("aaaa").unwrap().id, "aaaa-1111");
    assert_eq!(store.resolve("aaaa-1111").unwrap().id, "aaaa-1111");
    // Exact BINARY comparison: case mismatch and SQL LIKE wildcards do not match.
    assert!(
        store
            .resolve("AAAA")
            .unwrap_err()
            .to_string()
            .contains("matched 0")
    );
    assert!(
        store
            .resolve("%")
            .unwrap_err()
            .to_string()
            .contains("matched 0")
    );
    assert!(
        store
            .resolve("_")
            .unwrap_err()
            .to_string()
            .contains("matched 0")
    );
    assert!(
        store
            .resolve("a_aa")
            .unwrap_err()
            .to_string()
            .contains("matched 0")
    );
    assert!(
        store
            .resolve("a%")
            .unwrap_err()
            .to_string()
            .contains("matched 0")
    );

    // 2+ sessions: shared prefix is bounded by LIMIT 2 and fails as ambiguous;
    // unique prefix and exact ID still resolve cleanly.
    seed("aaaa-2222", "second");
    seed("aaaa-3333", "third");
    seed("bbbb-3333", "fourth");
    assert!(store.resolve("").unwrap_err().to_string().contains("empty"));
    assert!(
        store
            .resolve("aaaa-")
            .unwrap_err()
            .to_string()
            .contains("matched 2")
    );
    assert_eq!(store.resolve("aaaa-1").unwrap().id, "aaaa-1111");
    assert_eq!(store.resolve("aaaa-2222").unwrap().id, "aaaa-2222");
    assert_eq!(store.resolve("b").unwrap().id, "bbbb-3333");
    assert!(
        store
            .resolve("zzzz")
            .unwrap_err()
            .to_string()
            .contains("matched 0")
    );

    // Literal SQL LIKE metacharacters (`%`, `_`) in session IDs and prefixes
    // match only their exact literal BINARY prefixes, never acting as wildcards.
    seed("%pct-session", "percent");
    seed("_under-session", "underscore");
    assert_eq!(store.resolve("%").unwrap().id, "%pct-session");
    assert_eq!(store.resolve("%pct").unwrap().id, "%pct-session");
    assert_eq!(store.resolve("_").unwrap().id, "_under-session");
    assert_eq!(store.resolve("_under").unwrap().id, "_under-session");
    assert!(
        store
            .resolve("b%")
            .unwrap_err()
            .to_string()
            .contains("matched 0")
    );
    assert!(
        store
            .resolve("b_bb")
            .unwrap_err()
            .to_string()
            .contains("matched 0")
    );
    assert!(store.resolve("").unwrap_err().to_string().contains("empty"));
}

#[test]
fn clear_missing_session_and_rewind_overflow_and_checkpoint_active_seq_invariants() {
    use builder_core::domain::protocol::{Message, Role};
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();

    // Clearing a non-existent session must return "Session not found", not a SQLite NULL error.
    let err = store.clear("does-not-exist").unwrap_err();
    assert_eq!(err.to_string(), "Session not found");

    let session = store
        .create("invariants", "local", dir.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "turn 1"))
        .unwrap();
    store
        .append(&session, &Message::text(Role::Assistant, "ans 1"))
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "turn 2"))
        .unwrap();
    store
        .append(&session, &Message::text(Role::Assistant, "ans 2"))
        .unwrap();

    // `usize::MAX` turns must not wrap to `-1` and bypass LIMIT.
    let overflow_err = store
        .rewind_turns(&session, usize::MAX, false, false)
        .unwrap_err();
    assert!(
        overflow_err.to_string().contains("only 2 active turn(s)"),
        "{overflow_err:#}"
    );

    // Rewind turn 2 so higher seq rows exist with active=0, then checkpoint active history.
    store.rewind_turns(&session, 1, false, false).unwrap();
    let expected = store.messages(&session).unwrap();
    store
        .checkpoint(
            &session,
            &expected,
            &[Message::text(Role::System, "summary")],
        )
        .unwrap();
    let db = rusqlite::Connection::open(dir.path().join("buildog.sqlite3")).unwrap();
    let max_active: i64 = db
        .query_row(
            "SELECT MAX(seq) FROM messages WHERE session_id=?1 AND active=1",
            [&session],
            |r| r.get(0),
        )
        .unwrap();
    let through: i64 = db
        .query_row(
            "SELECT through_seq FROM context_checkpoints WHERE session_id=?1 AND active=1",
            [&session],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(through, max_active);

    // Atomic side-effect-free closure closes once and is idempotent on repeat.
    assert!(
        store
            .claim_side_effect_free_tool(&session, "c_read")
            .unwrap()
    );
    assert!(
        store
            .close_interrupted_side_effect_free_tool(&session, "c_read")
            .unwrap()
    );
    assert!(
        !store
            .close_interrupted_side_effect_free_tool(&session, "c_read")
            .unwrap()
    );
}

#[test]
fn research_records_limited_skips_null_and_non_research_rows_before_applying_limit() {
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    use builder_core::domain::research::ResearchRepository;

    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let session = store
        .create("research", "local", dir.path(), "system")
        .unwrap();
    let workspace = dunce::canonicalize(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let add_research = |store: &mut Store, call_id: &str, args: &str, result: Option<&str>| {
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls.push(ToolCall {
            id: call_id.into(),
            kind: "function".into(),
            function: Function {
                name: "research".into(),
                arguments: args.into(),
            },
        });
        store.append(&session, &assistant).unwrap();
        store.claim_tool(&session, call_id).unwrap();
        if let Some(res) = result {
            store.complete_tool(&session, call_id, res).unwrap();
        } else {
            let db = rusqlite::Connection::open(dir.path().join("buildog.sqlite3")).unwrap();
            db.execute(
                "UPDATE tool_runs SET state='finished', result=NULL WHERE session_id=?1 AND call_id=?2",
                rusqlite::params![&session, call_id],
            )
            .unwrap();
            store
                .append(&session, &Message::tool(call_id, String::new()))
                .unwrap();
        }
    };

    let valid_args = r#"{"request":{"operation":"plan","criteria":["ok"]}}"#;
    let valid_res = r#"{"builder_research":1,"ok":true}"#;
    add_research(&mut store, "c_valid_1", valid_args, Some(valid_res));
    add_research(&mut store, "c_valid_2", valid_args, Some(valid_res));
    // Newer rows: one NULL result and two non-research error payloads that filter out in Rust.
    add_research(&mut store, "c_null", valid_args, None);
    add_research(&mut store, "c_skip_1", valid_args, Some("plain error"));
    add_research(&mut store, "c_skip_2", valid_args, Some("another error"));

    let records = store.research_records_limited(&workspace, 2).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].call_id, "c_valid_2");
    assert_eq!(records[1].call_id, "c_valid_1");
}

#[test]
fn schema_v25_upgrades_to_v26_with_missing_indexes() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let db = rusqlite::Connection::open(dir.path().join("buildog.sqlite3")).unwrap();
    db.execute_batch(
        "DROP INDEX IF EXISTS context_checkpoints_session_id;
         DROP INDEX IF EXISTS attempts_session_status;
         DROP INDEX IF EXISTS schedule_runs_status_occurrence;
         PRAGMA user_version=25;",
    )
    .unwrap();
    drop(db);

    drop(Store::open(dir.path()).unwrap());
    let db = rusqlite::Connection::open(dir.path().join("buildog.sqlite3")).unwrap();
    let version: u32 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 28);
    let has_mask_watermark: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_state') WHERE name='mask_watermark')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        has_mask_watermark,
        "mask_watermark column missing after v27 migration"
    );
    for idx in [
        "context_checkpoints_session_id",
        "attempts_session_status",
        "schedule_runs_status_occurrence",
        "sessions_workspace_updated",
    ] {
        let present: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
                [idx],
                |r| r.get(0),
            )
            .unwrap();
        assert!(present, "index {idx} missing after v26 migration");
    }
}

#[test]
fn history_page_batches_image_markers_across_messages_and_shared_hashes() {
    use builder_core::domain::protocol::{Message, Role};

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("batch-img", "local", home.path(), "system")
        .unwrap();

    let kept_bytes = tiny_png();
    let mut expired_a_bytes = tiny_png();
    expired_a_bytes.push(1);
    let mut expired_b_bytes = tiny_png();
    expired_b_bytes.push(2);

    let kept = ImageRef::attach("kept.png", &kept_bytes).unwrap();
    let exp_a1 = ImageRef::attach("exp_a1.png", &expired_a_bytes).unwrap();
    let exp_a2 = ImageRef::attach("exp_a2.png", &expired_a_bytes).unwrap();
    let exp_b = ImageRef::attach("exp_b.png", &expired_b_bytes).unwrap();

    store
        .append(
            &id,
            &Message::text(Role::User, "msg1").with_images(vec![kept.clone(), exp_a1.clone()]),
        )
        .unwrap();
    store
        .append(&id, &Message::text(Role::Assistant, "text only"))
        .unwrap();
    store
        .append(
            &id,
            &Message::text(Role::User, "msg2").with_images(vec![exp_a2, kept, exp_b.clone()]),
        )
        .unwrap();

    let conn = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    for hash in [&exp_a1.hash, &exp_b.hash] {
        conn.execute("UPDATE image_blobs SET last_used=1 WHERE hash=?1", [hash])
            .unwrap();
    }
    drop(conn);
    assert_eq!(store.expire_images(30).unwrap(), 2);

    let page = store.history_page(&id, i64::MAX, false).unwrap();
    assert_eq!(page.entries.len(), 4);
    assert!(page.entries[0].image_markers.is_empty());
    assert_eq!(page.entries[1].image_markers.len(), 1);
    assert_eq!(
        page.entries[1].image_markers.get(&1).map(String::as_str),
        Some("[image no longer stored: exp_a1.png]")
    );
    assert!(page.entries[2].image_markers.is_empty());
    assert_eq!(page.entries[3].image_markers.len(), 2);
    assert_eq!(
        page.entries[3].image_markers.get(&0).map(String::as_str),
        Some("[image no longer stored: exp_a2.png]")
    );
    assert_eq!(
        page.entries[3].image_markers.get(&2).map(String::as_str),
        Some("[image no longer stored: exp_b.png]")
    );
}

#[test]
fn research_workflow_tracks_plan_turn_finish_and_close_across_messages() {
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    use builder_core::domain::research::ResearchRepository;

    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let session = store
        .create("workflow", "local", dir.path(), "system")
        .unwrap();
    let workspace = dunce::canonicalize(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();

    assert!(store.research_workflow(&session).unwrap().is_none());
    assert!(store.research_records(&workspace).unwrap().is_empty());

    store
        .append(&session, &Message::text(Role::User, "investigate bug"))
        .unwrap();
    let user_turn_seq = store.latest_user_seq(&session).unwrap();

    // Add noise tool messages to exercise non-research filtering.
    for i in 0..10 {
        let call_id = format!("noise_{i}");
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls.push(ToolCall {
            id: call_id.clone(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: "{}".into(),
            },
        });
        store.append(&session, &assistant).unwrap();
        store.claim_tool(&session, &call_id).unwrap();
        store.complete_tool(&session, &call_id, "ok").unwrap();
    }

    let add_research = |store: &mut Store, call_id: &str, args: &str, result: &str| {
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls.push(ToolCall {
            id: call_id.into(),
            kind: "function".into(),
            function: Function {
                name: "research".into(),
                arguments: args.into(),
            },
        });
        store.append(&session, &assistant).unwrap();
        store.claim_tool(&session, call_id).unwrap();
        store.complete_tool(&session, call_id, result).unwrap();
    };

    let plan_args = r#"{"request":{"operation":"plan","criteria":["all tests pass"]}}"#;
    let ok_res = r#"{"builder_research":1,"ok":true}"#;
    add_research(&mut store, "plan_1", plan_args, ok_res);

    let wf = store.research_workflow(&session).unwrap().unwrap();
    assert_eq!(wf.plan.call_id, "plan_1");
    assert_eq!(wf.turn, user_turn_seq);

    // Verify failure fallback produces a synthetic builder_research record.
    let verify_args = r#"{"request":{"operation":"verify","criterion":"all tests pass","command":"cargo test","dependencies":[]}}"#;
    add_research(&mut store, "verify_1", verify_args, "exit status 1");
    let records = store.research_records(&workspace).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].call_id, "verify_1");
    assert_eq!(records[0].result["passed"], false);
    assert_eq!(records[1].call_id, "plan_1");

    // Finishing without a subsequent user message keeps the workflow open.
    let finish_args =
        r#"{"request":{"operation":"finish","outcome":"verified","explanation":"done"}}"#;
    add_research(&mut store, "finish_1", finish_args, ok_res);
    assert_eq!(
        store
            .research_workflow(&session)
            .unwrap()
            .unwrap()
            .plan
            .call_id,
        "plan_1"
    );

    // Once the user speaks after finish, the workflow closes.
    store
        .append(&session, &Message::text(Role::User, "next task"))
        .unwrap();
    assert!(store.research_workflow(&session).unwrap().is_none());

    // Starting a second plan opens a fresh workflow on the new user turn.
    let second_turn_seq = store.latest_user_seq(&session).unwrap();
    add_research(&mut store, "plan_2", plan_args, ok_res);
    let wf2 = store.research_workflow(&session).unwrap().unwrap();
    assert_eq!(wf2.plan.call_id, "plan_2");
    assert_eq!(wf2.turn, second_turn_seq);
}

#[test]
fn rewind_closes_mixed_pending_tool_runs_and_records_notice() {
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    use builder_store::ToolOutcome;

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("rewind-tools", "local", home.path(), "system")
        .unwrap();

    store
        .append(&id, &Message::text(Role::User, "run batch"))
        .unwrap();
    let mut assistant = Message::text(Role::Assistant, "");
    for name in ["started_mut", "started_free", "queued_only"] {
        assistant.tool_calls.push(ToolCall {
            id: name.into(),
            kind: "function".into(),
            function: Function {
                name: "shell".into(),
                arguments: "{}".into(),
            },
        });
    }
    store.append(&id, &assistant).unwrap();
    assert!(store.claim_tool(&id, "started_mut").unwrap());
    assert!(
        store
            .claim_side_effect_free_tool(&id, "started_free")
            .unwrap()
    );

    let outcome = store.rewind_turns(&id, 1, true, false).unwrap();
    assert_eq!(outcome.prompt, "run batch");
    assert_eq!(outcome.uncertain, 1);
    let outcomes = store.tool_outcomes(&id).unwrap();
    assert_eq!(outcomes["started_mut"], ToolOutcome::Uncertain);
    assert_eq!(outcomes["started_free"], ToolOutcome::Failed);
    assert!(!outcomes.contains_key("queued_only"));
    let messages = store.messages(&id).unwrap();
    assert!(
        messages
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .contains("restored tracked workspace files")
    );
}
