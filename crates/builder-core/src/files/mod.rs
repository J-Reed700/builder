//! File operations the store and the config writer share: atomic
//! replacement, opening a regular file without following links, and
//! advisory locks.
pub mod atomic_file;
pub(crate) mod lockfile;
pub mod regular_file;
