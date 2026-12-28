//! Persistent workspace LSP pool.
//!
//! Keeps initialized stdio language servers warm across calls, keyed by
//! `(workspace_root, server, args)`, with `didOpen`/`didChange` document
//! synchronization, auto-detection of installed language servers from workspace
//! markers, scrubbed child environments, request deadlines, idle eviction with
//! graceful `shutdown`+`exit` (idle timeout enforced on every access, with the
//! shutdowns running detached so they never delay an unrelated request, and
//! [`shutdown_global_pool`] at application exit awaiting any still running),
//! automatic restart on crash, immediate process-group cleanup if a request is
//! cancelled mid-flight, and a non-blocking background restart on edits.
//!
//! The pool never holds more than its session cap. When every slot is held by a
//! running query, a query for a further server fails with an error (reported to
//! the model like any other failed tool call) instead of growing the pool.
//!
//! Starting a language server is an `Execute` action and never runs as an
//! implicit read-only subprocess: a server may run the project's own code
//! (build scripts, plugins). The `lsp` tool only spawns curated auto-detected
//! servers, never an executable the model names, and an edit only brings back
//! a server that an approved call already started.

mod detect;
mod pool;
mod protocol;
mod result;
mod session;
#[cfg(test)]
mod tests;

use builder_core::domain::research::SymbolFeature;
use serde::{Deserialize, Serialize};

pub use detect::{DetectedServer, detect_server, detect_server_with};
pub use pool::{
    LspPool, LspQuery, global_pool, query, query_lsp, query_with_settings, shutdown_global_pool,
};
pub use protocol::WarmDiagnostic;

/// Semantic LSP operations supported by the pooled language server layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspOperation {
    Definition,
    References,
    Hover,
    DocumentSymbol,
    WorkspaceSymbol,
    Implementation,
    Diagnostics,
}

impl LspOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Definition => "definition",
            Self::References => "references",
            Self::Hover => "hover",
            Self::DocumentSymbol => "document_symbol",
            Self::WorkspaceSymbol => "workspace_symbol",
            Self::Implementation => "implementation",
            Self::Diagnostics => "diagnostics",
        }
    }

    /// Whether this operation requires a 0-based UTF-16 `(line, character)` position.
    pub fn requires_position(self) -> bool {
        matches!(
            self,
            Self::Definition | Self::References | Self::Hover | Self::Implementation
        )
    }

    /// Whether this operation requires a workspace-relative file `path`.
    pub fn requires_path(self) -> bool {
        !matches!(self, Self::WorkspaceSymbol)
    }
}

impl From<&SymbolFeature> for LspOperation {
    fn from(feature: &SymbolFeature) -> Self {
        match feature {
            SymbolFeature::Definition => Self::Definition,
            SymbolFeature::References => Self::References,
            SymbolFeature::Diagnostics => Self::Diagnostics,
        }
    }
}
