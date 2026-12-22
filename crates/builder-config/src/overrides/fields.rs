//! The declarative table behind runtime overrides: one [`FieldSpec`] per
//! setting key, the key grammar that maps typed text onto it, and the value
//! parsers the table uses.

use super::{FieldPatch, OverrideAction, ProfilePatch};
use crate::{Api, Profile, ReasoningEffort, ReasoningHistory, RoleTarget, validate_header_name};
use anyhow::{Context, Result, bail, ensure};
use std::str::FromStr;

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
    /// profiles. Applied to another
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
pub(super) const FIELD_SPECS: &[FieldSpec] = &[
    scalar_spec!("model", Model, "Model identifier or alias for requests", model, parse_required_string),
    scalar_spec!("base_url", Destination, "Endpoint base HTTP(S) URL", base_url, parse_required_string),
    scalar_spec!("api", Destination, "Wire protocol: openai, openai-responses, anthropic or gemini", api, parse_api, format_api),
    scalar_spec!("stream", Host, "Stream responses via SSE (true or false)", stream, parse_bool),
    scalar_spec!("stream_usage", Model, "Ask streamed OpenAI-compatible responses for token usage (true or false)", stream_usage, parse_bool),
    scalar_spec!("tools", Host, "Send workspace tool schemas (true or false)", tools, parse_bool),
    opt_field_spec!("context_tokens", Model, Scalar, "Most context a request may fill (or auto for what the server reports)", context_tokens,
        parse: parse_int::<usize>, format: ToString::to_string, clears: is_unset_or_auto,
        read: |p| p.context_tokens, write: |p, v| p.context_tokens = v),
    scalar_spec!("max_output_tokens", Model, "Reserved output token budget", max_output_tokens, parse_int::<usize>),
    scalar_spec!("auto_compact", Host, "Automatically compact history near threshold (true or false)", auto_compact, parse_bool),
    scalar_spec!("compact_at_percent", Host, "Auto-compaction trigger threshold (50..=90)", compact_at_percent, parse_int::<u8>),
    scalar_spec!("max_attempts", Host, "Maximum request attempts on transient errors (1..=20)", max_attempts, parse_int::<u32>),
    scalar_spec!("connect_timeout_secs", Host, "HTTP connect timeout in seconds", connect_timeout_secs, parse_int::<u64>),
    scalar_spec!("idle_timeout_secs", Host, "HTTP stream/read idle timeout in seconds", idle_timeout_secs, parse_int::<u64>),
    scalar_spec!("request_timeout_secs", Host, "Total HTTP request timeout in seconds", request_timeout_secs, parse_int::<u64>),
    scalar_spec!("reasoning_history", Model, "Include prior assistant reasoning in prompts: current_turn, send, or strip", reasoning_history, parse_reasoning_history, format_reasoning_history),
    opt_field_spec!("reasoning_effort", Model, Scalar, "Reasoning effort: none, minimal, low, medium, high, xhigh or max (or unset for the model's default); /effort shows what a level sends", reasoning_effort,
        parse: parse_reasoning_effort, format: ReasoningEffort::to_string, clears: is_unset_or_auto,
        read: |p| p.reasoning_effort, write: |p, v| p.reasoning_effort = v),
    opt_field_spec!("reasoning_budget_tokens", Model, Scalar, "Maximum thinking tokens per turn (or unset for unrestricted)", reasoning_budget_tokens,
        parse: parse_int::<usize>, format: ToString::to_string, clears: is_unset_or_auto,
        read: |p| p.reasoning_budget_tokens, write: |p, v| p.reasoning_budget_tokens = v),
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
    FieldSpec {
        key: "routing.max_review_cycles",
        alias: None,
        description: "Maximum automated Implement <-> Review cycles for /plan execute --auto (1..=10)",
        scope: Scope::Destination,
        group: Group::Routing,
        parse_into: |patch, raw| {
            let val = parse_int::<u8>("routing.max_review_cycles", raw)?;
            patch.routing_max_review_cycles = Some(val);
            Ok(OverrideAction::Set(val.to_string()))
        },
        unset: None,
        reset: |patch| patch.routing_max_review_cycles.take().is_some(),
        apply: |patch, p| {
            if let Some(v) = patch.routing_max_review_cycles {
                p.routing.max_review_cycles = v;
            }
        },
        describe: |p| p.routing.max_review_cycles.to_string(),
        format_patch: |patch| {
            patch
                .routing_max_review_cycles
                .map(|v| OverrideAction::Set(v.to_string()))
        },
        merge: |dst, src| {
            if src.routing_max_review_cycles.is_some() {
                dst.routing_max_review_cycles = src.routing_max_review_cycles;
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

pub(super) fn find_spec(canonical_key: &str) -> Option<&'static FieldSpec> {
    FIELD_SPECS.iter().find(|s| s.key == canonical_key)
}

pub(super) fn canonicalize_key(raw: &str) -> Result<String> {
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
        scratch.context_tokens = Some(usize::MAX / 2);
    }
    apply(&mut scratch);
    scratch.validate()
}

pub(super) fn is_clear_sampling_token(s: &str) -> bool {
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

pub(super) fn parse_env_var_name(key: &str, s: &str) -> Result<String> {
    let name = s.trim();
    crate::secret::check_env_var_name(name).with_context(|| key.to_owned())?;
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
        "current_turn" | "current-turn" => Ok(ReasoningHistory::CurrentTurn),
        "strip" => Ok(ReasoningHistory::Strip),
        _ => bail!("reasoning_history must be 'current_turn', 'send', or 'strip'"),
    }
}

fn format_reasoning_history(h: &ReasoningHistory) -> String {
    match h {
        ReasoningHistory::Send => "send",
        ReasoningHistory::CurrentTurn => "current_turn",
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
