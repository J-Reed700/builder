//! Concrete SQLite repository. Connections and transaction boundaries are private
//! to this crate; domain models never issue SQL. [`Store`] implements the
//! repository traits of the domain modules; opening, locks and transactions
//! stay on the concrete type.
mod code_index;
mod database;
mod images;
pub mod legacy;
mod memory;
mod migrations;
mod provider;
mod research;
mod schedules;
mod session_state;
mod sessions;
mod usage;

use anyhow::{Context, Result};
use builder_config::files::lockfile::{lock_contended, private_lock_options};
use builder_core::domain::protocol::Message;
use fs2::FileExt;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use std::{cell::RefCell, collections::HashMap, fs::File, path::PathBuf};

pub use builder_core::domain::execution::{ToolOutcome, ToolRunState};
pub use builder_core::domain::schedule::RequestedSchedule;
pub use builder_core::domain::session::{Session, TurnFileCheckpointInput};
pub use builder_core::domain::subagent::{
    SavedReport, SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentRecord,
    SubagentRepository, SubagentStartMeta, SubagentStatus, UndeliveredReport,
};
pub use builder_core::domain::usage::{ModelUsage, UsageSample};
pub use schedules::SchedulerGuard;

pub const INTERRUPTED_SIDE_EFFECT_FREE: &str = "ERROR: Interrupted before this result was saved. The call has no side effects; repeat it if the result is still needed.";
#[derive(Default)]
struct IndexPool {
    connections: HashMap<String, (Connection, u64)>,
    tick: u64,
}

impl IndexPool {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }
}

pub struct Store {
    conn: Connection,
    /// Derived repository indexes live outside the authoritative conversation
    /// journal, one database per checkout, opened on first use. A bulk index
    /// write can never take the writer lock needed to save a user message,
    /// tool claim, or tool result, nor block another checkout's index.
    indexes: RefCell<IndexPool>,
    home: PathBuf,
}

/// Held for the entire agent lifetime; prevents two processes driving one session.
pub struct SessionGuard {
    file: File,
}

/// The sole-writer capability for one checkout's index across Builder
/// processes. Every index mutation requires it, so SQLite never sees two
/// writers on one index database and readers never wait on a writer (WAL).
/// Losing the process releases the advisory lock automatically.
pub struct CodeIndexGuard {
    file: File,
    scope: String,
}

impl CodeIndexGuard {
    pub fn scope(&self) -> &str {
        &self.scope
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

impl Drop for CodeIndexGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

impl Store {
    /// Acquire the journal writer at the transaction boundary. SQLite's
    /// default DEFERRED mode can create a read snapshot and then fail an
    /// upgrade immediately with SQLITE_BUSY_SNAPSHOT; IMMEDIATE makes writer
    /// contention happen before any transaction work is performed.
    fn journal_transaction(&mut self) -> Result<Transaction<'_>> {
        self.conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Authoritative journal remained busy before a durable write")
    }
}

/// Chunk size for batched SQL `IN (?1, ?2, ...)` clauses, safely below
/// SQLite's parameter-count ceiling.
const SQLITE_IN_BATCH_SIZE: usize = 500;

/// Build positional SQL placeholders `"?start,?start+1,..."` for `IN (...)`.
fn sql_placeholders(start: usize, count: usize) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(count * 4);
    for offset in 0..count {
        if offset > 0 {
            out.push(',');
        }
        let _ = write!(out, "?{}", start + offset);
    }
    out
}

/// SQL for [`Message::is_from_user`] on a row of `messages`.
///
/// [`Message::is_from_user`]: builder_core::domain::protocol::Message::is_from_user
fn from_user() -> String {
    use builder_core::domain::markers::RUNTIME_PREFIXES;
    let mut sql = "(json_extract(body,'$.role')='user'".to_owned();
    for prefix in RUNTIME_PREFIXES {
        sql += &format!(
            " AND substr(COALESCE(json_extract(body,'$.content'),''),1,{})<>'{prefix}'",
            prefix.chars().count()
        );
    }
    sql + ")"
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Append `message` to the journal and return its sequence number.
/// The bytes of any pictures the message still carries are stored in the same
/// transaction, so the two commit or neither does. The first message from the
/// person names a session that was created before there was one.
fn insert_message(tx: &Transaction<'_>, id: &str, message: &Message) -> Result<i64> {
    use builder_core::domain::session::{UNTITLED, UNTITLED_ACP, title_from};
    images::store_blobs(tx, message)?;
    if message.is_from_user() {
        let title = title_from(message.content.as_deref().unwrap_or_default());
        if !title.is_empty() {
            tx.execute(
                "UPDATE sessions SET title=?2 WHERE id=?1 AND title IN (?3,?4)",
                params![id, title, UNTITLED, UNTITLED_ACP],
            )?;
        }
    }
    tx.execute(
        "INSERT INTO messages(session_id,body) VALUES (?1,?2)",
        params![id, serde_json::to_string(message)?],
    )?;
    Ok(tx.last_insert_rowid())
}
fn touch(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        "UPDATE sessions SET updated_at=?2 WHERE id=?1",
        params![id, now()],
    )?;
    Ok(())
}

/// Encode a validated embedding vector into little-endian bytes inside `out`.
fn encode_vector_into(vector: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(std::mem::size_of_val(vector));
    for value in vector {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

/// Decode and validate a stored little-endian `f32` embedding vector blob into `out`.
fn decode_vector_into(bytes: &[u8], invalid_msg: &str, out: &mut Vec<f32>) -> Result<()> {
    anyhow::ensure!(
        bytes.len().is_multiple_of(4) && bytes.len() <= 32768,
        "{invalid_msg}"
    );
    out.clear();
    out.reserve(bytes.len() / 4);
    out.extend(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|part| f32::from_le_bytes(*part)),
    );
    builder_core::domain::memory::validate_vector(out)?;
    Ok(())
}

/// Decode and validate a stored little-endian `f32` embedding vector blob.
fn decode_vector(bytes: &[u8], invalid_msg: &str) -> Result<Vec<f32>> {
    let mut vector = Vec::new();
    decode_vector_into(bytes, invalid_msg, &mut vector)?;
    Ok(vector)
}
