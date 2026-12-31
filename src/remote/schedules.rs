//! Schedules over the remote API: list, create (idempotently), pause, resume
//! and delete. A schedule outlives the web session and runs unattended, so
//! every change goes through the host's ceiling, its profile must be one the
//! host would run, and its cadence is read by the one parser the schedule
//! commands use.

use super::auth::problem;
use super::catalog::{chat_folder, folder_name, lies_within};
use super::ceiling::{Mutation, admit, admit_schedule};
use super::error::ApiError;
use super::{
    RemoteOptions, Shared,
    session::{Admitted, Refused},
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use builder_core::domain::schedule::{
    Access, Definition, RunStatus, Schedule, ScheduleRepository, ScheduleState, cadence_text,
    format_cadence, parse_cadence_text,
};
use builder_store::{RequestedSchedule, Store};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

/// Schedules one folder may hold. Each costs a model run on its cadence.
pub(super) const MAX_PER_WORKSPACE: usize = 50;
/// Schedules all folders of the host may hold together: a folder cap alone
/// would let any number of subfolders hold fifty each.
pub(super) const MAX_TOTAL: usize = 200;
/// The wall-clock bound of a remote-created schedule's runs.
const TIMEOUT_SECONDS: u64 = 1800;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/schedules", get(list).post(create))
        .route("/api/schedules/preview", get(preview))
        .route("/api/schedules/{id}", axum::routing::post(manage))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    workspace: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewQuery {
    #[serde(default)]
    cadence: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    request_id: String,
    workspace: Option<String>,
    name: Option<String>,
    cadence: String,
    prompt: String,
    profile: Option<String>,
    model: Option<String>,
    access: Option<Access>,
}

fn deserialize_optional_nullable<'de, D>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum ManageRequest {
    Pause,
    Resume,
    Delete,
    Update {
        #[serde(default, deserialize_with = "deserialize_optional_nullable")]
        name: Option<Option<String>>,
        cadence: Option<String>,
        prompt: Option<String>,
        #[serde(default, deserialize_with = "deserialize_optional_nullable")]
        profile: Option<Option<String>>,
        #[serde(default, deserialize_with = "deserialize_optional_nullable")]
        model: Option<Option<String>>,
        access: Option<Access>,
    },
    RunNow,
}

fn bad(message: &str) -> ApiError {
    ApiError::bad_request(message)
}

fn json_state(state: &ScheduleState) -> Value {
    serde_json::to_value(state).unwrap_or(Value::Null)
}

/// The wire form of a schedule. Its workspace is a folder name relative to the
/// host root, as `GET /api/folders` returns it. `access` is what the schedule
/// runs with, which a resume is checked against.
fn schedule_body(
    store: &Store,
    options: &RemoteOptions,
    schedule: &Schedule,
) -> anyhow::Result<Value> {
    let definition = &schedule.definition;
    let runs = store.schedule_runs(&schedule.id, 5)?;
    let last_status = runs
        .first()
        .map(|run| serde_json::to_value(run.status).unwrap_or(Value::Null));
    let recent_runs: Vec<Value> = runs
        .into_iter()
        .map(|run| {
            let error = matches!(
                run.status,
                RunStatus::Failed
                    | RunStatus::Interrupted
                    | RunStatus::Blocked
                    | RunStatus::Cancelled
            )
            .then(|| run.detail.clone())
            .flatten();
            json!({
                "id": run.id,
                "occurrence": run.occurrence,
                "manual": run.manual,
                "started_at": run.started_at,
                "finished_at": run.finished_at,
                "status": run.status,
                "session_id": run.session_id,
                "detail": run.detail,
                "error": error,
            })
        })
        .collect();
    Ok(json!({
        "id": schedule.id,
        "name": definition.name,
        "cadence": format_cadence(&definition.cadence),
        "cadence_text": cadence_text(&definition.cadence),
        "prompt": definition.prompt,
        "profile": definition.profile,
        "model": definition.model,
        "workspace": folder_name(options, &definition.workspace),
        "access": serde_json::to_value(definition.access)?,
        "next_due": schedule.next_due,
        "state": json_state(&schedule.state),
        "last_status": last_status,
        "recent_runs": recent_runs,
    }))
}

/// Whether `schedule` is one this host exposes: it works inside the host root.
fn exposed(options: &RemoteOptions, schedule: &Schedule) -> bool {
    lies_within(&schedule.definition.workspace, &options.workspace)
}

/// Run `work` against the store off the async threads.
async fn blocking(
    shared: Arc<Shared>,
    work: impl FnOnce(&mut Store, &RemoteOptions) -> Result<Response, ApiError> + Send + 'static,
) -> Response {
    let result = tokio::task::spawn_blocking(move || {
        let mut store = Store::open(&shared.options.home)?;
        work(&mut store, &shared.options)
    })
    .await;
    match result {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Schedule worker failed"),
    }
}

async fn list(State(shared): State<Arc<Shared>>, Query(query): Query<ListQuery>) -> Response {
    blocking(shared, move |store, options| {
        let folder = match &query.workspace {
            Some(_) => chat_folder(store, options, query.workspace.as_deref())
                .map_err(|error| bad(&format!("{error:#}")))?,
            None => options.workspace.clone(),
        };
        let mut schedules = Vec::new();
        for schedule in store.schedules()? {
            if lies_within(&schedule.definition.workspace, &folder) {
                schedules.push(schedule_body(store, options, &schedule)?);
            }
        }
        Ok(Json(json!({"schedules": schedules})).into_response())
    })
    .await
}

async fn preview(Query(query): Query<PreviewQuery>) -> Response {
    let now = builder_app::scheduling::now();
    let computed = parse_cadence_text(&query.cadence, now).and_then(|cadence| {
        let first = cadence.first(now)?;
        let mut next_runs = vec![first];
        let mut prev = first;
        while next_runs.len() < 3 {
            match cadence.next_after(prev, prev)? {
                Some(next) => {
                    next_runs.push(next);
                    prev = next;
                }
                None => break,
            }
        }
        Ok((format_cadence(&cadence), next_runs))
    });
    match computed {
        Ok((formatted, next_runs)) => Json(json!({
            "valid": true,
            "formatted": formatted,
            "next_runs": next_runs,
        }))
        .into_response(),
        Err(error) => Json(json!({
            "valid": false,
            "error": format!("{error:#}"),
        }))
        .into_response(),
    }
}

fn default_schedule_name(prompt: &str) -> String {
    prompt.chars().take(40).collect()
}

async fn create(State(shared): State<Arc<Shared>>, Json(request): Json<CreateRequest>) -> Response {
    let access = request.access.unwrap_or(Access::ReadOnly);
    if let Err(refused) = admit_schedule(shared.options.approval, access) {
        return refused.into_response();
    }
    if Uuid::parse_str(&request.request_id).is_err() {
        return bad("request_id must be a UUID").into_response();
    }
    let now = builder_app::scheduling::now();
    let cadence = match parse_cadence_text(&request.cadence, now) {
        Ok(cadence) => cadence,
        Err(error) => return bad(&format!("{error:#}")).into_response(),
    };
    if request.prompt.trim().is_empty() || request.prompt.len() > 64 * 1024 {
        return bad("Prompt must contain 1–65536 bytes").into_response();
    }
    blocking(shared, move |store, options| {
        let workspace = chat_folder(store, options, request.workspace.as_deref())
            .map_err(|error| bad(&format!("{error:#}")))?;
        let (profile, model) = profile_and_model_for(
            options,
            &workspace,
            request.profile.as_deref().filter(|p| !p.trim().is_empty()),
            request.model.as_deref().filter(|m| !m.trim().is_empty()),
        )?;
        let name = request
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| default_schedule_name(&request.prompt));
        let definition = Definition {
            name,
            prompt: request.prompt,
            workspace,
            profile,
            model,
            cadence,
            access,
            timeout_seconds: TIMEOUT_SECONDS,
        };
        // What the request asked for is refused before the store is touched;
        // whatever the store then fails at is not the client's doing.
        definition.validate().map_err(|error| bad(&format!("{error:#}")))?;
        definition
            .cadence
            .first(now)
            .map_err(|error| bad(&format!("{error:#}")))?;
        let created = store.schedule_create_once(
            &definition,
            now,
            &request.request_id,
            MAX_PER_WORKSPACE,
            MAX_TOTAL,
        )?;
        let (schedule, status) = match created {
            RequestedSchedule::Created(schedule) => (schedule, StatusCode::CREATED),
            RequestedSchedule::Existing(schedule) => {
                // A request id names one request: the same id with another
                // body is a client bug, not a retry, and says so.
                let held = &schedule.definition;
                if held.name != definition.name
                    || held.prompt != definition.prompt
                    || held.workspace != definition.workspace
                    || held.profile != definition.profile
                    || held.model != definition.model
                    || held.access != definition.access
                    || format_cadence(&held.cadence) != format_cadence(&definition.cadence)
                {
                    return Err(ApiError::conflict(
                        "That request_id created a different schedule; use a new request_id",
                    ));
                }
                (schedule, StatusCode::OK)
            }
            RequestedSchedule::AtLimit(held) => {
                return Err(ApiError::conflict(format!(
                    "This folder already has {held} schedules; delete one before adding another"
                )));
            }
            RequestedSchedule::AtTotalLimit(held) => {
                return Err(ApiError::conflict(format!(
                    "This host already has {held} schedules in all; delete one before adding another"
                )));
            }
        };
        let body = schedule_body(store, options, &schedule)?;
        Ok((status, Json(body)).into_response())
    })
    .await
}

/// The configured profile (and optional model override) a remote schedule will
/// run on, started the way a remote run is: through the one start path, so it
/// passes `Config::check_run`.
fn profile_and_model_for(
    options: &RemoteOptions,
    workspace: &std::path::Path,
    requested_profile: Option<&str>,
    requested_model: Option<&str>,
) -> Result<(String, Option<String>), ApiError> {
    if requested_profile.is_some_and(|selected| options.fixes_another_than(selected)) {
        return Err(bad("The host fixes the endpoint profile"));
    }
    let admitted = Admitted::open(options, None, workspace, |config| {
        Some(
            requested_profile
                .or(options.profile.as_deref())
                .unwrap_or(&config.default_profile)
                .to_owned(),
        )
    })
    .map_err(|refused| match refused {
        Refused::Config(error) => ApiError::from(error),
        Refused::Workspace(error) | Refused::Profile(error) => bad(&format!("{error:#}")),
    })?;
    admitted
        .check_run()
        .map_err(|error| bad(&format!("{error:#}")))?;
    if !admitted.chat.effective.supports_chat() {
        return Err(bad("A scheduled profile must support chat"));
    }
    let name = admitted.chat.name().to_owned();
    let model = match requested_model {
        Some(raw) => {
            if raw.trim().is_empty() || raw.len() > 256 {
                return Err(bad("Model must contain 1–256 bytes"));
            }
            let resolved_model = super::session::model_on(&admitted.chat.stack, &name, raw)?;
            let mut overrides = builder_config::ProfileOverrides::default();
            overrides
                .set_model(&resolved_model)
                .map_err(|error| bad(&format!("{error:#}")))?;
            let running =
                super::session::ChatProfile::resolved(options, &admitted.chat.stack, &overrides)
                    .map_err(|error| bad(&format!("{error:#}")))?
                    .profile;
            admitted
                .chat
                .stack
                .config()
                .check_run(&name, &running)
                .map_err(|error| bad(&format!("{error:#}")))?;
            Some(resolved_model)
        }
        None => None,
    };
    Ok((name, model))
}

async fn manage(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    Json(request): Json<ManageRequest>,
) -> Response {
    if let Err(refused) = admit(shared.options.approval, Mutation::Schedule) {
        return refused.into_response();
    }
    blocking(shared, move |store, options| {
        let schedule = store
            .schedules()?
            .into_iter()
            .find(|schedule| schedule.id == id)
            .filter(|schedule| {
                exposed(options, schedule) && !matches!(schedule.state, ScheduleState::Deleted)
            })
            .ok_or_else(|| ApiError::not_found("Schedule not found"))?;
        let now = builder_app::scheduling::now();
        match request {
            ManageRequest::Pause => {
                store.schedule_pause(&schedule.id, false, now)?;
                let updated = store.schedule_get(&schedule.id)?;
                Ok(Json(schedule_body(store, options, &updated)?).into_response())
            }
            ManageRequest::Delete => {
                store.schedule_pause(&schedule.id, true, now)?;
                Ok(Json(json!({"deleted": true})).into_response())
            }
            ManageRequest::Resume => {
                admit_schedule(options.approval, schedule.definition.access)?;
                store.schedule_resume(&schedule.id, now)?;
                let updated = store.schedule_get(&schedule.id)?;
                Ok(Json(schedule_body(store, options, &updated)?).into_response())
            }
            ManageRequest::RunNow => {
                admit_schedule(options.approval, schedule.definition.access)?;
                if store
                    .schedule_runs(&schedule.id, 1)?
                    .iter()
                    .any(|run| matches!(run.status, RunStatus::Queued | RunStatus::Running))
                {
                    return Err(ApiError::conflict("This schedule already has pending work"));
                }
                store.schedule_enqueue(&schedule.id, now)?;
                let updated = store.schedule_get(&schedule.id)?;
                Ok(Json(schedule_body(store, options, &updated)?).into_response())
            }
            ManageRequest::Update {
                name,
                cadence,
                prompt,
                profile,
                model,
                access,
            } => {
                let next_access = access.unwrap_or(schedule.definition.access);
                if next_access == Access::Trust || schedule.definition.access == Access::Trust {
                    admit_schedule(options.approval, Access::Trust)?;
                } else {
                    admit_schedule(options.approval, next_access)?;
                }
                let next_prompt = match prompt {
                    Some(text) => {
                        if text.trim().is_empty() || text.len() > 64 * 1024 {
                            return Err(bad("Prompt must contain 1–65536 bytes"));
                        }
                        text
                    }
                    None => schedule.definition.prompt.clone(),
                };
                let next_name = match name {
                    Some(Some(raw)) if !raw.trim().is_empty() => raw.trim().to_owned(),
                    Some(_) => default_schedule_name(&next_prompt),
                    None => schedule.definition.name.clone(),
                };
                let next_cadence = match cadence {
                    Some(text) => {
                        let parsed = parse_cadence_text(&text, now)
                            .map_err(|error| bad(&format!("{error:#}")))?;
                        parsed
                            .first(now)
                            .map_err(|error| bad(&format!("{error:#}")))?;
                        parsed
                    }
                    None => schedule.definition.cadence.clone(),
                };
                let requested_profile = match &profile {
                    Some(Some(raw)) if !raw.trim().is_empty() => Some(raw.trim()),
                    Some(_) => None,
                    None => Some(schedule.definition.profile.as_str()),
                };
                let requested_model = match &model {
                    Some(Some(raw)) if !raw.trim().is_empty() => Some(raw.trim()),
                    Some(_) => None,
                    None => schedule.definition.model.as_deref(),
                };
                let (next_profile, next_model) = profile_and_model_for(
                    options,
                    &schedule.definition.workspace,
                    requested_profile,
                    requested_model,
                )?;
                let definition = Definition {
                    name: next_name,
                    prompt: next_prompt,
                    workspace: schedule.definition.workspace.clone(),
                    profile: next_profile,
                    model: next_model,
                    cadence: next_cadence,
                    access: next_access,
                    timeout_seconds: schedule.definition.timeout_seconds,
                };
                definition
                    .validate()
                    .map_err(|error| bad(&format!("{error:#}")))?;
                definition
                    .cadence
                    .first(now)
                    .map_err(|error| bad(&format!("{error:#}")))?;
                let updated = store.schedule_update(&schedule.id, &definition, now)?;
                Ok(Json(schedule_body(store, options, &updated)?).into_response())
            }
        }
    })
    .await
}
