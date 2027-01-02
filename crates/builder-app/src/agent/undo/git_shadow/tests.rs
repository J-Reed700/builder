use super::*;
use crate::agent::undo::{UndoManager, UndoOutcome};
use builder_core::domain::{
    protocol::{Message, Role},
    session::{
        FileCheckpointRepository, JournalRepository, SessionRepository, TurnFileCheckpointInput,
    },
};
use builder_store::Store;
use std::process::{Command, Stdio};

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.com",
        ])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A session in a git workspace whose files start out committed.
struct Fixture {
    dir: tempfile::TempDir,
    _store_dir: tempfile::TempDir,
    workspace: Workspace,
    store: Store,
    session: String,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        for (path, content) in files {
            std::fs::write(dir.path().join(path), content).unwrap();
        }
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "init"]);
        let store_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let session = store
            .create("undo", "local", workspace.root(), "sys")
            .unwrap();
        Self {
            dir,
            _store_dir: store_dir,
            workspace,
            store,
            session,
        }
    }

    fn prompt(&mut self) -> i64 {
        self.store
            .append(&self.session, &Message::text(Role::User, "go"))
            .unwrap();
        self.store.latest_user_seq(&self.session).unwrap()
    }

    fn before(&self, turn: i64, edited_first: &[&str]) {
        let edited_first = edited_first.iter().map(|path| (*path).to_owned()).collect();
        assert!(record_before(self.workspace.root(), &self.session, turn, edited_first).unwrap());
    }

    fn after(&self) {
        record_after(self.workspace.root(), &self.session).unwrap();
    }

    /// One shell command.
    fn shell(&self, turn: i64, command: impl FnOnce(&Path)) {
        self.before(turn, &[]);
        command(self.dir.path());
        self.after();
    }

    fn undo(&mut self, turns: usize) -> UndoOutcome {
        UndoManager::new(&self.workspace)
            .undo_turns(&mut self.store, &self.session, turns, true, false)
            .unwrap()
    }

    fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        std::fs::write(self.dir.path().join(path), content).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(path)).unwrap()
    }

    fn exists(&self, path: &str) -> bool {
        self.dir.path().join(path).exists()
    }
}

fn warned(outcome: &UndoOutcome, parts: &[&str]) -> bool {
    outcome
        .files
        .warnings
        .iter()
        .any(|warning| parts.iter().all(|part| warning.contains(part)))
}

#[test]
fn undo_reverts_a_command_without_touching_the_users_index_or_head() {
    let mut fixture = Fixture::new(&[
        (".gitignore", "ignored.log\n"),
        ("tracked.txt", "original\n"),
        ("to_delete.txt", "keep me\n"),
        ("staged.txt", "initial\n"),
    ]);
    fixture.write("staged.txt", "staged by the user\n");
    git(fixture.dir.path(), &["add", "staged.txt"]);
    let state = |dir: &Path| {
        (
            git(dir, &["rev-parse", "HEAD"]),
            git(dir, &["diff", "--cached"]),
        )
    };
    let user_state = state(fixture.dir.path());

    let turn = fixture.prompt();
    fixture.shell(turn, |dir| {
        std::fs::write(dir.join("tracked.txt"), "clobbered\n").unwrap();
        std::fs::remove_file(dir.join("to_delete.txt")).unwrap();
        std::fs::write(dir.join("created.txt"), "generated\n").unwrap();
        std::fs::write(dir.join("ignored.log"), "build log\n").unwrap();
    });
    assert_eq!(state(fixture.dir.path()), user_state);

    let planned = UndoManager::new(&fixture.workspace)
        .files_to_restore(&fixture.store, &fixture.session, 1)
        .unwrap();
    assert_eq!(planned, ["created.txt", "to_delete.txt", "tracked.txt"]);

    let outcome = fixture.undo(1);
    assert_eq!(outcome.files.restored, ["to_delete.txt", "tracked.txt"]);
    assert_eq!(outcome.files.deleted, ["created.txt"]);
    assert_eq!(fixture.read("tracked.txt"), "original\n");
    assert_eq!(fixture.read("to_delete.txt"), "keep me\n");
    assert!(!fixture.exists("created.txt"));
    assert!(fixture.exists("ignored.log"));
    assert_eq!(fixture.read("staged.txt"), "staged by the user\n");
    assert_eq!(state(fixture.dir.path()), user_state);
}

#[test]
fn edits_the_user_makes_between_commands_are_kept() {
    let mut fixture = Fixture::new(&[("README.md", "v1\n")]);
    let first = fixture.prompt();
    fixture.shell(first, |dir| {
        std::fs::write(dir.join("a.txt"), "1\n").unwrap()
    });
    fixture.write("README.md", "edited by the user\n");
    let second = fixture.prompt();
    fixture.shell(second, |dir| {
        std::fs::write(dir.join("b.txt"), "2\n").unwrap()
    });

    let outcome = fixture.undo(2);
    assert_eq!(outcome.files.deleted, ["a.txt", "b.txt"]);
    assert!(outcome.files.restored.is_empty());
    assert_eq!(fixture.read("README.md"), "edited by the user\n");
}

#[test]
fn a_command_that_never_ended_is_reported_and_left_alone() {
    let mut fixture = Fixture::new(&[("notes.md", "v1\n")]);
    let turn = fixture.prompt();
    fixture.before(turn, &[]);
    fixture.write("notes.md", "written by the user after a crash\n");
    fixture.write("new.md", "also the user's\n");

    let outcome = fixture.undo(1);
    assert_eq!(
        fixture.read("notes.md"),
        "written by the user after a crash\n"
    );
    assert_eq!(fixture.read("new.md"), "also the user's\n");
    assert!(
        warned(&outcome, &["can't tell", "new.md", "notes.md"]),
        "{:?}",
        outcome.files.warnings
    );
}

#[test]
fn undo_saves_what_it_overwrites_or_deletes() {
    let mut fixture = Fixture::new(&[("notes.md", "v1\n")]);
    let turn = fixture.prompt();
    fixture.shell(turn, |dir| {
        std::fs::write(dir.join("notes.md"), "from the command\n").unwrap();
        std::fs::write(dir.join("new.md"), "from the command\n").unwrap();
    });
    fixture.write("notes.md", "then the user\n");
    fixture.write("new.md", "then the user, too\n");

    let outcome = fixture.undo(1);
    assert_eq!(fixture.read("notes.md"), "v1\n");
    assert!(!fixture.exists("new.md"));
    let saved: Vec<(String, String)> = outcome
        .files
        .external_backups
        .iter()
        .map(|(path, backup)| (path.clone(), fixture.read(backup)))
        .collect();
    assert_eq!(
        saved,
        [
            ("new.md".to_owned(), "then the user, too\n".to_owned()),
            ("notes.md".to_owned(), "then the user\n".to_owned()),
        ]
    );
}

#[test]
fn restored_files_have_their_exact_bytes_whatever_the_attributes_say() {
    let mut fixture = Fixture::new(&[
        (".gitattributes", "*.txt text=auto\n*.bat text eol=crlf\n"),
        ("mixed.txt", "placeholder\n"),
        ("run.bat", "placeholder\r\n"),
    ]);
    git(fixture.dir.path(), &["config", "core.autocrlf", "input"]);
    fixture.write("mixed.txt", "one\r\ntwo\nthree\r\n");
    fixture.write("run.bat", "lf only\n");

    let turn = fixture.prompt();
    fixture.shell(turn, |dir| {
        std::fs::write(dir.join("mixed.txt"), "gone\n").unwrap();
        std::fs::write(dir.join("run.bat"), "gone\n").unwrap();
    });
    fixture.undo(1);
    assert_eq!(fixture.read("mixed.txt"), "one\r\ntwo\nthree\r\n");
    assert_eq!(fixture.read("run.bat"), "lf only\n");
}

#[test]
fn undo_survives_git_gc() {
    let mut fixture = Fixture::new(&[("tracked.txt", "v1\n")]);
    fixture.write("tracked.txt", "never committed\n");
    let turn = fixture.prompt();
    fixture.shell(turn, |dir| {
        std::fs::write(dir.join("tracked.txt"), "clobbered\n").unwrap();
    });
    git(fixture.dir.path(), &["gc", "-q", "--prune=now"]);
    fixture.undo(1);
    assert_eq!(fixture.read("tracked.txt"), "never committed\n");
}

/// A checkpoint as an edit tool records it: the file's content before it.
fn edit(fixture: &mut Fixture, turn: i64, path: &str, content: &str) {
    let (backup, hash) = fixture.workspace.create_file_backup(path).unwrap();
    fixture.write(path, content);
    let after = fixture.workspace.source_hash(path).unwrap();
    fixture
        .store
        .record_turn_file_checkpoint(&TurnFileCheckpointInput {
            session_id: &fixture.session,
            turn_id: turn,
            path,
            existed: true,
            backup_path: Some(&backup),
            before_sha256: Some(&hash),
            after_sha256: Some(&after),
        })
        .unwrap();
}

#[test]
fn a_file_changed_by_a_command_and_an_edit_goes_back_to_the_earliest_state() {
    let mut fixture = Fixture::new(&[("shell_first.txt", "v1\n"), ("edit_first.txt", "v1\n")]);
    let turn = fixture.prompt();
    edit(&mut fixture, turn, "edit_first.txt", "v2 by edit\n");
    fixture.before(turn, &["edit_first.txt"]);
    fixture.write("edit_first.txt", "v3 by command\n");
    fixture.write("shell_first.txt", "v2 by command\n");
    fixture.after();
    edit(&mut fixture, turn, "shell_first.txt", "v3 by edit\n");

    fixture.undo(1);
    assert_eq!(fixture.read("edit_first.txt"), "v1\n");
    assert_eq!(fixture.read("shell_first.txt"), "v1\n");
}

#[test]
fn a_fork_can_undo_what_its_parents_commands_changed() {
    let mut fixture = Fixture::new(&[("tracked.txt", "v1\n")]);
    let turn = fixture.prompt();
    fixture.shell(turn, |dir| {
        std::fs::write(dir.join("tracked.txt"), "clobbered\n").unwrap();
    });
    let fork = fixture.store.fork_session(&fixture.session, None).unwrap();
    crate::agent::undo::copy_to_fork(
        &fixture.store,
        fixture.workspace.root(),
        &fixture.session,
        &fork,
    )
    .unwrap();
    fixture.session = fork;
    fixture.undo(1);
    assert_eq!(fixture.read("tracked.txt"), "v1\n");
}

#[cfg(unix)]
#[test]
fn a_snapshot_never_runs_the_repositorys_own_programs() {
    let mut fixture = Fixture::new(&[
        (".gitattributes", "*.txt filter=spy\n"),
        ("tracked.txt", "v1\n"),
    ]);
    let dir = fixture.dir.path().to_owned();
    let elsewhere = tempfile::tempdir().unwrap();
    let ran = elsewhere.path().join("ran");
    let spy = elsewhere.path().join("spy.sh");
    std::fs::write(
        &spy,
        format!("#!/bin/sh\necho \"$0 $*\" >> '{}'\ncat\n", ran.display()),
    )
    .unwrap();
    set_executable(&spy, true).unwrap();
    let hooks = elsewhere.path().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    std::fs::copy(&spy, hooks.join("post-index-change")).unwrap();
    let spy = spy.display().to_string();
    git(&dir, &["config", "filter.spy.clean", &spy]);
    git(&dir, &["config", "filter.spy.smudge", &spy]);
    git(&dir, &["config", "core.fsmonitor", &spy]);
    git(
        &dir,
        &["config", "core.hooksPath", &hooks.display().to_string()],
    );
    let _ = std::fs::remove_file(&ran);

    let turn = fixture.prompt();
    fixture.shell(turn, |dir| {
        std::fs::write(dir.join("tracked.txt"), "clobbered\n").unwrap();
    });
    fixture.undo(1);
    assert_eq!(fixture.read("tracked.txt"), "v1\n");
    assert!(!ran.exists(), "{}", std::fs::read_to_string(&ran).unwrap());
}

#[cfg(unix)]
#[test]
fn the_executable_bit_is_undone() {
    let mut fixture = Fixture::new(&[("run.sh", "#!/bin/sh\n")]);
    let turn = fixture.prompt();
    fixture.shell(turn, |dir| {
        set_executable(&dir.join("run.sh"), true).unwrap()
    });
    let script = fixture.dir.path().join("run.sh");
    assert_eq!(is_executable(&script), Some(true));

    let outcome = fixture.undo(1);
    assert_eq!(outcome.files.restored, ["run.sh"]);
    assert_eq!(is_executable(&script), Some(false));
    assert_eq!(fixture.read("run.sh"), "#!/bin/sh\n");
}

#[test]
fn a_file_too_large_to_restore_is_named() {
    let mut fixture = Fixture::new(&[]);
    let big = vec![b'x'; usize::try_from(builder_tools::MAX_FILE).unwrap() + 1];
    fixture.write("untouched.bin", &big);
    let turn = fixture.prompt();
    fixture.shell(turn, |dir| {
        std::fs::write(dir.join("big.bin"), &big).unwrap()
    });

    let outcome = fixture.undo(1);
    assert!(fixture.exists("big.bin"));
    assert!(warned(&outcome, &["Too large", "big.bin"]));
    assert!(!warned(&outcome, &["untouched.bin"]));
}

#[cfg(unix)]
#[test]
fn a_symlink_is_reported_and_left_alone() {
    let mut fixture = Fixture::new(&[("target.txt", "hello\n")]);
    let turn = fixture.prompt();
    fixture.shell(turn, |dir| {
        std::os::unix::fs::symlink("target.txt", dir.join("link.txt")).unwrap();
        std::fs::write(dir.join("regular.txt"), "created\n").unwrap();
    });

    let outcome = fixture.undo(1);
    assert!(!fixture.exists("regular.txt"));
    assert!(
        std::fs::symlink_metadata(fixture.dir.path().join("link.txt"))
            .unwrap()
            .is_symlink()
    );
    assert!(warned(&outcome, &["link.txt", "symlink"]));
}

#[test]
fn a_command_that_changed_nothing_leaves_no_record() {
    let mut fixture = Fixture::new(&[("tracked.txt", "v1\n")]);
    let turn = fixture.prompt();
    fixture.shell(turn, |_| {});
    assert!(load(fixture.workspace.root(), &fixture.session).is_empty());
}

#[test]
fn a_workspace_without_its_own_repository_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!record_before(dir.path(), "s1", 1, Vec::new()).unwrap());
    // Nor does one inside somebody else's.
    git(dir.path(), &["init", "-q"]);
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    assert!(!record_before(&nested, "s1", 1, Vec::new()).unwrap());
    assert!(!nested.join(".buildog").exists());
}

#[test]
fn undo_puts_a_file_back_where_a_command_made_a_folder() {
    let mut fx = Fixture::new(&[("a.txt", "original"), ("b.txt", "other")]);
    let turn = fx.prompt();
    fx.shell(turn, |dir| {
        for name in ["a.txt", "b.txt"] {
            std::fs::remove_file(dir.join(name)).unwrap();
            std::fs::create_dir_all(dir.join(name).join("deep")).unwrap();
            std::fs::write(dir.join(name).join("deep/in"), "new").unwrap();
        }
    });
    fx.write("b.txt/mine", "the user's own");
    let outcome = fx.undo(1);
    assert_eq!(fx.read("a.txt"), "original");
    // A folder someone has used since stays, and the undo says so.
    assert_eq!(fx.read("b.txt/mine"), "the user's own");
    assert!(warned(&outcome, &["b.txt", "folder"]), "{outcome:?}");
}
