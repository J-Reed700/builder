//! Applying `KEY=VALUE` assignments, `unset` and reset to a set of overrides,
//! and replaying a stored override.

use super::{
    FieldPatch, OverrideAction, ProfileOverrides,
    fields::{
        FIELD_SPECS, Group, Header, canonicalize_key, find_spec, is_clear_sampling_token,
        parse_env_var_name,
    },
};
use crate::{Api, ModelSettings, PipelineSettings, ReasoningEffort, Secret};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

impl ProfileOverrides {
    pub fn set_model(&mut self, model: impl Into<String>) -> Result<()> {
        self.parse_and_apply(&format!("model={}", model.into()))?;
        Ok(())
    }
    /// Set the reasoning effort without going through `KEY=VALUE` text.
    pub fn set_reasoning_effort(&mut self, level: ReasoningEffort) {
        self.patch.reasoning_effort = Some(FieldPatch::Set(level));
    }
    /// Set the limits a `models` entry puts on its model: the window, output
    /// budget and reasoning it names.
    pub(crate) fn set_model_limits(&mut self, entry: &ModelSettings) {
        if let Some(window) = entry.context_tokens {
            self.patch.context_tokens = Some(FieldPatch::Set(window));
        }
        if let Some(output) = entry.max_output_tokens {
            self.patch.max_output_tokens = Some(output);
        }
        if let Some(level) = entry.reasoning_effort {
            self.set_reasoning_effort(level);
        }
        if let Some(budget) = entry.reasoning_budget_tokens {
            self.patch.reasoning_budget_tokens = Some(FieldPatch::Set(budget));
        }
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
                ensure!(
                    !Api::is_reserved_body_key_anywhere(sub),
                    "extra_body cannot override '{sub}': a request sets it itself"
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
                "Cannot unset '{canonical}'; only optional settings (sampling, key variable, routing targets) and headers.*, env_headers.* and extra_body.* keys can be unset (use reset to revert an override to config.toml)"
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
                    self.patch.pipeline.remove(sub).is_some()
                } else {
                    find_spec(&canonical).is_some_and(|spec| (spec.reset)(&mut self.patch))
                }
            }
        };
        Ok(changed)
    }

    pub(super) fn apply_wire_entry(&mut self, key: &str, action: OverrideAction) -> Result<()> {
        let canonical = canonicalize_key(key)?;
        match action {
            OverrideAction::Unset => {
                self.unset_field(&canonical)?;
            }
            OverrideAction::Set(val) => {
                if let Some(sub) = canonical.strip_prefix("extra_body.") {
                    ensure!(
                        !Api::is_reserved_body_key_anywhere(sub),
                        "extra_body cannot override '{sub}': a request sets it itself"
                    );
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
