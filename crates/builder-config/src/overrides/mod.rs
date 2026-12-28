//! Pure, zero-I/O runtime settings override layer for [`crate::Profile`].
//!
//! Tracks session-local mutations in a strongly-typed [`ProfilePatch`] backed
//! by a single declarative `FIELD_SPECS` descriptor table, supports explicit
//! `unset` semantics so server defaults override pinned config values, and
//! delegates field validation directly to [`crate::Profile::validate`].

mod apply;
mod describe;
mod fields;
mod parsers;
mod patch;
mod resolve;
#[cfg(test)]
mod tests;

pub use describe::{
    DisplayedKeys, describe_override, describe_profile_setting, displayed_keys, supported_keys,
};
pub use patch::{FieldPatch, ProfilePatch};
pub(super) use resolve::OverrideLayer;
pub use resolve::{OverrideAction, ProfileOverrides, ROUTING_KEYS, ROUTING_ROLES};
