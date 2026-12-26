//! Strongly-typed patch representation for a [`Profile`].
//!
//! Values are parsed and validated once on entry; [`ProfilePatch::apply_onto`]
//! assigns typed fields directly onto a [`Profile`] without string re-parsing.

use super::{
    OverrideAction, describe_override,
    fields::{FIELD_SPECS, Group, Header, find_spec},
};
use crate::{Api, Profile, ReasoningEffort, ReasoningHistory, RoleTarget, Secret};
use anyhow::Result;
use serde_json::Value;
use std::collections::BTreeMap;

/// Tri-state patch for an optional or clearable [`Profile`] field.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldPatch<T> {
    /// Explicitly set the field to a validated typed value.
    Set(T),
    /// Explicitly clear the field so server/config defaults take over.
    Unset,
}

/// Strongly-typed runtime patch for a [`Profile`].
///
/// Values are parsed and validated once on entry; [`super::ProfileOverrides::apply_to`]
/// assigns typed fields directly onto a cloned [`Profile`] without string re-parsing.
#[derive(Clone, Default, PartialEq)]
pub struct ProfilePatch {
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api: Option<Api>,
    pub stream: Option<bool>,
    pub stream_usage: Option<bool>,
    pub tools: Option<bool>,
    pub context_tokens: Option<FieldPatch<usize>>,
    pub max_output_tokens: Option<usize>,
    pub auto_compact: Option<bool>,
    pub compact_at_percent: Option<u8>,
    pub max_attempts: Option<u32>,
    pub connect_timeout_secs: Option<u64>,
    pub idle_timeout_secs: Option<u64>,
    pub request_timeout_secs: Option<u64>,
    pub reasoning_history: Option<ReasoningHistory>,
    pub reasoning_effort: Option<FieldPatch<ReasoningEffort>>,
    pub reasoning_budget_tokens: Option<FieldPatch<usize>>,
    pub api_key_env: Option<FieldPatch<String>>,
    pub routing_planner: Option<FieldPatch<RoleTarget>>,
    pub routing_implementer: Option<FieldPatch<RoleTarget>>,
    pub routing_reviewer: Option<FieldPatch<RoleTarget>>,
    pub routing_small: Option<FieldPatch<RoleTarget>>,
    pub routing_escalate_on_stall: Option<bool>,
    pub routing_max_review_cycles: Option<u8>,
    pub temperature: Option<FieldPatch<f64>>,
    pub top_p: Option<FieldPatch<f64>>,
    pub top_k: Option<FieldPatch<u32>>,
    pub min_p: Option<FieldPatch<f64>>,
    pub presence_penalty: Option<FieldPatch<f64>>,
    pub frequency_penalty: Option<FieldPatch<f64>>,
    pub stop: Option<FieldPatch<Vec<String>>>,
    /// Custom request headers by lowercased name; the value is a [`Secret`] as
    /// the user typed it.
    pub headers: BTreeMap<String, FieldPatch<String>>,
    /// Headers whose value is read from the environment variable named, by
    /// lowercased header name.
    pub env_headers: BTreeMap<String, FieldPatch<String>>,
    pub extra_body: BTreeMap<String, FieldPatch<Value>>,
    pub pipeline: BTreeMap<String, String>,
}

/// Each override as the terminal lists it ([`describe_override`]), so a
/// header's value never appears as typed.
impl std::fmt::Debug for ProfilePatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(
                self.to_entries()
                    .iter()
                    .map(|(key, action)| (key, describe_override(key, action))),
            )
            .finish()
    }
}

impl ProfilePatch {
    pub fn merge_from(&mut self, other: &Self) {
        for spec in FIELD_SPECS {
            (spec.merge)(self, other);
        }
        for kind in Header::ALL {
            for (k, v) in other.headers_of(kind) {
                if matches!(v, FieldPatch::Set(_)) {
                    self.headers_mut(kind.other()).remove(k);
                }
                self.headers_mut(kind).insert(k.clone(), v.clone());
            }
        }
        self.extra_body
            .extend(other.extra_body.iter().map(|(k, v)| (k.clone(), v.clone())));
        self.pipeline
            .extend(other.pipeline.iter().map(|(k, v)| (k.clone(), v.clone())));
    }

    pub fn len(&self) -> usize {
        FIELD_SPECS
            .iter()
            .filter(|s| (s.format_patch)(self).is_some())
            .count()
            + Header::ALL
                .into_iter()
                .map(|kind| self.headers_of(kind).len())
                .sum::<usize>()
            + self.extra_body.len()
            + self.pipeline.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn headers_of(&self, kind: Header) -> &BTreeMap<String, FieldPatch<String>> {
        match kind {
            Header::Value => &self.headers,
            Header::Env => &self.env_headers,
        }
    }

    pub(super) fn headers_mut(
        &mut self,
        kind: Header,
    ) -> &mut BTreeMap<String, FieldPatch<String>> {
        match kind {
            Header::Value => &mut self.headers,
            Header::Env => &mut self.env_headers,
        }
    }

    pub(super) fn unset_numeric_completion(&mut self) -> Vec<String> {
        FIELD_SPECS
            .iter()
            .filter(|s| s.group == Group::CompletionNumeric)
            .filter_map(|spec| {
                spec.unset.map(|u| {
                    u(self);
                    spec.key.to_owned()
                })
            })
            .collect()
    }

    /// Put every value of this patch onto `profile`. Validation is the
    /// caller's, once, after every layer is on.
    pub(super) fn apply_onto(&self, profile: &mut Profile) -> Result<()> {
        for spec in FIELD_SPECS {
            (spec.apply)(self, profile);
        }
        for kind in Header::ALL {
            for (name, patch) in self.headers_of(kind) {
                apply_header(profile, kind, name, patch)?;
            }
        }
        for (sub, patch) in &self.extra_body {
            match patch {
                FieldPatch::Set(v) => {
                    profile.extra_body.insert(sub.clone(), v.clone());
                }
                FieldPatch::Unset => {
                    profile.extra_body.remove(sub);
                }
            }
        }
        if !self.pipeline.is_empty() {
            let pairs: Vec<String> = self
                .pipeline
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            profile.pipeline = profile.pipeline.updated(&pairs)?;
        }
        Ok(())
    }

    pub(super) fn to_entries(&self) -> BTreeMap<String, OverrideAction> {
        let mut entries = BTreeMap::new();
        for spec in FIELD_SPECS {
            if let Some(action) = (spec.format_patch)(self) {
                entries.insert(spec.key.to_owned(), action);
            }
        }
        for kind in Header::ALL {
            for (name, patch) in self.headers_of(kind) {
                entries.insert(format!("{}.{name}", kind.table()), header_action(patch));
            }
        }
        for (sub, patch) in &self.extra_body {
            entries.insert(format!("extra_body.{sub}"), extra_body_action(patch));
        }
        for (sub, val) in &self.pipeline {
            entries.insert(format!("pipeline.{sub}"), OverrideAction::Set(val.clone()));
        }
        entries
    }

    /// The override recorded for one canonical key, without building the rest.
    pub(super) fn entry(&self, canonical_key: &str) -> Option<OverrideAction> {
        if let Some((kind, sub)) = Header::of_key(canonical_key) {
            self.headers_of(kind).get(sub).map(header_action)
        } else if let Some(sub) = canonical_key.strip_prefix("extra_body.") {
            self.extra_body.get(sub).map(extra_body_action)
        } else if let Some(sub) = canonical_key.strip_prefix("pipeline.") {
            self.pipeline.get(sub).cloned().map(OverrideAction::Set)
        } else {
            find_spec(canonical_key).and_then(|spec| (spec.format_patch)(self))
        }
    }
}

fn header_action(patch: &FieldPatch<String>) -> OverrideAction {
    match patch {
        FieldPatch::Set(value) => OverrideAction::Set(value.clone()),
        FieldPatch::Unset => OverrideAction::Unset,
    }
}

/// Put one header override onto `profile`. Setting a header replaces a header
/// of that name of either kind, so the newer choice wins; removing one
/// removes only its own kind.
fn apply_header(
    profile: &mut Profile,
    kind: Header,
    name: &str,
    patch: &FieldPatch<String>,
) -> Result<()> {
    let other = |existing: &String| !existing.eq_ignore_ascii_case(name);
    match (kind, patch) {
        (Header::Value, FieldPatch::Unset) => profile.headers.retain(|e, _| other(e)),
        (Header::Env, FieldPatch::Unset) => profile.env_headers.retain(|e, _| other(e)),
        (_, FieldPatch::Set(value)) => {
            profile.headers.retain(|e, _| other(e));
            profile.env_headers.retain(|e, _| other(e));
            match kind {
                Header::Value => {
                    profile
                        .headers
                        .insert(name.to_owned(), Secret::typed(value)?);
                }
                Header::Env => {
                    profile.env_headers.insert(name.to_owned(), value.clone());
                }
            }
        }
    }
    Ok(())
}

fn extra_body_action(patch: &FieldPatch<Value>) -> OverrideAction {
    match patch {
        FieldPatch::Set(v) => {
            OverrideAction::Set(serde_json::to_string(v).unwrap_or_else(|_| "{}".into()))
        }
        FieldPatch::Unset => OverrideAction::Unset,
    }
}
