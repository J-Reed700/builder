//! Pure, zero-I/O runtime settings override layer for [`Profile`].
//!
//! Tracks session-local mutations in a strongly-typed [`ProfilePatch`] backed
//! by a single declarative [`FIELD_SPECS`] descriptor table, supports explicit
//! `unset` semantics so server defaults override pinned config values, and
//! delegates field validation directly to [`Profile::validate`].
use super::{Api, PipelineSettings, Profile, ReasoningHistory, validate_extra_body_key};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use std::{collections::BTreeMap, str::FromStr, sync::OnceLock};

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
/// Values are parsed and validated once on entry; [`Self::apply_to`] assigns
/// typed fields directly onto a cloned [`Profile`] without string re-parsing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProfilePatch {
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api: Option<Api>,
    pub stream: Option<bool>,
    pub stream_usage: Option<bool>,
    pub tools: Option<bool>,
    pub context_tokens: Option<usize>,
    pub max_output_tokens: Option<usize>,
    pub auto_compact: Option<bool>,
    pub compact_at_percent: Option<u8>,
    pub max_attempts: Option<u32>,
    pub connect_timeout_secs: Option<u64>,
    pub idle_timeout_secs: Option<u64>,
    pub request_timeout_secs: Option<u64>,
    pub reasoning_history: Option<ReasoningHistory>,
    pub temperature: Option<FieldPatch<f64>>,
    pub top_p: Option<FieldPatch<f64>>,
    pub top_k: Option<FieldPatch<u32>>,
    pub min_p: Option<FieldPatch<f64>>,
    pub presence_penalty: Option<FieldPatch<f64>>,
    pub frequency_penalty: Option<FieldPatch<f64>>,
    pub stop: Option<FieldPatch<Vec<String>>>,
    pub extra_body: BTreeMap<String, FieldPatch<Value>>,
    pub pipeline: BTreeMap<String, String>,
}

/// Canonical display/wire action for a single runtime override entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "value", rename_all = "snake_case")]
pub enum OverrideAction {
    /// Set the field to a validated canonical value.
    Set(String),
    /// Explicitly clear an optional field or `extra_body` entry.
    Unset,
}

/// Ordered collection of typed profile overrides that apply atomically onto a
/// [`Profile`]. The [`ProfilePatch`] is the only state; the `key -> action`
/// entries used for display and for the persisted `session_overrides` JSON rows
/// are derived from it on demand, so the two can never disagree.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProfileOverrides {
    patch: ProfilePatch,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Scalar,
    CompletionNumeric,
    CompletionStop,
}

/// What an override describes, which decides where it may be applied beyond
/// the profile it was given for. Every [`FieldSpec`] declares one, so a new key
/// has to be placed deliberately.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// One particular model or server: the model, its endpoint, wire protocol
    /// and window, the capabilities of that server, and the sampling and
    /// request fields tuned for that model. Applied to another profile it
    /// would send that profile's requests to the wrong server (with the wrong
    /// credentials), or with settings the model never saw.
    Endpoint,
    /// How the host drives any model: streaming, tools, compaction, timeouts
    /// and retries. Safe for every profile.
    Host,
}

struct FieldSpec {
    key: &'static str,
    alias: Option<&'static str>,
    description: &'static str,
    scope: Scope,
    group: Group,
    parse_into: fn(&mut ProfilePatch, &str) -> Result<OverrideAction>,
    unset: Option<fn(&mut ProfilePatch)>,
    reset: fn(&mut ProfilePatch) -> bool,
    apply: fn(&ProfilePatch, &mut Profile),
    describe: fn(&Profile) -> String,
    format_patch: fn(&ProfilePatch) -> Option<OverrideAction>,
    merge: fn(&mut ProfilePatch, &ProfilePatch),
}

macro_rules! scalar_spec {
    ($key:literal, $scope:ident, $desc:literal, $f:ident, $parse:expr) => {
        scalar_spec!($key, $scope, $desc, $f, $parse, ToString::to_string)
    };
    ($key:literal, $scope:ident, $desc:literal, $f:ident, $parse:expr, $fmt:expr) => {
        FieldSpec {
            key: $key,
            alias: None,
            description: $desc,
            scope: Scope::$scope,
            group: Group::Scalar,
            parse_into: |patch, raw| {
                let val = ($parse)($key, raw)?;
                validate_field($key, |p| p.$f = val.clone())?;
                let text = ($fmt)(&val);
                patch.$f = Some(val);
                Ok(OverrideAction::Set(text))
            },
            unset: None,
            reset: |patch| patch.$f.take().is_some(),
            apply: |patch, p| {
                if let Some(v) = &patch.$f {
                    p.$f = v.clone();
                }
            },
            describe: |p| ($fmt)(&p.$f),
            format_patch: |patch| patch.$f.as_ref().map(|v| OverrideAction::Set(($fmt)(v))),
            merge: |dst, src| {
                if let Some(v) = &src.$f {
                    dst.$f = Some(v.clone());
                }
            },
        }
    };
}

macro_rules! completion_spec {
    ($key:literal, $alias:literal, $scope:ident, $desc:literal, $f:ident, $parse:expr) => {
        FieldSpec {
            key: $key,
            alias: Some($alias),
            description: $desc,
            scope: Scope::$scope,
            group: Group::CompletionNumeric,
            parse_into: |patch, raw| {
                if is_clear_sampling_token(raw) {
                    patch.$f = Some(FieldPatch::Unset);
                    return Ok(OverrideAction::Unset);
                }
                let val = ($parse)($key, raw)?;
                validate_field($key, |p| p.completion.$f = Some(val))?;
                patch.$f = Some(FieldPatch::Set(val));
                Ok(OverrideAction::Set(val.to_string()))
            },
            unset: Some(|patch| patch.$f = Some(FieldPatch::Unset)),
            reset: |patch| patch.$f.take().is_some(),
            apply: |patch, p| match &patch.$f {
                Some(FieldPatch::Set(v)) => p.completion.$f = Some(*v),
                Some(FieldPatch::Unset) => p.completion.$f = None,
                None => {}
            },
            describe: |p| {
                p.completion
                    .$f
                    .map_or_else(|| "unset (server default)".into(), |v| v.to_string())
            },
            format_patch: |patch| match &patch.$f {
                Some(FieldPatch::Set(v)) => Some(OverrideAction::Set(v.to_string())),
                Some(FieldPatch::Unset) => Some(OverrideAction::Unset),
                None => None,
            },
            merge: |dst, src| {
                if let Some(v) = &src.$f {
                    dst.$f = Some(v.clone());
                }
            },
        }
    };
}

#[rustfmt::skip]
const FIELD_SPECS: &[FieldSpec] = &[
    scalar_spec!("model", Endpoint, "Model identifier or alias for requests", model, parse_required_string),
    scalar_spec!("base_url", Endpoint, "Endpoint base HTTP(S) URL", base_url, parse_required_string),
    scalar_spec!("api", Endpoint, "Wire protocol: openai or anthropic", api, parse_api, format_api),
    scalar_spec!("stream", Host, "Stream responses via SSE (true or false)", stream, parse_bool),
    scalar_spec!("stream_usage", Endpoint, "Ask streamed OpenAI-compatible responses for token usage (true or false)", stream_usage, parse_bool),
    scalar_spec!("tools", Host, "Send workspace tool schemas (true or false)", tools, parse_bool),
    scalar_spec!("context_tokens", Endpoint, "Per-request context window token limit", context_tokens, parse_int::<usize>),
    scalar_spec!("max_output_tokens", Endpoint, "Reserved output token budget", max_output_tokens, parse_int::<usize>),
    scalar_spec!("auto_compact", Host, "Automatically compact history near threshold (true or false)", auto_compact, parse_bool),
    scalar_spec!("compact_at_percent", Host, "Auto-compaction trigger threshold (50..=90)", compact_at_percent, parse_int::<u8>),
    scalar_spec!("max_attempts", Host, "Maximum request attempts on transient errors (1..=20)", max_attempts, parse_int::<u32>),
    scalar_spec!("connect_timeout_secs", Host, "HTTP connect timeout in seconds", connect_timeout_secs, parse_int::<u64>),
    scalar_spec!("idle_timeout_secs", Host, "HTTP stream/read idle timeout in seconds", idle_timeout_secs, parse_int::<u64>),
    scalar_spec!("request_timeout_secs", Host, "Total HTTP request timeout in seconds", request_timeout_secs, parse_int::<u64>),
    scalar_spec!("reasoning_history", Endpoint, "Include prior assistant reasoning in prompts: send or strip", reasoning_history, parse_reasoning_history, format_reasoning_history),
    completion_spec!("completion.temperature", "temperature", Endpoint, "Sampling temperature (0.0..=2.0, or auto/unset/none; alias: temperature)", temperature, parse_finite_f64),
    completion_spec!("completion.top_p", "top_p", Endpoint, "Nucleus sampling top_p (0.0..=1.0, or auto/unset/none; alias: top_p)", top_p, parse_finite_f64),
    completion_spec!("completion.top_k", "top_k", Endpoint, "Top-K sampling integer (or auto/unset/none; alias: top_k)", top_k, parse_int::<u32>),
    completion_spec!("completion.min_p", "min_p", Endpoint, "Min-P sampling threshold (0.0..=1.0, or auto/unset/none; alias: min_p)", min_p, parse_finite_f64),
    completion_spec!("completion.presence_penalty", "presence_penalty", Endpoint, "Presence penalty (-2.0..=2.0, or auto/unset/none; alias: presence_penalty)", presence_penalty, parse_finite_f64),
    completion_spec!("completion.frequency_penalty", "frequency_penalty", Endpoint, "Frequency penalty (-2.0..=2.0, or auto/unset/none; alias: frequency_penalty)", frequency_penalty, parse_finite_f64),
    FieldSpec {
        key: "completion.stop",
        alias: Some("stop"),
        description: "Stop sequences as CSV or JSON string array (or auto/unset/none; alias: stop)",
        scope: Scope::Endpoint,
        group: Group::CompletionStop,
        parse_into: parse_stop_into,
        unset: Some(|patch| patch.stop = Some(FieldPatch::Unset)),
        reset: |patch| patch.stop.take().is_some(),
        apply: |patch, p| match &patch.stop {
            Some(FieldPatch::Set(v)) => p.completion.stop = v.clone(),
            Some(FieldPatch::Unset) => p.completion.stop.clear(),
            None => {}
        },
        describe: |p| match p.completion.stop.is_empty() {
            true => "unset (server default)".into(),
            false => serde_json::to_string(&p.completion.stop).unwrap_or_else(|_| "set".into()),
        },
        format_patch: |patch| match &patch.stop {
            Some(FieldPatch::Set(v)) => Some(OverrideAction::Set(
                serde_json::to_string(v).unwrap_or_else(|_| "[]".into()),
            )),
            Some(FieldPatch::Unset) => Some(OverrideAction::Unset),
            None => None,
        },
        merge: |dst, src| {
            if let Some(v) = &src.stop {
                dst.stop = Some(v.clone());
            }
        },
    },
];

fn find_spec(canonical_key: &str) -> Option<&'static FieldSpec> {
    FIELD_SPECS.iter().find(|s| s.key == canonical_key)
}

/// Static catalog of supported override keys and brief descriptions, derived
/// from [`FIELD_SPECS`].
pub fn supported_keys() -> &'static [(&'static str, &'static str)] {
    static CATALOG: OnceLock<Vec<(&'static str, &'static str)>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut keys = Vec::with_capacity(FIELD_SPECS.len() + 4);
        let mut inserted_shortcut = false;
        for spec in FIELD_SPECS {
            if spec.group != Group::Scalar && !inserted_shortcut {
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
                "extra_body.<key>",
                "Custom JSON request body field (use unset to remove; \"none\" stays a string)",
            ),
            (
                "extra_body.reasoning_effort",
                "Reasoning effort field in request body (alias: reasoning_effort)",
            ),
            (
                "pipeline.<key>",
                "Research pipeline boolean or integer setting (e.g. pipeline.enabled=false)",
            ),
        ]);
        keys
    })
}

/// The keys the effective-settings panel lists, as `(sampling, plain)` and
/// each in catalog order. Taken from each field's group, so a new setting
/// appears without a second list and the open-ended `extra_body.*` and
/// `pipeline.*` patterns never do.
pub fn displayed_keys() -> (Vec<&'static str>, Vec<&'static str>) {
    let keys = |wanted: fn(Group) -> bool| {
        FIELD_SPECS
            .iter()
            .filter(|spec| wanted(spec.group))
            .map(|spec| spec.key)
            .collect()
    };
    (
        keys(|group| group != Group::Scalar),
        keys(|group| group == Group::Scalar),
    )
}

/// Format the effective value of `key` on `profile` for status and `/set` displays.
pub fn describe_profile_setting(profile: &Profile, key: &str) -> Option<String> {
    let canonical = canonicalize_key(key).ok()?;
    if canonical == "completion" {
        return Some(describe_completion_summary(profile));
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
    find_spec(&canonical).map(|spec| (spec.describe)(profile))
}

impl ProfilePatch {
    pub fn merge_from(&mut self, other: &Self) {
        for spec in FIELD_SPECS {
            (spec.merge)(self, other);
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
            + self.extra_body.len()
            + self.pipeline.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn unset_numeric_completion(&mut self) -> Vec<String> {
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

    /// Apply this typed patch onto a clone of `base` and validate via [`Profile::validate`].
    pub fn apply_to(&self, base: &Profile) -> Result<Profile> {
        let mut profile = base.clone();
        for spec in FIELD_SPECS {
            (spec.apply)(self, &mut profile);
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
        profile.validate()?;
        Ok(profile)
    }

    fn to_entries(&self) -> BTreeMap<String, OverrideAction> {
        let mut entries = BTreeMap::new();
        for spec in FIELD_SPECS {
            if let Some(action) = (spec.format_patch)(self) {
                entries.insert(spec.key.to_owned(), action);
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
    fn entry(&self, canonical_key: &str) -> Option<OverrideAction> {
        if let Some(sub) = canonical_key.strip_prefix("extra_body.") {
            self.extra_body.get(sub).map(extra_body_action)
        } else if let Some(sub) = canonical_key.strip_prefix("pipeline.") {
            self.pipeline.get(sub).cloned().map(OverrideAction::Set)
        } else {
            find_spec(canonical_key).and_then(|spec| (spec.format_patch)(self))
        }
    }
}

impl ProfileOverrides {
    pub fn supported_keys() -> &'static [(&'static str, &'static str)] {
        supported_keys()
    }
    pub fn describe_profile_setting(profile: &Profile, key: &str) -> Option<String> {
        describe_profile_setting(profile, key)
    }
    /// Whether `key` describes one particular model or server (see [`Scope`]),
    /// so it must not reach a profile on another endpoint. Request-body fields
    /// are model-specific; `pipeline.*` settings and the host-driving specs are
    /// not. A key that names nothing known is treated as bound.
    pub fn is_endpoint_bound(key: &str) -> bool {
        let Ok(canonical) = canonicalize_key(key) else {
            return true;
        };
        match canonical.split_once('.') {
            Some(("extra_body", _)) => true,
            Some(("pipeline", _)) => false,
            _ => match canonical.as_str() {
                "completion" | "extra_body" => true,
                "pipeline" => false,
                _ => find_spec(&canonical).is_none_or(|spec| spec.scope == Scope::Endpoint),
            },
        }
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
        Self { patch }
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
    pub fn get(&self, key: &str) -> Option<OverrideAction> {
        self.patch.entry(&canonicalize_key(key).ok()?)
    }
    /// Every override as its canonical key and action, in key order.
    pub fn iter(&self) -> impl Iterator<Item = (String, OverrideAction)> {
        self.patch.to_entries().into_iter()
    }
    /// Return a new [`Profile`] with all overrides applied and validated via [`Profile::validate`].
    pub fn apply_to(&self, base: &Profile) -> Result<Profile> {
        self.patch.apply_to(base)
    }
    pub fn set_model(&mut self, model: impl Into<String>) -> Result<()> {
        self.parse_and_apply(&format!("model={}", model.into()))?;
        Ok(())
    }
    pub fn set_base_url(&mut self, url: impl Into<String>) -> Result<()> {
        self.parse_and_apply(&format!("base_url={}", url.into()))?;
        Ok(())
    }

    /// Parse one `KEY=VALUE` assignment, validate it strictly, and store it.
    pub fn parse_and_apply(&mut self, assignment: &str) -> Result<(String, OverrideAction)> {
        let (raw_key, raw_val) = assignment
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("Expected KEY=VALUE assignment"))?;
        let key = canonicalize_key(raw_key)?;
        let trimmed = raw_val.trim();

        let action = if key == "completion" {
            ensure!(
                is_clear_sampling_token(trimmed),
                "completion shortcut only accepts auto, unset, or none (use completion.<field>=<value> to set a parameter)"
            );
            self.patch.unset_numeric_completion();
            OverrideAction::Unset
        } else if key == "extra_body" || key == "pipeline" {
            bail!("Specify a subkey: '{key}.<name>=<value>'");
        } else if let Some(sub) = key.strip_prefix("pipeline.") {
            PipelineSettings::default().updated(&[format!("{sub}={trimmed}")])?;
            self.patch
                .pipeline
                .insert(sub.to_owned(), trimmed.to_owned());
            OverrideAction::Set(trimmed.to_owned())
        } else if let Some(sub) = key.strip_prefix("extra_body.") {
            if trimmed.eq_ignore_ascii_case("unset") {
                self.patch
                    .extra_body
                    .insert(sub.to_owned(), FieldPatch::Unset);
                OverrideAction::Unset
            } else {
                ensure!(
                    !trimmed.is_empty(),
                    "{key} value cannot be empty (use unset to remove)"
                );
                let json_val = serde_json::from_str::<Value>(trimmed)
                    .unwrap_or_else(|_| Value::String(trimmed.to_owned()));
                let encoded = serde_json::to_string(&json_val)?;
                self.patch
                    .extra_body
                    .insert(sub.to_owned(), FieldPatch::Set(json_val));
                OverrideAction::Set(encoded)
            }
        } else {
            let spec =
                find_spec(&key).ok_or_else(|| anyhow::anyhow!("Unknown setting key '{key}'"))?;
            (spec.parse_into)(&mut self.patch, trimmed)?
        };
        Ok((key, action))
    }

    /// Parse and apply a batch of `KEY=VALUE` assignments atomically.
    pub fn apply_assignments(&mut self, assignments: &[String]) -> Result<()> {
        let mut next = self.clone();
        for assignment in assignments {
            next.parse_and_apply(assignment)?;
        }
        *self = next;
        Ok(())
    }

    /// Parse and apply a batch of pipeline assignments (`KEY=VALUE` or `pipeline.KEY=VALUE`) atomically.
    pub fn apply_pipeline_assignments(&mut self, assignments: &[String]) -> Result<()> {
        let mut next = self.clone();
        for assignment in assignments {
            let (raw_key, raw_val) = assignment
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("Expected pipeline KEY=VALUE"))?;
            let trimmed = raw_key.trim();
            let normalized = if trimmed
                .split_once('.')
                .is_some_and(|(p, _)| p.eq_ignore_ascii_case("pipeline"))
            {
                format!("{trimmed}={raw_val}")
            } else {
                format!("pipeline.{trimmed}={raw_val}")
            };
            next.parse_and_apply(&normalized)?;
        }
        *self = next;
        Ok(())
    }

    /// Explicitly mark an optional sampling or `extra_body` key as [`OverrideAction::Unset`].
    pub fn unset_field(&mut self, key: &str) -> Result<Vec<String>> {
        let canonical = canonicalize_key(key)?;
        let affected = if canonical == "completion" {
            self.patch.unset_numeric_completion()
        } else if let Some(sub) = canonical.strip_prefix("extra_body.") {
            self.patch
                .extra_body
                .insert(sub.to_owned(), FieldPatch::Unset);
            vec![canonical]
        } else if let Some(spec) = find_spec(&canonical)
            && let Some(unset) = spec.unset
        {
            unset(&mut self.patch);
            vec![canonical]
        } else {
            bail!(
                "Cannot unset '{canonical}'; only completion sampling fields and extra_body.* keys can be unset (use reset to revert an override to config.toml)"
            );
        };
        Ok(affected)
    }

    /// Revert override(s) for `key` back to the underlying `config.toml` value.
    pub fn reset_key(&mut self, key: &str) -> Result<bool> {
        let canonical = canonicalize_key(key)?;
        let changed = match canonical.as_str() {
            "completion" => FIELD_SPECS
                .iter()
                .filter(|s| s.group != Group::Scalar)
                .fold(false, |any, spec| any | (spec.reset)(&mut self.patch)),
            "extra_body" => !std::mem::take(&mut self.patch.extra_body).is_empty(),
            "pipeline" => !std::mem::take(&mut self.patch.pipeline).is_empty(),
            _ => {
                if let Some(sub) = canonical.strip_prefix("extra_body.") {
                    self.patch.extra_body.remove(sub).is_some()
                } else if let Some(sub) = canonical.strip_prefix("pipeline.") {
                    ensure_known_pipeline_key(sub)?;
                    self.patch.pipeline.remove(sub).is_some()
                } else {
                    find_spec(&canonical).is_some_and(|spec| (spec.reset)(&mut self.patch))
                }
            }
        };
        Ok(changed)
    }

    fn apply_wire_entry(&mut self, key: &str, action: OverrideAction) -> Result<()> {
        let canonical = canonicalize_key(key)?;
        match action {
            OverrideAction::Unset => {
                self.unset_field(&canonical)?;
            }
            OverrideAction::Set(val) => {
                if let Some(sub) = canonical.strip_prefix("extra_body.") {
                    let parsed: Value = serde_json::from_str(&val)
                        .with_context(|| format!("Invalid JSON override for extra_body.{sub}"))?;
                    self.patch
                        .extra_body
                        .insert(sub.to_owned(), FieldPatch::Set(parsed));
                } else {
                    self.parse_and_apply(&format!("{canonical}={val}"))?;
                }
            }
        }
        Ok(())
    }
}

fn extra_body_action(patch: &FieldPatch<Value>) -> OverrideAction {
    match patch {
        FieldPatch::Set(v) => {
            OverrideAction::Set(serde_json::to_string(v).unwrap_or_else(|_| "{}".into()))
        }
        FieldPatch::Unset => OverrideAction::Unset,
    }
}

fn canonicalize_key(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "Setting key cannot be empty");
    let Some((prefix_raw, sub_raw)) = trimmed.split_once('.') else {
        let norm = trimmed.to_ascii_lowercase().replace('-', "_");
        return match norm.as_str() {
            "reasoning_effort" => Ok("extra_body.reasoning_effort".into()),
            "completion" | "extra_body" | "pipeline" => Ok(norm),
            _ => FIELD_SPECS
                .iter()
                .find(|s| s.key == norm || s.alias == Some(norm.as_str()))
                .map(|s| s.key.to_owned())
                .ok_or_else(|| anyhow::anyhow!("Unknown setting key '{trimmed}'")),
        };
    };
    match prefix_raw
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_")
        .as_str()
    {
        "completion" => {
            let key = format!(
                "completion.{}",
                sub_raw.trim().to_ascii_lowercase().replace('-', "_")
            );
            ensure!(
                find_spec(&key).is_some(),
                "Unknown completion setting '{key}'"
            );
            Ok(key)
        }
        "extra_body" => {
            let sub = sub_raw.trim();
            ensure!(!sub.is_empty(), "extra_body key cannot be empty");
            ensure!(
                !sub.chars().any(char::is_whitespace) && !sub.bytes().any(|b| b < 32 || b == 127),
                "Invalid extra_body key '{sub}'"
            );
            validate_extra_body_key(sub)?;
            Ok(format!("extra_body.{sub}"))
        }
        "pipeline" => {
            let sub = sub_raw.trim().to_ascii_lowercase().replace('-', "_");
            ensure!(!sub.is_empty(), "pipeline setting key cannot be empty");
            Ok(format!("pipeline.{sub}"))
        }
        _ => bail!("Unknown setting key '{trimmed}'"),
    }
}

fn validate_field(key: &str, apply: impl FnOnce(&mut Profile)) -> Result<()> {
    let mut scratch = Profile::default();
    if key == "context_tokens" {
        scratch.max_output_tokens = 1;
    } else if key == "max_output_tokens" {
        scratch.context_tokens = usize::MAX / 2;
    }
    apply(&mut scratch);
    scratch.validate()
}

fn is_clear_sampling_token(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "unset" | "auto" | "none"
    )
}

fn parse_required_string(key: &str, s: &str) -> Result<String> {
    ensure!(
        !s.is_empty() && !s.eq_ignore_ascii_case("unset"),
        "{key} is required and cannot be empty or unset"
    );
    Ok(s.to_owned())
}

fn parse_api(_: &str, s: &str) -> Result<Api> {
    match s.to_ascii_lowercase().as_str() {
        "openai" => Ok(Api::OpenAi),
        "anthropic" => Ok(Api::Anthropic),
        _ => bail!("api must be 'openai' or 'anthropic'"),
    }
}

fn format_api(api: &Api) -> String {
    match api {
        Api::OpenAi => "openai",
        Api::Anthropic => "anthropic",
    }
    .into()
}

fn parse_reasoning_history(_: &str, s: &str) -> Result<ReasoningHistory> {
    match s.to_ascii_lowercase().as_str() {
        "send" => Ok(ReasoningHistory::Send),
        "strip" => Ok(ReasoningHistory::Strip),
        _ => bail!("reasoning_history must be 'send' or 'strip'"),
    }
}

fn format_reasoning_history(h: &ReasoningHistory) -> String {
    match h {
        ReasoningHistory::Send => "send",
        ReasoningHistory::Strip => "strip",
    }
    .into()
}

fn parse_bool(key: &str, s: &str) -> Result<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("{key} expects true or false"),
    }
}

fn parse_int<T: FromStr>(key: &str, s: &str) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    s.parse()
        .with_context(|| format!("{key} expects a nonnegative integer"))
}

fn parse_finite_f64(key: &str, s: &str) -> Result<f64> {
    let val: f64 = s
        .parse()
        .with_context(|| format!("{key} expects a finite number"))?;
    ensure!(val.is_finite(), "{key} must be a finite number");
    Ok(if val == 0.0 { 0.0 } else { val })
}

fn parse_stop_into(patch: &mut ProfilePatch, trimmed: &str) -> Result<OverrideAction> {
    if is_clear_sampling_token(trimmed) {
        patch.stop = Some(FieldPatch::Unset);
        return Ok(OverrideAction::Unset);
    }
    ensure!(
        !trimmed.is_empty(),
        "completion.stop cannot be empty (use unset, auto, or none to clear)"
    );
    let items: Vec<String> = if trimmed.starts_with('[') {
        let parsed: Vec<String> = serde_json::from_str(trimmed)
            .context("completion.stop JSON must be an array of strings")?;
        if parsed.is_empty() {
            patch.stop = Some(FieldPatch::Unset);
            return Ok(OverrideAction::Unset);
        }
        ensure!(
            parsed.iter().all(|s| !s.is_empty()),
            "completion.stop array cannot contain empty strings"
        );
        parsed
    } else {
        trimmed
            .split(',')
            .map(|part| {
                let part = part.trim();
                ensure!(
                    !part.is_empty(),
                    "completion.stop CSV cannot contain empty entries"
                );
                Ok(part.to_owned())
            })
            .collect::<Result<_>>()?
    };
    let encoded = serde_json::to_string(&items)?;
    patch.stop = Some(FieldPatch::Set(items));
    Ok(OverrideAction::Set(encoded))
}

fn ensure_known_pipeline_key(sub: &str) -> Result<()> {
    let value = serde_json::to_value(PipelineSettings::default())?;
    ensure!(value.get(sub).is_some(), "Unknown pipeline setting '{sub}'");
    Ok(())
}

fn describe_completion_summary(profile: &Profile) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CompletionOptions;

    fn sample_profile() -> Profile {
        Profile {
            base_url: "http://127.0.0.1:11435/v1".into(),
            model: "qwen3.8-flash-next".into(),
            context_tokens: 196_608,
            max_output_tokens: 8_192,
            completion: CompletionOptions {
                temperature: Some(0.6),
                top_p: Some(0.85),
                top_k: Some(20),
                min_p: Some(0.0),
                presence_penalty: Some(0.0),
                frequency_penalty: Some(0.0),
                stop: vec!["<|endoftext|>".into()],
            },
            ..Profile::default()
        }
    }

    #[test]
    fn stream_usage_override_round_trips_through_set_get_apply_and_reset() {
        let base = sample_profile();
        assert!(base.stream_usage);
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_assignments(&["stream-usage=FALSE".into()])
            .unwrap();
        assert_eq!(
            overrides.get("stream_usage"),
            Some(OverrideAction::Set("false".into()))
        );
        let effective = overrides.apply_to(&base).unwrap();
        assert!(!effective.stream_usage);
        assert_eq!(
            describe_profile_setting(&effective, "stream_usage").as_deref(),
            Some("false")
        );
        assert!(overrides.reset_key("stream_usage").unwrap());
        assert!(overrides.apply_to(&base).unwrap().stream_usage);
    }

    #[test]
    fn parses_core_fields_and_applies_without_mutating_base() {
        let base = sample_profile();
        let mut overrides = ProfileOverrides::default();
        assert!(overrides.is_empty());

        overrides
            .apply_assignments(&[
                "model=qwen4-35b-a3b-ud-q6_k_xl".into(),
                "base-url=https://example.test/v1".into(),
                "api=Anthropic".into(),
                "stream=FALSE".into(),
                "tools=false".into(),
                "context_tokens=260096".into(),
                "max_output_tokens=16384".into(),
                "auto_compact=false".into(),
                "compact_at_percent=80".into(),
                "max_attempts=8".into(),
                "connect_timeout_secs=15".into(),
                "idle_timeout_secs=300".into(),
                "request_timeout_secs=1200".into(),
                "reasoning_history=SEND".into(),
            ])
            .unwrap();

        assert_eq!(overrides.len(), 14);
        assert_eq!(
            overrides.get("base_url"),
            Some(OverrideAction::Set("https://example.test/v1".into()))
        );
        assert_eq!(overrides.patch().api, Some(Api::Anthropic));
        assert_eq!(overrides.patch().stream, Some(false));
        assert_eq!(overrides.patch().context_tokens, Some(260_096));
        assert_eq!(overrides.patch().max_attempts, Some(8));
        assert_eq!(
            overrides.patch().reasoning_history,
            Some(ReasoningHistory::Send)
        );

        let effective = overrides.apply_to(&base).unwrap();
        assert_eq!(base.model, "qwen3.8-flash-next");
        assert!(base.stream);
        assert_eq!(effective.model, "qwen4-35b-a3b-ud-q6_k_xl");
        assert_eq!(effective.base_url, "https://example.test/v1");
        assert_eq!(effective.api, Api::Anthropic);
        assert!(!effective.stream);
        assert!(!effective.tools);
        assert_eq!(effective.context_tokens, 260_096);
        assert_eq!(effective.max_output_tokens, 16_384);
        assert!(!effective.auto_compact);
        assert_eq!(effective.compact_at_percent, 80);
        assert_eq!(effective.max_attempts, 8);
        assert_eq!(effective.connect_timeout_secs, 15);
        assert_eq!(effective.idle_timeout_secs, 300);
        assert_eq!(effective.request_timeout_secs, 1200);
        assert_eq!(effective.reasoning_history, ReasoningHistory::Send);
    }

    #[test]
    fn sampling_aliases_and_completion_auto_clear_pinned_config_values() {
        let base = sample_profile();
        let mut overrides = ProfileOverrides::default();

        let (k, _) = overrides.parse_and_apply("temperature=0.7").unwrap();
        assert_eq!(k, "completion.temperature");
        let (k, _) = overrides.parse_and_apply("top-p=0.9").unwrap();
        assert_eq!(k, "completion.top_p");
        let (k, _) = overrides.parse_and_apply("top_k=40").unwrap();
        assert_eq!(k, "completion.top_k");
        let (k, _) = overrides.parse_and_apply("min_p=0.05").unwrap();
        assert_eq!(k, "completion.min_p");
        let (k, _) = overrides.parse_and_apply("presence_penalty=1.5").unwrap();
        assert_eq!(k, "completion.presence_penalty");
        let (k, _) = overrides.parse_and_apply("frequency_penalty=-0.5").unwrap();
        assert_eq!(k, "completion.frequency_penalty");
        let (k, _) = overrides.parse_and_apply("stop=<|im_end|>, END").unwrap();
        assert_eq!(k, "completion.stop");

        let effective = overrides.apply_to(&base).unwrap();
        assert_eq!(effective.completion.temperature, Some(0.7));
        assert_eq!(effective.completion.top_p, Some(0.9));
        assert_eq!(effective.completion.top_k, Some(40));
        assert_eq!(effective.completion.min_p, Some(0.05));
        assert_eq!(effective.completion.presence_penalty, Some(1.5));
        assert_eq!(effective.completion.frequency_penalty, Some(-0.5));
        assert_eq!(effective.completion.stop, vec!["<|im_end|>", "END"]);

        let (k, action) = overrides.parse_and_apply("completion=auto").unwrap();
        assert_eq!(k, "completion");
        assert_eq!(action, OverrideAction::Unset);
        let cleared = overrides.apply_to(&base).unwrap();
        assert_eq!(cleared.completion.temperature, None);
        assert_eq!(cleared.completion.top_p, None);
        assert_eq!(cleared.completion.top_k, None);
        assert_eq!(cleared.completion.min_p, None);
        assert_eq!(cleared.completion.presence_penalty, None);
        assert_eq!(cleared.completion.frequency_penalty, None);
        assert_eq!(cleared.completion.stop, vec!["<|im_end|>", "END"]);

        overrides
            .parse_and_apply("completion.stop=[\"</s>\",\"<|eot_id|>\"]")
            .unwrap();
        let json_stop = overrides.apply_to(&base).unwrap();
        assert_eq!(json_stop.completion.stop, vec!["</s>", "<|eot_id|>"]);

        overrides.parse_and_apply("stop=none").unwrap();
        let no_stop = overrides.apply_to(&base).unwrap();
        assert!(no_stop.completion.stop.is_empty());
        assert_eq!(
            describe_profile_setting(&no_stop, "completion"),
            Some("auto (server defaults)".into())
        );
    }

    #[test]
    fn extra_body_distinguishes_none_string_from_unset_and_blocks_protocol_fields() {
        let mut base = sample_profile();
        base.extra_body
            .insert("reasoning_effort".into(), Value::String("high".into()));

        let mut overrides = ProfileOverrides::default();
        let (k, _) = overrides.parse_and_apply("reasoning_effort=none").unwrap();
        assert_eq!(k, "extra_body.reasoning_effort");

        let effective = overrides.apply_to(&base).unwrap();
        assert_eq!(
            effective.extra_body.get("reasoning_effort"),
            Some(&Value::String("none".into()))
        );

        overrides
            .parse_and_apply("extra_body.chat_template_kwargs={\"enable_thinking\":false}")
            .unwrap();
        overrides.parse_and_apply("extra_body.seed=42").unwrap();
        let with_extra = overrides.apply_to(&base).unwrap();
        assert_eq!(
            with_extra.extra_body.get("chat_template_kwargs"),
            Some(&serde_json::json!({"enable_thinking": false}))
        );
        assert_eq!(
            with_extra.extra_body.get("seed"),
            Some(&serde_json::json!(42))
        );

        overrides
            .parse_and_apply("extra_body.reasoning_effort=unset")
            .unwrap();
        let removed = overrides.apply_to(&base).unwrap();
        assert!(!removed.extra_body.contains_key("reasoning_effort"));

        let mut o2 = ProfileOverrides::default();
        let affected = o2.unset_field("reasoning_effort").unwrap();
        assert_eq!(affected, vec!["extra_body.reasoning_effort"]);
        assert!(
            !o2.apply_to(&base)
                .unwrap()
                .extra_body
                .contains_key("reasoning_effort")
        );

        for blocked in [
            "extra_body.model=foo",
            "extra_body.messages=[]",
            "extra_body.tools=[]",
            "extra_body.stream=false",
            "extra_body.system=hi",
            "extra_body.=1",
        ] {
            assert!(
                overrides.parse_and_apply(blocked).is_err(),
                "{blocked} should be rejected"
            );
        }
    }

    #[test]
    fn pipeline_overrides_validate_immediately_and_apply() {
        let base = sample_profile();
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_pipeline_assignments(&[
                "enabled=false".into(),
                "parallel-tools=4".into(),
                "pipeline.command_timeout_secs=30".into(),
            ])
            .unwrap();

        let effective = overrides.apply_to(&base).unwrap();
        assert!(!effective.pipeline.enabled);
        assert_eq!(effective.pipeline.parallel_tools, 4);
        assert_eq!(effective.pipeline.command_timeout_secs, 30);
        assert_eq!(
            describe_profile_setting(&effective, "pipeline.parallel_tools"),
            Some("4".into())
        );

        assert!(
            overrides
                .parse_and_apply("pipeline.unknown_flag=true")
                .is_err()
        );
        assert!(overrides.parse_and_apply("pipeline.max_rounds=10").is_err());
        assert!(overrides.unset_field("pipeline.enabled").is_err());
    }

    #[test]
    fn rejects_invalid_values_and_preserves_state_on_atomic_batch_error() {
        let base = sample_profile();
        let mut overrides = ProfileOverrides::default();
        overrides.set_model("qwen4-35b-a3b-ud-q6_k_xl").unwrap();

        let err =
            overrides.apply_assignments(&["stream=false".into(), "compact_at_percent=99".into()]);
        assert!(err.is_err());
        assert_eq!(overrides.len(), 1);
        assert!(overrides.get("stream").is_none());

        for bad in [
            "no_equals",
            "unknown_key=1",
            "model=",
            "model=unset",
            "base_url=unset",
            "base_url=ftp://example.com",
            "base_url=http://user@example.com/v1",
            "base_url=http://example.com/v1?x=1",
            "api=gemini",
            "stream=maybe",
            "context_tokens=512",
            "max_output_tokens=0",
            "compact_at_percent=49",
            "max_attempts=0",
            "max_attempts=21",
            "idle_timeout_secs=0",
            "reasoning_history=auto",
            "temperature=2.5",
            "top_p=-0.1",
            "presence_penalty=3.0",
            "top_k=-1",
            "completion=0.5",
            "completion.stop=a,,b",
            "completion.stop=[\"\"]",
        ] {
            assert!(
                overrides.parse_and_apply(bad).is_err(),
                "expected error for {bad}"
            );
        }

        let mut combined = ProfileOverrides::default();
        combined
            .apply_assignments(&[
                "context_tokens=4096".into(),
                "max_output_tokens=4000".into(),
            ])
            .unwrap();
        assert!(combined.apply_to(&base).is_err());
    }

    #[test]
    fn reset_key_clear_and_helpers_behave_cleanly() {
        let base = sample_profile();
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_assignments(&[
                "model=qwen4-35b-a3b-ud-q6_k_xl".into(),
                "completion=auto".into(),
                "stop=END".into(),
                "reasoning_effort=low".into(),
                "pipeline.enabled=false".into(),
            ])
            .unwrap();

        assert!(overrides.unset_field("model").is_err());
        assert!(overrides.unset_field("base_url").is_err());
        assert!(overrides.reset_key("completion").unwrap());
        assert!(!overrides.reset_key("completion").unwrap());
        assert!(overrides.get("temperature").is_none());
        assert!(overrides.get("stop").is_none());
        assert!(overrides.get("model").is_some());

        let effective = overrides.apply_to(&base).unwrap();
        assert_eq!(effective.completion.temperature, Some(0.6));
        assert_eq!(effective.completion.stop, vec!["<|endoftext|>"]);

        assert!(overrides.reset_key("reasoning_effort").unwrap());
        assert!(!overrides.reset_key("reasoning_effort").unwrap());
        assert!(overrides.reset_key("unknown_thing").is_err());

        assert!(overrides.len() >= 2);
        assert_eq!(overrides.iter().count(), overrides.len());
        overrides.clear();
        assert!(overrides.is_empty());

        assert!(
            ProfileOverrides::supported_keys()
                .iter()
                .any(|(k, _)| *k == "model")
        );
        assert_eq!(
            ProfileOverrides::describe_profile_setting(&base, "temperature"),
            Some("0.6".into())
        );
        assert_eq!(
            ProfileOverrides::describe_profile_setting(&base, "nonexistent"),
            None
        );
    }

    #[test]
    fn typed_patch_and_legacy_json_wire_format_round_trip_losslessly() {
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_assignments(&[
                "model=qwen4-35b".into(),
                "api=anthropic".into(),
                "stream=false".into(),
                "context_tokens=131072".into(),
                "temperature=0.3".into(),
                "top_p=auto".into(),
                "stop=END, STOP".into(),
                "reasoning_effort=none".into(),
                "extra_body.seed=42".into(),
                "extra_body.removed=unset".into(),
                "pipeline.subagents=false".into(),
            ])
            .unwrap();

        let json = serde_json::to_string(&overrides).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert!(value["entries"].is_object());
        assert_eq!(value["entries"]["model"]["action"], "set");
        assert_eq!(value["entries"]["model"]["value"], "qwen4-35b");
        assert_eq!(value["entries"]["completion.top_p"]["action"], "unset");
        assert_eq!(
            value["entries"]["extra_body.reasoning_effort"]["value"],
            "\"none\""
        );

        let (decoded, dropped) = ProfileOverrides::restore(&json, &sample_profile()).unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(decoded, overrides);
        assert_eq!(decoded.patch().temperature, Some(FieldPatch::Set(0.3)));
        assert_eq!(decoded.patch().top_p, Some(FieldPatch::Unset));
        assert_eq!(
            decoded.patch().stop,
            Some(FieldPatch::Set(vec!["END".into(), "STOP".into()]))
        );
        assert_eq!(
            decoded.patch().extra_body.get("reasoning_effort"),
            Some(&FieldPatch::Set(Value::String("none".into())))
        );
        assert_eq!(
            decoded.patch().extra_body.get("removed"),
            Some(&FieldPatch::Unset)
        );

        let rebuilt = ProfileOverrides::from_patch(overrides.patch().clone());
        assert_eq!(rebuilt, overrides);
        assert_eq!(
            rebuilt.iter().collect::<Vec<_>>(),
            overrides.iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn restore_drops_corrupted_values_instead_of_failing() {
        let bad = r#"{"entries":{"compact_at_percent":{"action":"set","value":"999"}}}"#;
        let (restored, dropped) = ProfileOverrides::restore(bad, &sample_profile()).unwrap();
        assert!(restored.is_empty());
        assert!(dropped[0].starts_with("compact_at_percent:"), "{dropped:?}");

        let bad_unset = r#"{"entries":{"model":{"action":"unset"}}}"#;
        let (restored, dropped) = ProfileOverrides::restore(bad_unset, &sample_profile()).unwrap();
        assert!(restored.is_empty());
        assert!(dropped[0].starts_with("model:"), "{dropped:?}");
    }

    #[test]
    fn rows_saved_before_the_entries_were_derived_still_load_and_save_unchanged() {
        // Frozen copy of the stored format: one flat `entries` map.
        let stored = r#"{"entries":{
            "completion.temperature":{"action":"set","value":"0.3"},
            "completion.top_p":{"action":"unset"},
            "extra_body.seed":{"action":"set","value":"42"},
            "model":{"action":"set","value":"qwen4"},
            "pipeline.subagents":{"action":"set","value":"false"}
        }}"#;
        let (loaded, dropped) = ProfileOverrides::restore(stored, &sample_profile()).unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(loaded.len(), 5);
        assert_eq!(
            loaded.get("model"),
            Some(OverrideAction::Set("qwen4".into()))
        );
        assert_eq!(loaded.get("top_p"), Some(OverrideAction::Unset));
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::from_str::<Value>(stored).unwrap()
        );
    }

    #[test]
    fn restore_keeps_valid_entries_and_names_each_dropped_one() {
        let stored = r#"{"entries":{
            "retired_setting":{"action":"set","value":"1"},
            "compact_at_percent":{"action":"set","value":"999"},
            "model":{"action":"set","value":"qwen4"},
            "completion.temperature":{"action":"set","value":"0.3"}
        }}"#;
        let (restored, dropped) = ProfileOverrides::restore(stored, &sample_profile()).unwrap();
        assert_eq!(restored.len(), 2);
        assert_eq!(
            restored.get("model"),
            Some(OverrideAction::Set("qwen4".into()))
        );
        assert_eq!(dropped.len(), 2, "{dropped:?}");
        assert!(dropped.iter().any(|d| d.starts_with("retired_setting:")));
        assert!(dropped.iter().any(|d| d.starts_with("compact_at_percent:")));
        assert!(ProfileOverrides::restore("not json", &sample_profile()).is_err());
    }

    #[test]
    fn restore_drops_an_entry_that_only_conflicts_with_the_current_profile() {
        // Valid alone, but the profile it now lands on cannot take it.
        let stored = r#"{"entries":{"max_output_tokens":{"action":"set","value":"900000"}}}"#;
        let mut profile = sample_profile();
        profile.context_tokens = 8192;
        let (restored, dropped) = ProfileOverrides::restore(stored, &profile).unwrap();
        assert!(restored.is_empty());
        assert_eq!(dropped.len(), 1, "{dropped:?}");
    }

    #[test]
    fn every_key_declares_whether_it_is_bound_to_an_endpoint() {
        // A new `FieldSpec` fails this test until its scope is decided here.
        let decided: &[(&str, bool)] = &[
            ("model", true),
            ("base_url", true),
            ("api", true),
            ("stream", false),
            ("stream_usage", true),
            ("tools", false),
            ("context_tokens", true),
            ("max_output_tokens", true),
            ("auto_compact", false),
            ("compact_at_percent", false),
            ("max_attempts", false),
            ("connect_timeout_secs", false),
            ("idle_timeout_secs", false),
            ("request_timeout_secs", false),
            ("reasoning_history", true),
            ("completion.temperature", true),
            ("completion.top_p", true),
            ("completion.top_k", true),
            ("completion.min_p", true),
            ("completion.presence_penalty", true),
            ("completion.frequency_penalty", true),
            ("completion.stop", true),
        ];
        let mut specs: Vec<&str> = FIELD_SPECS.iter().map(|s| s.key).collect();
        let mut listed: Vec<&str> = decided.iter().map(|(key, _)| *key).collect();
        specs.sort_unstable();
        listed.sort_unstable();
        assert_eq!(specs, listed);
        for (key, bound) in decided {
            assert_eq!(ProfileOverrides::is_endpoint_bound(key), *bound, "{key}");
        }
        // Aliases and the group shortcut resolve to their spec.
        assert!(ProfileOverrides::is_endpoint_bound("temperature"));
        assert!(ProfileOverrides::is_endpoint_bound("completion"));
        assert!(ProfileOverrides::is_endpoint_bound("extra_body.custom"));
        assert!(ProfileOverrides::is_endpoint_bound("reasoning_effort"));
        assert!(!ProfileOverrides::is_endpoint_bound("pipeline.enabled"));
        // Unknown keys are not applied to other profiles.
        assert!(ProfileOverrides::is_endpoint_bound("no_such_setting"));
    }

    /// Entries that are valid only together must survive in either key order.
    fn pair_stored(first: (&str, &str), second: (&str, &str)) -> String {
        format!(
            r#"{{"entries":{{"{}":{{"action":"set","value":"{}"}},"{}":{{"action":"set","value":"{}"}}}}}}"#,
            first.0, first.1, second.0, second.1
        )
    }

    #[test]
    fn restore_keeps_entries_that_are_only_valid_together_in_either_key_order() {
        // The base has a large context and output budget. A 4096 context alone
        // cannot hold that output budget, but it can hold the 2048 one.
        let mut base = sample_profile();
        base.context_tokens = 196_608;
        base.max_output_tokens = 8192;
        let alone = r#"{"entries":{"context_tokens":{"action":"set","value":"4096"}}}"#;
        assert_eq!(ProfileOverrides::restore(alone, &base).unwrap().1.len(), 1);

        for stored in [
            pair_stored(("context_tokens", "4096"), ("max_output_tokens", "2048")),
            pair_stored(("max_output_tokens", "2048"), ("context_tokens", "4096")),
        ] {
            let (restored, dropped) = ProfileOverrides::restore(&stored, &base).unwrap();
            assert!(dropped.is_empty(), "{stored} dropped {dropped:?}");
            let effective = restored.apply_to(&base).unwrap();
            assert_eq!(effective.context_tokens, 4096);
            assert_eq!(effective.max_output_tokens, 2048);
        }
    }

    #[test]
    fn restore_drops_only_the_entry_that_cannot_be_valid() {
        let mut base = sample_profile();
        base.context_tokens = 196_608;
        base.max_output_tokens = 8192;
        let stored = r#"{"entries":{
            "context_tokens":{"action":"set","value":"4096"},
            "max_output_tokens":{"action":"set","value":"2048"},
            "temperature":{"action":"set","value":"0.3"},
            "max_attempts":{"action":"set","value":"0"}
        }}"#;
        let (restored, dropped) = ProfileOverrides::restore(stored, &base).unwrap();
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(dropped[0].starts_with("max_attempts:"), "{dropped:?}");
        let effective = restored.apply_to(&base).unwrap();
        assert_eq!(effective.context_tokens, 4096);
        assert_eq!(effective.max_output_tokens, 2048);
        assert_eq!(effective.completion.temperature, Some(0.3));
    }
}
