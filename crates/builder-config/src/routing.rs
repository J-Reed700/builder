//! Role routing: which profile and model each role (planner, implementer,
//! reviewer, small, fallback) runs on.

use crate::Profile;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelRole {
    Chat,
    Edit,
    Apply,
    Embed,
    Autocomplete,
    Rerank,
}

/// Target profile and/or model for a macro-phase orchestration role.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoleTarget {
    /// Optional profile name from `config.profiles` (e.g. `"claude"` for cloud escalation).
    /// When `None`, stays on the active profile's endpoint and switches only `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Optional model override for this role. When `None` and `profile` is set,
    /// uses that target profile's configured `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl RoleTarget {
    pub fn is_empty(&self) -> bool {
        self.profile.is_none() && self.model.is_none()
    }

    /// Read the text form [`fmt::Display`] writes: `model`, `profile/model`
    /// or `profile/` (that profile's own model). Only the first `/` splits, so
    /// `profile/vendor/model` keeps its model id whole.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(!text.is_empty(), "A target cannot be empty");
        let target = match text.split_once('/') {
            Some((profile, model)) => {
                let (profile, model) = (profile.trim(), model.trim());
                ensure!(
                    !profile.is_empty(),
                    "The profile before '/' in a target cannot be empty"
                );
                Self {
                    profile: Some(profile.to_owned()),
                    model: (!model.is_empty()).then(|| model.to_owned()),
                }
            }
            None => Self {
                profile: None,
                model: Some(text.to_owned()),
            },
        };
        Ok(target)
    }

    /// The profile this target names, as a run would use it: the profile
    /// `home_name` (which is `home`, as the caller holds it) when the target
    /// names none, else the named one from `profiles`, with the target's model
    /// laid over it. The one place a target becomes a profile, for routing
    /// roles, fallbacks and the utility target alike. The result is validated
    /// and must be able to chat.
    pub fn resolve(
        &self,
        home_name: &str,
        home: &Profile,
        profiles: &BTreeMap<String, Profile>,
    ) -> Result<(String, Profile)> {
        let name = self.profile.as_deref().unwrap_or(home_name);
        let mut profile = if name == home_name {
            home.clone()
        } else {
            profiles
                .get(name)
                .cloned()
                .with_context(|| format!("Target profile '{name}' does not exist in config"))?
        };
        // A model named here runs with its own settings (its window, output
        // budget and sampling in `models`), as a model chosen any other way.
        if let Some(model) = &self.model {
            profile = profile.effective_for_model(model);
        }
        profile
            .validate_effective()
            .with_context(|| format!("Target '{self}'"))?;
        ensure!(
            profile.supports_chat(),
            "Target profile '{name}' does not support chat"
        );
        Ok((name.to_owned(), profile))
    }

    pub fn validate(&self, role_name: &str) -> Result<()> {
        ensure!(
            !self.is_empty(),
            "routing.{role_name} must specify at least one of profile or model"
        );
        if let Some(profile) = &self.profile {
            ensure!(
                !profile.trim().is_empty(),
                "routing.{role_name}.profile cannot be empty"
            );
        }
        if let Some(model) = &self.model {
            ensure!(
                !model.trim().is_empty(),
                "routing.{role_name}.model cannot be empty"
            );
        }
        Ok(())
    }
}

impl fmt::Display for RoleTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.profile, &self.model) {
            (Some(profile), Some(model)) => write!(f, "{profile}/{model}"),
            (Some(profile), None) => write!(f, "{profile}/"),
            (None, Some(model)) => f.write_str(model),
            (None, None) => Ok(()),
        }
    }
}

/// Default maximum Implement -> Review rework cycles during `/plan execute --auto`.
pub const DEFAULT_MAX_REVIEW_CYCLES: u8 = 3;
/// Upper bound on `routing.max_review_cycles`.
pub const MAX_REVIEW_CYCLES_LIMIT: u8 = 10;

fn default_max_review_cycles() -> u8 {
    DEFAULT_MAX_REVIEW_CYCLES
}

fn is_default_max_review_cycles(value: &u8) -> bool {
    *value == DEFAULT_MAX_REVIEW_CYCLES
}

/// Optional swap-minimizing macro-phase routing configuration for a [`Profile`].
///
/// Existing configs without `[profiles.<name>.routing]` default to empty and
/// preserve single-model behavior identically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoleRouting {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner: Option<RoleTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implementer: Option<RoleTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<RoleTarget>,
    /// Where utility calls (compaction, memory extraction, titles) go. Unlike
    /// the three roles above this is not a phase of the run: routing never
    /// moves the session to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small: Option<RoleTarget>,
    /// Automatically escalate to `reviewer` (typically a cloud profile, which
    /// leaves the local model loaded) when repeated stall recovery triggers.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub escalate_on_stall: bool,
    /// Maximum automated Implement <-> Review cycles for `/plan execute --auto`
    /// before returning remaining findings to the user (1..=10, default 3).
    #[serde(
        default = "default_max_review_cycles",
        skip_serializing_if = "is_default_max_review_cycles"
    )]
    pub max_review_cycles: u8,
}

impl Default for RoleRouting {
    fn default() -> Self {
        Self {
            planner: None,
            implementer: None,
            reviewer: None,
            small: None,
            escalate_on_stall: false,
            max_review_cycles: DEFAULT_MAX_REVIEW_CYCLES,
        }
    }
}

impl RoleRouting {
    /// The target of the role named in [`ROUTING_ROLES`].
    pub fn target(&self, role: &str) -> Option<&RoleTarget> {
        match role {
            "planner" => self.planner.as_ref(),
            "implementer" => self.implementer.as_ref(),
            "reviewer" => self.reviewer.as_ref(),
            "small" => self.small.as_ref(),
            _ => None,
        }
    }
    /// Take the setting `key`, one of [`ROUTING_KEYS`], from `other`.
    ///
    /// [`ROUTING_KEYS`]: crate::ROUTING_KEYS
    pub fn copy_setting(&mut self, key: &str, other: &Self) {
        match key {
            "routing.planner" => self.planner.clone_from(&other.planner),
            "routing.implementer" => self.implementer.clone_from(&other.implementer),
            "routing.reviewer" => self.reviewer.clone_from(&other.reviewer),
            "routing.small" => self.small.clone_from(&other.small),
            "routing.escalate_on_stall" => self.escalate_on_stall = other.escalate_on_stall,
            "routing.max_review_cycles" => self.max_review_cycles = other.max_review_cycles,
            _ => {}
        }
    }

    pub fn is_empty(&self) -> bool {
        self.planner.is_none()
            && self.implementer.is_none()
            && self.reviewer.is_none()
            && self.small.is_none()
            && !self.escalate_on_stall
            && self.max_review_cycles == DEFAULT_MAX_REVIEW_CYCLES
    }

    /// Whether any macro phase is routed. `small` is not a phase.
    pub fn is_configured(&self) -> bool {
        self.planner.is_some() || self.implementer.is_some() || self.reviewer.is_some()
    }

    /// The configured targets with their role names, in role order.
    pub fn targets(&self) -> impl Iterator<Item = (&'static str, &RoleTarget)> {
        [
            ("planner", &self.planner),
            ("implementer", &self.implementer),
            ("reviewer", &self.reviewer),
            ("small", &self.small),
        ]
        .into_iter()
        .filter_map(|(role, target)| target.as_ref().map(|target| (role, target)))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_REVIEW_CYCLES_LIMIT).contains(&self.max_review_cycles),
            "routing.max_review_cycles must be between 1 and {MAX_REVIEW_CYCLES_LIMIT}"
        );
        self.targets()
            .try_for_each(|(role, target)| target.validate(role))
    }
}
