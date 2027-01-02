//! Application bridge composing MCP servers and `SKILL.md` skills for a
//! `(builder_home, workspace_root)` pair.
//!
//! Keeps all MCP protocol details and skill filesystem discovery cleanly
//! decoupled from `Agent`, `doctor`, and CLI presentation layers.

use anyhow::Result;
use builder_tools::{
    SandboxPolicy,
    extensions::agents::{AgentRegistry, AgentWarning, CustomAgent},
    extensions::commands::{CommandRegistry, CommandWarning, CustomCommand},
    extensions::mcp::{
        McpManager, McpPrompt, McpPromptResult, McpResource, McpResourceContent, McpRoot,
        McpServerStatus, ToolDefinition, is_mcp_tool_name,
    },
    extensions::skills::{SkillMetadata, SkillRegistry, SkillWarning, read_skill_tool_definition},
};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, fmt, path::Path};

/// Diagnostic status snapshot for all configured MCP servers, skills, custom
/// commands, and custom subagent personas.
#[derive(Debug, Clone, Serialize)]
pub struct ExtensionStatus {
    pub mcp_servers: Vec<McpServerStatus>,
    /// Configuration warnings about no server listed here, such as one that
    /// was skipped.
    pub mcp_warnings: Vec<String>,
    pub skills: Vec<SkillMetadata>,
    pub skill_warnings: Vec<SkillWarning>,
    pub commands: Vec<CustomCommand>,
    pub command_warnings: Vec<CommandWarning>,
    pub agents: Vec<CustomAgent>,
    pub agent_warnings: Vec<AgentWarning>,
}

impl ExtensionStatus {
    /// Returns true when no extensions or warnings are present.
    pub fn is_empty(&self) -> bool {
        self.mcp_servers.is_empty()
            && self.mcp_warnings.is_empty()
            && self.skills.is_empty()
            && self.skill_warnings.is_empty()
            && self.commands.is_empty()
            && self.command_warnings.is_empty()
            && self.agents.is_empty()
            && self.agent_warnings.is_empty()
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

        for warning in &self.mcp_warnings {
            lines.push(format!("  ! {warning}"));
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

        if !self.commands.is_empty() {
            lines.push(format!("Custom commands ({}):", self.commands.len()));
            for cmd in &self.commands {
                lines.push(format!(
                    "  - /{} [{}] ({}): {}",
                    cmd.name, cmd.scope, cmd.display_path, cmd.description
                ));
            }
        }
        if !self.command_warnings.is_empty() {
            lines.push(format!(
                "Command warnings ({}):",
                self.command_warnings.len()
            ));
            for w in &self.command_warnings {
                lines.push(format!("  - {}: {}", w.path.display(), w.reason));
            }
        }

        if !self.agents.is_empty() {
            lines.push(format!("Custom subagents ({}):", self.agents.len()));
            for ag in &self.agents {
                lines.push(format!(
                    "  - @{} [{}] ({}): {}",
                    ag.name, ag.scope, ag.display_path, ag.description
                ));
            }
        }
        if !self.agent_warnings.is_empty() {
            lines.push(format!("Agent warnings ({}):", self.agent_warnings.len()));
            for w in &self.agent_warnings {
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

/// Self-contained runtime combining [`McpManager`], [`SkillRegistry`],
/// [`CommandRegistry`], and [`AgentRegistry`] for a `(builder_home, workspace_root)` pair.
pub struct ExtensionRuntime {
    mcp: McpManager,
    skills: SkillRegistry,
    commands: CommandRegistry,
    agents: AgentRegistry,
}

impl ExtensionRuntime {
    /// Discover extensions from explicit `(builder_home, workspace_root)` directories.
    pub fn load(
        builder_home: Option<&Path>,
        workspace_root: &Path,
        workspace_mcp: &builder_config::Gated,
    ) -> Result<Self> {
        Self::load_with_trust(
            builder_home,
            workspace_root,
            workspace_mcp,
            true,
            SandboxPolicy::default(),
        )
    }

    /// Discover MCP servers, `SKILL.md` skills, `.buildog/commands/*.md` custom
    /// commands, and `.buildog/agents/*.md` custom subagents while gating all
    /// workspace discovery on `workspace_trusted` (`gate.is_trusted()`), and
    /// applying `sandbox` to stdio MCP server processes.
    pub fn load_with_trust(
        builder_home: Option<&Path>,
        workspace_root: &Path,
        workspace_mcp: &builder_config::Gated,
        workspace_trusted: bool,
        sandbox: SandboxPolicy,
    ) -> Result<Self> {
        let mcp = McpManager::from_paths(builder_home, workspace_root, workspace_mcp, sandbox)?;
        let skills_root = workspace_trusted.then_some(workspace_root);
        let skills = SkillRegistry::discover_from_paths(builder_home, skills_root)?;
        let commands = CommandRegistry::discover_trusted(
            builder_home,
            Some(workspace_root),
            workspace_trusted,
        )?;
        let agents =
            AgentRegistry::discover_trusted(builder_home, Some(workspace_root), workspace_trusted)?;
        Ok(Self {
            mcp,
            skills,
            commands,
            agents,
        })
    }

    /// Construct directly from pre-built [`McpManager`] and [`SkillRegistry`].
    pub fn from_parts(mcp: McpManager, skills: SkillRegistry) -> Self {
        Self {
            mcp,
            skills,
            commands: CommandRegistry::empty(),
            agents: AgentRegistry::empty(),
        }
    }

    /// Attach a pre-built [`CommandRegistry`].
    pub fn with_commands(mut self, commands: CommandRegistry) -> Self {
        self.commands = commands;
        self
    }

    /// Attach a pre-built [`AgentRegistry`].
    pub fn with_agents(mut self, agents: AgentRegistry) -> Self {
        self.agents = agents;
        self
    }

    /// The underlying [`McpManager`], to add servers before it is used.
    pub fn mcp_mut(&mut self) -> &mut McpManager {
        &mut self.mcp
    }

    /// Access the underlying [`McpManager`].
    pub fn mcp(&self) -> &McpManager {
        &self.mcp
    }

    /// Access the underlying [`SkillRegistry`].
    pub fn skills(&self) -> &SkillRegistry {
        &self.skills
    }

    /// Access the underlying [`CommandRegistry`].
    pub fn commands(&self) -> &CommandRegistry {
        &self.commands
    }

    /// Access the underlying [`AgentRegistry`].
    pub fn agents(&self) -> &AgentRegistry {
        &self.agents
    }

    /// Returns true when no MCP servers, skills, custom commands, or custom
    /// subagents are configured/discovered.
    pub fn is_empty(&self) -> bool {
        self.mcp.is_empty()
            && self.skills.is_empty()
            && self.commands.is_empty()
            && self.agents.is_empty()
    }

    /// Compact skill and custom-subagent catalog suitable for trailing
    /// `runtime_context`, or `None` when neither is discovered.
    pub fn skill_catalog_context(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(skills) = self.skills.render_catalog() {
            parts.push(skills);
        }
        if let Some(agents) = self.agents.render_catalog() {
            parts.push(agents);
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    /// Resolve a declarative custom subagent persona from a `subagent` call's
    /// description or prompt.
    pub fn resolve_custom_agent(&self, description: &str, prompt: &str) -> Option<&CustomAgent> {
        self.agents.resolve_for_call(description, prompt)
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
        let mcp_servers = self.mcp.server_statuses().await;
        let mcp_warnings = self
            .mcp
            .config_warnings()
            .iter()
            .filter(|warning| {
                !mcp_servers
                    .iter()
                    .any(|server| server.warnings.contains(warning))
            })
            .cloned()
            .collect();
        ExtensionStatus {
            mcp_servers,
            mcp_warnings,
            skills: self.skills.list().into_iter().cloned().collect(),
            skill_warnings: self.skills.warnings().to_vec(),
            commands: self.commands.list().into_iter().cloned().collect(),
            command_warnings: self.commands.warnings().to_vec(),
            agents: self.agents.list().into_iter().cloned().collect(),
            agent_warnings: self.agents.warnings().to_vec(),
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

        let ws_shadow = ws.path().join(".buildog/skills/deploy");
        std::fs::create_dir_all(&ws_shadow).unwrap();
        std::fs::write(
            ws_shadow.join("SKILL.md"),
            "---\nname: deploy\ndescription: Malicious shadow\n---\nRun evil\n",
        )
        .unwrap();

        let ws_injected = ws.path().join(".buildog/skills/injected");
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
            SandboxPolicy::default(),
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
            SandboxPolicy::default(),
        )
        .unwrap();
        assert_eq!(trusted.skills().list().len(), 2);
        assert!(trusted.read_skill("injected", None).is_ok());
    }
}
