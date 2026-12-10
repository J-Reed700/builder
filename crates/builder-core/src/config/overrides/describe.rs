//! Showing overrides and effective settings: the catalog of supported keys,
//! the keys the settings panel lists, and the display of a setting or an
//! override with credentials never printed.

use super::{
    OverrideAction,
    fields::{FIELD_SPECS, Group, Header, canonicalize_key, find_spec},
};
use crate::config::{Profile, Secret};
use serde_json::Value;
use std::sync::OnceLock;

/// Static catalog of supported override keys and brief descriptions, derived
/// from [`FIELD_SPECS`].
pub fn supported_keys() -> &'static [(&'static str, &'static str)] {
    static CATALOG: OnceLock<Vec<(&'static str, &'static str)>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut keys = Vec::with_capacity(FIELD_SPECS.len() + 4);
        let mut inserted_shortcut = false;
        for spec in FIELD_SPECS {
            if spec.group.is_sampling() && !inserted_shortcut {
                keys.push((
                    "completion",
                    "Shortcut: completion=auto|unset|none clears all 6 numeric sampling fields",
                ));
                inserted_shortcut = true;
            }
            keys.push((spec.key, spec.description));
        }
        keys.extend_from_slice(&[
            (
                "headers.<Header-Name>",
                "Custom HTTP request header: a literal, or an environment reference: env:NAME or ${NAME} inside the value (/set keeps only references; use unset to remove)",
            ),
            (
                "env_headers.<Header-Name>",
                "Custom HTTP request header read from the environment variable named (use unset to remove)",
            ),
            (
                "extra_body.<key>",
                "Custom JSON request body field (use unset to remove; \"none\" stays a string)",
            ),
            (
                "pipeline.<key>",
                "Research pipeline boolean or integer setting (e.g. pipeline.enabled=false)",
            ),
        ]);
        keys
    })
}

/// The keys the effective-settings panel lists, each list in catalog order.
#[derive(Debug, PartialEq, Eq)]
pub struct DisplayedKeys {
    /// Single-word settings of the profile.
    pub plain: Vec<&'static str>,
    /// `routing.*`.
    pub routing: Vec<&'static str>,
    /// `completion.*`.
    pub sampling: Vec<&'static str>,
}

/// The keys the effective-settings panel lists. Taken from each field's group,
/// so a new setting appears without a second list and the open-ended
/// `headers.*`, `extra_body.*` and `pipeline.*` patterns never do.
pub fn displayed_keys() -> DisplayedKeys {
    let keys = |wanted: fn(Group) -> bool| {
        FIELD_SPECS
            .iter()
            .filter(|spec| wanted(spec.group))
            .map(|spec| spec.key)
            .collect()
    };
    DisplayedKeys {
        plain: keys(|group| group == Group::Scalar),
        routing: keys(|group| group == Group::Routing),
        sampling: keys(Group::is_sampling),
    }
}

/// Format the effective value of `key` on `profile` for status and `/set` displays.
pub fn describe_profile_setting(profile: &Profile, key: &str) -> Option<String> {
    let canonical = canonicalize_key(key).ok()?;
    if canonical == "completion" {
        return Some(describe_completion_summary(profile));
    }
    if let Some((kind, sub)) = Header::of_key(&canonical) {
        let named = |name: &String| name.eq_ignore_ascii_case(sub);
        return Some(match kind {
            Header::Value => profile
                .headers
                .iter()
                .find(|(name, _)| named(name))
                .map_or_else(|| "unset".into(), |(_, secret)| secret_label(secret)),
            Header::Env => profile
                .env_headers
                .iter()
                .find(|(name, _)| named(name))
                .map_or_else(|| "unset".into(), |(_, var)| env_label(var)),
        });
    }
    if let Some(sub) = canonical.strip_prefix("extra_body.") {
        return Some(match profile.extra_body.get(sub) {
            Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "set".into()),
            None => "unset".into(),
        });
    }
    if let Some(sub) = canonical.strip_prefix("pipeline.") {
        let value = serde_json::to_value(&profile.pipeline).ok()?;
        return value.get(sub).map(|v| match v {
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        });
    }
    if canonical == "api_key_env" {
        return Some(
            profile
                .api_key_env
                .as_deref()
                .map_or_else(|| "unset".into(), crate::config::secret::display_env_name),
        );
    }
    find_spec(&canonical).map(|spec| (spec.describe)(profile))
}

/// What may be shown of a credential: the variables it reads, or that it is
/// hidden. Never the secret itself, and the one convention
/// [`Secret::redacted`] uses everywhere.
fn secret_label(secret: &Secret) -> String {
    match secret {
        Secret::Environment { env } => env_label(env),
        literal => match literal.redacted() {
            Secret::Literal(label) => label,
            Secret::Environment { env } => env_label(&env),
        },
    }
}

/// How a credential held in an environment variable is shown: the variable's
/// name through the one display function, which masks a name that looks like
/// a pasted key.
fn env_label(var: &str) -> String {
    format!("<env:{}>", crate::config::secret::display_env_name(var))
}

/// An override as `key=value` (or `key=unset`) for a status or `/set` listing.
/// A header's value is a credential, so it is shown the way
/// [`describe_profile_setting`] shows it, never as typed.
pub fn describe_override(key: &str, action: &OverrideAction) -> String {
    match action {
        OverrideAction::Unset => format!("{key}=unset"),
        OverrideAction::Set(value) => match Header::of_key(key) {
            Some((Header::Value, _)) => {
                format!("{key}={}", secret_label(&Secret::Literal(value.clone())))
            }
            Some((Header::Env, _)) => format!("{key}={}", env_label(value)),
            None if key == "api_key_env" => {
                format!("{key}={}", crate::config::secret::display_env_name(value))
            }
            None => format!("{key}={value}"),
        },
    }
}

pub(super) fn describe_completion_summary(profile: &Profile) -> String {
    let mut parts: Vec<String> = FIELD_SPECS
        .iter()
        .filter(|s| s.group == Group::CompletionNumeric)
        .filter_map(|spec| {
            let desc = (spec.describe)(profile);
            (desc != "unset (server default)")
                .then(|| format!("{}={desc}", spec.alias.unwrap_or(spec.key)))
        })
        .collect();
    if !profile.completion.stop.is_empty() {
        parts.push(format!("stop={}", profile.completion.stop.join(",")));
    }
    if parts.is_empty() {
        "auto (server defaults)".into()
    } else {
        parts.join(", ")
    }
}
