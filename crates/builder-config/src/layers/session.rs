//! What a session brings to the stack: its saved overrides, the flags it was
//! typed with and the endpoint they were typed for, the check a switch must
//! pass, and what a switch dropped.

use super::{Resolved, Stack};
use crate::{Profile, ProfileOverrides};
use anyhow::Result;
use std::fmt;
use std::sync::{Arc, Mutex};

/// What the session runs on top of its profile: its own overrides and this
/// invocation's flags. [`Admission`] resolves a target with them, through the
/// same derivation a switch uses, so what is proposed and what is adopted
/// cannot disagree.
#[derive(Debug, Clone, Default)]
pub struct SessionInputs {
    pub overrides: ProfileOverrides,
    pub flags: TypedFlags,
}

/// This invocation's flags with the endpoint they were typed for. A move to
/// another endpoint keeps only the portable ones
/// ([`ProfileOverrides::retain_portable`]), and the rest apply again when the
/// session returns to the endpoint they were typed for.
#[derive(Debug, Clone, Default)]
pub struct TypedFlags {
    pub flags: ProfileOverrides,
    /// [`Stack::endpoint_id`] of the stack they were typed for; empty means
    /// the stack that asks.
    pub on: String,
}

impl TypedFlags {
    /// `flags` as typed for `stack`'s selected profile.
    pub fn for_stack(flags: ProfileOverrides, stack: &Stack) -> Self {
        Self {
            flags,
            on: stack.endpoint_id(),
        }
    }

    /// The flags that apply on the endpoint `here` identifies
    /// ([`endpoint_id`]): all of them on the one they were typed for, anywhere
    /// else only the portable ones, with the keys left out. Flags that name no
    /// endpoint were typed for `asking`'s.
    ///
    /// # Errors
    /// A key that cannot be reset.
    pub fn applied_on(&self, here: &str, asking: &str) -> Result<(ProfileOverrides, Vec<String>)> {
        let typed_for = if self.on.is_empty() { asking } else { &self.on };
        let mut flags = self.flags.clone();
        let dropped = if here == typed_for {
            Vec::new()
        } else {
            flags.retain_portable()?
        };
        Ok((flags, dropped))
    }
}

/// What identifies the endpoint profile `name` selects: its name, server URL
/// and protocol, the same three the router compares.
#[must_use]
pub fn endpoint_id(name: &str, profile: &Profile) -> String {
    format!("{name} {}", profile.endpoint_key())
}

impl SessionInputs {
    /// A fixed copy for a run that has no session to change them.
    pub fn fixed(overrides: &ProfileOverrides, flags: &ProfileOverrides) -> Arc<Mutex<Self>> {
        Self::shared(
            overrides,
            TypedFlags {
                flags: flags.clone(),
                on: String::new(),
            },
        )
    }

    /// What the shared inputs hold now.
    pub fn read(shared: &Mutex<Self>) -> Self {
        shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Inputs a session keeps up to date.
    pub fn shared(overrides: &ProfileOverrides, flags: TypedFlags) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            overrides: overrides.clone(),
            flags,
        }))
    }
}

type AdmissionCheck = dyn Fn(&str, &Profile, bool) -> Result<()> + Send + Sync;

/// What a move to another profile is allowed to start ([`Stack::admission`]).
#[derive(Clone)]
pub struct Admission(Arc<AdmissionCheck>);

impl Admission {
    /// An admission that asks `check` with the target's profile name, the
    /// target as the router would run it and whether it is on the endpoint the
    /// agent is on.
    pub fn new(check: impl Fn(&str, &Profile, bool) -> Result<()> + Send + Sync + 'static) -> Self {
        Self(Arc::new(check))
    }

    /// Whether a session may start on `profile`, named `name`.
    ///
    /// # Errors
    /// The reason the session would refuse it.
    pub fn check(&self, name: &str, profile: &Profile, same_endpoint: bool) -> Result<()> {
        (self.0)(name, profile, same_endpoint)
    }
}

impl fmt::Debug for Admission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Admission")
    }
}

/// A session on another profile, derived by [`Stack::switched_to`].
#[derive(Debug, Clone)]
pub struct Switched {
    pub stack: Stack,
    /// The flags that apply on the new profile.
    pub flags: ProfileOverrides,
    /// The flag keys that did not carry over, to tell the user.
    pub dropped: Vec<String>,
    pub resolved: Resolved,
}

impl Switched {
    /// The line that says which flags stopped applying on the new profile, or
    /// `None` when none did.
    pub fn dropped_notice(&self, profile: &str) -> Option<String> {
        dropped_flags_notice(profile, &self.dropped)
    }
}

/// `Flags for another endpoint no longer apply on 'cloud': base_url, model`.
pub fn dropped_flags_notice(profile: &str, keys: &[String]) -> Option<String> {
    (!keys.is_empty()).then(|| {
        format!(
            "Flags set for another endpoint no longer apply on '{profile}': {}",
            keys.join(", ")
        )
    })
}
