//! Lightweight Git shadow tree checkpoints for `/undo` and `/rewind`.
//!
//! When the workspace is the root of a git repository, Builder captures tree
//! snapshots using an isolated temporary `GIT_INDEX_FILE` and `git write-tree`
//! before and after turns that execute shell commands. Because the temporary
//! index lives in the OS temp directory and is deleted immediately on drop,
//! the user's real `.git/index`, `.git/HEAD`, branches, staged changes, and
//! reflog are never modified.
//!
//! During `/undo`, Builder diffs each undone turn's `(before_tree -> after_tree)`
//! individually using `git diff-tree -r --no-renames --raw -z` so manual user
//! edits made *between* turns are never mistaken for shell changes, and
//! non-regular git entries (symlinks `120000`, submodules/gitlinks `160000`)
//! are skipped with a warning rather than corrupted or failing `/undo`.

use super::report::FileRestoreReport;
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::memory::digest;
use builder_tools::Workspace;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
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

/// Collapsed net shell effect on one regular file across one or more undone turns.
struct EffectiveShadowChange {
    /// Earliest pre-turn regular blob OID (`None` if the file did not exist before
    /// the first undone shell turn that touched it).
    before_oid: Option<String>,
    /// Latest post-turn regular blob OID (`None` if the latest undone shell turn
    /// deleted the file).
    after_oid: Option<String>,
}

/// Restore shell-induced workspace mutations recorded in git shadow snapshots
/// from `min_turn_id` onward, skipping paths already restored by file
/// checkpoints in `already_handled`.
///
/// Each turn's `(before_tree -> after_tree)` is diffed individually so manual
/// user edits made *between* shell turns are never touched.
pub fn restore_from_shadows(
    workspace: &Workspace,
    session_id: &str,
    min_turn_id: i64,
    already_handled: &HashSet<String>,
    report: &mut FileRestoreReport,
) -> Result<bool> {
    let mut entries: Vec<TurnGitShadow> = load_shadows(workspace.root(), session_id)
        .into_iter()
        .filter(|entry| entry.turn_id >= min_turn_id)
        .collect();
    if entries.is_empty() {
        return Ok(false);
    }
    if !is_workspace_git_repo(workspace.root()) {
        return Ok(false);
    }
    entries.sort_by_key(|entry| entry.turn_id);

    let last_idx = entries.len() - 1;
    let mut collapsed: BTreeMap<String, EffectiveShadowChange> = BTreeMap::new();
    let mut warned_non_regular: HashSet<String> = HashSet::new();

    for (idx, entry) in entries.iter().enumerate() {
        let after_tree = match &entry.after_tree {
            Some(tree) => tree.clone(),
            // Only fall back to the live working tree for an interrupted final turn.
            None if idx == last_idx => match capture_tree_snapshot(workspace.root())? {
                Some(tree) => tree,
                None => continue,
            },
            None => continue,
        };
        if entry.before_tree == after_tree {
            continue;
        }
        let raw_changes = diff_trees_raw(workspace.root(), &entry.before_tree, &after_tree)?;
        for change in raw_changes {
            if already_handled.contains(&change.path) || is_internal_path(&change.path) {
                continue;
            }
            if !is_regular_or_absent_mode(&change.src_mode)
                || !is_regular_or_absent_mode(&change.dst_mode)
            {
                if warned_non_regular.insert(change.path.clone()) {
                    report.warnings.push(format!(
                        "Skipped non-regular git entry '{}' (modes {} -> {}) during shadow undo",
                        change.path, change.src_mode, change.dst_mode
                    ));
                }
                collapsed.remove(&change.path);
                continue;
            }
            if warned_non_regular.contains(&change.path) {
                continue;
            }
            let src_oid = is_regular_mode(&change.src_mode).then_some(change.src_oid);
            let dst_oid = is_regular_mode(&change.dst_mode).then_some(change.dst_oid);
            collapsed
                .entry(change.path)
                .and_modify(|existing| {
                    existing.after_oid = dst_oid.clone();
                })
                .or_insert(EffectiveShadowChange {
                    before_oid: src_oid,
                    after_oid: dst_oid,
                });
        }
    }

    let mut touched_any = false;
    for (path, change) in collapsed {
        let target = match workspace.validate_restore_target(&path) {
            Ok(target) => target,
            Err(err) => {
                report
                    .warnings
                    .push(format!("Skipped unsafe git shadow path '{path}': {err:#}"));
                continue;
            }
        };
        let current = match std::fs::read(&target) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Cannot read '{path}' before git shadow undo"));
            }
        };
        let current_hash = current.as_deref().map(digest);

        match (&change.before_oid, &change.after_oid) {
            (None, None) => {}
            (None, Some(after_oid)) => {
                // File was newly created by a shell turn: delete it.
                if current.is_none() {
                    report.unchanged.push(path);
                    touched_any = true;
                    continue;
                }
                if let Ok(expected_after) = read_blob_by_oid(workspace.root(), after_oid)
                    && current_hash.as_deref() != Some(digest(&expected_after).as_str())
                {
                    let (backup, _) = workspace.create_file_backup(&path)?;
                    report.warnings.push(format!(
                        "{path} was modified externally after shell creation; deleted to undo turn (current content saved first)"
                    ));
                    report.external_backups.push((path.clone(), backup));
                }
                workspace
                    .remove_created_file(&path)
                    .with_context(|| format!("Failed to delete shell-created '{path}'"))?;
                report.deleted.push(path);
                touched_any = true;
            }
            (Some(before_oid), after_opt) => {
                let before_bytes = read_blob_by_oid(workspace.root(), before_oid)?;
                let before_hash = digest(&before_bytes);
                if current_hash.as_deref() == Some(before_hash.as_str()) {
                    report.unchanged.push(path);
                    touched_any = true;
                    continue;
                }
                if current.is_some() {
                    let diverged = match after_opt {
                        None => true,
                        Some(after_oid) => read_blob_by_oid(workspace.root(), after_oid)
                            .ok()
                            .is_some_and(|after_bytes| {
                                current_hash.as_deref() != Some(digest(&after_bytes).as_str())
                            }),
                    };
                    if diverged {
                        let (backup, _) = workspace.create_file_backup(&path)?;
                        report.warnings.push(format!(
                            "{path} was modified externally after shell turn; restored to pre-turn git shadow (current content saved first)"
                        ));
                        report.external_backups.push((path.clone(), backup));
                    }
                }
                let warning = workspace
                    .restore_file_bytes(&path, &before_bytes)
                    .with_context(|| format!("Failed to restore '{path}' from git shadow"))?;
                report.warnings.extend(warning);
                report.restored.push(path);
                touched_any = true;
            }
        }
    }

    Ok(touched_any)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawTreeChange {
    src_mode: String,
    dst_mode: String,
    src_oid: String,
    dst_oid: String,
    path: String,
}

fn is_regular_mode(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

fn is_regular_or_absent_mode(mode: &str) -> bool {
    mode == "000000" || is_regular_mode(mode)
}

fn diff_trees_raw(workspace_root: &Path, before: &str, after: &str) -> Result<Vec<RawTreeChange>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args([
            "diff-tree",
            "-r",
            "--no-renames",
            "--raw",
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
    while let Some(meta_bytes) = parts.next() {
        let Some(path_bytes) = parts.next() else {
            break;
        };
        let meta = String::from_utf8_lossy(meta_bytes);
        let stripped = meta.strip_prefix(':').unwrap_or(&meta);
        let mut fields = stripped.split_whitespace();
        let (Some(src_mode), Some(dst_mode), Some(src_oid), Some(dst_oid), Some(_status)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        let path = String::from_utf8_lossy(path_bytes).into_owned();
        changes.push(RawTreeChange {
            src_mode: src_mode.to_owned(),
            dst_mode: dst_mode.to_owned(),
            src_oid: src_oid.to_owned(),
            dst_oid: dst_oid.to_owned(),
            path,
        });
    }
    Ok(changes)
}

fn read_blob_by_oid(workspace_root: &Path, oid: &str) -> Result<Vec<u8>> {
    ensure!(is_valid_oid(oid), "Invalid git blob OID '{oid}'");
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args(["cat-file", "blob", oid])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("Failed to execute git cat-file for '{oid}'"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git cat-file blob '{oid}' failed: {}", stderr.trim());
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
    fn multi_turn_shadow_undo_preserves_manual_edits_made_between_shell_turns() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        init_git_repo(dir.path());

        std::fs::write(dir.path().join("README.md"), "v1\n").unwrap();
        Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["add", "README.md"])
            .status()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["commit", "-q", "-m", "init"])
            .status()
            .unwrap();

        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let session = store
            .create("between-turns", "local", workspace.root(), "sys")
            .unwrap();

        // Turn 1: shell creates a.txt
        store
            .append(&session, &Message::text(Role::User, "turn 1"))
            .unwrap();
        let t1 = store.latest_user_seq(&session).unwrap();
        record_before(workspace.root(), &session, t1).unwrap();
        std::fs::write(dir.path().join("a.txt"), "from turn 1\n").unwrap();
        record_after(workspace.root(), &session, t1).unwrap();
        store
            .append(&session, &Message::text(Role::Assistant, "done 1"))
            .unwrap();

        // User manually edits README.md BETWEEN Turn 1 and Turn 2!
        std::fs::write(dir.path().join("README.md"), "user manual edit\n").unwrap();

        // Turn 2: shell creates b.txt
        store
            .append(&session, &Message::text(Role::User, "turn 2"))
            .unwrap();
        let t2 = store.latest_user_seq(&session).unwrap();
        record_before(workspace.root(), &session, t2).unwrap();
        std::fs::write(dir.path().join("b.txt"), "from turn 2\n").unwrap();
        record_after(workspace.root(), &session, t2).unwrap();
        store
            .append(&session, &Message::text(Role::Assistant, "done 2"))
            .unwrap();

        // Undo both turns: a.txt and b.txt are deleted, README.md keeps the user's manual edit!
        let outcome = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 2, true, false)
            .unwrap();
        assert!(!dir.path().join("a.txt").exists());
        assert!(!dir.path().join("b.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
            "user manual edit\n"
        );
        assert!(
            !outcome.files.restored.contains(&"README.md".to_owned()),
            "{:?}",
            outcome.files
        );
    }

    #[cfg(unix)]
    #[test]
    fn shadow_undo_skips_symlinks_with_warning_instead_of_corrupting_them() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        init_git_repo(dir.path());

        std::fs::write(dir.path().join("target.txt"), "hello\n").unwrap();
        Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["add", "target.txt"])
            .status()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["commit", "-q", "-m", "init"])
            .status()
            .unwrap();

        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let session = store
            .create("symlink", "local", workspace.root(), "sys")
            .unwrap();
        store
            .append(&session, &Message::text(Role::User, "make symlink"))
            .unwrap();
        let t1 = store.latest_user_seq(&session).unwrap();

        record_before(workspace.root(), &session, t1).unwrap();
        std::os::unix::fs::symlink("target.txt", dir.path().join("link.txt")).unwrap();
        std::fs::write(dir.path().join("regular.txt"), "created\n").unwrap();
        record_after(workspace.root(), &session, t1).unwrap();

        let outcome = UndoManager::new(&workspace)
            .undo_turns(&mut store, &session, 1, true, false)
            .unwrap();
        // Regular file was deleted, symlink was skipped safely with a warning.
        assert!(!dir.path().join("regular.txt").exists());
        assert!(
            std::fs::symlink_metadata(dir.path().join("link.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            outcome
                .files
                .warnings
                .iter()
                .any(|w| w.contains("non-regular") && w.contains("link.txt")),
            "{:?}",
            outcome.files.warnings
        );
    }

    #[test]
    fn non_git_workspace_is_a_clean_noop() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_workspace_git_repo(dir.path()));
        assert_eq!(capture_tree_snapshot(dir.path()).unwrap(), None);
        assert!(!record_before(dir.path(), "s1", 1).unwrap());
    }
}
