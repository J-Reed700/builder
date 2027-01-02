//! Session records, locks, profile overrides, and chat listing pages.
use crate::{SessionGuard, Store, lock_contended, now, private_lock_options, touch};
use anyhow::{Context, Result, bail, ensure};
use builder_config::{Profile, ProfileOverrides, SessionProfileRepository};
use builder_core::domain::{
    protocol::{Message, Role},
    session::{
        ChatListRepository, ChatSession, Reopen, Session, SessionLocks, SessionRepository,
        UNTITLED, title_from,
    },
    subagent::SubagentStatus,
};
use fs2::FileExt;
use rusqlite::{OptionalExtension, Transaction, params};
use std::path::{Path, PathBuf};

fn insert_session(
    tx: &Transaction<'_>,
    title: &str,
    profile: &str,
    workspace: &Path,
    system: &str,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    let title = match title_from(title) {
        title if title.is_empty() => UNTITLED.to_owned(),
        title => title,
    };
    tx.execute(
        "INSERT INTO sessions(id, title, profile, workspace, updated_at) VALUES (?1,?2,?3,?4,?5)",
        params![id, title, profile, workspace.to_string_lossy(), now()],
    )?;
    tx.execute(
        "INSERT INTO messages(session_id,body) VALUES (?1,?2)",
        params![
            id,
            serde_json::to_string(&Message::text(Role::System, system))?
        ],
    )?;
    Ok(id)
}

/// Replace the saved overrides of a session inside `tx`; none saved means the
/// row is removed.
fn write_overrides(tx: &Transaction<'_>, id: &str, overrides: &ProfileOverrides) -> Result<()> {
    if overrides.is_empty() {
        tx.execute("DELETE FROM session_overrides WHERE session_id=?1", [id])?;
    } else {
        tx.execute(
            "INSERT INTO session_overrides(session_id, overrides, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id) DO UPDATE SET overrides=excluded.overrides, updated_at=excluded.updated_at",
            params![id, serde_json::to_string(overrides)?, now()],
        )?;
    }
    Ok(())
}

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: row.get(0)?,
        title: row.get(1)?,
        profile: row.get(2)?,
        workspace: PathBuf::from(row.get::<_, String>(3)?),
        updated_at: row.get(4)?,
    })
}

impl SessionLocks for Store {
    type Guard = SessionGuard;

    fn lock(&self, id: &str) -> Result<SessionGuard> {
        // Validate before using an externally supplied ID in a filename.
        uuid::Uuid::parse_str(id).context("Invalid session ID")?;
        let file = private_lock_options().open(self.home.join(format!("{id}.lock")))?;
        file.try_lock_exclusive()
            .context("This session is already open in another Buildog process")?;
        Ok(SessionGuard { file })
    }
}

impl Store {
    pub(super) fn try_lock_session(&self, id: &str) -> Result<Option<SessionGuard>> {
        uuid::Uuid::parse_str(id).context("Invalid session ID")?;
        let file = private_lock_options().open(self.home.join(format!("{id}.lock")))?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(SessionGuard { file })),
            Err(error) if lock_contended(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn chat_sessions(
        &self,
        workspace: &Path,
        within: bool,
        offset: u32,
        archived: bool,
        search: &str,
    ) -> Result<Vec<ChatSession>> {
        ensure!(search.len() <= 256, "Chat search must be at most 256 bytes");
        // Session creation stores canonical paths. Preserve lookup of archived
        // sessions when their workspace has since been removed.
        let workspace = dunce::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        // Prefix match by path component, without LIKE escaping concerns. Stored
        // paths are canonical, so the boundary is the platform separator: a
        // chat under `C:\root\apps` follows `C:\root` with `\`, never `/`.
        let scope = if within {
            format!(
                "(s.workspace=?1 OR substr(s.workspace,1,length(?1)+1)=?1||'{}')",
                std::path::MAIN_SEPARATOR_STR
            )
        } else {
            "s.workspace=?1".to_owned()
        };
        let workspace_str = workspace.to_string_lossy();
        if search.is_empty() {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT s.id,s.title,s.profile,s.workspace,s.updated_at,COALESCE(m.archived,0)
                 FROM sessions s LEFT JOIN chat_metadata m ON m.session_id=s.id
                 WHERE {scope}
                   AND NOT EXISTS (SELECT 1 FROM subagent_sessions sa WHERE sa.session_id=s.id)
                   AND COALESCE(m.archived,0)=?2
                 ORDER BY s.updated_at DESC,s.id LIMIT 50 OFFSET ?3"
            ))?;
            let rows = stmt.query_map(params![workspace_str, archived, offset], |r| {
                Ok(ChatSession {
                    session: session_row(r)?,
                    archived: r.get(5)?,
                })
            })?;
            return Ok(rows.collect::<rusqlite::Result<_>>()?);
        }
        let mut stmt = self.conn.prepare(&format!(
            "SELECT s.id,s.title,s.profile,s.workspace,s.updated_at,COALESCE(m.archived,0)
             FROM sessions s LEFT JOIN chat_metadata m ON m.session_id=s.id
             WHERE {scope}
               AND NOT EXISTS (SELECT 1 FROM subagent_sessions sa WHERE sa.session_id=s.id)
               AND COALESCE(m.archived,0)=?2
               AND instr(lower(s.title || ' ' || s.id), lower(?3))>0
             ORDER BY s.updated_at DESC,s.id LIMIT 50 OFFSET ?4"
        ))?;
        let rows = stmt.query_map(params![workspace_str, archived, search, offset], |r| {
            Ok(ChatSession {
                session: session_row(r)?,
                archived: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

impl SessionProfileRepository for Store {
    fn save_session_profile(
        &mut self,
        id: &str,
        profile: &str,
        endpoint: &str,
        overrides: &ProfileOverrides,
    ) -> Result<()> {
        ensure!(
            !profile.trim().is_empty(),
            "Session profile cannot be empty"
        );
        let tx = self.journal_transaction()?;
        let updated = tx.execute(
            "UPDATE sessions SET profile=?1, endpoint=?2 WHERE id=?3",
            params![profile, endpoint, id],
        )?;
        ensure!(updated == 1, "Unknown session '{id}'");
        write_overrides(&tx, id, overrides)?;
        touch(&tx, id)?;
        tx.commit()?;
        // Best-effort WAL scrub: the saved overrides may have held a literal
        // that is now gone, but an active reader snapshot must not turn a
        // committed write into an error.
        let _ = self.scrub_wal()?;
        Ok(())
    }

    fn session_overrides(
        &self,
        id: &str,
        base: &Profile,
    ) -> Result<(ProfileOverrides, Vec<String>)> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT overrides FROM session_overrides WHERE session_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => ProfileOverrides::restore(&json, base),
            None => Ok((ProfileOverrides::default(), Vec::new())),
        }
    }
}

impl SessionRepository for Store {
    fn create(
        &mut self,
        title: &str,
        profile: &str,
        workspace: &Path,
        system: &str,
    ) -> Result<String> {
        let workspace =
            dunce::canonicalize(workspace).context("Session workspace does not exist")?;
        ensure!(workspace.is_dir(), "Session workspace must be a directory");
        let tx = self.journal_transaction()?;
        let id = insert_session(&tx, title, profile, &workspace, system)?;
        tx.commit()?;
        Ok(id)
    }

    fn resolve(&self, prefix: &str) -> Result<Session> {
        ensure!(!prefix.is_empty(), "Session ID prefix cannot be empty");
        let mut stmt = self.conn.prepare(
            "SELECT id,title,profile,workspace,updated_at FROM sessions WHERE substr(id,1,length(?1))=?1 LIMIT 2",
        )?;
        let matches = stmt
            .query_map([prefix], session_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match <[Session; 1]>::try_from(matches) {
            Ok([session]) => Ok(session),
            Err(matches) => bail!(
                "Session prefix must match exactly one session (matched {})",
                matches.len()
            ),
        }
    }

    fn sessions(&self) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id,s.title,s.profile,s.workspace,s.updated_at FROM sessions s
             WHERE NOT EXISTS (SELECT 1 FROM subagent_sessions sa WHERE sa.session_id=s.id)
             ORDER BY s.updated_at DESC",
        )?;
        let rows = stmt.query_map([], session_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn session(&self, id: &str) -> Result<Session> {
        uuid::Uuid::parse_str(id).context("Use a complete session ID")?;
        Ok(self.conn.query_row(
            "SELECT id,title,profile,workspace,updated_at FROM sessions WHERE id=?1",
            [id],
            session_row,
        )?)
    }

    fn session_endpoint(&self, id: &str) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT endpoint FROM sessions WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .unwrap_or_default())
    }

    fn create_subagent(
        &mut self,
        parent: &str,
        call_id: &str,
        title: &str,
        system: &str,
    ) -> Result<String> {
        ensure!(!call_id.is_empty(), "Subagent call ID is empty");
        let tx = self.journal_transaction()?;
        let (profile, workspace): (String, String) = tx
            .query_row(
                "SELECT profile,workspace FROM sessions WHERE id=?1",
                [parent],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .context("Parent session not found")?;
        let nested: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM subagent_sessions WHERE session_id=?1)",
            [parent],
            |r| r.get(0),
        )?;
        ensure!(!nested, "A subagent cannot start another subagent");
        let id = insert_session(&tx, title, &profile, &PathBuf::from(workspace), system)?;
        let started = now();
        tx.execute(
            "INSERT INTO subagent_sessions (session_id, parent_id, call_id, description, status, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, parent, call_id, title, SubagentStatus::Running.as_str(), started],
        )
        .context("This tool call already started a subagent")?;
        tx.commit()?;
        Ok(id)
    }

    fn is_subagent(&self, session: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM subagent_sessions WHERE session_id=?1)",
            [session],
            |r| r.get(0),
        )?)
    }
}

impl Reopen for Store {
    fn reopen(&self) -> Result<Self> {
        Self::open(&self.home)
    }
}

impl ChatListRepository for Store {
    fn chat_archived(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT archived FROM chat_metadata WHERE session_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    fn chat_sessions_page(
        &self,
        workspace: &Path,
        offset: u32,
        archived: bool,
        search: &str,
    ) -> Result<Vec<ChatSession>> {
        self.chat_sessions(workspace, false, offset, archived, search)
    }

    fn chat_sessions_within(
        &self,
        root: &Path,
        offset: u32,
        archived: bool,
        search: &str,
    ) -> Result<Vec<ChatSession>> {
        self.chat_sessions(root, true, offset, archived, search)
    }

    fn rename_chat(&mut self, id: &str, title: &str) -> Result<()> {
        ensure!(
            !title.trim().is_empty()
                && title.chars().count() <= 80
                && !title.chars().any(char::is_control),
            "Chat title must contain 1–80 characters without control characters"
        );
        let tx = self.journal_transaction()?;
        ensure!(
            tx.execute(
                "UPDATE sessions SET title=?2 WHERE id=?1",
                params![id, title.trim()]
            )? == 1,
            "Chat not found"
        );
        tx.commit()?;
        Ok(())
    }

    fn archive_chat(&mut self, id: &str, archived: bool) -> Result<()> {
        uuid::Uuid::parse_str(id).context("Use a complete session ID")?;
        let tx = self.journal_transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
            [id],
            |r| r.get(0),
        )?;
        ensure!(exists, "Chat not found");
        tx.execute(
            "INSERT INTO chat_metadata(session_id,archived) VALUES (?1,?2)
             ON CONFLICT(session_id) DO UPDATE SET archived=excluded.archived",
            params![id, archived],
        )?;
        tx.commit()?;
        Ok(())
    }
}
