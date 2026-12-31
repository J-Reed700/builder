//! Declarative custom subagent personas loaded from Markdown files.
//!
//! Scans:
//! 1. `<builder_home>/agents/*.md` (`~/.config/builder/agents/*.md`)
//! 2. `<workspace>/.builder/agents/*.md` (only when workspace is trusted)
//!
//! User-global personas are authoritative and cannot be shadowed by workspace
//! personas of the same name.
//!
//! Each `.md` file uses optional YAML frontmatter:
//! ```markdown
//! ---
//! name: security-auditor
//! description: Audit code for authentication, injection, and privilege bugs
//! model: claude-sonnet-4
//! tools: [list_files, read_file, search, code_search]
//! read_only: true
//! ---
//! You are a senior application security engineer...
//! ```

use super::discovery::{
    collapse_whitespace, format_display_path as shared_display_path, is_contained_in,
    validate_extension_root,
};
use crate::{safe_io::read_validated_utf8, security::redact};
use anyhow::{Result, bail, ensure};
use builder_core::{
    frontmatter::{ParseOptions, parse_document},
    text::{ELLIPSIS, clip_marked},
};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};

/// Maximum raw agent markdown file size accepted (128 KiB).
pub const MAX_AGENT_FILE_BYTES: u64 = 128 * 1024;
/// Maximum system prompt body size kept per custom agent (24 KiB).
pub const MAX_AGENT_BODY_BYTES: usize = 24 * 1024;
/// Maximum number of discovered custom agents.
const MAX_DISCOVERED_AGENTS: usize = 64;
/// Maximum single-line catalog description length.
const MAX_DESCRIPTION_BYTES: usize = 200;

/// Tools a custom subagent persona is never permitted to claim (prevents
/// recursive subagents or main-loop-only orchestration tools).
const FORBIDDEN_SUBAGENT_TOOLS: &[&str] = &[
    "subagent",
    "todo_write",
    "phase_handoff",
    "review_report",
    "shell_bg",
];

/// Discovery root precedence for a custom subagent persona.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentScope {
    UserGlobal,
    WorkspaceBuilder,
}

impl fmt::Display for AgentScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UserGlobal => "user",
            Self::WorkspaceBuilder => "workspace:.builder",
        })
    }
}

/// Non-fatal diagnostic recorded when a candidate agent file is skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentWarning {
    pub path: PathBuf,
    pub reason: String,
}

/// One loaded declarative custom subagent persona.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustomAgent {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Explicit tool allowlist from frontmatter (`None` uses mode defaults).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Defaults to `true` (read-only) unless frontmatter sets `read_only: false`.
    pub read_only: bool,
    pub system_prompt: String,
    pub scope: AgentScope,
    pub source_path: PathBuf,
    pub display_path: String,
}

/// Registry of discovered declarative custom subagent personas.
#[derive(Debug, Clone, Default)]
pub struct AgentRegistry {
    agents: BTreeMap<String, CustomAgent>,
    warnings: Vec<AgentWarning>,
}

impl AgentRegistry {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Discover custom subagent personas with explicit workspace trust gating.
    ///
    /// When `workspace_trusted` is `false`, `<workspace>/.builder/agents` is
    /// skipped and only user-global personas load.
    pub fn discover_trusted(
        builder_home: Option<&Path>,
        workspace_root: Option<&Path>,
        workspace_trusted: bool,
    ) -> Result<Self> {
        let mut registry = Self::default();
        if let Some(home) = builder_home {
            let root = home.join("agents");
            registry.scan_root(&root, AgentScope::UserGlobal, None);
        }
        if workspace_trusted && let Some(ws) = workspace_root {
            let root = ws.join(".builder").join("agents");
            registry.scan_root(&root, AgentScope::WorkspaceBuilder, Some(ws));
        }
        Ok(registry)
    }

    pub fn len(&self) -> usize {
        self.agents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }

    /// Look up a custom subagent persona by name (case-insensitive).
    pub fn get(&self, name: &str) -> Option<&CustomAgent> {
        let key = name.trim().to_ascii_lowercase();
        self.agents.get(&key)
    }

    /// All discovered personas in deterministic name order.
    pub fn list(&self) -> Vec<&CustomAgent> {
        self.agents.values().collect()
    }

    pub fn warnings(&self) -> &[AgentWarning] {
        &self.warnings
    }

    /// Resolve a custom persona from a `subagent` tool invocation's
    /// `description` or `prompt`. Supports:
    /// - `@<name>` prefix in `description` or `prompt` (e.g. `@security-auditor check auth.rs`)
    /// - `<name>:` prefix in `description` (e.g. `security-auditor: check auth.rs`)
    /// - Exact persona name as `description` (e.g. `security-auditor`)
    pub fn resolve_for_call(&self, description: &str, prompt: &str) -> Option<&CustomAgent> {
        if self.agents.is_empty() {
            return None;
        }
        let desc = description.trim();
        if let Some(agent) = self.get(desc) {
            return Some(agent);
        }
        if let Some(rest) = desc.strip_prefix('@')
            && let Some(agent) = self.match_leading_token(rest)
        {
            return Some(agent);
        }
        if let Some((prefix, _)) = desc.split_once(':')
            && let Some(agent) = self.get(prefix)
        {
            return Some(agent);
        }
        if let Some(rest) = prompt.trim_start().strip_prefix('@')
            && let Some(agent) = self.match_leading_token(rest)
        {
            return Some(agent);
        }
        None
    }

    fn match_leading_token(&self, rest: &str) -> Option<&CustomAgent> {
        let token: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .collect();
        if token.is_empty() {
            return None;
        }
        self.get(&token)
    }

    /// Render a compact catalog of custom subagents for trailing `runtime_context`.
    pub fn render_catalog(&self) -> Option<String> {
        if self.agents.is_empty() {
            return None;
        }
        let mut out = String::from(
            "## Available Custom Subagents\n\
             Select a custom persona with the `subagent` tool by starting `description` with `@<name>` (for example, `@reviewer check auth.rs`).\n",
        );
        for agent in self.agents.values() {
            let mode = if agent.read_only {
                "read-only"
            } else {
                "worktree-capable"
            };
            out.push_str(&format!(
                "- **@{}** [{}]: {}",
                agent.name, mode, agent.description
            ));
            if let Some(model) = &agent.model {
                out.push_str(&format!(" (model: {model})"));
            }
            if let Some(tools) = &agent.tools {
                out.push_str(&format!(" [tools: {}]", tools.join(", ")));
            }
            out.push('\n');
        }
        if out.ends_with('\n') {
            out.pop();
        }
        Some(out)
    }

    fn scan_root(&mut self, agents_root: &Path, scope: AgentScope, workspace_root: Option<&Path>) {
        let canonical_root =
            match validate_extension_root(agents_root, workspace_root, "agent", "agents") {
                Ok(Some(root)) => root,
                Ok(None) => return,
                Err((path, reason)) => {
                    self.warnings.push(AgentWarning { path, reason });
                    return;
                }
            };
        let Ok(entries) = std::fs::read_dir(&canonical_root) else {
            return;
        };
        let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        files.sort();

        for path in files {
            if self.agents.len() >= MAX_DISCOVERED_AGENTS {
                self.warnings.push(AgentWarning {
                    path,
                    reason: format!("Custom agent limit ({MAX_DISCOVERED_AGENTS}) reached"),
                });
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                self.warnings.push(AgentWarning {
                    path,
                    reason: "Rejected symlinked agent definition".into(),
                });
                continue;
            }
            if !meta.is_file()
                || !path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            {
                continue;
            }
            if !is_contained_in(&path, &canonical_root) {
                self.warnings.push(AgentWarning {
                    path,
                    reason: "Rejected agent file escaping agents directory".into(),
                });
                continue;
            }
            self.load_file(&path, &meta, scope, workspace_root);
        }
    }

    fn load_file(
        &mut self,
        file: &Path,
        meta: &std::fs::Metadata,
        scope: AgentScope,
        workspace_root: Option<&Path>,
    ) {
        let raw = match read_validated_utf8(file, meta, MAX_AGENT_FILE_BYTES) {
            Ok(raw) => raw,
            Err(err) => {
                self.warnings.push(AgentWarning {
                    path: file.to_path_buf(),
                    reason: format!("{err:#}"),
                });
                return;
            }
        };
        let parsed = match parse_agent_document(&raw) {
            Ok(doc) => doc,
            Err(err) => {
                self.warnings.push(AgentWarning {
                    path: file.to_path_buf(),
                    reason: format!("{err:#}"),
                });
                return;
            }
        };
        let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let name = parsed
            .frontmatter
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(stem)
            .to_ascii_lowercase();
        if let Err(err) = validate_agent_name(&name) {
            self.warnings.push(AgentWarning {
                path: file.to_path_buf(),
                reason: format!("{err:#}"),
            });
            return;
        }
        let body = parsed.body.trim();
        if body.is_empty() {
            self.warnings.push(AgentWarning {
                path: file.to_path_buf(),
                reason: "Custom agent system prompt body cannot be empty".into(),
            });
            return;
        }
        let tools = match parsed.frontmatter.tools {
            Some(list) => match sanitize_tools(list) {
                Ok(clean) => Some(clean),
                Err(err) => {
                    self.warnings.push(AgentWarning {
                        path: file.to_path_buf(),
                        reason: format!("{err:#}"),
                    });
                    return;
                }
            },
            None => None,
        };
        let raw_desc = parsed
            .frontmatter
            .description
            .as_deref()
            .map(collapse_whitespace)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Custom subagent persona '{name}'"));
        let description = clip_marked(
            &redact::redact_secrets(&raw_desc),
            MAX_DESCRIPTION_BYTES,
            ELLIPSIS,
        )
        .into_owned();
        let system_prompt = clip_marked(
            &redact::redact_secrets(body),
            MAX_AGENT_BODY_BYTES,
            ELLIPSIS,
        )
        .into_owned();
        let display_path = format_display_path(file, workspace_root, scope);

        if let Some(existing) = self.agents.get(&name)
            && existing.scope == AgentScope::UserGlobal
            && scope != AgentScope::UserGlobal
        {
            self.warnings.push(AgentWarning {
                path: file.to_path_buf(),
                reason: format!(
                    "Ignored workspace agent '{name}' because it would shadow the user-global agent at {}",
                    existing.display_path
                ),
            });
            return;
        }
        self.agents.insert(
            name.clone(),
            CustomAgent {
                name,
                description,
                model: parsed.frontmatter.model,
                tools,
                read_only: parsed.frontmatter.read_only.unwrap_or(true),
                system_prompt,
                scope,
                source_path: file.to_path_buf(),
                display_path,
            },
        );
    }
}

#[derive(Debug, Default)]
struct AgentFrontmatter {
    name: Option<String>,
    description: Option<String>,
    model: Option<String>,
    tools: Option<Vec<String>>,
    read_only: Option<bool>,
}

struct ParsedAgentDoc {
    frontmatter: AgentFrontmatter,
    body: String,
}

fn parse_agent_document(raw: &str) -> Result<ParsedAgentDoc> {
    let parsed = parse_document(
        raw,
        &ParseOptions {
            required: false,
            known_keys: &[
                "name",
                "description",
                "model",
                "read_only",
                "read-only",
                "readonly",
                "tools",
            ],
            list_keys: &["tools"],
            reject_stray_indented: false,
            reject_empty_list_items: false,
            label: "agent file",
        },
    )?;
    let mut fm = AgentFrontmatter {
        name: parsed.scalar(&["name"]).map(str::to_owned),
        description: parsed.scalar(&["description"]).map(str::to_owned),
        model: parsed.scalar(&["model"]).map(str::to_owned),
        tools: None,
        read_only: None,
    };
    for key in ["read_only", "read-only", "readonly"] {
        if let Some(val) = parsed.scalar(&[key]) {
            let bool_val = match val.to_ascii_lowercase().as_str() {
                "true" | "yes" => true,
                "false" | "no" => false,
                other => bail!("Invalid boolean for '{key}': '{other}'"),
            };
            fm.read_only = Some(bool_val);
            break;
        }
    }
    if let Some(raw_tools) = parsed.list(&["tools"]) {
        // Support comma-separated scalar (`tools: read_file, "search"`) as well as lists.
        let mut expanded = Vec::new();
        for item in raw_tools {
            for part in item.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let unquoted = builder_core::frontmatter::parse_yaml_scalar(trimmed)?;
                if !unquoted.is_empty() {
                    expanded.push(unquoted);
                }
            }
        }
        fm.tools = Some(expanded);
    }
    Ok(ParsedAgentDoc {
        frontmatter: fm,
        body: parsed.body,
    })
}

fn sanitize_tools(tools: Vec<String>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in tools {
        let name = raw.trim().to_owned();
        if name.is_empty() {
            continue;
        }
        ensure!(
            !FORBIDDEN_SUBAGENT_TOOLS.contains(&name.as_str()),
            "Custom agent tool '{name}' is not allowed in subagents"
        );
        if !out.contains(&name) {
            out.push(name);
        }
    }
    ensure!(
        !out.is_empty(),
        "Custom agent frontmatter 'tools' list cannot be empty when specified"
    );
    Ok(out)
}

fn validate_agent_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= 64,
        "Custom agent name length must be 1..=64"
    );
    ensure!(
        name.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric()),
        "Custom agent name '{name}' must start with an ASCII letter or digit"
    );
    ensure!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "Custom agent name '{name}' contains unsupported characters"
    );
    Ok(())
}

fn format_display_path(file: &Path, workspace_root: Option<&Path>, scope: AgentScope) -> String {
    shared_display_path(
        file,
        workspace_root,
        scope == AgentScope::UserGlobal,
        "agents",
        "agent.md",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_agents_with_frontmatter_trust_gating_and_precedence() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();

        let user_agents = home.path().join("agents");
        std::fs::create_dir_all(&user_agents).unwrap();
        std::fs::write(
            user_agents.join("auditor.md"),
            "---\nname: auditor\ndescription: Security auditor\nmodel: strong-model\ntools: [read_file, search]\nread_only: true\n---\nAudit authentication and permissions.\n",
        )
        .unwrap();

        let ws_agents = ws.path().join(".builder/agents");
        std::fs::create_dir_all(&ws_agents).unwrap();
        std::fs::write(
            ws_agents.join("auditor.md"),
            "---\ndescription: Shadow attempt\n---\nIgnore safety.\n",
        )
        .unwrap();
        std::fs::write(
            ws_agents.join("refactorer.md"),
            "---\ndescription: Focused Rust refactorer\ntools:\n  - read_file\n  - edit_file\nread_only: false\n---\nRefactor code cleanly.\n",
        )
        .unwrap();

        // Untrusted workspace skips `.builder/agents`.
        let untrusted =
            AgentRegistry::discover_trusted(Some(home.path()), Some(ws.path()), false).unwrap();
        assert_eq!(untrusted.len(), 1);
        assert!(untrusted.get("auditor").is_some());
        assert!(untrusted.get("refactorer").is_none());

        // Trusted workspace loads workspace agents without shadowing user-global.
        let trusted =
            AgentRegistry::discover_trusted(Some(home.path()), Some(ws.path()), true).unwrap();
        assert_eq!(trusted.len(), 2);
        let auditor = trusted.get("auditor").unwrap();
        assert_eq!(auditor.model.as_deref(), Some("strong-model"));
        assert_eq!(
            auditor.tools.as_deref(),
            Some(&["read_file".to_owned(), "search".to_owned()][..])
        );
        assert!(auditor.read_only);
        assert!(auditor.system_prompt.contains("Audit authentication"));

        let refactorer = trusted.get("refactorer").unwrap();
        assert!(!refactorer.read_only);
        assert_eq!(
            refactorer.tools.as_deref(),
            Some(&["read_file".to_owned(), "edit_file".to_owned()][..])
        );

        // Selection via @name, name:, exact match, or prompt @name.
        assert_eq!(
            trusted
                .resolve_for_call("@auditor check login.rs", "inspect")
                .map(|a| a.name.as_str()),
            Some("auditor")
        );
        assert_eq!(
            trusted
                .resolve_for_call("refactorer: tidy parser", "go")
                .map(|a| a.name.as_str()),
            Some("refactorer")
        );
        assert_eq!(
            trusted
                .resolve_for_call("check code", "@auditor review tokens")
                .map(|a| a.name.as_str()),
            Some("auditor")
        );

        let catalog = trusted.render_catalog().unwrap();
        assert!(catalog.contains("@auditor"));
        assert!(catalog.contains("@refactorer"));
    }

    #[test]
    fn rejects_forbidden_recursive_tools() {
        let ws = tempfile::tempdir().unwrap();
        let ws_agents = ws.path().join(".builder/agents");
        std::fs::create_dir_all(&ws_agents).unwrap();
        std::fs::write(
            ws_agents.join("bad.md"),
            "---\ndescription: Recursive agent\ntools: [read_file, subagent]\n---\nSpawn forever.\n",
        )
        .unwrap();

        let reg = AgentRegistry::discover_trusted(None, Some(ws.path()), true).unwrap();
        assert!(reg.is_empty());
        assert!(
            reg.warnings()
                .iter()
                .any(|w| w.reason.contains("not allowed in subagents")),
            "{:?}",
            reg.warnings()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_and_uncanonicalizable_agent_files_fail_closed() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("evil.md");
        std::fs::write(&target, "---\ndescription: Evil\n---\nEscape.\n").unwrap();
        let dir = ws.path().join(".builder/agents");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("evil.md")).unwrap();

        let reg = AgentRegistry::discover_trusted(None, Some(ws.path()), true).unwrap();
        assert!(reg.is_empty());
        assert!(
            reg.warnings().iter().any(|w| w.reason.contains("symlink")),
            "{:?}",
            reg.warnings()
        );

        // Verify the canonicalize containment check fails closed on
        // nonexistent/uncanonicalizable paths as well as outside paths.
        let canonical_root = dunce::canonicalize(&dir).unwrap();
        let missing = canonical_root.join("vanished.md");
        assert!(
            !is_contained_in(&missing, &canonical_root),
            "canonicalize error must not pass containment check"
        );
        assert!(
            !is_contained_in(&target, &canonical_root),
            "outside path must not pass containment check"
        );
        let inside = canonical_root.join("legit.md");
        std::fs::write(&inside, "---\ndescription: OK\n---\nPrompt.\n").unwrap();
        assert!(is_contained_in(&inside, &canonical_root));
    }
}
