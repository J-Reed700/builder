//! Key canonicalization and typed value parsers for runtime overrides.

use super::{
    FieldPatch, OverrideAction, ProfilePatch,
    fields::{FIELD_SPECS, find_spec},
};
use crate::{
    Api, PipelineSettings, Profile, ReasoningEffort, ReasoningHistory, RoleTarget,
    validate_header_name,
};
use anyhow::{Context, Result, bail, ensure};
use std::str::FromStr;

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
            Ok(format!("extra_body.{sub}"))
        }
        "pipeline" => {
            let sub = sub_raw.trim().to_ascii_lowercase().replace('-', "_");
            ensure!(!sub.is_empty(), "pipeline setting key cannot be empty");
            ensure_known_pipeline_key(&sub)?;
            Ok(format!("pipeline.{sub}"))
        }
        _ => bail!("Unknown setting key '{trimmed}'"),
    }
}

fn ensure_known_pipeline_key(sub: &str) -> Result<()> {
    let value = serde_json::to_value(PipelineSettings::default())?;
    ensure!(value.get(sub).is_some(), "Unknown pipeline setting '{sub}'");
    Ok(())
}

pub(super) fn validate_field(key: &str, apply: impl FnOnce(&mut Profile)) -> Result<()> {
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

pub(super) fn parse_required_string(key: &str, s: &str) -> Result<String> {
    ensure!(
        !s.is_empty() && !s.eq_ignore_ascii_case("unset"),
        "{key} is required and cannot be empty or unset"
    );
    Ok(s.to_owned())
}

/// `none` is a reasoning level, so only these clear it.
pub(super) fn is_unset_or_auto(s: &str) -> bool {
    matches!(s.trim().to_ascii_lowercase().as_str(), "unset" | "auto")
}

pub(super) fn parse_reasoning_effort(_: &str, s: &str) -> Result<ReasoningEffort> {
    s.parse()
}

pub(super) fn is_unset_or_none(s: &str) -> bool {
    matches!(s.trim().to_ascii_lowercase().as_str(), "unset" | "none")
}

pub(super) fn parse_env_var_name(key: &str, s: &str) -> Result<String> {
    let name = s.trim();
    crate::secret::check_env_var_name(name).with_context(|| key.to_owned())?;
    Ok(name.to_owned())
}

pub(super) fn parse_role_target(key: &str, s: &str) -> Result<RoleTarget> {
    let target = RoleTarget::parse(s).with_context(|| format!("{key} is not a valid target"))?;
    target.validate(key)?;
    Ok(target)
}

pub(super) fn parse_api(_: &str, s: &str) -> Result<Api> {
    s.parse()
}

pub(super) fn format_api(api: &Api) -> String {
    api.as_str().into()
}

pub(super) fn parse_reasoning_history(_: &str, s: &str) -> Result<ReasoningHistory> {
    match s.to_ascii_lowercase().as_str() {
        "send" => Ok(ReasoningHistory::Send),
        "current_turn" | "current-turn" => Ok(ReasoningHistory::CurrentTurn),
        "strip" => Ok(ReasoningHistory::Strip),
        _ => bail!("reasoning_history must be 'current_turn', 'send', or 'strip'"),
    }
}

pub(super) fn format_reasoning_history(h: &ReasoningHistory) -> String {
    match h {
        ReasoningHistory::Send => "send",
        ReasoningHistory::CurrentTurn => "current_turn",
        ReasoningHistory::Strip => "strip",
    }
    .into()
}

pub(super) fn parse_bool(key: &str, s: &str) -> Result<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("{key} expects true or false"),
    }
}

pub(super) fn parse_int<T: FromStr>(key: &str, s: &str) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    s.parse()
        .with_context(|| format!("{key} expects a nonnegative integer"))
}

pub(super) fn parse_finite_f64(key: &str, s: &str) -> Result<f64> {
    let val: f64 = s
        .parse()
        .with_context(|| format!("{key} expects a finite number"))?;
    ensure!(val.is_finite(), "{key} must be a finite number");
    Ok(if val == 0.0 { 0.0 } else { val })
}

pub(super) fn parse_stop_into(patch: &mut ProfilePatch, trimmed: &str) -> Result<OverrideAction> {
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
