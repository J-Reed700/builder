use crate::remote::{RemoteOptions, Shared, auth::problem};
use axum::{http::StatusCode, response::Response};
use builder_app::agent::ApprovalMode;
use builder_core::domain::session::{ChatListRepository, SessionRepository};
use builder_store::Store;

#[derive(Debug, PartialEq, Eq)]
pub(in crate::remote) enum ApprovalError {
    Unknown(builder_core::domain::session::UnknownApprovalMode),
    Escalation {
        requested: ApprovalMode,
        ceiling: ApprovalMode,
    },
}

impl ApprovalError {
    pub(in crate::remote) fn into_response(self) -> Response {
        match self {
            Self::Unknown(unknown) => problem(StatusCode::BAD_REQUEST, &unknown.to_string()),
            Self::Escalation { requested, ceiling } => problem(
                StatusCode::FORBIDDEN,
                &format!(
                    "Requested approval mode '{}' exceeds the host's configured '--approval {}' ceiling",
                    requested.name(),
                    ceiling.name()
                ),
            ),
        }
    }
}

/// The host's configured `--approval` mode is a hard ceiling: a request may
/// keep or tighten permissions (e.g. `trust -> ask -> read-only`), never
/// escalate above the host's configured mode.
pub(in crate::remote) fn run_approval(
    options: &RemoteOptions,
    requested: Option<&str>,
) -> std::result::Result<ApprovalMode, ApprovalError> {
    let mode = match requested {
        None => options.approval,
        Some(name) => name.parse().map_err(ApprovalError::Unknown)?,
    };
    builder_app::session::admit_approval(mode, Some(options.approval)).map_err(|above| {
        ApprovalError::Escalation {
            requested: above.requested,
            ceiling: above.ceiling,
        }
    })
}

/// Drops a chat's policy entry when the run ends, however it ends (finished,
/// failed or panicked), unless the policy holds a grant.
pub(in crate::remote) struct ForgetUngranted<'a> {
    pub(in crate::remote) shared: &'a Shared,
    pub(in crate::remote) session: &'a str,
}

impl Drop for ForgetUngranted<'_> {
    fn drop(&mut self) {
        self.shared.forget_ungranted(self.session);
    }
}

/// When a run ends, a chat that was deleted or archived keeps no grants, and a
/// chat without any needs no policy kept for it.
pub(super) fn settle_grants(shared: &Shared, store: &Store, session: &str) {
    let gone = store.session(session).is_err() || store.chat_archived(session).unwrap_or(false);
    if gone {
        shared.forget_grants(session);
    } else {
        shared.forget_ungranted(session);
    }
}
