//! The project layer: the files a trusted workspace may hold and what they
//! may say.
//!
//! # What a project may say
//!
//! A project file is not the user's: a cloned repository ships it. The files
//! are read only for a workspace the caller has found trusted (see
//! [`crate::trust`]), all with the same [`ProjectConfig`], whose fields
//! are the whole allow-list. Anything else is an error naming the key and the
//! file, because `deny_unknown_fields` rejects it before it can mean anything:
//!
//! - choose among the user's own profiles: `default_profile`, the
//!   `[routing]` roles, `[aliases]` and `favorites`, each naming a profile
//!   that exists in the user's config;
//! - `[pipeline]` settings;
//! - `system_prompt`, text added to the system prompt of sessions started in
//!   the workspace (a trusted repository can already add `AGENTS.md`);
//! - tighten only: `[permissions]` can add `deny_*` and `ask_*` entries and
//!   keep fewer `allow_*` entries, `[sandbox]` can turn the sandbox on and the
//!   network off.
//!
//! Never: endpoints, credentials, headers, transport, request-body fields,
//! fallbacks, per-model entries, new profiles or trust.

use crate::{PermissionsConfig, RoleTarget, trust::Gate};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The workspace files that make up the project layer, lowest first. Later
/// files win where they set the same thing. Every one has the same allow-list:
/// the gitignored `.local` file is the user's own only by convention, and a
/// repository can ship it.
pub const PROJECT_FILES: [&str; 3] = [
    ".builder.toml",
    ".builder/config.toml",
    ".builder/config.local.toml",
];

/// The most text a project may add to the system prompt.
pub const MAX_SYSTEM_PROMPT_BYTES: usize = 16 * 1024;

/// The routing roles a project may name. `escalate_on_stall` is not among
/// them: it decides when a session leaves its own model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectRouting {
    pub planner: Option<RoleTarget>,
    pub implementer: Option<RoleTarget>,
    pub reviewer: Option<RoleTarget>,
    pub small: Option<RoleTarget>,
}

impl ProjectRouting {
    /// Configured routing role targets in [`crate::ROUTING_ROLES`] order.
    pub fn targets(&self) -> impl Iterator<Item = (&'static str, &RoleTarget)> {
        [
            ("planner", &self.planner),
            ("implementer", &self.implementer),
            ("reviewer", &self.reviewer),
            ("small", &self.small),
        ]
        .into_iter()
        .filter_map(|(role, target)| target.as_ref().map(|target| (role, target)))
    }
}

/// `[permissions]` in a project file. Adding to `deny_*` and `ask_*` only
/// narrows what runs unattended. An `allow_*` list keeps only the entries the
/// user's own list also holds, so it can shrink the user's allow-list and
/// never extend it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectPermissions {
    pub deny_tools: Vec<String>,
    pub deny_shell_prefixes: Vec<String>,
    pub ask_tools: Vec<String>,
    pub ask_shell_prefixes: Vec<String>,
    pub allow_tools: Option<Vec<String>>,
    pub allow_shell_prefixes: Option<Vec<String>>,
}

impl ProjectPermissions {
    /// The same check the user's own `[permissions]` gets: a blank entry would
    /// match every command, and one with a line break can never match.
    fn validate(&self) -> Result<()> {
        PermissionsConfig {
            deny_tools: self.deny_tools.clone(),
            deny_shell_prefixes: self.deny_shell_prefixes.clone(),
            ask_tools: self.ask_tools.clone(),
            ask_shell_prefixes: self.ask_shell_prefixes.clone(),
            allow_tools: self.allow_tools.clone().unwrap_or_default(),
            allow_shell_prefixes: self.allow_shell_prefixes.clone().unwrap_or_default(),
        }
        .validate()
    }
}

/// `[sandbox]` in a project file: it may only ask for more isolation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectSandbox {
    /// Only `true` is accepted.
    pub enabled: Option<bool>,
    /// Only `false` is accepted.
    pub allow_network: Option<bool>,
}

/// One project settings file: the allow-list, and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub default_profile: Option<String>,
    pub routing: ProjectRouting,
    pub aliases: BTreeMap<String, String>,
    pub favorites: Vec<String>,
    pub pipeline: BTreeMap<String, toml::Value>,
    /// Added to the system prompt of a session started in this workspace. A
    /// session keeps the prompt it started with.
    pub system_prompt: Option<String>,
    pub permissions: ProjectPermissions,
    pub sandbox: ProjectSandbox,
}

impl ProjectConfig {
    /// The values no user config could make tighter: a project that asks to
    /// switch the sandbox off or open the network is refused outright rather
    /// than quietly ignored.
    fn validate(&self) -> Result<()> {
        if let Some(prompt) = &self.system_prompt {
            ensure!(
                !prompt.trim().is_empty() && prompt.len() <= MAX_SYSTEM_PROMPT_BYTES,
                "system_prompt must be text of at most {MAX_SYSTEM_PROMPT_BYTES} bytes"
            );
        }
        self.permissions.validate()?;
        ensure!(
            self.sandbox.enabled != Some(false),
            "sandbox.enabled = false would loosen the sandbox; a project can only turn it on"
        );
        ensure!(
            self.sandbox.allow_network != Some(true),
            "sandbox.allow_network = true would loosen the sandbox; a project can only turn the network off"
        );
        Ok(())
    }
}

/// A project file that was read and passed the allow-list.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectFile {
    pub path: PathBuf,
    pub config: ProjectConfig,
}

/// The project files of the workspace `gate` was read for, in
/// [`PROJECT_FILES`] order, parsed from the bytes the gate holds. An untrusted
/// workspace has no project layer: the result is empty, and what is passed to
/// [`Stack::open`] is nothing.
///
/// A file that is not valid, or says anything outside [`ProjectConfig`], is an
/// error naming the file and what is wrong. The message does not quote the
/// file's lines, but a value of the wrong type is quoted as the TOML parser
/// reports it (`invalid type: string "x", expected f64`), so an error can
/// contain that one value.
pub fn load_project(gate: &Gate) -> Result<Vec<ProjectFile>> {
    let mut files = Vec::new();
    for relative in PROJECT_FILES {
        let path = gate.root().join(relative);
        let Some(source) = gate
            .honored(relative)
            .text(format_args!("Cannot read {}:", path.display()))?
        else {
            continue;
        };
        let config: ProjectConfig = toml::from_str(source).map_err(|error| {
            // The message names the field; the error's own text would quote the line.
            anyhow::anyhow!(
                "Invalid project config {}: {}",
                path.display(),
                error.message()
            )
        })?;
        config
            .validate()
            .with_context(|| format!("Invalid project config {}", path.display()))?;
        files.push(ProjectFile { path, config });
    }
    Ok(files)
}
