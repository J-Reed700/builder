//! Builder's frontends: the terminal, the remote host and the presentation they
//! share. The application they drive is `builder_app`; see ARCHITECTURE.md for
//! the dependency rules.
pub mod legacy;
pub mod presentation;
pub mod remote;
pub mod terminal;
