//! Session branching/forking: clone active message history, checkpoints,
//! tool runs, turn context, overrides, and session state into a brand-new
//! session without mutating the parent.

use crate::{SQLITE_IN_BATCH_SIZE, Store, now, sql_placeholders};
use anyhow::{Context, Result, ensure};
use builder_core::domain::{protocol::Message, session::SessionForkRepository};
use rusqlite::{OptionalExtension, ToSql, params};
use std::collections::{HashMap, HashSet};

impl Store {
    /// Fork `id` (optionally up to message sequence `up_to_seq` inclusive) into
    /// a new session, preserving the parent untouched.
    pub fn fork_session(&mut self, id: &str, up_to_seq: Option<i64>) -> Result<String> {
        self.fork_session_with_title(id, up_to_seq, None)
    }

    /// Fork `id` with an optional custom title and optional sequence cutoff.
    pub fn fork_session_with_title(
        &mut self,
        id: &str,
        up_to_seq: Option<i64>,
        title: Option<&str>,
    ) -> Result<String> {
        let tx = self.journal_transaction()?;
        let (parent_title, profile, workspace, endpoint): (String, String, String, String) = tx
            .query_row(
                "SELECT title, profile, workspace, endpoint FROM sessions WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .with_context(|| format!("Unknown session '{id}'"))?;

        let is_subagent: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM subagent_sessions WHERE session_id=?1)",
            [id],
            |r| r.get(0),
        )?;
        ensure!(!is_subagent, "Cannot fork a subagent child session");

        let fork_title = match title.map(str::trim).filter(|t| !t.is_empty()) {
            Some(custom) => {
                ensure!(
                    custom.chars().count() <= 80 && !custom.chars().any(char::is_control),
                    "Fork title must contain 1–80 characters without control characters"
                );
                custom.to_owned()
            }
            None => format!("Fork of {parent_title}")
                .chars()
                .take(80)
                .collect::<String>(),
        };

        let child_id = uuid::Uuid::new_v4().to_string();
        let timestamp = now();
        tx.execute(
            "INSERT INTO sessions(id, title, profile, workspace, updated_at, endpoint)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                child_id, fork_title, profile, workspace, timestamp, endpoint
            ],
        )?;

        // Copy active messages up to `up_to_seq` (inclusive), recording old->new seq mapping.
        let mut msg_rows: Vec<(i64, String)> = Vec::new();
        {
            let mut stmt = match up_to_seq {
                Some(_) => tx.prepare(
                    "SELECT seq, body FROM messages
                     WHERE session_id=?1 AND active=1 AND seq<=?2
                     ORDER BY seq ASC",
                )?,
                None => tx.prepare(
                    "SELECT seq, body FROM messages
                     WHERE session_id=?1 AND active=1
                     ORDER BY seq ASC",
                )?,
            };
            let mut rows = match up_to_seq {
                Some(limit) => stmt.query(params![id, limit])?,
                None => stmt.query([id])?,
            };
            while let Some(row) = rows.next()? {
                msg_rows.push((row.get(0)?, row.get(1)?));
            }
        }
        ensure!(
            !msg_rows.is_empty(),
            "Session '{id}' has no active messages within the requested fork range"
        );

        let mut seq_map: HashMap<i64, i64> = HashMap::with_capacity(msg_rows.len());
        let mut referenced_call_ids: Vec<String> = Vec::new();
        let mut seen_call_ids: HashSet<String> = HashSet::new();
        {
            let mut insert_msg =
                tx.prepare("INSERT INTO messages(session_id, body, active) VALUES (?1, ?2, 1)")?;
            for (old_seq, body) in &msg_rows {
                insert_msg.execute(params![child_id, body])?;
                let new_seq = tx.last_insert_rowid();
                seq_map.insert(*old_seq, new_seq);

                if let Ok(parsed) = serde_json::from_str::<Message>(body) {
                    for call in &parsed.tool_calls {
                        if seen_call_ids.insert(call.id.clone()) {
                            referenced_call_ids.push(call.id.clone());
                        }
                    }
                    if let Some(call_id) = parsed.tool_call_id
                        && seen_call_ids.insert(call_id.clone())
                    {
                        referenced_call_ids.push(call_id);
                    }
                }
            }
        }

        // Preserve active compaction checkpoint when the fork includes its `through_seq`.
        let checkpoint: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT through_seq, context, created_at
                 FROM context_checkpoints
                 WHERE session_id=?1 AND active=1
                 ORDER BY id DESC LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((old_through, context, created_at)) = checkpoint
            && up_to_seq.is_none_or(|limit| limit >= old_through)
            && let Some(&new_through) = seq_map.get(&old_through)
        {
            tx.execute(
                "INSERT INTO context_checkpoints(session_id, through_seq, context, created_at, active)
                 VALUES (?1, ?2, ?3, ?4, 1)",
                params![child_id, new_through, context, created_at],
            )?;
        }

        // Copy turn_context rows whose user_seq was copied into the fork.
        let mut turn_contexts: Vec<(i64, String)> = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT user_seq, body FROM turn_context WHERE session_id=?1 ORDER BY user_seq ASC",
            )?;
            let mut rows = stmt.query([id])?;
            while let Some(row) = rows.next()? {
                let old_seq: i64 = row.get(0)?;
                if let Some(&new_seq) = seq_map.get(&old_seq) {
                    turn_contexts.push((new_seq, row.get(1)?));
                }
            }
        }
        if !turn_contexts.is_empty() {
            let mut insert_ctx = tx.prepare(
                "INSERT INTO turn_context(session_id, user_seq, body) VALUES (?1, ?2, ?3)",
            )?;
            for (new_seq, body) in turn_contexts {
                insert_ctx.execute(params![child_id, new_seq, body])?;
            }
        }

        // Copy the file checkpoints of every copied turn in a single scan:
        // the fork works in the same files, so its `/undo` puts them back as
        // the parent's would.
        struct CheckpointRow {
            new_turn_id: i64,
            path: String,
            existed: bool,
            backup_path: Option<String>,
            before_sha256: Option<String>,
            after_sha256: Option<String>,
            created_at: String,
        }
        let mut checkpoints: Vec<CheckpointRow> = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT turn_id, path, existed, backup_path,
                        before_sha256, after_sha256, created_at
                 FROM turn_file_checkpoints
                 WHERE session_id=?1
                 ORDER BY turn_id ASC, path ASC",
            )?;
            let mut rows = stmt.query([id])?;
            while let Some(row) = rows.next()? {
                let old_turn_id: i64 = row.get(0)?;
                if let Some(&new_turn_id) = seq_map.get(&old_turn_id) {
                    checkpoints.push(CheckpointRow {
                        new_turn_id,
                        path: row.get(1)?,
                        existed: row.get(2)?,
                        backup_path: row.get(3)?,
                        before_sha256: row.get(4)?,
                        after_sha256: row.get(5)?,
                        created_at: row.get(6)?,
                    });
                }
            }
        }
        if !checkpoints.is_empty() {
            let mut copy = tx.prepare(
                "INSERT INTO turn_file_checkpoints(
                     session_id, turn_id, path, existed, backup_path,
                     before_sha256, after_sha256, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for row in checkpoints {
                copy.execute(params![
                    child_id,
                    row.new_turn_id,
                    row.path,
                    row.existed,
                    row.backup_path,
                    row.before_sha256,
                    row.after_sha256,
                    row.created_at
                ])?;
            }
        }

        // Copy durable tool_runs referenced by copied messages so tool outcome
        // guards and inspection match the parent's history.
        if !referenced_call_ids.is_empty() {
            let mut insert_run = tx.prepare(
                "INSERT INTO tool_runs(session_id, call_id, state, result, outcome, side_effect_free)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for chunk in referenced_call_ids.chunks(SQLITE_IN_BATCH_SIZE) {
                let placeholders = sql_placeholders(2, chunk.len());
                let sql = format!(
                    "SELECT call_id, state, result, outcome, side_effect_free
                     FROM tool_runs
                     WHERE session_id=?1 AND call_id IN ({placeholders})"
                );
                let mut stmt = tx.prepare(&sql)?;
                let mut bind: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() + 1);
                bind.push(&id);
                for call_id in chunk {
                    bind.push(call_id);
                }
                let mut rows = stmt.query(bind.as_slice())?;
                while let Some(row) = rows.next()? {
                    let call_id: String = row.get(0)?;
                    let state: String = row.get(1)?;
                    let result: Option<String> = row.get(2)?;
                    let outcome: Option<String> = row.get(3)?;
                    let sef: bool = row.get(4)?;
                    insert_run.execute(params![child_id, call_id, state, result, outcome, sef])?;
                }
            }
        }

        // Copy saved session overrides.
        if let Some(overrides) = tx
            .query_row(
                "SELECT overrides FROM session_overrides WHERE session_id=?1",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            tx.execute(
                "INSERT INTO session_overrides(session_id, overrides, updated_at)
                 VALUES (?1, ?2, ?3)",
                params![child_id, overrides, timestamp],
            )?;
        }

        // Copy session_state (routing, approval, observed files).
        if let Some((routing, approval, observed)) = tx
            .query_row(
                "SELECT routing, approval, observed FROM session_state WHERE session_id=?1",
                [id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?
        {
            tx.execute(
                "INSERT INTO session_state(session_id, routing, approval, observed, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![child_id, routing, approval, observed, timestamp],
            )?;
        }

        tx.commit()?;
        Ok(child_id)
    }
}

impl SessionForkRepository for Store {
    fn fork_session_with_title(
        &mut self,
        id: &str,
        up_to_seq: Option<i64>,
        title: Option<&str>,
    ) -> Result<String> {
        Store::fork_session_with_title(self, id, up_to_seq, title)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{Profile, ProfileOverrides, SessionProfileRepository};
    use builder_core::domain::{
        protocol::Role,
        routing::{RoutingRecord, RoutingRepository},
        session::{
            ApprovalMode, JournalRepository, SessionApproval, SessionRepository,
            SessionStateRepository, TurnRepository,
        },
    };
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn fork_session_clones_history_and_state_without_mutating_parent() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let parent = store
            .create("Original chat", "local", dir.path(), "You are Buildog.")
            .unwrap();
        store
            .append(&parent, &Message::text(Role::User, "first prompt"))
            .unwrap();
        store
            .append(&parent, &Message::text(Role::Assistant, "first answer"))
            .unwrap();
        store
            .append(&parent, &Message::text(Role::User, "second prompt"))
            .unwrap();
        store
            .append(&parent, &Message::text(Role::Assistant, "second answer"))
            .unwrap();

        let mut overrides = ProfileOverrides::default();
        overrides.set_model("custom-model").unwrap();
        store
            .save_session_profile(&parent, "local", "http://127.0.0.1:8080/v1", &overrides)
            .unwrap();
        store
            .save_approval(
                &parent,
                &SessionApproval {
                    mode: ApprovalMode::Trust,
                    locked: false,
                },
            )
            .unwrap();
        store
            .save_observed(
                &parent,
                &BTreeMap::from([(PathBuf::from("a.rs"), "h1".into())]),
            )
            .unwrap();
        store
            .save_routing(
                &parent,
                &RoutingRecord {
                    home: Some("local".into()),
                    phase: builder_core::domain::routing::MacroPhase::Plan,
                    plan_mode: true,
                    escalated: false,
                    reviewing: false,
                    review_profile: None,
                    role_pending: false,
                    stall_handoff: 0,
                    workflow: None,
                    ..RoutingRecord::default()
                },
            )
            .unwrap();

        // One checkpoint for each of the two turns.
        let turns = store.active_user_turn_seqs(&parent).unwrap();
        for (seq, path) in turns.iter().zip(["first.rs", "second.rs"]) {
            store
                .conn
                .execute(
                    "INSERT INTO turn_file_checkpoints(session_id, turn_id, path, existed, created_at)
                     VALUES (?1, ?2, ?3, 0, 'now')",
                    params![parent, seq, path],
                )
                .unwrap();
        }
        let checkpoints = |store: &Store, session: &str| -> Vec<(i64, String)> {
            let mut stmt = store
                .conn
                .prepare(
                    "SELECT turn_id, path FROM turn_file_checkpoints
                     WHERE session_id=?1 ORDER BY turn_id",
                )
                .unwrap();
            stmt.query_map([session], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };

        // Full fork
        let child = store
            .fork_session_with_title(&parent, None, Some("Experiment branch"))
            .unwrap();
        assert_ne!(child, parent);
        let child_meta = store.session(&child).unwrap();
        assert_eq!(child_meta.title, "Experiment branch");
        assert_eq!(store.messages(&child).unwrap().len(), 5);
        assert_eq!(
            store.approval(&child).unwrap().map(|a| a.mode),
            Some(ApprovalMode::Trust)
        );
        assert_eq!(
            store
                .observed(&child)
                .unwrap()
                .get(&PathBuf::from("a.rs"))
                .map(String::as_str),
            Some("h1")
        );
        assert!(store.routing(&child).unwrap().unwrap().plan_mode);
        // The files each turn changed, under the fork's own turns.
        let own = store.active_user_turn_seqs(&child).unwrap();
        assert_eq!(
            checkpoints(&store, &child),
            [(own[0], "first.rs".into()), (own[1], "second.rs".into())]
        );
        let (child_ov, _) = store
            .session_overrides(&child, &Profile::default())
            .unwrap();
        assert_eq!(child_ov, overrides);

        // Mutating child never mutates parent.
        store
            .append(&child, &Message::text(Role::User, "diverged prompt"))
            .unwrap();
        assert_eq!(store.messages(&child).unwrap().len(), 6);
        assert_eq!(store.messages(&parent).unwrap().len(), 5);

        // Partial fork up to the first user message's sequence + 1 (first answer).
        let user_seqs = store.active_user_turn_seqs(&parent).unwrap();
        assert_eq!(user_seqs.len(), 2);
        let partial = store.fork_session(&parent, Some(user_seqs[0])).unwrap();
        let partial_msgs = store.messages(&partial).unwrap();
        assert_eq!(partial_msgs.len(), 2); // system + first prompt
        assert_eq!(partial_msgs[1].content.as_deref(), Some("first prompt"));
        let kept = checkpoints(&store, &partial);
        assert_eq!(kept.len(), 1, "only the copied turn's files: {kept:?}");
        assert_eq!(kept[0].1, "first.rs");
        assert!(
            store
                .session(&partial)
                .unwrap()
                .title
                .starts_with("Fork of ")
        );
    }
}
