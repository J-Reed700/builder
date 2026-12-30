//! Workspace git changes over the remote API: `GET /api/changes`.
//!
//! Reuses [`super::files::Policy`] so hidden dotfiles, sensitive paths, and
//! ignored files are never disclosed in diffs, and redacts any secrets before
//! returning unified diffs to the browser.

use super::{
    Shared,
    files::{FileError, Policy, with_policy},
};
use axum::{
    Json, Router,
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::get,
};
use builder_tools::security::redact::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, process::Command, sync::Arc};

const MAX_CHANGED_FILES: usize = 60;
const MAX_TOTAL_DIFF_BYTES: usize = 256 * 1024;
const MAX_UNTRACKED_BYTES: usize = 32 * 1024;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new().route("/api/changes", get(changes))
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
    /// `-c` settings that turn off each filter the repository defines.
    filters_off: Vec<String>,
}

impl<'a> Git<'a> {
    fn new(dir: &'a Path) -> Self {
        let mut git = Self {
            dir,
            filters_off: Vec::new(),
        };
        let mut drivers = std::collections::BTreeSet::new();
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
            for name in listed
                .iter()
                .flat_map(|out| out.stdout.split(|&b| b == 0))
                .filter_map(|name| std::str::from_utf8(name).ok())
            {
                if let Some((driver, _)) = name.rsplit_once('.') {
                    drivers.insert(driver.to_owned());
                }
            }
        }
        for driver in drivers {
            for (key, value) in [
                ("clean", ""),
                ("smudge", ""),
                ("process", ""),
                ("required", "false"),
            ] {
                git.filters_off.push(format!("{driver}.{key}={value}"));
            }
        }
        git
    }

    fn output(&self, args: &[&str]) -> Option<std::process::Output> {
        let mut command = Command::new("git");
        command
            // Paths are names here, never patterns that match other files.
            .args(["--no-optional-locks", "--literal-pathspecs"])
            .args(["-c", "core.fsmonitor=false"])
            // Never fetch a missing object: the remote's config can run
            // programs as well.
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "");
        for setting in &self.filters_off {
            command.arg("-c").arg(setting);
        }
        command.arg("-C").arg(self.dir).args(args).output().ok()
    }
}

/// The files that differ from the last commit, with their status letter, or
/// `None` outside a git repository.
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
    let tracked = git.output(&[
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
    ]);
    let tracked = tracked.map(|out| out.stdout).unwrap_or_default();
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
    counts
}

pub(super) fn collect_changes(policy: &Policy) -> Result<Value, FileError> {
    let git = &Git::new(policy.root());
    let Some(entries) = changed_files(git) else {
        return Ok(json!({
            "is_git": false,
            "files": [],
            "summary": { "files": 0, "added": 0, "removed": 0 },
            "truncated": false
        }));
    };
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
        "files": files,
        "summary": {
            "files": files.len(),
            "added": total_added,
            "removed": total_removed,
        },
        "truncated": truncated
    }))
}

fn parse_porcelain_z(bytes: &[u8], prefix: &str) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let mut parts = bytes.split(|&b| b == 0).peekable();
    while let Some(chunk) = parts.next() {
        if chunk.len() < 4 {
            continue;
        }
        let x = chunk[0] as char;
        let y = chunk[1] as char;
        let path_bytes = &chunk[3..];
        let path = String::from_utf8_lossy(path_bytes).into_owned();
        // Renames/copies emit an extra NUL-terminated original path entry.
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            let _ = parts.next();
        }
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
        } else if x == 'R' || y == 'R' {
            "R"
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
            home: ws.join(".builder-home"),
            config_home: ws.join(".builder-cfg"),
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
    fn porcelain_parser_handles_renames_and_subfolder_prefixes() {
        let raw = b"R  src/after.rs\0src/before.rs\0M  other.rs\0?? src/added.rs\0";
        let entries = parse_porcelain_z(raw, "src/");
        assert_eq!(
            entries,
            vec![("R", "after.rs".to_owned()), ("?", "added.rs".to_owned()),]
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
}
