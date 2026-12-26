//! The declarative table behind runtime overrides: one [`FieldSpec`] per
//! setting key, grouped by section and classified by [`Scope`].

use super::{
    FieldPatch, OverrideAction, ProfilePatch,
    parsers::{
        format_api, format_reasoning_history, is_clear_sampling_token, is_unset_or_auto,
        is_unset_or_none, parse_api, parse_bool, parse_env_var_name, parse_finite_f64, parse_int,
        parse_reasoning_effort, parse_reasoning_history, parse_required_string, parse_role_target,
        parse_stop_into, validate_field,
    },
};
use crate::{Profile, ReasoningEffort};
use anyhow::Result;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Group {
    Scalar,
    /// `routing.*`: where the macro phases and utility calls go.
    Routing,
    CompletionNumeric,
    CompletionStop,
}

impl Group {
    /// The sampling parameters, which `completion=auto` and the displayed
    /// "Sampling" section address together.
    pub(super) fn is_sampling(self) -> bool {
        matches!(self, Self::CompletionNumeric | Self::CompletionStop)
    }
}

/// What an override describes, which decides where it may be applied beyond
/// the profile it was given for, and whether a remote client may set it. Every
/// [`FieldSpec`] declares one, so a new key has to be placed deliberately.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    /// Where requests go or whose credentials they carry: the endpoint and
    /// wire protocol, the credential variable, custom headers and body
    /// fields, transport and certificate settings, and routing to other
    /// profiles. Applied to another profile it would send that profile's
    /// requests to the wrong server with the wrong credentials. A remote
    /// client never sets these.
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
/// [`crate::Secret`], possibly an environment reference) or the name of the
/// environment variable that holds it. Their keys share one name space, as
/// the headers of a profile do.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Header {
    Value,
    Env,
}

impl Header {
    pub(super) const ALL: [Self; 2] = [Self::Value, Self::Env];

    /// `headers` or `env_headers`, the table name in `config.toml`.
    pub(super) fn table(self) -> &'static str {
        match self {
            Self::Value => "headers",
            Self::Env => "env_headers",
        }
    }

    /// The kind and lowercased name a canonical key such as `headers.x-org`
    /// addresses.
    pub(super) fn of_key(key: &str) -> Option<(Self, &str)> {
        let (table, name) = key.split_once('.')?;
        Self::ALL
            .into_iter()
            .find(|kind| kind.table() == table)
            .map(|kind| (kind, name))
    }

    pub(super) fn other(self) -> Self {
        match self {
            Self::Value => Self::Env,
            Self::Env => Self::Value,
        }
    }
}

pub(super) struct FieldSpec {
    pub(super) key: &'static str,
    pub(super) alias: Option<&'static str>,
    pub(super) description: &'static str,
    pub(super) scope: Scope,
    pub(super) group: Group,
    pub(super) parse_into: fn(&mut ProfilePatch, &str) -> Result<OverrideAction>,
    pub(super) unset: Option<fn(&mut ProfilePatch)>,
    pub(super) reset: fn(&mut ProfilePatch) -> bool,
    pub(super) apply: fn(&ProfilePatch, &mut Profile),
    pub(super) describe: fn(&Profile) -> String,
    pub(super) format_patch: fn(&ProfilePatch) -> Option<OverrideAction>,
    pub(super) merge: fn(&mut ProfilePatch, &ProfilePatch),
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

macro_rules! nested_scalar_spec {
    (
        $key:literal, $scope:ident, $group:ident, $desc:literal, $patch_f:ident,
        $parse:expr, read: $read:expr, write: $write:expr
    ) => {
        FieldSpec {
            key: $key,
            alias: None,
            description: $desc,
            scope: Scope::$scope,
            group: Group::$group,
            parse_into: |patch, raw| {
                let val = ($parse)($key, raw)?;
                let write: fn(&mut Profile, _) = $write;
                validate_field($key, |p| write(p, val))?;
                patch.$patch_f = Some(val);
                Ok(OverrideAction::Set(val.to_string()))
            },
            unset: None,
            reset: |patch| patch.$patch_f.take().is_some(),
            apply: |patch, p| {
                let write: fn(&mut Profile, _) = $write;
                if let Some(v) = patch.$patch_f {
                    write(p, v);
                }
            },
            describe: |p| {
                let read: fn(&Profile) -> _ = $read;
                read(p).to_string()
            },
            format_patch: |patch| patch.$patch_f.map(|v| OverrideAction::Set(v.to_string())),
            merge: |dst, src| {
                if src.$patch_f.is_some() {
                    dst.$patch_f = src.$patch_f;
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

macro_rules! routing_role_spec {
    ($key:literal, $desc:literal, $patch_f:ident, $role_f:ident) => {
        opt_field_spec!(
            $key, Destination, Routing, $desc, $patch_f,
            parse: parse_role_target, format: ToString::to_string, clears: is_unset_or_none,
            read: |p| p.routing.$role_f.clone(), write: |p, v| p.routing.$role_f = v
        )
    };
}

#[rustfmt::skip]
pub(super) const FIELD_SPECS: &[FieldSpec] = &[
    scalar_spec!("model", Model, "Model ID or alias", model, parse_required_string),
    scalar_spec!("base_url", Destination, "API base URL", base_url, parse_required_string),
    scalar_spec!("api", Destination, "Protocol: openai, openai-responses, anthropic, gemini", api, parse_api, format_api),
    scalar_spec!("stream", Host, "Stream responses (true/false)", stream, parse_bool),
    scalar_spec!("stream_usage", Model, "Request token usage while streaming (true/false)", stream_usage, parse_bool),
    scalar_spec!("tools", Host, "Enable workspace tools (true/false)", tools, parse_bool),
    opt_field_spec!("context_tokens", Model, Scalar, "Max context window, or auto to use the server's limit", context_tokens,
        parse: parse_int::<usize>, format: ToString::to_string, clears: is_unset_or_auto,
        read: |p| p.context_tokens, write: |p, v| p.context_tokens = v),
    scalar_spec!("max_output_tokens", Model, "Max tokens reserved for each reply", max_output_tokens, parse_int::<usize>),
    scalar_spec!("auto_compact", Host, "Auto-compact history near context limit (true/false)", auto_compact, parse_bool),
    scalar_spec!("compact_at_percent", Host, "Auto-compact trigger percent (50–90)", compact_at_percent, parse_int::<u8>),
    scalar_spec!("max_attempts", Host, "Max attempts per request on transient errors (1–20)", max_attempts, parse_int::<u32>),
    scalar_spec!("connect_timeout_secs", Host, "HTTP connect timeout (seconds)", connect_timeout_secs, parse_int::<u64>),
    scalar_spec!("idle_timeout_secs", Host, "Stream idle timeout (seconds)", idle_timeout_secs, parse_int::<u64>),
    scalar_spec!("request_timeout_secs", Host, "Total request timeout (seconds)", request_timeout_secs, parse_int::<u64>),
    scalar_spec!("reasoning_history", Model, "Prior reasoning in prompts: current_turn, send, strip", reasoning_history, parse_reasoning_history, format_reasoning_history),
    opt_field_spec!("reasoning_effort", Model, Scalar, "Reasoning effort: none, minimal, low, medium, high, xhigh, max, or unset", reasoning_effort,
        parse: parse_reasoning_effort, format: ReasoningEffort::to_string, clears: is_unset_or_auto,
        read: |p| p.reasoning_effort, write: |p, v| p.reasoning_effort = v),
    opt_field_spec!("reasoning_budget_tokens", Model, Scalar, "Max thinking tokens per reply (or unset)", reasoning_budget_tokens,
        parse: parse_int::<usize>, format: ToString::to_string, clears: is_unset_or_auto,
        read: |p| p.reasoning_budget_tokens, write: |p, v| p.reasoning_budget_tokens = v),
    opt_field_spec!("api_key_env", Destination, Scalar, "Env var holding the API key (or unset)", api_key_env,
        parse: parse_env_var_name, format: Clone::clone, clears: is_unset_or_none,
        read: |p| p.api_key_env.clone(), write: |p, v| {
            // A stored key and a key variable together are invalid, so the
            // newer choice replaces the older.
            if v.is_some() {
                p.api_key = None;
            }
            p.api_key_env = v;
        }),
    routing_role_spec!("routing.planner", "Planner model or profile/model (or unset)", routing_planner, planner),
    routing_role_spec!("routing.implementer", "Implementer model or profile/model (or unset)", routing_implementer, implementer),
    routing_role_spec!("routing.reviewer", "Reviewer model or profile/model (or unset)", routing_reviewer, reviewer),
    routing_role_spec!("routing.small", "Utility model for compaction and memory (or unset)", routing_small, small),
    nested_scalar_spec!("routing.escalate_on_stall", Destination, Routing, "Escalate to reviewer on repeated stalls (true/false)", routing_escalate_on_stall,
        parse_bool, read: |p| p.routing.escalate_on_stall, write: |p, v| p.routing.escalate_on_stall = v),
    nested_scalar_spec!("routing.max_review_cycles", Destination, Routing, "Max implement/review cycles for /plan execute --auto (1–10)", routing_max_review_cycles,
        parse_int::<u8>, read: |p| p.routing.max_review_cycles, write: |p, v| p.routing.max_review_cycles = v),
    completion_spec!("completion.temperature", "temperature", Model, "Temperature, 0.0–2.0 (alias: temperature)", temperature, parse_finite_f64),
    completion_spec!("completion.top_p", "top_p", Model, "Top-p, 0.0–1.0 (alias: top_p)", top_p, parse_finite_f64),
    completion_spec!("completion.top_k", "top_k", Model, "Top-k integer (alias: top_k)", top_k, parse_int::<u32>),
    completion_spec!("completion.min_p", "min_p", Model, "Min-p, 0.0–1.0 (alias: min_p)", min_p, parse_finite_f64),
    completion_spec!("completion.presence_penalty", "presence_penalty", Model, "Presence penalty, -2.0–2.0 (alias: presence_penalty)", presence_penalty, parse_finite_f64),
    completion_spec!("completion.frequency_penalty", "frequency_penalty", Model, "Frequency penalty, -2.0–2.0 (alias: frequency_penalty)", frequency_penalty, parse_finite_f64),
    FieldSpec {
        key: "completion.stop",
        alias: Some("stop"),
        description: "Stop sequences as CSV or JSON array (alias: stop)",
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

pub(super) fn find_spec(canonical_key: &str) -> Option<&'static FieldSpec> {
    FIELD_SPECS.iter().find(|s| s.key == canonical_key)
}
