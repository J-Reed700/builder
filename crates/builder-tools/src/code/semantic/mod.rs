//! Persistent workspace LSP pool.
//!
//! Keeps initialized stdio language servers warm across calls, keyed by
//! `(workspace_root, server, args)`, with `didOpen`/`didChange` document
//! synchronization, auto-detection of installed language servers from workspace
//! markers, scrubbed child environments, request deadlines, idle eviction with
//! graceful `shutdown`+`exit` (idle timeout enforced on every access, with the
//! shutdowns running detached so they never delay an unrelated request, and
//! [`shutdown_global_pool`] at application exit awaiting any still running),
//! automatic restart on crash, and immediate process-group cleanup if a request
//! is cancelled mid-flight.
//!
//! The pool never holds more than its session cap. When every slot is held by a
//! running query, a query for a further server fails with an error (reported to
//! the model like any other failed tool call) instead of growing the pool.
//!
//! Starting a language server remains an `Execute` action and never runs as an
//! implicit read-only subprocess.

mod detect;
mod pool;
mod protocol;
mod result;
mod session;
#[cfg(test)]
mod tests;

pub use detect::{DetectedServer, detect_server, detect_server_with};
pub use pool::{LspPool, global_pool, query, query_with_settings, shutdown_global_pool};
pub use protocol::WarmDiagnostic;
