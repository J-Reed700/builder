//! Pure, zero-I/O runtime settings override layer for [`Profile`].
//!
//! Tracks session-local mutations in a strongly-typed [`ProfilePatch`] backed
//! by a single declarative [`FIELD_SPECS`] descriptor table, supports explicit
//! `unset` semantics so server defaults override pinned config values, and
//! delegates field validation directly to [`Profile::validate`].
use super::{
    Api, PipelineSettings, Profile, ReasoningEffort, ReasoningHistory, RoleTarget, Secret,
    validate_header_name,
};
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
    pub reasoning_effort: Option<FieldPatch<ReasoningEffort>>,
    pub max_cost_usd: Option<FieldPatch<f64>>,
    pub api_key_env: Option<FieldPatch<String>>,
    pub routing_planner: Option<FieldPatch<RoleTarget>>,
    pub routing_implementer: Option<FieldPatch<RoleTarget>>,
    pub routing_reviewer: Option<FieldPatch<RoleTarget>>,
    pub routing_small: Option<FieldPatch<RoleTarget>>,
    pub routing_escalate_on_stall: Option<bool>,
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
    patch: ProfilePatch,
    project: ProfilePatch,
    cli: ProfilePatch,
}

#[derive(Serialize, Deserialize)]
struct WireOverrides {
    entries: BTreeMap<String, OverrideAction>,
}

impl Serialize for ProfileOverrides {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        // The one place session overrides leave the process: never in plain text.
        self.ensure_storable()
            .map_err(<S::Error as serde::ser::Error>::custom)?;
        WireOverrides {
            entries: self.patch.to_entries(),
        }
        .serialize(s)
    }
}

/// A layer of [`ProfileOverrides`] above the profile, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OverrideLayer {
    Project,
    Session,
    Cli,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Scalar,
    /// `routing.*`: where the macro phases and utility calls go.
    Routing,
    CompletionNumeric,
    CompletionStop,
}

impl Group {
    /// The sampling parameters, which `completion=auto` and the displayed
    /// "Sampling" section address together.
    fn is_sampling(self) -> bool {
        matches!(self, Self::CompletionNumeric | Self::CompletionStop)
    }
}

/// What an override describes, which decides where it may be applied beyond
/// the profile it was given for, and whether a remote client may set it. Every
/// [`FieldSpec`] declares one, so a new key has to be placed deliberately.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Where requests go, whose credentials they carry, or what the host's
    /// owner capped: the endpoint and wire protocol, the credential variable,
    /// custom headers and body fields, transport and certificate settings,
    /// routing to other profiles, and the spend cap. Applied to another
    /// profile it would send that profile's requests to the wrong server with
    /// the wrong credentials. A remote client never sets these.
    Destination,
    /// Tuned for one model: the model, its window and output budget, the
    /// capabilities of its server, sampling and reasoning. Applied to another
    /// profile it would reach it with settings the model never saw. Harmless
    /// to change for one chat on its own profile.
    Model,
    /// How the host drives any model: streaming, tools, compaction, timeouts
    /// and retries. Safe for every profile.
    Host,
}

/// The two kinds of custom request header an override sets: a value (a
/// [`Secret`], possibly an environment reference) or the name of the
/// environment variable that holds it. Their keys share one name space, as
/// the headers of a profile do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Header {
    Value,
    Env,
}

impl Header {
    const ALL: [Self; 2] = [Self::Value, Self::Env];

    /// `headers` or `env_headers`, the table name in `config.toml`.
    fn table(self) -> &'static str {
        match self {
            Self::Value => "headers",
            Self::Env => "env_headers",
        }
    }

    /// The kind and lowercased name a canonical key such as `headers.x-org`
    /// addresses.
    fn of_key(key: &str) -> Option<(Self, &str)> {
        let (table, name) = key.split_once('.')?;
        Self::ALL
            .into_iter()
            .find(|kind| kind.table() == table)
            .map(|kind| (kind, name))
    }

    fn other(self) -> Self {
        match self {
            Self::Value => Self::Env,
            Self::Env => Self::Value,
        }
    }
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

macro_rules! opt_field_spec {
    (
        $key:literal, $scope:ident, $group:ident, $desc:literal, $f:ident,
        parse: $parse:expr, format: $fmt:expr, clears: $is_unset:expr,
        read: $read:expr, write: $write:expr
    ) => {
        FieldSpec {
            key: $key,
            alias: None,
            description: $desc,
            scope: Scope::$scope,
            group: Group::$group,
            parse_into: |patch, raw| {
                if ($is_unset)(raw) {
                    patch.$f = Some(FieldPatch::Unset);
                    return Ok(OverrideAction::Unset);
                }
                let val = ($parse)($key, raw)?;
                let write: fn(&mut Profile, Option<_>) = $write;
                validate_field($key, |p| write(p, Some(val.clone())))?;
                let text: String = ($fmt)(&val);
                patch.$f = Some(FieldPatch::Set(val));
                Ok(OverrideAction::Set(text))
            },
            unset: Some(|patch| patch.$f = Some(FieldPatch::Unset)),
            reset: |patch| patch.$f.take().is_some(),
            apply: |patch, p| {
                let write: fn(&mut Profile, Option<_>) = $write;
                match &patch.$f {
                    Some(FieldPatch::Set(v)) => write(p, Some(v.clone())),
                    Some(FieldPatch::Unset) => write(p, None),
                    None => {}
                }
            },
            describe: |p| {
                let read: fn(&Profile) -> Option<_> = $read;
                read(p).map_or_else(|| "unset".into(), |v| ($fmt)(&v))
            },
            format_patch: |patch| match &patch.$f {
                Some(FieldPatch::Set(v)) => Some(OverrideAction::Set(($fmt)(v))),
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
    scalar_spec!("model", Model, "Model identifier or alias for requests", model, parse_required_string),
    scalar_spec!("base_url", Destination, "Endpoint base HTTP(S) URL", base_url, parse_required_string),
    scalar_spec!("api", Destination, "Wire protocol: openai, openai-responses, anthropic or gemini", api, parse_api, format_api),
    scalar_spec!("stream", Host, "Stream responses via SSE (true or false)", stream, parse_bool),
    scalar_spec!("stream_usage", Model, "Ask streamed OpenAI-compatible responses for token usage (true or false)", stream_usage, parse_bool),
    scalar_spec!("tools", Host, "Send workspace tool schemas (true or false)", tools, parse_bool),
    scalar_spec!("context_tokens", Model, "Per-request context window token limit", context_tokens, parse_int::<usize>),
    scalar_spec!("max_output_tokens", Model, "Reserved output token budget", max_output_tokens, parse_int::<usize>),
    scalar_spec!("auto_compact", Host, "Automatically compact history near threshold (true or false)", auto_compact, parse_bool),
    scalar_spec!("compact_at_percent", Host, "Auto-compaction trigger threshold (50..=90)", compact_at_percent, parse_int::<u8>),
    scalar_spec!("max_attempts", Host, "Maximum request attempts on transient errors (1..=20)", max_attempts, parse_int::<u32>),
    scalar_spec!("connect_timeout_secs", Host, "HTTP connect timeout in seconds", connect_timeout_secs, parse_int::<u64>),
    scalar_spec!("idle_timeout_secs", Host, "HTTP stream/read idle timeout in seconds", idle_timeout_secs, parse_int::<u64>),
    scalar_spec!("request_timeout_secs", Host, "Total HTTP request timeout in seconds", request_timeout_secs, parse_int::<u64>),
    scalar_spec!("reasoning_history", Model, "Include prior assistant reasoning in prompts: send or strip", reasoning_history, parse_reasoning_history, format_reasoning_history),
    opt_field_spec!("reasoning_effort", Model, Scalar, "Reasoning effort: none, minimal, low, medium, high, xhigh or max (or unset for the model's default); /effort shows what a level sends", reasoning_effort,
        parse: parse_reasoning_effort, format: ReasoningEffort::to_string, clears: is_unset_or_auto,
        read: |p| p.reasoning_effort, write: |p, v| p.reasoning_effort = v),
    opt_field_spec!("max_cost_usd", Destination, Scalar, "Spend cap in USD for the session (> 0; needs pricing; or unset)", max_cost_usd,
        parse: parse_finite_f64, format: ToString::to_string, clears: is_unset_or_none,
        read: |p| p.max_cost_usd, write: |p, v| p.max_cost_usd = v),
    opt_field_spec!("api_key_env", Destination, Scalar, "Environment variable that holds the API key (or unset)", api_key_env,
        parse: parse_env_var_name, format: Clone::clone, clears: is_unset_or_none,
        read: |p| p.api_key_env.clone(), write: |p, v| {
            // A stored key and a key variable together are invalid, so the
            // newer choice replaces the older.
            if v.is_some() {
                p.api_key = None;
            }
            p.api_key_env = v;
        }),
    opt_field_spec!("routing.planner", Destination, Routing, "Planner phase target: model or profile/model (or unset)", routing_planner,
        parse: parse_role_target, format: ToString::to_string, clears: is_unset_or_none,
        read: |p| p.routing.planner.clone(), write: |p, v| p.routing.planner = v),
    opt_field_spec!("routing.implementer", Destination, Routing, "Implementer phase target: model or profile/model (or unset)", routing_implementer,
        parse: parse_role_target, format: ToString::to_string, clears: is_unset_or_none,
        read: |p| p.routing.implementer.clone(), write: |p, v| p.routing.implementer = v),
    opt_field_spec!("routing.reviewer", Destination, Routing, "Reviewer phase target: model or profile/model (or unset)", routing_reviewer,
        parse: parse_role_target, format: ToString::to_string, clears: is_unset_or_none,
        read: |p| p.routing.reviewer.clone(), write: |p, v| p.routing.reviewer = v),
    opt_field_spec!("routing.small", Destination, Routing, "Target for utility calls (compaction, memory): model or profile/model (or unset)", routing_small,
        parse: parse_role_target, format: ToString::to_string, clears: is_unset_or_none,
        read: |p| p.routing.small.clone(), write: |p, v| p.routing.small = v),
    FieldSpec {
        key: "routing.escalate_on_stall",
        alias: None,
        description: "Escalate to the reviewer when stall recovery keeps triggering (true or false)",
        scope: Scope::Destination,
        group: Group::Routing,
        parse_into: |patch, raw| {
            let val = parse_bool("routing.escalate_on_stall", raw)?;
            patch.routing_escalate_on_stall = Some(val);
            Ok(OverrideAction::Set(val.to_string()))
        },
        unset: None,
        reset: |patch| patch.routing_escalate_on_stall.take().is_some(),
        apply: |patch, p| {
            if let Some(v) = patch.routing_escalate_on_stall {
                p.routing.escalate_on_stall = v;
            }
        },
        describe: |p| p.routing.escalate_on_stall.to_string(),
        format_patch: |patch| {
            patch
                .routing_escalate_on_stall
                .map(|v| OverrideAction::Set(v.to_string()))
        },
        merge: |dst, src| {
            if src.routing_escalate_on_stall.is_some() {
                dst.routing_escalate_on_stall = src.routing_escalate_on_stall;
            }
        },
    },
    completion_spec!("completion.temperature", "temperature", Model, "Sampling temperature (0.0..=2.0, or auto/unset/none; alias: temperature)", temperature, parse_finite_f64),
    completion_spec!("completion.top_p", "top_p", Model, "Nucleus sampling top_p (0.0..=1.0, or auto/unset/none; alias: top_p)", top_p, parse_finite_f64),
    completion_spec!("completion.top_k", "top_k", Model, "Top-K sampling integer (or auto/unset/none; alias: top_k)", top_k, parse_int::<u32>),
    completion_spec!("completion.min_p", "min_p", Model, "Min-P sampling threshold (0.0..=1.0, or auto/unset/none; alias: min_p)", min_p, parse_finite_f64),
    completion_spec!("completion.presence_penalty", "presence_penalty", Model, "Presence penalty (-2.0..=2.0, or auto/unset/none; alias: presence_penalty)", presence_penalty, parse_finite_f64),
    completion_spec!("completion.frequency_penalty", "frequency_penalty", Model, "Frequency penalty (-2.0..=2.0, or auto/unset/none; alias: frequency_penalty)", frequency_penalty, parse_finite_f64),
    FieldSpec {
        key: "completion.stop",
        alias: Some("stop"),
        description: "Stop sequences as CSV or JSON string array (or auto/unset/none; alias: stop)",
        scope: Scope::Model,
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
                .map_or_else(|| "unset".into(), super::secret::display_env_name),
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
    format!("<env:{}>", super::secret::display_env_name(var))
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
                format!("{key}={}", super::secret::display_env_name(value))
            }
            None => format!("{key}={value}"),
        },
    }
}

impl ProfilePatch {
    pub fn merge_from(&mut self, other: &Self) {
        for spec in FIELD_SPECS {
            (spec.merge)(self, other);
        }
        for kind in Header::ALL {
            self.headers_mut(kind).extend(
                other
                    .headers_of(kind)
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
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

    fn headers_of(&self, kind: Header) -> &BTreeMap<String, FieldPatch<String>> {
        match kind {
            Header::Value => &self.headers,
            Header::Env => &self.env_headers,
        }
    }

    fn headers_mut(&mut self, kind: Header) -> &mut BTreeMap<String, FieldPatch<String>> {
        match kind {
            Header::Value => &mut self.headers,
            Header::Env => &mut self.env_headers,
        }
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

    /// Put every value of this patch onto `profile`. Validation is the
    /// caller's, once, after every layer is on.
    fn apply_onto(&self, profile: &mut Profile) -> Result<()> {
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

    fn to_entries(&self) -> BTreeMap<String, OverrideAction> {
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
    fn entry(&self, canonical_key: &str) -> Option<OverrideAction> {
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

/// The routing roles, in the order the role table lists them.
pub const ROUTING_ROLES: [&str; 4] = ["planner", "implementer", "reviewer", "small"];

/// Every `routing.*` key. A remote client may set them despite their
/// Destination scope: the one explicit exception in
/// [`ProfileOverrides::is_remotely_settable`].
pub const ROUTING_KEYS: [&str; 5] = [
    "routing.planner",
    "routing.implementer",
    "routing.reviewer",
    "routing.small",
    "routing.escalate_on_stall",
];

impl ProfileOverrides {
    /// Whether the session's overrides may be written to the session store.
    /// The store keeps them in plain text, so a header value that is a
    /// literal (not `env:NAME` or `${NAME}`) is refused: whoever sets one
    /// belongs in `config.toml`. Names the header, never its value. `/set`
    /// checks this as it applies, and [`Serialize`] refuses to write what
    /// fails it.
    pub fn ensure_storable(&self) -> Result<()> {
        for (name, patch) in &self.patch.headers {
            if let FieldPatch::Set(value) = patch {
                Secret::reference(value).with_context(|| format!("headers.{name}"))?;
            }
        }
        Ok(())
    }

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
    fn scope_of(key: &str) -> Option<Scope> {
        let canonical = canonicalize_key(key).ok()?;
        match canonical.split_once('.') {
            Some(("extra_body" | "headers" | "env_headers", _)) => Some(Scope::Destination),
            Some(("pipeline", _)) => Some(Scope::Host),
            _ => match canonical.as_str() {
                "completion" | "extra_body" | "headers" | "env_headers" => Some(Scope::Destination),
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
    /// that drive or tune a model, never one that changes where requests go,
    /// whose credentials or certificates they carry, or what the host's owner
    /// capped ([`Scope::Destination`]). A key that names nothing known is not
    /// settable. `model` is chosen through the model grammar, not here.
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
    pub(super) fn layer_keys(&self) -> impl Iterator<Item = (String, OverrideLayer)> {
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
        profile.validate()?;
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
    pub fn set_model(&mut self, model: impl Into<String>) -> Result<()> {
        self.parse_and_apply(&format!("model={}", model.into()))?;
        Ok(())
    }
    /// Set the reasoning effort without going through `KEY=VALUE` text.
    pub fn set_reasoning_effort(&mut self, level: ReasoningEffort) {
        self.patch.reasoning_effort = Some(FieldPatch::Set(level));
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
        } else if matches!(
            key.as_str(),
            "extra_body" | "pipeline" | "headers" | "env_headers"
        ) {
            bail!("Specify a subkey: '{key}.<name>=<value>'");
        } else if let Some((kind, sub)) = Header::of_key(&key) {
            if trimmed.eq_ignore_ascii_case("unset") {
                self.patch
                    .headers_mut(kind)
                    .insert(sub.to_owned(), FieldPatch::Unset);
                OverrideAction::Unset
            } else {
                ensure!(
                    !trimmed.is_empty(),
                    "{key} value cannot be empty (use unset to remove)"
                );
                match kind {
                    Header::Value => {
                        ensure!(
                            !trimmed.bytes().any(|b| b == 127 || (b < 32 && b != b'\t')),
                            "Invalid custom header value; expected a single-line HTTP header"
                        );
                        Secret::typed(trimmed)?;
                    }
                    Header::Env => {
                        parse_env_var_name(&key, trimmed)?;
                    }
                }
                // The newer choice replaces the other kind's of this name.
                self.patch.headers_mut(kind.other()).remove(sub);
                self.patch
                    .headers_mut(kind)
                    .insert(sub.to_owned(), FieldPatch::Set(trimmed.to_owned()));
                OverrideAction::Set(trimmed.to_owned())
            }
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
        } else if let Some((kind, sub)) = Header::of_key(&canonical) {
            self.patch
                .headers_mut(kind)
                .insert(sub.to_owned(), FieldPatch::Unset);
            vec![canonical]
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
                "Cannot unset '{canonical}'; only optional settings (sampling, spend cap, key variable, routing targets) and headers.*, env_headers.* and extra_body.* keys can be unset (use reset to revert an override to config.toml)"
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
                .filter(|s| s.group.is_sampling())
                .fold(false, |any, spec| any | (spec.reset)(&mut self.patch)),
            "routing" => FIELD_SPECS
                .iter()
                .filter(|s| s.group == Group::Routing)
                .fold(false, |any, spec| any | (spec.reset)(&mut self.patch)),
            "headers" => !std::mem::take(&mut self.patch.headers).is_empty(),
            "env_headers" => !std::mem::take(&mut self.patch.env_headers).is_empty(),
            "extra_body" => !std::mem::take(&mut self.patch.extra_body).is_empty(),
            "pipeline" => !std::mem::take(&mut self.patch.pipeline).is_empty(),
            _ => {
                if let Some((kind, sub)) = Header::of_key(&canonical) {
                    self.patch.headers_mut(kind).remove(sub).is_some()
                } else if let Some(sub) = canonical.strip_prefix("extra_body.") {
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
                    // Older stores may hold a literal header value; it is
                    // dropped with a warning and never applied again.
                    self.ensure_storable().map_err(|_| {
                        anyhow::anyhow!(
                            "held a literal value, kept in plain text in the session store and now removed; put it in config.toml or use env:NAME, and consider rotating it if it was a credential"
                        )
                    })?;
                }
            }
        }
        Ok(())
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

fn canonicalize_key(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "Setting key cannot be empty");
    let Some((prefix_raw, sub_raw)) = trimmed.split_once('.') else {
        let norm = trimmed.to_ascii_lowercase().replace('-', "_");
        return match norm.as_str() {
            "completion" | "extra_body" | "pipeline" | "headers" | "env_headers" | "routing" => {
                Ok(norm)
            }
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
        "routing" => {
            let key = format!(
                "routing.{}",
                sub_raw.trim().to_ascii_lowercase().replace('-', "_")
            );
            ensure!(find_spec(&key).is_some(), "Unknown routing setting '{key}'");
            Ok(key)
        }
        prefix @ ("headers" | "env_headers") => Ok(format!(
            "{prefix}.{}",
            validate_header_name(sub_raw.trim())?
        )),
        "extra_body" => {
            let sub = sub_raw.trim();
            ensure!(!sub.is_empty(), "extra_body key cannot be empty");
            ensure!(
                !sub.chars().any(char::is_whitespace) && !sub.bytes().any(|b| b < 32 || b == 127),
                "Invalid extra_body key '{sub}'"
            );
            ensure!(
                !Api::is_reserved_body_key_anywhere(sub),
                "extra_body cannot override '{sub}': a request sets it itself"
            );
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

/// `none` is a reasoning level, so only these clear it.
fn is_unset_or_auto(s: &str) -> bool {
    matches!(s.trim().to_ascii_lowercase().as_str(), "unset" | "auto")
}

fn parse_reasoning_effort(_: &str, s: &str) -> Result<ReasoningEffort> {
    s.parse()
}

fn is_unset_or_none(s: &str) -> bool {
    matches!(s.trim().to_ascii_lowercase().as_str(), "unset" | "none")
}

fn parse_env_var_name(key: &str, s: &str) -> Result<String> {
    let name = s.trim();
    super::secret::check_env_var_name(name).with_context(|| key.to_owned())?;
    Ok(name.to_owned())
}

fn parse_role_target(key: &str, s: &str) -> Result<RoleTarget> {
    let target = RoleTarget::parse(s).with_context(|| format!("{key} is not a valid target"))?;
    target.validate(key)?;
    Ok(target)
}

fn parse_api(_: &str, s: &str) -> Result<Api> {
    s.parse()
}

fn format_api(api: &Api) -> String {
    api.as_str().into()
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
        let (k, _) = overrides
            .parse_and_apply("extra_body.reasoning_effort=none")
            .unwrap();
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
        let affected = o2.unset_field("extra_body.reasoning_effort").unwrap();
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
            "api=bedrock",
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
        assert_eq!(value["entries"]["reasoning_effort"]["value"], "none");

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
            decoded.patch().reasoning_effort,
            Some(FieldPatch::Set(ReasoningEffort::None))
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
    fn portable_flags_survive_a_move_to_another_endpoint_and_bound_ones_do_not() {
        let mut flags = ProfileOverrides::default();
        flags
            .apply_assignments(&[
                "base_url=http://flags.example/v1".into(),
                "model=flag-model".into(),
                "reasoning_effort=high".into(),
                "headers.X-Org=acme".into(),
                "extra_body.k=1".into(),
                "temperature=0.2".into(),
                "stream=false".into(),
                "pipeline.subagents=false".into(),
            ])
            .unwrap();
        let dropped = flags.retain_portable().unwrap();
        assert!(dropped.contains(&"base_url".to_owned()) && dropped.contains(&"model".to_owned()));
        let keys: Vec<String> = flags.iter().map(|(key, _)| key).collect();
        assert_eq!(keys, ["pipeline.subagents", "stream"]);
        // Applied to a profile on another endpoint, nothing of the old one's
        // endpoint arrives.
        let cloud = Profile {
            base_url: "https://cloud.example/v1".into(),
            model: "cloud-model".into(),
            ..Profile::default()
        };
        let session = ProfileOverrides::default().with_cli(&flags);
        let profile = session.apply_to(&cloud).unwrap();
        assert_eq!(profile.base_url, "https://cloud.example/v1");
        assert_eq!(profile.model, "cloud-model");
        assert!(!profile.stream);
    }

    #[test]
    fn remote_clients_may_set_model_and_host_keys_but_no_destination_key() {
        let destination = [
            "base_url",
            "api",
            "api_key_env",
            "max_cost_usd",
            "completion",
            "headers.X-Org",
            "env_headers.X-Org",
            "extra_body.a",
        ];
        for key in destination {
            assert!(!ProfileOverrides::is_remotely_settable(key), "{key}");
            assert!(ProfileOverrides::is_endpoint_bound(key), "{key}");
        }
        for key in [
            "stream",
            "tools",
            "temperature",
            "completion.top_p",
            "reasoning_effort",
            "context_tokens",
            "max_output_tokens",
            "stream_usage",
            "reasoning_history",
            "model",
            "pipeline.enabled",
            "max_attempts",
        ] {
            assert!(ProfileOverrides::is_remotely_settable(key), "{key}");
        }
        assert!(!ProfileOverrides::is_remotely_settable("no_such_setting"));
        // The role routing keys are the one named exception: settable
        // remotely, yet still Destination scope, so still endpoint-bound.
        // One spelling rule: the shared parser's, with `routing_key` its answer.
        for spelled in ["routing .planner", "Routing. Planner", " routing.planner "] {
            assert_eq!(
                ProfileOverrides::routing_key(spelled),
                Some("routing.planner")
            );
            assert!(ProfileOverrides::is_remotely_settable(spelled), "{spelled}");
        }
        assert_eq!(ProfileOverrides::routing_key("temperature"), None);
        assert_eq!(ProfileOverrides::routing_key("routing.nope"), None);
        // The key list and the role list agree.
        let from_roles: Vec<String> = ROUTING_ROLES
            .iter()
            .map(|r| format!("routing.{r}"))
            .collect();
        assert_eq!(from_roles, ROUTING_KEYS[..4]);
        for key in ROUTING_KEYS {
            assert!(ProfileOverrides::is_remotely_settable(key), "{key}");
            assert!(ProfileOverrides::is_endpoint_bound(key), "{key}");
            assert!(ProfileOverrides::scope_of(key) == Some(Scope::Destination));
        }
        // Every other Destination key is still refused remotely.
        for spec in FIELD_SPECS.iter().filter(|s| s.scope == Scope::Destination) {
            assert_eq!(
                ProfileOverrides::is_remotely_settable(spec.key),
                ROUTING_KEYS.contains(&spec.key),
                "{}",
                spec.key
            );
        }
        // Everything but the host-driving keys stays bound to its endpoint.
        for spec in FIELD_SPECS {
            assert_eq!(
                ProfileOverrides::is_endpoint_bound(spec.key),
                spec.scope != Scope::Host,
                "{}",
                spec.key
            );
        }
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
            ("reasoning_effort", true),
            ("max_cost_usd", true),
            ("api_key_env", true),
            ("routing.planner", true),
            ("routing.implementer", true),
            ("routing.reviewer", true),
            ("routing.small", true),
            ("routing.escalate_on_stall", true),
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
        assert!(ProfileOverrides::is_endpoint_bound("headers.X-Org"));
        assert!(ProfileOverrides::is_endpoint_bound("routing"));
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

    /// Everything the stack and `config set` can say about the settings added
    /// with it, in one list of `key=value` assignments.
    const STACK_KEYS: &[&str] = &[
        "max_cost_usd=2.5",
        "api_key_env=BUILDER_TEST_KEY",
        "routing.planner=cloud/big",
        "routing.implementer=small-model",
        "routing.reviewer=cloud/",
        "routing.small=tiny",
        "routing.escalate_on_stall=true",
        "headers.X-Org=env:BUILDER_TEST_ORG",
        "headers.X-Plain=Bearer ${BUILDER_TEST_PLAIN}",
    ];

    #[test]
    fn spend_cap_key_variable_routing_and_headers_apply_validate_and_clear() {
        let mut base = sample_profile();
        base.api_key = Some(Secret::Literal("stored".into()));
        base.headers
            .insert("x-org".into(), Secret::Literal("old".into()));
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_assignments(
                &STACK_KEYS
                    .iter()
                    .map(|k| (*k).into())
                    .collect::<Vec<String>>(),
            )
            .unwrap();
        let profile = overrides.apply_to(&base).unwrap();
        assert_eq!(profile.max_cost_usd, Some(2.5));
        assert_eq!(profile.api_key_env.as_deref(), Some("BUILDER_TEST_KEY"));
        assert!(
            profile.api_key.is_none(),
            "a key variable replaces a stored key"
        );
        assert_eq!(
            profile.routing.planner.as_ref().unwrap().to_string(),
            "cloud/big"
        );
        assert_eq!(
            profile.routing.implementer.as_ref().unwrap().to_string(),
            "small-model"
        );
        assert_eq!(
            profile.routing.reviewer.as_ref().unwrap().to_string(),
            "cloud/"
        );
        assert_eq!(profile.routing.small.as_ref().unwrap().to_string(), "tiny");
        assert!(profile.routing.escalate_on_stall);
        // A header replaces the one it names whatever the case; the others stay.
        assert_eq!(profile.headers.len(), 2);
        assert!(matches!(
            profile.headers.get("x-org"),
            Some(Secret::Literal(v)) if v == "env:BUILDER_TEST_ORG"
        ));
        assert!(
            matches!(profile.headers.get("x-plain"), Some(Secret::Literal(v)) if v == "Bearer ${BUILDER_TEST_PLAIN}")
        );

        // Each clears again, and clearing a header removes the stored one.
        for key in [
            "max_cost_usd",
            "api_key_env",
            "routing.planner",
            "routing.small",
            "headers.X-Org",
        ] {
            overrides.unset_field(key).unwrap();
        }
        let cleared = overrides.apply_to(&base).unwrap();
        assert_eq!(cleared.max_cost_usd, None);
        assert_eq!(cleared.api_key_env, None);
        assert!(cleared.routing.planner.is_none() && cleared.routing.small.is_none());
        assert!(!cleared.headers.contains_key("x-org"));
        assert!(
            cleared.routing.reviewer.is_some(),
            "only the named keys were cleared"
        );

        // reset_key goes back to the profile's own value; group names reset every member.
        assert!(overrides.reset_key("routing").unwrap());
        assert!(overrides.reset_key("headers").unwrap());
        assert!(!overrides.reset_key("headers").unwrap());
        assert!(overrides.reset_key("max_cost_usd").unwrap());
        assert!(
            overrides
                .apply_to(&base)
                .unwrap()
                .routing
                .reviewer
                .is_none()
        );
        assert_eq!(overrides.apply_to(&base).unwrap().headers.len(), 1);
    }

    #[test]
    fn the_new_keys_reject_bad_values_and_leave_the_overrides_unchanged() {
        for bad in [
            "max_cost_usd=0",
            "max_cost_usd=-1",
            "max_cost_usd=lots",
            "api_key_env=not a name",
            "api_key_env=1BAD",
            "routing.planner=",
            "routing.planner=/model",
            "routing.escalate_on_stall=maybe",
            "routing.bogus=x",
            "routing=planner",
            "headers.Host=evil.test",
            "headers.Bad Name=x",
            "headers.X-Ok=two\nlines",
            "headers.X-Ok=",
            "headers=x",
        ] {
            let mut overrides = ProfileOverrides::default();
            assert!(overrides.parse_and_apply(bad).is_err(), "{bad}");
            assert!(overrides.is_empty(), "{bad} left a partial override");
        }
    }

    #[test]
    fn a_header_value_is_never_shown_as_typed() {
        let mut overrides = ProfileOverrides::default();
        let (key, action) = overrides
            .parse_and_apply("headers.Authorization=Bearer ${BUILDER_TEST_TOKEN}")
            .unwrap();
        assert_eq!(key, "headers.authorization");
        assert_eq!(
            describe_override(&key, &action),
            "headers.authorization=<env:BUILDER_TEST_TOKEN>"
        );
        let (key, action) = overrides
            .parse_and_apply("headers.X-Org=env:BUILDER_TEST_ORG")
            .unwrap();
        assert_eq!(
            describe_override(&key, &action),
            "headers.x-org=<env:BUILDER_TEST_ORG>"
        );
        assert_eq!(
            describe_override("headers.x-org", &OverrideAction::Unset),
            "headers.x-org=unset"
        );
        assert_eq!(
            describe_override("model", &OverrideAction::Set("qwen".into())),
            "model=qwen"
        );

        let profile = overrides.apply_to(&sample_profile()).unwrap();
        for key in [
            "headers.Authorization",
            "headers.x-org",
            "headers.x-missing",
        ] {
            let shown = describe_profile_setting(&profile, key).unwrap();
            assert!(!shown.contains("Bearer"), "{key}: {shown}");
        }
        assert_eq!(
            describe_profile_setting(&profile, "headers.AUTHORIZATION").as_deref(),
            Some("<env:BUILDER_TEST_TOKEN>")
        );
        assert_eq!(
            describe_profile_setting(&profile, "headers.x-missing").as_deref(),
            Some("unset")
        );
    }

    #[test]
    fn restore_is_a_fixpoint_and_order_free_over_the_new_keys() {
        let mut base = sample_profile();
        base.context_tokens = 196_608;
        base.max_output_tokens = 8192;
        let mut every_key: Vec<String> = STACK_KEYS.iter().map(|k| (*k).into()).collect();
        // Keys that are valid only together sit among them.
        every_key.extend([
            "context_tokens=4096".into(),
            "max_output_tokens=2048".into(),
        ]);
        let all = {
            let mut overrides = ProfileOverrides::default();
            overrides.apply_assignments(&every_key).unwrap();
            overrides
        };
        let wire = |overrides: &ProfileOverrides| serde_json::to_string(overrides).unwrap();
        let expected = all.apply_to(&base).unwrap();

        // Whatever order the entries are stored in, all of them survive and
        // the profile is the same.
        for rotation in 0..every_key.len() {
            for reversed in [false, true] {
                let mut order = every_key.clone();
                order.rotate_left(rotation);
                if reversed {
                    order.reverse();
                }
                let mut stored = serde_json::Map::new();
                for assignment in &order {
                    let (key, value) = assignment.split_once('=').unwrap();
                    let canonical = canonicalize_key(key).unwrap();
                    stored.insert(
                        canonical,
                        serde_json::json!({"action": "set", "value": value}),
                    );
                }
                let json = serde_json::json!({ "entries": stored }).to_string();
                let (restored, dropped) = ProfileOverrides::restore(&json, &base).unwrap();
                assert!(dropped.is_empty(), "{order:?} dropped {dropped:?}");
                assert_eq!(restored.apply_to(&base).unwrap().routing, expected.routing);
                assert_eq!(
                    restored.apply_to(&base).unwrap().max_cost_usd,
                    expected.max_cost_usd
                );
                assert_eq!(
                    restored.apply_to(&base).unwrap().headers.len(),
                    expected.headers.len()
                );
                assert_eq!(restored.apply_to(&base).unwrap().context_tokens, 4096);
                // Restoring what restore returned changes nothing.
                let (again, dropped) = ProfileOverrides::restore(&wire(&restored), &base).unwrap();
                assert!(dropped.is_empty());
                assert_eq!(wire(&again), wire(&restored));
                assert_eq!(restored, again);
            }
        }
    }

    #[test]
    fn restore_drops_a_new_key_whose_value_no_longer_validates() {
        let stored = r#"{"entries":{
            "max_cost_usd":{"action":"set","value":"-3"},
            "routing.small":{"action":"set","value":"tiny"},
            "headers.host":{"action":"set","value":"x"},
            "routing.reviewer":{"action":"unset"}
        }}"#;
        let (restored, dropped) = ProfileOverrides::restore(stored, &sample_profile()).unwrap();
        let names: Vec<&str> = dropped
            .iter()
            .map(|d| d.split(':').next().unwrap())
            .collect();
        assert_eq!(names, ["headers.host", "max_cost_usd"]);
        let kept: Vec<String> = restored.iter().map(|(key, _)| key).collect();
        assert_eq!(kept, ["routing.reviewer", "routing.small"]);
    }

    #[test]
    fn project_values_and_flags_apply_in_layer_order_and_never_reach_the_saved_form() {
        let base = sample_profile();
        let layer = |assignment: &str| {
            let mut layer = ProfileOverrides::default();
            layer.apply_assignments(&[assignment.into()]).unwrap();
            layer
        };
        let mut session = ProfileOverrides::default();
        session
            .apply_assignments(&["temperature=0.2".into(), "tools=false".into()])
            .unwrap();
        let layered = session
            .clone()
            .with_project(&layer("temperature=0.9"))
            .with_cli(&layer("tools=true"));
        let profile = layered.apply_to(&base).unwrap();
        assert_eq!(
            profile.completion.temperature,
            Some(0.2),
            "the session beats the project"
        );
        assert!(profile.tools, "a flag beats the session");

        // Only the session's own entries are listed, counted and saved.
        assert_eq!(
            layered.iter().map(|(key, _)| key).collect::<Vec<_>>(),
            ["completion.temperature", "tools"]
        );
        assert_eq!(layered.len(), 2);
        assert_eq!(
            serde_json::to_string(&layered).unwrap(),
            serde_json::to_string(&session).unwrap()
        );
        // `get` answers for whichever layer is in force.
        assert_eq!(
            layered.get("tools"),
            Some(OverrideAction::Set("true".into()))
        );
        assert_eq!(
            layered.get("temperature"),
            Some(OverrideAction::Set("0.2".into()))
        );
        // The saved form of a profile has none of the layers or any per-model entry.
        let mut with_entry = base.clone();
        with_entry.models.insert(
            base.model.clone(),
            crate::config::ModelSettings {
                stream: Some(false),
                ..Default::default()
            },
        );
        assert!(
            !layered.apply_to(&with_entry).unwrap().stream,
            "the preset applies at runtime"
        );
        let stored = layered.apply_to_stored(&with_entry).unwrap();
        assert!(stored.stream, "no per-model entry in a stored profile");
        assert!(!stored.tools, "the session's own value, not the flag's");
        assert_eq!(stored.completion.temperature, Some(0.2));
    }

    #[test]
    fn reasoning_effort_is_a_typed_level_where_none_is_a_level_and_unset_clears() {
        let mut base = sample_profile();
        let mut overrides = ProfileOverrides::default();
        for level in ReasoningEffort::ALL {
            let (key, action) = overrides
                .parse_and_apply(&format!(
                    "reasoning_effort={}",
                    level.as_str().to_uppercase()
                ))
                .unwrap();
            assert_eq!(
                (key.as_str(), action),
                ("reasoning_effort", OverrideAction::Set(level.to_string()))
            );
            assert_eq!(
                overrides.apply_to(&base).unwrap().reasoning_effort,
                Some(level)
            );
        }
        // `none` turns reasoning off; it is not the way to clear the setting.
        overrides.parse_and_apply("reasoning_effort=none").unwrap();
        base.reasoning_effort = Some(ReasoningEffort::High);
        assert_eq!(
            overrides.apply_to(&base).unwrap().reasoning_effort,
            Some(ReasoningEffort::None)
        );
        for clear in ["unset", "auto"] {
            overrides
                .parse_and_apply(&format!("reasoning_effort={clear}"))
                .unwrap();
            assert_eq!(
                overrides.apply_to(&base).unwrap().reasoning_effort,
                None,
                "{clear}"
            );
        }
        overrides.reset_key("reasoning_effort").unwrap();
        assert_eq!(
            overrides.apply_to(&base).unwrap().reasoning_effort,
            Some(ReasoningEffort::High),
            "reset returns to the profile's own level"
        );
        let mut unset = ProfileOverrides::default();
        assert_eq!(
            unset.unset_field("reasoning_effort").unwrap(),
            ["reasoning_effort"]
        );
        assert_eq!(unset.apply_to(&base).unwrap().reasoning_effort, None);

        let error = overrides
            .parse_and_apply("reasoning_effort=turbo")
            .unwrap_err();
        let message = format!("{error:#}");
        for level in ReasoningEffort::ALL {
            assert!(message.contains(level.as_str()), "{message}");
        }
        // The catalog entry names every level, so `/set` lists what is valid.
        let (_, description) = supported_keys()
            .iter()
            .find(|(key, _)| *key == "reasoning_effort")
            .unwrap();
        for level in ReasoningEffort::ALL {
            assert!(description.contains(level.as_str()), "{description}");
        }
        // It describes one model's request, so it never reaches another endpoint.
        assert!(ProfileOverrides::is_endpoint_bound("reasoning_effort"));
    }

    #[test]
    fn a_session_effort_wins_over_the_models_entry_which_wins_over_the_profile() {
        let mut base = sample_profile();
        base.reasoning_effort = Some(ReasoningEffort::Low);
        base.models.insert(
            "thinker".into(),
            crate::config::ModelSettings {
                reasoning_effort: Some(ReasoningEffort::High),
                ..Default::default()
            },
        );
        let mut overrides = ProfileOverrides::default();
        assert_eq!(
            overrides.apply_to(&base).unwrap().reasoning_effort,
            Some(ReasoningEffort::Low)
        );
        overrides.set_model("thinker").unwrap();
        assert_eq!(
            overrides.apply_to(&base).unwrap().reasoning_effort,
            Some(ReasoningEffort::High)
        );
        overrides.parse_and_apply("reasoning_effort=none").unwrap();
        assert_eq!(
            overrides.apply_to(&base).unwrap().reasoning_effort,
            Some(ReasoningEffort::None)
        );
    }

    #[test]
    fn env_headers_name_a_variable_and_are_shown_as_one() {
        let mut overrides = ProfileOverrides::default();
        let (key, action) = overrides
            .parse_and_apply("env_headers.X-Org=BUILDER_TEST_ORG")
            .unwrap();
        assert_eq!(key, "env_headers.x-org");
        assert_eq!(
            describe_override(&key, &action),
            "env_headers.x-org=<env:BUILDER_TEST_ORG>"
        );
        let profile = overrides.apply_to(&sample_profile()).unwrap();
        assert_eq!(
            profile.env_headers.get("x-org").map(String::as_str),
            Some("BUILDER_TEST_ORG")
        );
        assert_eq!(
            describe_profile_setting(&profile, "env_headers.X-ORG").as_deref(),
            Some("<env:BUILDER_TEST_ORG>")
        );
        assert_eq!(
            describe_profile_setting(&profile, "env_headers.x-none").as_deref(),
            Some("unset")
        );

        // A value is not a variable name, and is never repeated back.
        for bad in [
            "env_headers.X-Org=sk-live-secret",
            "env_headers.X-Org=",
            "env_headers.Host=HOME",
            "env_headers=HOME",
        ] {
            let error = ProfileOverrides::default()
                .parse_and_apply(bad)
                .unwrap_err();
            assert!(!format!("{error:#}").contains("sk-live-secret"), "{bad}");
        }

        // Both kinds share one name space: the newer choice replaces the older.
        let mut base = sample_profile();
        base.headers
            .insert("x-org".into(), Secret::Literal("literal".into()));
        let effective = overrides.apply_to(&base).unwrap();
        assert!(effective.headers.is_empty() && effective.env_headers.len() == 1);
        overrides
            .parse_and_apply("headers.x-org=env:BACK_VAR")
            .unwrap();
        assert!(!overrides.iter().any(|(key, _)| key == "env_headers.x-org"));
        let effective = overrides.apply_to(&sample_profile()).unwrap();
        assert!(effective.env_headers.is_empty() && effective.headers.len() == 1);

        // Unset removes its own kind only; reset and the wire form cover it too.
        overrides
            .parse_and_apply("env_headers.X-Org=BUILDER_TEST_ORG")
            .unwrap();
        overrides.unset_field("env_headers.x-org").unwrap();
        assert_eq!(
            overrides.get("env_headers.x-org"),
            Some(OverrideAction::Unset)
        );
        assert!(overrides.reset_key("env_headers").unwrap());
        overrides
            .parse_and_apply("env_headers.X-Team=TEAM_VAR")
            .unwrap();
        let json = serde_json::to_string(&overrides).unwrap();
        let (restored, dropped) = ProfileOverrides::restore(&json, &sample_profile()).unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(restored, overrides);
        assert!(ProfileOverrides::is_endpoint_bound("env_headers.x-team"));
    }

    #[test]
    fn the_api_description_names_every_protocol() {
        let description = FIELD_SPECS
            .iter()
            .find(|spec| spec.key == "api")
            .unwrap()
            .description;
        for api in Api::ALL {
            assert!(description.contains(api.as_str()), "{description}");
        }
    }

    /// A recognisable secret inside every malformed typed form never comes
    /// back in an error from `/set`.
    #[test]
    fn set_errors_never_echo_the_rejected_text() {
        for bad in [
            "headers.X-Key=env:sk-live-SECRET123",
            "headers.X-Key=tok-${SECRET 123}",
            "headers.X-Key=tok-${SECRET123",
            "headers.X-Key=\u{7f}SECRET123",
            "headers.X-Key={env:SECRET123}",
            "headers.X-Key=Bearer {env:SECRET123}",
            "env_headers.X-Key=sk-live-SECRET123",
            "api_key_env=sk-live-SECRET123",
            "api_key_env=SECRET 123",
        ] {
            let error = format!(
                "{:#}",
                ProfileOverrides::default()
                    .parse_and_apply(bad)
                    .expect_err(bad)
            );
            assert!(!error.contains("SECRET"), "{bad} -> {error}");
        }
    }

    #[test]
    fn a_literal_header_value_is_never_stored_in_the_session_database() {
        // Typed, a literal applies (`config set` writes it to the user's own
        // file, `--set` never stores it)...
        let mut overrides = ProfileOverrides::default();
        overrides
            .parse_and_apply("headers.Authorization=Bearer plain-secret")
            .unwrap();
        let profile = overrides.apply_to(&sample_profile()).unwrap();
        assert!(profile.headers.contains_key("authorization"));
        // ...but the session's own overrides refuse to be stored with it.
        let error = overrides.ensure_storable().unwrap_err();
        assert!(!format!("{error:#}").contains("plain-secret"), "{error:#}");
        assert!(format!("{error:#}").contains("headers.authorization"));
        let error = serde_json::to_string(&overrides).unwrap_err();
        assert!(!error.to_string().contains("plain-secret"), "{error}");
        // A reference stores fine, and so does everything else.
        let mut stored = ProfileOverrides::default();
        stored
            .apply_assignments(&[
                "headers.Authorization=Bearer ${BUILDER_TEST_TOKEN}".into(),
                "temperature=0.2".into(),
            ])
            .unwrap();
        stored.ensure_storable().unwrap();
        assert!(
            serde_json::to_string(&stored)
                .unwrap()
                .contains("${BUILDER_TEST_TOKEN}")
        );
        // An older store that holds a literal drops it on restore, with a
        // warning that names the header and never the value.
        let json = r#"{"entries":{"headers.x-old":{"action":"set","value":"plain-secret"},"temperature":{"action":"set","value":"0.4"}}}"#;
        let (restored, dropped) = ProfileOverrides::restore(json, &sample_profile()).unwrap();
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(dropped[0].contains("headers.x-old") && !dropped[0].contains("plain-secret"));
        assert!(dropped[0].contains("consider rotating"), "{dropped:?}");
        let profile = restored.apply_to(&sample_profile()).unwrap();
        assert!(profile.headers.is_empty());
        assert_eq!(profile.completion.temperature, Some(0.4));
    }
}
