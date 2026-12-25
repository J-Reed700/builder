//! Managed local `llama-server` daemon: binary & `.gguf` discovery, safe
//! launch specification, private cross-process state, and on-demand lifecycle.

mod discovery;
mod manager;
mod spec;
mod state;

pub use discovery::{
    DiscoveredModel, ENV_LLAMA_SERVER, default_model_search_dirs, discover_gguf_models,
    expand_tilde, resolve_binary,
};
pub use manager::{DaemonStatus, LocalServerManager, RunningServer, StopOutcome};
pub use spec::LaunchSpec;
pub(crate) use state::process_alive;
