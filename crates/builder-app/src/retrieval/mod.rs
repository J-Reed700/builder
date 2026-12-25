//! Retrieval shared by memory, research and the code index: bounded
//! embedding access, shared workspace scope and lexical tokenization, and
//! metrics for externally labeled retrieval cases.
pub(crate) mod embedding;
pub mod eval;
pub(crate) mod text;

/// What ends an excerpt that retrieval cut, for whoever must tell a cut one
/// from a whole one.
pub(crate) const EXCERPT_LIMITED: &str = "\n[excerpt limited]";
