//! Typed HTTP request and response DTOs shared by the remote host API.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// `GET /api/status` and `GET /api/events` status snapshot.
/// Never carries raw absolute host filesystem paths.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StatusResponse {
    /// The exposed folder by its full path: the signed-in browser shows it and
    /// joins relative paths to it, for the terminal and for opening an editor.
    pub workspace: String,
    pub approval_mode: String,
    pub approval_ceiling: String,
    pub approval_locked: bool,
    pub state: Value,
    pub states: Vec<Value>,
    pub subagents: Vec<Value>,
    pub subagent_version: u64,
    pub subagent_approvals: Vec<Value>,
    pub subagent_slots: Vec<Value>,
    pub max_concurrent_runs: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_app_approvals: Vec<Value>,
}

/// Public session reference embedded in `GET /api/sessions/{id}`.
/// Omits raw host filesystem paths; `folder` carries the relative folder path.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionRefDto {
    pub id: String,
    pub title: String,
    pub profile: String,
    pub folder: String,
    pub updated_at: String,
}

/// One chat row in `GET /api/sessions`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionSummaryDto {
    pub id: String,
    pub title: String,
    pub profile: String,
    pub folder: String,
    pub updated_at: String,
    pub archived: bool,
}

/// `GET /api/sessions` response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionsResponse {
    pub sessions: Vec<SessionSummaryDto>,
    pub next_offset: Option<u32>,
}

/// `GET /api/sessions/{id}` response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionDetailDto {
    pub id: String,
    pub title: String,
    pub profile: String,
    pub model: Option<String>,
    pub overrides: Value,
    pub override_warnings: Vec<String>,
    pub archived: bool,
    pub tip: i64,
    pub approval_locked: bool,
    pub plan_mode: bool,
    pub todos: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_error: Option<String>,
    pub session: SessionRefDto,
    pub folder: String,
    pub pending: bool,
    pub draft: Option<String>,
    pub draft_too_large: bool,
}

/// Scope granted when allowing an approval prompt.
#[derive(Debug, Deserialize, Serialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    #[default]
    Once,
    Grant,
}

/// `POST /api/approval` request payload.
/// `run_id` is optional so subagent and MCP approvals do not require a dummy `""`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalReply {
    #[serde(default)]
    pub run_id: Option<String>,
    pub approval_id: String,
    pub allow: bool,
    #[serde(default)]
    pub scope: ApprovalScope,
}

/// `POST /api/approval` accepted response payload.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ApprovalAcceptedResponse {
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

/// Backend-classified outcome of a `role = "tool"` history entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Ok,
    Denied,
    Failed,
    Uncertain,
}

/// One history entry returned by `GET /api/sessions/{id}/messages`, enriched with
/// backend-derived user/tool metadata so the browser never has to guess via regex.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EnrichedHistoryEntry {
    pub seq: i64,
    pub active: bool,
    pub message: Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub image_markers: BTreeMap<usize, String>,
    pub is_from_user: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_outcome: Option<ToolOutcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_summaries: Vec<String>,
}

/// `GET /api/sessions/{id}/messages` response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HistoryPageResponse {
    pub entries: Vec<EnrichedHistoryEntry>,
    pub next_before: Option<i64>,
}
