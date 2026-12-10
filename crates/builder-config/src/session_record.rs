//! The port for a session's profile record. It lives with the config types it
//! carries, so the domain's ports stay free of configuration.
use super::{Profile, ProfileOverrides};
use anyhow::Result;

/// Where a session's profile, the server that profile points at, and the
/// session's own overrides are kept, as one record.
pub trait SessionProfileRepository {
    /// Save a session's profile with the overrides that belong to it, as one
    /// change: `builder resume` finds either the old profile with its old
    /// overrides or the new profile with the new ones, never one profile with
    /// the other's overrides. Every write names the profile, so an override
    /// cannot be stored against one the session has left. Only the session's
    /// own overrides are saved (see [`ProfileOverrides`]).
    ///
    /// `endpoint` is the server the profile points at ([`Profile::endpoint_key`]); a
    /// resume compares it with the profile as the config has it then.
    fn save_session_profile(
        &mut self,
        id: &str,
        profile: &str,
        endpoint: &str,
        overrides: &ProfileOverrides,
    ) -> Result<()>;

    /// Load persisted runtime overrides for a session against the profile they
    /// will apply to, or empty defaults if none. An override that no longer
    /// validates is dropped, not fatal: the second value describes each one so
    /// the caller can tell the user.
    fn session_overrides(
        &self,
        id: &str,
        base: &Profile,
    ) -> Result<(ProfileOverrides, Vec<String>)>;
}
