//! The host's `--approval` ceiling for remote actions that change what the
//! host does or keeps outside a chat: workspace files restored by an undo,
//! schedules, and stored memories. Those routes ask [`admit`] before acting,
//! so the matrix below is the whole policy.
//!
//! The ceiling gates workspace, schedule and memory mutation only. It does not
//! gate a chat's own state: renaming, archiving, cancelling or rewinding it,
//! changing its overrides, or moving it to another configured profile with
//! `switch_profile` or `escalate`. Those touch no workspace file; a profile
//! move can send later chat content to another endpoint the user configured,
//! but never to one the user did not (a start still passes `Config::check_run`).
//! Under `read-only` they stay available.

use super::auth::problem;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use builder_app::agent::ApprovalMode;
use builder_core::domain::schedule::Access;
use std::fmt;

/// A remote action that changes state beyond the session's own model use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mutation {
    /// An undo that restores or deletes workspace files from checkpoints.
    RestoreFiles,
    /// Discarding uncommitted changes to a single workspace file.
    DiscardChanges,
    /// Creating, changing or deleting a schedule, which later runs on its own.
    Schedule,
    /// Pinning, unpinning, forgetting or consolidating stored memories, or
    /// removing stale ones.
    Memory,
    /// Resuming a schedule whose own access is `trust`: it would run unattended
    /// with every tool authorized, which only a `trust` host may allow.
    TrustSchedule,
}

impl fmt::Display for Mutation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RestoreFiles => "restoring files",
            Self::DiscardChanges => "discarding workspace changes",
            Self::Schedule => "changing schedules",
            Self::Memory => "changing memories",
            Self::TrustSchedule => "resuming a schedule that runs with every tool authorized",
        })
    }
}

/// What the ceiling lets a remote client do about a [`Mutation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Allowed,
    /// The request must repeat with `confirm: true`. This is a guard against a
    /// mis-click in the browser, not a security boundary: whoever holds the
    /// token is the user, and can send `confirm` in the first request. A real
    /// boundary would need the host operator's approval in the terminal.
    NeedsApproval,
}

/// A mutation the host's ceiling refuses outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused(Mutation);

impl Refused {
    pub(crate) fn message(&self) -> String {
        match self.0 {
            Mutation::TrustSchedule => format!(
                "This host's --approval ceiling is below trust, so {} is not allowed remotely",
                self.0
            ),
            _ => format!(
                "This host was started read-only, so {} is not allowed remotely",
                self.0
            ),
        }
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

/// A schedule runs with its own access, whoever resumes it. A remote client
/// may never let one run with more authority than the host's ceiling: a
/// `trust` schedule needs a `trust` host. A `read-only` schedule is always
/// within any ceiling that admits [`Mutation::Schedule`].
pub(crate) fn admit_schedule(ceiling: ApprovalMode, access: Access) -> Result<(), Refused> {
    admit(ceiling, Mutation::Schedule)?;
    match (ceiling, access) {
        (ApprovalMode::Trust, _) | (_, Access::ReadOnly) => Ok(()),
        (_, Access::Trust) => Err(Refused(Mutation::TrustSchedule)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ceiling_matrix_is_read_only_refuses_ask_confirms_restores_trust_allows() {
        use Admission::{Allowed, NeedsApproval};
        use Mutation::{DiscardChanges, Memory, RestoreFiles, Schedule};
        for mutation in [RestoreFiles, DiscardChanges, Schedule, Memory] {
            assert_eq!(
                admit(ApprovalMode::ReadOnly, mutation),
                Err(Refused(mutation))
            );
            assert_eq!(admit(ApprovalMode::Trust, mutation), Ok(Allowed));
        }
        assert_eq!(admit(ApprovalMode::Ask, RestoreFiles), Ok(NeedsApproval));
        assert_eq!(admit(ApprovalMode::Ask, DiscardChanges), Ok(Allowed));
        assert_eq!(admit(ApprovalMode::Ask, Schedule), Ok(Allowed));
        assert_eq!(admit(ApprovalMode::Ask, Memory), Ok(Allowed));
    }

    #[test]
    fn a_schedule_never_runs_with_more_access_than_the_ceiling() {
        use Access::{ReadOnly, Trust};
        assert!(admit_schedule(ApprovalMode::Ask, ReadOnly).is_ok());
        assert!(admit_schedule(ApprovalMode::Ask, Trust).is_err());
        assert!(admit_schedule(ApprovalMode::Trust, Trust).is_ok());
        assert!(admit_schedule(ApprovalMode::ReadOnly, ReadOnly).is_err());
    }

    #[test]
    fn a_refusal_is_forbidden_and_names_what_was_refused() {
        let response = Refused(Mutation::Schedule).into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
