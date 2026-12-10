//! Builder application services and adapters. See ARCHITECTURE.md for dependency rules.
pub mod agent;
pub mod code_index;
pub mod command_table;
pub mod completion;
pub mod doctor;
mod embedding;
pub mod image_input;
pub mod input;
pub mod instructions;
pub mod mcp_bridge;
pub mod scheduler;
pub mod startup;
pub mod ui;

pub mod memory;
pub mod presentation;

pub mod remote;
// Compatibility facade for the outbound remote adapter.
pub use remote::connection as remote_connect;
pub mod research;
pub mod retrieval_eval;
