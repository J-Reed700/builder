//! Managed local `llama-server` daemon: binary & `.gguf` discovery, safe
//! launch specification, private cross-process state, and on-demand lifecycle.

mod discovery;
mod lease;
mod manager;
mod process;
mod spec;
mod state;

pub use discovery::{
    DiscoveredModel, ENV_LLAMA_SERVER, default_model_search_dirs, discover_gguf_models,
    expand_tilde, resolve_binary,
};
pub(crate) use lease::Lease;
pub use manager::{DaemonStatus, LocalServerManager, RunningServer, StopOutcome, set_default_home};
pub(crate) use process::process_alive;
pub use spec::LaunchSpec;
