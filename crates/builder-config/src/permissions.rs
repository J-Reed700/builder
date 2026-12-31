//! Tool permissions and the sandbox a profile runs under.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{net::IpAddr, path::Path};

/// File tool family or canonical file tool targeted by a path-scoped permission
/// rule such as `Edit(src/**)`, `Write(docs/**)`, or `Read(.env*)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileToolScope {
    /// Covers `read_file`.
    Read,
    /// Covers `write_file`.
    Write,
    /// Covers `edit_file`, `multi_edit`, and `apply_patch`.
    Edit,
    /// Covers `edit_file` only.
    EditFile,
    /// Covers `multi_edit` only.
    MultiEdit,
    /// Covers `apply_patch` only.
    ApplyPatch,
}

impl FileToolScope {
    /// Parse a tool scope prefix (case-insensitive) from a path-scoped rule.
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "read" | "read_file" => Some(Self::Read),
            "write" | "write_file" => Some(Self::Write),
            "edit" => Some(Self::Edit),
            "edit_file" => Some(Self::EditFile),
            "multi_edit" => Some(Self::MultiEdit),
            "apply_patch" | "patch" => Some(Self::ApplyPatch),
            _ => None,
        }
    }
}

/// Parsed representation of one entry in `permissions.{allow,deny,ask}_tools`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolRulePattern {
    /// Exact canonical tool name (lowercased), e.g. `edit_file` or `mcp__github__create_issue`.
    Exact(String),
    /// MCP server/tool wildcard, e.g. `mcp__*`, `mcp__github__*`, or `mcp__github__issue_*`.
    McpWildcard {
        /// `None` for `mcp__*` (any server), `Some(server)` for `mcp__<server>__<tool_pattern>`.
        server: Option<String>,
        /// Glob pattern for the raw MCP tool name (using `*` wildcards).
        tool_pattern: String,
    },
    /// Path-scoped file tool rule, e.g. `Edit(src/**)`, `Write(docs/**)`, `Read(.env*)`.
    ScopedFile {
        scope: FileToolScope,
        /// Normalized forward-slash workspace-relative glob pattern.
        glob: String,
    },
}

/// Parse and validate one tool permission rule entry.
pub fn parse_tool_rule(entry: &str) -> std::result::Result<ToolRulePattern, String> {
    if entry.contains(['\n', '\r']) {
        return Err("it contains a line break".into());
    }
    if entry.contains('\0') {
        return Err("it contains a NUL byte".into());
    }
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return Err("it is blank".into());
    }

    // 1. Path-scoped file tool rule: `Tool(glob)`
    if trimmed.contains(['(', ')']) {
        let Some((head, rest)) = trimmed.split_once('(') else {
            return Err("unmatched `)` in tool rule".into());
        };
        let Some(glob_raw) = rest.strip_suffix(')') else {
            return Err("a path-scoped tool rule must end with `)` (e.g. `Edit(src/**)`)".into());
        };
        if glob_raw.contains(['(', ')']) {
            return Err("nested parentheses are not allowed in a path-scoped tool rule".into());
        }
        if head.contains(char::is_whitespace) {
            return Err("a tool name has no spaces".into());
        }
        let Some(scope) = FileToolScope::parse(head) else {
            return Err(format!(
                "`{head}` is not a path-scoped file tool (supported: Read, Write, Edit, read_file, write_file, edit_file, multi_edit, apply_patch)"
            ));
        };
        validate_scoped_glob(glob_raw)?;
        return Ok(ToolRulePattern::ScopedFile {
            scope,
            glob: glob_raw.to_owned(),
        });
    }

    // 2. MCP rule: either exact `mcp__<server>__<tool>` or wildcard
    //    `mcp__*`, `mcp__<server>__*`, `mcp__<server>__<prefix>*`.
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("mcp__") {
        return parse_mcp_rule(&lower);
    }

    // 3. Exact tool name: no wildcards, no whitespace.
    if let Some(glob) = trimmed.chars().find(|c| matches!(c, '*' | '?' | '[' | ']')) {
        return Err(format!(
            "`{glob}` is not a wildcard here; use `Tool(glob)` for file rules (e.g. `Edit(src/**)`), `mcp__<server>__*` for MCP wildcards, or a literal tool name"
        ));
    }
    if trimmed.contains(char::is_whitespace) {
        return Err("a tool name has no spaces".into());
    }
    Ok(ToolRulePattern::Exact(lower))
}

fn parse_mcp_rule(lower: &str) -> std::result::Result<ToolRulePattern, String> {
    if lower.contains(char::is_whitespace) {
        return Err("a tool name has no spaces".into());
    }
    if let Some(bad) = lower
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '*')))
    {
        return Err(format!(
            "`{bad}` is not allowed in an MCP tool rule (use ASCII letters, digits, `_`, `-`, and `*`)"
        ));
    }
    let rest = lower
        .strip_prefix("mcp__")
        .ok_or_else(|| "MCP rule must start with `mcp__`".to_owned())?;
    if rest == "*" {
        return Ok(ToolRulePattern::McpWildcard {
            server: None,
            tool_pattern: "*".into(),
        });
    }
    let Some((server, tool_pattern)) = rest.split_once("__") else {
        return Err(
            "MCP tool rule must be `mcp__*`, `mcp__<server>__<tool>`, or `mcp__<server>__<pattern>` (e.g. `mcp__github__*`)"
                .into(),
        );
    };
    if server.is_empty() || server.len() > 64 || server.contains('*') || server.contains("__") {
        return Err(
            "MCP server name must be a literal 1..=64 char identifier (wildcards are only allowed in the tool part, or `mcp__*`)"
                .into(),
        );
    }
    if tool_pattern.is_empty() || tool_pattern.len() > 64 {
        return Err("MCP tool name/pattern must be 1..=64 characters".into());
    }
    if tool_pattern.contains("**") {
        return Err("MCP wildcard tool pattern cannot contain `**`; use a single `*`".into());
    }
    if tool_pattern.contains('*') {
        Ok(ToolRulePattern::McpWildcard {
            server: Some(server.to_owned()),
            tool_pattern: tool_pattern.to_owned(),
        })
    } else {
        Ok(ToolRulePattern::Exact(lower.to_owned()))
    }
}

fn validate_scoped_glob(glob: &str) -> std::result::Result<(), String> {
    if glob.is_empty() || glob.trim() != glob {
        return Err("path glob cannot be empty or have leading/trailing whitespace".into());
    }
    if glob.contains('\\') {
        return Err("path glob must use forward slashes `/` rather than backslashes".into());
    }
    if glob.starts_with('/') || glob.starts_with('~') {
        return Err("path glob must be workspace-relative, not an absolute or home path".into());
    }
    // Reject Windows drive-letter prefixes such as `C:foo` or `C:/foo`.
    let bytes = glob.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err("path glob must be workspace-relative, not a drive-qualified path".into());
    }
    if glob.contains("//") {
        return Err("path glob cannot contain empty path segments (`//`)".into());
    }
    for segment in glob.split('/') {
        if segment == ".." {
            return Err("path glob cannot contain parent traversal (`..`)".into());
        }
        if segment == "." {
            return Err("path glob cannot contain `.` segments; omit leading `./`".into());
        }
        if segment.contains("***") {
            return Err("path glob cannot contain `***`".into());
        }
        if segment.contains("**") && segment != "**" {
            return Err("`**` must occupy an entire path segment (e.g. `src/**`)".into());
        }
    }
    // Ensure character classes `[...]` and alternations `{...}` are balanced.
    let mut in_bracket = false;
    let mut brace_depth: usize = 0;
    for ch in glob.chars() {
        match ch {
            '[' if !in_bracket => in_bracket = true,
            ']' if in_bracket => in_bracket = false,
            ']' => return Err("unmatched `]` in path glob".into()),
            '{' if !in_bracket => brace_depth += 1,
            '}' if !in_bracket => {
                if brace_depth == 0 {
                    return Err("unmatched `}` in path glob".into());
                }
                brace_depth -= 1;
            }
            _ => {}
        }
    }
    if in_bracket {
        return Err("unclosed `[` in path glob".into());
    }
    if brace_depth != 0 {
        return Err("unclosed `{` in path glob".into());
    }
    Ok(())
}

/// The `[permissions]` table: tool names and shell command prefixes the user
/// has decided about in advance.
///
/// `deny` is refused and `ask` is always put to the user; `allow` only
/// auto-approves what interactive confirmation would otherwise prompt for, and
/// never overrides `ApprovalMode::ReadOnly`. This is the data and its
/// validation; the decision that reads it is made where tools execute.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionsConfig {
    /// Shell command prefixes allowed without prompting (e.g. `["cargo test", "git status"]`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_shell_prefixes: Vec<String>,
    /// Canonical tool names, path-scoped file rules (`Edit(src/**)`), or MCP
    /// wildcards (`mcp__github__*`) allowed without prompting.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_tools: Vec<String>,
    /// Tool names, path-scoped file rules, or MCP wildcards refused whatever
    /// the approval mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny_tools: Vec<String>,
    /// Shell command prefixes that are refused whatever the approval mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny_shell_prefixes: Vec<String>,
    /// Tool names, path-scoped file rules, or MCP wildcards always put to the
    /// user, even in trust mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ask_tools: Vec<String>,
    /// Shell command prefixes that are always put to the user, even in trust mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ask_shell_prefixes: Vec<String>,
}

impl PermissionsConfig {
    /// Every list with its `permissions.*` key, in the order they are documented.
    fn lists(&self) -> [(&'static str, &Vec<String>); 6] {
        [
            ("permissions.deny_tools", &self.deny_tools),
            ("permissions.deny_shell_prefixes", &self.deny_shell_prefixes),
            ("permissions.ask_tools", &self.ask_tools),
            ("permissions.ask_shell_prefixes", &self.ask_shell_prefixes),
            ("permissions.allow_tools", &self.allow_tools),
            (
                "permissions.allow_shell_prefixes",
                &self.allow_shell_prefixes,
            ),
        ]
    }

    pub fn is_empty(&self) -> bool {
        self.lists().iter().all(|(_, list)| list.is_empty())
    }

    /// Validate a single tool rule entry (`allow_tools`, `deny_tools`, or `ask_tools`).
    pub fn validate_tool_entry(entry: &str) -> Result<()> {
        ensure!(!entry.trim().is_empty(), "tool rule entry cannot be blank");
        parse_tool_rule(entry)
            .map(|_| ())
            .map_err(|why| anyhow::anyhow!("tool rule entry {entry:?} can never match: {why}"))
    }

    /// An entry that can never match is an error and not a rule that silently
    /// does nothing: a deny that matches nothing protects nothing. This is the
    /// one check, for the user's file and a project's alike.
    ///
    /// A shell entry is a program and its leading words, compared whole word by
    /// word (`git push` matches `git push origin`), so it cannot hold a wildcard
    /// (`rm *`, `Bash(git push:*)`), a shell operator (`rm; ls`), a quote, a
    /// leading `-` or a leading `NAME=value`. A tool entry is a canonical tool
    /// name, an MCP wildcard (`mcp__github__*`), or a workspace-relative
    /// path-scoped file rule (`Edit(src/**)`, `Write(docs/**)`, `Read(.env*)`).
    /// A blank entry and one with a line break never match either.
    pub fn validate(&self) -> Result<()> {
        for (key, list) in self.lists() {
            let shell = key.ends_with("_shell_prefixes");
            for entry in list {
                ensure!(
                    !entry.trim().is_empty(),
                    "{key} has a blank entry, which never matches anything"
                );
                if let Some(why) = never_matches(entry, shell) {
                    bail!("{key} entry {entry:?} can never match: {why}");
                }
            }
        }
        Ok(())
    }
}

/// Why `entry`, a shell prefix or a tool rule, can never match.
fn never_matches(entry: &str, shell: bool) -> Option<String> {
    if !shell {
        return parse_tool_rule(entry).err();
    }
    if entry.contains(['\n', '\r']) {
        return Some("it contains a line break".into());
    }
    if let Some(glob) = entry.chars().find(|c| matches!(c, '*' | '?' | '[' | ']')) {
        return Some(format!(
            "`{glob}` is not a wildcard here; a shell entry matches whole words from the start (`git push` matches `git push origin`) and a tool entry is a tool's name"
        ));
    }
    if let Some(operator) = entry.chars().find(|c| {
        matches!(
            c,
            ';' | '|' | '&' | '<' | '>' | '(' | ')' | '$' | '`' | '\\' | '"' | '\''
        )
    }) {
        return Some(format!(
            "`{operator}` is shell syntax, and an entry is a program and its words, not a command line"
        ));
    }
    let first = entry.split_whitespace().next()?;
    if first.starts_with('-') {
        return Some("a command starts with a program, not an option".into());
    }
    if first.contains('=') {
        return Some("a leading `NAME=value` is an assignment, not a program".into());
    }
    None
}

/// Validate a domain allowlist entry for the sandbox HTTP/HTTPS egress proxy.
///
/// Accepts exact public DNS hostnames (`api.github.com`) and leading-wildcard
/// subdomain patterns with at least two domain labels (`*.crates.io`). Rejects
/// schemes, ports, paths, IP literals, localhost, link-local/internal names,
/// and overly broad wildcards (`*`, `*.com`).
pub fn validate_allowed_domain(entry: &str) -> Result<String> {
    let trimmed = entry.trim();
    ensure!(
        !trimmed.is_empty(),
        "sandbox.allowed_domains cannot contain a blank entry"
    );
    ensure!(
        !trimmed.chars().any(|c| c.is_whitespace() || c.is_control()),
        "sandbox.allowed_domains entry {entry:?} cannot contain whitespace or control characters"
    );
    ensure!(
        !trimmed.contains("://") && !trimmed.contains(['/', '?', '#', '@', ':', '\\']),
        "sandbox.allowed_domains entry {entry:?} must be a bare hostname or `*.domain.tld` without scheme, port, or path"
    );
    let lower = trimmed.trim_end_matches('.').to_ascii_lowercase();
    ensure!(
        !lower.is_empty() && lower.len() <= 253,
        "sandbox.allowed_domains entry {entry:?} must be 1..=253 bytes"
    );
    let (wildcard, host) = match lower.strip_prefix("*.") {
        Some(rest) => (true, rest),
        None => (false, lower.as_str()),
    };
    ensure!(
        !host.contains('*'),
        "sandbox.allowed_domains entry {entry:?} may only use `*` as a leading `*.` subdomain wildcard"
    );
    ensure!(
        host.parse::<IpAddr>().is_err(),
        "sandbox.allowed_domains entry {entry:?} cannot be a raw IP address"
    );
    ensure!(
        host != "localhost"
            && !host.ends_with(".localhost")
            && !host.ends_with(".local")
            && !host.ends_with(".internal")
            && !host.ends_with(".home.arpa"),
        "sandbox.allowed_domains entry {entry:?} cannot target loopback or local/internal domains"
    );
    let labels: Vec<&str> = host.split('.').collect();
    if wildcard {
        ensure!(
            labels.len() >= 2,
            "sandbox.allowed_domains wildcard {entry:?} must specify at least a second-level domain (e.g. `*.example.com`)"
        );
    }
    for label in &labels {
        ensure!(
            !label.is_empty() && label.len() <= 63,
            "sandbox.allowed_domains entry {entry:?} has an invalid DNS label"
        );
        ensure!(
            !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "sandbox.allowed_domains entry {entry:?} has an invalid DNS label {label:?}"
        );
    }
    if wildcard {
        Ok(format!("*.{host}"))
    } else {
        Ok(host.to_owned())
    }
}

/// The `[sandbox]` table: whether shell commands run in the OS sandbox,
/// whether that sandbox may use the network, extra host path binds, and
/// domain-allowlisted egress proxy domains. Unset leaves the default (off,
/// no network); the `BUILDOG_SANDBOX` and `BUILDOG_SANDBOX_NETWORK`
/// environment variables, when set, win over it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_network: Option<bool>,
    /// Additional host paths exposed read-only inside the sandbox.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_ro_binds: Vec<String>,
    /// Additional host paths exposed read-write inside the sandbox.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_rw_binds: Vec<String>,
    /// Domain allowlist for the local HTTP/HTTPS CONNECT egress proxy. macOS
    /// only: on Linux a sandboxed command has no network unless
    /// `allow_network` is on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
}

impl SandboxConfig {
    /// Validate and normalize one `allowed_domains` entry.
    pub fn validate_allowed_domain(entry: &str) -> Result<String> {
        validate_allowed_domain(entry)
    }

    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.allow_network.is_none()
            && self.extra_ro_binds.is_empty()
            && self.extra_rw_binds.is_empty()
            && self.allowed_domains.is_empty()
    }

    /// Validate bind paths and domain allowlist entries.
    pub fn validate(&self) -> Result<()> {
        for (key, list) in [
            ("sandbox.extra_ro_binds", &self.extra_ro_binds),
            ("sandbox.extra_rw_binds", &self.extra_rw_binds),
        ] {
            for entry in list {
                let trimmed = entry.trim();
                ensure!(!trimmed.is_empty(), "{key} cannot contain a blank path");
                ensure!(
                    !entry.contains(['\n', '\r', '\0']),
                    "{key} entry {entry:?} cannot contain line breaks or NUL bytes"
                );
                ensure!(
                    Path::new(trimmed).is_absolute(),
                    "{key} entry {entry:?} must be an absolute path"
                );
            }
        }
        for domain in &self.allowed_domains {
            validate_allowed_domain(domain)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_mcp_wildcard_and_path_scoped_tool_rules() {
        assert_eq!(
            parse_tool_rule("Edit_File").unwrap(),
            ToolRulePattern::Exact("edit_file".into())
        );
        assert_eq!(
            parse_tool_rule("mcp__*").unwrap(),
            ToolRulePattern::McpWildcard {
                server: None,
                tool_pattern: "*".into(),
            }
        );
        assert_eq!(
            parse_tool_rule("mcp__GitHub__*").unwrap(),
            ToolRulePattern::McpWildcard {
                server: Some("github".into()),
                tool_pattern: "*".into(),
            }
        );
        assert_eq!(
            parse_tool_rule("mcp__github__issue_*").unwrap(),
            ToolRulePattern::McpWildcard {
                server: Some("github".into()),
                tool_pattern: "issue_*".into(),
            }
        );
        assert_eq!(
            parse_tool_rule("Edit(src/**)").unwrap(),
            ToolRulePattern::ScopedFile {
                scope: FileToolScope::Edit,
                glob: "src/**".into(),
            }
        );
        assert_eq!(
            parse_tool_rule("Write(docs/*.md)").unwrap(),
            ToolRulePattern::ScopedFile {
                scope: FileToolScope::Write,
                glob: "docs/*.md".into(),
            }
        );
        assert_eq!(
            parse_tool_rule("Read(.env*)").unwrap(),
            ToolRulePattern::ScopedFile {
                scope: FileToolScope::Read,
                glob: ".env*".into(),
            }
        );
    }

    #[test]
    fn rejects_unsafe_or_ambiguous_tool_rules() {
        for bad in [
            "*",
            "edit_*",
            "mcp__",
            "mcp__github__",
            "mcp__*__*",
            "mcp__github__**",
            "Edit()",
            "Edit( )",
            "Edit(../secrets/**)",
            "Edit(/etc/passwd)",
            "Edit(~/foo)",
            "Edit(C:/Windows/**)",
            "Edit(src\\**)",
            "Edit(src//a)",
            "Edit(./src/**)",
            "Edit(src/**a)",
            "Edit([unclosed)",
            "Edit({a,b)",
            "Bash(git push:*)",
            "shell(rm *)",
            "Edit(src/**) extra",
        ] {
            assert!(parse_tool_rule(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn validates_sandbox_binds_and_allowed_domains() {
        // What counts as absolute depends on the system.
        let (tools, cache) = if cfg!(windows) {
            (r"C:\toolchain", r"C:\cache\cargo")
        } else {
            ("/opt/toolchain", "/var/cache/cargo")
        };
        let valid = SandboxConfig {
            enabled: Some(true),
            allow_network: Some(false),
            extra_ro_binds: vec![tools.into()],
            extra_rw_binds: vec![cache.into()],
            allowed_domains: vec!["api.github.com".into(), "*.crates.io".into()],
        };
        valid.validate().unwrap();

        for bad_domain in [
            "",
            "*",
            "*.com",
            "foo.*.com",
            "https://api.github.com",
            "api.github.com:443",
            "api.github.com/path",
            "127.0.0.1",
            "::1",
            "localhost",
            "foo.localhost",
            "service.local",
            "metadata.google.internal",
            "-bad.example.com",
        ] {
            assert!(
                validate_allowed_domain(bad_domain).is_err(),
                "{bad_domain} should be rejected"
            );
        }

        let relative_bind = SandboxConfig {
            extra_ro_binds: vec!["relative/path".into()],
            ..Default::default()
        };
        assert!(relative_bind.validate().is_err());
    }
}
