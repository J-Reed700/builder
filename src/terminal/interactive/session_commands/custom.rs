//! Declarative custom slash command dispatch (`.builder/commands/*.md` and
//! `~/.config/builder/commands/*.md`).

use builder_app::agent::Agent;
use builder_provider::Endpoint;

/// Resolve and expand a custom slash command line (e.g. `/review-pr 42`).
/// Returns `Some((command_name, expanded_prompt))` if a loaded custom command
/// matches, or `None` otherwise.
pub(in crate::interactive) fn resolve_custom_command(
    agent: &Agent<Endpoint>,
    line: &str,
) -> Option<(String, String)> {
    let extensions = agent.extensions.as_ref()?;
    let (cmd, expanded) = extensions.commands().match_and_expand(line)?;
    Some((cmd.name.clone(), expanded))
}
