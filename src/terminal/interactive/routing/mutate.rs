//! Applying, resetting, and persisting session routing overrides.
use super::view::print_table;
use anyhow::Result;
use builder_app::{agent::Agent, session};
use builder_config::ROUTING_KEYS;
use builder_provider::Endpoint;
use builder_store::Store;

/// Set or unset routing keys on the session, then show the table.
pub(super) async fn apply(
    set: &[String],
    unset: &[String],
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    change(set, unset, agent, store, state).await?;
    print_table(state);
    Ok(())
}

/// Set or unset routing keys on the session.
pub(super) async fn change(
    set: &[String],
    unset: &[String],
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let mut candidate = state.overrides().clone();
    for key in unset {
        candidate.unset_field(key)?;
    }
    candidate.apply_assignments(set)?;
    state
        .apply_override_candidate(candidate, agent, store)
        .await
}

/// Drop the session's routing overrides; false when there were none.
pub(super) async fn reset(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<bool> {
    let mut candidate = state.overrides().clone();
    let mut any = false;
    for key in ROUTING_KEYS {
        any |= candidate.reset_key(key)?;
    }
    if any {
        state
            .apply_override_candidate(candidate, agent, store)
            .await?;
    }
    Ok(any)
}

pub(super) enum Saved {
    /// The session set no routing.
    Nothing,
    /// Written, with the warning config.toml's update gave, if any.
    Written(Option<String>),
}

/// Write the session's routing overrides, and only those, to config.toml and
/// clear them from the session.
pub(super) async fn save(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<Saved> {
    let mut snapshot = state.overrides().clone();
    let others: Vec<String> = snapshot
        .iter()
        .map(|(key, _)| key)
        .filter(|key| !ROUTING_KEYS.contains(&key.as_str()))
        .collect();
    for key in &others {
        snapshot.reset_key(key)?;
    }
    if snapshot.is_empty() {
        return Ok(Saved::Nothing);
    }
    let warning = state.save_to_config(agent, store, snapshot).await?;
    Ok(Saved::Written(warning))
}

/// The routing keys the session set for itself.
pub(super) fn session_keys(state: &session::Session) -> Vec<String> {
    state
        .overrides()
        .iter()
        .map(|(key, _)| key)
        .filter(|key| ROUTING_KEYS.contains(&key.as_str()))
        .collect()
}
