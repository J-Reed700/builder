//! Durable domain state. No terminal UI or model transport lives here.
pub mod atomic_file;
pub mod code_index;
pub mod config;
pub mod execution;
pub mod image;
mod lockfile;
pub mod markers;
pub mod protocol;
pub mod regular_file;
pub mod schedule;
pub mod store;

pub mod memory;

pub mod research;
pub mod todo;
