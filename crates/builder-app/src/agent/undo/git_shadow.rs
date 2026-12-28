//! Lightweight Git shadow tree checkpoints for `/undo` and `/rewind`.
//!
//! When the workspace is the root of a git repository, Builder captures tree
//! snapshots using an isolated temporary `GIT_INDEX_FILE` and `git write-tree`
//! before and after turns that execute shell commands. Because the temporary
//! index lives in the OS temp directory and is deleted immediately on drop,
//! the user's real `.git/index`, `.git/HEAD`, branches, staged changes, and
//! reflog are never modified.
//!
//! During `/undo`, Builder diffs the earliest pre-turn shadow tree against the
//! latest post-turn shadow tree and restores shell-modified, shell-deleted,
//! and shell-created (untracked, non-ignored) files cleanly — while preserving
//! any subsequent external edits to a backup first and skipping paths already
//! handled by `turn_file_checkpoints` or protected under `.builder`/`.git`.

use super::report::FileRestoreReport;
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::memory::digest;
use builder_tools::Workspace;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const SHADOW_SUBDIR: &str = ".builder/git-shadows";

/// One recorded pre/post-shell git shadow tree snapshot for a user turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnGitShadow {
    pub turn_id: i64,
    pub before_tree: String,
    pub after_tree: Option<String>,
}

/// RAII handle for an isolated temporary `GIT_INDEX_FILE`.
/// The path does not exist initially so `git add` creates a clean index from
/// scratch, and is deleted automatically on drop.
struct TempIndexFile {
    path: PathBuf,
}

impl TempIndexFile {
    fn new() -> Self {
        let name = format!("builder-shadow-index-{}.idx", uuid::Uuid::new_v4());
        Self {
            path: std::env::temp_dir().join(name),
        }
    }
}

impl Drop for TempIndexFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Returns `true` only when `workspace_root` is the top-level directory of a
/// git work tree (never a parent repository outside the workspace).
pub fn is_workspace_git_repo(workspace_root: &Path) -> bool {
    let Ok(canonical_ws) = dunce::canonicalize(workspace_root) else {
        return false;
    };
    let inside = git_output(&canonical_ws, &["rev-parse", "--is-inside-work-tree"], None);
    if !matches!(inside, Ok(ref out) if out.trim() == "true") {
        return false;
    }
    let Ok(toplevel) = git_output(&canonical_ws, &["rev-parse", "--show-toplevel"], None) else {
        return false;
    };
    dunce::canonicalize(toplevel.trim()).is_ok_and(|top| top == canonical_ws)
}

/// Capture a lightweight tree snapshot of all tracked and non-ignored untracked
/// files (excluding `.builder/`) using a temporary `GIT_INDEX_FILE`.
///
/// Returns `Ok(None)` when `workspace_root` is not a git repository root.
pub fn capture_tree_snapshot(workspace_root: &Path) -> Result<Option<String>> {
    if !is_workspace_git_repo(workspace_root) {
        return Ok(None);
    }
    let temp_index = TempIndexFile::new();
    let add = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args(["add", "--all", "--", ".", ":(exclude).builder"])
        .env("GIT_INDEX_FILE", &temp_index.path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("Failed to execute git add for shadow checkpoint")?;
    if !add.status.success() {
        let stderr = String::from_utf8_lossy(&add.stderr);
        bail!("git add for shadow checkpoint failed: {}", stderr.trim());
    }
    let tree = git_output(workspace_root, &["write-tree"], Some(&temp_index.path))?;
    let oid = tree.trim().to_owned();
    ensure!(
        is_valid_oid(&oid),
        "Unexpected git write-tree output: '{oid}'"
    );
    Ok(Some(oid))
}

/// Record the pre-shell shadow tree for `(session_id, turn_id)` if one is not
/// already recorded for that turn. Preserves the earliest pre-turn snapshot.
pub fn record_before(workspace_root: &Path, session_id: &str, turn_id: i64) -> Result<bool> {
    if turn_id <= 0 {
        return Ok(false);
    }
    let mut entries = load_shadows(workspace_root, session_id);
    if entries.iter().any(|entry| entry.turn_id == turn_id) {
        return Ok(false);
    }
    let Some(before_tree) = capture_tree_snapshot(workspace_root)? else {
        return Ok(false);
    };
    entries.push(TurnGitShadow {
        turn_id,
        before_tree,
        after_tree: None,
    });
    entries.sort_by_key(|entry| entry.turn_id);
    save_shadows(workspace_root, session_id, &entries)?;
    Ok(true)
}

/// Update the post-shell shadow tree for `(session_id, turn_id)` after a shell
/// command finishes (whether it succeeded or failed).
pub fn record_after(workspace_root: &Path, session_id: &str, turn_id: i64) -> Result<bool> {
    if turn_id <= 0 {
        return Ok(false);
    }
    let mut entries = load_shadows(workspace_root, session_id);
    let Some(entry) = entries.iter_mut().find(|e| e.turn_id == turn_id) else {
        return Ok(false);
    };
    let Some(after_tree) = capture_tree_snapshot(workspace_root)? else {
        return Ok(false);
    };
    entry.after_tree = Some(after_tree);
    save_shadows(workspace_root, session_id, &entries)?;
    Ok(true)
}

/// Remove stored shadow records at or after `min_turn_id` once a rewind commits.
pub fn prune_from(workspace_root: &Path, session_id: &str, min_turn_id: i64) {
    let mut entries = load_shadows(workspace_root, session_id);
    let before = entries.len();
    entries.retain(|entry| entry.turn_id < min_turn_id);
    if entries.len() == before {
        return;
    }
    if entries.is_empty() {
        if let Some(path) = shadow_file_path(workspace_root, session_id) {
            let _ = std::fs::remove_file(path);
        }
    } else {
        let _ = save_shadows(workspace_root, session_id, &entries);
    }
}

/// Restore shell-induced workspace mutations recorded in git shadow snapshots
/// from `min_turn_id` onward, skipping paths already restored by file
/// checkpoints in `already_handled`.
pub fn restore_from_shadows(
    workspace: &Workspace,
    session_id: &str,
    min_turn_id: i64,
    already_handled: &HashSet<String>,
    report: &mut FileRestoreReport,
) -> Result<bool> {
    let entries: Vec<TurnGitShadow> = load_shadows(workspace.root(), session_id)
        .into_iter()
        .filter(|entry| entry.turn_id >= min_turn_id)
        .collect();
    if entries.is_empty() {
        return Ok(false);
    }
    if !is_workspace_git_repo(workspace.root()) {
        return Ok(false);
    }
    let before_tree = entries[0].before_tree.clone();
    let after_tree = match entries.last().and_then(|e| e.after_tree.clone()) {
        Some(tree) => tree,
        None => match capture_tree_snapshot(workspace.root())? {
            Some(tree) => tree,
            None => return Ok(false),
        },
    };
    if before_tree == after_tree {
        return Ok(false);
    }

    let changes = diff_trees(workspace.root(), &before_tree, &after_tree)?;
    let mut touched_any = false;

    for change in changes {
        if already_handled.contains(&change.path) || is_internal_path(&change.path) {
            continue;
        }
        let target = match workspace.validate_restore_target(&change.path) {
            Ok(target) => target,
            Err(err) => {
                report.warnings.push(format!(
                    "Skipped unsafe git shadow path '{}': {err:#}",
                    change.path
                ));
                continue;
            }
        };
        let current = match std::fs::read(&target) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Cannot read '{}' before git shadow undo", change.path)
                });
            }
        };
        let current_hash = current.as_deref().map(digest);

        match change.kind {
            DiffKind::Added => {
                if current.is_none() {
                    report.unchanged.push(change.path);
                    touched_any = true;
                    continue;
                }
                if let Ok(expected_after) = read_blob(workspace.root(), &after_tree, &change.path)
                    && current_hash.as_deref() != Some(digest(&expected_after).as_str())
                {
                    let (backup, _) = workspace.create_file_backup(&change.path)?;
                    report.warnings.push(format!(
                        "{} was modified externally after shell creation; deleted to undo turn (current content saved first)",
                        change.path
                    ));
                    report.external_backups.push((change.path.clone(), backup));
                }
                workspace
                    .remove_created_file(&change.path)
                    .with_context(|| format!("Failed to delete shell-created '{}'", change.path))?;
                report.deleted.push(change.path);
                touched_any = true;
            }
            DiffKind::Modified | DiffKind::Deleted => {
                let before_bytes = read_blob(workspace.root(), &before_tree, &change.path)?;
                let before_hash = digest(&before_bytes);
                if current_hash.as_deref() == Some(before_hash.as_str()) {
                    report.unchanged.push(change.path);
                    touched_any = true;
                    continue;
                }
                if current.is_some() {
                    let diverged = match change.kind {
                        DiffKind::Deleted => true,
                        DiffKind::Modified => {
                            read_blob(workspace.root(), &after_tree, &change.path)
                                .ok()
                                .is_some_and(|after_bytes| {
                                    current_hash.as_deref() != Some(digest(&after_bytes).as_str())
                                })
                        }
                        DiffKind::Added => false,
                    };
                    if diverged {
                        let (backup, _) = workspace.create_file_backup(&change.path)?;
                        report.warnings.push(format!(
                            "{} was modified externally after shell turn; restored to pre-turn git shadow (current content saved first)",
                            change.path
                        ));
                        report.external_backups.push((change.path.clone(), backup));
                    }
                }
                let warning = workspace
                    .restore_file_bytes(&change.path, &before_bytes)
                    .with_context(|| {
                        format!("Failed to restore '{}' from git shadow", change.path)
                    })?;
                report.warnings.extend(warning);
                report.restored.push(change.path);
                touched_any = true;
            }
        }
    }

    Ok(touched_any)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeChange {
    kind: DiffKind,
    path: String,
}

fn diff_trees(workspace_root: &Path, before: &str, after: &str) -> Result<Vec<TreeChange>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args([
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-status",
            "-z",
            before,
            after,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("Failed to execute git diff-tree for shadow undo")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git diff-tree failed: {}", stderr.trim());
    }
    let mut parts = output
        .stdout
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty());
    let mut changes = Vec::new();
    while let Some(status_bytes) = parts.next() {
        let Some(path_bytes) = parts.next() else {
            break;
        };
        let status = String::from_utf8_lossy(status_bytes);
        let path = String::from_utf8_lossy(path_bytes).into_owned();
        let kind = match status.chars().next() {
            Some('A') => DiffKind::Added,
            Some('D') => DiffKind::Deleted,
            Some('M' | 'T') => DiffKind::Modified,
            _ => continue,
        };
        changes.push(TreeChange { kind, path });
    }
    Ok(changes)
}

fn read_blob(workspace_root: &Path, tree: &str, rel_path: &str) -> Result<Vec<u8>> {
    let spec = format!("{tree}:{rel_path}");
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args(["cat-file", "blob", &spec])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("Failed to execute git cat-file for '{rel_path}'"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git cat-file blob '{spec}' failed: {}", stderr.trim());
    }
    Ok(output.stdout)
}

fn git_output(workspace_root: &Path, args: &[&str], index_file: Option<&Path>) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(workspace_root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(index) = index_file {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let output = cmd.output().context("Failed to spawn git")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn is_valid_oid(oid: &str) -> bool {
    (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_internal_path(rel: &str) -> bool {
    let norm = rel.replace('\\', "/");
    norm == ".builder"
        || norm.starts_with(".builder/")
        || norm == ".git"
        || norm.starts_with(".git/")
}

fn shadow_file_path(workspace_root: &Path, session_id: &str) -> Option<PathBuf> {
    let safe_id: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    if safe_id.is_empty() {
        return None;
    }
    Some(
        workspace_root
            .join(SHADOW_SUBDIR)
            .join(format!("{safe_id}.json")),
    )
}

fn load_shadows(workspace_root: &Path, session_id: &str) -> Vec<TurnGitShadow> {
    let Some(path) = shadow_file_path(workspace_root, session_id) else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_shadows(workspace_root: &Path, session_id: &str, entries: &[TurnGitShadow]) -> Result<()> {
    let Some(path) = shadow_file_path(workspace_root, session_id) else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    let json = serde_json::to_string_pretty(entries)?;
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::undo::UndoManager;
    use builder_core::domain::{
        protocol::{Message, Role},
        session::{JournalRepository, SessionRepository},
    };
    use builder_store::Store;

    fn init_git_repo(dir: &Path) {
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "Test User"],
            &["config", "user.email", "test@example.com"],
        ] {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .stdin(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        }
    }

    #[test]
    fn shadow_checkpoints_undo_shell_changes_without_touching_user_index_or_head() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        init_git_repo(dir.path());

        std::fs::write(dir.path().join(".gitignore"), "ignored.log\n").unwrap();
        std::fs::write(dir.path().join("tracked.txt"), "original tracked\n").unwrap();
        std::fs::write(dir.path().join("to_delete.txt"), "keep me\n").unwrap();
        std::fs::write(dir.path().join("staged.txt"), "initial\n").unwrap();
        let add = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args([
                "add",
                ".gitignore",
                "tracked.txt",
                "to_delete.txt",
                "staged.txt",
            ])
            .status()
            .unwrap();
        assert!(add.success());
        let commit = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["commit", "-q", "-m", "init"])
            .status()
            .unwrap();
        assert!(commit.success());

        // Stage a user change in the real git index BEFORE Builder runs.
        std::fs::write(dir.path().join("staged.txt"), "user staged edit\n").unwrap();
        let stage_user = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["add", "staged.txt"])
            .status()
            .unwrap();
        assert!(stage_user.success());
        let head_before = git_output(dir.path(), &["rev-parse", "HEAD"], None).unwrap();
        let index_before =
            git_output(dir.path(), &["diff", "--cached", "--name-only"], None).unwrap();
        assert_eq!(index_before.trim(), "staged.txt");

        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let session = store
            .create("shadow", "local", workspace.root(), "sys")
            .unwrap();
        store
            .append(&session, &Message::text(Role::User, "run shell"))
            .unwrap();
        let turn_id = store.latest_user_seq(&session).unwrap();

        // Capture pre-shell shadow.
        assert!(record_before(workspace.root(), &session, turn_id).unwrap());

        // Simulate shell side effects: modify tracked, delete tracked, create untracked, create ignored.
        std::fs::write(dir.path().join("tracked.txt"), "shell clobbered\n").unwrap();
        std::fs::remove_file(dir.path().join("to_delete.txt")).unwrap();
        std::fs::write(dir.path().join("created_by_shell.txt"), "generated\n").unwrap();
        std::fs::write(dir.path().join("ignored.log"), "build log\n").unwrap();

        // Capture post-shell shadow.
        assert!(record_after(workspace.root(), &session, turn_id).unwrap());

        // Real HEAD and real git index must be 100% untouched!
        let head_after = git_output(dir.path(), &["rev-parse", "HEAD"], None).unwrap();
        let index_after =
            git_output(dir.path(), &["diff", "--cached", "--name-only"], None).unwrap();
        assert_eq!(head_before, head_after);
        assert_eq!(index_before, index_after);

        // Undo the turn via UndoManager.
        let outcome = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap();
        assert_eq!(outcome.turns_undone, 1);
        assert!(outcome.files.restored.contains(&"tracked.txt".to_owned()));
        assert!(outcome.files.restored.contains(&"to_delete.txt".to_owned()));
        assert!(
            outcome
                .files
                .deleted
                .contains(&"created_by_shell.txt".to_owned())
        );

        assert_eq!(
            std::fs::read_to_string(dir.path().join("tracked.txt")).unwrap(),
            "original tracked\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("to_delete.txt")).unwrap(),
            "keep me\n"
        );
        assert!(!dir.path().join("created_by_shell.txt").exists());
        // Ignored files and user's staged edit are untouched.
        assert!(dir.path().join("ignored.log").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("staged.txt")).unwrap(),
            "user staged edit\n"
        );
        let index_final =
            git_output(dir.path(), &["diff", "--cached", "--name-only"], None).unwrap();
        assert_eq!(index_final.trim(), "staged.txt");
    }

    #[test]
    fn non_git_workspace_is_a_clean_noop() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_workspace_git_repo(dir.path()));
        assert_eq!(capture_tree_snapshot(dir.path()).unwrap(), None);
        assert!(!record_before(dir.path(), "s1", 1).unwrap());
    }
}
