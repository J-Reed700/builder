use super::{
    ApplyOutcome, ChangedFile, FileChangeKind, IsolatedWorktree, WORKTREES_REL_DIR, WorktreeError,
    WorktreeFileCheckpoint,
    git::git_command,
    safety::{is_internal_builder_artifact, validate_safe_relative_path},
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[test]
fn every_gated_file_is_an_internal_artifact_a_worktree_never_applies() {
    for file in builder_config::trust::gated_files() {
        assert!(is_internal_builder_artifact(file), "{file}");
        assert!(is_internal_builder_artifact(&format!("./{file}")));
    }
    assert!(!is_internal_builder_artifact("src/.builder.toml"));
    assert!(
        validate_safe_relative_path(".builder.toml").is_err(),
        "an apply of the root gated file must be refused"
    );
}

fn init_git_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .env("GIT_AUTHOR_NAME", "Builder Test")
            .env("GIT_AUTHOR_EMAIL", "test@builder.local")
            .env("GIT_COMMITTER_NAME", "Builder Test")
            .env("GIT_COMMITTER_EMAIL", "test@builder.local")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init"]);
    fs::write(dir.path().join("hello.txt"), "hello world\n").unwrap();
    fs::write(dir.path().join("keep.txt"), "unchanged\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);
    dir
}

fn git_worktree_list(repo: &Path) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn non_git_directory_returns_structured_not_a_git_repo_error() {
    let dir = tempfile::tempdir().unwrap();
    let err = IsolatedWorktree::create(dir.path()).unwrap_err();
    let typed = err
        .downcast_ref::<WorktreeError>()
        .expect("expected typed WorktreeError");
    assert!(matches!(typed, WorktreeError::NotAGitRepository(_)));
    assert!(!dir.path().join(".builder").exists());
}

#[test]
fn empty_git_repo_without_commits_returns_empty_repo_error() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new("git")
        .current_dir(dir.path())
        .args(["init"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let err = IsolatedWorktree::create(dir.path()).unwrap_err();
    let typed = err
        .downcast_ref::<WorktreeError>()
        .expect("expected typed WorktreeError");
    assert!(matches!(typed, WorktreeError::EmptyRepository(_)));
    assert!(!dir.path().join(".builder").exists());
}

#[test]
fn a_worktree_whose_process_ended_is_removed_when_the_next_is_made() {
    let repo = init_git_repo();
    let worktrees = dunce::canonicalize(repo.path())
        .unwrap()
        .join(WORKTREES_REL_DIR);
    // A process that ended without removing its worktree: the operating
    // system released its lock, and nothing ran its cleanup.
    let mut orphan = IsolatedWorktree::create(repo.path()).unwrap();
    let orphan_path = orphan.path().to_path_buf();
    drop(orphan.owner.take().unwrap().file);
    std::mem::forget(orphan);
    // One made before owners were kept, which may belong to a live process.
    fs::create_dir_all(worktrees.join("older")).unwrap();
    // One a live process still owns.
    let live = IsolatedWorktree::create(repo.path()).unwrap();

    let next = IsolatedWorktree::create(repo.path()).unwrap();
    assert!(!orphan_path.exists());
    assert!(
        !worktrees
            .join(format!(
                "{}.lock",
                orphan_path.file_name().unwrap().to_str().unwrap()
            ))
            .exists()
    );
    assert!(worktrees.join("older").exists());
    assert!(live.path().exists());
    assert!(next.path().exists());
    let listed = String::from_utf8(
        git_command(repo.path())
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(!listed.contains(orphan_path.to_str().unwrap()), "{listed}");
}

#[test]
fn worktree_isolates_edits_captures_diff_and_cleans_up_on_drop() {
    let repo = init_git_repo();
    let wt_path: PathBuf;

    {
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        wt_path = wt.path().to_path_buf();
        assert!(wt_path.exists());
        assert!(
            wt_path.starts_with(
                dunce::canonicalize(repo.path())
                    .unwrap()
                    .join(WORKTREES_REL_DIR)
            )
        );

        // Modify tracked file, add untracked file, delete tracked file,
        // and create an internal `.builder/backups` file that must be ignored.
        fs::write(wt.path().join("hello.txt"), "hello worktree\n").unwrap();
        fs::write(wt.path().join("added.txt"), "brand new\n").unwrap();
        fs::remove_file(wt.path().join("keep.txt")).unwrap();
        fs::create_dir_all(wt.path().join(".builder/backups")).unwrap();
        fs::write(wt.path().join(".builder/backups/internal.bak"), "ignore me").unwrap();

        // Parent repository remains completely untouched.
        assert_eq!(
            fs::read_to_string(repo.path().join("hello.txt")).unwrap(),
            "hello world\n"
        );
        assert!(!repo.path().join("added.txt").exists());
        assert!(repo.path().join("keep.txt").exists());

        let changed = wt.changed_files().unwrap();
        assert_eq!(
            changed,
            vec![
                ChangedFile {
                    path: "added.txt".into(),
                    kind: FileChangeKind::Added
                },
                ChangedFile {
                    path: "hello.txt".into(),
                    kind: FileChangeKind::Modified
                },
                ChangedFile {
                    path: "keep.txt".into(),
                    kind: FileChangeKind::Deleted
                },
            ]
        );

        let diff = wt.diff().unwrap();
        assert!(diff.contains("-hello world"), "{diff}");
        assert!(diff.contains("+hello worktree"), "{diff}");
        assert!(diff.contains("new file mode 100644"), "{diff}");
        assert!(diff.contains("+brand new"), "{diff}");
        assert!(!diff.contains("internal.bak"), "{diff}");
    }

    // After Drop: directory gone and zero orphan worktrees in git metadata.
    assert!(!wt_path.exists());
    let list = git_worktree_list(repo.path());
    assert_eq!(list.matches("worktree ").count(), 1, "{list}");
    assert!(!list.contains(".builder/worktrees"), "{list}");
}

fn parent_workspace(repo: &Path) -> builder_tools::Workspace {
    builder_tools::Workspace::unenforced(repo).unwrap()
}

/// Apply, collecting the undo records in the order they were handed over.
async fn apply(
    wt: &IsolatedWorktree,
    workspace: &builder_tools::Workspace,
) -> (ApplyOutcome, Vec<WorktreeFileCheckpoint>) {
    let mut records = Vec::new();
    let outcome = wt
        .apply_to_parent(workspace, &mut |checkpoint| {
            records.push(checkpoint.clone());
            Ok(())
        })
        .await;
    (outcome, records)
}

/// The files an apply refused, each with the error that refused it.
fn refusals(error: &anyhow::Error) -> &[(String, anyhow::Error)] {
    match error.downcast_ref::<WorktreeError>() {
        Some(WorktreeError::Refused(files)) => files,
        other => panic!("expected a refusal, got {other:?}: {error:#}"),
    }
}

#[tokio::test]
async fn apply_to_parent_copies_clean_changes_and_refuses_drift_atomically() {
    let repo = init_git_repo();
    let workspace = parent_workspace(repo.path());

    // Clean apply succeeds and hands over one undo record per file.
    {
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("hello.txt"), "updated cleanly\n").unwrap();
        fs::create_dir_all(wt.path().join("sub")).unwrap();
        fs::write(wt.path().join("sub/new.txt"), "nested file\n").unwrap();
        let (outcome, records) = apply(&wt, &workspace).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.applied.len(), 2);
        let paths: Vec<_> = records.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["hello.txt", "sub/new.txt"]);
        assert!(records[0].existed);
        assert!(records[0].backup_path.is_some());
        assert!(!records[1].existed);
    }
    assert_eq!(
        fs::read_to_string(repo.path().join("hello.txt")).unwrap(),
        "updated cleanly\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("sub/new.txt")).unwrap(),
        "nested file\n"
    );

    // Drift in parent causes atomic refusal: even untouched files are NOT written.
    {
        let wt = IsolatedWorktree::create(repo.path()).unwrap();
        fs::write(wt.path().join("hello.txt"), "worktree edit\n").unwrap();
        fs::write(wt.path().join("second.txt"), "must not be applied\n").unwrap();

        // Parent hello.txt already has uncommitted changes vs HEAD!
        let (outcome, records) = apply(&wt, &workspace).await;
        let err = outcome.error.expect("drift must be refused");
        let [(path, reason)] = refusals(&err) else {
            panic!("{err:#}");
        };
        assert_eq!(path, "hello.txt");
        assert!(
            matches!(
                reason.downcast_ref::<WorktreeError>(),
                Some(WorktreeError::ParentDrift { .. })
            ),
            "{reason:#}"
        );
        assert!(outcome.applied.is_empty() && records.is_empty());
    }
    assert!(
        !repo.path().join("second.txt").exists(),
        "atomic pre-flight drift check must prevent partial writes"
    );
}

#[tokio::test]
async fn an_oversize_file_refuses_the_whole_apply_before_anything_is_written() {
    let repo = init_git_repo();
    let workspace = parent_workspace(repo.path());
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::write(wt.path().join("a_small.txt"), "fine\n").unwrap();
    // Over the workspace's file size cap.
    fs::write(wt.path().join("z_big.bin"), vec![b'x'; 3 * 1024 * 1024]).unwrap();

    let (outcome, records) = apply(&wt, &workspace).await;

    let err = outcome.error.expect("the oversize file must be refused");
    let [(path, reason)] = refusals(&err) else {
        panic!("{err:#}");
    };
    assert_eq!(path, "z_big.bin");
    assert!(
        format!("{reason:#}").contains("file size cap"),
        "{reason:#}"
    );
    assert!(outcome.applied.is_empty() && records.is_empty());
    assert!(!repo.path().join("a_small.txt").exists());
    assert!(!repo.path().join("z_big.bin").exists());
}

#[tokio::test]
async fn an_oversize_parent_file_is_refused_because_it_cannot_be_backed_up() {
    let repo = init_git_repo();
    let workspace = parent_workspace(repo.path());
    let big = vec![b'x'; 3 * 1024 * 1024];
    fs::write(repo.path().join("hello.txt"), &big).unwrap();
    let run = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap()
                .success()
        )
    };
    run(&["commit", "-qam", "big"]);
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::write(wt.path().join("hello.txt"), "small now\n").unwrap();

    let (outcome, _) = apply(&wt, &workspace).await;

    let err = outcome.error.expect("an unbackable file must be refused");
    assert!(format!("{err:#}").contains("parent file"), "{err:#}");
    assert_eq!(fs::read(repo.path().join("hello.txt")).unwrap(), big);
}

#[tokio::test]
async fn a_path_the_workspace_policy_refuses_is_refused_before_anything_is_written() {
    let repo = init_git_repo();
    let workspace = parent_workspace(repo.path());
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::write(wt.path().join("a_fine.txt"), "fine\n").unwrap();
    // Only the workspace itself knows a nested `.builder` is reserved.
    fs::create_dir_all(wt.path().join("sub/.builder")).unwrap();
    fs::write(wt.path().join("sub/.builder/x.txt"), "reserved\n").unwrap();

    let (outcome, records) = apply(&wt, &workspace).await;

    let err = outcome.error.expect("the workspace must refuse the path");
    let [(path, _)] = refusals(&err) else {
        panic!("{err:#}");
    };
    assert_eq!(path, "sub/.builder/x.txt");
    assert!(outcome.applied.is_empty() && records.is_empty());
    assert!(!repo.path().join("a_fine.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_hook_that_blocks_one_file_refuses_the_apply_and_names_it() {
    let repo = init_git_repo();
    let hooks = builder_tools::HookRunner::from_toml(
        r#"
            [[pre_tool_use]]
            name = "no-blocked-dir"
            tools = ["write_file"]
            path_globs = ["blocked/**"]
            command = 'echo "writes to blocked/ need review" >&2; exit 2'
            "#,
    )
    .unwrap();
    let workspace = parent_workspace(repo.path()).with_hooks(hooks);
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::write(wt.path().join("a_fine.txt"), "fine\n").unwrap();
    fs::create_dir_all(wt.path().join("blocked")).unwrap();
    fs::write(wt.path().join("blocked/x.txt"), "denied\n").unwrap();

    let (outcome, records) = apply(&wt, &workspace).await;

    let err = outcome.error.expect("the hook must refuse");
    let [(path, reason)] = refusals(&err) else {
        panic!("{err:#}");
    };
    assert_eq!(path, "blocked/x.txt");
    let reason = format!("{reason:#}");
    assert!(
        reason.contains("no-blocked-dir") && reason.contains("need review"),
        "{reason}"
    );
    assert!(outcome.applied.is_empty() && records.is_empty());
    assert!(
        !repo.path().join("a_fine.txt").exists(),
        "nothing is written"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_hook_also_gates_the_deletion_of_a_file() {
    let repo = init_git_repo();
    let hooks = builder_tools::HookRunner::from_toml(
        r#"
            [[pre_tool_use]]
            name = "keep-keep"
            tools = ["write_file"]
            path_globs = ["keep.txt"]
            command = 'echo "keep.txt is protected" >&2; exit 2'
            "#,
    )
    .unwrap();
    let workspace = parent_workspace(repo.path()).with_hooks(hooks);
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::remove_file(wt.path().join("keep.txt")).unwrap();

    let (outcome, _) = apply(&wt, &workspace).await;

    assert!(format!("{:#}", outcome.error.unwrap()).contains("keep.txt is protected"));
    assert!(repo.path().join("keep.txt").exists());
}

#[tokio::test]
async fn each_undo_record_is_handed_over_before_the_next_file_is_written() {
    let repo = init_git_repo();
    let workspace = parent_workspace(repo.path());
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::write(wt.path().join("a.txt"), "a\n").unwrap();
    fs::write(wt.path().join("b.txt"), "b\n").unwrap();
    fs::write(wt.path().join("c.txt"), "c\n").unwrap();

    let mut seen = Vec::new();
    let outcome = wt
        .apply_to_parent(&workspace, &mut |checkpoint| {
            // What exists on disk at the moment this record is saved.
            let on_disk: Vec<_> = ["a.txt", "b.txt", "c.txt"]
                .into_iter()
                .filter(|name| repo.path().join(name).exists())
                .collect();
            seen.push((checkpoint.path.clone(), on_disk.len()));
            Ok(())
        })
        .await;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        seen,
        [
            ("a.txt".into(), 1),
            ("b.txt".into(), 2),
            ("c.txt".into(), 3)
        ],
        "a crash after any record must leave no unrecorded file behind"
    );
}

#[tokio::test]
async fn a_record_that_cannot_be_saved_stops_the_apply_and_says_so() {
    let repo = init_git_repo();
    let workspace = parent_workspace(repo.path());
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::write(wt.path().join("a.txt"), "a\n").unwrap();
    fs::write(wt.path().join("b.txt"), "b\n").unwrap();

    let outcome = wt
        .apply_to_parent(&workspace, &mut |_| anyhow::bail!("journal is full"))
        .await;

    let err = format!("{:#}", outcome.error.unwrap());
    assert!(
        err.contains("`a.txt` was applied but its undo record could not be saved")
            && err.contains("journal is full"),
        "{err}"
    );
    // The file that was written is reported as applied; the next is untouched.
    assert_eq!(outcome.applied.len(), 1);
    assert!(repo.path().join("a.txt").exists());
    assert!(!repo.path().join("b.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn an_io_failure_midway_keeps_the_records_of_the_files_already_written() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_git_repo();
    fs::create_dir(repo.path().join("sub")).unwrap();
    fs::write(repo.path().join("sub/keep.txt"), "k\n").unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["add", "."]);
    git(&["commit", "-qm", "sub"]);
    let workspace = parent_workspace(repo.path());
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::write(wt.path().join("a_first.txt"), "first\n").unwrap();
    fs::write(wt.path().join("sub/z_second.txt"), "second\n").unwrap();
    // Validation cannot see this, and the second write cannot create its temp file.
    let locked = repo.path().join("sub");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(locked.join("probe"), "").is_ok() {
        // Running as a user the permission bits do not bind (root).
        return;
    }

    let (outcome, records) = apply(&wt, &workspace).await;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    let err = format!("{:#}", outcome.error.expect("the second write must fail"));
    assert!(err.contains("sub/z_second.txt"), "{err}");
    assert_eq!(
        outcome.applied,
        vec![ChangedFile {
            path: "a_first.txt".into(),
            kind: FileChangeKind::Added
        }]
    );
    assert_eq!(
        records.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
        ["a_first.txt"],
        "the record of the file already written was handed over"
    );
    assert!(repo.path().join("a_first.txt").exists());
    assert!(!repo.path().join("sub/z_second.txt").exists());
    let stray: Vec<_> = fs::read_dir(&locked)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(stray.is_empty(), "no temp file may be left: {stray:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_cannot_be_flushed_is_a_warning_and_the_file_is_still_applied() {
    let repo = init_git_repo();
    let workspace = parent_workspace(repo.path());
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    fs::write(wt.path().join("a.txt"), "a\n").unwrap();
    let Some(_unflushable) = builder_config::files::atomic_file::unflushable_directory(repo.path())
    else {
        return;
    };

    let (outcome, records) = apply(&wt, &workspace).await;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.applied.len(), 1);
    assert_eq!(
        records.len(),
        1,
        "the applied file must have its undo record"
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("could not be flushed")),
        "{:?}",
        outcome.warnings
    );
    drop(_unflushable);
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn untracked_file_diff_and_apply_use_the_real_file_mode() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_git_repo();
    let workspace = parent_workspace(repo.path());
    let wt = IsolatedWorktree::create(repo.path()).unwrap();
    let script = wt.path().join("run.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let diff = wt.diff().unwrap();
    assert!(diff.contains("new file mode 100755"), "{diff}");

    let (outcome, _) = apply(&wt, &workspace).await;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    let mode = fs::metadata(repo.path().join("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111);
}

#[test]
fn raii_drop_cleans_up_worktree_even_on_panic() {
    let repo = init_git_repo();
    let repo_path = repo.path().to_path_buf();
    let created_path = std::sync::Arc::new(std::sync::Mutex::new(None::<PathBuf>));
    let slot = created_path.clone();

    let panicked = std::panic::catch_unwind(move || {
        let wt = IsolatedWorktree::create(&repo_path).unwrap();
        *slot.lock().unwrap() = Some(wt.path().to_path_buf());
        panic!("simulated subagent panic");
    });
    assert!(panicked.is_err());

    let wt_path = created_path.lock().unwrap().clone().unwrap();
    assert!(!wt_path.exists());
    let list = git_worktree_list(repo.path());
    assert_eq!(list.matches("worktree ").count(), 1, "{list}");
}
