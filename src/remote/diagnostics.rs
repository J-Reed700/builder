//! `GET /api/diagnostics`: the doctor report's checks that need no model
//! server, as the browser shows them. The checks are the ones `builder doctor`
//! prints, built by the same function ([`builder_app::diagnostics::doctor::static_checks`]); only
//! their remote-safe `detail` leaves the host. MCP servers appear by name and
//! program name, never with arguments, and a configuration that fails to load
//! is a `fail` check rather than an empty list.

use super::{
    Shared,
    session::{Admitted, Refused},
};
use axum::{
    Json, Router,
    extract::State,
    response::{IntoResponse, Response},
    routing::get,
};
use builder_app::diagnostics::doctor::{Check, CheckStatus, StaticChecks, static_checks};
use builder_core::domain::schedule::{ScheduleRepository, ScheduleState};
use builder_tools::Workspace;
use serde_json::json;
use std::sync::Arc;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new().route("/api/diagnostics", get(diagnostics))
}

fn failed(name: &str, error: &anyhow::Error) -> Check {
    Check {
        name: name.into(),
        status: CheckStatus::Fail,
        detail: format!("{error:#}"),
    }
}

/// A warning when this workspace has schedules and no scheduler runs to start
/// them, which otherwise shows only as tasks that never happen.
async fn idle_schedules(shared: &Arc<Shared>) -> Option<Check> {
    let waiting = shared
        .clone()
        .with_store_mut(|shared, store| {
            if store.scheduler_running()? {
                return Ok(0);
            }
            Ok(store
                .schedules()?
                .iter()
                .filter(|schedule| {
                    matches!(schedule.state, ScheduleState::Active)
                        && super::catalog::lies_within(
                            &schedule.definition.workspace,
                            &shared.options.workspace,
                        )
                })
                .count())
        })
        .await;
    match waiting {
        Ok(0) => None,
        Ok(count) => Some(Check {
            name: "schedules".into(),
            status: CheckStatus::Warn,
            detail: format!(
                "{count} scheduled task(s) are on, but no scheduler is running to start them. Run `buildog daemon` on the host."
            ),
        }),
        Err(_) => Some(Check {
            name: "schedules".into(),
            status: CheckStatus::Fail,
            detail: "The saved schedules could not be read.".into(),
        }),
    }
}

async fn checks(shared: &Shared) -> Vec<Check> {
    let options = &shared.options;
    let admitted = match Admitted::open(options, None, &options.workspace, |_| {
        options.profile.clone()
    }) {
        Ok(admitted) => admitted,
        Err(Refused::Config(error) | Refused::Profile(error)) => {
            return vec![failed("configuration", &error)];
        }
        Err(Refused::Workspace(error)) => return vec![failed("workspace", &error)],
    };
    let references = admitted.check_run().err();
    let Admitted { gate, chat, .. } = admitted;
    let name = chat.name().to_owned();
    let stack = chat.stack;
    let workspace = match Workspace::open(
        &options.workspace,
        &gate,
        &options.config_home,
        builder_tools::WorkspacePolicy::of(stack.config()),
    ) {
        Ok(workspace) => workspace,
        Err(error) => return vec![failed("workspace", &error)],
    };
    static_checks(StaticChecks {
        references: references.as_ref(),
        profile_name: &name,
        workspace: &workspace,
        config_home: &options.config_home,
        connect_mcp: false,
    })
    .await
    .checks
    .into_iter()
    // The base URL can carry credentials and the host's storage path is the
    // host's business: the browser gets the checks' safe `detail` only.
    .filter(|check| check.name != "endpoint")
    .collect()
}

async fn diagnostics(State(shared): State<Arc<Shared>>) -> Response {
    // Loading the config, opening the workspace and scanning for skills read
    // the disk, so they run on the blocking pool, not an async worker.
    let handle = tokio::runtime::Handle::current();
    let worker = shared.clone();
    let checks = tokio::task::spawn_blocking(move || handle.block_on(checks(&worker))).await;
    let Ok(mut checks) = checks else {
        return super::auth::problem(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Diagnostics worker failed",
        );
    };
    checks.extend(idle_schedules(&shared).await);
    // The host's own paths are its business: show them relative or as `~`.
    for check in &mut checks {
        check.detail = shared.paths.scrub(&check.detail);
    }
    Json(json!({"checks": checks})).into_response()
}
