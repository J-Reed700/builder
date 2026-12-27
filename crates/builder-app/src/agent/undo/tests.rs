use super::*;
use anyhow::Result;
use builder_core::domain::{
    image::ImageRepository,
    memory::digest,
    protocol::{Function, Message, Role, ToolCall},
    session::{FileCheckpointRepository, JournalRepository, SessionRepository, TurnRepository},
};
use builder_store::{Store, TurnFileCheckpointInput};
use builder_tools::Action;

#[tokio::test]
async fn a_rewind_names_the_pictures_of_every_message_it_goes_back_past() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("undo", "local", dir.path(), "system").unwrap();
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend([0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]);
    let turn = |store: &mut Store, text: &str, pictures: &[&str]| {
        let images = pictures
            .iter()
            .enumerate()
            .map(|(n, name)| {
                let mut data = png.clone();
                data.push(n as u8);
                builder_core::domain::image::ImageRef::attach(name, &data).unwrap()
            })
            .collect();
        store
            .append(
                &session,
                &Message::text(Role::User, text).with_images(images),
            )
            .unwrap();
        store
            .append(&session, &Message::text(Role::Assistant, "ok"))
            .unwrap();
    };
    turn(&mut store, "one", &["a.png"]);
    turn(&mut store, "two", &["b.png", "c.png"]);
    // The last user message is a synthetic one with no pictures.
    turn(&mut store, "continue", &[]);
    let outcome = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 3, true, false)
        .unwrap();
    assert_eq!(outcome.turns_undone, 3);
    assert_eq!(outcome.pictures, ["a.png", "b.png", "c.png"]);
    // One turn back names only that turn's.
    turn(&mut store, "again", &["d.png"]);
    turn(&mut store, "more", &["e.png"]);
    let outcome = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 1, true, false)
        .unwrap();
    assert_eq!(outcome.pictures, ["e.png"]);
}

#[tokio::test]
async fn a_rewind_works_when_the_pictures_have_expired() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("undo", "local", dir.path(), "system").unwrap();
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend([0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]);
    let picture = builder_core::domain::image::ImageRef::attach("gone.png", &png).unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "look").with_images(vec![picture.clone()]),
        )
        .unwrap();
    store
        .append(&session, &Message::text(Role::Assistant, "ok"))
        .unwrap();
    // Expired: the store drops it.
    assert_eq!(store.expire_images_unused_since(i64::MAX).unwrap(), 1);
    assert_eq!(store.image_data(&picture).unwrap(), None);
    let outcome = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 1, true, false)
        .unwrap();
    assert_eq!(outcome.turns_undone, 1);
    assert_eq!(outcome.pictures, ["gone.png"]);
}

#[tokio::test]
async fn undo_restores_modified_and_deletes_created_files_across_turns() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("existing.txt"), "v0\n").unwrap();

    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("undo", "local", dir.path(), "system").unwrap();

    // Turn 1: edit existing.txt twice (v0 -> v1 -> v2) and create new_a.txt.
    store
        .append(&session, &Message::text(Role::User, "turn 1"))
        .unwrap();
    let turn1 = store.latest_user_seq(&session).unwrap();
    workspace
        .inspect(&Action::ReadFile {
            path: "existing.txt".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .unwrap();
    let recorded = workspace
        .execute_recorded(
            &Action::EditFile {
                path: "existing.txt".into(),
                old: "v0".into(),
                new: "v1".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
            None,
        )
        .await;
    recorded.result.unwrap();
    for rec in recorded.mutations {
        assert!(
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: turn1,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap()
        );
    }
    // Second edit to same file in Turn 1 must keep earliest pre-turn state (v0).
    let recorded = workspace
        .execute_recorded(
            &Action::EditFile {
                path: "existing.txt".into(),
                old: "v1".into(),
                new: "v2".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
            None,
        )
        .await;
    recorded.result.unwrap();
    for rec in recorded.mutations {
        assert!(
            !store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: turn1,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap(),
            "second edit in same turn must not overwrite earliest checkpoint"
        );
    }
    let recorded = workspace
        .execute_recorded(
            &Action::WriteFile {
                path: "nested/new_a.txt".into(),
                content: "created in turn 1\n".into(),
            },
            None,
        )
        .await;
    recorded.result.unwrap();
    for rec in recorded.mutations {
        assert!(!rec.existed);
        store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &session,
                turn_id: turn1,
                path: &rec.relative_path,
                existed: rec.existed,
                backup_path: rec.backup_path.as_deref(),
                before_sha256: rec.before_sha256.as_deref(),
                after_sha256: Some(&rec.after_sha256),
            })
            .unwrap();
    }
    store
        .append(&session, &Message::text(Role::Assistant, "done 1"))
        .unwrap();

    // Turn 2: edit existing.txt again (v2 -> v3) and edit nested/new_a.txt.
    store
        .append(&session, &Message::text(Role::User, "turn 2"))
        .unwrap();
    let turn2 = store.latest_user_seq(&session).unwrap();
    let mut mutations = Vec::new();
    for edit in [
        Action::EditFile {
            path: "existing.txt".into(),
            old: "v2".into(),
            new: "v3".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        },
        Action::EditFile {
            path: "nested/new_a.txt".into(),
            old: "created in turn 1".into(),
            new: "edited in turn 2".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        },
    ] {
        let recorded = workspace.execute_recorded(&edit, None).await;
        recorded.result.unwrap();
        mutations.extend(recorded.mutations);
    }
    for rec in mutations {
        store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &session,
                turn_id: turn2,
                path: &rec.relative_path,
                existed: rec.existed,
                backup_path: rec.backup_path.as_deref(),
                before_sha256: rec.before_sha256.as_deref(),
                after_sha256: Some(&rec.after_sha256),
            })
            .unwrap();
    }
    store
        .append(&session, &Message::text(Role::Assistant, "done 2"))
        .unwrap();

    // Undo 1 turn: existing.txt -> v2, nested/new_a.txt -> "created in turn 1\n".
    let outcome1 = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 1, true, false)
        .unwrap();
    assert_eq!(outcome1.turns_undone, 1);
    assert_eq!(outcome1.prompt, "turn 2");
    assert_eq!(
        outcome1.files.restored,
        vec!["existing.txt", "nested/new_a.txt"]
    );
    assert!(outcome1.files.deleted.is_empty());
    assert!(outcome1.files.warnings.is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("existing.txt")).unwrap(),
        "v2\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("nested/new_a.txt")).unwrap(),
        "created in turn 1\n"
    );

    // Undo turn 1: existing.txt -> v0 (skipping v1!), nested/new_a.txt deleted.
    let outcome2 = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 1, true, false)
        .unwrap();
    assert_eq!(outcome2.turns_undone, 1);
    assert_eq!(outcome2.prompt, "turn 1");
    assert_eq!(outcome2.files.restored, vec!["existing.txt"]);
    assert_eq!(outcome2.files.deleted, vec!["nested/new_a.txt"]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("existing.txt")).unwrap(),
        "v0\n"
    );
    assert!(!dir.path().join("nested/new_a.txt").exists());
}

#[tokio::test]
async fn undo_warns_on_external_modification_and_rejects_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.txt"), "before\n").unwrap();

    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("undo-warn", "local", dir.path(), "system")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "edit app"))
        .unwrap();
    let turn1 = store.latest_user_seq(&session).unwrap();
    workspace
        .inspect(&Action::ReadFile {
            path: "app.txt".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .unwrap();
    let recorded = workspace
        .execute_recorded(
            &Action::EditFile {
                path: "app.txt".into(),
                old: "before".into(),
                new: "after".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
            None,
        )
        .await;
    recorded.result.unwrap();
    for rec in recorded.mutations {
        store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &session,
                turn_id: turn1,
                path: &rec.relative_path,
                existed: rec.existed,
                backup_path: rec.backup_path.as_deref(),
                before_sha256: rec.before_sha256.as_deref(),
                after_sha256: Some(&rec.after_sha256),
            })
            .unwrap();
    }
    // External edit outside Builder.
    std::fs::write(dir.path().join("app.txt"), "externally edited\n").unwrap();

    let outcome = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 1, true, false)
        .unwrap();
    assert_eq!(outcome.files.restored, vec!["app.txt"]);
    assert_eq!(outcome.files.warnings.len(), 1);
    assert!(
        outcome.files.warnings[0].contains("modified externally"),
        "{:?}",
        outcome.files.warnings
    );
    // The user's edit must stay recoverable, and the summary must say where.
    let [(path, backup)] = outcome.files.external_backups.as_slice() else {
        panic!("expected one external backup: {:?}", outcome.files);
    };
    assert_eq!(path, "app.txt");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(backup)).unwrap(),
        "externally edited\n"
    );
    assert!(outcome.files.format_summary().contains(backup.as_str()));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("app.txt")).unwrap(),
        "before\n"
    );

    // Traversal checkpoint must be refused before mutating anything.
    store
        .append(&session, &Message::text(Role::User, "bad cp"))
        .unwrap();
    let bad_turn = store.latest_user_seq(&session).unwrap();
    store
        .record_turn_file_checkpoint(&TurnFileCheckpointInput {
            session_id: &session,
            turn_id: bad_turn,
            path: "../escape.txt",
            existed: false,
            backup_path: None,
            before_sha256: None,
            after_sha256: None,
        })
        .unwrap();
    let err = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 1, true, false)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unsafe restore path") || err.contains("escapes"),
        "{err}"
    );
}

/// Edit `path` through the workspace and record its checkpoint for the
/// latest user turn.
async fn edit_and_record(
    workspace: &Workspace,
    store: &mut Store,
    session: &str,
    path: &str,
    old: &str,
    new: &str,
) {
    let turn = store.latest_user_seq(session).unwrap();
    workspace
        .inspect(&Action::ReadFile {
            path: path.into(),
            start_line: None,
            end_line: None,
            hashline: false,
        })
        .unwrap();
    let recorded = workspace
        .execute_recorded(
            &Action::EditFile {
                path: path.into(),
                old: old.into(),
                new: new.into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
            None,
        )
        .await;
    recorded.result.unwrap();
    for rec in recorded.mutations {
        store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: session,
                turn_id: turn,
                path: &rec.relative_path,
                existed: rec.existed,
                backup_path: rec.backup_path.as_deref(),
                before_sha256: rec.before_sha256.as_deref(),
                after_sha256: Some(&rec.after_sha256),
            })
            .unwrap();
    }
}

#[tokio::test]
async fn externally_deleting_a_created_file_keeps_its_content_recoverable() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("undo", "local", dir.path(), "system").unwrap();
    store
        .append(&session, &Message::text(Role::User, "make"))
        .unwrap();
    let turn = store.latest_user_seq(&session).unwrap();
    let recorded = workspace
        .execute_recorded(
            &Action::WriteFile {
                path: "made.txt".into(),
                content: "from builder\n".into(),
            },
            None,
        )
        .await;
    recorded.result.unwrap();
    for rec in recorded.mutations {
        store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &session,
                turn_id: turn,
                path: &rec.relative_path,
                existed: rec.existed,
                backup_path: None,
                before_sha256: None,
                after_sha256: Some(&rec.after_sha256),
            })
            .unwrap();
    }
    std::fs::write(dir.path().join("made.txt"), "user kept typing\n").unwrap();

    let outcome = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 1, true, false)
        .unwrap();
    assert_eq!(outcome.files.deleted, vec!["made.txt"]);
    let [(_, backup)] = outcome.files.external_backups.as_slice() else {
        panic!("{:?}", outcome.files);
    };
    assert_eq!(
        std::fs::read_to_string(dir.path().join(backup)).unwrap(),
        "user kept typing\n"
    );
}

#[tokio::test]
async fn missing_backup_aborts_before_files_or_journal_change() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "a0\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "b0\n").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("undo", "local", dir.path(), "system").unwrap();
    store
        .append(&session, &Message::text(Role::User, "edit both"))
        .unwrap();
    edit_and_record(&workspace, &mut store, &session, "a.txt", "a0", "a1").await;
    edit_and_record(&workspace, &mut store, &session, "b.txt", "b0", "b1").await;
    let checkpoints = store.turn_file_checkpoints_for_session(&session).unwrap();
    let b_backup = checkpoints
        .iter()
        .find(|c| c.path == "b.txt")
        .and_then(|c| c.backup_path.clone())
        .unwrap();
    std::fs::remove_file(dir.path().join(&b_backup)).unwrap();

    let err = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 1, true, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("b.txt") && err.contains("missing"), "{err}");
    // a.txt sorts first, yet nothing was restored and the turn is still active.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "a1\n"
    );
    assert_eq!(store.active_user_turn_seqs(&session).unwrap().len(), 1);
    assert_eq!(
        store
            .turn_file_checkpoints_for_session(&session)
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn missing_backup_is_harmless_when_file_already_matches_pre_turn_content() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "a0\n").unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store.create("undo", "local", dir.path(), "system").unwrap();
    store
        .append(&session, &Message::text(Role::User, "edit"))
        .unwrap();
    edit_and_record(&workspace, &mut store, &session, "a.txt", "a0", "a1").await;
    let backup = store
        .turn_file_checkpoints_for_session(&session)
        .unwrap()
        .remove(0)
        .backup_path
        .unwrap();
    std::fs::remove_file(dir.path().join(backup)).unwrap();
    std::fs::write(dir.path().join("a.txt"), "a0\n").unwrap();

    let outcome = UndoManager::new(&workspace)
        .undo_turns(&mut store, &session, 1, true, false)
        .unwrap();
    assert!(outcome.files.restored.is_empty());
    assert!(outcome.files.external_backups.is_empty());
    assert_eq!(store.active_user_turn_seqs(&session).unwrap().len(), 0);
}

/// A workspace, store and session with one open user turn.
struct Fixture {
    dir: tempfile::TempDir,
    _home: tempfile::TempDir,
    workspace: Workspace,
    store: Store,
    session: String,
    turn: i64,
}

impl Fixture {
    fn new() -> Self {
        Self::with_workspace(|workspace| workspace)
    }

    fn with_workspace(configure: impl FnOnce(Workspace) -> Workspace) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let workspace = configure(Workspace::unenforced(dir.path()).unwrap());
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("undo", "local", dir.path(), "system").unwrap();
        store
            .append(&session, &Message::text(Role::User, "turn"))
            .unwrap();
        let turn = store.latest_user_seq(&session).unwrap();
        Self {
            dir,
            _home: home,
            workspace,
            store,
            session,
            turn,
        }
    }

    fn path(&self, relative: &str) -> std::path::PathBuf {
        self.dir.path().join(relative)
    }

    /// Record a change made outside the workspace write tools the way a
    /// worktree apply does: a backup of the existing file, then the new
    /// state (`None` deletes the file).
    fn apply_change(&mut self, relative: &str, after: Option<&[u8]>) {
        let existing = self.path(relative).exists();
        let (backup, before) = if existing {
            let (backup, sha) = self.workspace.create_file_backup(relative).unwrap();
            (Some(backup), Some(sha))
        } else {
            (None, None)
        };
        match after {
            Some(bytes) => std::fs::write(self.path(relative), bytes).unwrap(),
            None => std::fs::remove_file(self.path(relative)).unwrap(),
        }
        let after_sha = after.map(digest);
        self.store
            .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &self.session,
                turn_id: self.turn,
                path: relative,
                existed: existing,
                backup_path: backup.as_deref(),
                before_sha256: before.as_deref(),
                after_sha256: after_sha.as_deref(),
            })
            .unwrap();
    }

    fn undo(&mut self) -> Result<UndoOutcome> {
        UndoManager::new(&self.workspace).undo_turns(&mut self.store, &self.session, 1, true, false)
    }
}

#[test]
fn recreating_a_file_the_turn_deleted_keeps_the_new_content_recoverable() {
    let mut fx = Fixture::new();
    std::fs::write(fx.path("gone.txt"), "original\n").unwrap();
    fx.apply_change("gone.txt", None);
    std::fs::write(fx.path("gone.txt"), "written after the delete\n").unwrap();

    let outcome = fx.undo().unwrap();

    assert_eq!(outcome.files.restored, vec!["gone.txt"]);
    assert_eq!(
        std::fs::read_to_string(fx.path("gone.txt")).unwrap(),
        "original\n"
    );
    let [(path, backup)] = outcome.files.external_backups.as_slice() else {
        panic!("the recreated content must be saved: {:?}", outcome.files);
    };
    assert_eq!(path, "gone.txt");
    assert_eq!(
        std::fs::read_to_string(fx.path(backup)).unwrap(),
        "written after the delete\n"
    );
    assert_eq!(
        outcome.files.warnings.len(),
        1,
        "{:?}",
        outcome.files.warnings
    );
    assert!(
        outcome.files.warnings[0].contains("recreated"),
        "{:?}",
        outcome.files.warnings
    );
}

#[cfg(unix)]
#[test]
fn an_undo_whose_directory_cannot_be_flushed_still_restores_and_warns() {
    let mut fx = Fixture::new();
    std::fs::write(fx.path("a.txt"), "original\n").unwrap();
    fx.apply_change("a.txt", Some(b"changed\n"));
    let Some(unflushable) =
        builder_config::files::atomic_file::unflushable_directory(fx.dir.path())
    else {
        return;
    };

    let outcome = fx.undo().unwrap();

    drop(unflushable);
    assert_eq!(outcome.files.restored, vec!["a.txt"]);
    assert_eq!(
        std::fs::read_to_string(fx.path("a.txt")).unwrap(),
        "original\n"
    );
    assert!(
        outcome
            .files
            .warnings
            .iter()
            .any(|warning| warning.contains("could not be flushed")),
        "{:?}",
        outcome.files.warnings
    );
}

#[test]
fn undoing_a_deletion_nobody_touched_reports_no_external_edit() {
    let mut fx = Fixture::new();
    std::fs::write(fx.path("gone.txt"), "original\n").unwrap();
    fx.apply_change("gone.txt", None);

    let outcome = fx.undo().unwrap();

    assert_eq!(outcome.files.restored, vec!["gone.txt"]);
    assert!(outcome.files.external_backups.is_empty());
    assert!(
        outcome.files.warnings.is_empty(),
        "{:?}",
        outcome.files.warnings
    );
}

#[test]
fn retrying_an_undo_skips_files_that_already_hold_their_pre_turn_state() {
    let mut fx = Fixture::new();
    std::fs::write(fx.path("edited.txt"), "before\n").unwrap();
    fx.apply_change("edited.txt", Some(b"after\n"));
    fx.apply_change("created.txt", Some(b"new\n"));

    let manager = UndoManager::new(&fx.workspace);
    let first = manager
        .restore_to_turn(&fx.store, &fx.session, fx.turn)
        .unwrap();
    assert_eq!(first.restored, vec!["edited.txt"]);
    assert_eq!(first.deleted, vec!["created.txt"]);

    // The journal rewind failed, so the checkpoints are still there.
    let retry = manager
        .restore_to_turn(&fx.store, &fx.session, fx.turn)
        .unwrap();
    assert!(
        retry.restored.is_empty() && retry.deleted.is_empty(),
        "{retry:?}"
    );
    assert!(retry.external_backups.is_empty(), "{retry:?}");
    assert!(retry.warnings.is_empty(), "{retry:?}");
    assert_eq!(retry.unchanged, vec!["created.txt", "edited.txt"]);
    assert_eq!(
        std::fs::read_to_string(fx.path("edited.txt")).unwrap(),
        "before\n"
    );
    assert!(!fx.path("created.txt").exists());
}

#[test]
fn an_undo_that_only_confirms_restored_files_still_tells_the_model_they_were_restored() {
    let mut fx = Fixture::new();
    std::fs::write(fx.path("a.txt"), "before\n").unwrap();
    fx.apply_change("a.txt", Some(b"after\n"));
    // The files were restored by an undo whose journal rewind then failed.
    std::fs::write(fx.path("a.txt"), "before\n").unwrap();
    let mut call = Message::text(Role::Assistant, "");
    call.tool_calls = vec![ToolCall {
        id: "call-1".into(),
        kind: "function".into(),
        function: Function {
            name: "edit_file".into(),
            arguments: "{}".into(),
        },
    }];
    fx.store.append(&fx.session, &call).unwrap();
    let mut result = Message::text(Role::Tool, "ok");
    result.tool_call_id = Some("call-1".into());
    fx.store.append(&fx.session, &result).unwrap();

    fx.undo().unwrap();

    let notices: Vec<String> = fx
        .store
        .history_messages(&fx.session)
        .unwrap()
        .into_iter()
        .filter(|m| m.role == Role::System)
        .filter_map(|m| m.content)
        .collect();
    assert!(
        notices
            .iter()
            .any(|n| n.contains("restored tracked workspace files")),
        "{notices:?}"
    );
}

#[test]
fn an_externally_edited_file_is_protected_from_the_prune_that_follows_undo() {
    let mut fx = Fixture::with_workspace(|workspace| {
        workspace.with_backup_policy(builder_tools::BackupRetentionPolicy {
            max_count: 1,
            max_bytes: u64::MAX,
        })
    });
    std::fs::write(fx.path("app.txt"), "before\n").unwrap();
    fx.apply_change("app.txt", Some(b"after\n"));
    std::fs::write(fx.path("app.txt"), "typed by the user\n").unwrap();
    // Unreferenced backups newer than the one undo is about to make, so an
    // unprotected copy is the first the prune would evict.
    let newer = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    for name in ["stale-one", "stale-two"] {
        let path = fx.path(&format!(".builder/backups/{name}"));
        std::fs::write(&path, "old").unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(newer)
            .unwrap();
    }

    let outcome = fx.undo().unwrap();

    let [(_, backup)] = outcome.files.external_backups.as_slice() else {
        panic!("{:?}", outcome.files);
    };
    assert_eq!(
        std::fs::read_to_string(fx.path(backup)).unwrap(),
        "typed by the user\n"
    );
}

#[cfg(unix)]
#[test]
fn a_write_failure_midway_keeps_earlier_files_restored_and_the_journal_intact() {
    use std::os::unix::fs::PermissionsExt;
    let mut fx = Fixture::new();
    std::fs::create_dir(fx.path("locked")).unwrap();
    std::fs::write(fx.path("a.txt"), "a0\n").unwrap();
    std::fs::write(fx.path("locked/b.txt"), "b0\n").unwrap();
    fx.apply_change("a.txt", Some(b"a1\n"));
    fx.apply_change("locked/b.txt", Some(b"b1\n"));
    let locked = fx.path("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(locked.join("probe"), "").is_ok() {
        // Running as a user the permission bits do not bind (root).
        return;
    }

    let error = fx.undo().unwrap_err().to_string();

    assert!(error.contains("locked/b.txt"), "{error}");
    assert_eq!(std::fs::read_to_string(fx.path("a.txt")).unwrap(), "a0\n");
    assert_eq!(
        std::fs::read_to_string(locked.join("b.txt")).unwrap(),
        "b1\n"
    );
    assert_eq!(
        fx.store.active_user_turn_seqs(&fx.session).unwrap().len(),
        1
    );
    assert_eq!(
        fx.store
            .turn_file_checkpoints_for_session(&fx.session)
            .unwrap()
            .len(),
        2
    );

    // Once the cause is fixed, a retry converges without false alarms.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let outcome = fx.undo().unwrap();
    assert_eq!(outcome.files.restored, vec!["locked/b.txt"]);
    assert!(
        outcome.files.external_backups.is_empty(),
        "{:?}",
        outcome.files
    );
    assert!(
        outcome.files.warnings.is_empty(),
        "{:?}",
        outcome.files.warnings
    );
    assert_eq!(
        std::fs::read_to_string(locked.join("b.txt")).unwrap(),
        "b0\n"
    );
}

#[cfg(unix)]
#[test]
fn a_symlink_swapped_in_after_the_turn_is_refused_without_touching_anything() {
    let mut fx = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "outside\n").unwrap();
    std::fs::write(fx.path("a.txt"), "a0\n").unwrap();
    std::fs::write(fx.path("b.txt"), "b0\n").unwrap();
    fx.apply_change("a.txt", Some(b"a1\n"));
    fx.apply_change("b.txt", Some(b"b1\n"));
    std::fs::remove_file(fx.path("b.txt")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), fx.path("b.txt")).unwrap();

    let error = fx.undo().unwrap_err();

    assert!(format!("{error:#}").contains("b.txt"), "{error:#}");
    assert_eq!(std::fs::read_to_string(fx.path("a.txt")).unwrap(), "a1\n");
    assert_eq!(
        std::fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
        "outside\n"
    );
    assert_eq!(
        fx.store.active_user_turn_seqs(&fx.session).unwrap().len(),
        1
    );
}

#[test]
fn a_directory_that_replaced_a_file_aborts_before_any_file_changes() {
    let mut fx = Fixture::new();
    std::fs::write(fx.path("a.txt"), "a0\n").unwrap();
    std::fs::write(fx.path("b.txt"), "b0\n").unwrap();
    fx.apply_change("a.txt", Some(b"a1\n"));
    fx.apply_change("b.txt", Some(b"b1\n"));
    std::fs::remove_file(fx.path("b.txt")).unwrap();
    std::fs::create_dir(fx.path("b.txt")).unwrap();

    let error = format!("{:#}", fx.undo().unwrap_err());

    assert!(error.contains("b.txt"), "{error}");
    assert_eq!(std::fs::read_to_string(fx.path("a.txt")).unwrap(), "a1\n");
    assert!(fx.path("b.txt").is_dir());
    assert_eq!(
        fx.store.active_user_turn_seqs(&fx.session).unwrap().len(),
        1
    );
}

#[test]
fn binary_files_are_restored_byte_for_byte_and_external_binary_edits_are_saved() {
    let mut fx = Fixture::new();
    let original: Vec<u8> = vec![0, 159, 146, 150, 255, 0, 10, 13];
    std::fs::write(fx.path("blob.bin"), &original).unwrap();
    fx.apply_change("blob.bin", Some(&[1, 2, 3, 0, 255]));
    let external: Vec<u8> = vec![9, 0, 254, 128];
    std::fs::write(fx.path("blob.bin"), &external).unwrap();

    let outcome = fx.undo().unwrap();

    assert_eq!(std::fs::read(fx.path("blob.bin")).unwrap(), original);
    let [(_, backup)] = outcome.files.external_backups.as_slice() else {
        panic!("{:?}", outcome.files);
    };
    assert_eq!(std::fs::read(fx.path(backup)).unwrap(), external);
}

#[test]
fn an_external_edit_too_large_to_save_aborts_before_any_file_changes() {
    let mut fx = Fixture::new();
    std::fs::write(fx.path("a.txt"), "a0\n").unwrap();
    std::fs::write(fx.path("big.txt"), "b0\n").unwrap();
    fx.apply_change("a.txt", Some(b"a1\n"));
    fx.apply_change("big.txt", Some(b"b1\n"));
    std::fs::write(fx.path("big.txt"), vec![b'x'; 3 * 1024 * 1024]).unwrap();

    let error = format!("{:#}", fx.undo().unwrap_err());

    assert!(
        error.contains("big.txt") && error.contains("saved before undo"),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(fx.path("a.txt")).unwrap(), "a1\n");
    assert_eq!(
        fx.store.active_user_turn_seqs(&fx.session).unwrap().len(),
        1
    );
}

#[test]
fn summary_reports_warnings_instead_of_claiming_nothing_happened() {
    let quiet = FileRestoreReport::default();
    assert_eq!(
        quiet.format_summary(),
        "No tracked workspace files were modified."
    );
    let warned = FileRestoreReport {
        warnings: vec!["x was already absent".into()],
        ..Default::default()
    };
    let summary = warned.format_summary();
    assert!(!summary.contains("were modified"), "{summary}");
    assert!(summary.contains("warnings"), "{summary}");
}
