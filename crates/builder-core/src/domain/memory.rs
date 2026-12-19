//! Versioned derived memory and vector math. Original records remain authoritative.
//! [`MemoryRepository`] is the port the application keeps memories through.
use crate::domain::protocol::{Message, ToolCall};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Incremental SHA-256 hasher producing the same lowercase hex [`digest`].
#[derive(Default)]
pub struct DigestHasher(Sha256);

impl DigestHasher {
    pub fn new() -> Self {
        Self(Sha256::new())
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(self) -> String {
        format!("{:x}", self.0.finalize())
    }
}

/// [`digest`] of everything `reader` yields, read in pieces so a large file
/// never has to be held in memory to be hashed.
pub fn digest_reader(mut reader: impl std::io::Read) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut reader, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// Copy everything `reader` yields into `writer` while computing its SHA-256
/// [`digest`] in the same streaming pass.
pub fn copy_and_digest(
    reader: &mut impl std::io::Read,
    writer: &mut impl std::io::Write,
) -> std::io::Result<String> {
    struct Tee<'a, W> {
        writer: &'a mut W,
        hasher: Sha256,
    }
    impl<W: std::io::Write> std::io::Write for Tee<'_, W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = self.writer.write(buf)?;
            self.hasher.update(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.writer.flush()
        }
    }
    let mut tee = Tee {
        writer,
        hasher: Sha256::new(),
    };
    std::io::copy(reader, &mut tee)?;
    std::io::Write::flush(&mut tee)?;
    Ok(format!("{:x}", tee.hasher.finalize()))
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    /// A successful `read_file` backed by workspace content SHA-256.
    #[default]
    FileRead,
    /// An explicit user correction or persistent preference in an active user message.
    UserCorrection,
    /// A shell/build/test failure paired with a subsequent passing command.
    ShellResolution,
}

impl EvidenceKind {
    pub fn is_default(&self) -> bool {
        *self == Self::FileRead
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Evidence {
    pub session: String,
    pub seq: i64,
    pub call_id: String,
    pub path: String,
    pub hash: String,
    #[serde(default, skip_serializing_if = "EvidenceKind::is_default")]
    pub kind: EvidenceKind,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Finding,
    Preference,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// A write that named a revision the memory no longer has: another writer got
/// there first. A [`MemoryRepository`] returns it inside its error, so a caller
/// can tell a lost race, which the user can retry, from a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevisionConflict {
    /// An update named a revision other than the current one.
    Update,
    /// A forget named a revision other than the current one, or a memory that
    /// is not there.
    Forget,
}

impl std::fmt::Display for RevisionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Update => {
                "Memory revision conflict; retrieve the current revision before updating"
            }
            Self::Forget => "Memory revision conflict or missing memory",
        })
    }
}

impl std::error::Error for RevisionConflict {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    pub key: String,
    pub revision: i64,
    pub kind: MemoryKind,
    pub text: String,
    pub evidence: Vec<Evidence>,
    pub origin_session: String,
    pub origin_seq: i64,
    pub created_at: String,
    /// User-pinned notes are preserved verbatim by deterministic consolidation and staleness decay.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
    /// Optional confidence score in `[0.0, 1.0]`. Defaults by evidence kind when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    /// Optional RFC3339 timestamp of the last freshness verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<String>,
}

impl Memory {
    /// Whether this note is protected from automatic staleness/capacity pruning.
    pub fn is_protected(&self) -> bool {
        self.pinned
            || self.kind == MemoryKind::Preference
            || self
                .evidence
                .iter()
                .any(|e| e.kind == EvidenceKind::UserCorrection)
    }

    /// Base confidence before staleness decay.
    pub fn base_confidence(&self) -> f32 {
        if let Some(confidence) = self.confidence {
            return confidence.clamp(0.0, 1.0);
        }
        if self.is_protected() {
            1.0
        } else if self
            .evidence
            .iter()
            .any(|e| e.kind == EvidenceKind::ShellResolution)
        {
            0.85
        } else if !self.evidence.is_empty() {
            0.75
        } else {
            0.4
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskState {
    pub next_action: String,
    pub questions: Vec<String>,
    pub source_seq: i64,
}

pub fn validate_vector(vector: &[f32]) -> Result<()> {
    ensure!(
        !vector.is_empty() && vector.len() <= 8192 && vector.iter().all(|f| f.is_finite()),
        "Invalid embedding dimensions or values"
    );
    ensure!(
        vector.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>() > 0.0,
        "Embedding has zero norm"
    );
    Ok(())
}
pub fn cosine(a: &[f32], b: &[f32]) -> Result<f64> {
    validate_vector(a)?;
    validate_vector(b)?;
    ensure!(a.len() == b.len(), "Embedding dimension mismatch");
    let dot = a
        .iter()
        .zip(b)
        .map(|(x, y)| f64::from(*x) * f64::from(*y))
        .sum::<f64>();
    let norm = |v: &[f32]| v.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>().sqrt();
    Ok(dot / (norm(a) * norm(b)))
}

/// Versioned memories, their keyword index and embeddings, the task state
/// of each session, and the journal queries memory extraction reads its
/// evidence from. Those journal queries return at most 64 rows, however many
/// a caller asks for, so an extraction prompt stays small.
pub trait MemoryRepository {
    /// Select source reads independently of intervening shell results and prose.
    /// Both halves of the tool exchange must still be active and durable.
    fn memory_source_reads(
        &self,
        session: &str,
        after: i64,
        call_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, Message, ToolCall)>>;
    /// Select active finished shell executions in chronological order so episodic
    /// memory can learn from failure → passing fix sequences.
    fn memory_shell_runs(
        &self,
        session: &str,
        after: i64,
        call_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, Message, ToolCall)>>;
    /// Select active user messages after `after` in chronological order for
    /// capturing explicit user corrections and persistent preferences.
    fn memory_user_messages(
        &self,
        session: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<(i64, Message)>>;
    /// The session's latest active user message with its sequence number.
    fn memory_latest_user(&self, session: &str) -> Result<Option<(i64, Message)>>;
    /// The newest `limit` active messages after `after`, oldest first.
    fn memory_events(&self, session: &str, after: i64, limit: usize)
    -> Result<Vec<(i64, Message)>>;
    /// Whether the message `seq` of `session` exists and is still active.
    fn memory_event_active(&self, session: &str, seq: i64) -> Result<bool>;
    /// The sequence number of the session's newest active message, 0 when empty.
    fn memory_latest_seq(&self, session: &str) -> Result<i64>;
    /// The memory under `key` in `scope` at `revision`, or at its current
    /// revision when `revision` is `None`. Forgotten memories are absent.
    fn memory_get(&self, scope: &str, key: &str, revision: Option<i64>) -> Result<Option<Memory>>;
    /// The current revision of every memory in `scope`, newest first.
    fn memory_list(&self, scope: &str) -> Result<Vec<Memory>>;
    /// Save `memory` as the next revision after `expected` (0 for a new key)
    /// and return it as saved. The memory's origin and evidence must still be
    /// active. A forgotten key or a full scope is refused, and a stale
    /// `expected` fails with [`RevisionConflict::Update`].
    fn memory_put(&mut self, scope: &str, expected: i64, memory: Memory) -> Result<Memory>;
    /// Forget the memory under `key` if its current revision is `expected`,
    /// else fail with [`RevisionConflict::Forget`]. A forgotten key is never
    /// reused.
    fn memory_forget(&mut self, scope: &str, key: &str, expected: i64) -> Result<()>;
    /// Keys in `scope` whose text matches any word of `query`, best first.
    fn memory_keywords(&self, scope: &str, query: &str) -> Result<Vec<String>>;
    /// The embedding of a memory revision made by the embedder `fingerprint`.
    fn memory_vector(
        &self,
        scope: &str,
        key: &str,
        revision: i64,
        fingerprint: &str,
    ) -> Result<Option<Vec<f32>>>;
    /// Save the embedding of a memory revision made by the embedder
    /// `fingerprint`. Refused when that revision is no longer current.
    fn memory_set_vector(
        &mut self,
        scope: &str,
        key: &str,
        revision: i64,
        fingerprint: &str,
        vector: &[f32],
    ) -> Result<()>;
    /// Replace the session's task state. Its source message must still be active.
    fn memory_save_task(&mut self, session: &str, state: &TaskState) -> Result<()>;
    /// The session's task state, unless its source message was rewound.
    fn memory_task(&self, session: &str) -> Result<Option<TaskState>>;
    /// The sequence number through which extraction last completed, 0 when never.
    fn memory_extraction_cursor(&self, session: &str) -> Result<i64>;
    /// Record that extraction completed through the message `seq`.
    fn memory_extraction_done(&mut self, session: &str, seq: i64) -> Result<()>;
}
