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
