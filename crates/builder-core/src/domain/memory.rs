//! Versioned derived memory and vector math. Original records remain authoritative.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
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
