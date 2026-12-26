//! The application layer, one module per bounded context: the agent's run
//! loop, sessions, memory, research, the code index, retrieval, scheduling,
//! diagnostics and the bootstrap every start goes through. It depends on the
//! domain, the configuration and the infrastructure crates, never on a
//! frontend (ARCHITECTURE.md).
pub mod agent;
pub mod bootstrap;
pub mod code_index;
pub mod diagnostics;
pub mod maintenance;
pub mod memory;
pub mod research;
pub mod retrieval;
pub mod review;
pub mod scheduling;
pub mod session;
pub mod structured;

/// Return up to the first 8 Unicode scalar values of an identifier without
/// ever panicking on short strings or multi-byte UTF-8 boundaries.
pub fn short_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(idx, _)| &id[..idx])
}
