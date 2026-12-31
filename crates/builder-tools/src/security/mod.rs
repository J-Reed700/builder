//! What a tool may do and see: permission rules and their warnings, the
//! shell sandbox, the scrubbed subprocess environment and output redaction.
pub mod credentials;
pub mod env;
pub mod net;
pub mod permission_rules;
pub mod permission_warnings;
pub mod redact;
pub mod sandbox;
