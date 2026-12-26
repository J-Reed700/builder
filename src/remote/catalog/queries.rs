use super::scoping::{folder_name, lies_within, scoped_session};
use crate::remote::{
    RemoteOptions, Shared,
    auth::{failure, problem},
    error::ApiError,
    session::{self, Admitted},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use builder_config::{Config, ProfileOverrides};
use builder_core::domain::session::{ChatListRepository, JournalRepository, TurnRepository};
use builder_provider::Endpoint;
use builder_store::Store;
use serde::Deserialize;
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
/// client may offer ([`session::routing_view`]).
pub(super) async fn routing(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    read(shared, move |store, options| {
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
    read(shared, move |_store, options| {
        let config = Config::load(&options.config_home)?;
        // One read of the workspace's gated files for the whole listing.
        let gate = builder_config::Gate::read(&options.workspace, &config.trusted_workspaces);
        let profiles: Vec<_> = config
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
    let prepared = tokio::task::spawn_blocking({
        let shared = shared.clone();
        move || -> Result<(String, builder_config::Profile), ApiError> {
            let options = &shared.options;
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
                    None => options
                        .profile
                        .clone()
                        .or_else(|| query.profile.clone().filter(|p| !p.trim().is_empty()))
                        .unwrap_or_else(|| config.default_profile.clone()),
                })
            })?;
            Ok((admitted.chat.name().to_owned(), admitted.chat.effective))
        }
    })
    .await;
    let (name, profile) = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return problem(StatusCode::INTERNAL_SERVER_ERROR, "Storage worker failed"),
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
