//! Multi-agent worktree swimlanes API: `GET /api/worktrees` and `GET /api/worktrees/{id}/diff`.
//!
//! Combines live [`SubagentManager`] snapshots, persisted `subagent_sessions`,
//! and active checkouts under `<workspace>/.builder/worktrees/*`. Every diff
//! runs hardened `git` (`core.fsmonitor=false`, disabled repository filters,
//! `--no-ext-diff`) and passes through [`Policy`] + [`redact_secrets`].

use super::{
    RemoteOptions, Shared,
    auth::problem,
    catalog::{lies_within, scoped_session},
    error::ApiError,
    files::{FileError, Policy},
};
use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use builder_app::agent::SubagentSnapshot;
use builder_core::domain::{
    session::{ChatListRepository, SessionRepository},
    subagent::{SubagentIsolation, SubagentRepository, SubagentStatus},
};
use builder_store::Store;
use builder_tools::security::redact::redact_secrets;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

const WORKTREES_REL_DIR: &str = ".builder/worktrees";
const MAX_CHANGED_FILES: usize = 60;
const MAX_TOTAL_DIFF_BYTES: usize = 256 * 1024;
const MAX_UNTRACKED_BYTES: usize = 32 * 1024;
const MAX_DIFF_PREVIEW_BYTES: usize = 2048;
const MAX_RECENT_CHATS: usize = 12;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/worktrees", get(list_worktrees))
        .route("/api/worktrees/{id}/diff", get(worktree_diff))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorktreesQuery {
    session: Option<String>,
}

fn lane_status(status: SubagentStatus) -> &'static str {
    match status {
        SubagentStatus::WaitingForSlot => "waiting_for_slot",
        SubagentStatus::Running => "running",
        SubagentStatus::WaitingApproval => "review",
        SubagentStatus::Completed => "ready",
        SubagentStatus::Failed => "failed",
        SubagentStatus::Stopped => "stopped",
    }
}

fn short_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "worktree".to_owned();
    }
    let clipped: String = trimmed.chars().take(36).collect();
    if trimmed.chars().count() > 36 {
        format!("{clipped}…")
    } else {
        clipped
    }
}

fn validate_worktree_id(id: &str) -> Result<&str, ApiError> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.starts_with('.')
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(ApiError::bad_request("Invalid worktree identifier"));
    }
    Ok(trimmed)
}

fn resolve_worktree_dir(workspace: &Path, id: &str) -> Result<Option<PathBuf>, ApiError> {
    let id = validate_worktree_id(id)?;
    let root = dunce::canonicalize(workspace).map_err(ApiError::from)?;
    let base = root.join(WORKTREES_REL_DIR);
    if !base.is_dir() {
        return Ok(None);
    }
    let Ok(canonical_base) = dunce::canonicalize(&base) else {
        return Ok(None);
    };
    let candidate = canonical_base.join(id);
    if !candidate.exists() {
        return Ok(None);
    }
    let canonical = dunce::canonicalize(&candidate).map_err(ApiError::from)?;
    if !canonical.starts_with(&canonical_base) || !canonical.is_dir() {
        return Err(ApiError::forbidden("Worktree resolves outside workspace"));
    }
    Ok(Some(canonical))
}

fn active_worktree_dirs(workspace: &Path) -> Vec<(String, PathBuf)> {
    let Ok(root) = dunce::canonicalize(workspace) else {
        return Vec::new();
    };
    let base = root.join(WORKTREES_REL_DIR);
    let Ok(canonical_base) = dunce::canonicalize(&base) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&canonical_base) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || name.ends_with(".lock") {
            continue;
        }
        if validate_worktree_id(&name).is_err() {
            continue;
        }
        let Ok(canonical) = dunce::canonicalize(entry.path()) else {
            continue;
        };
        if canonical.starts_with(&canonical_base) && canonical.is_dir() {
            dirs.push((name, canonical));
        }
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    dirs
}

struct WorktreeDiffStats {
    files_changed: usize,
    added: usize,
    removed: usize,
    diff_preview: String,
    payload: Value,
}

fn collect_worktree_diff(
    options: &RemoteOptions,
    dir: &Path,
) -> Result<WorktreeDiffStats, FileError> {
    let policy = Policy::new(options, dir)?;
    let payload = collect_git_changes(&policy)?;
    let files_changed = payload["summary"]["files"].as_u64().unwrap_or(0) as usize;
    let added = payload["summary"]["added"].as_u64().unwrap_or(0) as usize;
    let removed = payload["summary"]["removed"].as_u64().unwrap_or(0) as usize;
    let mut preview = String::new();
    if let Some(files) = payload["files"].as_array() {
        for file in files {
            let diff = file["diff"].as_str().unwrap_or("");
            if diff.is_empty() {
                continue;
            }
            if !preview.is_empty() {
                preview.push('\n');
            }
            let remaining = MAX_DIFF_PREVIEW_BYTES.saturating_sub(preview.len());
            if remaining == 0 {
                break;
            }
            if diff.len() <= remaining {
                preview.push_str(diff);
            } else {
                let cut = diff.floor_char_boundary(remaining);
                preview.push_str(&diff[..cut]);
                break;
            }
        }
    }
    Ok(WorktreeDiffStats {
        files_changed,
        added,
        removed,
        diff_preview: preview,
        payload,
    })
}

async fn list_worktrees(
    State(shared): State<Arc<Shared>>,
    Query(query): Query<WorktreesQuery>,
) -> Response {
    let shared_for_task = Arc::clone(&shared);
    let session_filter = query.session;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let store = Store::open(&shared_for_task.options.home)?;
        if let Some(ref sid) = session_filter {
            scoped_session(&store, &shared_for_task.options, sid)?;
        }

        let live_snapshots: Vec<SubagentSnapshot> = match session_filter.as_deref() {
            Some(sid) => shared_for_task.subagents.snapshots_for_parent(sid),
            None => shared_for_task.subagents.snapshots(),
        };
        let mut by_session: HashMap<String, SubagentSnapshot> = HashMap::new();
        for snap in live_snapshots {
            if session_filter.is_none() {
                let in_scope = store.session(&snap.parent_id).is_ok_and(|parent| {
                    lies_within(&parent.workspace, &shared_for_task.options.workspace)
                });
                if !in_scope {
                    continue;
                }
            }
            by_session.insert(snap.session_id.clone(), snap);
        }

        let mut persisted = Vec::new();
        if let Some(ref sid) = session_filter {
            persisted.extend(store.list_subagents(sid)?);
        } else {
            let chats =
                store.chat_sessions_within(&shared_for_task.options.workspace, 0, false, "")?;
            for chat in chats.into_iter().take(MAX_RECENT_CHATS) {
                if !lies_within(&chat.session.workspace, &shared_for_task.options.workspace) {
                    continue;
                }
                persisted.extend(store.list_subagents(&chat.session.id)?);
            }
        }

        let dirs = active_worktree_dirs(&shared_for_task.options.workspace);
        let mut dir_stats: BTreeMap<String, WorktreeDiffStats> = BTreeMap::new();
        for (wt_id, wt_path) in &dirs {
            if let Ok(stats) = collect_worktree_diff(&shared_for_task.options, wt_path) {
                dir_stats.insert(wt_id.clone(), stats);
            }
        }

        struct LaneSpec<'a> {
            id: String,
            call_id: Option<String>,
            label: String,
            session_id: Option<String>,
            parent_id: Option<String>,
            isolation: &'a str,
            status: &'a str,
            model: &'a str,
            activity: &'a str,
            summary: Option<&'a str>,
            actions: usize,
            total_tokens: u64,
            elapsed_ms: u64,
            wait_elapsed_ms: u64,
            slot_in_use: Option<usize>,
            slot_limit: Option<usize>,
            queue_position: Option<usize>,
        }

        let mut lanes: Vec<Value> = Vec::new();
        let mut seen_sessions: BTreeSet<String> = BTreeSet::new();
        let mut matched_dirs: BTreeSet<String> = BTreeSet::new();

        let push_lane =
            |lanes: &mut Vec<Value>, matched_dirs: &mut BTreeSet<String>, spec: LaneSpec<'_>| {
                let stats = dir_stats.get(&spec.id);
                if stats.is_some() {
                    matched_dirs.insert(spec.id.clone());
                }
                lanes.push(json!({
                    "id": spec.id,
                    "call_id": spec.call_id,
                    "label": spec.label,
                    "session_id": spec.session_id,
                    "parent_id": spec.parent_id,
                    "isolation": spec.isolation,
                    "status": spec.status,
                    "model": spec.model,
                    "activity": redact_secrets(spec.activity),
                    "summary": spec.summary.map(redact_secrets),
                    "files_changed": stats.map_or(0, |s| s.files_changed),
                    "added": stats.map_or(0, |s| s.added),
                    "removed": stats.map_or(0, |s| s.removed),
                    "total_tokens": spec.total_tokens,
                    "actions": spec.actions,
                    "elapsed_ms": spec.elapsed_ms,
                    "wait_elapsed_ms": spec.wait_elapsed_ms,
                    "slot_in_use": spec.slot_in_use,
                    "slot_limit": spec.slot_limit,
                    "queue_position": spec.queue_position,
                    "diff_preview": stats.map_or("", |s| s.diff_preview.as_str()),
                }));
            };

        for rec in persisted {
            let live = by_session.remove(&rec.session_id);
            seen_sessions.insert(rec.session_id.clone());
            match live {
                Some(snap) => push_lane(
                    &mut lanes,
                    &mut matched_dirs,
                    LaneSpec {
                        id: rec.session_id.clone(),
                        call_id: Some(snap.call_id),
                        label: short_label(&snap.description),
                        session_id: Some(rec.session_id),
                        parent_id: Some(rec.parent_id),
                        isolation: snap.isolation.as_str(),
                        status: lane_status(snap.status),
                        model: &snap.model,
                        activity: &snap.activity,
                        summary: snap.summary.as_deref(),
                        actions: snap.actions,
                        total_tokens: snap.total_tokens,
                        elapsed_ms: snap.elapsed_ms,
                        wait_elapsed_ms: snap.wait_elapsed_ms,
                        slot_in_use: snap.slot_in_use,
                        slot_limit: snap.slot_limit,
                        queue_position: snap.queue_position,
                    },
                ),
                None => {
                    let activity = rec.status.as_str().replace('_', " ");
                    push_lane(
                        &mut lanes,
                        &mut matched_dirs,
                        LaneSpec {
                            id: rec.session_id.clone(),
                            call_id: Some(rec.call_id),
                            label: short_label(&rec.description),
                            session_id: Some(rec.session_id),
                            parent_id: Some(rec.parent_id),
                            isolation: rec.isolation.as_str(),
                            status: lane_status(rec.status),
                            model: &rec.model,
                            activity: &activity,
                            summary: rec.summary.as_deref(),
                            actions: rec.actions,
                            total_tokens: rec.total_tokens,
                            elapsed_ms: rec.elapsed_ms,
                            wait_elapsed_ms: 0,
                            slot_in_use: None,
                            slot_limit: None,
                            queue_position: None,
                        },
                    );
                }
            }
        }

        for (_, snap) in by_session {
            if !seen_sessions.insert(snap.session_id.clone()) {
                continue;
            }
            push_lane(
                &mut lanes,
                &mut matched_dirs,
                LaneSpec {
                    id: snap.session_id.clone(),
                    call_id: Some(snap.call_id),
                    label: short_label(&snap.description),
                    session_id: Some(snap.session_id),
                    parent_id: Some(snap.parent_id),
                    isolation: snap.isolation.as_str(),
                    status: lane_status(snap.status),
                    model: &snap.model,
                    activity: &snap.activity,
                    summary: snap.summary.as_deref(),
                    actions: snap.actions,
                    total_tokens: snap.total_tokens,
                    elapsed_ms: snap.elapsed_ms,
                    wait_elapsed_ms: snap.wait_elapsed_ms,
                    slot_in_use: snap.slot_in_use,
                    slot_limit: snap.slot_limit,
                    queue_position: snap.queue_position,
                },
            );
        }

        // Also expose active on-disk isolated worktree checkouts under `.builder/worktrees/*`
        // (e.g., review worktrees or standalone worktree checkouts).
        for (wt_id, stats) in &dir_stats {
            if matched_dirs.contains(wt_id) {
                continue;
            }
            let status = if stats.files_changed > 0 {
                "review"
            } else {
                "running"
            };
            lanes.push(json!({
                "id": wt_id,
                "call_id": Value::Null,
                "label": format!("wt/{}", wt_id.chars().take(12).collect::<String>()),
                "session_id": Value::Null,
                "parent_id": Value::Null,
                "isolation": SubagentIsolation::Worktree.as_str(),
                "status": status,
                "model": "",
                "activity": if stats.files_changed > 0 {
                    format!("{} files modified", stats.files_changed)
                } else {
                    "active checkout".to_owned()
                },
                "summary": Value::Null,
                "files_changed": stats.files_changed,
                "added": stats.added,
                "removed": stats.removed,
                "total_tokens": 0,
                "actions": 0,
                "elapsed_ms": 0,
                "wait_elapsed_ms": 0,
                "slot_in_use": Value::Null,
                "slot_limit": Value::Null,
                "queue_position": Value::Null,
                "diff_preview": stats.diff_preview,
            }));
        }

        let slot_summary = shared_for_task.subagents.slot_summary();
        Ok(json!({
            "worktrees": lanes,
            "slot_summary": slot_summary,
        }))
    })
    .await;

    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Worktree worker failed"),
    }
}

async fn worktree_diff(
    State(shared): State<Arc<Shared>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let shared_for_task = Arc::clone(&shared);
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let dir = resolve_worktree_dir(&shared_for_task.options.workspace, &id)?;
        if let Some(wt_path) = dir {
            let stats = collect_worktree_diff(&shared_for_task.options, &wt_path)?;
            let mut body = stats.payload;
            body["id"] = json!(id);
            body["available"] = json!(true);
            return Ok(body);
        }

        let store = Store::open(&shared_for_task.options.home)?;
        if let Some(rec) = store.subagent(&id)? {
            scoped_session(&store, &shared_for_task.options, &rec.parent_id)?;
            return Ok(json!({
                "id": id,
                "available": false,
                "is_git": true,
                "files": [],
                "summary": { "files": 0, "added": 0, "removed": 0 },
                "truncated": false
            }));
        }

        if let Some(snap) = shared_for_task
            .subagents
            .snapshots()
            .into_iter()
            .find(|s| s.session_id == id || s.call_id == id)
        {
            scoped_session(&store, &shared_for_task.options, &snap.parent_id)?;
            return Ok(json!({
                "id": id,
                "available": false,
                "is_git": true,
                "files": [],
                "summary": { "files": 0, "added": 0, "removed": 0 },
                "truncated": false
            }));
        }

        Err(ApiError::not_found("Worktree not found"))
    })
    .await;

    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Worktree worker failed"),
    }
}

/// Hardened git wrapper matching `changes.rs`: never executes repository hooks,
/// fsmonitor, external diff drivers, or smudge/clean filters.
struct Git<'a> {
    dir: &'a Path,
    filters_off: Vec<String>,
}

impl<'a> Git<'a> {
    fn new(dir: &'a Path) -> Self {
        let mut git = Self {
            dir,
            filters_off: Vec::new(),
        };
        let mut drivers = BTreeSet::new();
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
            .args(["--no-optional-locks", "--literal-pathspecs"])
            .args(["-c", "core.fsmonitor=false"])
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "");
        for setting in &self.filters_off {
            command.arg("-c").arg(setting);
        }
        command.arg("-C").arg(self.dir).args(args).output().ok()
    }
}

fn collect_git_changes(policy: &Policy) -> Result<Value, FileError> {
    let git = &Git::new(policy.root());
    let inside = git
        .output(&["rev-parse", "--is-inside-work-tree"])
        .is_some_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true"
        });
    if !inside {
        return Ok(json!({
            "is_git": false,
            "files": [],
            "summary": { "files": 0, "added": 0, "removed": 0 },
            "truncated": false
        }));
    }

    let prefix = git
        .output(&["rev-parse", "--show-prefix"])
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default();

    let has_head = git
        .output(&["rev-parse", "--verify", "HEAD"])
        .is_some_and(|out| out.status.success());

    let Some(status_out) = git.output(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--",
        ".",
    ]) else {
        return Ok(json!({
            "is_git": true,
            "files": [],
            "summary": { "files": 0, "added": 0, "removed": 0 },
            "truncated": false
        }));
    };
    if !status_out.status.success() {
        return Ok(json!({
            "is_git": true,
            "files": [],
            "summary": { "files": 0, "added": 0, "removed": 0 },
            "truncated": false
        }));
    }

    let entries = parse_porcelain_z(&status_out.stdout, &prefix);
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
        let path = String::from_utf8_lossy(&chunk[3..]).into_owned();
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
    use super::lane_status;
    use builder_core::domain::subagent::SubagentStatus;

    #[test]
    fn lane_status_maps_all_subagent_states() {
        assert_eq!(
            lane_status(SubagentStatus::WaitingForSlot),
            "waiting_for_slot"
        );
        assert_eq!(lane_status(SubagentStatus::Running), "running");
        assert_eq!(lane_status(SubagentStatus::WaitingApproval), "review");
        assert_eq!(lane_status(SubagentStatus::Completed), "ready");
        assert_eq!(lane_status(SubagentStatus::Failed), "failed");
        assert_eq!(lane_status(SubagentStatus::Stopped), "stopped");
    }
}
