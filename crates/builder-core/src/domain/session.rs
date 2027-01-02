//! A session and its journal: the session record and the pages that list it,
//! the messages of the conversation, cancellation and rewind, the file
//! checkpoints that back `/undo`, and the child sessions of subagents. The
//! application reaches them through one port per concern:
//! [`SessionRepository`] for the records, [`ChatListRepository`] for the
//! remote chat list, [`JournalRepository`] for the messages,
//! [`TurnRepository`] for cutting turns short or taking them back,
//! [`FileCheckpointRepository`] for `/undo`, and [`SessionStateRepository`]
//! for what the session decided that outlives its process. Tool runs and model
//! attempts have their own port,
//! [`ExecutionRepository`](super::execution::ExecutionRepository).
use crate::domain::{protocol::Message, todo::List};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

/// What a session created before its first message is called until that message
/// names it: one started in the terminal, and one started by an ACP client.
pub const UNTITLED: &str = "Interactive session";
pub const UNTITLED_ACP: &str = "ACP session";

/// The title `text` gives a session: on one line, without control characters or
/// terminal color codes, at most 80 characters. Empty when `text` has nothing
/// to show.
pub fn title_from(text: &str) -> String {
    let text = without_color_codes(text);
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    let line: String = words.join(" ").chars().take(80).collect();
    line.trim_end().to_owned()
}

/// `text` without terminal control sequences such as `ESC [31m`, whose letters
/// would stay behind if only the escape character went.
fn without_color_codes(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\x1b[") {
        kept.push_str(&rest[..at]);
        let sequence = &rest[at + 2..];
        let end = sequence
            .find(|c: char| !matches!(c, ' '..='?'))
            .unwrap_or(sequence.len());
        let last = sequence[end..].chars().next();
        // The sequence ends with its first letter or sign.
        rest = match last {
            Some(c @ '@'..='~') => &sequence[end + c.len_utf8()..],
            _ => &sequence[end..],
        };
    }
    kept.push_str(rest);
    kept
}

/// How a session treats actions that need approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    Ask,
    ReadOnly,
    Trust,
}

impl ApprovalMode {
    /// Every mode by the name each frontend reads and prints.
    pub const ALL: [Self; 3] = [Self::Ask, Self::ReadOnly, Self::Trust];

    /// The mode's name: `ask`, `read-only` or `trust`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::ReadOnly => "read-only",
            Self::Trust => "trust",
        }
    }
}

impl std::fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A name [`ApprovalMode`] does not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownApprovalMode(pub String);

impl std::fmt::Display for UnknownApprovalMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Unknown approval mode {:?}; use ask, read-only or trust",
            self.0
        )
    }
}

impl std::error::Error for UnknownApprovalMode {}

impl std::str::FromStr for ApprovalMode {
    type Err = UnknownApprovalMode;

    /// A mode's [name](Self::name) in any case, or `auto` for `trust`, as
    /// `--auto` is.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("auto") {
            return Ok(Self::Trust);
        }
        Self::ALL
            .into_iter()
            .find(|mode| mode.name().eq_ignore_ascii_case(text))
            .ok_or_else(|| UnknownApprovalMode(text.to_owned()))
    }
}

/// The approval mode a session runs in, kept so that a resumed session is
/// not looser than the one that was left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionApproval {
    pub mode: ApprovalMode,
    /// Started `--approval read-only`: `/approval` may not lift it.
    pub locked: bool,
}

/// A saved conversation: its title, the profile it runs on, its workspace and
/// when it last changed.
#[derive(Debug, Serialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub profile: String,
    pub workspace: PathBuf,
    pub updated_at: String,
}

/// A session as the remote chat list shows it.
#[derive(Serialize)]
pub struct ChatSession {
    #[serde(flatten)]
    pub session: Session,
    pub archived: bool,
}

/// One original message of a history page.
#[derive(Serialize)]
pub struct HistoryEntry {
    pub seq: i64,
    pub active: bool,
    pub message: Message,
    /// For each picture of `message` whose bytes are no longer stored (they
    /// expired), by its position in `message.images`, the text that stands
    /// for it: the same marker the model is sent. Pictures with the same
    /// bytes under different names each keep their own. Absent when every
    /// picture is stored.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub image_markers: BTreeMap<usize, String>,
}

/// One page of original messages; `next_before` asks for the older page.
#[derive(Serialize)]
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub next_before: Option<i64>,
}

/// Result of rewinding one or more user turns in the durable journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindOutcome {
    /// Original user prompt from the oldest rewound turn.
    pub prompt: String,
    /// Number of interrupted tools closed as uncertain.
    pub uncertain: usize,
    /// Sequence ID of the oldest rewound user turn.
    pub cutoff_seq: i64,
    /// Number of user turns archived.
    pub turns_rewound: usize,
}

/// What the context held up to a user turn, in estimated tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTokenBreakdown {
    pub system_tools: u64,
    pub file_reads: u64,
    pub reasoning: u64,
    pub output: u64,
    pub total: u64,
}

/// Read-only projection of a single user turn in a session's active journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTimelineEntry {
    pub turn_index: usize,
    pub user_seq: i64,
    pub end_seq: i64,
    pub label: String,
    pub tool_count: usize,
    pub checkpoint_files: Vec<String>,
    pub snapshot_label: String,
    pub tokens: TurnTokenBreakdown,
}

/// Stored pre-turn file state for a single `(session_id, turn_id, path)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnFileCheckpoint {
    pub session_id: String,
    pub turn_id: i64,
    pub path: String,
    pub existed: bool,
    pub backup_path: Option<String>,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
    pub created_at: String,
}

/// Borrowed input for recording a turn-linked file checkpoint.
#[derive(Debug, Clone, Copy)]
pub struct TurnFileCheckpointInput<'a> {
    pub session_id: &'a str,
    pub turn_id: i64,
    pub path: &'a str,
    pub existed: bool,
    pub backup_path: Option<&'a str>,
    pub before_sha256: Option<&'a str>,
    pub after_sha256: Option<&'a str>,
}

/// Keeps a session to one process at a time.
pub trait SessionLocks {
    /// Holds the session until it is dropped.
    type Guard;

    /// Hold the session `id` for this process, or fail when another process
    /// holds it.
    fn lock(&self, id: &str) -> Result<Self::Guard>;
}

/// Another handle on the same data, for work that runs beside the one that
/// holds this handle. Port writes take `&mut self`, so a subagent's child
/// session, which writes while its parent's run holds the parent's handle,
/// needs a handle of its own. So does work that blocks for long, which takes
/// its handle to another thread.
pub trait Reopen: Sized + Send + 'static {
    /// A new handle on the same data, independent of this one.
    fn reopen(&self) -> Result<Self>;
}

/// Session records: starting, finding and listing sessions, a subagent's
/// child sessions among them.
pub trait SessionRepository {
    /// Start a session in `workspace` with `system` as its first message and
    /// return its ID.
    fn create(
        &mut self,
        title: &str,
        profile: &str,
        workspace: &Path,
        system: &str,
    ) -> Result<String>;
    /// The one session whose ID starts with `prefix`, subagent sessions
    /// included.
    fn resolve(&self, prefix: &str) -> Result<Session>;
    /// User conversations, newest first. Subagent child sessions are
    /// excluded; `resolve` still finds them by ID for export and inspection.
    fn sessions(&self) -> Result<Vec<Session>>;
    /// The session with the complete ID `id`.
    fn session(&self, id: &str) -> Result<Session>;
    /// The endpoint a session's profile pointed at when it was last saved
    /// (`Profile::endpoint_key`), or empty when it was saved before that was kept.
    fn session_endpoint(&self, id: &str) -> Result<String>;
    /// Create the child session for one parent tool call. A child inherits
    /// the parent's profile and workspace and cannot delegate further.
    fn create_subagent(
        &mut self,
        parent: &str,
        call_id: &str,
        title: &str,
        system: &str,
    ) -> Result<String>;
    /// Whether `session` is a subagent's child session.
    fn is_subagent(&self, session: &str) -> Result<bool>;
}

/// The remote chat list: the chats a workspace has, their titles, and which
/// are archived.
pub trait ChatListRepository {
    /// Whether the chat `id` was archived from the remote chat list.
    fn chat_archived(&self, id: &str) -> Result<bool>;
    /// Up to 50 chats in `workspace` from `offset`, newest first: the archived
    /// ones when `archived`, the others when not, whose title or ID contains
    /// `search` ignoring case. Subagent sessions are never listed.
    fn chat_sessions_page(
        &self,
        workspace: &Path,
        offset: u32,
        archived: bool,
        search: &str,
    ) -> Result<Vec<ChatSession>>;
    /// Chats whose workspace is `root` or any directory below it.
    fn chat_sessions_within(
        &self,
        root: &Path,
        offset: u32,
        archived: bool,
        search: &str,
    ) -> Result<Vec<ChatSession>>;
    /// Give the chat `id` a new title of 1–80 characters.
    fn rename_chat(&mut self, id: &str, title: &str) -> Result<()>;
    /// Move the chat `id` into or out of the archived list.
    fn archive_chat(&mut self, id: &str, archived: bool) -> Result<()>;
}

/// A session's journal: the messages it keeps, the context the model is sent,
/// compaction checkpoints, and what was saved with a turn. Original rows are
/// never deleted: compaction, rewind and clearing archive them, and every
/// write that belongs to a turn commits with it or not at all.
pub trait JournalRepository {
    /// Return up to 25 original rows, newest page first, with explicit pagination.
    /// Compaction never hides originals; `include_archived` also includes rewound rows.
    fn history_page(&self, id: &str, before: i64, include_archived: bool) -> Result<HistoryPage>;
    /// The sequence number of the chat's newest active message, 0 when empty.
    fn chat_tip(&self, id: &str) -> Result<i64>;
    /// Whether the chat's newest active message still awaits an answer.
    fn chat_pending(&self, id: &str) -> Result<bool>;
    /// The context the model is sent: the active checkpoint followed by the
    /// active messages after it, or every active message when there is none.
    fn messages(&self, id: &str) -> Result<Vec<Message>>;
    /// Every active original message, in order, whatever compaction installed.
    fn history_messages(&self, id: &str) -> Result<Vec<Message>>;
    /// Messages rewound or covered by a checkpoint, in order.
    fn archived_messages(&self, id: &str) -> Result<Vec<Message>>;
    /// Read the runtime checkpoint projection separately from original rows.
    /// It includes a verbatim tail; callers must distinguish owned metadata slots.
    fn checkpoint_messages(&self, id: &str) -> Result<Option<Vec<Message>>>;
    /// Activate a complete checkpoint atomically; original rows and previous
    /// checkpoints remain durable. Never install a summary of stale context.
    fn checkpoint(&mut self, id: &str, expected: &[Message], context: &[Message]) -> Result<()>;
    /// Add `message` to the journal, with the bytes of any pictures it carries.
    fn append(&mut self, id: &str, message: &Message) -> Result<()>;
    /// Stable transcript IDs for source-backed user memory. Rewound rows are excluded.
    fn user_sources(&self, id: &str) -> Result<Vec<(i64, Message)>>;
    /// The sequence number of the latest active user message, 0 when none.
    fn latest_user_seq(&self, session: &str) -> Result<i64>;
    /// Map `tool_call_id -> message seq` for active tool results so deterministic
    /// micro-compaction can emit exact `history_read(seq=..., offset=0)` pointers.
    fn tool_result_seqs(&self, id: &str) -> Result<HashMap<String, i64>>;
    /// The context saved with the session's latest active user message, if
    /// any. Sequence numbers are never reused, so context saved with a turn
    /// that was rewound belongs to no active message and is never returned.
    /// A remote client's attached files travel this way: the model is sent
    /// them with the turn, but the saved message is the prompt alone.
    fn turn_context(&self, session: &str) -> Result<Option<String>>;
    /// The agent's to-do list as the active journal last wrote it.
    fn todos(&self, session: &str) -> Result<Option<List>>;
    /// The active user turns, each with the files it changed and what the
    /// context held.
    fn turn_timeline(&self, id: &str) -> Result<Vec<TurnTimelineEntry>> {
        let _ = id;
        Ok(Vec::new())
    }
}

/// Turns cut short or taken back: interrupting, rewinding and clearing,
/// which archive rows rather than delete them, and the draft a rewind leaves.
pub trait TurnRepository {
    /// Close pending calls without executing them, and optionally commit a new
    /// instruction in the same transaction. Claimed calls remain uncertain.
    fn interrupt_turn(&mut self, id: &str, next: Option<&str>) -> Result<usize>;
    /// [`Self::interrupt_turn`] for a new instruction that comes with request
    /// context (see [`JournalRepository::turn_context`]), committed with it or not at all.
    /// `context` is meaningful only with `next`.
    fn interrupt_turn_with_context(
        &mut self,
        id: &str,
        next: Option<&str>,
        context: Option<&str>,
    ) -> Result<usize>;
    /// [`Self::interrupt_turn_with_context`] with the new instruction as a
    /// whole user message, so it can carry images.
    fn interrupt_with(
        &mut self,
        id: &str,
        next: Option<Message>,
        context: Option<&str>,
    ) -> Result<usize>;
    /// Archive the last `turns` user turns atomically in the journal and clear
    /// their `turn_file_checkpoints`.
    ///
    /// - `files_restored`: when `true`, the system note informs the model that
    ///   tracked workspace files were restored to their pre-turn state; when
    ///   `false`, it notes that workspace changes remain on disk.
    /// - `save_draft`: when `true`, saves the oldest rewound user prompt into
    ///   `composer_drafts` for editing.
    fn rewind_turns(
        &mut self,
        id: &str,
        turns: usize,
        files_restored: bool,
        save_draft: bool,
    ) -> Result<RewindOutcome>;
    /// Close a pending turn without archiving anything, so an interrupted tool
    /// keeps its durable claim and typed outcome. A no-op when the turn is
    /// already complete.
    fn close_pending_turn(&mut self, id: &str) -> Result<usize>;
    /// Archive the whole conversation, keeping only the system message active.
    /// The session, transcript, and workspace are all preserved; every
    /// archived message stays available through `/history archived`. The
    /// conversation's saved routing and seen files go with it; its approval
    /// mode is the session's and stays.
    fn clear(&mut self, id: &str) -> Result<usize>;
    /// The prompt a rewind left for the user to edit, if any.
    fn composer_draft(&self, id: &str) -> Result<Option<String>>;
    /// Sequence ID of the oldest of the last `turns` active user turns: the
    /// `min_turn_id` that `rewind_turns` would archive from.
    fn rewind_cutoff_seq(&self, session_id: &str, turns: usize) -> Result<i64>;
    /// Return active user message `seq` IDs for `session_id` in ascending order.
    fn active_user_turn_seqs(&self, session_id: &str) -> Result<Vec<i64>>;
}

/// The files each turn changed, recorded so that `/undo` and rewinding can
/// put them back.
pub trait FileCheckpointRepository {
    /// Record a file mutation against `(session_id, turn_id, path)`.
    ///
    /// Preserves the *earliest* pre-turn state (`existed`, `backup_path`,
    /// `before_sha256`, `created_at`) if a row already exists for that tuple,
    /// updating only `after_sha256` to the newest post-mutation hash, so
    /// several edits in one turn restore to the exact pre-turn content and an
    /// edit made outside Builder can be detected on undo.
    ///
    /// Returns `Ok(true)` if a new earliest checkpoint was inserted, or
    /// `Ok(false)` if an earlier checkpoint already existed for that turn/file.
    fn record_turn_file_checkpoint(&mut self, input: &TurnFileCheckpointInput<'_>) -> Result<bool>;
    /// Return all turn-linked file checkpoints for `session_id` at or after
    /// `min_turn_id`, ordered chronologically (`turn_id ASC, path ASC`).
    fn turn_file_checkpoints_from(
        &self,
        session_id: &str,
        min_turn_id: i64,
    ) -> Result<Vec<TurnFileCheckpoint>>;
    /// Return all turn-linked file checkpoints currently recorded for `session_id`.
    fn turn_file_checkpoints_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<TurnFileCheckpoint>>;
    /// The backups of `session_id`'s newest turn that changed files. Pruning
    /// keeps them, so that turn can always be undone or rewound; every other
    /// backup ages out under the retention caps, oldest first, and undoing a
    /// turn whose backup is gone says so instead of restoring.
    fn backups_to_keep(&self, session_id: &str) -> Result<HashSet<String>>;
}

/// What a session decided that outlives the process running it, besides its
/// routing ([`RoutingRepository`](super::routing::RoutingRepository)).
pub trait SessionStateRepository {
    /// Save the approval mode the session runs in.
    fn save_approval(&mut self, session: &str, approval: &SessionApproval) -> Result<()>;
    /// The approval mode last saved, or `None` for a session that saved none.
    fn approval(&self, session: &str) -> Result<Option<SessionApproval>>;
    /// Save the file contents the session's model has seen: each file's path
    /// and the hash of the contents it read or wrote. The edit guard lets a
    /// file be overwritten only by a model that saw what it now holds.
    fn save_observed(&mut self, session: &str, observed: &BTreeMap<PathBuf, String>) -> Result<()>;
    /// The file contents last saved as seen, or none.
    fn observed(&self, session: &str) -> Result<BTreeMap<PathBuf, String>>;
    /// Save the session's pinned outbound observation masks (`tool_call_id ->
    /// masked replacement`). Passing an empty map clears persisted masks so
    /// subsequent turns, remote workers, and manual compaction stay in sync.
    fn save_mask_watermark(
        &mut self,
        session: &str,
        pinned: &BTreeMap<String, String>,
    ) -> Result<()>;
    /// The pinned outbound observation masks last saved for `session`, or empty.
    fn mask_watermark(&self, session: &str) -> Result<BTreeMap<String, String>>;
}

/// Branching a session into an independent copy without mutating the parent.
pub trait SessionForkRepository {
    /// Clone `id`'s active conversation (optionally up to `up_to_seq`
    /// inclusive) together with its overrides, tool runs, turn context, and
    /// session state into a new session, returning the forked session's ID.
    fn fork_session_with_title(
        &mut self,
        id: &str,
        up_to_seq: Option<i64>,
        title: Option<&str>,
    ) -> Result<String>;
}
