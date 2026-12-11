//! Research requests and source evidence, independent of persistence.
//! [`ResearchRepository`] is the port the application reads them through.
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Selector {
    File,
    JsonPointer {
        pointer: String,
    },
    /// Exact unique source text; changes elsewhere need not invalidate this anchor.
    Anchor {
        text: String,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub path: String,
    pub selector: Selector,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Observation {
    pub artifact: Artifact,
    pub hash: String,
    pub file_hash: String,
    pub excerpt: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Locate,
    Diagnose,
    Implement,
    Verify,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Completion {
    Verified,
    Unverified,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolFeature {
    Definition,
    References,
    Diagnostics,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    pub path: String,
    pub source_hash: String,
    pub old: String,
    pub new: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Plan {
        criteria: Vec<String>,
    },
    Review {
        verification_ids: Vec<String>,
    },
    Finish {
        outcome: Completion,
        explanation: String,
    },
    Semantic {
        server: String,
        args: Vec<String>,
        path: String,
        line: usize,
        character: usize,
        feature: SymbolFeature,
    },
    Observe {
        artifacts: Vec<Artifact>,
    },
    Symbols {
        query: String,
        glob: Option<String>,
    },
    Hypothesis {
        claim: String,
        falsification: String,
        evidence_ids: Vec<String>,
    },
    Verify {
        hypothesis_id: Option<String>,
        criterion: String,
        command: String,
        dependencies: Vec<Artifact>,
        timeout_secs: Option<u64>,
    },
    CandidateTest {
        hypothesis_id: String,
        criterion: String,
        patches: Vec<Patch>,
        command: String,
        timeout_secs: Option<u64>,
    },
    CandidateApply {
        candidate_id: String,
    },
    Learn {
        key: String,
        phase: Phase,
        procedure: String,
        applicability: String,
        verification_ids: Vec<String>,
        supersedes: Option<String>,
    },
    Retire {
        key: String,
        reason: String,
    },
    Recall {
        query: String,
        phase: Phase,
    },
    HistorySearch {
        query: String,
        before_seq: Option<i64>,
        include_archived: bool,
    },
    HistoryRead {
        seq: i64,
        offset: usize,
    },
    Analyze {
        question: String,
        artifacts: Vec<Artifact>,
    },
    Status,
}
#[derive(Debug, Clone, Serialize)]
pub struct Record {
    pub seq: i64,
    pub session: String,
    pub call_id: String,
    pub request: Request,
    pub result: serde_json::Value,
}

/// An open research workflow: its acceptance plan and the user message the
/// plan answers. The workflow's checks, review and finish are the records
/// after that message, whatever was said since.
#[derive(Debug, Clone)]
pub struct Workflow {
    pub plan: Record,
    /// The sequence number of the user message the plan answers.
    pub turn: i64,
}
impl Request {
    pub fn operation(&self) -> &'static str {
        match self {
            Self::Plan { .. } => "plan",
            Self::Review { .. } => "review",
            Self::Finish { .. } => "finish",
            Self::Semantic { .. } => "semantic",
            Self::Observe { .. } => "observe",
            Self::Symbols { .. } => "symbols",
            Self::Hypothesis { .. } => "hypothesis",
            Self::Verify { .. } => "verify",
            Self::CandidateTest { .. } => "candidate_test",
            Self::CandidateApply { .. } => "candidate_apply",
            Self::Learn { .. } => "learn",
            Self::Retire { .. } => "retire",
            Self::Recall { .. } => "recall",
            Self::HistorySearch { .. } => "history_search",
            Self::HistoryRead { .. } => "history_read",
            Self::Analyze { .. } => "analyze",
            Self::Status => "status",
        }
    }
}

/// Research records and evidence pages, read from committed tool exchanges
/// and the journal. Only genuine completed research calls qualify, never
/// JSON printed by a shell command.
pub trait ResearchRepository {
    /// The newest 256 research records of every session in `workspace`.
    fn research_records(&self, workspace: &str) -> Result<Vec<Record>>;
    /// The newest `limit` research records of every session in `workspace`,
    /// at most 256.
    fn research_records_limited(&self, workspace: &str, limit: usize) -> Result<Vec<Record>>;
    /// Up to 16 excerpts of messages that contain `query`, newest first,
    /// before the sequence number `before`; `archived` includes rewound ones.
    fn evidence_history(
        &self,
        session: &str,
        query: &str,
        before: Option<i64>,
        archived: bool,
    ) -> Result<Vec<serde_json::Value>>;
    /// An 8000-byte page of the original message `seq` from byte `offset`.
    fn evidence_page(&self, session: &str, seq: i64, offset: usize) -> Result<serde_json::Value>;
    /// A page of the original message `seq` from byte `offset`, of `bytes`
    /// clamped to 256–8000.
    fn evidence_page_limited(
        &self,
        session: &str,
        seq: i64,
        offset: usize,
        bytes: usize,
    ) -> Result<serde_json::Value>;
    /// How many candidate tests were claimed since the latest user message.
    fn research_candidate_attempts(&self, session: &str) -> Result<usize>;
    /// The first 1000 characters of the latest user message, empty when none.
    fn research_user_query(&self, session: &str) -> Result<String>;
    /// The session's open research workflow, read from the journal directly
    /// so it cannot leave the retrieval window. It stays open across later
    /// user messages, such as a "continue" after a resume, until a finish
    /// closes it and the user has moved on; a newer plan replaces it.
    fn research_workflow(&self, session: &str) -> Result<Option<Workflow>>;
}
