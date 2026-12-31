//! Layered override resolution, scope/portability classification, and wire
//! persistence for [`ProfileOverrides`].

use super::{
    ProfilePatch, describe_profile_setting,
    fields::{Scope, find_spec},
    parsers::canonicalize_key,
    supported_keys,
};
use crate::Profile;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::BTreeMap;

/// Canonical display/wire action for a single runtime override entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "value", rename_all = "snake_case")]
pub enum OverrideAction {
    /// Set the field to a validated canonical value.
    Set(String),
    /// Explicitly clear an optional field or `extra_body` entry.
    Unset,
}

/// Typed profile overrides that apply atomically onto a [`Profile`].
///
/// The session's own overrides are one [`ProfilePatch`]: the only state that is
/// edited, listed, serialized and persisted. Its `key -> action` entries, for
/// display and for the persisted `session_overrides` JSON rows, are derived
/// from it on demand, so the two can never disagree.
///
/// Two more patches sit around it and are never written anywhere: the values
/// a trusted project asks for ([`Self::with_project`]), which the session's
/// overrides win over, and this invocation's command-line flags
/// ([`Self::with_cli`]), which win over both. [`Self::apply_to`] is the one
/// place that orders them, after the profile's per-model entry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProfileOverrides {
    pub(super) patch: ProfilePatch,
    project: ProfilePatch,
    cli: ProfilePatch,
}

#[derive(Serialize, Deserialize)]
struct WireOverrides {
    entries: BTreeMap<String, OverrideAction>,
}

impl Serialize for ProfileOverrides {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        WireOverrides {
            entries: self.patch.to_entries(),
        }
        .serialize(s)
    }
}

/// A layer of [`ProfileOverrides`] above the profile, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverrideLayer {
    Project,
    Session,
    Cli,
}

/// The routing roles, in the order the role table lists them.
pub const ROUTING_ROLES: [&str; 4] = ["planner", "implementer", "reviewer", "small"];

/// Every `routing.*` key. A remote client may set them despite their
/// Destination scope: the one explicit exception in
/// [`ProfileOverrides::is_remotely_settable`].
pub const ROUTING_KEYS: [&str; 6] = [
    "routing.planner",
    "routing.implementer",
    "routing.reviewer",
    "routing.small",
    "routing.escalate_on_stall",
    "routing.max_review_cycles",
];

impl ProfileOverrides {
    pub fn supported_keys() -> &'static [(&'static str, &'static str)] {
        supported_keys()
    }

    pub fn describe_profile_setting(profile: &Profile, key: &str) -> Option<String> {
        describe_profile_setting(profile, key)
    }

    /// The [`Scope`] of `key`, the one classification both questions below
    /// derive from. Request-body fields and credentials are destination
    /// settings, `pipeline.*` settings are the host's, and the rest are what
    /// their spec declares. `None` for a key that names nothing known.
    pub(super) fn scope_of(key: &str) -> Option<Scope> {
        let canonical = canonicalize_key(key).ok()?;
        match canonical.split_once('.') {
            Some(("extra_body" | "headers" | "env_headers", _)) => Some(Scope::Destination),
            Some(("pipeline", _)) => Some(Scope::Host),
            _ => match canonical.as_str() {
                "completion" => Some(Scope::Model),
                "extra_body" | "headers" | "env_headers" => Some(Scope::Destination),
                "pipeline" => Some(Scope::Host),
                _ => find_spec(&canonical).map(|spec| spec.scope),
            },
        }
    }

    /// Whether `key` describes one particular model or server (a
    /// [`Scope::Destination`] or [`Scope::Model`] key), so it must not reach a
    /// profile on another endpoint ([`Self::retain_portable`]). A key that
    /// names nothing known is treated as bound.
    pub fn is_endpoint_bound(key: &str) -> bool {
        Self::scope_of(key).is_none_or(|scope| scope != Scope::Host)
    }

    /// The canonical `routing.*` key `raw` names, by the same parsing
    /// [`Self::apply_assignments`] uses (so `routing .planner` and
    /// `Routing.Planner` are `routing.planner`), or `None` for any other key.
    pub fn routing_key(raw: &str) -> Option<&'static str> {
        let canonical = canonicalize_key(raw).ok()?;
        ROUTING_KEYS.iter().copied().find(|key| *key == canonical)
    }

    /// Whether a remote client may set `key` for its own chat: the settings
    /// that drive or tune a model, never one that changes where requests go or
    /// whose credentials or certificates they carry ([`Scope::Destination`]).
    /// A key that names nothing known is not settable. `model` is chosen
    /// through the model grammar, not here.
    /// Destination keys are always endpoint-bound; the model keys are bound
    /// too yet settable, so the two answers differ only for them.
    ///
    /// One named exception: the role routing keys ([`ROUTING_KEYS`]).
    /// A role target can only name a profile the user already configured,
    /// the same reach `switch_profile` gives a remote chat, and the router's
    /// admission still applies to it. Their scope stays Destination, which
    /// is what keeps them from following a flag to another endpoint.
    pub fn is_remotely_settable(key: &str) -> bool {
        if Self::routing_key(key).is_some() {
            return true;
        }
        Self::scope_of(key).is_some_and(|scope| scope != Scope::Destination)
    }

    /// Drop the session's overrides that describe one particular model or
    /// server ([`Self::is_endpoint_bound`]), keeping the ones about how the
    /// host drives any model: what a set of command-line flags keeps for a
    /// profile on another endpoint. The one filter every switch of profile
    /// uses, in the session and in a remote chat. Returns the keys it dropped,
    /// so the user can be told they stopped applying.
    pub fn retain_portable(&mut self) -> Result<Vec<String>> {
        let bound: Vec<String> = self
            .iter()
            .map(|(key, _)| key)
            .filter(|key| Self::is_endpoint_bound(key))
            .collect();
        for key in &bound {
            self.reset_key(key)?;
        }
        Ok(bound)
    }

    /// Drop [`Scope::Model`] overrides from the session patch (settings tuned
    /// for one particular model such as `model`, context/output budgets,
    /// reasoning, and sampling), keeping host and destination overrides intact.
    pub(crate) fn strip_model_overrides(&mut self) -> Result<()> {
        let model_keys: Vec<String> = self
            .iter()
            .map(|(key, _)| key)
            .filter(|key| Self::scope_of(key) == Some(Scope::Model))
            .collect();
        for key in &model_keys {
            self.reset_key(key)?;
        }
        Ok(())
    }

    /// Rebuild overrides persisted as wire JSON on top of `base`. This is the
    /// only way saved overrides are read back, and it never depends on the
    /// order the entries are stored in.
    ///
    /// Every entry is parsed on its own first; one whose key was renamed or
    /// removed, or whose value no longer parses, is dropped. The rest are then
    /// added to `base` until none more can be: each pass adds every remaining
    /// entry that keeps the effective profile valid, so entries that are only
    /// valid together (a larger context with a larger output budget) are all
    /// kept. Entries still unusable after that conflict with the current
    /// profile and are dropped. Returns what was kept and one message per
    /// dropped entry, and fails only when the JSON itself cannot be read.
    pub fn restore(json: &str, base: &Profile) -> Result<(Self, Vec<String>)> {
        let wire: WireOverrides =
            serde_json::from_str(json).context("Invalid saved session overrides")?;
        let mut dropped = Vec::new();
        let mut pending: Vec<(String, Self, String)> = Vec::new();
        for (key, action) in wire.entries {
            let mut entry = Self::default();
            match entry.apply_wire_entry(&key, action) {
                Ok(()) => pending.push((key, entry, String::new())),
                Err(error) => dropped.push(format!("{key}: {error:#}")),
            }
        }

        let mut restored = Self::default();
        loop {
            let before = pending.len();
            pending.retain_mut(|(_, entry, last_error)| {
                let mut candidate = restored.clone();
                candidate.merge_from(entry);
                match candidate.apply_to(base) {
                    Ok(_) => {
                        restored = candidate;
                        false
                    }
                    Err(error) => {
                        *last_error = format!("{error:#}");
                        true
                    }
                }
            });
            if pending.len() == before {
                break;
            }
        }
        dropped.extend(
            pending
                .into_iter()
                .map(|(key, _, error)| format!("{key}: {error}")),
        );
        Ok((restored, dropped))
    }

    /// Inspect the underlying strongly-typed [`ProfilePatch`].
    pub fn patch(&self) -> &ProfilePatch {
        &self.patch
    }

    /// Construct [`ProfileOverrides`] directly from a [`ProfilePatch`].
    pub fn from_patch(patch: ProfilePatch) -> Self {
        Self {
            patch,
            ..Self::default()
        }
    }

    pub fn merge_from(&mut self, other: &Self) {
        self.patch.merge_from(&other.patch);
    }

    pub fn clear(&mut self) {
        self.patch.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.patch.is_empty()
    }

    pub fn len(&self) -> usize {
        self.patch.len()
    }

    /// The override in force for `key`, from whichever layer wins: a command-line
    /// flag, else the session's own, else the project's.
    pub fn get(&self, key: &str) -> Option<OverrideAction> {
        let canonical = canonicalize_key(key).ok()?;
        [&self.cli, &self.patch, &self.project]
            .into_iter()
            .find_map(|patch| patch.entry(&canonical))
    }

    /// The session's own overrides as canonical key and action, in key order:
    /// what is saved with the session. The project's values and the
    /// command-line flags are not among them.
    pub fn iter(&self) -> impl Iterator<Item = (String, OverrideAction)> {
        self.patch.to_entries().into_iter()
    }

    /// Place the values a trusted project asks for beneath the session's own
    /// overrides. They are applied by [`Self::apply_to`] and nowhere else, so
    /// they are never saved and end with the project's file.
    pub fn with_project(mut self, project: &Self) -> Self {
        self.project = project.patch.clone();
        self
    }

    /// Place this invocation's command-line flags above the session's own
    /// overrides, where [`Self::apply_to`] applies them and nothing saves them.
    pub fn with_cli(mut self, cli: &Self) -> Self {
        self.cli = cli.patch.clone();
        self
    }

    /// Which layer sets each key: `(canonical key, layer)` for every project
    /// value, session override and flag, the highest layer last.
    pub(crate) fn layer_keys(&self) -> impl Iterator<Item = (String, OverrideLayer)> {
        [
            (OverrideLayer::Project, &self.project),
            (OverrideLayer::Session, &self.patch),
            (OverrideLayer::Cli, &self.cli),
        ]
        .into_iter()
        .flat_map(|(layer, patch)| patch.to_entries().into_keys().map(move |key| (key, layer)))
    }

    /// The profile a session runs: `base` with the per-model entry of the model
    /// it ends up on, then the project's values, the session's overrides and
    /// the command-line flags, each over the last, validated via
    /// [`Profile::validate`].
    pub fn apply_to(&self, base: &Profile) -> Result<Profile> {
        let model = [&self.cli, &self.patch, &self.project]
            .into_iter()
            .find_map(|patch| patch.model.as_deref())
            .unwrap_or(&base.model);
        let mut profile = base.effective_for_model(model);
        for patch in [&self.project, &self.patch, &self.cli] {
            patch.apply_onto(&mut profile)?;
        }
        profile.validate_effective()?;
        Ok(profile)
    }

    /// `profile` with the session's overrides written onto it as they would be
    /// saved in `config.toml`: no per-model entry, project values or flags,
    /// which are not part of a stored profile. Validated.
    pub fn apply_to_stored(&self, profile: &Profile) -> Result<Profile> {
        let mut stored = profile.clone();
        self.patch.apply_onto(&mut stored)?;
        stored.validate()?;
        Ok(stored)
    }
}
