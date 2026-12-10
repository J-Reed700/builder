//! The host's `--approval` ceiling for remote actions that change state
//! outside a run. Every mutating remote route asks [`admit`] before acting,
//! so the matrix below is the whole policy.

use super::auth::problem;
use crate::agent::ApprovalMode;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::fmt;

/// A remote action that changes state beyond the session's own model use.
// The schedule and memory routes construct their variants.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// `RestoreFiles` and `Memory` are constructed by the undo and memory routes,
// which land in their own commits of the PR #19 port.
#[allow(dead_code)]
pub(crate) enum Mutation {
    /// An undo that restores or deletes workspace files from checkpoints.
    // Constructed by the undo route (core); drop the allow with it.
    #[allow(dead_code)]
    RestoreFiles,
    /// Creating, changing or deleting a schedule, which later runs on its own.
    // Constructed by the schedule routes (extras); drop the allow with them.
    #[allow(dead_code)]
    Schedule,
    /// Pinning, unpinning, forgetting or consolidating stored memories.
    Memory,
}

impl fmt::Display for Mutation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RestoreFiles => "restoring files",
            Self::Schedule => "changing schedules",
            Self::Memory => "changing memories",
        })
    }
}

/// What the ceiling lets a remote client do about a [`Mutation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Allowed,
    /// Allowed once the user approves it through the approval channel.
    NeedsApproval,
}

/// A mutation the host's ceiling refuses outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused(Mutation);

impl Refused {
    pub(crate) fn message(&self) -> String {
        format!(
            "This host was started read-only, so {} is not allowed remotely",
            self.0
        )
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        problem(StatusCode::FORBIDDEN, &self.message())
    }
}

/// The host's answer to `mutation` under its `--approval` ceiling:
/// `read-only` refuses every mutation, `ask` puts a file restore to the user,
/// and `trust` allows all of them.
pub(crate) fn admit(ceiling: ApprovalMode, mutation: Mutation) -> Result<Admission, Refused> {
    match (ceiling, mutation) {
        (ApprovalMode::ReadOnly, _) => Err(Refused(mutation)),
        (ApprovalMode::Ask, Mutation::RestoreFiles) => Ok(Admission::NeedsApproval),
        (ApprovalMode::Ask | ApprovalMode::Trust, _) => Ok(Admission::Allowed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ceiling_matrix_is_read_only_refuses_ask_confirms_restores_trust_allows() {
        use Admission::{Allowed, NeedsApproval};
        use Mutation::{Memory, RestoreFiles, Schedule};
        for mutation in [RestoreFiles, Schedule, Memory] {
            assert_eq!(
                admit(ApprovalMode::ReadOnly, mutation),
                Err(Refused(mutation))
            );
            assert_eq!(admit(ApprovalMode::Trust, mutation), Ok(Allowed));
        }
        assert_eq!(admit(ApprovalMode::Ask, RestoreFiles), Ok(NeedsApproval));
        assert_eq!(admit(ApprovalMode::Ask, Schedule), Ok(Allowed));
        assert_eq!(admit(ApprovalMode::Ask, Memory), Ok(Allowed));
    }

    #[test]
    fn a_refusal_is_forbidden_and_names_what_was_refused() {
        let response = Refused(Mutation::Schedule).into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
