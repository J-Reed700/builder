use super::scoping::{folder_name, lies_within, scoped_session};
use crate::remote::{
    RemoteOptions, Shared,
    auth::problem,
    error::ApiError,
    session::{self, Admitted, ChatProfile},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use builder_config::{Config, Profile, ProfileOverrides};
use builder_core::domain::session::{ChatListRepository, JournalRepository, TurnRepository};
use builder_provider::Endpoint;
use builder_store::Store;
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};

const ROUTING_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(2500);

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
    read(shared, move |store, options| {
        let sessions = store.chat_sessions_within(
            &options.workspace,
            query.offset,
            query.archived,
            &query.search,
        )?;
        let next = (sessions.len() == 50).then_some(query.offset.saturating_add(50));
        let sessions: Vec<Value> = sessions
            .iter()
            .filter(|chat| lies_within(&chat.session.workspace, &options.workspace))
            .map(|chat| {
                let mut value = serde_json::to_value(chat).unwrap();
                value["folder"] = json!(folder_name(options, &chat.session.workspace));
                value
            })
            .collect();
        Ok(json!({"sessions":sessions,"next_offset":next}))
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

pub(super) async fn history(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    read(shared, move |store, options| {
        scoped_session(store, options, &id)?;
        Ok(serde_json::to_value(store.history_page(
            &id,
            query.before.unwrap_or(i64::MAX),
            query.include_archived,
        )?)?)
    })
    .await
}

pub(super) async fn read(
    shared: Arc<Shared>,
    f: impl FnOnce(&Store, &RemoteOptions) -> Result<Value, ApiError> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(move || {
        f(&Store::open(&shared.options.home)?, &shared.options)
    })
    .await
    {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Storage worker failed"),
    }
}

pub(super) async fn chat_info(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
) -> Response {
    read(shared, move |store, options| {
        let session = scoped_session(store, options, &id)?;
        let draft = store.composer_draft(&id)?;
        let draft_too_large = draft.as_ref().is_some_and(|value| value.len() > 65536);
        let folder = folder_name(options, &session.workspace);
        let config = Config::load(&options.config_home)?;
        let mut info = session::view(options, &config, store, &session)?;
        info["session"] = json!(session);
        info["folder"] = json!(folder);
        info["pending"] = json!(store.chat_pending(&id)?);
        info["draft"] = json!(if draft_too_large { None } else { draft });
        info["draft_too_large"] = json!(draft_too_large);
        Ok(info)
    })
    .await
}

/// The chat's role routing: what each role resolves to and the targets a
/// client may offer, discovering live models per unique eligible endpoint
/// concurrently before falling back to `profile.known_models()`.
pub(super) async fn routing(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    let prepared = tokio::task::spawn_blocking(
        move || -> Result<(Value, Vec<(String, Profile)>), ApiError> {
            let options = &shared.options;
            let store = Store::open(&options.home)?;
            let session = scoped_session(&store, options, &id)?;
            let admitted =
                Admitted::open(options, Some((&store, &id)), &session.workspace, |_| {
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
        },
    )
    .await;
    let (mut view, eligible) = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return problem(StatusCode::INTERNAL_SERVER_ERROR, "Storage worker failed"),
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
    read(shared, move |_store, options| {
        let config = Config::load(&options.config_home)?;
        // One read of the workspace's gated files for the whole listing.
        let gate = builder_config::Gate::read(&options.workspace, &config.trusted_workspaces);
        let profiles: Vec<_> = config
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
    let prepared = tokio::task::spawn_blocking({
        let shared = shared.clone();
        move || -> Result<PreparedModels, ApiError> {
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
            let store = Store::open(&options.home)?;
            let chosen = match &query.session {
                Some(id) => Some(scoped_session(&store, options, id)?),
                None => None,
            };
            let (saved, workspace) = match (&query.session, &chosen) {
                (Some(id), Some(session)) => (Some((&store, id.as_str())), &session.workspace),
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
        }
    })
    .await;
    let PreparedModels {
        name,
        profile,
        configured_model,
        fallback_models,
    } = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return problem(StatusCode::INTERNAL_SERVER_ERROR, "Storage worker failed"),
    };
    let catalog = match Endpoint::new(profile) {
        Ok(endpoint) => endpoint.discover_models().await,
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
            let scrubbed = shared.paths.scrub(&format!("{error:#}"));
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
