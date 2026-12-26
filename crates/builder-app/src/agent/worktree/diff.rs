//! Change detection and unified diff formatting for an [`IsolatedWorktree`].

use super::{
    ChangedFile, FileChangeKind, IsolatedWorktree, WorktreeError,
    git::{git_command, run_git_checked},
    safety::is_internal_builder_artifact,
};
use anyhow::Result;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

impl IsolatedWorktree {
    /// Capture all files added, modified, or deleted inside this worktree
    /// relative to its baseline commit (including staged, unstaged, committed,
    /// and untracked files, while excluding internal `.builder/` runtime artifacts).
    pub fn changed_files(&self) -> Result<Vec<ChangedFile>> {
        let mut by_path: BTreeMap<String, FileChangeKind> = BTreeMap::new();

        // 1. Tracked changes relative to baseline commit (covers committed,
        //    staged, and unstaged edits/additions/deletions).
        let diff_out = run_git_checked(
            &self.worktree_path,
            &[
                "diff",
                "--no-renames",
                "--name-status",
                "-z",
                &self.base_commit,
            ],
            "git diff --no-renames --name-status -z",
        )?;
        let mut parts = diff_out.split(|&b| b == 0).filter(|part| !part.is_empty());
        while let Some(status_bytes) = parts.next() {
            let Some(path_bytes) = parts.next() else {
                break;
            };
            let status = String::from_utf8_lossy(status_bytes);
            let path = String::from_utf8_lossy(path_bytes).into_owned();
            if is_internal_builder_artifact(&path) {
                continue;
            }
            let kind = match status.chars().next() {
                Some('A') => FileChangeKind::Added,
                Some('D') => FileChangeKind::Deleted,
                _ => FileChangeKind::Modified,
            };
            by_path.insert(path, kind);
        }

        // 2. Untracked files via `git status --porcelain=v1 -z --untracked-files=all`.
        for path in self.untracked_files()? {
            by_path.entry(path).or_insert(FileChangeKind::Added);
        }

        Ok(by_path
            .into_iter()
            .map(|(path, kind)| ChangedFile { path, kind })
            .collect())
    }

    /// Capture a unified diff covering all tracked changes relative to the
    /// baseline commit plus synthetic unified diffs for all untracked files.
    pub fn diff(&self) -> Result<String> {
        let changes = self.changed_files()?;
        if changes.is_empty() {
            return Ok(String::new());
        }

        let untracked: BTreeSet<String> = self.untracked_files()?.into_iter().collect();
        let tracked_paths: Vec<&str> = changes
            .iter()
            .filter(|file| !untracked.contains(&file.path))
            .map(|file| file.path.as_str())
            .collect();

        let mut combined = String::new();
        if !tracked_paths.is_empty() {
            let mut cmd = git_command(&self.worktree_path);
            cmd.args(["diff", "--no-renames", &self.base_commit, "--"]);
            for path in &tracked_paths {
                cmd.arg(path);
            }
            let output = cmd.output().map_err(WorktreeError::Io)?;
            if !output.status.success() {
                return Err(WorktreeError::GitCommandFailed {
                    command: "git diff --no-renames".into(),
                    status: output.status.code(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                }
                .into());
            }
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
        }

        for path in &untracked {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            let full = self.worktree_path.join(path);
            if full.is_file() {
                let bytes = fs::read(&full).map_err(WorktreeError::Io)?;
                let mode = git_file_mode(&fs::metadata(&full).map_err(WorktreeError::Io)?);
                combined.push_str(&format_untracked_file_diff(path, mode, &bytes));
            }
        }

        Ok(combined)
    }

    fn untracked_files(&self) -> Result<Vec<String>> {
        let status_out = run_git_checked(
            &self.worktree_path,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
            "git status --porcelain=v1 -z --untracked-files=all",
        )?;
        let mut files = Vec::new();
        let mut iter = status_out
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty());
        while let Some(entry) = iter.next() {
            if entry.len() < 4 {
                continue;
            }
            let code = &entry[..2];
            // Renames/copies in porcelain v1 -z emit an extra NUL-terminated path.
            if matches!(code[0], b'R' | b'C') || matches!(code[1], b'R' | b'C') {
                let _ = iter.next();
            }
            if code == b"??" {
                let path = String::from_utf8_lossy(&entry[3..]).into_owned();
                if !is_internal_builder_artifact(&path) {
                    files.push(path);
                }
            }
        }
        files.sort();
        files.dedup();
        Ok(files)
    }
}

/// The git mode of a regular file: executable or not.
#[cfg(unix)]
fn git_file_mode(meta: &fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 != 0 {
        "100755"
    } else {
        "100644"
    }
}

#[cfg(not(unix))]
fn git_file_mode(_: &fs::Metadata) -> &'static str {
    "100644"
}

fn format_untracked_file_diff(path: &str, mode: &str, bytes: &[u8]) -> String {
    let mut out = format!(
        "diff --git a/{path} b/{path}\nnew file mode {mode}\n--- /dev/null\n+++ b/{path}\n"
    );
    if bytes.is_empty() {
        return out;
    }
    if bytes.contains(&0) {
        out.push_str(&format!("Binary files /dev/null and b/{path} differ\n"));
        return out;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        out.push_str(&format!("Binary files /dev/null and b/{path} differ\n"));
        return out;
    };
    let lines: Vec<&str> = text.lines().collect();
    out.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
    for line in &lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    if !text.ends_with('\n') {
        out.push_str("\\ No newline at end of file\n");
    }
    out
}
