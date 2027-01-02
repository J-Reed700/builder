//! Undo for what `shell` commands change, in a workspace that is a git
//! repository.
//!
//! Builder snapshots the workspace right before and right after each command
//! (see [`snapshot`]) and undo reverts only the differences between the two:
//! a file edited between commands is never taken for a command's work. What
//! changes *while* a command runs cannot be told apart, so undo saves the
//! current content of a file under `.buildog/backups` before it overwrites or
//! deletes it. A command Builder never saw the end of has no second snapshot;
//! undo names what differs since and leaves it alone.
//!
//! Symlinks, nested repositories, ignored files and files too large to restore
//! are not covered. The first three are the user's to manage; the last is
//! reported when such a file changed.

mod snapshot;

use super::report::{FileRestoreReport, format_path_list};
use anyhow::{Context, Result};
use builder_core::domain::session::TurnFileCheckpoint;
use builder_tools::Workspace;
use serde::{Deserialize, Serialize};
use snapshot::{Entry, LargeFile, ShadowRepo, Snapshot, shadow_dir};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

/// Beyond this many files, undo saves a copy only of those that no longer
/// hold what the command left: a command that wrote thousands of files would
/// otherwise push every older backup out.
const MAX_SAVED_COPIES: usize = 200;

/// The workspace around one shell command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ShellRecord {
    turn_id: i64,
    before: String,
    /// `None` until the command ends.
    after: Option<String>,
    /// Files Builder's own edits had already changed in this turn: their
    /// checkpoint is older than this snapshot.
    #[serde(default)]
    edited_first: Vec<String>,
    #[serde(default)]
    large_before: Vec<LargeFile>,
    #[serde(default)]
    large_after: Vec<LargeFile>,
    /// Why there is no snapshot, when taking one failed.
    #[serde(default)]
    problem: Option<String>,
}

/// One snapshot or record file at a time in this process.
fn exclusive() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

/// Record the workspace before a shell command. `edited_first` names the files
/// this turn has already checkpointed. Returns `false` when there is nothing
/// to record: the workspace is not a git repository of its own.
pub fn record_before(
    root: &Path,
    session_id: &str,
    turn_id: i64,
    edited_first: Vec<String>,
) -> Result<bool> {
    if turn_id <= 0 {
        return Ok(false);
    }
    let _lock = exclusive();
    let Some(repo) = ShadowRepo::open(root)? else {
        return Ok(false);
    };
    let mut records = load(root, session_id);
    let mut record = ShellRecord {
        turn_id,
        before: String::new(),
        after: None,
        edited_first,
        large_before: Vec::new(),
        large_after: Vec::new(),
        problem: None,
    };
    match repo.capture() {
        Ok(Snapshot { tree, large }) => {
            record.before = tree;
            record.large_before = large;
        }
        Err(error) => record.problem = Some(format!("{error:#}")),
    }
    if records.is_empty() {
        // Once per session is often enough, and nothing waits for it.
        std::thread::spawn(move || repo.prune());
    }
    records.push(record);
    save(root, session_id, &records)?;
    Ok(true)
}

/// Record the workspace once the command of the last [`record_before`] ended,
/// however it ended. Does nothing when no command is waiting for it, so a run
/// that was interrupted can call this too.
pub fn record_after(root: &Path, session_id: &str) -> Result<bool> {
    let _lock = exclusive();
    let mut records = load(root, session_id);
    let Some(record) = records
        .last_mut()
        .filter(|record| record.after.is_none() && record.problem.is_none())
    else {
        return Ok(false);
    };
    let Some(repo) = ShadowRepo::open(root)? else {
        return Ok(false);
    };
    match repo.capture() {
        Ok(Snapshot { tree, large }) if record.before == tree && record.large_before == large => {
            records.pop();
        }
        Ok(Snapshot { tree, large }) => {
            record.after = Some(tree);
            record.large_after = large;
        }
        Err(error) => record.problem = Some(format!("{error:#}")),
    }
    save(root, session_id, &records)?;
    Ok(true)
}

/// Remove the records at or after `min_turn_id` once a rewind commits.
pub fn prune_from(root: &Path, session_id: &str, min_turn_id: i64) {
    let _lock = exclusive();
    let mut records = load(root, session_id);
    let before = records.len();
    records.retain(|record| record.turn_id < min_turn_id);
    if records.len() != before {
        let _ = save(root, session_id, &records);
    }
}

/// Give a forked session its parent's records. `turns` maps the parent's turn
/// ids to the fork's.
pub fn copy_to_fork(
    root: &Path,
    parent: &str,
    child: &str,
    turns: &HashMap<i64, i64>,
) -> Result<()> {
    let _lock = exclusive();
    let records: Vec<ShellRecord> = load(root, parent)
        .into_iter()
        .filter_map(|mut record| {
            record.turn_id = *turns.get(&record.turn_id)?;
            Some(record)
        })
        .collect();
    save(root, child, &records)
}

/// What undoing a run of shell commands does, decided before anything changes.
#[derive(Default)]
pub(super) struct ShellPlan {
    repo: Option<ShadowRepo>,
    restores: Vec<ShellRestore>,
    warnings: Vec<String>,
}

struct ShellRestore {
    path: String,
    before: Entry,
    /// The file is there and does not hold `before`.
    saves_current: bool,
    /// The file is there and does not hold what the command left either.
    diverged: bool,
    /// The content already is `before`'s.
    content_matches: bool,
    /// So is the mode: there is nothing to do.
    unchanged: bool,
}

impl ShellPlan {
    /// The files this plan decides about.
    fn files(&self) -> impl Iterator<Item = &str> {
        self.restores.iter().map(|restore| restore.path.as_str())
    }

    /// The files this plan would really change or delete.
    pub(super) fn changes(&self) -> impl Iterator<Item = &str> {
        self.restores
            .iter()
            .filter(|restore| !restore.unchanged)
            .map(|restore| restore.path.as_str())
    }
}

/// Plan the undo of every command recorded from `min_turn_id` on, reading
/// only, and split off the checkpoints it replaces: a file that both a command
/// and Builder's own edits changed goes back to whichever state came first.
///
/// Never fails: the conversation can still be undone when a snapshot is gone,
/// so what cannot be put back becomes a warning.
pub(super) fn plan(
    workspace: &Workspace,
    session_id: &str,
    min_turn_id: i64,
    checkpoints: Vec<TurnFileCheckpoint>,
) -> (ShellPlan, Vec<TurnFileCheckpoint>) {
    let _lock = exclusive();
    let records: Vec<ShellRecord> = load(workspace.root(), session_id)
        .into_iter()
        .filter(|record| record.turn_id >= min_turn_id)
        .collect();
    let mut plan = ShellPlan::default();
    if records.is_empty() {
        return (plan, checkpoints);
    }
    match ShadowRepo::open(workspace.root()) {
        Ok(Some(repo)) => {
            let mut first_edit: BTreeMap<&str, i64> = BTreeMap::new();
            for checkpoint in &checkpoints {
                first_edit
                    .entry(&checkpoint.path)
                    .and_modify(|turn| *turn = checkpoint.turn_id.min(*turn))
                    .or_insert(checkpoint.turn_id);
            }
            plan_records(workspace, &repo, &records, &first_edit, &mut plan);
            plan.repo = Some(repo);
        }
        Ok(None) => plan
            .warnings
            .push("The workspace is no longer a git repository, so what shell commands changed was not undone".to_owned()),
        Err(error) => plan
            .warnings
            .push(format!("What shell commands changed was not undone: {error:#}")),
    }
    let replaced: HashSet<&str> = plan.files().collect();
    let checkpoints = checkpoints
        .iter()
        .filter(|checkpoint| !replaced.contains(checkpoint.path.as_str()))
        .cloned()
        .collect();
    (plan, checkpoints)
}

fn plan_records(
    workspace: &Workspace,
    repo: &ShadowRepo,
    records: &[ShellRecord],
    first_edit: &BTreeMap<&str, i64>,
    plan: &mut ShellPlan,
) {
    // Each file's state before the first command that changed it and after the
    // last. `None`: its checkpoint is older, or it is not a regular file.
    let mut net: BTreeMap<String, Option<(Entry, Entry)>> = BTreeMap::new();
    let mut large: Vec<String> = Vec::new();
    for record in records {
        if let Some(problem) = &record.problem {
            plan.warnings.push(format!(
                "What a shell command changed was not undone: {problem}"
            ));
            continue;
        }
        let Some(after) = &record.after else {
            plan.warnings.extend(unfinished(repo, record));
            continue;
        };
        let changes = match repo.diff(&record.before, after) {
            Ok(changes) => changes,
            Err(_) => {
                plan.warnings.push(
                    "What a shell command changed was not undone: its snapshot is no longer available"
                        .to_owned(),
                );
                continue;
            }
        };
        for change in changes {
            if is_internal(&change.path) {
                continue;
            }
            let edited_before = first_edit.get(change.path.as_str()).is_some_and(|turn| {
                *turn < record.turn_id
                    || (*turn == record.turn_id && record.edited_first.contains(&change.path))
            });
            let other = change.before == Entry::Other || change.after == Entry::Other;
            if other {
                plan.warnings.push(format!(
                    "{} is or was a symlink or a nested repository, so it was left as it is",
                    change.path
                ));
            }
            net.entry(change.path)
                .and_modify(|state| {
                    if other {
                        *state = None;
                    } else if let Some((_, last)) = state {
                        *last = change.after.clone();
                    }
                })
                .or_insert_with(|| {
                    (!edited_before && !other).then_some((change.before, change.after))
                });
        }
        let known: HashSet<&LargeFile> = record.large_before.iter().collect();
        large.extend(
            record
                .large_after
                .iter()
                .filter(|file| !known.contains(file))
                .map(|file| file.path.clone()),
        );
    }
    if !large.is_empty() {
        large.sort();
        large.dedup();
        plan.warnings.push(format!(
            "Too large to undo, so left as they are: {}",
            format_path_list(&large)
        ));
    }

    let mut found: Vec<(String, Entry, Entry, Option<PathBuf>)> = Vec::new();
    for (path, state) in net {
        let Some((before, after)) = state.filter(|(before, after)| before != after) else {
            continue;
        };
        match workspace.validate_restore_target(&path) {
            Ok(target) => {
                // A folder standing where the command removed a file counts as
                // nothing there: it goes if it is empty by the time the file
                // comes back, and the undo says so if it is not.
                let replaced = matches!((&before, &after), (Entry::File { .. }, Entry::Absent));
                let present = std::fs::symlink_metadata(&target)
                    .is_ok_and(|meta| !(replaced && meta.is_dir()))
                    .then_some(target);
                found.push((path, before, after, present));
            }
            Err(error) => plan
                .warnings
                .push(format!("{path} was left as it is: {error:#}")),
        }
    }
    let present: Vec<&str> = found
        .iter()
        .filter(|(.., target)| target.as_deref().is_some_and(is_readable_file))
        .map(|(path, ..)| path.as_str())
        .collect();
    let now = match repo.hash_files(&present) {
        Ok(now) => now,
        Err(error) => {
            plan.warnings.push(format!(
                "What shell commands changed was not undone: {error:#}"
            ));
            return;
        }
    };
    for (path, before, after, target) in found {
        let current = match (&target, now.get(&path)) {
            (None, _) => None,
            (Some(target), Some(oid)) => Some((oid.as_str(), is_executable(target))),
            (Some(_), None) => {
                plan.warnings.push(format!(
                    "{path} was left as it is: it is not a file Buildog can read"
                ));
                continue;
            }
        };
        let holds = |entry: &Entry| match (entry, current) {
            (Entry::Absent, None) => true,
            (Entry::File { oid, .. }, Some((now, _))) => oid == now,
            _ => false,
        };
        let content_matches = holds(&before);
        let mode_matches = match (&before, current) {
            (Entry::File { executable, .. }, Some((_, now))) => {
                now.is_none_or(|now| now == *executable)
            }
            _ => true,
        };
        // A file already undone or put back by hand stays in the plan: its
        // checkpoint, if there is one, would write a later state over it.
        plan.restores.push(ShellRestore {
            saves_current: current.is_some() && !content_matches,
            diverged: current.is_some() && !content_matches && !holds(&after),
            path,
            before,
            content_matches,
            unchanged: content_matches && mode_matches,
        });
    }
}

/// What to say about a command whose end was never recorded.
fn unfinished(repo: &ShadowRepo, record: &ShellRecord) -> Option<String> {
    let changed: Vec<String> = repo
        .capture()
        .and_then(|now| repo.diff(&record.before, &now.tree))
        .ok()?
        .into_iter()
        .map(|change| change.path)
        .filter(|path| !is_internal(path))
        .collect();
    (!changed.is_empty()).then(|| {
        format!(
            "Buildog stopped while a shell command was running, so it can't tell the command's changes from yours. These changed since and were left as they are: {}",
            format_path_list(&changed)
        )
    })
}

/// Carry out `plan`. A file that cannot be put back is reported, not fatal.
pub(super) fn apply(workspace: &Workspace, plan: ShellPlan, report: &mut FileRestoreReport) {
    report.warnings.extend(plan.warnings);
    let Some(repo) = plan.repo else {
        return;
    };
    let save_all = plan.restores.iter().filter(|r| r.saves_current).count() <= MAX_SAVED_COPIES;
    // What the commands created goes first: it may sit in a folder where a file
    // has to come back, or be a file where a folder has to.
    let mut restores = plan.restores;
    restores.sort_by_key(|restore| !matches!(restore.before, Entry::Absent));
    for restore in restores {
        let path = restore.path.clone();
        if let Err(error) = apply_one(workspace, &repo, restore, save_all, report) {
            report
                .warnings
                .push(format!("{path} was left as it is: {error:#}"));
        }
    }
}

fn apply_one(
    workspace: &Workspace,
    repo: &ShadowRepo,
    restore: ShellRestore,
    save_all: bool,
    report: &mut FileRestoreReport,
) -> Result<()> {
    let ShellRestore {
        path,
        before,
        saves_current,
        diverged,
        content_matches,
        unchanged,
    } = restore;
    if unchanged {
        report.unchanged.push(path);
        return Ok(());
    }
    // Read what goes back before touching what is there.
    let content = match &before {
        Entry::File { oid, .. } if !content_matches => Some(
            repo.read_blob(oid)
                .context("its earlier content is no longer available")?,
        ),
        _ => None,
    };
    if saves_current && (diverged || save_all) {
        let (backup, _) = workspace
            .create_file_backup(&path)
            .context("its current content could not be saved first")?;
        report.external_backups.push((path.clone(), backup));
    }
    match before {
        Entry::File { executable, .. } => {
            if let Some(content) = content {
                report
                    .warnings
                    .extend(workspace.restore_file_bytes(&path, &content)?);
            }
            set_executable(&workspace.validate_restore_target(&path)?, executable)?;
            report.restored.push(path);
        }
        _ => {
            workspace.remove_created_file(&path)?;
            report.deleted.push(path);
        }
    }
    Ok(())
}

fn is_readable_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
        && std::fs::File::open(path).is_ok()
}

/// Whether the owner may execute the file; `None` where files have no such bit.
#[cfg(unix)]
fn is_executable(path: &Path) -> Option<bool> {
    use std::os::unix::fs::PermissionsExt as _;
    Some(std::fs::metadata(path).ok()?.permissions().mode() & 0o100 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> Option<bool> {
    None
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if is_executable(path) == Some(executable) {
        return Ok(());
    }
    let mut permissions = std::fs::metadata(path)?.permissions();
    let mode = permissions.mode();
    permissions.set_mode(if executable {
        // Whoever may read it may run it, as git does.
        mode | ((mode & 0o444) >> 2)
    } else {
        mode & !0o111
    });
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path, _executable: bool) -> Result<()> {
    Ok(())
}

fn is_internal(path: &str) -> bool {
    matches!(path.split(['/', '\\']).next(), Some(".buildog" | ".git"))
}

fn record_file(root: &Path, session_id: &str) -> Option<PathBuf> {
    let safe_id: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    (!safe_id.is_empty()).then(|| {
        root.join(snapshot::SHADOW_SUBDIR)
            .join(format!("{safe_id}.json"))
    })
}

fn load(root: &Path, session_id: &str) -> Vec<ShellRecord> {
    record_file(root, session_id)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save(root: &Path, session_id: &str, records: &[ShellRecord]) -> Result<()> {
    let Some(path) = record_file(root, session_id) else {
        return Ok(());
    };
    if records.is_empty() {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    shadow_dir(root)?;
    let staged = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    std::fs::write(&staged, serde_json::to_string(records)?)?;
    std::fs::rename(&staged, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests;
