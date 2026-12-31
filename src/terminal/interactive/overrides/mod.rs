//! Interactive `/model`, `/set`, and `/effort` runtime handlers plus
//! slash-command argument splitting and `llama-gate` pre-warm helpers.

mod args;
mod effort;
mod gate;
mod model;
mod set;

pub(crate) use args::split_args;
pub(crate) use effort::handle_effort_command;
pub(crate) use gate::{
    StashedKeys, await_gate_swap, await_gate_swap_with_label, poll_cancel_key,
    prewarm_gate_if_needed,
};
pub(crate) use model::{handle_model_command, served_ids};
pub(super) use set::handle_set_command;
