//! Pure, zero-I/O runtime settings override layer for [`Profile`].
//!
//! Tracks session-local mutations without touching `config.toml`, supports
//! explicit `unset` semantics so server defaults can take over from pinned
//! config values, and validates both at parse time and when applied via
//! [`Profile::validate`].
use super::{
    Api, PipelineSettings, Profile, ReasoningHistory, validate_base_url, validate_extra_body_key,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::BTreeMap;

const COMPLETION_NUMERIC_KEYS: &[&str] = &[
    "completion.temperature",
    "completion.top_p",
    "completion.top_k",
    "completion.min_p",
    "completion.presence_penalty",
    "completion.frequency_penalty",
];

const SUPPORTED_KEYS: &[(&str, &str)] = &[
    ("model", "Model identifier or alias for requests"),
    ("base_url", "Endpoint base HTTP(S) URL"),
    ("api", "Wire protocol: openai or anthropic"),
    ("stream", "Stream responses via SSE (true or false)"),
    ("tools", "Send workspace tool schemas (true or false)"),
    ("context_tokens", "Per-request context window token limit"),
    ("max_output_tokens", "Reserved output token budget"),
    (
        "auto_compact",
        "Automatically compact history near threshold (true or false)",
    ),
    (
        "compact_at_percent",
        "Auto-compaction trigger threshold (50..=90)",
    ),
    (
        "max_attempts",
        "Maximum request attempts on transient errors (1..=20)",
    ),
    ("connect_timeout_secs", "HTTP connect timeout in seconds"),
    (
        "idle_timeout_secs",
        "HTTP stream/read idle timeout in seconds",
    ),
    (
        "request_timeout_secs",
        "Total HTTP request timeout in seconds",
    ),
    (
        "reasoning_history",
        "Include prior assistant reasoning in prompts: send or strip",
    ),
    (
        "completion",
        "Shortcut: completion=auto|unset|none clears all 6 numeric sampling fields",
    ),
    (
        "completion.temperature",
        "Sampling temperature (0.0..=2.0, or auto/unset/none; alias: temperature)",
    ),
    (
        "completion.top_p",
        "Nucleus sampling top_p (0.0..=1.0, or auto/unset/none; alias: top_p)",
    ),
    (
        "completion.top_k",
        "Top-K sampling integer (or auto/unset/none; alias: top_k)",
    ),
    (
        "completion.min_p",
        "Min-P sampling threshold (0.0..=1.0, or auto/unset/none; alias: min_p)",
    ),
    (
        "completion.presence_penalty",
        "Presence penalty (-2.0..=2.0, or auto/unset/none; alias: presence_penalty)",
    ),
    (
        "completion.frequency_penalty",
        "Frequency penalty (-2.0..=2.0, or auto/unset/none; alias: frequency_penalty)",
    ),
    (
        "completion.stop",
        "Stop sequences as CSV or JSON string array (or auto/unset/none; alias: stop)",
    ),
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
];

/// A single runtime override entry applied on top of a base [`Profile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverrideAction {
    /// Set the field to a validated canonical value.
    Set(String),
    /// Explicitly clear an optional field or `extra_body` entry so config defaults
    /// no longer apply.
    Unset,
}

/// Ordered map of canonical profile overrides that apply atomically onto a [`Profile`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileOverrides {
    entries: BTreeMap<String, OverrideAction>,
}

enum ParsedOverride {
    Single(OverrideAction),
    ExpandCompletionAuto,
}

/// Static catalog of supported override keys and brief descriptions.
pub fn supported_keys() -> &'static [(&'static str, &'static str)] {
    SUPPORTED_KEYS
}

/// Format the effective value of `key` on `profile` for status and `/set` displays.
pub fn describe_profile_setting(profile: &Profile, key: &str) -> Option<String> {
    let canonical = canonicalize_key(key).ok()?;
    if canonical == "completion" {
        return Some(describe_completion_summary(profile));
    }
    if let Some(subkey) = canonical.strip_prefix("extra_body.") {
        return Some(match profile.extra_body.get(subkey) {
            Some(value) => serde_json::to_string(value).unwrap_or_else(|_| "set".into()),
            None => "unset".into(),
        });
    }
    if let Some(subkey) = canonical.strip_prefix("pipeline.") {
        let pipeline = serde_json::to_value(&profile.pipeline).ok()?;
        let value = pipeline.get(subkey)?;
        return Some(match value {
            Value::Bool(flag) => flag.to_string(),
            Value::Number(num) => num.to_string(),
            other => other.to_string(),
        });
    }
    Some(match canonical.as_str() {
        "model" => profile.model.clone(),
        "base_url" => profile.base_url.clone(),
        "api" => match profile.api {
            Api::OpenAi => "openai".into(),
            Api::Anthropic => "anthropic".into(),
        },
        "stream" => profile.stream.to_string(),
        "tools" => profile.tools.to_string(),
        "context_tokens" => profile.context_tokens.to_string(),
        "max_output_tokens" => profile.max_output_tokens.to_string(),
        "auto_compact" => profile.auto_compact.to_string(),
        "compact_at_percent" => profile.compact_at_percent.to_string(),
        "max_attempts" => profile.max_attempts.to_string(),
        "connect_timeout_secs" => profile.connect_timeout_secs.to_string(),
        "idle_timeout_secs" => profile.idle_timeout_secs.to_string(),
        "request_timeout_secs" => profile.request_timeout_secs.to_string(),
        "reasoning_history" => match profile.reasoning_history {
            ReasoningHistory::Send => "send".into(),
            ReasoningHistory::Strip => "strip".into(),
        },
        "completion.temperature" => describe_opt(profile.completion.temperature),
        "completion.top_p" => describe_opt(profile.completion.top_p),
        "completion.top_k" => describe_opt(profile.completion.top_k),
        "completion.min_p" => describe_opt(profile.completion.min_p),
        "completion.presence_penalty" => describe_opt(profile.completion.presence_penalty),
        "completion.frequency_penalty" => describe_opt(profile.completion.frequency_penalty),
        "completion.stop" => {
            if profile.completion.stop.is_empty() {
                "unset (server default)".into()
            } else {
                serde_json::to_string(&profile.completion.stop).unwrap_or_else(|_| "set".into())
            }
        }
        _ => return None,
    })
}

impl ProfileOverrides {
    /// Static catalog of supported override keys and brief descriptions.
    pub fn supported_keys() -> &'static [(&'static str, &'static str)] {
        supported_keys()
    }

    /// Format the effective value of `key` on `profile` for status and `/set` displays.
    pub fn describe_profile_setting(profile: &Profile, key: &str) -> Option<String> {
        describe_profile_setting(profile, key)
    }

    /// Parse one `KEY=VALUE` assignment, validate it strictly, and store it.
    pub fn parse_and_apply(&mut self, assignment: &str) -> Result<(String, OverrideAction)> {
        let (raw_key, raw_val) = assignment
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("Expected KEY=VALUE assignment"))?;
        let key = canonicalize_key(raw_key)?;
        match parse_value(&key, raw_val)? {
            ParsedOverride::ExpandCompletionAuto => {
                for field in COMPLETION_NUMERIC_KEYS {
                    self.entries
                        .insert((*field).to_owned(), OverrideAction::Unset);
                }
                Ok(("completion".to_owned(), OverrideAction::Unset))
            }
            ParsedOverride::Single(action) => {
                self.entries.insert(key.clone(), action.clone());
                Ok((key, action))
            }
        }
    }

    /// Parse and apply a batch of `KEY=VALUE` assignments atomically.
    pub fn apply_assignments(&mut self, assignments: &[String]) -> Result<()> {
        let mut next = self.clone();
        for assignment in assignments {
            next.parse_and_apply(assignment)?;
        }
        self.entries = next.entries;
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
                .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case("pipeline"))
            {
                format!("{trimmed}={raw_val}")
            } else {
                format!("pipeline.{trimmed}={raw_val}")
            };
            next.parse_and_apply(&normalized)?;
        }
        self.entries = next.entries;
        Ok(())
    }

    /// Override `model` with a non-empty model ID or alias.
    pub fn set_model(&mut self, model: impl Into<String>) -> Result<()> {
        let model = model.into();
        self.parse_and_apply(&format!("model={model}"))?;
        Ok(())
    }

    /// Override `base_url` with a validated HTTP(S) URL.
    pub fn set_base_url(&mut self, url: impl Into<String>) -> Result<()> {
        let url = url.into();
        self.parse_and_apply(&format!("base_url={url}"))?;
        Ok(())
    }

    /// Explicitly mark an optional sampling or `extra_body` key as [`OverrideAction::Unset`].
    pub fn unset_field(&mut self, key: &str) -> Result<Vec<String>> {
        let canonical = canonicalize_key(key)?;
        if canonical == "completion" {
            let mut affected = Vec::with_capacity(COMPLETION_NUMERIC_KEYS.len());
            for field in COMPLETION_NUMERIC_KEYS {
                self.entries
                    .insert((*field).to_owned(), OverrideAction::Unset);
                affected.push((*field).to_owned());
            }
            return Ok(affected);
        }
        if canonical.starts_with("completion.") || canonical.starts_with("extra_body.") {
            self.entries
                .insert(canonical.clone(), OverrideAction::Unset);
            return Ok(vec![canonical]);
        }
        bail!(
            "Cannot unset '{canonical}'; only completion sampling fields and extra_body.* keys can be unset (use reset to revert an override to config.toml)"
        );
    }

    /// Revert override(s) for `key` back to the underlying `config.toml` value.
    ///
    /// Returns `true` if any active override was removed. `"completion"` resets
    /// all `completion.*` overrides; `"extra_body"` resets all `extra_body.*`;
    /// `"pipeline"` resets all `pipeline.*`.
    pub fn reset_key(&mut self, key: &str) -> Result<bool> {
        let canonical = canonicalize_key(key)?;
        match canonical.as_str() {
            "completion" => Ok(remove_prefix(&mut self.entries, "completion.")),
            "extra_body" => Ok(remove_prefix(&mut self.entries, "extra_body.")),
            "pipeline" => Ok(remove_prefix(&mut self.entries, "pipeline.")),
            _ => {
                if let Some(subkey) = canonical.strip_prefix("pipeline.") {
                    ensure_known_pipeline_key(subkey)?;
                }
                Ok(self.entries.remove(&canonical).is_some())
            }
        }
    }

    /// Remove all runtime overrides.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&self, key: &str) -> Option<&OverrideAction> {
        let canonical = canonicalize_key(key).ok()?;
        self.entries.get(&canonical)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &OverrideAction)> {
        self.entries
            .iter()
            .map(|(key, action)| (key.as_str(), action))
    }

    /// Return a new [`Profile`] with all overrides applied and validated via [`Profile::validate`].
    ///
    /// Never mutates `base`.
    pub fn apply_to(&self, base: &Profile) -> Result<Profile> {
        let mut profile = base.clone();
        let mut pipeline_assignments = Vec::new();
        for (key, action) in &self.entries {
            if let Some(subkey) = key.strip_prefix("pipeline.") {
                match action {
                    OverrideAction::Set(val) => {
                        pipeline_assignments.push(format!("{subkey}={val}"))
                    }
                    OverrideAction::Unset => bail!("pipeline.{subkey} cannot be unset"),
                }
                continue;
            }
            if let Some(subkey) = key.strip_prefix("extra_body.") {
                match action {
                    OverrideAction::Set(json_text) => {
                        let value: Value = serde_json::from_str(json_text).with_context(|| {
                            format!("Invalid JSON override for extra_body.{subkey}")
                        })?;
                        profile.extra_body.insert(subkey.to_owned(), value);
                    }
                    OverrideAction::Unset => {
                        profile.extra_body.remove(subkey);
                    }
                }
                continue;
            }
            apply_scalar_or_completion(&mut profile, key, action)?;
        }
        if !pipeline_assignments.is_empty() {
            profile.pipeline = profile.pipeline.updated(&pipeline_assignments)?;
        }
        profile.validate()?;
        Ok(profile)
    }
}

fn remove_prefix(entries: &mut BTreeMap<String, OverrideAction>, prefix: &str) -> bool {
    let keys: Vec<String> = entries
        .keys()
        .filter(|key| key.starts_with(prefix))
        .cloned()
        .collect();
    let changed = !keys.is_empty();
    for key in keys {
        entries.remove(&key);
    }
    changed
}

fn apply_scalar_or_completion(
    profile: &mut Profile,
    key: &str,
    action: &OverrideAction,
) -> Result<()> {
    match (key, action) {
        ("model", OverrideAction::Set(val)) => profile.model = val.clone(),
        ("base_url", OverrideAction::Set(val)) => profile.base_url = val.clone(),
        ("api", OverrideAction::Set(val)) => {
            profile.api = match val.as_str() {
                "openai" => Api::OpenAi,
                "anthropic" => Api::Anthropic,
                other => bail!("Invalid api '{other}'"),
            };
        }
        ("stream", OverrideAction::Set(val)) => profile.stream = val.parse()?,
        ("tools", OverrideAction::Set(val)) => profile.tools = val.parse()?,
        ("context_tokens", OverrideAction::Set(val)) => profile.context_tokens = val.parse()?,
        ("max_output_tokens", OverrideAction::Set(val)) => {
            profile.max_output_tokens = val.parse()?
        }
        ("auto_compact", OverrideAction::Set(val)) => profile.auto_compact = val.parse()?,
        ("compact_at_percent", OverrideAction::Set(val)) => {
            profile.compact_at_percent = val.parse()?
        }
        ("max_attempts", OverrideAction::Set(val)) => {
            let n: usize = val.parse()?;
            profile.max_attempts = u32::try_from(n).context("max_attempts out of range")?;
        }
        ("connect_timeout_secs", OverrideAction::Set(val)) => {
            profile.connect_timeout_secs = val.parse()?
        }
        ("idle_timeout_secs", OverrideAction::Set(val)) => {
            profile.idle_timeout_secs = val.parse()?
        }
        ("request_timeout_secs", OverrideAction::Set(val)) => {
            profile.request_timeout_secs = val.parse()?
        }
        ("reasoning_history", OverrideAction::Set(val)) => {
            profile.reasoning_history = match val.as_str() {
                "send" => ReasoningHistory::Send,
                "strip" => ReasoningHistory::Strip,
                other => bail!("Invalid reasoning_history '{other}'"),
            };
        }
        ("completion.temperature", OverrideAction::Set(val)) => {
            profile.completion.temperature = Some(val.parse()?);
        }
        ("completion.temperature", OverrideAction::Unset) => profile.completion.temperature = None,
        ("completion.top_p", OverrideAction::Set(val)) => {
            profile.completion.top_p = Some(val.parse()?);
        }
        ("completion.top_p", OverrideAction::Unset) => profile.completion.top_p = None,
        ("completion.top_k", OverrideAction::Set(val)) => {
            profile.completion.top_k = Some(val.parse()?);
        }
        ("completion.top_k", OverrideAction::Unset) => profile.completion.top_k = None,
        ("completion.min_p", OverrideAction::Set(val)) => {
            profile.completion.min_p = Some(val.parse()?);
        }
        ("completion.min_p", OverrideAction::Unset) => profile.completion.min_p = None,
        ("completion.presence_penalty", OverrideAction::Set(val)) => {
            profile.completion.presence_penalty = Some(val.parse()?);
        }
        ("completion.presence_penalty", OverrideAction::Unset) => {
            profile.completion.presence_penalty = None
        }
        ("completion.frequency_penalty", OverrideAction::Set(val)) => {
            profile.completion.frequency_penalty = Some(val.parse()?);
        }
        ("completion.frequency_penalty", OverrideAction::Unset) => {
            profile.completion.frequency_penalty = None
        }
        ("completion.stop", OverrideAction::Set(val)) => {
            profile.completion.stop = serde_json::from_str(val)
                .context("Invalid serialized stop sequences in override")?;
        }
        ("completion.stop", OverrideAction::Unset) => profile.completion.stop.clear(),
        (_, OverrideAction::Unset) => bail!("'{key}' cannot be unset"),
        _ => bail!("Unknown override key '{key}'"),
    }
    Ok(())
}

fn canonicalize_key(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "Setting key cannot be empty");
    if let Some((prefix_raw, sub_raw)) = trimmed.split_once('.') {
        let prefix = prefix_raw.trim().to_ascii_lowercase().replace('-', "_");
        match prefix.as_str() {
            "completion" => {
                let sub = sub_raw.trim().to_ascii_lowercase().replace('-', "_");
                ensure!(
                    matches!(
                        sub.as_str(),
                        "temperature"
                            | "top_p"
                            | "top_k"
                            | "min_p"
                            | "presence_penalty"
                            | "frequency_penalty"
                            | "stop"
                    ),
                    "Unknown completion setting 'completion.{sub}'"
                );
                Ok(format!("completion.{sub}"))
            }
            "extra_body" => {
                let sub = sub_raw.trim();
                ensure!(!sub.is_empty(), "extra_body key cannot be empty");
                ensure!(
                    !sub.chars().any(char::is_whitespace)
                        && !sub.bytes().any(|b| b < 32 || b == 127),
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
    } else {
        let norm = trimmed.to_ascii_lowercase().replace('-', "_");
        match norm.as_str() {
            "temperature" | "top_p" | "top_k" | "min_p" | "presence_penalty"
            | "frequency_penalty" | "stop" => Ok(format!("completion.{norm}")),
            "reasoning_effort" => Ok("extra_body.reasoning_effort".into()),
            "model"
            | "base_url"
            | "api"
            | "stream"
            | "tools"
            | "context_tokens"
            | "max_output_tokens"
            | "auto_compact"
            | "compact_at_percent"
            | "max_attempts"
            | "connect_timeout_secs"
            | "idle_timeout_secs"
            | "request_timeout_secs"
            | "reasoning_history"
            | "completion"
            | "extra_body"
            | "pipeline" => Ok(norm),
            _ => bail!("Unknown setting key '{trimmed}'"),
        }
    }
}

fn parse_value(key: &str, raw_value: &str) -> Result<ParsedOverride> {
    let trimmed = raw_value.trim();
    if key == "completion" {
        ensure!(
            is_clear_sampling_token(trimmed),
            "completion shortcut only accepts auto, unset, or none (use completion.<field>=<value> to set a parameter)"
        );
        return Ok(ParsedOverride::ExpandCompletionAuto);
    }
    if key == "extra_body" || key == "pipeline" {
        bail!("Specify a subkey: '{key}.<name>=<value>'");
    }
    if let Some(subkey) = key.strip_prefix("pipeline.") {
        PipelineSettings::default().updated(&[format!("{subkey}={trimmed}")])?;
        return Ok(ParsedOverride::Single(OverrideAction::Set(
            trimmed.to_owned(),
        )));
    }
    if key.starts_with("extra_body.") {
        if trimmed.eq_ignore_ascii_case("unset") {
            return Ok(ParsedOverride::Single(OverrideAction::Unset));
        }
        ensure!(
            !trimmed.is_empty(),
            "{key} value cannot be empty (use unset to remove)"
        );
        let json_val = match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => value,
            Err(_) => Value::String(trimmed.to_owned()),
        };
        return Ok(ParsedOverride::Single(OverrideAction::Set(
            serde_json::to_string(&json_val)?,
        )));
    }
    if let Some(field) = key.strip_prefix("completion.") {
        if is_clear_sampling_token(trimmed) {
            return Ok(ParsedOverride::Single(OverrideAction::Unset));
        }
        return match field {
            "temperature" => Ok(ParsedOverride::Single(OverrideAction::Set(
                parse_bounded_f64(key, trimmed, 0.0, 2.0)?,
            ))),
            "top_p" | "min_p" => Ok(ParsedOverride::Single(OverrideAction::Set(
                parse_bounded_f64(key, trimmed, 0.0, 1.0)?,
            ))),
            "presence_penalty" | "frequency_penalty" => Ok(ParsedOverride::Single(
                OverrideAction::Set(parse_bounded_f64(key, trimmed, -2.0, 2.0)?),
            )),
            "top_k" => {
                let v: u32 = trimmed
                    .parse()
                    .with_context(|| format!("{key} expects a nonnegative integer"))?;
                Ok(ParsedOverride::Single(OverrideAction::Set(v.to_string())))
            }
            "stop" => parse_stop_sequences(trimmed),
            _ => bail!("Unknown completion field '{key}'"),
        };
    }

    let action = match key {
        "model" => {
            ensure!(
                !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("unset"),
                "model is required and cannot be empty or unset"
            );
            OverrideAction::Set(trimmed.to_owned())
        }
        "base_url" => {
            ensure!(
                !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("unset"),
                "base_url is required and cannot be empty or unset"
            );
            validate_base_url(trimmed)?;
            OverrideAction::Set(trimmed.to_owned())
        }
        "api" => match trimmed.to_ascii_lowercase().as_str() {
            "openai" => OverrideAction::Set("openai".into()),
            "anthropic" => OverrideAction::Set("anthropic".into()),
            _ => bail!("api must be 'openai' or 'anthropic'"),
        },
        "stream" | "tools" | "auto_compact" => {
            let b = parse_bool_str(key, trimmed)?;
            OverrideAction::Set(b.to_string())
        }
        "context_tokens" => {
            let n: usize = trimmed
                .parse()
                .with_context(|| format!("{key} expects a positive integer"))?;
            ensure!(
                n > 1024,
                "context_tokens must exceed 1024 (and exceed max_output_tokens by > 1024)"
            );
            OverrideAction::Set(n.to_string())
        }
        "max_output_tokens" => {
            let n: usize = trimmed
                .parse()
                .with_context(|| format!("{key} expects a positive integer"))?;
            ensure!(n > 0, "max_output_tokens must be greater than zero");
            OverrideAction::Set(n.to_string())
        }
        "compact_at_percent" => {
            let n: u8 = trimmed
                .parse()
                .with_context(|| format!("{key} expects an integer between 50 and 90"))?;
            ensure!(
                (50..=90).contains(&n),
                "compact_at_percent must be between 50 and 90"
            );
            OverrideAction::Set(n.to_string())
        }
        "max_attempts" => {
            let n: usize = trimmed
                .parse()
                .with_context(|| format!("{key} expects an integer between 1 and 20"))?;
            ensure!(
                (1..=20).contains(&n),
                "max_attempts must be between 1 and 20"
            );
            OverrideAction::Set(n.to_string())
        }
        "connect_timeout_secs" | "idle_timeout_secs" | "request_timeout_secs" => {
            let n: u64 = trimmed
                .parse()
                .with_context(|| format!("{key} expects a positive integer"))?;
            ensure!(n > 0, "Timeouts must be positive");
            OverrideAction::Set(n.to_string())
        }
        "reasoning_history" => match trimmed.to_ascii_lowercase().as_str() {
            "send" => OverrideAction::Set("send".into()),
            "strip" => OverrideAction::Set("strip".into()),
            _ => bail!("reasoning_history must be 'send' or 'strip'"),
        },
        _ => bail!("Unknown setting key '{key}'"),
    };
    Ok(ParsedOverride::Single(action))
}

fn is_clear_sampling_token(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "unset" | "auto" | "none"
    )
}

fn parse_bool_str(key: &str, trimmed: &str) -> Result<bool> {
    match trimmed.to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("{key} expects true or false"),
    }
}

fn parse_bounded_f64(key: &str, trimmed: &str, min: f64, max: f64) -> Result<String> {
    let val: f64 = trimmed
        .parse()
        .with_context(|| format!("{key} expects a number between {min} and {max}"))?;
    ensure!(
        val.is_finite() && (min..=max).contains(&val),
        "{key} must be a finite number between {min} and {max}"
    );
    Ok(val.to_string())
}

fn parse_stop_sequences(trimmed: &str) -> Result<ParsedOverride> {
    ensure!(
        !trimmed.is_empty(),
        "completion.stop cannot be empty (use unset, auto, or none to clear)"
    );
    let items: Vec<String> = if trimmed.starts_with('[') {
        let parsed: Vec<String> = serde_json::from_str(trimmed)
            .context("completion.stop JSON must be an array of strings")?;
        if parsed.is_empty() {
            return Ok(ParsedOverride::Single(OverrideAction::Unset));
        }
        ensure!(
            parsed.iter().all(|s| !s.is_empty()),
            "completion.stop array cannot contain empty strings"
        );
        parsed
    } else {
        let mut items = Vec::new();
        for part in trimmed.split(',') {
            let part = part.trim();
            ensure!(
                !part.is_empty(),
                "completion.stop CSV cannot contain empty entries"
            );
            items.push(part.to_owned());
        }
        items
    };
    Ok(ParsedOverride::Single(OverrideAction::Set(
        serde_json::to_string(&items)?,
    )))
}

fn ensure_known_pipeline_key(subkey: &str) -> Result<()> {
    let value = serde_json::to_value(PipelineSettings::default())?;
    ensure!(
        value.get(subkey).is_some(),
        "Unknown pipeline setting '{subkey}'"
    );
    Ok(())
}

fn describe_opt<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "unset (server default)".into(), |v| v.to_string())
}

fn describe_completion_summary(profile: &Profile) -> String {
    let c = &profile.completion;
    let mut parts = Vec::new();
    if let Some(v) = c.temperature {
        parts.push(format!("temperature={v}"));
    }
    if let Some(v) = c.top_p {
        parts.push(format!("top_p={v}"));
    }
    if let Some(v) = c.top_k {
        parts.push(format!("top_k={v}"));
    }
    if let Some(v) = c.min_p {
        parts.push(format!("min_p={v}"));
    }
    if let Some(v) = c.presence_penalty {
        parts.push(format!("presence_penalty={v}"));
    }
    if let Some(v) = c.frequency_penalty {
        parts.push(format!("frequency_penalty={v}"));
    }
    if !c.stop.is_empty() {
        parts.push(format!("stop={}", c.stop.join(",")));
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
            Some(&OverrideAction::Set("https://example.test/v1".into()))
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

        // Shortcut completion=auto unsets all 6 numeric fields, preserving stop.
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

        // JSON array stop & unset/none clearing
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

        // `unset` removes the extra_body entry cleanly
        overrides
            .parse_and_apply("extra_body.reasoning_effort=unset")
            .unwrap();
        let removed = overrides.apply_to(&base).unwrap();
        assert!(!removed.extra_body.contains_key("reasoning_effort"));

        // `unset_field` also removes extra_body entries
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

        // Combined cross-field invariant caught by Profile::validate()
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
}
