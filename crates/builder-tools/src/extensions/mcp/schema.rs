//! MCP tool, resource, prompt, and root schemas, listing budget enforcement,
//! and call content formatting.

use builder_core::text::{ELLIPSIS, clip_marked};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// OpenAI/Builder function-tool definition JSON value:
/// `{"type": "function", "function": {"name": ..., "description": ..., "parameters": ...}}`.
pub type ToolDefinition = Value;

/// Maximum tools accepted from a single MCP server.
pub(super) const MAX_TOOLS_PER_SERVER: usize = 512;
/// Maximum resources accepted from a single MCP server.
pub(super) const MAX_RESOURCES_PER_SERVER: usize = 512;
/// Maximum prompts accepted from a single MCP server.
pub(super) const MAX_PROMPTS_PER_SERVER: usize = 256;
/// Maximum serialized `inputSchema` bytes for one tool. Larger schemas are
/// dropped with a warning rather than flooding the prompt or tripping provider
/// request limits.
pub(super) const MAX_TOOL_SCHEMA_BYTES: usize = 16 * 1024;
/// Maximum total serialized `inputSchema` bytes accepted from one server. Tools
/// are admitted in name order until this budget is spent.
pub(super) const MAX_SERVER_SCHEMA_BYTES: usize = 128 * 1024;
/// Most per-tool drop warnings kept per server; the rest are summarized.
pub(super) const MAX_TOOL_WARNINGS: usize = 8;
/// Maximum tool/resource/prompt description bytes exposed to the model.
pub(super) const MAX_TOOL_DESCRIPTION_BYTES: usize = 2048;

/// Server capability flags advertised during MCP `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerCapabilities {
    pub tools: bool,
    pub resources: bool,
    pub prompts: bool,
}

/// Server metadata returned by an MCP `initialize` handshake.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    pub version: Option<String>,
    pub protocol_version: Option<String>,
    #[serde(default)]
    pub capabilities: McpServerCapabilities,
}

/// Specification of a single tool exposed by an MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub server: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

impl McpToolSpec {
    /// Namespaced tool identifier exposed to the LLM (`mcp__<server>__<tool>`).
    pub fn namespaced_name(&self) -> String {
        format!("mcp__{}__{}", self.server, self.name)
    }

    /// Convert to an OpenAI/Builder function-tool definition JSON object.
    pub fn to_tool_definition(&self) -> ToolDefinition {
        let description = if self.description.trim().is_empty() {
            format!("[MCP:{}] Tool '{}'", self.server, self.name)
        } else {
            format!("[MCP:{}] {}", self.server, self.description.trim())
        };
        json!({
            "type": "function",
            "function": {
                "name": self.namespaced_name(),
                "description": clip_marked(&description, MAX_TOOL_DESCRIPTION_BYTES, ELLIPSIS),
                "parameters": normalize_input_schema(&self.input_schema),
            }
        })
    }
}

/// Tools accepted from one server's `tools/list`, plus why any were dropped.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpToolList {
    pub tools: Vec<McpToolSpec>,
    /// Human-readable reasons tools were dropped (invalid or duplicate name,
    /// oversized schema), bounded in count.
    pub warnings: Vec<String>,
}

/// Output returned by an MCP `tools/call` invocation after secret redaction and bounding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCallOutput {
    pub text: String,
    pub is_error: bool,
    pub spilled_path: Option<String>,
}

/// Resource descriptor returned by MCP `resources/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResource {
    pub server: String,
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// Resource content item returned by MCP `resources/read` after secret redaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceContent {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_bytes: Option<usize>,
}

/// Parameter descriptor on an MCP prompt returned by `prompts/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
}

/// Prompt descriptor returned by MCP `prompts/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPrompt {
    pub server: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub arguments: Vec<McpPromptArgument>,
}

/// One rendered message returned by MCP `prompts/get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptMessage {
    pub role: String,
    pub content: String,
}

/// Result of MCP `prompts/get` after secret redaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub messages: Vec<McpPromptMessage>,
}

/// Workspace root advertised by the MCP client in response to `roots/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpRoot {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Diagnostic snapshot of a single configured MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpServerStatus {
    pub name: String,
    pub transport: String,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub enabled: bool,
    pub connected: bool,
    pub timeout_secs: u64,
    pub tool_count: usize,
    pub server_info: Option<McpServerInfo>,
    pub last_error: Option<String>,
    /// Tools dropped from the last `tools/list` and why (see [`McpToolList`]).
    pub warnings: Vec<String>,
}

/// Returns true if `name` is a valid provider function name,
/// `^[A-Za-z0-9_-]{1,64}$`.
pub(super) fn is_valid_function_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// Serialized size of a tool's (normalized) `inputSchema`.
fn schema_bytes(spec: &McpToolSpec) -> usize {
    builder_core::text::json_byte_len(&spec.input_schema).unwrap_or(usize::MAX)
}

/// Put one server's valid tools in their final form: sorted by name, one tool
/// per name, and within [`MAX_SERVER_SCHEMA_BYTES`] of schema.
pub(super) fn resolve_listing(specs: &mut Vec<McpToolSpec>, warnings: &mut Vec<String>) {
    specs.sort_by_cached_key(|spec| {
        (
            spec.name.clone(),
            spec.input_schema.to_string(),
            spec.description.clone(),
        )
    });
    specs.dedup_by(|dropped, kept| {
        let duplicate = dropped.name == kept.name;
        if duplicate {
            warnings.push(format!(
                "dropped tool {:?}: duplicate tool name",
                clip_marked(&dropped.name, 64, ELLIPSIS)
            ));
        }
        duplicate
    });
    let mut budget = MAX_SERVER_SCHEMA_BYTES;
    specs.retain(|spec| {
        let bytes = schema_bytes(spec);
        if bytes > budget {
            warnings.push(format!(
                "dropped tool {:?}: server schema budget of {MAX_SERVER_SCHEMA_BYTES} bytes exhausted",
                clip_marked(&spec.name, 64, ELLIPSIS)
            ));
            return false;
        }
        budget -= bytes;
        true
    });
}

/// Reject a tool whose provider-facing name is invalid or whose schema exceeds
/// [`MAX_TOOL_SCHEMA_BYTES`].
pub(super) fn check_tool_spec(spec: &McpToolSpec) -> Result<(), String> {
    let function_name = spec.namespaced_name();
    if !is_valid_function_name(&function_name) {
        return Err(format!(
            "function name {:?} is not ^[A-Za-z0-9_-]{{1,64}}$",
            clip_marked(&function_name, 80, ELLIPSIS)
        ));
    }
    let bytes = schema_bytes(spec);
    if bytes > MAX_TOOL_SCHEMA_BYTES {
        return Err(format!(
            "inputSchema is {bytes} bytes (limit {MAX_TOOL_SCHEMA_BYTES})"
        ));
    }
    Ok(())
}

pub(super) fn normalize_input_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut normalized = map.clone();
            if !normalized.contains_key("type") {
                normalized.insert("type".to_owned(), json!("object"));
            }
            if normalized.get("type").and_then(Value::as_str) == Some("object")
                && !normalized.contains_key("properties")
            {
                normalized.insert("properties".to_owned(), json!({}));
            }
            Value::Object(normalized)
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

pub(super) fn extract_content_item(item: &Value) -> Option<String> {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "text" => item.get("text").and_then(Value::as_str).map(str::to_owned),
        "image" | "audio" => {
            let mime = item
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream");
            let bytes = item.get("data").and_then(Value::as_str).map_or(0, str::len);
            Some(format!("[{kind}: {mime}, {bytes} base64 chars]"))
        }
        "resource" => item.get("resource").map(|res| {
            let uri = res.get("uri").and_then(Value::as_str).unwrap_or("");
            if let Some(text) = res.get("text").and_then(Value::as_str) {
                if uri.is_empty() {
                    text.to_owned()
                } else {
                    format!("[resource: {uri}]\n{text}")
                }
            } else {
                format!("[resource: {uri}]")
            }
        }),
        _ => serde_json::to_string(item).ok(),
    }
}

pub(super) fn extract_call_content(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            if let Some(part) = extract_content_item(item) {
                parts.push(part);
            }
        }
    }

    if parts.is_empty() {
        if let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null()) {
            return serde_json::to_string_pretty(structured).unwrap_or_else(|_| "{}".to_owned());
        }
        if !result.is_null() {
            return serde_json::to_string(result).unwrap_or_default();
        }
    }

    parts.join("\n")
}

pub(super) fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
