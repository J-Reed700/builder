//! Remote catalog: workspace/folder scoping, read-only session/profile/model
//! queries, and chat management mutations.

mod mutations;
mod queries;
mod scoping;

#[cfg(test)]
mod tests;

use super::Shared;
use axum::{Router, routing::get};
use std::sync::Arc;

pub(super) use queries::{HistoryQuery, enriched_history_page};
pub(super) use scoping::{
    FolderError, chat_folder, folder_name, lies_within, resolve_chat_folder, scoped_session,
};

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/sessions", get(queries::sessions))
        .route("/api/sessions/{id}/messages", get(queries::history))
        .route(
            "/api/sessions/{id}",
            get(queries::chat_info).post(mutations::manage_chat),
        )
        .route("/api/sessions/{id}/routing", get(queries::routing))
        .route("/api/profiles", get(queries::profiles))
        .route("/api/models", get(queries::models))
        .route("/api/override-schema", get(queries::override_schema))
        .route("/api/folders", get(scoping::folders))
}
