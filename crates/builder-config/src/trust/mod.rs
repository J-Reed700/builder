//! Workspace trust for workspace-local configuration.
//!
//! The files in [`gated_files`] make Builder run commands (`.builder/hooks.toml`,
//! `.builder/mcp.json`) or choose which of the user's profiles a session talks
//! to ([`crate::PROJECT_FILES`]), so a cloned repository's copies must not take
//! effect on their own. They are honored only for a workspace the user listed in
//! `trusted_workspaces` in the user-global `config.toml`; a workspace cannot
//! grant itself trust because that file lives outside it.
//!
//! A [`Gate`] is the one check, and the one read. It reads every gated file
//! once when a start begins (bounded, and never through a symbolic link), and
//! everything afterwards works from those bytes: the fingerprint, the review
//! the user is shown, the project settings, the hooks and the MCP servers.
//! A file that changes after the read changes nothing in this start; a later
//! start reads it again. [`crate::Config::change_trust`] is the one writer behind
//! `builder trust`, `builder untrust`, `/trust` and the prompt at start, and a
//! grant pins the fingerprint of the bytes its [`Gate`] holds, which are the
//! bytes that were shown.
//!
//! An entry is either a plain path (trust by path: whatever the workspace's
//! files say later is honored) or a path with the [`Gate::fingerprint`] of the
//! gated files at the time it was granted (trust by content: any change to
//! them is untrusted until the user grants it again). User-global hooks, MCP
//! servers and settings are unaffected.
//!
//! What the gate does not cover: workspace skills (`.agents/skills`,
//! `.builder/skills`) are instructions for the model, not commands Builder
//! runs, load without trust and are not fingerprinted. A gated file that does
//! not exist cannot be protected from a sandboxed command creating it; the
//! sandbox binds the ones that do exist and the directory `.builder`.

mod paths;
mod policy;
mod reader;
mod store;
#[cfg(test)]
mod tests;

pub use paths::{
    HOOKS_FILE, MCP_FILE, PROTECTED_GIT_PATHS, SKILL_DIRS, escape_untrusted, gated_files,
    gated_top_level, is_gated_path, is_protected_git_path,
};
pub use policy::{Gate, TrustState};
pub use reader::{Gated, Refusal};
pub use store::{TrustChange, TrustedWorkspace};
