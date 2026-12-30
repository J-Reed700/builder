//! The terminal frontend: line input, rendering, and the full-screen Ratatui
//! workspace. The interactive session loop in `interactive/` belongs to the
//! binary, and `main.rs` declares it.
pub mod input;
pub mod tui;
pub mod ui;
