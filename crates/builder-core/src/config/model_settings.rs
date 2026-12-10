//! What a profile knows about one model it serves: tuned settings
//! ([`ModelSettings`], under `[profiles.<name>.models."<id>"]`) and what the
//! model costs ([`ModelPricing`]).
use super::{Api, CompletionOptions, Profile, ReasoningEffort, ReasoningHistory};
use crate::protocol::Usage;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Token prices in USD per million tokens.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelPricing {
    pub input_per_million: f64,
    pub output_per_million: f64,
    /// Price of prompt tokens served from the provider's cache. Cached tokens
    /// cost the plain input price when this is unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_per_million: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_per_million: Option<f64>,
}

impl ModelPricing {
    pub fn validate(&self) -> Result<()> {
        for (value, field) in [
            (Some(self.input_per_million), "pricing.input_per_million"),
            (Some(self.output_per_million), "pricing.output_per_million"),
            (
                self.cache_read_per_million,
                "pricing.cache_read_per_million",
            ),
            (
                self.cache_write_per_million,
                "pricing.cache_write_per_million",
            ),
        ] {
            ensure!(
                value.is_none_or(|v| v.is_finite() && v >= 0.0),
                "{field} must be finite and non-negative"
            );
        }
        Ok(())
    }

    /// The cost in USD of one response, from what the server reported. A
    /// provider's prompt count includes its cached and cache-written tokens;
    /// each is charged at its own rate, which is the plain input price when
    /// the pricing does not set one. Counts the server left out cost nothing.
    pub fn cost_of(&self, usage: &Usage) -> f64 {
        let prompt = usage.effective_prompt_tokens().unwrap_or(0);
        let cached = usage.effective_cached_tokens().unwrap_or(0).min(prompt);
        let written = usage
            .cache_creation_tokens
            .unwrap_or(0)
            .min(prompt - cached);
        let output = usage.effective_completion_tokens().unwrap_or(0);
        let read_rate = self
            .cache_read_per_million
            .unwrap_or(self.input_per_million);
        let write_rate = self
            .cache_write_per_million
            .unwrap_or(self.input_per_million);
        ((prompt - cached - written) as f64 * self.input_per_million
            + cached as f64 * read_rate
            + written as f64 * write_rate
            + output as f64 * self.output_per_million)
            / 1_000_000.0
    }
}

/// Settings tuned to one model, applied over its profile whenever that model
/// is selected (see [`Profile::effective_for_model`]). Every field is
/// optional: what is unset keeps the profile's value.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_history: Option<ReasoningHistory>,
    /// How hard this model reasons, over the profile's level; `none` turns
    /// reasoning off for a model whose profile asks for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    #[serde(skip_serializing_if = "CompletionOptions::is_empty")]
    pub completion: CompletionOptions,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

impl ModelSettings {
    /// Check what this entry says on its own. Whether its window and output
    /// budget fit together once laid over the profile is checked by
    /// [`Profile::validate`], which sees both.
    pub fn validate(&self, model: &str, api: Api) -> Result<()> {
        ensure!(
            self.context_tokens != Some(0),
            "models.\"{model}\".context_tokens must be positive"
        );
        ensure!(
            self.max_output_tokens != Some(0),
            "models.\"{model}\".max_output_tokens must be positive"
        );
        self.completion.validate()?;
        self.extra_body
            .keys()
            .try_for_each(|key| api.check_body_key(key))?;
        if let Some(pricing) = &self.pricing {
            pricing.validate()?;
        }
        Ok(())
    }

    /// The override keys (`context_tokens`, `completion.top_p`, ...) this
    /// entry sets, for saying where an effective value came from.
    pub(super) fn set_keys(&self) -> Vec<String> {
        let flags = [
            ("context_tokens", self.context_tokens.is_some()),
            ("max_output_tokens", self.max_output_tokens.is_some()),
            ("reasoning_history", self.reasoning_history.is_some()),
            ("reasoning_effort", self.reasoning_effort.is_some()),
            ("stream", self.stream.is_some()),
            ("tools", self.tools.is_some()),
            (
                "completion.temperature",
                self.completion.temperature.is_some(),
            ),
            ("completion.top_p", self.completion.top_p.is_some()),
            ("completion.top_k", self.completion.top_k.is_some()),
            ("completion.min_p", self.completion.min_p.is_some()),
            (
                "completion.presence_penalty",
                self.completion.presence_penalty.is_some(),
            ),
            (
                "completion.frequency_penalty",
                self.completion.frequency_penalty.is_some(),
            ),
            ("completion.stop", !self.completion.stop.is_empty()),
        ];
        flags
            .into_iter()
            .filter(|(_, set)| *set)
            .map(|(key, _)| key.to_owned())
            .chain(
                self.extra_body
                    .keys()
                    .map(|key| format!("extra_body.{key}")),
            )
            .collect()
    }

    /// Put every setting this entry makes onto `profile`.
    pub(super) fn apply_to(&self, profile: &mut Profile) {
        if let Some(value) = self.context_tokens {
            profile.context_tokens = value;
        }
        if let Some(value) = self.max_output_tokens {
            profile.max_output_tokens = value;
        }
        if let Some(value) = self.reasoning_history {
            profile.reasoning_history = value;
        }
        if let Some(value) = self.reasoning_effort {
            profile.reasoning_effort = Some(value);
        }
        if let Some(value) = self.stream {
            profile.stream = value;
        }
        if let Some(value) = self.tools {
            profile.tools = value;
        }
        profile.completion.merge_from(&self.completion);
        profile.extra_body.extend(self.extra_body.clone());
        if let Some(pricing) = &self.pricing {
            profile.pricing = Some(pricing.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(source: &str) -> Profile {
        toml::from_str(source).expect("profile parses")
    }

    #[test]
    fn a_model_entry_overlays_the_profile_and_leaves_the_rest_alone() {
        let profile = profile(
            r#"
model = "big"
context_tokens = 65536
max_output_tokens = 8192
stream = true
[completion]
temperature = 0.7
top_p = 0.9
[extra_body]
keep = 1
[models."small"]
context_tokens = 16384
max_output_tokens = 2048
stream = false
reasoning_history = "send"
[models."small".completion]
temperature = 0.1
[models."small".extra_body]
added = true
[models."small".pricing]
input_per_million = 0.4
output_per_million = 1.6
"#,
        );
        let small = profile.effective_for_model("small");
        assert_eq!(small.model, "small");
        assert_eq!(
            (small.context_tokens, small.max_output_tokens),
            (16384, 2048)
        );
        assert!(!small.stream);
        assert_eq!(small.reasoning_history, ReasoningHistory::Send);
        // A sampling value the entry sets is replaced; one it leaves is kept.
        assert_eq!(small.completion.temperature, Some(0.1));
        assert_eq!(small.completion.top_p, Some(0.9));
        assert_eq!(small.extra_body.len(), 2);
        assert_eq!(small.pricing.as_ref().unwrap().input_per_million, 0.4);
        small.validate().unwrap();

        // A model with no entry gets the profile's own settings, renamed.
        let other = profile.effective_for_model("unlisted");
        assert_eq!(other.model, "unlisted");
        assert_eq!(other.context_tokens, 65536);
        assert!(other.pricing.is_none());
        // The profile is not changed by asking.
        assert_eq!(profile.context_tokens, 65536);
        assert_eq!(profile.model, "big");
    }

    #[test]
    fn a_model_entry_whose_budget_does_not_fit_the_profile_is_rejected() {
        // Valid alone, invalid once laid over a 65536-token profile.
        let mut profile = Profile::default();
        profile.models.insert(
            "wide".into(),
            ModelSettings {
                max_output_tokens: Some(65_000),
                ..ModelSettings::default()
            },
        );
        let message = format!("{:#}", profile.validate().unwrap_err());
        assert!(
            message.contains("models.\"wide\"") && message.contains("Context budget"),
            "{message}"
        );
        profile.models.get_mut("wide").unwrap().context_tokens = Some(200_000);
        profile.validate().unwrap();
    }

    #[test]
    fn a_model_entry_rejects_unknown_keys_and_invalid_values() {
        assert!(toml::from_str::<Profile>("[models.\"m\"]\nbase_url = \"http://x/v1\"\n").is_err());
        for bad in [
            ModelSettings {
                context_tokens: Some(0),
                ..ModelSettings::default()
            },
            ModelSettings {
                completion: CompletionOptions {
                    top_p: Some(1.5),
                    ..CompletionOptions::default()
                },
                ..ModelSettings::default()
            },
            ModelSettings {
                extra_body: BTreeMap::from([("messages".into(), serde_json::json!([]))]),
                ..ModelSettings::default()
            },
            ModelSettings {
                pricing: Some(ModelPricing {
                    input_per_million: -1.0,
                    ..ModelPricing::default()
                }),
                ..ModelSettings::default()
            },
        ] {
            assert!(bad.validate("m", Api::OpenAi).is_err(), "{bad:?}");
        }
        let gemini_body = ModelSettings {
            extra_body: BTreeMap::from([("contents".into(), serde_json::json!([]))]),
            ..ModelSettings::default()
        };
        assert!(gemini_body.validate("m", Api::Gemini).is_err());
        assert!(gemini_body.validate("m", Api::OpenAi).is_ok());
        let mut profile = Profile::default();
        profile.models.insert(" ".into(), ModelSettings::default());
        assert!(profile.validate().is_err());
    }

    fn usage(prompt: u64, cached: u64, written: u64, output: u64) -> Usage {
        Usage {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(output),
            cached_tokens: Some(cached),
            cache_creation_tokens: Some(written),
            timings: None,
        }
    }

    #[test]
    fn pricing_costs_each_kind_of_token_at_its_own_rate() {
        let pricing = ModelPricing {
            input_per_million: 2.0,
            output_per_million: 8.0,
            cache_read_per_million: Some(0.5),
            cache_write_per_million: Some(2.5),
        };
        // 500k uncached at $2 + 400k cached at $0.5 + 100k written at $2.5 + 250k out at $8.
        let usd = pricing.cost_of(&usage(1_000_000, 400_000, 100_000, 250_000));
        assert!((usd - 3.45).abs() < 1e-9, "{usd}");
        // Without cache prices every prompt token costs the input price.
        let plain = ModelPricing {
            cache_read_per_million: None,
            cache_write_per_million: None,
            ..pricing.clone()
        };
        assert!((plain.cost_of(&usage(1_000_000, 400_000, 100_000, 0)) - 2.0).abs() < 1e-9);
        // Counts that exceed the prompt cannot make the cost negative.
        assert!(pricing.cost_of(&usage(100, 5_000, 5_000, 0)) >= 0.0);
        // What the server did not report costs nothing.
        assert_eq!(pricing.cost_of(&Usage::default()), 0.0);
        pricing.validate().unwrap();
        for bad in [f64::NAN, f64::INFINITY, -0.01] {
            let invalid = ModelPricing {
                output_per_million: bad,
                ..pricing.clone()
            };
            assert!(invalid.validate().is_err(), "{bad}");
        }
    }
}
