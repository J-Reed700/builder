//! Headless CI/SDK helpers for `builder run`:
//! - Model pricing table and USD cost estimation (`--max-budget-usd`)
//! - JSON Schema loading and recursive validation (`--json-schema`)
//! - Structured `json` and NDJSON `stream-json` event framing
//! - NDJSON `stream-json` input parsing

use crate::cli::{InputFormat, OutputFormat};
use anyhow::{Context, Result, bail, ensure};
use builder_app::agent::AgentEvent;
use builder_core::domain::usage::ModelUsage;
use builder_provider::Event;
use serde_json::{Value, json};
use std::io::{self, Write};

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

/// Per-million-token pricing in USD for `(input, cached_input, output)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ModelPricing {
    pub input_per_million: f64,
    pub cached_input_per_million: f64,
    pub output_per_million: f64,
}

impl ModelPricing {
    const ZERO: Self = Self {
        input_per_million: 0.0,
        cached_input_per_million: 0.0,
        output_per_million: 0.0,
    };

    const fn new(input: f64, cached: f64, output: f64) -> Self {
        Self {
            input_per_million: input,
            cached_input_per_million: cached,
            output_per_million: output,
        }
    }
}

/// Look up approximate USD per-1M-token pricing for `model`.
/// Local open-weight models return zero cost; frontier API models match by
/// normalized model ID prefix/substring.
pub(crate) fn pricing_for_model(model: &str) -> ModelPricing {
    let lower = model.trim().to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);

    // Anthropic Claude family
    if name.contains("claude-opus-4") || name.contains("claude-4-opus") {
        return ModelPricing::new(15.0, 1.5, 75.0);
    }
    if name.contains("claude-sonnet-4")
        || name.contains("claude-4-sonnet")
        || name.contains("claude-3-7-sonnet")
        || name.contains("claude-3.7-sonnet")
        || name.contains("claude-3-5-sonnet")
        || name.contains("claude-3.5-sonnet")
    {
        return ModelPricing::new(3.0, 0.3, 15.0);
    }
    if name.contains("claude-haiku-4")
        || name.contains("claude-3-5-haiku")
        || name.contains("claude-3.5-haiku")
    {
        return ModelPricing::new(0.8, 0.08, 4.0);
    }
    if name.contains("claude-3-opus") {
        return ModelPricing::new(15.0, 1.5, 75.0);
    }
    if name.contains("claude-3-haiku") {
        return ModelPricing::new(0.25, 0.03, 1.25);
    }

    // OpenAI GPT / reasoning family
    if name.starts_with("gpt-5-mini") {
        return ModelPricing::new(0.25, 0.025, 2.0);
    }
    if name.starts_with("gpt-5-nano") {
        return ModelPricing::new(0.05, 0.005, 0.4);
    }
    if name.starts_with("gpt-5") {
        return ModelPricing::new(1.25, 0.125, 10.0);
    }
    if name.starts_with("gpt-4.1-mini") {
        return ModelPricing::new(0.4, 0.1, 1.6);
    }
    if name.starts_with("gpt-4.1-nano") {
        return ModelPricing::new(0.1, 0.025, 0.4);
    }
    if name.starts_with("gpt-4.1") {
        return ModelPricing::new(2.0, 0.5, 8.0);
    }
    if name.starts_with("gpt-4o-mini") {
        return ModelPricing::new(0.15, 0.075, 0.6);
    }
    if name.starts_with("gpt-4o") {
        return ModelPricing::new(2.5, 1.25, 10.0);
    }
    if name.starts_with("o3-mini") || name.starts_with("o4-mini") {
        return ModelPricing::new(1.1, 0.275, 4.4);
    }
    if name == "o3" || name.starts_with("o3-") {
        return ModelPricing::new(2.0, 0.5, 8.0);
    }
    if name == "o1" || name.starts_with("o1-") {
        return ModelPricing::new(15.0, 7.5, 60.0);
    }

    // Google Gemini family
    if name.contains("gemini-2.5-pro") {
        return ModelPricing::new(1.25, 0.31, 10.0);
    }
    if name.contains("gemini-2.5-flash") {
        return ModelPricing::new(0.15, 0.0375, 0.6);
    }
    if name.contains("gemini-2.0-flash") {
        return ModelPricing::new(0.1, 0.025, 0.4);
    }

    // DeepSeek hosted API models (excluding distilled local checkpoints)
    if name == "deepseek-reasoner" || name == "deepseek-r1" {
        return ModelPricing::new(0.55, 0.14, 2.19);
    }
    if name == "deepseek-chat" || name == "deepseek-v3" {
        return ModelPricing::new(0.27, 0.07, 1.1);
    }

    ModelPricing::ZERO
}

/// Estimate USD cost for a single usage record.
pub(crate) fn estimate_usage_cost_usd(
    model: &str,
    prompt_tokens: u64,
    cached_tokens: u64,
    output_tokens: u64,
) -> f64 {
    let pricing = pricing_for_model(model);
    let cached = cached_tokens.min(prompt_tokens);
    let uncached = prompt_tokens.saturating_sub(cached);
    (uncached as f64 * pricing.input_per_million
        + cached as f64 * pricing.cached_input_per_million
        + output_tokens as f64 * pricing.output_per_million)
        / 1_000_000.0
}

/// Estimate total USD cost across a session's per-model usage ledger.
pub(crate) fn total_session_cost_usd(usage: &[ModelUsage]) -> f64 {
    usage
        .iter()
        .map(|entry| {
            estimate_usage_cost_usd(
                &entry.model,
                entry.prompt_tokens,
                entry.cached_tokens,
                entry.output_tokens,
            )
        })
        .sum()
}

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
    Ok(schema)
}

/// Build the system-level instruction enforcing `--json-schema` compliance.
pub(crate) fn schema_prompt_instruction(schema: &Value) -> String {
    format!(
        "Respond with ONLY a single valid JSON value (no prose, no Markdown code fences) conforming strictly to this JSON Schema:\n{}",
        serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string())
    )
}

/// Parse the model's final text as JSON (accepting a raw JSON value or a single
/// fenced ```json block) and validate it against `schema`.
pub(crate) fn validate_json_output(text: &str, schema: &Value) -> Result<Value> {
    let candidate = extract_json_candidate(text);
    let value: Value = serde_json::from_str(candidate)
        .context("Final model response is not valid JSON matching --json-schema")?;
    validate_value(&value, schema, "$")?;
    Ok(value)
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

fn validate_value(value: &Value, schema: &Value, path: &str) -> Result<()> {
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };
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
                .any(|sub| validate_value(value, sub, path).is_ok()),
            "{path}: value did not satisfy any branch of anyOf"
        );
    }
    if let Some(Value::Array(options)) = obj.get("oneOf") {
        let matches = options
            .iter()
            .filter(|sub| validate_value(value, sub, path).is_ok())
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
                        validate_value(child, sub_schema, &format!("{path}.{key}"))?;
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
                            validate_value(child, addl, &format!("{path}.{key}"))?;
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
                    validate_value(item, item_schema, &format!("{path}[{idx}]"))?;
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
            }
        }
        _ => {}
    }
    Ok(())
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

    pub(crate) fn emit_agent_event(&mut self, model: &str, event: &AgentEvent) {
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
            AgentEvent::Model(Event::Usage(usage)) => {
                let prompt = usage.effective_prompt_tokens().unwrap_or(0);
                let cached = usage.cached_tokens.unwrap_or(0);
                let output = usage.completion_tokens.unwrap_or(0);
                let cost_usd = estimate_usage_cost_usd(model, prompt, cached, output);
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
        duration_ms: u64,
    ) {
        self.emit_frame(&json!({
            "type": "result",
            "session_id": session_id,
            "model": model,
            "text": text,
            "usage": usage_summary_json(usage),
            "cost_usd": total_session_cost_usd(usage),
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

    #[test]
    fn pricing_estimates_frontier_and_local_models() {
        // Claude Sonnet 4: $3/M input, $0.30/M cached, $15/M output
        let cost = estimate_usage_cost_usd("claude-sonnet-4-20250514", 1_000_000, 500_000, 100_000);
        // 500k uncached * $3/M = $1.50; 500k cached * $0.30/M = $0.15; 100k out * $15/M = $1.50 => $3.15
        assert!((cost - 3.15).abs() < 1e-6, "cost={cost}");

        // Local GGUF model has $0 cost.
        assert_eq!(
            estimate_usage_cost_usd("qwen3-32b-q4_k_m", 500_000, 0, 50_000),
            0.0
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

        let mut buf = Vec::new();
        {
            let mut emitter = NdjsonEmitter::new(&mut buf);
            emitter.emit_init("s1", "gpt-4o", "openai", "/repo");
            emitter.emit_agent_event("gpt-4o", &AgentEvent::Model(Event::Delta("hi".into())));
            emitter.emit_agent_event(
                "gpt-4o",
                &AgentEvent::Model(Event::Reasoning("thinking".into())),
            );
            emitter.emit_agent_event(
                "gpt-4o",
                &AgentEvent::ToolStarted {
                    name: "read_file".into(),
                    detail: "a.rs".into(),
                },
            );
            emitter.emit_agent_event(
                "gpt-4o",
                &AgentEvent::ToolFinished {
                    name: "read_file".into(),
                    detail: "a.rs".into(),
                    note: None,
                    failed: false,
                },
            );
            emitter.emit_agent_event(
                "gpt-4o",
                &AgentEvent::Model(Event::Usage(Usage {
                    prompt_tokens: Some(100),
                    completion_tokens: Some(50),
                    cached_tokens: Some(0),
                    ..Default::default()
                })),
            );
            emitter.emit_result("s1", "gpt-4o", "hi", &[], 42);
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
