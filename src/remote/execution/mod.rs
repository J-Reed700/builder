//! Remote chat execution: HTTP admission, run preparation, worker loop,
//! interactive browser approvals, live event projection, and policy lifecycle.

mod approvals;
mod events;
mod http;
mod policy;
mod prepare;
pub(super) mod worker;

#[cfg(test)]
mod tests;

pub(super) use http::{
    MAX_PROMPT_BYTES, router, status_payload, subagent_status_parts, trigger_background_followup,
};
pub(super) use policy::{ForgetUngranted, run_approval};
