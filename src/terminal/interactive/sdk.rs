//! Headless CI/SDK helpers for `builder run`:
//! - Model prices and USD cost estimates (`--max-budget-usd`)
//! - JSON Schema loading and recursive validation (`--json-schema`)
//! - Structured `json` and NDJSON `stream-json` event framing
//! - NDJSON `stream-json` input parsing

use crate::cli::{InputFormat, OutputFormat};
use anyhow::{Context, Result, bail, ensure};
use builder_app::agent::AgentEvent;
use builder_core::domain::usage::ModelUsage;
use builder_provider::Event;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    io::{self, Write},
};

/// SDK options forwarded from `builder run` CLI flags.
#[derive(Debug, Clone, Default)]
pub(crate) struct RunSdkOptions {
    pub(crate) output_format: OutputFormat,
    pub(crate) input_format: InputFormat,
    pub(crate) json_schema: Option<String>,
    pub(crate) max_budget_usd: Option<f64>,
    /// Extra system instructions applied as turn context when resuming an
    /// existing `--session` (for new sessions they are appended directly to
    /// the stored system prompt).
    pub(crate) append_system_prompt: Option<String>,
}

/// Standard USD prices per million tokens, `(model, input, cached input,
/// output)`, by the name [`price_name`] gives a model. A model that is not here
/// has no known price and is never taken for a similar one: `gpt-5.5-pro` costs
/// 24 times what `gpt-5` does. Cache writes and the higher rates some models
/// have for very long prompts are not counted, so a cost is an estimate.
const PRICES: &[(&str, f64, f64, f64)] = &[
    ("claude-fable-5-2", 8.0, 0.2, 40.0),
    ("claude-fable-5-1", 10.0, 0.25, 50.0),
    ("claude-fable-5", 10.0, 1.0, 50.0),
    ("claude-opus-5-6", 4.0, 0.2, 20.0),
    ("claude-opus-5-5", 4.0, 0.2, 20.0),
    ("claude-opus-5", 5.0, 0.5, 25.0),
    ("claude-opus-4-8", 5.0, 0.5, 25.0),
    ("claude-opus-4-7", 5.0, 0.5, 25.0),
    ("claude-opus-4-6", 5.0, 0.5, 25.0),
    ("claude-opus-4-5", 5.0, 0.5, 25.0),
    ("claude-opus-4-1", 15.0, 1.5, 75.0),
    ("claude-opus-4", 15.0, 1.5, 75.0),
    ("claude-3-opus", 15.0, 1.5, 75.0),
    ("claude-sonnet-5-6", 2.0, 0.1, 10.0),
    ("claude-sonnet-5-5", 2.0, 0.1, 10.0),
    ("claude-sonnet-5", 2.0, 0.2, 10.0),
    ("claude-sonnet-4-6", 3.0, 0.3, 15.0),
    ("claude-sonnet-4-5", 3.0, 0.3, 15.0),
    ("claude-sonnet-4", 3.0, 0.3, 15.0),
    ("claude-3-7-sonnet", 3.0, 0.3, 15.0),
    ("claude-3-5-sonnet", 3.0, 0.3, 15.0),
    ("claude-haiku-5-5", 0.1, 0.01, 0.5),
    ("claude-haiku-4-5", 1.0, 0.1, 5.0),
    ("claude-3-5-haiku", 0.8, 0.08, 4.0),
    ("claude-3-haiku", 0.25, 0.03, 1.25),
    ("gpt-5-6-sol", 5.0, 0.5, 30.0),
    ("gpt-5-6-terra", 2.0, 0.2, 12.0),
    ("gpt-5-6-luna", 0.2, 0.02, 1.2),
    ("gpt-5-5", 5.0, 0.5, 30.0),
    ("gpt-5-5-pro", 30.0, 30.0, 180.0),
    ("gpt-5-4", 2.5, 0.25, 15.0),
    ("gpt-5-4-pro", 30.0, 30.0, 180.0),
    ("gpt-5-4-mini", 0.75, 0.075, 4.5),
    ("gpt-5-4-nano", 0.2, 0.02, 1.25),
    ("gpt-5-3-codex", 1.75, 0.175, 14.0),
    ("gpt-5-2", 1.75, 0.175, 14.0),
    ("gpt-5-2-pro", 21.0, 21.0, 168.0),
    ("gpt-5-1", 1.25, 0.125, 10.0),
    ("gpt-5", 1.25, 0.125, 10.0),
    ("gpt-5-mini", 0.25, 0.025, 2.0),
    ("gpt-5-nano", 0.05, 0.005, 0.4),
    ("gpt-4-1", 2.0, 0.5, 8.0),
    ("gpt-4-1-mini", 0.4, 0.1, 1.6),
    ("gpt-4-1-nano", 0.1, 0.025, 0.4),
    ("gpt-4o", 2.5, 1.25, 10.0),
    ("gpt-4o-mini", 0.15, 0.075, 0.6),
    ("o1", 15.0, 7.5, 60.0),
    ("o3", 2.0, 0.5, 8.0),
    ("o3-mini", 1.1, 0.55, 4.4),
    ("o4-mini", 1.1, 0.275, 4.4),
    ("gemini-2-5-pro", 1.25, 0.31, 10.0),
    ("gemini-2-5-flash", 0.15, 0.0375, 0.6),
    ("gemini-2-0-flash", 0.1, 0.025, 0.4),
    ("deepseek-reasoner", 0.55, 0.14, 2.19),
    ("deepseek-chat", 0.27, 0.07, 1.1),
];

/// The name `model` has in [`PRICES`]: without the provider's prefix, a
/// `:variant`, a snapshot date or `-latest`, and with dashes for dots, since
/// `anthropic/claude-opus-4.1` and `claude-opus-4-1-20250805` are one model.
fn price_name(model: &str) -> String {
    let lower = model.trim().to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    let name = name.split([':', '@']).next().unwrap_or(name);
    let name = name
        .rsplit_once("anthropic.")
        .map_or(name, |(_, model)| model)
        .replace('.', "-");
    let mut parts: Vec<&str> = name.split('-').collect();
    let number = |part: &str, len| part.len() == len && part.bytes().all(|b| b.is_ascii_digit());
    // `…-20250805-v1` on Bedrock.
    if let [.., date, version] = parts[..]
        && number(date, 8)
        && version.starts_with('v')
    {
        parts.pop();
    }
    if let [_, .., last] = parts[..]
        && (last == "latest" || number(last, 8))
    {
        parts.pop();
    } else if let [_, .., year, month, day] = parts[..]
        && number(year, 4)
        && number(month, 2)
        && number(day, 2)
    {
        parts.truncate(parts.len() - 3);
    }
    parts.join("-")
}

/// What calls cost. A model without a known price is free on a local endpoint;
/// anywhere else its cost is unknown, never zero. The ledger names models, not
/// endpoints, so which one a name stands for comes from what this run used,
/// then from the profiles that name it, then from the endpoint in use.
#[derive(Debug, Clone, Default)]
pub(crate) struct Costs {
    /// Whether the endpoint in use is on this machine or its own network.
    pub(crate) local: bool,
    /// The models this run has used.
    used: Models,
    /// The models the profiles name.
    configured: Models,
}

/// Models by where they run. One name can be in both.
#[derive(Debug, Clone, Default)]
struct Models {
    local: BTreeSet<String>,
    hosted: BTreeSet<String>,
}

impl Models {
    fn note(&mut self, model: &str, local: bool) {
        if !model.is_empty() {
            let side = if local {
                &mut self.local
            } else {
                &mut self.hosted
            };
            side.insert(model.to_owned());
        }
    }

    /// Whether every place `model` is known to run is local; `None` when it is
    /// not known at all.
    fn only_local(&self, model: &str) -> Option<bool> {
        if self.hosted.contains(model) {
            return Some(false);
        }
        self.local.contains(model).then_some(true)
    }
}

impl Costs {
    /// For a session on `profile`, whose ledger can hold models of the other
    /// profiles from before a switch.
    pub(crate) fn new(profile: &builder_config::Profile, config: &builder_config::Config) -> Self {
        let mut costs = Self::default();
        for configured in config.profiles.values() {
            let local = configured.is_local();
            costs.configured.note(&configured.model, local);
            for model in configured.known_models() {
                costs.configured.note(&model, local);
            }
        }
        costs.note_route(&profile.model, profile.is_local());
        costs
    }

    /// The conversation goes on with `model`.
    pub(crate) fn note_route(&mut self, model: &str, local: bool) {
        self.local = local;
        self.note_model(model, local);
    }

    /// A call went to `model`, which need not be the conversation's.
    pub(crate) fn note_model(&mut self, model: &str, local: bool) {
        self.used.note(model, local);
    }

    /// The estimated USD cost of these tokens on `model`, if its price is known.
    pub(crate) fn of(&self, model: &str, prompt: u64, cached: u64, output: u64) -> Option<f64> {
        let name = price_name(model);
        let Some((_, input_price, cached_price, output_price)) =
            PRICES.iter().find(|(priced, ..)| *priced == name)
        else {
            let free = self
                .used
                .only_local(model)
                .or_else(|| self.configured.only_local(model))
                .unwrap_or(self.local);
            return free.then_some(0.0);
        };
        let cached = cached.min(prompt);
        Some(
            ((prompt - cached) as f64 * input_price
                + cached as f64 * cached_price
                + output as f64 * output_price)
                / 1_000_000.0,
        )
    }

    /// The estimated USD cost of a session's ledger; an error names the model
    /// whose price is not known.
    pub(crate) fn total(&self, usage: &[ModelUsage]) -> Result<f64> {
        // Not `sum`, which is -0.0 for a session that used nothing.
        usage.iter().try_fold(0.0, |total, u| {
            self.of(&u.model, u.prompt_tokens, u.cached_tokens, u.output_tokens)
                .map(|cost| total + cost)
                .ok_or_else(|| unpriced(&u.model))
        })
    }
}

/// Why a budget cannot be kept on `model`.
pub(crate) fn unpriced(model: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "--max-budget-usd cannot be kept: Buildog does not know the price of '{model}'. Limit the run with --max-rounds instead"
    )
}

/// The last thing a run says on stdout in the JSON output formats when it
/// failed; nothing for text, whose errors go to stderr alone.
pub(crate) struct Failure<'a> {
    pub(crate) error: &'a anyhow::Error,
    /// The session, its model and its ledger, once there is one.
    pub(crate) session: Option<(&'a str, &'a str, &'a [ModelUsage], &'a Costs)>,
    /// What the model answered, if the answer is what was wrong.
    pub(crate) text: &'a str,
    pub(crate) duration_ms: u64,
}

impl Failure<'_> {
    pub(crate) fn print(&self, format: OutputFormat) {
        match format {
            // The answer is still the answer when something on the way to it
            // failed; what failed is said on stderr.
            OutputFormat::Text => {
                if !self.text.trim().is_empty() {
                    println!("{}", builder::terminal::ui::safe(self.text.trim_end()));
                }
            }
            OutputFormat::StreamJson => {
                NdjsonEmitter::stdout().emit_error(&format!("{:#}", self.error));
            }
            OutputFormat::Json => NdjsonEmitter::stdout().emit_frame(&self.json()),
        }
    }

    fn json(&self) -> Value {
        let mut payload = json!({
            "type": "result",
            "session_id": null,
            "model": null,
            "text": self.text,
            "error": format!("{:#}", self.error),
            "usage": usage_summary_json(&[]),
            "cost_usd": null,
            "duration_ms": self.duration_ms,
            "is_error": true,
        });
        if let Some((session, model, usage, costs)) = self.session {
            payload["session_id"] = json!(session);
            payload["model"] = json!(model);
            payload["usage"] = usage_summary_json(usage);
            payload["cost_usd"] = json!(costs.total(usage).ok());
        }
        payload
    }
}

/// An error whose [`Failure`] is already on stdout, for `main` to say on
/// stderr and exit with.
#[derive(Debug)]
pub(crate) struct Reported(pub(crate) anyhow::Error);

impl std::fmt::Display for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for Reported {}

/// Summarize per-model usage into a single JSON object.
pub(crate) fn usage_summary_json(usage: &[ModelUsage]) -> Value {
    let calls: u64 = usage.iter().map(|u| u.calls).sum();
    let prompt_tokens: u64 = usage.iter().map(|u| u.prompt_tokens).sum();
    let cached_tokens: u64 = usage.iter().map(|u| u.cached_tokens).sum();
    let output_tokens: u64 = usage.iter().map(|u| u.output_tokens).sum();
    json!({
        "calls": calls,
        "prompt_tokens": prompt_tokens,
        "cached_tokens": cached_tokens,
        "output_tokens": output_tokens,
    })
}

/// Load a JSON Schema from an inline JSON string or a filesystem path.
pub(crate) fn load_json_schema(spec: &str) -> Result<Value> {
    let trimmed = spec.trim();
    ensure!(!trimmed.is_empty(), "--json-schema cannot be empty");
    let raw = if trimmed.starts_with('{') {
        trimmed.to_owned()
    } else {
        std::fs::read_to_string(trimmed)
            .with_context(|| format!("Failed to read JSON schema file '{trimmed}'"))?
    };
    let schema: Value = serde_json::from_str(&raw).context("Invalid JSON in --json-schema")?;
    ensure!(
        schema.is_object(),
        "--json-schema must be a JSON Schema object"
    );
    let mut unchecked = BTreeSet::new();
    inspect_schema(&schema, &schema, &mut unchecked, 0)?;
    if !unchecked.is_empty() {
        eprintln!(
            "  ! --json-schema: Buildog does not check {}; the model is told, but an answer that breaks it is accepted",
            unchecked.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    Ok(schema)
}

/// Keywords that restrict a value and that [`Validator`] does not check.
const UNCHECKED: &[&str] = &[
    "$dynamicRef",
    "additionalItems",
    "contains",
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "format",
    "if",
    "maxProperties",
    "minProperties",
    "multipleOf",
    "pattern",
    "patternProperties",
    "prefixItems",
    "propertyNames",
    "unevaluatedItems",
    "unevaluatedProperties",
    "uniqueItems",
];

/// Schemas nested deeper than this, or that refer to themselves without going
/// into the value, are refused instead of followed.
const MAX_SCHEMA_DEPTH: usize = 256;

/// Collect the keywords of `schema` and of the schemas inside it that are not
/// checked; an error if a `$ref` names nothing in `root`.
fn inspect_schema(
    schema: &Value,
    root: &Value,
    unchecked: &mut BTreeSet<&'static str>,
    depth: usize,
) -> Result<()> {
    ensure!(
        depth < MAX_SCHEMA_DEPTH,
        "--json-schema is nested too deeply"
    );
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };
    unchecked.extend(UNCHECKED.iter().filter(|key| obj.contains_key(**key)));
    if obj.get("items").is_some_and(Value::is_array) {
        unchecked.insert("a list of 'items'");
    }
    if let Some(target) = obj.get("$ref") {
        resolve_ref(root, target)?;
    }
    let one = ["items", "additionalProperties", "not"];
    let list = ["allOf", "anyOf", "oneOf"];
    let named = ["properties", "$defs", "definitions"];
    let inner = one
        .iter()
        .filter_map(|key| obj.get(*key))
        .chain(
            list.iter()
                .filter_map(|key| obj.get(*key)?.as_array())
                .flatten(),
        )
        .chain(
            named
                .iter()
                .filter_map(|key| obj.get(*key)?.as_object())
                .flat_map(serde_json::Map::values),
        );
    for schema in inner {
        inspect_schema(schema, root, unchecked, depth + 1)?;
    }
    Ok(())
}

/// The schema a `$ref` names: `#`, or a JSON pointer into the same document.
fn resolve_ref<'a>(root: &'a Value, target: &Value) -> Result<&'a Value> {
    target
        .as_str()
        .and_then(|target| target.strip_prefix('#'))
        .and_then(|pointer| root.pointer(pointer))
        .with_context(|| {
            format!("--json-schema: $ref {target} names nothing in this schema; only references within it (#/$defs/NAME) are followed")
        })
}

/// Build the system-level instruction enforcing `--json-schema` compliance.
pub(crate) fn schema_prompt_instruction(schema: &Value) -> String {
    format!(
        "Respond with ONLY a single valid JSON value (no prose, no Markdown code fences) conforming strictly to this JSON Schema:\n{}",
        serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string())
    )
}

/// The JSON in the model's final text (a raw JSON value or a single fenced
/// block), as the model wrote it, once it satisfies `schema`.
pub(crate) fn validate_json_output<'a>(text: &'a str, schema: &Value) -> Result<&'a str> {
    let candidate = extract_json_candidate(text);
    let value: Value = serde_json::from_str(candidate)
        .context("Final model response is not valid JSON matching --json-schema")?;
    Validator { root: schema }
        .validate(&value, schema, "$", 0)
        .context("Final model response does not match --json-schema")?;
    Ok(candidate)
}

fn extract_json_candidate(text: &str) -> &str {
    let trimmed = text.trim();
    if serde_json::from_str::<Value>(trimmed).is_ok() {
        return trimmed;
    }
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.find('\n').map_or(rest, |idx| &rest[idx + 1..]);
        if let Some(inner) = after_lang.strip_suffix("```") {
            return inner.trim();
        }
    }
    trimmed
}

/// Checks a value against a schema and the schemas inside it, `root` being
/// what a `$ref` points into.
struct Validator<'a> {
    root: &'a Value,
}

impl Validator<'_> {
    fn validate(&self, value: &Value, schema: &Value, path: &str, depth: usize) -> Result<()> {
        ensure!(
            depth < MAX_SCHEMA_DEPTH,
            "{path}: --json-schema refers to itself without end"
        );
        let depth = depth + 1;
        ensure!(schema != &Value::Bool(false), "{path}: no value is allowed");
        let Some(obj) = schema.as_object() else {
            return Ok(());
        };
        if let Some(target) = obj.get("$ref") {
            self.validate(value, resolve_ref(self.root, target)?, path, depth)?;
        }
        if let Some(Value::Array(all)) = obj.get("allOf") {
            for sub in all {
                self.validate(value, sub, path, depth)?;
            }
        }
        if let Some(sub) = obj.get("not") {
            ensure!(
                self.validate(value, sub, path, depth).is_err(),
                "{path}: value matches what 'not' excludes"
            );
        }
        if let Some(expected_const) = obj.get("const") {
            ensure!(
                value == expected_const,
                "{path}: value does not match const {expected_const}"
            );
        }
        if let Some(Value::Array(variants)) = obj.get("enum") {
            ensure!(
                variants.iter().any(|v| v == value),
                "{path}: value is not one of the allowed enum variants"
            );
        }
        if let Some(Value::Array(options)) = obj.get("anyOf") {
            ensure!(
                options
                    .iter()
                    .any(|sub| self.validate(value, sub, path, depth).is_ok()),
                "{path}: value did not satisfy any branch of anyOf"
            );
        }
        if let Some(Value::Array(options)) = obj.get("oneOf") {
            let matches = options
                .iter()
                .filter(|sub| self.validate(value, sub, path, depth).is_ok())
                .count();
            ensure!(
                matches == 1,
                "{path}: expected value to satisfy exactly 1 branch of oneOf (matched {matches})"
            );
        }
        if let Some(type_spec) = obj.get("type") {
            validate_type(value, type_spec, path)?;
        }

        match value {
            Value::Object(map) => {
                if let Some(Value::Array(required)) = obj.get("required") {
                    for req in required {
                        if let Some(key) = req.as_str() {
                            ensure!(
                                map.contains_key(key),
                                "{path}: missing required property '{key}'"
                            );
                        }
                    }
                }
                let props = obj.get("properties").and_then(Value::as_object);
                if let Some(props) = props {
                    for (key, sub_schema) in props {
                        if let Some(child) = map.get(key) {
                            self.validate(child, sub_schema, &format!("{path}.{key}"), depth)?;
                        }
                    }
                }
                if let Some(addl) = obj.get("additionalProperties") {
                    for (key, child) in map {
                        if props.is_some_and(|p| p.contains_key(key)) {
                            continue;
                        }
                        match addl {
                            Value::Bool(false) => {
                                bail!("{path}: unexpected additional property '{key}'");
                            }
                            Value::Object(_) => {
                                self.validate(child, addl, &format!("{path}.{key}"), depth)?;
                            }
                            _ => {}
                        }
                    }
                }
            }
            Value::Array(items) => {
                if let Some(min) = obj.get("minItems").and_then(Value::as_u64) {
                    ensure!(
                        (items.len() as u64) >= min,
                        "{path}: array has {} items, minimum is {min}",
                        items.len()
                    );
                }
                if let Some(max) = obj.get("maxItems").and_then(Value::as_u64) {
                    ensure!(
                        (items.len() as u64) <= max,
                        "{path}: array has {} items, maximum is {max}",
                        items.len()
                    );
                }
                if let Some(item_schema) = obj.get("items") {
                    for (idx, item) in items.iter().enumerate() {
                        self.validate(item, item_schema, &format!("{path}[{idx}]"), depth)?;
                    }
                }
            }
            Value::String(s) => {
                let len = s.chars().count() as u64;
                if let Some(min) = obj.get("minLength").and_then(Value::as_u64) {
                    ensure!(len >= min, "{path}: string length {len} < minLength {min}");
                }
                if let Some(max) = obj.get("maxLength").and_then(Value::as_u64) {
                    ensure!(len <= max, "{path}: string length {len} > maxLength {max}");
                }
            }
            Value::Number(n) => {
                if let Some(val) = n.as_f64() {
                    if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
                        ensure!(val >= min, "{path}: value {val} < minimum {min}");
                    }
                    if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
                        ensure!(val <= max, "{path}: value {val} > maximum {max}");
                    }
                    if let Some(min) = obj.get("exclusiveMinimum").and_then(Value::as_f64) {
                        ensure!(val > min, "{path}: value {val} is not above {min}");
                    }
                    if let Some(max) = obj.get("exclusiveMaximum").and_then(Value::as_f64) {
                        ensure!(val < max, "{path}: value {val} is not below {max}");
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn validate_type(value: &Value, type_spec: &Value, path: &str) -> Result<()> {
    let matches_single = |ty: &str| match ty {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        _ => true,
    };
    match type_spec {
        Value::String(ty) => {
            ensure!(
                matches_single(ty),
                "{path}: expected type '{ty}', got {value}"
            );
            Ok(())
        }
        Value::Array(types) => {
            ensure!(
                types.iter().filter_map(Value::as_str).any(matches_single),
                "{path}: value {value} does not match any allowed type in {type_spec}"
            );
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Parse NDJSON prompts from `--input-format stream-json`.
/// Supports lines shaped as:
/// - `{"type":"user","content":"..."}`
/// - `{"prompt":"..."}`
/// - `{"message":{"role":"user","content":"..."}}`
/// - `"plain JSON string"`
pub(crate) fn parse_stream_json_prompts(raw: &str) -> Result<Vec<String>> {
    let mut prompts = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed)
            .with_context(|| format!("Invalid stream-json input on line {}", idx + 1))?;
        let text = match &val {
            Value::String(s) => s.clone(),
            Value::Object(map) => {
                if let Some(s) = map.get("content").and_then(Value::as_str) {
                    s.to_owned()
                } else if let Some(s) = map.get("prompt").and_then(Value::as_str) {
                    s.to_owned()
                } else if let Some(s) = map
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_str)
                {
                    s.to_owned()
                } else {
                    bail!(
                        "stream-json input on line {} must include 'content', 'prompt', or 'message.content'",
                        idx + 1
                    );
                }
            }
            _ => bail!(
                "stream-json input on line {} must be a JSON object or string",
                idx + 1
            ),
        };
        if !text.trim().is_empty() {
            prompts.push(text);
        }
    }
    ensure!(!prompts.is_empty(), "No prompts found in stream-json input");
    Ok(prompts)
}

/// NDJSON event writer for `--output-format stream-json`.
pub(crate) struct NdjsonEmitter<W: Write = io::Stdout> {
    writer: W,
}

impl NdjsonEmitter<io::Stdout> {
    pub(crate) fn stdout() -> Self {
        Self {
            writer: io::stdout(),
        }
    }
}

impl<W: Write> NdjsonEmitter<W> {
    #[cfg(test)]
    pub(crate) fn new(writer: W) -> Self {
        Self { writer }
    }

    pub(crate) fn emit_frame(&mut self, frame: &Value) {
        if let Ok(line) = serde_json::to_string(frame) {
            let _ = writeln!(self.writer, "{line}");
            let _ = self.writer.flush();
        }
    }

    pub(crate) fn emit_init(
        &mut self,
        session_id: &str,
        model: &str,
        profile: &str,
        workspace: &str,
    ) {
        self.emit_frame(&json!({
            "type": "init",
            "session_id": session_id,
            "model": model,
            "profile": profile,
            "workspace": workspace,
        }));
    }

    pub(crate) fn emit_agent_event(&mut self, model: &str, costs: &Costs, event: &AgentEvent) {
        match event {
            AgentEvent::Model(Event::Delta(text)) => {
                self.emit_frame(&json!({
                    "type": "text_delta",
                    "text": text,
                }));
            }
            AgentEvent::Model(Event::Reasoning(text)) => {
                self.emit_frame(&json!({
                    "type": "reasoning_delta",
                    "text": text,
                }));
            }
            AgentEvent::Model(Event::Usage(usage)) | AgentEvent::AuxiliaryUsage { usage, .. } => {
                let model = match event {
                    AgentEvent::AuxiliaryUsage { model, .. } => model,
                    _ => model,
                };
                let eff = usage.effective();
                let prompt = eff.prompt_tokens.unwrap_or(0);
                let cached = eff.cached_tokens.unwrap_or(0);
                let output = eff.completion_tokens.unwrap_or(0);
                let cost_usd = costs.of(model, prompt, cached, output);
                self.emit_frame(&json!({
                    "type": "usage",
                    "prompt_tokens": prompt,
                    "cached_tokens": cached,
                    "output_tokens": output,
                    "cost_usd": cost_usd,
                }));
            }
            AgentEvent::ToolStarted { name, detail } => {
                self.emit_frame(&json!({
                    "type": "tool_start",
                    "name": name,
                    "detail": detail,
                }));
            }
            AgentEvent::ToolFinished {
                name,
                detail,
                note,
                failed,
            } => {
                self.emit_frame(&json!({
                    "type": "tool_end",
                    "name": name,
                    "detail": detail,
                    "note": note,
                    "failed": failed,
                }));
            }
            _ => {}
        }
    }

    pub(crate) fn emit_result(
        &mut self,
        session_id: &str,
        model: &str,
        text: &str,
        usage: &[ModelUsage],
        costs: &Costs,
        duration_ms: u64,
    ) {
        self.emit_frame(&json!({
            "type": "result",
            "session_id": session_id,
            "model": model,
            "text": text,
            "usage": usage_summary_json(usage),
            "cost_usd": costs.total(usage).ok(),
            "duration_ms": duration_ms,
            "is_error": false,
        }));
    }

    pub(crate) fn emit_error(&mut self, message: &str) {
        self.emit_frame(&json!({
            "type": "error",
            "message": message,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::Usage;

    fn hosted() -> Costs {
        Costs::default()
    }

    fn local() -> Costs {
        Costs {
            local: true,
            ..Costs::default()
        }
    }

    /// One call with a million prompt tokens.
    fn used(model: &str) -> ModelUsage {
        ModelUsage {
            model: model.into(),
            calls: 1,
            prompt_tokens: 1_000_000,
            cached_tokens: 0,
            output_tokens: 0,
        }
    }

    #[test]
    fn a_price_is_only_for_the_model_it_names() {
        let host = hosted();
        let input = |model| host.of(model, 1_000_000, 0, 0);
        // $3/M input, $0.30/M cached, $15/M output: 1.50 + 0.15 + 1.50.
        let cost = host
            .of("claude-sonnet-4-20250514", 1_000_000, 500_000, 100_000)
            .unwrap();
        assert!((cost - 3.15).abs() < 1e-6, "cost={cost}");
        for (model, price) in [
            ("anthropic/claude-opus-4.1", 15.0),
            ("us.anthropic.claude-opus-4-1-20250805-v1:0", 15.0),
            ("claude-opus-4-5@20251101", 5.0),
            ("claude-3-5-haiku-latest", 0.8),
            ("gpt-4o-2024-08-06", 2.5),
            ("gpt-5", 1.25),
            ("gpt-5.5", 5.0),
            ("gpt-5.5-pro", 30.0),
        ] {
            assert_eq!(input(model), Some(price), "{model}");
        }
        for model in ["gpt-5-pro", "claude-opus-9", "o3-pro", "qwen3-32b", ""] {
            assert_eq!(input(model), None, "{model}");
        }
    }

    #[test]
    fn an_unknown_price_is_free_only_on_a_local_endpoint() {
        let ledger = [used("gpt-4o"), used("qwen3-32b-q4_k_m")];
        assert_eq!(local().total(&ledger).unwrap(), 2.5);
        assert!(hosted().total(&[]).unwrap().is_sign_positive());
        let error = hosted().total(&ledger).unwrap_err().to_string();
        assert!(
            error.contains("'qwen3-32b-q4_k_m'") && error.contains("--max-rounds"),
            "{error}"
        );
    }

    #[test]
    fn mixed_local_to_cloud_escalation_prices_each_model_by_its_own_locality() {
        let local_profile = builder_config::Profile {
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "qwen3-coder".into(),
            ..builder_config::Profile::default()
        };
        let mut costs = Costs::new(&local_profile, &builder_config::Config::default());
        assert_eq!(costs.of("qwen3-coder", 1_000_000, 0, 0), Some(0.0));

        // Escalate from local -> cloud (`claude-sonnet-4-6`).
        costs.note_route("claude-sonnet-4-6", false);
        assert!(!costs.local);

        // Ledger has both local `qwen3-coder` and cloud `claude-sonnet-4-6`:
        // local model stays $0.0 while cloud model is priced accurately, and an
        // unpriced cloud model is still rejected.
        let ledger = [used("qwen3-coder"), used("claude-sonnet-4-6")];
        assert_eq!(costs.total(&ledger).unwrap(), 3.0);
        assert!(
            costs
                .total(&[used("qwen3-coder"), used("unknown-cloud-model")])
                .is_err()
        );
    }

    #[test]
    fn a_name_that_also_runs_on_a_hosted_endpoint_is_not_taken_for_free() {
        let profile = |base_url: &str, model: &str| builder_config::Profile {
            base_url: base_url.into(),
            model: model.into(),
            ..builder_config::Profile::default()
        };
        let here = profile("http://127.0.0.1:8080/v1", "qwen3-32b");
        let hosted = profile("https://api.example.com/v1", "qwen3-32b");
        let mut config = builder_config::Config::default();
        config.profiles.insert("here".into(), here.clone());
        config.profiles.insert("hosted".into(), hosted.clone());

        assert_eq!(Costs::new(&hosted, &config).of("qwen3-32b", 1, 0, 0), None);
        let mut costs = Costs::new(&here, &config);
        assert_eq!(costs.of("qwen3-32b", 1, 0, 0), Some(0.0));
        costs.note_route("qwen3-32b", false);
        assert_eq!(costs.of("qwen3-32b", 1, 0, 0), None);

        // A resumed session's ledger can name a model no profile has any more.
        assert_eq!(Costs::new(&here, &config).of("removed", 1, 0, 0), Some(0.0));
        assert_eq!(Costs::new(&hosted, &config).of("removed", 1, 0, 0), None);
    }

    #[test]
    fn a_failure_keeps_the_answer_and_says_null_for_what_is_not_known() {
        let error = anyhow::anyhow!("inner").context("outer");
        let mut failure = Failure {
            error: &error,
            session: None,
            text: "not json",
            duration_ms: 5,
        };
        let early = failure.json();
        assert_eq!(early["error"], "outer: inner");
        assert_eq!(early["text"], "not json");
        assert_eq!(early["is_error"], true);
        assert!(early["session_id"].is_null() && early["cost_usd"].is_null());
        let host = hosted();
        let usage = [used("gpt-4o")];
        failure.session = Some(("s1", "gpt-4o", &usage, &host));
        let late = failure.json();
        assert_eq!(late["session_id"], "s1");
        assert_eq!(late["cost_usd"], 2.5);
    }

    #[test]
    fn schema_references_combinations_and_bounds_are_checked() {
        let schema = load_json_schema(
            r##"{
                "$defs": {
                    "node": {
                        "type": "object",
                        "required": ["size"],
                        "properties": {
                            "size": { "type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 10 },
                            "next": { "$ref": "#/$defs/node" }
                        }
                    }
                },
                "allOf": [{ "$ref": "#/$defs/node" }, { "required": ["next"] }],
                "not": { "required": ["banned"] },
                "properties": { "never": false }
            }"##,
        )
        .unwrap();
        let ok = |text| validate_json_output(text, &schema).is_ok();
        assert!(ok(r#"{"size":1,"next":{"size":2}}"#));
        for bad in [
            r#"{"size":1}"#,
            r#"{"size":1,"next":{}}"#,
            r#"{"size":0,"next":{"size":2}}"#,
            r#"{"size":10,"next":{"size":2}}"#,
            r#"{"size":1,"next":{"size":2},"banned":1}"#,
            r#"{"size":1,"next":{"size":2},"never":1}"#,
        ] {
            assert!(!ok(bad), "{bad}");
        }
        // The answer is given as the model wrote it, without the fence.
        let text = "```json\n{\"size\": 1.50, \"next\": {\"size\": 2}}\n```";
        assert_eq!(
            validate_json_output(text, &schema).unwrap(),
            r#"{"size": 1.50, "next": {"size": 2}}"#
        );
    }

    #[test]
    fn a_schema_that_cannot_be_followed_is_refused_and_unchecked_keywords_are_found() {
        for bad in [
            r##"{"$ref":"#/$defs/missing"}"##,
            r#"{"items":{"$ref":"other.json"}}"#,
        ] {
            assert!(load_json_schema(bad).is_err(), "{bad}");
        }
        let endless = load_json_schema(r##"{"$ref":"#"}"##).unwrap();
        let error = validate_json_output("1", &endless).unwrap_err();
        assert!(format!("{error:#}").contains("without end"), "{error:#}");

        // A property may have a keyword's name.
        let schema = json!({
            "properties": { "pattern": { "type": "string", "format": "uri" } },
            "items": [{ "type": "string" }],
        });
        let mut unchecked = BTreeSet::new();
        inspect_schema(&schema, &schema, &mut unchecked, 0).unwrap();
        assert_eq!(
            unchecked.into_iter().collect::<Vec<_>>(),
            ["a list of 'items'", "format"]
        );
    }

    #[test]
    fn json_schema_validation_accepts_valid_and_rejects_violations() {
        let schema = load_json_schema(
            r#"{
                "type": "object",
                "required": ["status", "count"],
                "additionalProperties": false,
                "properties": {
                    "status": { "type": "string", "enum": ["ok", "fail"] },
                    "count": { "type": "integer", "minimum": 0 },
                    "tags": { "type": "array", "items": { "type": "string" } }
                }
            }"#,
        )
        .unwrap();

        assert!(
            validate_json_output(r#"{"status":"ok","count":3,"tags":["ci"]}"#, &schema).is_ok()
        );
        // Accepts fenced JSON too.
        assert!(
            validate_json_output("```json\n{\"status\":\"fail\",\"count\":0}\n```", &schema)
                .is_ok()
        );
        // Rejects missing required property.
        assert!(validate_json_output(r#"{"status":"ok"}"#, &schema).is_err());
        // Rejects unknown additional property.
        assert!(
            validate_json_output(r#"{"status":"ok","count":1,"extra":true}"#, &schema).is_err()
        );
        // Rejects invalid enum variant.
        assert!(validate_json_output(r#"{"status":"maybe","count":1}"#, &schema).is_err());
    }

    #[test]
    fn stream_json_input_and_ndjson_output_frames() {
        let prompts = parse_stream_json_prompts(
            "{\"type\":\"user\",\"content\":\"first\"}\n{\"prompt\":\"second\"}\n{\"message\":{\"role\":\"user\",\"content\":\"third\"}}\n",
        )
        .unwrap();
        assert_eq!(prompts, vec!["first", "second", "third"]);

        let host = hosted();
        let mut buf = Vec::new();
        {
            let mut emitter = NdjsonEmitter::new(&mut buf);
            emitter.emit_init("s1", "gpt-4o", "openai", "/repo");
            emitter.emit_agent_event(
                "gpt-4o",
                &host,
                &AgentEvent::Model(Event::Delta("hi".into())),
            );
            emitter.emit_agent_event(
                "gpt-4o",
                &host,
                &AgentEvent::Model(Event::Reasoning("thinking".into())),
            );
            emitter.emit_agent_event(
                "gpt-4o",
                &host,
                &AgentEvent::ToolStarted {
                    name: "read_file".into(),
                    detail: "a.rs".into(),
                },
            );
            emitter.emit_agent_event(
                "gpt-4o",
                &host,
                &AgentEvent::ToolFinished {
                    name: "read_file".into(),
                    detail: "a.rs".into(),
                    note: None,
                    failed: false,
                },
            );
            emitter.emit_agent_event(
                "gpt-4o",
                &host,
                &AgentEvent::Model(Event::Usage(Usage {
                    prompt_tokens: Some(100),
                    completion_tokens: Some(50),
                    cached_tokens: Some(0),
                    ..Default::default()
                })),
            );
            emitter.emit_result("s1", "gpt-4o", "hi", &[], &host, 42);
        }
        let text = String::from_utf8(buf).unwrap();
        let types: Vec<String> = text
            .lines()
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            types,
            vec![
                "init",
                "text_delta",
                "reasoning_delta",
                "tool_start",
                "tool_end",
                "usage",
                "result"
            ]
        );
    }
}
