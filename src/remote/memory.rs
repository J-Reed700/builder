//! `GET`/`POST /api/memories`: the project notes of one folder under the host
//! root, through the same operations as `builder memory`.
//!
//! Remote memory is project scope only. `@user` notes follow the person into
//! every workspace, so a token for one folder must not read, plant or delete
//! them. Every call here names `Scope::Project`; nothing a client sends can
//! select another scope.

use super::{
    RemoteOptions, Shared,
    auth::problem,
    catalog::chat_folder,
    ceiling::{Mutation, admit},
};
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use builder_app::memory::{
    MemoryRuntime,
    ops::{self, Entry, Found, Memories, MemoryError, Scope, StoreMemories},
};
use builder_config::Config;
use builder_store::Store;
use builder_tools::Workspace;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// The longest search query, and how many searches may run at once.
const MAX_QUERY_BYTES: usize = 512;
pub(super) const MAX_SEARCHES: usize = 2;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new().route("/api/memories", get(list).post(change))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    workspace: Option<String>,
    query: Option<String>,
}

/// The wire shape of one note. `stale` marks a search lead whose cited files
/// changed: the note is real and keeps its stored kind, but its text may no
/// longer describe the code.
fn describe(entry: &Entry, stale: bool) -> Value {
    let memory = &entry.memory;
    json!({
        "key": memory.key,
        "kind": ops::kind_name(memory.kind),
        "text": memory.text,
        "pinned": memory.pinned,
        "evidence": entry.evidence_kind().map(ops::evidence_name),
        "confidence": entry.confidence,
        "created_at": memory.created_at,
        "stale": stale,
    })
}

fn status(error: &MemoryError) -> StatusCode {
    match error {
        MemoryError::NotFound { .. } => StatusCode::NOT_FOUND,
        MemoryError::Empty(_) | MemoryError::TooLong { .. } | MemoryError::InvalidKind(_) => {
            StatusCode::BAD_REQUEST
        }
        MemoryError::Conflict(_) | MemoryError::Store(_) => StatusCode::CONFLICT,
    }
}

/// A folder the client named, resolved inside the host root.
fn folder(
    store: &Store,
    options: &RemoteOptions,
    workspace: Option<&str>,
) -> Result<Workspace, Box<Response>> {
    chat_folder(store, options, workspace)
        .and_then(|path| Workspace::read_only(&path))
        .map_err(|error| Box::new(problem(StatusCode::BAD_REQUEST, &format!("{error:#}"))))
}

/// Run `work` against the folder's notes off the async threads. It may block
/// on the runtime, which the search needs.
async fn with_notes<T: Send + 'static>(
    shared: Arc<Shared>,
    workspace: Option<String>,
    work: impl FnOnce(StoreMemories<'_>, &Workspace, &RemoteOptions) -> Result<T, MemoryError>
    + Send
    + 'static,
) -> Result<T, Box<Response>> {
    let worked = tokio::task::spawn_blocking(move || -> Result<T, Box<Response>> {
        let mut store = Store::open(&shared.options.home)
            .map_err(|error| Box::new(problem(StatusCode::CONFLICT, &format!("{error:#}"))))?;
        let workspace = folder(&store, &shared.options, workspace.as_deref())?;
        work(
            StoreMemories::new(&mut store, &workspace),
            &workspace,
            &shared.options,
        )
        .map_err(|error| Box::new(problem(status(&error), &error.to_string())))
    })
    .await;
    worked.unwrap_or_else(|_| {
        Err(Box::new(problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Memory worker failed",
        )))
    })
}

async fn list(State(shared): State<Arc<Shared>>, Query(query): Query<ListQuery>) -> Response {
    let runtime = tokio::runtime::Handle::current();
    let ListQuery { workspace, query } = query;
    if query
        .as_ref()
        .is_some_and(|query| query.len() > MAX_QUERY_BYTES)
    {
        return problem(
            StatusCode::BAD_REQUEST,
            &format!("A search query has at most {MAX_QUERY_BYTES} bytes"),
        );
    }
    // A search may call the embedding endpoint; the request timeout cancels
    // the reply, not the work, so searches are limited to a few at a time.
    let search = match &query {
        Some(query) if !query.trim().is_empty() => {
            match shared.searches.clone().try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    return problem(
                        StatusCode::TOO_MANY_REQUESTS,
                        "Too many memory searches are running; try again shortly",
                    );
                }
            }
        }
        _ => None,
    };
    let listed = with_notes(shared, workspace, move |notes, _workspace, options| {
        // Held until the blocking work ends, even if the request is dropped.
        let _search = search;
        let mut entries = notes.list(Scope::Project)?;
        // Counted over every note, whatever the search shows of them.
        let removable = notes.removable_stale(&entries);
        let Some(query) = query.filter(|query| !query.trim().is_empty()) else {
            // A plain listing marks stale notes with the check a search uses.
            let stale = notes.stale_keys(&entries);
            return Ok((entries, stale, removable));
        };
        let config = Config::load(&options.config_home)?;
        let memory = MemoryRuntime::from_config(&config)?.unwrap_or_else(MemoryRuntime::lexical);
        let found = runtime.block_on(notes.search(&memory, &query))?;
        // A stale lead is still a note the client can pin or forget, so it is listed.
        let ranked: Vec<&str> = found
            .notes
            .iter()
            .map(|note| match note {
                Found::Fresh(memory) => memory.key.as_str(),
                Found::Stale { key, .. } => key.as_str(),
            })
            .collect();
        let stale: Vec<String> = found
            .notes
            .iter()
            .filter_map(|note| match note {
                Found::Stale { key, .. } => Some(key.clone()),
                Found::Fresh(_) => None,
            })
            .collect();
        entries.retain(|entry| ranked.contains(&entry.memory.key.as_str()));
        entries.sort_by_key(|entry| ranked.iter().position(|key| *key == entry.memory.key));
        Ok((entries, stale, removable))
    })
    .await;
    match listed {
        Ok((entries, stale, removable)) => {
            let notes: Vec<Value> = entries
                .iter()
                .map(|entry| describe(entry, stale.contains(&entry.memory.key)))
                .collect();
            Json(json!({ "memories": notes, "removable_stale": removable })).into_response()
        }
        Err(response) => *response,
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Remember {
        key: String,
        kind: Option<String>,
        text: String,
        pinned: Option<bool>,
        workspace: Option<String>,
    },
    Edit {
        key: String,
        text: String,
        kind: Option<String>,
        pinned: Option<bool>,
        workspace: Option<String>,
    },
    Pin {
        key: String,
        workspace: Option<String>,
    },
    Unpin {
        key: String,
        workspace: Option<String>,
    },
    Forget {
        key: String,
        workspace: Option<String>,
    },
    Consolidate {
        workspace: Option<String>,
    },
    /// `confirmed` is how many notes the person agreed to lose.
    RemoveStale {
        confirmed: usize,
        workspace: Option<String>,
    },
}

async fn change(State(shared): State<Arc<Shared>>, Json(change): Json<Change>) -> Response {
    if let Err(refused) = admit(shared.options.approval, Mutation::Memory) {
        return refused.into_response();
    }
    let workspace = match &change {
        Change::Remember { workspace, .. }
        | Change::Edit { workspace, .. }
        | Change::Pin { workspace, .. }
        | Change::Unpin { workspace, .. }
        | Change::Forget { workspace, .. }
        | Change::Consolidate { workspace }
        | Change::RemoveStale { workspace, .. } => workspace.clone(),
    };
    let done = with_notes(shared, workspace, move |mut notes, _workspace, _options| {
        Ok(match change {
            Change::Remember {
                key,
                kind,
                text,
                pinned,
                ..
            } => {
                let parsed_kind = ops::parse_kind(kind.as_deref().unwrap_or("preference"))?;
                let entry =
                    notes.remember_project(&key, parsed_kind, &text, pinned == Some(true))?;
                json!({ "memory": describe(&entry, false) })
            }
            Change::Edit {
                key,
                text,
                kind,
                pinned,
                ..
            } => {
                let parsed_kind = kind.as_deref().map(ops::parse_kind).transpose()?;
                let entry = notes.edit_project(&key, &text, parsed_kind, pinned)?;
                json!({ "memory": describe(&entry, false) })
            }
            Change::Pin { key, .. } => {
                notes.set_pinned(Scope::Project, &key, true)?;
                json!({"key": key, "done": true})
            }
            Change::Unpin { key, .. } => {
                notes.set_pinned(Scope::Project, &key, false)?;
                json!({"key": key, "done": true})
            }
            Change::Forget { key, .. } => {
                notes.forget(Scope::Project, &key)?;
                json!({"key": key, "done": true})
            }
            Change::Consolidate { .. } => json!({"report": notes.consolidate()?}),
            Change::RemoveStale { confirmed, .. } => {
                json!({"report": notes.remove_stale(confirmed)?})
            }
        })
    })
    .await;
    match done {
        Ok(value) => Json(value).into_response(),
        Err(response) => *response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::agent::ApprovalMode;
    use builder_app::memory::ops::Entry;
    use builder_tools::Action;

    /// A folder a client names so its notes can be listed is a view for
    /// display, not a workspace to run tools in: it opens
    /// [`Workspace::read_only`], so nothing runs through it that writes.
    #[tokio::test]
    async fn a_folder_opened_for_memories_is_a_read_only_view() {
        let dir = tempfile::tempdir().unwrap();
        let options = RemoteOptions {
            home: dir.path().into(),
            config_home: dir.path().into(),
            workspace: dir.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Trust,
            max_rounds: None,
            origin: "http://127.0.0.1:1".into(),
        };
        let store = Store::open(dir.path()).unwrap();
        let workspace = folder(&store, &options, None).ok().unwrap();
        let refused = workspace
            .execute(&Action::WriteFile {
                path: "note.txt".into(),
                content: "x".into(),
            })
            .await
            .unwrap_err();
        assert!(format!("{refused:#}").contains("read-only"), "{refused:#}");
        assert!(!dir.path().join("note.txt").exists());
    }

    #[test]
    fn a_stale_lead_keeps_its_stored_kind_and_is_marked() {
        let memory = serde_json::from_value(json!({
            "key": "k", "revision": 1, "kind": "preference", "text": "t", "evidence": [],
            "origin_session": "s", "origin_seq": 1, "created_at": "2026-01-01T00:00:00+00:00"
        }))
        .unwrap();
        let entry = Entry {
            scope: Scope::Project,
            memory,
            confidence: 0.5,
        };
        let fresh = describe(&entry, false);
        let stale = describe(&entry, true);
        assert_eq!(fresh["stale"], false);
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["kind"], "preference");
    }
}
