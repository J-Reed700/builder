//! The domain: the values each bounded context works with, and the traits
//! the outer layers implement for it, with the one way every layer cuts text
//! to a byte budget ([`text`]). It depends on no other workspace crate, and on
//! no storage, transport, runtime or terminal crate (ARCHITECTURE.md).
pub mod domain;
pub mod frontmatter;
pub mod text;
