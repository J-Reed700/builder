use super::scoping::{folder_name, lies_within, scoped_session};
use crate::remote::{
    Shared,
    error::ApiError,
    session::{self, Admitted, ChatProfile},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
};
use builder_config::{Config, Profile, ProfileOverrides};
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
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};

const ROUTING_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(2500);
const MODELS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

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
/// client may offer, discovering live models per unique eligible endpoint
/// concurrently before falling back to `profile.known_models()`.
pub(super) async fn routing(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    let prepared = shared
        .with_store(move |shared, store| {
            let options = &shared.options;
            let session = scoped_session(store, options, &id)?;
            let admitted = Admitted::open(options, Some((store, &id)), &session.workspace, |_| {
                Some(options.chat_profile(&session).to_owned())
            })?;
            let view = session::routing_view(
                options,
                &admitted.config,
                &admitted.chat.stack,
                &admitted.chat.overrides,
            )?;
            let eligible =
                session::eligible_routing_profiles(options, &admitted.config, &admitted.chat.stack);
            Ok((view, eligible))
        })
        .await;
    let (mut view, eligible) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return error.into_response(),
    };

    let mut unique_endpoints: HashMap<String, Profile> = HashMap::new();
    for (_, profile) in &eligible {
        unique_endpoints
            .entry(profile.endpoint_key())
            .or_insert_with(|| profile.clone());
    }
    let probes = unique_endpoints
        .into_iter()
        .map(|(key, profile)| async move {
            let discovered = tokio::time::timeout(ROUTING_DISCOVERY_TIMEOUT, async move {
                let endpoint = Endpoint::new(profile)?;
                endpoint.discover_models().await
            })
            .await;
            let ids = match discovered {
                Ok(Ok(catalog)) => catalog
                    .models
                    .into_iter()
                    .map(|entry| entry.id)
                    .filter(|id| !id.trim().is_empty())
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            (key, (!ids.is_empty()).then_some(ids))
        });
    let live_by_endpoint: HashMap<String, Option<Vec<String>>> =
        join_all(probes).await.into_iter().collect();

    let targets: Vec<Value> = eligible
        .into_iter()
        .map(|(name, profile)| {
            let key = profile.endpoint_key();
            match live_by_endpoint.get(&key).and_then(Option::as_ref) {
                Some(models) => json!({
                    "profile": name,
                    "source": "server",
                    "models": models,
                }),
                None => json!({
                    "profile": name,
                    "source": "config_fallback",
                    "models": profile.known_models(),
                }),
            }
        })
        .collect();
    view["targets"] = Value::Array(targets);
    Json(view).into_response()
}

fn sanitize_endpoint_url(profile: &Profile) -> String {
    let Ok(url) = url::Url::parse(profile.base_url.trim()) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return String::new();
    }
    let Some(host) = url.host_str() else {
        return String::new();
    };
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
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
                let effective = gate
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
                    .map(|resolved| resolved.profile)
                    .unwrap_or_else(|_| p.clone());
                json!({
                    "name": name,
                    "model": effective.model,
                    "api": effective.api.as_str(),
                    "endpoint": sanitize_endpoint_url(&effective),
                })
            })
            .collect();
        Ok(json!({
            "profiles": profiles,
            "default_profile": options.profile.as_ref().unwrap_or(&config.default_profile),
            "edits_servers": shared.edits_servers(),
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

struct PreparedModels {
    name: String,
    profile: Profile,
    configured_model: String,
    fallback_models: Vec<String>,
}

/// The model catalog of one profile's server: the chat's, an explicit profile's,
/// or the host's starting profile. Queries the live server first and falls back
/// to `profile.known_models()` only when the server reports nothing or errors.
pub(super) async fn models(
    State(shared): State<Arc<Shared>>,
    Query(query): Query<ModelsQuery>,
) -> Response {
    let prepared = shared
        .with_store(move |shared, store| {
            let options = &shared.options;
            let requested_profile = query
                .profile
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty());
            if let Some(requested) = requested_profile
                && query.session.is_none()
                && options.fixes_another_than(requested)
            {
                return Err(ApiError::forbidden("The host fixes the endpoint profile"));
            }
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
                    None => requested_profile
                        .map(str::to_owned)
                        .or_else(|| options.profile.clone())
                        .unwrap_or_else(|| config.default_profile.clone()),
                })
            })?;
            let configured =
                ChatProfile::resolved(options, &admitted.chat.stack, &ProfileOverrides::default())
                    .map(|resolved| resolved.profile)
                    .unwrap_or_else(|_| admitted.chat.effective.clone());
            if !configured.supports_chat() {
                return Err(ApiError::bad_request(format!(
                    "Profile '{}' is not a chat profile",
                    admitted.chat.name()
                )));
            }
            let configured_model = configured.model.clone();
            let fallback_models = configured
                .known_models()
                .into_iter()
                .filter(|id| !id.trim().is_empty())
                .collect();
            Ok(PreparedModels {
                name: admitted.chat.name().to_owned(),
                profile: admitted.chat.effective,
                configured_model,
                fallback_models,
            })
        })
        .await;
    let PreparedModels {
        name,
        profile,
        configured_model,
        fallback_models,
    } = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return error.into_response(),
    };
    let catalog = match Endpoint::new(profile) {
        Ok(endpoint) => {
            match tokio::time::timeout(MODELS_DISCOVERY_TIMEOUT, endpoint.discover_models()).await {
                Ok(result) => result,
                Err(_) => Err(anyhow::anyhow!(
                    "Model discovery timed out after {}s",
                    MODELS_DISCOVERY_TIMEOUT.as_secs()
                )),
            }
        }
        Err(error) => Err(error),
    };
    match catalog {
        Ok(catalog) => {
            let live: Vec<Value> = catalog
                .models
                .into_iter()
                .filter(|entry| !entry.id.trim().is_empty())
                .map(|entry| {
                    json!({
                        "id": entry.id,
                        "context_window": entry.context_tokens,
                    })
                })
                .collect();
            if !live.is_empty() {
                return Json(json!({
                    "profile": name,
                    "source": "server",
                    "configured_model": configured_model,
                    "models": live,
                }))
                .into_response();
            }
            Json(json!({
                "profile": name,
                "source": "config_fallback",
                "configured_model": configured_model,
                "discovery_error": Value::Null,
                "models": fallback_models
                    .into_iter()
                    .map(|id| json!({ "id": id, "context_window": Value::Null }))
                    .collect::<Vec<_>>(),
            }))
            .into_response()
        }
        Err(error) => {
            let raw = format!("{error:#}");
            let redacted = builder_tools::security::redact::redact_secrets(&raw);
            let scrubbed = shared.paths.scrub(&redacted);
            Json(json!({
                "profile": name,
                "source": "config_fallback",
                "configured_model": configured_model,
                "discovery_error": scrubbed,
                "models": fallback_models
                    .into_iter()
                    .map(|id| json!({ "id": id, "context_window": Value::Null }))
                    .collect::<Vec<_>>(),
            }))
            .into_response()
        }
    }
}

pub(super) fn override_schema_value() -> Value {
    json!({
        "fields": [
            {
                "key": "completion.temperature",
                "label": "Temperature",
                "group": "sampling",
                "kind": "slider",
                "min": 0.0,
                "max": 2.0,
                "step": 0.05,
                "options": Value::Null,
                "description": "Sampling temperature (0.0–2.0; unset uses server default)"
            },
            {
                "key": "completion.top_p",
                "label": "Top-P",
                "group": "sampling",
                "kind": "slider",
                "min": 0.0,
                "max": 1.0,
                "step": 0.05,
                "options": Value::Null,
                "description": "Nucleus sampling probability ceiling (0.0–1.0)"
            },
            {
                "key": "completion.presence_penalty",
                "label": "Presence penalty",
                "group": "sampling",
                "kind": "slider",
                "min": -2.0,
                "max": 2.0,
                "step": 0.1,
                "options": Value::Null,
                "description": "Penalize tokens already present in output (-2.0–2.0)"
            },
            {
                "key": "completion.frequency_penalty",
                "label": "Frequency penalty",
                "group": "sampling",
                "kind": "slider",
                "min": -2.0,
                "max": 2.0,
                "step": 0.1,
                "options": Value::Null,
                "description": "Penalize tokens by repetition frequency (-2.0–2.0)"
            },
            {
                "key": "reasoning_effort",
                "label": "Reasoning effort",
                "group": "reasoning",
                "kind": "enum",
                "min": Value::Null,
                "max": Value::Null,
                "step": Value::Null,
                "options": ["none", "minimal", "low", "medium", "high", "xhigh", "max"],
                "description": "Hidden reasoning effort level"
            },
            {
                "key": "reasoning_budget_tokens",
                "label": "Reasoning token budget",
                "group": "reasoning",
                "kind": "number",
                "min": 1024,
                "max": 131072,
                "step": 1024,
                "options": Value::Null,
                "description": "Maximum hidden thinking tokens per reply"
            },
            {
                "key": "reasoning_history",
                "label": "Reasoning history",
                "group": "reasoning",
                "kind": "enum",
                "min": Value::Null,
                "max": Value::Null,
                "step": Value::Null,
                "options": ["current_turn", "send", "strip"],
                "description": "How prior-turn reasoning is replayed in prompts"
            },
            {
                "key": "max_output_tokens",
                "label": "Max output tokens",
                "group": "context",
                "kind": "number",
                "min": 256,
                "max": 131072,
                "step": 256,
                "options": Value::Null,
                "description": "Maximum tokens reserved for each model reply"
            },
            {
                "key": "context_tokens",
                "label": "Context window ceiling",
                "group": "context",
                "kind": "number",
                "min": 4096,
                "max": 1048576,
                "step": 4096,
                "options": Value::Null,
                "description": "Maximum prompt and output context tokens"
            },
            {
                "key": "auto_compact",
                "label": "Auto-compact context",
                "group": "context",
                "kind": "boolean",
                "min": Value::Null,
                "max": Value::Null,
                "step": Value::Null,
                "options": Value::Null,
                "description": "Automatically compact history near the context limit"
            },
            {
                "key": "compact_at_percent",
                "label": "Compact threshold (%)",
                "group": "context",
                "kind": "number",
                "min": 50,
                "max": 90,
                "step": 5,
                "options": Value::Null,
                "description": "Context fullness percentage that triggers auto-compaction (50–90)"
            },
            {
                "key": "stream",
                "label": "Stream responses",
                "group": "runtime",
                "kind": "boolean",
                "min": Value::Null,
                "max": Value::Null,
                "step": Value::Null,
                "options": Value::Null,
                "description": "Stream tokens live as the model generates them"
            },
            {
                "key": "tools",
                "label": "Workspace tools",
                "group": "runtime",
                "kind": "boolean",
                "min": Value::Null,
                "max": Value::Null,
                "step": Value::Null,
                "description": "Allow the model to call workspace tools",
                "options": Value::Null
            },
            {
                "key": "max_attempts",
                "label": "Max retry attempts",
                "group": "runtime",
                "kind": "number",
                "min": 1,
                "max": 20,
                "step": 1,
                "options": Value::Null,
                "description": "Maximum attempts per request on transient transport errors (1–20)"
            },
            {
                "key": "pipeline.subagent_parallel",
                "label": "Parallel subagents",
                "group": "runtime",
                "kind": "number",
                "min": 0,
                "max": 8,
                "step": 1,
                "options": Value::Null,
                "description": "Maximum parallel subagents (0 uses automatic default, up to 8)"
            },
            {
                "key": "pipeline.parallel_tools",
                "label": "Parallel tool calls",
                "group": "runtime",
                "kind": "number",
                "min": 1,
                "max": 32,
                "step": 1,
                "options": Value::Null,
                "description": "Maximum read-only tools executed concurrently per turn (1–32)"
            }
        ]
    })
}

pub(super) async fn override_schema() -> Response {
    Json(override_schema_value()).into_response()
}
