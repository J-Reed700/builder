//! Session creation, lookup, and lifetime ownership.
use super::{Session, SessionGuard, Store, now, private_lock_options, touch};
use crate::config::{Profile, ProfileOverrides};
use crate::domain::protocol::{Message, Role};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use rusqlite::{OptionalExtension, Transaction, params};
use std::path::{Path, PathBuf};

pub(super) fn insert_session(
    tx: &Transaction<'_>,
    title: &str,
    profile: &str,
    workspace: &Path,
    system: &str,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO sessions(id, title, profile, workspace, updated_at) VALUES (?1,?2,?3,?4,?5)",
        params![
            id,
            title.chars().take(80).collect::<String>(),
            profile,
            workspace.to_string_lossy(),
            now()
        ],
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

impl Store {
    pub fn create(
        &mut self,
        title: &str,
        profile: &str,
        workspace: &Path,
        system: &str,
    ) -> Result<String> {
        let workspace = workspace
            .canonicalize()
            .context("Session workspace does not exist")?;
        ensure!(workspace.is_dir(), "Session workspace must be a directory");
        let tx = self.journal_transaction()?;
        let id = insert_session(&tx, title, profile, &workspace, system)?;
        tx.commit()?;
        Ok(id)
    }
    pub fn lock(&self, id: &str) -> Result<SessionGuard> {
        // Validate before using an externally supplied ID in a filename.
        uuid::Uuid::parse_str(id).context("Invalid session ID")?;
        let file = private_lock_options().open(self.home.join(format!("{id}.lock")))?;
        file.try_lock_exclusive()
            .context("This session is already open in another Builder process")?;
        Ok(SessionGuard { file })
    }
    pub fn resolve(&self, prefix: &str) -> Result<Session> {
        let matches: Vec<_> = self
            .sessions_where("")?
            .into_iter()
            .filter(|s| s.id.starts_with(prefix))
            .collect();
        ensure!(
            matches.len() == 1,
            "Session prefix must match exactly one session (matched {})",
            matches.len()
        );
        Ok(matches.into_iter().next().unwrap())
    }
    /// User conversations, newest first. Subagent child sessions are
    /// excluded; `resolve` still finds them by ID for export and inspection.
    pub fn sessions(&self) -> Result<Vec<Session>> {
        self.sessions_where("WHERE id NOT IN (SELECT session_id FROM subagent_sessions)")
    }
    fn sessions_where(&self, filter: &str) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id,title,profile,workspace,updated_at FROM sessions {filter} ORDER BY updated_at DESC"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(Session {
                id: r.get(0)?,
                title: r.get(1)?,
                profile: r.get(2)?,
                workspace: PathBuf::from(r.get::<_, String>(3)?),
                updated_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Save a session's profile with the overrides that belong to it, as one
    /// change: `builder resume` finds either the old profile with its old
    /// overrides or the new profile with the new ones, never one profile with
    /// the other's overrides. Every write names the profile, so an override
    /// cannot be stored against one the session has left. Only the session's
    /// own overrides are saved (see [`ProfileOverrides`]).
    ///
    /// `endpoint` is the server the profile points at ([`Profile::endpoint_key`]); a
    /// resume compares it with the profile as the config has it then.
    pub fn save_session_profile(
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
        // The saved overrides may have held a literal that is now gone.
        self.scrub_wal()
    }

    /// The endpoint a session's profile pointed at when it was last saved
    /// ([`Profile::endpoint_key`]), or empty when it was saved before that was kept.
    pub fn session_endpoint(&self, id: &str) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT endpoint FROM sessions WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .unwrap_or_default())
    }

    /// Load persisted runtime overrides for a session against the profile they
    /// will apply to, or empty defaults if none. An override that no longer
    /// validates is dropped, not fatal: the second value describes each one so
    /// the caller can tell the user.
    pub fn session_overrides(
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

    /// [`Self::session_overrides`] for resuming a session: when entries were
    /// dropped, the saved row is rewritten with what was kept (or deleted when
    /// nothing was), so the same warning is not repeated on every resume.
    pub fn restore_session_overrides(
        &mut self,
        id: &str,
        profile: &str,
        base: &Profile,
    ) -> Result<(ProfileOverrides, Vec<String>)> {
        let (restored, dropped) = self.session_overrides(id, base)?;
        if !dropped.is_empty() {
            self.save_session_profile(id, profile, &base.endpoint_key(), &restored)?;
        }
        Ok((restored, dropped))
    }
}
