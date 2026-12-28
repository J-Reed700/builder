//! Interactive session-control commands: `/profile`, `/connect`, `/approval`,
//! `/plan`, `/escalate`, `/undo`, `/rewind` and `/status`.
//!
//! Extracted from `interactive::run` so session state transitions, profile
//! switching, macro-phase routing, and status rendering stay orthogonal and
//! easy to test independently of the terminal event loop.

mod custom;
mod fork;
mod history;
mod modes;
mod profile;
mod status;
#[cfg(test)]
mod tests;

pub(super) use custom::resolve_custom_command;
pub(super) use fork::handle_fork_command;

pub(super) use history::{handle_rewind_command, handle_undo_command};
pub(super) use modes::{handle_approval_command, handle_escalate_command, handle_plan_command};
pub(super) use profile::{
    handle_connect_command, handle_profile_command, switch_profile_and_model,
};
pub(super) use status::print_status_panel;
