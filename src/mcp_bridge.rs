//! Application bridge composing MCP servers and `SKILL.md` skills for a
//! `(builder_home, workspace_root)` pair.
//!
//! Keeps all MCP protocol details and skill filesystem discovery cleanly
//! decoupled from `Agent`, `doctor`, and CLI presentation layers.

use anyhow::Result;
use builder_tools::{
    mcp::{McpManager, McpServerStatus, ToolDefinition, is_mcp_tool_name},
    skills::{SkillMetadata, SkillRegistry, SkillWarning, read_skill_tool_definition},
};
use serde::Serialize;
use serde_json::Value;
use std::{fmt, path::Path};

/// Diagnostic status snapshot for all configured MCP servers and discovered skills.
#[derive(Debug, Clone, Serialize)]
pub struct ExtensionStatus {
    pub mcp_servers: Vec<McpServerStatus>,
    pub skills: Vec<SkillMetadata>,
    pub skill_warnings: Vec<SkillWarning>,
}

impl ExtensionStatus {
    /// Returns true when neither MCP servers nor skills are configured/discovered.
    pub fn is_empty(&self) -> bool {
        self.mcp_servers.is_empty() && self.skills.is_empty() && self.skill_warnings.is_empty()
    }

    /// Format a compact human-readable report suitable for `builder doctor` or CLI status.
    pub fn render(&self) -> String {
        let mut lines = Vec::new();

        lines.push(format!("MCP servers ({}):", self.mcp_servers.len()));
        if self.mcp_servers.is_empty() {
            lines.push("  (none configured)".into());
        } else {
            for s in &self.mcp_servers {
                let state = if !s.enabled {
                    "disabled"
                } else if s.connected {
                    "connected"
                } else {
                    "idle"
                };
                let mut detail = format!(
                    "  - {} [{}] cmd={} timeout={}s tools={}",
                    s.name, state, s.command, s.timeout_secs, s.tool_count
                );
                if let Some(err) = &s.last_error {
                    detail.push_str(&format!(" error={err}"));
                }
                lines.push(detail);
                for warning in &s.warnings {
                    lines.push(format!("      warning: {warning}"));
                }
            }
        }

        lines.push(format!("Skills ({}):", self.skills.len()));
        if self.skills.is_empty() {
            lines.push("  (none discovered)".into());
        } else {
            for sk in &self.skills {
                lines.push(format!(
                    "  - {} [{}] ({}): {}",
                    sk.name, sk.scope, sk.display_path, sk.description
                ));
            }
        }

        if !self.skill_warnings.is_empty() {
            lines.push(format!("Skill warnings ({}):", self.skill_warnings.len()));
            for w in &self.skill_warnings {
                lines.push(format!("  - {}: {}", w.path.display(), w.reason));
            }
        }

        lines.join("\n")
    }
}

impl fmt::Display for ExtensionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// Self-contained runtime combining [`McpManager`] and [`SkillRegistry`] for a
/// `(builder_home, workspace_root)` pair.
pub struct ExtensionRuntime {
    mcp: McpManager,
    skills: SkillRegistry,
}

impl ExtensionRuntime {
    /// Discover both MCP servers and `SKILL.md` skills from explicit
    /// `(builder_home, workspace_root)` directories. The workspace's
    /// `.builder/mcp.json` launches commands, so its servers are loaded only
    /// when `trust_workspace` is true; an untrusted workspace never has a
    /// server configured, spawned, or listed.
    pub fn load(
        builder_home: Option<&Path>,
        workspace_root: &Path,
        trust_workspace: bool,
    ) -> Result<Self> {
        let mcp = McpManager::from_paths(builder_home, workspace_root, trust_workspace)?;
        let skills = SkillRegistry::discover_from_paths(builder_home, Some(workspace_root))?;
        Ok(Self { mcp, skills })
    }

    /// Discover MCP servers and skills using default user-global config paths
    /// (`~/.config/builder`) merged with `workspace_root`, trusted or not as
    /// for [`Self::load`].
    pub fn for_workspace(workspace_root: &Path, trust_workspace: bool) -> Result<Self> {
        let mcp = McpManager::discover(workspace_root, trust_workspace)?;
        let skills = SkillRegistry::discover(workspace_root)?;
        Ok(Self { mcp, skills })
    }

    /// Construct directly from pre-built [`McpManager`] and [`SkillRegistry`].
    pub fn from_parts(mcp: McpManager, skills: SkillRegistry) -> Self {
        Self { mcp, skills }
    }

    /// Access the underlying [`McpManager`].
    pub fn mcp(&self) -> &McpManager {
        &self.mcp
    }

    /// Access the underlying [`SkillRegistry`].
    pub fn skills(&self) -> &SkillRegistry {
        &self.skills
    }

    /// Returns true when neither MCP servers nor skills are configured/discovered.
    pub fn is_empty(&self) -> bool {
        self.mcp.is_empty() && self.skills.is_empty()
    }

    /// Compact skill catalog suitable for trailing `runtime_context`, or `None`
    /// when no skills are discovered.
    pub fn skill_catalog_context(&self) -> Option<String> {
        self.skills.render_catalog()
    }

    /// Load and render a skill's full `SKILL.md` body and companion file list on
    /// demand, or, with `file`, the content of one listed companion file.
    pub fn read_skill(&self, name: &str, file: Option<&str>) -> Result<String> {
        match file {
            Some(file) => self.skills.read_companion(name, file),
            None => Ok(self.skills.load_skill(name)?.render()),
        }
    }

    /// Return the `read_skill` tool definition when at least one skill is available.
    pub fn skill_tool_definition(&self) -> Option<ToolDefinition> {
        (!self.skills.is_empty()).then(read_skill_tool_definition)
    }

    /// Return OpenAI/Builder [`ToolDefinition`] schemas for all enabled MCP servers
    /// in deterministic order.
    pub async fn mcp_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.mcp.tool_definitions().await
    }

    /// Return all extension tool definitions (`read_skill` if skills exist + all MCP tools).
    pub async fn all_extension_tool_definitions(&self) -> Vec<ToolDefinition> {
        let mut defs = Vec::new();
        if let Some(skill_tool) = self.skill_tool_definition() {
            defs.push(skill_tool);
        }
        defs.extend(self.mcp_tool_definitions().await);
        defs
    }

    /// Returns true if `name` is a namespaced MCP tool (`mcp__<server>__<tool>`).
    pub fn is_mcp_tool(&self, name: &str) -> bool {
        is_mcp_tool_name(name)
    }

    /// Dispatch a namespaced MCP tool (`mcp__<server>__<tool>`) and return its
    /// secret-redacted, bounded output.
    pub async fn dispatch_mcp_tool(&self, name: &str, args: Value) -> Result<String> {
        self.mcp.call_namespaced_tool(name, args).await
    }

    /// Snapshot status of all configured MCP servers and discovered skills for
    /// diagnostics, `doctor`, or CLI inspection.
    pub async fn list_status(&self) -> ExtensionStatus {
        ExtensionStatus {
            mcp_servers: self.mcp.server_statuses().await,
            skills: self.skills.list().into_iter().cloned().collect(),
            skill_warnings: self.skills.warnings().to_vec(),
        }
    }

    /// Gracefully shut down all active MCP server child processes.
    pub async fn shutdown(&self) {
        self.mcp.shutdown_all().await;
    }
}
