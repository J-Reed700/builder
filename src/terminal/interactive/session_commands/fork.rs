//! `/fork [title]`: branch the current session into a new independent session
//! and switch the active chat onto the fork without mutating the parent.

use anyhow::Result;
use builder::terminal::ui;
use builder_app::{agent::Agent, session};
use builder_core::domain::session::SessionLocks;
use builder_provider::Endpoint;
use builder_store::{SessionGuard, Store};

/// Fork the active conversation into a new session, lock the fork, and switch
/// `agent` onto the new session ID. Returns the newly acquired [`SessionGuard`]
/// so the caller keeps the forked session locked until exit.
pub(in crate::interactive) fn handle_fork_command(
    args: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<SessionGuard> {
    let title = args.trim();
    let custom_title = (!title.is_empty()).then_some(title);
    let forked = state.fork(store, agent, None, custom_title)?;
    let guard = store.lock(&forked.child_id)?;
    agent.session = forked.child_id.clone();
    if let Some(utility) = agent.utility.as_deref_mut() {
        utility.session = forked.child_id.clone();
    }
    agent.clear_mask_watermark();
    ui::say(&format!(
        "Forked session {} → {} ({}, {} messages). Continuing in the forked session.",
        ui::short_id(&forked.parent_id),
        ui::short_id(&forked.child_id),
        ui::safe(&forked.title),
        forked.messages_copied
    ));
    Ok(guard)
}
