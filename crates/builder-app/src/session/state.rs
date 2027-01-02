//! What a session keeps beside its journal so that the next process, or the
//! next run of a remote chat, takes up where it left off: where its routing
//! stands, the approval mode it runs in, and the file contents its model has
//! seen. Without them a resumed session would plan again on the planner,
//! forget a review it was in, run looser than it was left, and refuse to edit
//! a file its model read a moment before the restart.

use crate::agent::{ApprovalMode, MacroPhaseRouter, RoutingRecord};
use anyhow::Result;
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::routing::RoutingRepository;
use builder_core::domain::session::{JournalRepository, SessionApproval, SessionStateRepository};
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
    ///
    /// A session saved before its routing was kept has none: one whose
    /// journal shows its implementation started resumes implementing
    /// ([`MacroPhaseRouter::restore_implementing`]) rather than planning
    /// again on the planner.
    pub fn restore(
        store: &(
             impl RoutingRepository + SessionStateRepository + JournalRepository + ExecutionRepository
         ),
        session: &str,
        router: &mut MacroPhaseRouter,
        workspace: &Workspace,
    ) -> Result<Self> {
        let routing = store.routing(session)?;
        match &routing {
            Some(saved) => router.restore(saved),
            None if crate::agent::implementation_started(
                &store.history_messages(session)?,
                &store.tool_outcomes(session)?,
            ) =>
            {
                router.restore_implementing();
            }
            None => {}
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

    /// Save the routing if it changed since the last save.
    pub fn save_routing(
        &mut self,
        store: &mut impl RoutingRepository,
        session: &str,
        router: &MacroPhaseRouter,
    ) -> Result<()> {
        let routing = router.record();
        if self.routing.as_ref() != Some(&routing) {
            store.save_routing(session, &routing)?;
            self.routing = Some(routing);
        }
        Ok(())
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
        self.save_routing(store, session, router)?;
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
    use crate::agent::MacroPhase;
    use builder_config::{Profile, RoleRouting, RoleTarget};
    use builder_core::domain::execution::ToolOutcome;
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    use builder_core::domain::session::SessionRepository;
    use builder_store::Store;

    fn saved(mode: ApprovalMode, locked: bool) -> Option<SessionApproval> {
        Some(SessionApproval { mode, locked })
    }

    /// A router on a profile that plans on one model and implements on
    /// another.
    fn planning_router() -> MacroPhaseRouter {
        let model = |name: &str| {
            Some(RoleTarget {
                profile: None,
                model: Some(name.into()),
            })
        };
        let profile = Profile {
            model: "planner".into(),
            routing: RoleRouting {
                planner: model("planner"),
                implementer: model("implementer"),
                ..RoleRouting::default()
            },
            ..Profile::default()
        };
        let profiles = [("local".to_owned(), profile.clone())].into();
        MacroPhaseRouter::new("local".into(), profile, profiles)
    }

    /// Record a call of `tool` that ended with `outcome`, as a run does.
    fn ran(store: &mut Store, session: &str, tool: &str, arguments: &str, outcome: ToolOutcome) {
        let id = format!("call-{tool}");
        let mut call = Message::text(Role::Assistant, "");
        call.tool_calls.push(ToolCall {
            id: id.clone(),
            kind: "function".into(),
            function: Function {
                name: tool.into(),
                arguments: arguments.into(),
            },
        });
        store.append(session, &call).unwrap();
        assert!(store.claim_tool(session, &id).unwrap());
        store
            .complete_tool_with_outcome(session, &id, "done", outcome)
            .unwrap();
        store
            .append(session, &Message::text(Role::User, "next"))
            .unwrap();
    }

    #[test]
    fn a_session_saved_before_its_routing_was_kept_resumes_as_its_journal_shows() {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(root.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let resumed = |store: &Store, session: &str| {
            let mut router = planning_router();
            SavedState::restore(store, session, &mut router, &workspace).unwrap();
            router.phase()
        };

        // Only reads: it was still planning.
        let reading = store
            .create("look around", "local", root.path(), "system")
            .unwrap();
        ran(
            &mut store,
            &reading,
            "read_file",
            r#"{"path":"a.rs"}"#,
            ToolOutcome::Succeeded,
        );
        assert_eq!(resumed(&store, &reading), MacroPhase::Plan);

        // A file changed, then the user spoke again: it was implementing.
        let editing = store
            .create("change it", "local", root.path(), "system")
            .unwrap();
        ran(
            &mut store,
            &editing,
            "edit_file",
            r#"{"path":"a.rs","old":"a","new":"b"}"#,
            ToolOutcome::Changed,
        );
        assert_eq!(resumed(&store, &editing), MacroPhase::Implement);

        // A todo list, even one finished: likewise.
        let listed = store
            .create("plan it", "local", root.path(), "system")
            .unwrap();
        ran(
            &mut store,
            &listed,
            "todo_write",
            r#"{"todos":[{"content":"Do it","status":"completed"}]}"#,
            ToolOutcome::Succeeded,
        );
        assert_eq!(resumed(&store, &listed), MacroPhase::Implement);

        // A saved record wins over the journal.
        let mut router = planning_router();
        router.restore(&RoutingRecord {
            home: None,
            phase: MacroPhase::Plan,
            plan_mode: true,
            escalated: false,
            reviewing: false,
            review_profile: None,
            role_pending: false,
            stall_handoff: 0,
            workflow: None,
            ..RoutingRecord::default()
        });
        store.save_routing(&editing, &router.record()).unwrap();
        assert_eq!(resumed(&store, &editing), MacroPhase::Plan);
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
