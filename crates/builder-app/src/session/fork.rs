//! Session forking use case: persist the parent's current routing, approval,
//! observed files, and overrides, then clone the conversation into a new
//! independent session ID.

use super::Session;
use crate::agent::Agent;
use anyhow::Result;
use builder_config::SessionProfileRepository;
use builder_core::domain::{
    routing::RoutingRepository,
    session::{
        JournalRepository, SessionForkRepository, SessionRepository, SessionStateRepository,
        TurnRepository,
    },
};

/// Result of [`Session::fork`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkedSession {
    pub parent_id: String,
    pub child_id: String,
    pub title: String,
    pub messages_copied: usize,
}

impl Session {
    /// Save the parent session's current state and branch it into a brand-new
    /// session (optionally truncated to `up_to_seq` inclusive and/or given a
    /// custom `title`). Does not mutate the parent's conversation history.
    pub fn fork<P, S>(
        &mut self,
        store: &mut S,
        agent: &Agent<P>,
        up_to_seq: Option<i64>,
        title: Option<&str>,
    ) -> Result<ForkedSession>
    where
        S: SessionRepository
            + SessionForkRepository
            + SessionStateRepository
            + RoutingRepository
            + SessionProfileRepository
            + JournalRepository
            + TurnRepository,
    {
        self.save_record(store, &agent.session)?;
        self.save_state(store, agent)?;
        let child_id = store.fork_session_with_title(&agent.session, up_to_seq, title)?;
        crate::agent::undo::copy_to_fork(store, agent.workspace.root(), &agent.session, &child_id)?;
        let child = store.session(&child_id)?;
        let messages_copied = store.messages(&child_id)?.len();
        Ok(ForkedSession {
            parent_id: agent.session.clone(),
            child_id,
            title: child.title,
            messages_copied,
        })
    }
}
