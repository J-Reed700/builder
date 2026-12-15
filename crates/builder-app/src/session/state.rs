//! What a session keeps beside its journal so that the next process, or the
//! next run of a remote chat, takes up where it left off: where its routing
//! stands, the approval mode it runs in, and the file contents its model has
//! seen. Without them a resumed session would plan again on the planner,
//! forget a review it was in, run looser than it was left, and refuse to edit
//! a file its model read a moment before the restart.

use crate::agent::{ApprovalMode, MacroPhaseRouter, RoutingRecord};
use anyhow::Result;
use builder_core::domain::routing::RoutingRepository;
use builder_core::domain::session::{SessionApproval, SessionStateRepository};
use builder_tools::Workspace;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The approval mode a starting session runs in, and what to tell the user
/// about it.
#[derive(Debug, PartialEq, Eq)]
pub struct StartingApproval {
    pub approval: SessionApproval,
    pub notice: Option<String>,
}

/// The approval mode a session starts in: the one typed on the command line,
/// else the one it was left in. A typed `--approval read-only` locks the
/// session read-only. A session left read-only stays read-only, locked if it
/// was; one left in ask resumes in ask. Trust is never resumed unasked: a
/// session left trusting resumes asking, and says so.
pub fn starting_approval(
    typed: Option<ApprovalMode>,
    saved: Option<SessionApproval>,
) -> StartingApproval {
    if let Some(mode) = typed {
        return StartingApproval {
            approval: SessionApproval {
                mode,
                locked: mode == ApprovalMode::ReadOnly,
            },
            notice: None,
        };
    }
    match saved {
        Some(SessionApproval {
            mode: ApprovalMode::Trust,
            ..
        }) => StartingApproval {
            approval: SessionApproval {
                mode: ApprovalMode::Ask,
                locked: false,
            },
            notice: Some(
                "This session was left in trust mode and resumes in ask; use /approval trust or --auto to trust it again.".to_owned(),
            ),
        },
        Some(saved) => StartingApproval {
            approval: saved,
            notice: saved.locked.then(|| {
                "This session was started read-only and stays read-only; resume it with --approval ask or trust to change that.".to_owned()
            }),
        },
        None => StartingApproval {
            approval: SessionApproval {
                mode: ApprovalMode::Ask,
                locked: false,
            },
            notice: None,
        },
    }
}

/// End the automated workflow saved with a chat's routing: the turn it drove
/// was cancelled or taken back.
pub fn end_stored_workflow(store: &mut impl RoutingRepository, session: &str) -> Result<()> {
    if let Some(mut record) = store.routing(session)?
        && record.workflow.is_some()
    {
        record.workflow = None;
        store.save_routing(session, &record)?;
    }
    Ok(())
}

/// What a session last saved of its state, so it writes again only on a
/// change.
#[derive(Debug, Default)]
pub struct SavedState {
    routing: Option<RoutingRecord>,
    approval: Option<SessionApproval>,
    observed: Option<BTreeMap<PathBuf, String>>,
}

impl SavedState {
    /// Read the session's routing and the file contents its model has seen
    /// back into `router` and `workspace`. Call before the session's first
    /// round, on a router that has not routed yet.
    pub fn restore(
        store: &(impl RoutingRepository + SessionStateRepository),
        session: &str,
        router: &mut MacroPhaseRouter,
        workspace: &Workspace,
    ) -> Result<Self> {
        let routing = store.routing(session)?;
        if let Some(saved) = &routing {
            router.restore(saved);
        }
        let observed = store.observed(session)?;
        workspace.restore_observed(observed.clone());
        Ok(Self {
            routing,
            approval: store.approval(session)?,
            observed: Some(observed),
        })
    }

    /// The conversation was cleared, and its saved routing and seen files with
    /// it: the next save writes them, whatever they are.
    pub fn cleared(&mut self) {
        self.routing = None;
        self.observed = None;
    }

    /// Save what changed since the last save. `approval` is `None` where the
    /// session's mode is not its own to keep (a remote run's is the
    /// request's).
    pub fn save(
        &mut self,
        store: &mut (impl RoutingRepository + SessionStateRepository),
        session: &str,
        router: &MacroPhaseRouter,
        workspace: &Workspace,
        approval: Option<SessionApproval>,
    ) -> Result<()> {
        let routing = router.record();
        if self.routing.as_ref() != Some(&routing) {
            store.save_routing(session, &routing)?;
            self.routing = Some(routing);
        }
        if let Some(approval) = approval
            && self.approval != Some(approval)
        {
            store.save_approval(session, &approval)?;
            self.approval = Some(approval);
        }
        let observed = workspace.observed();
        if self.observed.as_ref() != Some(&observed) {
            store.save_observed(session, &observed)?;
            self.observed = Some(observed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(mode: ApprovalMode, locked: bool) -> Option<SessionApproval> {
        Some(SessionApproval { mode, locked })
    }

    #[test]
    fn a_typed_mode_wins_and_read_only_locks() {
        let started = starting_approval(
            Some(ApprovalMode::ReadOnly),
            saved(ApprovalMode::Trust, false),
        );
        assert_eq!(
            started.approval,
            SessionApproval {
                mode: ApprovalMode::ReadOnly,
                locked: true
            }
        );
        let started =
            starting_approval(Some(ApprovalMode::Ask), saved(ApprovalMode::ReadOnly, true));
        assert_eq!(
            started.approval,
            SessionApproval {
                mode: ApprovalMode::Ask,
                locked: false
            }
        );
    }

    #[test]
    fn a_resumed_session_keeps_read_only_and_never_resumes_trust() {
        let locked = starting_approval(None, saved(ApprovalMode::ReadOnly, true));
        assert_eq!(
            locked.approval,
            SessionApproval {
                mode: ApprovalMode::ReadOnly,
                locked: true
            }
        );
        assert!(locked.notice.is_some());
        let chosen = starting_approval(None, saved(ApprovalMode::ReadOnly, false));
        assert_eq!(
            chosen.approval,
            SessionApproval {
                mode: ApprovalMode::ReadOnly,
                locked: false
            }
        );
        let trusted = starting_approval(None, saved(ApprovalMode::Trust, false));
        assert_eq!(
            trusted.approval,
            SessionApproval {
                mode: ApprovalMode::Ask,
                locked: false
            }
        );
        assert!(trusted.notice.is_some());
        let fresh = starting_approval(None, None);
        assert_eq!(
            fresh.approval,
            SessionApproval {
                mode: ApprovalMode::Ask,
                locked: false
            }
        );
    }
}
