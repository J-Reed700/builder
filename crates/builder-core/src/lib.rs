//! The domain: the values each bounded context works with, and the traits
//! the outer layers implement for it. It depends on no other workspace crate,
//! and on no storage, transport, runtime or terminal crate (ARCHITECTURE.md).
pub mod domain;
