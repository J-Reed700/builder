//! Domain values: messages and their markers, execution facts, memory,
//! research, routing, schedules, to-dos, code-index records, images and
//! shared digest/vector math. None of them depends on storage or an adapter
//! (`tests/architecture/main.rs`).
pub mod code_index;
pub mod context;
pub mod embedding;
pub mod execution;
pub mod image;
pub mod markers;
pub mod memory;
pub mod protocol;
pub mod research;
pub mod routing;
pub mod schedule;
pub mod session;
pub mod subagent;
pub mod todo;
pub mod usage;
pub mod vector;
