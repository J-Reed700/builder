//! Tool permissions and the sandbox a profile runs under.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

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
    /// Canonical tool names allowed without prompting (e.g. `["edit_file", "write_file"]`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_tools: Vec<String>,
    /// Tool names that are refused whatever the approval mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny_tools: Vec<String>,
    /// Shell command prefixes that are refused whatever the approval mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny_shell_prefixes: Vec<String>,
    /// Tool names that are always put to the user, even in trust mode.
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

    /// An entry that can never match is an error and not a rule that silently
    /// does nothing: a deny that matches nothing protects nothing. This is the
    /// one check, for the user's file and a project's alike.
    ///
    /// A shell entry is a program and its leading words, compared whole word by
    /// word (`git push` matches `git push origin`), so it cannot hold a wildcard
    /// (`rm *`, `Bash(git push:*)`), a shell operator (`rm; ls`), a quote, a
    /// leading `-` or a leading `NAME=value`. A tool entry is a tool's name. A
    /// blank entry and one with a line break never match either.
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

/// Why `entry`, a shell prefix or a tool name, can never match.
fn never_matches(entry: &str, shell: bool) -> Option<String> {
    if entry.contains(['\n', '\r']) {
        return Some("it contains a line break".into());
    }
    if let Some(glob) = entry.chars().find(|c| matches!(c, '*' | '?' | '[' | ']')) {
        return Some(format!(
            "`{glob}` is not a wildcard here; a shell entry matches whole words from the start (`git push` matches `git push origin`) and a tool entry is a tool's name"
        ));
    }
    if !shell {
        return entry
            .trim()
            .contains(char::is_whitespace)
            .then(|| "a tool name has no spaces".into());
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

/// The `[sandbox]` table: whether shell commands run in the OS sandbox and
/// whether that sandbox may use the network. Unset leaves the default (off,
/// no network); the `BUILDER_SANDBOX` and `BUILDER_SANDBOX_NETWORK`
/// environment variables, when set, win over it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_network: Option<bool>,
}

impl SandboxConfig {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.allow_network.is_none()
    }
}
