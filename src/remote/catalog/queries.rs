use super::scoping::{folder_name, lies_within, scoped_session};
use crate::remote::{
    Shared,
    auth::failure,
    error::ApiError,
    session::{self, Admitted},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
};
use builder_config::{Config, ProfileOverrides};
use builder_core::domain::{
    execution::{ExecutionRepository, ToolOutcome as DurableToolOutcome},
    protocol::Role,
    session::{ChatListRepository, JournalRepository, TurnRepository},
};
use builder_provider::Endpoint;
use builder_remote_protocol::{
    EnrichedHistoryEntry, HistoryPageResponse, SessionDetailDto, SessionRefDto, SessionSummaryDto,
    SessionsResponse, ToolOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionQuery {
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    search: String,
}

pub(super) async fn sessions(
    State(shared): State<Arc<Shared>>,
    Query(query): Query<SessionQuery>,
) -> Response {
    json_store(shared, move |shared, store| {
        let options = &shared.options;
        let sessions = store.chat_sessions_within(
            &options.workspace,
            query.offset,
            query.archived,
            &query.search,
        )?;
        let next_offset = (sessions.len() == 50).then_some(query.offset.saturating_add(50));
        let sessions: Vec<SessionSummaryDto> = sessions
            .into_iter()
            .filter(|chat| lies_within(&chat.session.workspace, &options.workspace))
            .map(|chat| {
                let folder = folder_name(options, &chat.session.workspace);
                SessionSummaryDto {
                    id: chat.session.id,
                    title: chat.session.title,
                    profile: chat.session.profile,
                    folder,
                    updated_at: chat.session.updated_at,
                    archived: chat.archived,
                }
            })
            .collect();
        Ok(SessionsResponse {
            sessions,
            next_offset,
        })
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryQuery {
    before: Option<i64>,
    #[serde(default)]
    include_archived: bool,
}

/// Classify a `role = "tool"` message outcome from durable store facts first,
/// falling back to canonical output prefixes for legacy history rows.
pub(crate) fn classify_tool_outcome(
    durable: Option<DurableToolOutcome>,
    content: &str,
) -> ToolOutcome {
    match durable {
        Some(DurableToolOutcome::Succeeded | DurableToolOutcome::Changed) => {
            return ToolOutcome::Ok;
        }
        Some(DurableToolOutcome::Denied) => return ToolOutcome::Denied,
        Some(DurableToolOutcome::Failed) => return ToolOutcome::Failed,
        Some(DurableToolOutcome::Uncertain) => return ToolOutcome::Uncertain,
        Some(DurableToolOutcome::Unknown) | None => {}
    }
    let trimmed = content.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("denied:") {
        return ToolOutcome::Denied;
    }
    if lower.starts_with("error: execution uncertain") || lower.starts_with("uncertain:") {
        return ToolOutcome::Uncertain;
    }
    if lower.starts_with("not run:")
        || lower.starts_with("error:")
        || lower.starts_with("blocked")
        || lower.starts_with("failed")
        || lower.starts_with("cancelled:")
        || lower
            .strip_prefix("exit ")
            .and_then(|rest| rest.chars().next())
            .is_some_and(|ch| ('1'..='9').contains(&ch))
    {
        return ToolOutcome::Failed;
    }
    ToolOutcome::Ok
}

pub(super) async fn history(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    json_store(shared, move |shared, store| {
        scoped_session(store, &shared.options, &id)?;
        let page = store.history_page(
            &id,
            query.before.unwrap_or(i64::MAX),
            query.include_archived,
        )?;
        let outcomes = store.tool_outcomes(&id).unwrap_or_default();
        let entries = page
            .entries
            .into_iter()
            .map(|entry| {
                let is_from_user = entry.message.is_from_user();
                let tool_outcome = if entry.message.role == Role::Tool {
                    let durable = entry
                        .message
                        .tool_call_id
                        .as_deref()
                        .and_then(|cid| outcomes.get(cid).copied());
                    Some(classify_tool_outcome(
                        durable,
                        entry.message.content.as_deref().unwrap_or(""),
                    ))
                } else {
                    None
                };
                let call_summaries = if entry.message.role == Role::Assistant {
                    entry
                        .message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            builder_tools::Action::from_call(call)
                                .map(|action| action.description())
                                .unwrap_or_else(|_| call.function.name.clone())
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let message = serde_json::to_value(&entry.message)?;
                Ok(EnrichedHistoryEntry {
                    seq: entry.seq,
                    active: entry.active,
                    message,
                    image_markers: entry.image_markers,
                    is_from_user,
                    tool_outcome,
                    call_summaries,
                })
            })
            .collect::<Result<Vec<_>, ApiError>>()?;
        Ok(HistoryPageResponse {
            entries,
            next_before: page.next_before,
        })
    })
    .await
}

async fn json_store<T: Serialize + Send + 'static>(
    shared: Arc<Shared>,
    f: impl FnOnce(&Shared, &builder_store::Store) -> Result<T, ApiError> + Send + 'static,
) -> Response {
    match shared.with_store(f).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn chat_info(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
) -> Response {
    json_store(shared, move |shared, store| {
        let options = &shared.options;
        let session = scoped_session(store, options, &id)?;
        let draft = store.composer_draft(&id)?;
        let draft_too_large = draft.as_ref().is_some_and(|value| value.len() > 65536);
        let folder = folder_name(options, &session.workspace);
        let config = Config::load(&options.config_home)?;
        let view = session::view(options, &config, store, &session)?;
        let session_ref = SessionRefDto {
            id: session.id.clone(),
            title: session.title.clone(),
            profile: session.profile.clone(),
            folder: folder.clone(),
            updated_at: session.updated_at.clone(),
        };
        Ok(SessionDetailDto {
            id: view["id"].as_str().unwrap_or(&session.id).to_owned(),
            title: view["title"].as_str().unwrap_or(&session.title).to_owned(),
            profile: view["profile"]
                .as_str()
                .unwrap_or(&session.profile)
                .to_owned(),
            model: view["model"].as_str().map(str::to_owned),
            overrides: view["overrides"].clone(),
            override_warnings: serde_json::from_value(view["override_warnings"].clone())
                .unwrap_or_default(),
            archived: view["archived"].as_bool().unwrap_or(false),
            tip: view["tip"].as_i64().unwrap_or(0),
            approval_locked: view["approval_locked"].as_bool().unwrap_or(false),
            plan_mode: view["plan_mode"].as_bool().unwrap_or(false),
            todos: (!view["todos"].is_null()).then(|| view["todos"].clone()),
            context: (!view["context"].is_null()).then(|| view["context"].clone()),
            profile_error: view["profile_error"].as_str().map(str::to_owned),
            session: session_ref,
            folder,
            pending: store.chat_pending(&id)?,
            draft: if draft_too_large { None } else { draft },
            draft_too_large,
        })
    })
    .await
}

/// The chat's role routing: what each role resolves to and the targets a
/// client may offer ([`session::routing_view`]).
pub(super) async fn routing(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    json_store(shared, move |shared, store| {
        let options = &shared.options;
        let session = scoped_session(store, options, &id)?;
        let admitted = Admitted::open(options, Some((store, &id)), &session.workspace, |_| {
            Some(options.chat_profile(&session).to_owned())
        })?;
        session::routing_view(
            options,
            &admitted.config,
            &admitted.chat.stack,
            &admitted.chat.overrides,
        )
    })
    .await
}

pub(super) async fn profiles(State(shared): State<Arc<Shared>>) -> Response {
    json_store(shared, move |shared, _store| {
        let options = &shared.options;
        let config = Config::load(&options.config_home)?;
        // One read of the workspace's gated files for the whole listing.
        let gate = builder_config::Gate::read(&options.workspace, &config.trusted_workspaces);
        let profiles: Vec<Value> = config
            .profiles
            .iter()
            .filter(|(name, p)| p.supports_chat() && !options.fixes_another_than(name))
            .map(|(name, p)| {
                let model = gate
                    .as_ref()
                    .map_err(|error| anyhow::anyhow!("{error:#}"))
                    .and_then(|gate| {
                        builder_app::bootstrap::startup::open_stack(&config, gate, Some(name))
                    })
                    .and_then(|(stack, _)| {
                        stack.resolve(
                            ProfileOverrides::default(),
                            &options.flags_for(&config, name)?,
                        )
                    })
                    .map(|resolved| resolved.profile.model)
                    .unwrap_or_else(|_| p.model.clone());
                json!({"name": name, "model": model})
            })
            .collect();
        Ok(json!({
            "profiles": profiles,
            "default_profile": options.profile.as_ref().unwrap_or(&config.default_profile)
        }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelsQuery {
    session: Option<String>,
    profile: Option<String>,
}

/// The model catalog of one profile's server: the chat's, an explicit profile's,
/// or the host's starting profile. No other server is asked.
pub(super) async fn models(
    State(shared): State<Arc<Shared>>,
    Query(query): Query<ModelsQuery>,
) -> Response {
    let prepared = shared
        .with_store(move |shared, store| {
            let options = &shared.options;
            let chosen = match &query.session {
                Some(id) => Some(scoped_session(store, options, id)?),
                None => None,
            };
            let (saved, workspace) = match (&query.session, &chosen) {
                (Some(id), Some(session)) => (Some((store, id.as_str())), &session.workspace),
                _ => (None, &options.workspace),
            };
            let admitted = Admitted::open(options, saved, workspace, |config| {
                Some(match &chosen {
                    Some(session) => options.chat_profile(session).to_owned(),
                    None => options
                        .profile
                        .clone()
                        .or_else(|| query.profile.clone().filter(|p| !p.trim().is_empty()))
                        .unwrap_or_else(|| config.default_profile.clone()),
                })
            })?;
            Ok((admitted.chat.name().to_owned(), admitted.chat.effective))
        })
        .await;
    let (name, profile) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return error.into_response(),
    };
    let catalog = match Endpoint::new(profile) {
        Ok(endpoint) => endpoint.discover_models().await,
        Err(error) => Err(error),
    };
    match catalog {
        Ok(catalog) => Json(json!({
            "profile": name,
            "models": catalog.models.iter().map(|entry| json!({
                "id": entry.id,
                "context_window": entry.context_tokens,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(error) => failure(error),
    }
}
