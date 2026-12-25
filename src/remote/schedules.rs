//! Schedules over the remote API: list, create (idempotently), pause, resume
//! and delete. A schedule outlives the web session and runs unattended, so
//! every change goes through the host's ceiling, its profile must be one the
//! host would run, and its cadence is read by the one parser the schedule
//! commands use.

use super::auth::problem;
use super::catalog::{chat_folder, folder_name};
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
    Access, Definition, Schedule, ScheduleRepository, ScheduleState, format_cadence,
    parse_cadence_text,
};
use builder_store::{RequestedSchedule, Store};
use serde::Deserialize;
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
    let last = store.schedule_runs(&schedule.id, 1)?.into_iter().next();
    Ok(json!({
        "id": schedule.id,
        "cadence": format_cadence(&definition.cadence),
        "prompt": definition.prompt,
        "profile": definition.profile,
        "workspace": folder_name(options, &definition.workspace),
        "access": serde_json::to_value(definition.access)?,
        "next_due": schedule.next_due,
        "state": json_state(&schedule.state),
        "last_status": last.map(|run| serde_json::to_value(run.status).unwrap_or(Value::Null)),
    }))
}

/// Whether `workspace` resolves inside `folder` once symlinks are followed.
fn workspace_within(workspace: &std::path::Path, folder: &std::path::Path) -> bool {
    let Ok(canonical_workspace) = dunce::canonicalize(workspace) else {
        return false;
    };
    let canonical_folder = dunce::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    canonical_workspace.starts_with(&canonical_folder)
}

/// Whether `schedule` is one this host exposes: it works inside the host root.
fn exposed(options: &RemoteOptions, schedule: &Schedule) -> bool {
    workspace_within(&schedule.definition.workspace, &options.workspace)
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
            Some(_) => chat_folder(options, query.workspace.as_deref())
                .map_err(|error| bad(&format!("{error:#}")))?,
            None => options.workspace.clone(),
        };
        let mut schedules = Vec::new();
        for schedule in store.schedules()? {
            if workspace_within(&schedule.definition.workspace, &folder) {
                schedules.push(schedule_body(store, options, &schedule)?);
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
                if held.prompt != definition.prompt
                    || held.workspace != definition.workspace
                    || held.profile != definition.profile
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

/// The configured profile a remote schedule will run on, started the way a
/// remote run is: through the one start path, so it passes `Config::check_run`.
fn profile_for(
    options: &RemoteOptions,
    workspace: &std::path::Path,
    requested: Option<&str>,
) -> Result<String, ApiError> {
    if requested.is_some_and(|selected| options.fixes_another_than(selected)) {
        return Err(bad("The host fixes the endpoint profile"));
    }
    let admitted = Admitted::open(options, None, workspace, |config| {
        Some(
            requested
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
    Ok(admitted.chat.name().to_owned())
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
        // Pausing and deleting only stop runs. Resuming starts them again, with
        // the access the schedule was made with, so it is held to the ceiling.
        if request.action == Action::Resume {
            admit_schedule(options.approval, schedule.definition.access)?;
        }
        let now = builder_app::scheduling::now();
        match request.action {
            Action::Pause => store.schedule_pause(&schedule.id, false, now),
            Action::Delete => store.schedule_pause(&schedule.id, true, now),
            Action::Resume => store.schedule_resume(&schedule.id, now),
        }?;
        if request.action == Action::Delete {
            return Ok(Json(json!({"deleted": true})).into_response());
        }
        let schedule = store.schedule_get(&schedule.id)?;
        Ok(Json(schedule_body(store, options, &schedule)?).into_response())
    })
    .await
}
