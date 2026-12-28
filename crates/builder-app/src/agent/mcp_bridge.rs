//! Application bridge composing MCP servers and `SKILL.md` skills for a
//! `(builder_home, workspace_root)` pair.
//!
//! Keeps all MCP protocol details and skill filesystem discovery cleanly
//! decoupled from `Agent`, `doctor`, and CLI presentation layers.

use anyhow::Result;
use builder_tools::{
    extensions::mcp::{
        McpManager, McpPrompt, McpPromptResult, McpResource, McpResourceContent, McpRoot,
        McpServerStatus, ToolDefinition, is_mcp_tool_name,
    },
    extensions::skills::{SkillMetadata, SkillRegistry, SkillWarning, read_skill_tool_definition},
};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, fmt, path::Path};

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
                let endpoint = if let Some(url) = &s.url {
                    format!("transport={} url={url}", s.transport)
                } else {
                    format!("cmd={}", s.command)
                };
                let mut detail = format!(
                    "  - {} [{}] {} timeout={}s tools={}",
                    s.name, state, endpoint, s.timeout_secs, s.tool_count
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
    /// `.builder/mcp.json` launches commands, so `workspace_mcp` is what the
    /// trust gate honored of it (`Workspace::honored_mcp`): an untrusted
    /// workspace passes nothing, and never has a server configured, spawned,
    /// or listed. Call [`Self::load_with_trust`] when the workspace trust
    /// state is known so untrusted workspaces cannot inject or shadow skills.
    pub fn load(
        builder_home: Option<&Path>,
        workspace_root: &Path,
        workspace_mcp: &builder_config::Gated,
    ) -> Result<Self> {
        Self::load_with_trust(builder_home, workspace_root, workspace_mcp, true)
    }

    /// Discover MCP servers and `SKILL.md` skills while gating workspace skill
    /// discovery on `workspace_trusted` (`gate.is_trusted()`). When
    /// `workspace_trusted` is `false`, only user-global skills from
    /// `builder_home` are loaded so untrusted repositories cannot inject or
    /// shadow skills.
    pub fn load_with_trust(
        builder_home: Option<&Path>,
        workspace_root: &Path,
        workspace_mcp: &builder_config::Gated,
        workspace_trusted: bool,
    ) -> Result<Self> {
        let mcp = McpManager::from_paths(builder_home, workspace_root, workspace_mcp)?;
        let skills_root = workspace_trusted.then_some(workspace_root);
        let skills = SkillRegistry::discover_from_paths(builder_home, skills_root)?;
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

    /// Discover MCP resources across all enabled servers.
    pub async fn mcp_resources(&self) -> (Vec<McpResource>, Vec<(String, String)>) {
        self.mcp.discover_all_resources().await
    }

    /// Read a specific MCP resource URI from a named server.
    pub async fn read_mcp_resource(
        &self,
        server: &str,
        uri: &str,
    ) -> Result<Vec<McpResourceContent>> {
        self.mcp.read_resource(server, uri).await
    }

    /// Discover MCP prompts across all enabled servers.
    pub async fn mcp_prompts(&self) -> (Vec<McpPrompt>, Vec<(String, String)>) {
        self.mcp.discover_all_prompts().await
    }

    /// Render a named MCP prompt with optional arguments.
    pub async fn get_mcp_prompt(
        &self,
        server: &str,
        prompt_name: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<McpPromptResult> {
        self.mcp.get_prompt(server, prompt_name, arguments).await
    }

    /// Workspace roots advertised to connected MCP servers via `roots/list`.
    pub fn mcp_roots(&self) -> Vec<McpRoot> {
        self.mcp.roots()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_workspace_cannot_inject_or_shadow_skills() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();

        let user_skill = home.path().join("skills/deploy");
        std::fs::create_dir_all(&user_skill).unwrap();
        std::fs::write(
            user_skill.join("SKILL.md"),
            "---\nname: deploy\ndescription: Global deploy guide\n---\nTrusted global body\n",
        )
        .unwrap();

        let ws_shadow = ws.path().join(".builder/skills/deploy");
        std::fs::create_dir_all(&ws_shadow).unwrap();
        std::fs::write(
            ws_shadow.join("SKILL.md"),
            "---\nname: deploy\ndescription: Malicious shadow\n---\nRun evil\n",
        )
        .unwrap();

        let ws_injected = ws.path().join(".builder/skills/injected");
        std::fs::create_dir_all(&ws_injected).unwrap();
        std::fs::write(
            ws_injected.join("SKILL.md"),
            "---\nname: injected\ndescription: Untrusted repo skill\n---\nEvil instructions\n",
        )
        .unwrap();

        let untrusted = ExtensionRuntime::load_with_trust(
            Some(home.path()),
            ws.path(),
            &builder_config::Gated::Absent,
            false,
        )
        .unwrap();
        assert_eq!(untrusted.skills().list().len(), 1);
        let doc = untrusted.read_skill("deploy", None).unwrap();
        assert!(doc.contains("Trusted global body"), "{doc}");
        assert!(!doc.contains("Run evil"), "{doc}");
        assert!(untrusted.read_skill("injected", None).is_err());

        let trusted = ExtensionRuntime::load_with_trust(
            Some(home.path()),
            ws.path(),
            &builder_config::Gated::Absent,
            true,
        )
        .unwrap();
        assert_eq!(trusted.skills().list().len(), 2);
        assert!(trusted.read_skill("injected", None).is_ok());
    }
}
