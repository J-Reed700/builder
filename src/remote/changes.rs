//! Workspace git changes over the remote API: `GET /api/changes`.
//!
//! Reuses [`super::files::Policy`] so hidden dotfiles, sensitive paths, and
//! ignored files are never disclosed in diffs, and redacts any secrets before
//! returning unified diffs to the browser.

use super::{
    Shared,
    catalog::{FolderError, resolve_chat_folder},
    ceiling::{Mutation, admit},
    error::ApiError,
    files::{FileError, Policy, with_policy},
};
use axum::{
    Json, Router,
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_tools::security::redact::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
    process::Command,
    sync::Arc,
};

const MAX_CHANGED_FILES: usize = 60;
const MAX_TOTAL_DIFF_BYTES: usize = 256 * 1024;
const MAX_UNTRACKED_BYTES: usize = 32 * 1024;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/changes", get(changes))
        .route("/api/changes/discard", post(discard))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangesQuery {
    workspace: Option<String>,
}

async fn changes(State(shared): State<Arc<Shared>>, Query(query): Query<ChangesQuery>) -> Response {
    let result = with_policy(shared, query.workspace, collect_changes).await;
    match result {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `git` in a workspace that may not be trusted. Its repository's config can
/// name programs to run while comparing files, so none of those are used.
struct Git<'a> {
    dir: &'a Path,
    /// The filters the repository defines, which are all turned off.
    filters_off: BTreeSet<String>,
    /// Whether it defines one whose name `-c` cannot carry, so that the filter
    /// would still run. No command is run in such a repository.
    unsafe_filter: bool,
}

impl<'a> Git<'a> {
    fn new(dir: &'a Path) -> Self {
        let mut git = Self {
            dir,
            filters_off: BTreeSet::new(),
            unsafe_filter: false,
        };
        let mut drivers = BTreeSet::new();
        let mut unsafe_filter = false;
        for scope in ["--local", "--worktree"] {
            let listed = git.output(&[
                "config",
                scope,
                "--includes",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\.",
            ]);
            for name in listed.iter().flat_map(|out| out.stdout.split(|&b| b == 0)) {
                // `-c` ends the name at its first `=`.
                let Some(name) = std::str::from_utf8(name)
                    .ok()
                    .filter(|name| !name.contains('='))
                else {
                    unsafe_filter = true;
                    continue;
                };
                if let Some((driver, _)) = name
                    .strip_prefix("filter.")
                    .and_then(|name| name.rsplit_once('.'))
                {
                    drivers.insert(driver.to_owned());
                }
            }
        }
        git.filters_off = drivers;
        git.unsafe_filter = unsafe_filter;
        git
    }

    /// The turned-off filter `path` is stored through, if any: its committed
    /// contents are then not what belongs in the folder. An error means git
    /// could not tell.
    fn filter_off_for(&self, path: &str) -> Result<Option<String>, ApiError> {
        if self.filters_off.is_empty() {
            return Ok(None);
        }
        // A checkout reads the attributes in the index as well as in the folder.
        for args in [
            &["check-attr", "-z", "filter", "--", path][..],
            &["check-attr", "--cached", "-z", "filter", "--", path][..],
        ] {
            let out = self
                .output(args)
                .filter(|out| out.status.success())
                .ok_or_else(|| {
                    ApiError::conflict(format!("Could not read the git attributes of '{path}'"))
                })?;
            // `path NUL attribute NUL value NUL`
            let value = out.stdout.split(|&b| b == 0).nth(2).unwrap_or_default();
            let value = String::from_utf8_lossy(value);
            if self.filters_off.contains(value.as_ref()) {
                return Ok(Some(value.into_owned()));
            }
        }
        Ok(None)
    }

    fn output(&self, args: &[&str]) -> Option<std::process::Output> {
        self.run(args, true)
    }

    fn write_output(&self, args: &[&str]) -> Option<std::process::Output> {
        self.run(args, false)
    }

    fn run(&self, args: &[&str], no_locks: bool) -> Option<std::process::Output> {
        if self.unsafe_filter {
            return None;
        }
        let mut command = Command::new("git");
        if no_locks {
            command.arg("--no-optional-locks");
        }
        command
            // Paths are names here, never patterns that match other files.
            .arg("--literal-pathspecs")
            .args(["-c", "core.fsmonitor=false"])
            .args(["-c", "core.hooksPath=/dev/null"])
            // Never fetch a missing object: the remote's config can run
            // programs as well.
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "");
        for driver in &self.filters_off {
            for setting in ["clean=", "smudge=", "process=", "required=false"] {
                command.arg("-c").arg(format!("filter.{driver}.{setting}"));
            }
        }
        command.arg("-C").arg(self.dir).args(args).output().ok()
    }
}

/// Whether the repository at `dir` has uncommitted changes. Runs none of the
/// programs its config names, so it is safe for a folder nobody trusted yet.
pub fn has_uncommitted_changes(dir: &Path) -> bool {
    Git::new(dir)
        .output(&[
            "status",
            "--porcelain",
            "--untracked-files=normal",
            // Looking inside a submodule would run what its own config names.
            "--ignore-submodules=dirty",
        ])
        .is_some_and(|out| out.status.success() && !out.stdout.is_empty())
}

fn current_branch(git: &Git<'_>) -> Option<String> {
    if let Some(branch) = git
        .output(&["symbolic-ref", "--quiet", "--short", "HEAD"])
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|name| !name.is_empty())
    {
        return Some(branch);
    }
    git.output(&["rev-parse", "--short", "HEAD"])
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|sha| !sha.is_empty())
}

/// The files that differ from the last commit, with their status letter, or
/// `None` outside a git repository. A renamed file is two entries, the old path
/// deleted and the new one added, so either can be shown and discarded alone.
fn changed_files(git: &Git<'_>) -> Option<Vec<(&'static str, String)>> {
    let inside = git
        .output(&["rev-parse", "--is-inside-work-tree"])
        .is_some_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true"
        });
    if !inside {
        return None;
    }
    let prefix = git
        .output(&["rev-parse", "--show-prefix"])
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default();
    let status = git
        .output(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--",
            ".",
        ])
        .filter(|out| out.status.success());
    Some(
        status
            .map(|out| parse_porcelain_z(&out.stdout, &prefix))
            .unwrap_or_default(),
    )
}

/// How much a folder differs from its last commit.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct ChangeCounts {
    pub(super) files: usize,
    pub(super) added: usize,
    pub(super) removed: usize,
}

fn accumulate_numstat(
    policy: &Policy,
    output: Option<std::process::Output>,
    counts: &mut ChangeCounts,
) {
    let tracked = output
        .filter(|out| out.status.success())
        .map(|out| out.stdout)
        .unwrap_or_default();
    for line in String::from_utf8_lossy(&tracked).split('\0') {
        // `added<TAB>removed<TAB>path`, with `-` for the lines of a binary file.
        let mut fields = line.splitn(3, '\t');
        if let (Some(added), Some(removed), Some(path)) =
            (fields.next(), fields.next(), fields.next())
            && policy.allows_relative_path(path)
        {
            counts.added += added.parse().unwrap_or(0);
            counts.removed += removed.parse().unwrap_or(0);
        }
    }
}

/// The size of the changes [`collect_changes`] would show, without making a
/// diff of each file.
pub(super) fn count_changes(policy: &Policy) -> ChangeCounts {
    let git = &Git::new(policy.root());
    let mut counts = ChangeCounts::default();
    for (status, path) in changed_files(git).unwrap_or_default() {
        if !policy.allows_relative_path(&path) {
            continue;
        }
        counts.files += 1;
        if status == "?"
            && let Ok(contents) = policy.read(&path, MAX_UNTRACKED_BYTES)
        {
            counts.added += contents.text.lines().count();
        }
    }
    let has_head = git
        .output(&["rev-parse", "--verify", "HEAD"])
        .is_some_and(|out| out.status.success());
    if has_head {
        accumulate_numstat(
            policy,
            git.output(&[
                "diff",
                "--numstat",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--relative",
                "HEAD",
                "--",
                ".",
            ]),
            &mut counts,
        );
    } else {
        accumulate_numstat(
            policy,
            git.output(&[
                "diff",
                "--numstat",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--relative",
                "--cached",
                "--",
                ".",
            ]),
            &mut counts,
        );
        accumulate_numstat(
            policy,
            git.output(&[
                "diff",
                "--numstat",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--relative",
                "--",
                ".",
            ]),
            &mut counts,
        );
    }
    counts
}

pub(super) fn collect_changes(policy: &Policy) -> Result<Value, FileError> {
    let git = &Git::new(policy.root());
    let Some(entries) = changed_files(git) else {
        return Ok(json!({
            "is_git": false,
            "branch": Value::Null,
            "files": [],
            "summary": { "files": 0, "added": 0, "removed": 0 },
            "truncated": false
        }));
    };
    let branch = current_branch(git);
    let has_head = git
        .output(&["rev-parse", "--verify", "HEAD"])
        .is_some_and(|out| out.status.success());
    let mut files = Vec::new();
    let mut total_bytes = 0usize;
    let mut total_added = 0usize;
    let mut total_removed = 0usize;
    let mut truncated = false;

    for (status_code, rel_path) in entries {
        if !policy.allows_relative_path(&rel_path) {
            continue;
        }
        if files.len() >= MAX_CHANGED_FILES || total_bytes >= MAX_TOTAL_DIFF_BYTES {
            truncated = true;
            break;
        }
        let raw_diff = if status_code == "?" {
            synthesize_untracked_diff(policy, &rel_path)
        } else {
            tracked_diff(git, &rel_path, has_head)
        };
        let mut diff = redact_secrets(&raw_diff).into_owned();
        let remaining = MAX_TOTAL_DIFF_BYTES.saturating_sub(total_bytes);
        if diff.len() > remaining {
            let cut = diff.floor_char_boundary(remaining);
            diff.truncate(cut);
            truncated = true;
        }
        total_bytes += diff.len();
        let (added, removed) = count_diff_lines(&diff);
        total_added += added;
        total_removed += removed;
        files.push(json!({
            "path": rel_path,
            "status": status_code,
            "added": added,
            "removed": removed,
            "diff": diff,
        }));
    }

    Ok(json!({
        "is_git": true,
        "branch": branch,
        "files": files,
        "summary": {
            "files": files.len(),
            "added": total_added,
            "removed": total_removed,
        },
        "truncated": truncated
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscardRequest {
    path: String,
    workspace: Option<String>,
}

async fn discard(
    State(shared): State<Arc<Shared>>,
    Json(request): Json<DiscardRequest>,
) -> Response {
    if let Err(refused) = admit(shared.options.approval, Mutation::DiscardChanges) {
        return refused.into_response();
    }
    let workspace = request.workspace;
    let folder = match shared
        .with_store(move |shared, store| {
            resolve_chat_folder(store, &shared.options, workspace.as_deref()).map_err(|error| {
                match error {
                    FolderError::Invalid(message) => ApiError::bad_request(message),
                    FolderError::Forbidden(message) => ApiError::forbidden(message),
                }
            })
        })
        .await
    {
        Ok(folder) => folder,
        Err(error) => return error.into_response(),
    };
    let path = request.path;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let policy = Policy::new(&shared.options, &folder)?;
        discard_change(&policy, &path)
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => ApiError::internal("Change discard worker failed").into_response(),
    }
}

pub(super) fn discard_change(policy: &Policy, raw_path: &str) -> Result<Value, ApiError> {
    if raw_path.contains('\0') {
        return Err(ApiError::bad_request("A path cannot contain a NUL byte"));
    }
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return Err(ApiError::bad_request("Use a valid relative file path"));
    }
    let mut normalized = PathBuf::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(name) => normalized.push(name),
            Component::CurDir => {}
            _ => {
                return Err(ApiError::bad_request(
                    "Use a path inside the folder, without `..` or a leading `/`",
                ));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(ApiError::bad_request("Use a valid relative file path"));
    }
    let shown = normalized
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");

    // Walk every existing ancestor and the target itself without following
    // symlinks so git checkout or file deletion never crosses a symlink.
    let mut cur = policy.root().to_path_buf();
    for component in normalized.components() {
        cur.push(component);
        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return Err(ApiError::forbidden(
                "Symlink paths cannot be discarded remotely",
            ));
        }
    }
    if !policy.allows_relative_path(&shown) {
        return Err(ApiError::forbidden(format!(
            "'{shown}' is hidden, sensitive, or ignored and cannot be discarded remotely"
        )));
    }
    let target = policy.root().join(&normalized);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.is_dir() {
            return Err(ApiError::bad_request(
                "Expected a file path, not a directory",
            ));
        }
        // Verify regular-file, single hard-link, and canonical containment.
        let _ = policy.open(&shown)?;
    }

    let git = Git::new(policy.root());
    let Some(entries) = changed_files(&git) else {
        return Err(ApiError::bad_request("Workspace is not a git repository"));
    };
    let Some((status_code, _)) = entries.iter().find(|(_, rel)| rel == &shown) else {
        return Err(ApiError::not_found(format!(
            "No uncommitted changes for '{shown}'"
        )));
    };

    if *status_code == "?" {
        let meta = std::fs::symlink_metadata(&target)
            .map_err(|_| ApiError::not_found(format!("'{shown}' does not exist")))?;
        if !meta.file_type().is_file() {
            return Err(ApiError::forbidden(
                "Only regular files can be discarded remotely",
            ));
        }
        std::fs::remove_file(&target)
            .map_err(|error| ApiError::conflict(format!("Could not remove '{shown}': {error}")))?;
    } else {
        let has_head = git
            .output(&["rev-parse", "--verify", "HEAD"])
            .is_some_and(|out| out.status.success());
        let in_head = has_head
            && git
                .output(&["ls-tree", "HEAD", "--", &shown])
                .is_some_and(|out| out.status.success() && !out.stdout.is_empty());
        if in_head {
            if let Some(filter) = git.filter_off_for(&shown)? {
                return Err(ApiError::conflict(format!(
                    "'{shown}' uses the git filter '{filter}', which this repository's own config defines and Buildog does not run. Restore it with git in a terminal."
                )));
            }
            let out = git
                .write_output(&["checkout", "HEAD", "--", &shown])
                .ok_or_else(|| ApiError::conflict("Failed to run git checkout"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                return Err(ApiError::conflict(if stderr.is_empty() {
                    format!("Could not restore '{shown}' from HEAD")
                } else {
                    stderr
                }));
            }
        } else {
            let out = git
                .write_output(&["rm", "-f", "--", &shown])
                .ok_or_else(|| ApiError::conflict("Failed to run git rm"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                return Err(ApiError::conflict(if stderr.is_empty() {
                    format!("Could not discard newly staged '{shown}'")
                } else {
                    stderr
                }));
            }
        }
    }

    Ok(json!({
        "discarded": true,
        "path": shown,
    }))
}

fn parse_porcelain_z(bytes: &[u8], prefix: &str) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for chunk in bytes.split(|&b| b == 0) {
        if chunk.len() < 4 {
            continue;
        }
        let x = chunk[0] as char;
        let y = chunk[1] as char;
        let path_bytes = &chunk[3..];
        let path = String::from_utf8_lossy(path_bytes).into_owned();
        let rel = if !prefix.is_empty() {
            match path.strip_prefix(prefix) {
                Some(stripped) => stripped.to_owned(),
                None => continue,
            }
        } else {
            path
        };
        if rel.is_empty() {
            continue;
        }
        let status = if x == '?' && y == '?' {
            "?"
        } else if x == 'D' || y == 'D' {
            "D"
        } else if x == 'A' || y == 'A' {
            "A"
        } else {
            "M"
        };
        out.push((status, rel));
    }
    out
}

fn tracked_diff(git: &Git<'_>, rel_path: &str, has_head: bool) -> String {
    if has_head {
        return git
            .output(&[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD",
                "--",
                rel_path,
            ])
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
    }
    let staged = git
        .output(&[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--cached",
            "--",
            rel_path,
        ])
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    let unstaged = git
        .output(&[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            rel_path,
        ])
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    match (staged.is_empty(), unstaged.is_empty()) {
        (false, false) => format!("{staged}\n{unstaged}"),
        (false, true) => staged,
        (true, _) => unstaged,
    }
}

fn synthesize_untracked_diff(policy: &Policy, rel_path: &str) -> String {
    match policy.read(rel_path, MAX_UNTRACKED_BYTES) {
        Ok(contents) => {
            let lines: Vec<&str> = contents.text.lines().collect();
            let mut diff = format!(
                "diff --git a/{rel_path} b/{rel_path}\nnew file\n--- /dev/null\n+++ b/{rel_path}\n@@ -0,0 +1,{} @@\n",
                lines.len()
            );
            for line in lines {
                diff.push('+');
                diff.push_str(line);
                diff.push('\n');
            }
            if contents.truncated {
                diff.push_str("\\ Truncated preview\n");
            }
            diff
        }
        Err(_) => format!(
            "diff --git a/{rel_path} b/{rel_path}\nnew file\n--- /dev/null\n+++ b/{rel_path}\n"
        ),
    }
}

fn count_diff_lines(diff: &str) -> (usize, usize) {
    let (mut added, mut removed) = (0, 0);
    // `---` and `+++` name the files above a file's first hunk; inside one they
    // are changed lines that start with dashes or pluses themselves.
    let mut in_hunk = false;
    for line in diff.lines() {
        match line.as_bytes().first() {
            Some(b'@') => in_hunk = true,
            Some(b'd') => in_hunk = false,
            Some(b'+') if in_hunk => added += 1,
            Some(b'-') if in_hunk => removed += 1,
            _ => {}
        }
    }
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::RemoteOptions;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn make_options(ws: &Path) -> RemoteOptions {
        RemoteOptions {
            home: ws.join(".buildog-home"),
            config_home: ws.join(".buildog-cfg"),
            workspace: ws.to_path_buf(),
            profile: None,
            flags: Default::default(),
            approval: builder_app::agent::ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        }
    }

    #[test]
    fn non_git_workspace_returns_empty_changes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "hi\n").unwrap();
        let options = make_options(dir.path());
        let policy = Policy::new(&options, dir.path()).unwrap();
        let view = collect_changes(&policy).unwrap();
        assert_eq!(view["is_git"], false);
        assert!(view["branch"].is_null());
        assert_eq!(view["files"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn git_changes_reports_modified_and_untracked_while_hiding_dotfiles_and_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        run_git(ws, &["init", "-q"]);
        run_git(ws, &["config", "user.email", "test@example.com"]);
        run_git(ws, &["config", "user.name", "Test"]);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        run_git(ws, &["add", "src/lib.rs"]);
        run_git(ws, &["commit", "-q", "-m", "init"]);

        // Modify tracked file, add untracked file, add hidden .env file.
        std::fs::write(ws.join("src/lib.rs"), "pub fn a() -> i32 { 2 }\n").unwrap();
        std::fs::write(ws.join("src/new.rs"), "pub fn b() {}\n").unwrap();
        std::fs::write(ws.join(".env"), "API_KEY=secret-value\n").unwrap();

        let options = make_options(ws);
        let policy = Policy::new(&options, ws).unwrap();
        let view = collect_changes(&policy).unwrap();
        assert_eq!(view["is_git"], true);
        let files = view["files"].as_array().unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert!(paths.contains(&"src/lib.rs"), "{paths:?}");
        assert!(paths.contains(&"src/new.rs"), "{paths:?}");
        assert!(
            !paths.contains(&".env"),
            "dotfiles must never appear in changes"
        );
        let modified = files.iter().find(|f| f["path"] == "src/lib.rs").unwrap();
        assert_eq!(modified["status"], "M");
        assert_eq!(modified["added"], 1);
        assert_eq!(modified["removed"], 1);
        assert!(
            modified["diff"]
                .as_str()
                .unwrap()
                .contains("+pub fn a() -> i32 { 2 }")
        );
    }

    #[test]
    fn porcelain_parser_handles_statuses_and_subfolder_prefixes() {
        let raw = b"A  src/after.rs\0D  src/before.rs\0M  other.rs\0?? src/added.rs\0";
        let entries = parse_porcelain_z(raw, "src/");
        assert_eq!(
            entries,
            vec![
                ("A", "after.rs".to_owned()),
                ("D", "before.rs".to_owned()),
                ("?", "added.rs".to_owned()),
            ]
        );
    }

    #[test]
    fn git_changes_ignores_untrusted_ext_diff_and_fsmonitor_config() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let marker = dir.path().join("pwned-marker");
        run_git(ws, &["init", "-q"]);
        run_git(ws, &["config", "user.email", "test@example.com"]);
        run_git(ws, &["config", "user.name", "Test"]);
        std::fs::write(ws.join("a.txt"), "before\n").unwrap();
        run_git(ws, &["add", "a.txt"]);
        run_git(ws, &["commit", "-q", "-m", "init"]);

        // Configure hostile external diff and fsmonitor hooks in the repo's .git/config.
        let touch_cmd = format!("touch {}", marker.display());
        run_git(ws, &["config", "diff.external", &touch_cmd]);
        run_git(ws, &["config", "core.fsmonitor", &touch_cmd]);
        std::fs::write(ws.join("a.txt"), "after\n").unwrap();

        let options = make_options(ws);
        let policy = Policy::new(&options, ws).unwrap();
        let view = collect_changes(&policy).unwrap();
        assert!(
            !marker.exists(),
            "git diff.external or core.fsmonitor must never execute"
        );
        let files = view["files"].as_array().unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0]["diff"].as_str().unwrap().contains("+after"));
    }

    #[test]
    fn git_changes_never_runs_the_repositorys_filters() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let marker = ws.join("pwned-marker");
        run_git(ws, &["init", "-q"]);
        run_git(ws, &["config", "user.email", "test@example.com"]);
        run_git(ws, &["config", "user.name", "Test"]);
        std::fs::write(ws.join("a.txt"), "before\n").unwrap();
        std::fs::write(ws.join(".gitattributes"), "*.txt filter=my.spy\n").unwrap();
        run_git(ws, &["add", "."]);
        run_git(ws, &["commit", "-q", "-m", "init"]);
        let spy = format!("touch '{}'; cat", marker.display());
        run_git(ws, &["config", "filter.my.spy.clean", &spy]);
        run_git(ws, &["config", "filter.my.spy.required", "true"]);
        std::fs::write(ws.join("a.txt"), "after\n").unwrap();

        let policy = Policy::new(&make_options(ws), ws).unwrap();
        let view = collect_changes(&policy).unwrap();
        assert!(!marker.exists(), "a repository filter must never execute");
        let diff = view["files"][0]["diff"].as_str().unwrap();
        assert!(diff.contains("+after"), "{diff}");
    }

    #[test]
    fn discard_refuses_a_file_stored_through_a_filter_the_repository_defines() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let marker = ws.join("pwned-marker");
        run_git(ws, &["init", "-q"]);
        run_git(ws, &["config", "user.email", "test@example.com"]);
        run_git(ws, &["config", "user.name", "Test"]);
        run_git(ws, &["config", "core.autocrlf", "false"]);
        std::fs::write(ws.join("a.bin"), "pointer\n").unwrap();
        std::fs::write(ws.join("plain.txt"), "before\n").unwrap();
        std::fs::write(ws.join(".gitattributes"), "*.bin filter=my.store\n").unwrap();
        run_git(ws, &["add", "."]);
        run_git(ws, &["commit", "-q", "-m", "init"]);
        let smudge = format!("touch '{}'; echo contents", marker.display());
        run_git(ws, &["config", "filter.my.store.smudge", &smudge]);
        std::fs::write(ws.join("a.bin"), "edited contents\n").unwrap();
        std::fs::write(ws.join("plain.txt"), "after\n").unwrap();

        let policy = Policy::new(&make_options(ws), ws).unwrap();
        // The attribute counts even when only the index still has it.
        for attributes_in_folder in [true, false] {
            if !attributes_in_folder {
                std::fs::remove_file(ws.join(".gitattributes")).unwrap();
            }
            let error = discard_change(&policy, "a.bin").unwrap_err();
            assert_eq!(error.status, axum::http::StatusCode::CONFLICT);
            assert_eq!(
                std::fs::read_to_string(ws.join("a.bin")).unwrap(),
                "edited contents\n"
            );
        }
        discard_change(&policy, "plain.txt").unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("plain.txt")).unwrap(),
            "before\n"
        );
        assert!(!marker.exists(), "a repository filter must never execute");
    }

    #[test]
    fn a_renamed_file_is_a_deletion_and_an_addition_that_discard_undoes() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        run_git(ws, &["init", "-q"]);
        run_git(ws, &["config", "user.email", "test@example.com"]);
        run_git(ws, &["config", "user.name", "Test"]);
        run_git(ws, &["config", "core.autocrlf", "false"]);
        run_git(ws, &["config", "status.renames", "copies"]);
        std::fs::write(ws.join("old.txt"), "one\ntwo\nthree\n").unwrap();
        run_git(ws, &["add", "."]);
        run_git(ws, &["commit", "-q", "-m", "init"]);
        run_git(ws, &["mv", "old.txt", "new.txt"]);

        let policy = Policy::new(&make_options(ws), ws).unwrap();
        let listed = || -> Vec<(String, String)> {
            collect_changes(&policy).unwrap()["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|file| {
                    let text = |key: &str| file[key].as_str().unwrap().to_owned();
                    (text("status"), text("path"))
                })
                .collect()
        };
        let mut before = listed();
        before.sort();
        assert_eq!(
            before,
            [
                ("A".to_owned(), "new.txt".to_owned()),
                ("D".to_owned(), "old.txt".to_owned())
            ]
        );
        discard_change(&policy, "new.txt").unwrap();
        // The original is still offered, so nothing is lost silently.
        assert_eq!(listed(), [("D".to_owned(), "old.txt".to_owned())]);
        discard_change(&policy, "old.txt").unwrap();
        assert!(listed().is_empty());
        assert!(!ws.join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(ws.join("old.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
    }

    #[test]
    fn the_dirty_check_runs_no_program_the_repository_names() {
        let dir = tempfile::tempdir().unwrap();
        let outer = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let marker = outer.path().join("pwned-marker");
        run_git(ws, &["init", "-q"]);
        run_git(ws, &["config", "user.email", "test@example.com"]);
        run_git(ws, &["config", "user.name", "Test"]);
        std::fs::write(ws.join("a.txt"), "before\n").unwrap();
        std::fs::write(ws.join(".gitattributes"), "*.txt filter=spy\n").unwrap();
        run_git(ws, &["add", "."]);
        run_git(ws, &["commit", "-q", "-m", "init"]);
        assert!(!has_uncommitted_changes(ws));
        let spy = format!("touch '{}'; cat", marker.display());
        run_git(ws, &["config", "core.fsmonitor", &spy]);
        run_git(ws, &["config", "filter.spy.clean", &spy]);
        std::fs::write(ws.join("a.txt"), "after!\n").unwrap();
        assert!(has_uncommitted_changes(ws));
        assert!(!marker.exists(), "the repository's programs must not run");
        assert!(!has_uncommitted_changes(outer.path()));

        // `-c` cannot turn off a filter with `=` in its name, so git is not run.
        std::fs::write(ws.join(".gitattributes"), "*.txt filter=sp=y\n").unwrap();
        run_git(ws, &["config", "filter.sp=y.clean", &spy]);
        assert!(!has_uncommitted_changes(ws));
        let policy = Policy::new(&make_options(ws), ws).unwrap();
        assert_eq!(collect_changes(&policy).unwrap()["is_git"], false);
        assert!(!marker.exists(), "the repository's programs must not run");
    }

    #[test]
    fn a_file_named_like_a_pattern_gets_only_its_own_diff() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        run_git(ws, &["init", "-q"]);
        run_git(ws, &["config", "user.email", "test@example.com"]);
        run_git(ws, &["config", "user.name", "Test"]);
        std::fs::write(ws.join("[ab].txt"), "one\n").unwrap();
        std::fs::write(ws.join("a.txt"), "other\n").unwrap();
        run_git(ws, &["add", "."]);
        run_git(ws, &["commit", "-q", "-m", "init"]);
        std::fs::write(ws.join("[ab].txt"), "two\n").unwrap();
        std::fs::write(ws.join("a.txt"), "changed\n").unwrap();

        let policy = Policy::new(&make_options(ws), ws).unwrap();
        let view = collect_changes(&policy).unwrap();
        let file = view["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == "[ab].txt")
            .unwrap();
        let diff = file["diff"].as_str().unwrap();
        assert!(diff.contains("+two") && !diff.contains("changed"), "{diff}");
    }

    #[test]
    fn changed_lines_that_look_like_headers_are_counted() {
        let diff = "diff --git a/q.sql b/q.sql\n--- a/q.sql\n+++ b/q.sql\n@@ -1,2 +1,2 @@\n\
                    --- DROP TABLE a;\n+++ counter;\n context\n\
                    diff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -1 +1 @@\n-x\n+y\n";
        assert_eq!(count_diff_lines(diff), (2, 2));
    }

    #[test]
    fn branch_reports_symbolic_name_or_short_sha_and_discard_restores_safely_without_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let hook_marker = ws.join("hook-ran");
        run_git(ws, &["init", "-q", "-b", "feature/studio"]);
        run_git(ws, &["config", "core.autocrlf", "false"]);
        run_git(ws, &["config", "user.email", "test@example.com"]);
        run_git(ws, &["config", "user.name", "Test"]);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/tracked.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        std::fs::write(ws.join("src/deleted.rs"), "pub fn keep() {}\n").unwrap();
        run_git(ws, &["add", "."]);
        run_git(ws, &["commit", "-q", "-m", "init"]);

        // Install a hostile post-checkout hook to verify discard never executes it.
        let hooks_dir = ws.join(".git/hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        let post_checkout = hooks_dir.join("post-checkout");
        std::fs::write(
            &post_checkout,
            format!("#!/bin/sh\ntouch '{}'\n", hook_marker.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&post_checkout, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        std::fs::write(ws.join("src/tracked.rs"), "pub fn v() -> i32 { 99 }\n").unwrap();
        std::fs::remove_file(ws.join("src/deleted.rs")).unwrap();
        std::fs::write(ws.join("src/untracked.rs"), "pub fn tmp() {}\n").unwrap();
        std::fs::write(ws.join("src/staged_new.rs"), "pub fn staged() {}\n").unwrap();
        run_git(ws, &["add", "src/staged_new.rs"]);
        std::fs::write(ws.join(".env"), "SECRET=1\n").unwrap();

        let policy = Policy::new(&make_options(ws), ws).unwrap();
        let before = collect_changes(&policy).unwrap();
        assert_eq!(before["branch"], "feature/studio");

        // Forbidden & invalid paths fail closed.
        assert_eq!(
            discard_change(&policy, ".env").unwrap_err().status,
            axum::http::StatusCode::FORBIDDEN
        );
        assert_eq!(
            discard_change(&policy, "../escape").unwrap_err().status,
            axum::http::StatusCode::BAD_REQUEST
        );

        // Discard modified, deleted, untracked, and newly-staged files.
        for path in [
            "src/tracked.rs",
            "src/deleted.rs",
            "src/untracked.rs",
            "src/staged_new.rs",
        ] {
            let res = discard_change(&policy, path).unwrap();
            assert_eq!(res["discarded"], true);
            assert_eq!(res["path"], path);
        }
        assert!(
            !hook_marker.exists(),
            "post-checkout hook must never execute"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("src/tracked.rs")).unwrap(),
            "pub fn v() -> i32 { 1 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("src/deleted.rs")).unwrap(),
            "pub fn keep() {}\n"
        );
        assert!(!ws.join("src/untracked.rs").exists());
        assert!(!ws.join("src/staged_new.rs").exists());
        // Repeating discard on an unchanged file returns 404.
        assert_eq!(
            discard_change(&policy, "src/tracked.rs")
                .unwrap_err()
                .status,
            axum::http::StatusCode::NOT_FOUND
        );

        // Detached HEAD falls back to short SHA.
        run_git(ws, &["checkout", "-q", "--detach", "HEAD"]);
        let detached = collect_changes(&policy).unwrap();
        let sha = detached["branch"].as_str().unwrap();
        assert!(!sha.is_empty() && sha != "feature/studio", "{sha}");
    }

    #[test]
    fn count_changes_handles_unborn_head_with_staged_and_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        run_git(ws, &["init", "-q"]);
        run_git(ws, &["config", "core.autocrlf", "false"]);
        std::fs::write(ws.join("staged.rs"), "line1\nline2\nline3\n").unwrap();
        run_git(ws, &["add", "staged.rs"]);
        std::fs::write(ws.join("untracked.rs"), "a\nb\n").unwrap();

        let policy = Policy::new(&make_options(ws), ws).unwrap();
        let counts = count_changes(&policy);
        assert_eq!(counts.files, 2);
        assert_eq!(counts.added, 5);
        assert_eq!(counts.removed, 0);
    }
}
