//! HTTP routes for workspace file browsing, search, and reading.

use super::policy::{EntryKind, FileError, Policy, show};
use crate::remote::{Shared, catalog::resolve_chat_folder, error::ApiError};
use axum::{
    Json, Router,
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// What `GET /api/file` returns of a larger file by default.
const READ_LIMIT: usize = 64 * 1024;
/// What `GET /api/file?full=true` returns when the user expands a large file.
const FULL_READ_LIMIT: usize = 512 * 1024;
const LIST_LIMIT: usize = 2000;
const SEARCH_DEFAULT_LIMIT: usize = 25;
const SEARCH_MAX_LIMIT: usize = 100;

pub(crate) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/files", get(list))
        .route("/api/files/search", get(search))
        .route("/api/file", get(read))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilesQuery {
    workspace: Option<String>,
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileQuery {
    workspace: Option<String>,
    path: String,
    full: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchQuery {
    workspace: Option<String>,
    #[serde(default)]
    q: String,
    limit: Option<usize>,
}

/// Resolve `workspace` briefly via the SQLite pool, release the pooled reader
/// immediately, and run filesystem/git `work` on the blocking pool so heavy
/// scans never hold a SQLite reader slot.
pub(crate) async fn with_policy<T: Send + 'static>(
    shared: Arc<Shared>,
    workspace: Option<String>,
    work: impl FnOnce(&Policy) -> Result<T, FileError> + Send + 'static,
) -> Result<T, ApiError> {
    let folder = shared
        .with_store(move |shared, store| {
            Ok(resolve_chat_folder(
                store,
                &shared.options,
                workspace.as_deref(),
            )?)
        })
        .await?;
    tokio::task::spawn_blocking(move || Ok(work(&Policy::new(&shared.options, &folder)?)?))
        .await
        .unwrap_or_else(|_| Err(ApiError::internal("Workspace worker failed")))
}

async fn list(State(shared): State<Arc<Shared>>, Query(query): Query<FilesQuery>) -> Response {
    let path = query.path;
    let listed = with_policy(shared, query.workspace, move |policy| {
        let (directory, inside) = policy.resolve(&path)?;
        if !directory.is_dir() {
            return Err(FileError::Invalid(format!(
                "'{}' is not a folder",
                show(&inside)
            )));
        }
        let mut entries = Vec::new();
        let mut truncated = false;
        for entry in std::fs::read_dir(&directory)? {
            let Ok(name) = entry?.file_name().into_string() else {
                continue;
            };
            let Some((kind, size)) = policy.entry(&directory, &name) else {
                continue;
            };
            if entries.len() == LIST_LIMIT {
                truncated = true;
                break;
            }
            entries.push((kind, name, size));
        }
        entries
            .sort_by_cached_key(|(kind, name, _)| (*kind == EntryKind::File, name.to_lowercase()));
        let entries: Vec<_> = entries
            .into_iter()
            .map(|(kind, name, size)| {
                json!({
                    "name": name,
                    "kind": if kind == EntryKind::Dir { "dir" } else { "file" },
                    "size": size,
                })
            })
            .collect();
        Ok(json!({"path": show(&inside), "entries": entries, "truncated": truncated}))
    })
    .await;
    match listed {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn search(State(shared): State<Arc<Shared>>, Query(query): Query<SearchQuery>) -> Response {
    let q = query.q;
    let limit = query
        .limit
        .unwrap_or(SEARCH_DEFAULT_LIMIT)
        .clamp(1, SEARCH_MAX_LIMIT);
    let q_clone = q.clone();
    let found = with_policy(shared, query.workspace, move |policy| {
        let (files, truncated) = policy.search(&q_clone, limit);
        let entries: Vec<_> = files
            .into_iter()
            .map(|(path, size)| json!({ "path": path, "size": size }))
            .collect();
        Ok(json!({ "query": q_clone, "files": entries, "truncated": truncated }))
    })
    .await;
    match found {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn read(State(shared): State<Arc<Shared>>, Query(query): Query<FileQuery>) -> Response {
    let path = query.path;
    let limit = if query.full == Some(true) {
        FULL_READ_LIMIT
    } else {
        READ_LIMIT
    };
    let read = with_policy(shared, query.workspace, move |policy| {
        policy.read(&path, limit)
    })
    .await;
    match read {
        Ok(read) => Json(json!({
            "path": read.path,
            "content": read.text,
            "size": read.size,
            "truncated": read.truncated,
        }))
        .into_response(),
        Err(error) => error.into_response(),
    }
}
