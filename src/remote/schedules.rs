//! Schedules over the remote API: list, create (idempotently), pause, resume
//! and delete. A schedule outlives the web session and runs unattended, so
//! every change goes through the host's ceiling, its profile must be one the
//! host would run, and its cadence is read by the one parser the schedule
//! commands use.

// A finished HTTP response is the error of a handler's helpers: the caller
// returns it as is, so boxing it would only add a layer.
#![allow(clippy::result_large_err)]

use super::auth::{failure, problem};
use super::catalog::{chat_folder, folder_name};
use super::ceiling::{Mutation, admit};
use super::{RemoteOptions, Shared};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use builder_core::{
    config::Config,
    schedule::{Access, Definition, Schedule, ScheduleState, format_cadence, parse_cadence_text},
    store::{RequestedSchedule, Store},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

/// Schedules one folder may hold. Each costs a model run on its cadence.
pub(super) const MAX_PER_WORKSPACE: usize = 50;
/// The wall-clock bound of a remote-created schedule's runs.
const TIMEOUT_SECONDS: u64 = 1800;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/schedules", get(list).post(create))
        .route("/api/schedules/{id}", axum::routing::post(manage))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    workspace: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    request_id: String,
    workspace: Option<String>,
    cadence: String,
    prompt: String,
    profile: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManageRequest {
    action: Action,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Pause,
    Resume,
    Delete,
}

fn bad(message: &str) -> Response {
    problem(StatusCode::BAD_REQUEST, message)
}

fn json_state(state: &ScheduleState) -> Value {
    serde_json::to_value(state).unwrap_or(Value::Null)
}

/// The wire form of a schedule. Its workspace is a folder name relative to the
/// host root, as `GET /api/folders` returns it.
fn schedule_body(
    store: &Store,
    options: &RemoteOptions,
    schedule: &Schedule,
) -> anyhow::Result<Value> {
    let definition = &schedule.definition;
    let last = store.schedule_runs(&schedule.id, 1)?.into_iter().next();
    Ok(json!({
        "id": schedule.id,
        "cadence": format_cadence(&definition.cadence),
        "prompt": definition.prompt,
        "profile": definition.profile,
        "workspace": folder_name(options, &definition.workspace),
        "next_due": schedule.next_due,
        "state": json_state(&schedule.state),
        "last_status": last.map(|run| serde_json::to_value(run.status).unwrap_or(Value::Null)),
    }))
}

/// Whether `schedule` is one this host exposes: it works inside the host root.
fn exposed(options: &RemoteOptions, schedule: &Schedule) -> bool {
    schedule
        .definition
        .workspace
        .starts_with(&options.workspace)
}

/// Run `work` against the store off the async threads.
async fn blocking(
    shared: Arc<Shared>,
    work: impl FnOnce(&mut Store, &RemoteOptions) -> Result<Response, Response> + Send + 'static,
) -> Response {
    let result = tokio::task::spawn_blocking(move || {
        let mut store = Store::open(&shared.options.home).map_err(failure)?;
        work(&mut store, &shared.options)
    })
    .await;
    match result {
        Ok(Ok(response) | Err(response)) => response,
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "Schedule worker failed"),
    }
}

async fn list(State(shared): State<Arc<Shared>>, Query(query): Query<ListQuery>) -> Response {
    blocking(shared, move |store, options| {
        let folder = match &query.workspace {
            Some(_) => chat_folder(options, query.workspace.as_deref())
                .map_err(|error| bad(&format!("{error:#}")))?,
            None => options.workspace.clone(),
        };
        let mut schedules = Vec::new();
        for schedule in store.schedules().map_err(failure)? {
            if schedule.definition.workspace.starts_with(&folder) {
                schedules.push(schedule_body(store, options, &schedule).map_err(failure)?);
            }
        }
        Ok(Json(json!({"schedules": schedules})).into_response())
    })
    .await
}

async fn create(State(shared): State<Arc<Shared>>, Json(request): Json<CreateRequest>) -> Response {
    if let Err(refused) = admit(shared.options.approval, Mutation::Schedule) {
        return refused.into_response();
    }
    if Uuid::parse_str(&request.request_id).is_err() {
        return bad("request_id must be a UUID");
    }
    let now = crate::scheduler::now();
    let cadence = match parse_cadence_text(&request.cadence, now) {
        Ok(cadence) => cadence,
        Err(error) => return bad(&format!("{error:#}")),
    };
    if request.prompt.trim().is_empty() || request.prompt.len() > 64 * 1024 {
        return bad("Prompt must contain 1–65536 bytes");
    }
    blocking(shared, move |store, options| {
        let workspace = chat_folder(options, request.workspace.as_deref())
            .map_err(|error| bad(&format!("{error:#}")))?;
        let profile = profile_for(options, &workspace, request.profile.as_deref())?;
        let definition = Definition {
            name: request.prompt.chars().take(40).collect(),
            prompt: request.prompt,
            workspace,
            profile,
            cadence,
            // Unattended runs of a remote-created schedule never write.
            access: Access::ReadOnly,
            timeout_seconds: TIMEOUT_SECONDS,
        };
        let created = store
            .schedule_create_once(&definition, now, &request.request_id, MAX_PER_WORKSPACE)
            .map_err(|error| bad(&format!("{error:#}")))?;
        let (schedule, status) = match created {
            RequestedSchedule::Created(schedule) => (schedule, StatusCode::CREATED),
            RequestedSchedule::Existing(schedule) => (schedule, StatusCode::OK),
            RequestedSchedule::AtLimit(held) => {
                return Err(problem(
                    StatusCode::CONFLICT,
                    &format!(
                        "This folder already has {held} schedules; delete one before adding another"
                    ),
                ));
            }
        };
        let body = schedule_body(store, options, &schedule).map_err(failure)?;
        Ok((status, Json(body)).into_response())
    })
    .await
}

/// The configured profile a remote schedule will run on, started the way a
/// remote run is: through the one start path, so it passes `Config::check_run`.
fn profile_for(
    options: &RemoteOptions,
    workspace: &std::path::Path,
    requested: Option<&str>,
) -> Result<String, Response> {
    if let (Some(fixed), Some(selected)) = (&options.profile, requested)
        && fixed != selected
    {
        return Err(bad("The host fixes the endpoint profile"));
    }
    let config = Config::load(&options.config_home).map_err(failure)?;
    let name = requested
        .or(options.profile.as_deref())
        .unwrap_or(&config.default_profile);
    let flags = options
        .flags_for(&config, name)
        .map_err(|error| bad(&format!("{error:#}")))?;
    let gate = builder_core::config::Gate::read(workspace, &config.trusted_workspaces)
        .map_err(|error| bad(&format!("{error:#}")))?;
    let (stack, resolved) = crate::startup::start_profile(&config, &gate, Some(name), &flags)
        .map_err(|error| bad(&format!("{error:#}")))?;
    if !resolved.profile.supports_chat() {
        return Err(bad("A scheduled profile must support chat"));
    }
    Ok(stack.name().to_owned())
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
        let not_found = || problem(StatusCode::NOT_FOUND, "Schedule not found");
        let schedule = store
            .schedule_get(&id)
            .ok()
            .filter(|schedule| {
                exposed(options, schedule) && !matches!(schedule.state, ScheduleState::Deleted)
            })
            .ok_or_else(not_found)?;
        let now = crate::scheduler::now();
        match request.action {
            Action::Pause => store.schedule_pause(&schedule.id, false, now),
            Action::Delete => store.schedule_pause(&schedule.id, true, now),
            Action::Resume => store.schedule_resume(&schedule.id, now),
        }
        .map_err(failure)?;
        if request.action == Action::Delete {
            return Ok(Json(json!({"deleted": true})).into_response());
        }
        let schedule = store.schedule_get(&schedule.id).map_err(failure)?;
        Ok(Json(schedule_body(store, options, &schedule).map_err(failure)?).into_response())
    })
    .await
}
