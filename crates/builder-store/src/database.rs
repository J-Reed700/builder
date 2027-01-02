//! Private database creation, connection lifetimes, and the per-checkout index
//! databases and their lock files.
use super::Store;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::{
    cell::{RefCell, RefMut},
    fs::File,
    path::{Path, PathBuf},
    time::Duration,
};

const JOURNAL_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
// Each checkout index has exactly one writer (its CodeIndexGuard holder), so
// a busy wait only covers first-open initialization races between processes.
const INDEX_BUSY_TIMEOUT: Duration = Duration::from_secs(2);
// A full generation publish is one transaction, so the WAL briefly reaches the
// size of that generation. Truncate it back after each checkpoint reset rather
// than retaining the high-water mark indefinitely.
const INDEX_WAL_LIMIT_BYTES: i64 = 64 * 1024 * 1024;
const INDEX_DIR: &str = "code-index";
const LEGACY_SHARED_INDEX: &str = "builder-index.sqlite3";
const MAX_OPEN_INDEXES: usize = 16;
const WAL_SCRUB_BUSY_TIMEOUT: Duration = Duration::from_millis(50);

/// Attempt a single `PRAGMA wal_checkpoint(TRUNCATE)` with a short bounded
/// busy timeout so best-effort WAL scrubbing never stalls callers, then restore
/// `JOURNAL_BUSY_TIMEOUT`. Returns `Ok(true)` when the WAL was fully truncated
/// (`busy == 0`) and `Ok(false)` when another reader holds a snapshot.
pub(super) fn checkpoint_truncate(conn: &Connection) -> Result<bool> {
    let _ = conn.busy_timeout(WAL_SCRUB_BUSY_TIMEOUT);
    let result = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        let busy: i64 = row.get(0)?;
        Ok(busy == 0)
    });
    let _ = conn.busy_timeout(JOURNAL_BUSY_TIMEOUT);
    Ok(result?)
}

fn private_database_options() -> std::fs::OpenOptions {
    let mut options = File::options();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Seed a new database file with private permissions without ever opening an
/// existing database path: POSIX drops every advisory lock this process holds
/// on a file whenever any descriptor for it is closed, so opening and closing
/// the file beside a live SQLite connection would release that connection's
/// WAL-mode shared lock. A second Builder process could then checkpoint and
/// truncate the WAL underneath it, causing `SQLITE_IOERR_SHORT_READ`.
pub(super) fn ensure_private_file(path: &Path) -> Result<()> {
    match private_database_options().open(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn index_identity(scope: &str) -> Result<String> {
    ensure!(
        !scope.is_empty() && scope.len() <= 16 * 1024,
        "Invalid code index scope"
    );
    Ok(format!("{:x}", Sha256::digest(scope.as_bytes())))
}

fn open_index(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        builder_config::ensure_home(parent)?;
    }
    ensure_private_file(path)?;
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(INDEX_BUSY_TIMEOUT)?;
    conn.execute_batch(&format!(
        "PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA journal_size_limit={INDEX_WAL_LIMIT_BYTES};"
    ))?;
    let mut version: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    ensure!(
        version <= 1,
        "Code index database was created by a newer Buildog version; upgrade Buildog"
    );
    if version == 0 {
        // journal_mode cannot change inside a transaction. It is established
        // once before any index rows exist; later opens only read the version
        // and therefore do not contend with an active background writer.
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        version = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        ensure!(
            version <= 1,
            "Code index database was created by a newer Buildog version; upgrade Buildog"
        );
        if version == 0 {
            tx.execute_batch(super::code_index::SCHEMA)?;
            tx.execute_batch(super::code_index::TELEMETRY_SCHEMA)?;
            tx.execute_batch(super::code_index::HISTORY_SCHEMA)?;
            tx.execute_batch(super::code_index::GRAPH_SCHEMA)?;
            tx.execute_batch("PRAGMA user_version=1;")?;
        }
        tx.commit()?;
    }
    let journal_mode: String =
        conn.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))?;
    ensure!(
        journal_mode.eq_ignore_ascii_case("wal"),
        "Code index database is not in WAL mode"
    );
    Ok(conn)
}

/// Say which file could not be opened. Only a file SQLite finds broken is one
/// to move away: one that is locked or unreadable for now still holds the chats.
fn wrap_open_error(path: &Path, error: anyhow::Error) -> anyhow::Error {
    let broken = matches!(
        error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code),
        Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt)
    );
    let path = path.display();
    error.context(if broken {
        format!(
            "Could not open Buildog database at {path}: the file is damaged. Back up {path} (and any -wal/-shm files), then move it away to start fresh."
        )
    } else {
        format!("Could not open Buildog database at {path}")
    })
}

impl Store {
    pub fn open(home: &Path) -> Result<Self> {
        builder_config::ensure_home(home)?;
        let path = home.join("buildog.sqlite3");
        ensure_private_file(&path)?;
        let mut conn =
            Connection::open(&path).map_err(|error| wrap_open_error(&path, error.into()))?;
        conn.busy_timeout(JOURNAL_BUSY_TIMEOUT)
            .map_err(|error| wrap_open_error(&path, error.into()))?;
        conn.execute_batch(
            "PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;",
        )
        .map_err(|error| wrap_open_error(&path, error.into()))?;
        super::migrations::migrate(&mut conn).map_err(|error| wrap_open_error(&path, error))?;
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
            .map_err(|error| wrap_open_error(&path, error.into()))?;
        ensure!(
            journal_mode.eq_ignore_ascii_case("wal"),
            "Authoritative journal is not in WAL mode"
        );
        // Releases before per-checkout indexes shared one database across
        // every repository and process, so one checkout's bulk publish locked
        // out another's foreground reads and writes. The data is derived and
        // rebuilt per checkout on first use. Removal is best-effort: an older
        // process keeps its open descriptors until it exits.
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(home.join(format!("{LEGACY_SHARED_INDEX}{suffix}")));
        }
        Ok(Self {
            conn,
            indexes: RefCell::default(),
            home: home.into(),
        })
    }

    /// Fold the WAL into the database and truncate it, so a literal the journal
    /// just overwrote or deleted is not left in the log, which is otherwise only
    /// recycled by a later checkpoint and never zeroed. Returns `Ok(true)` when
    /// truncated and `Ok(false)` when another reader currently holds a snapshot.
    pub(super) fn scrub_wal(&self) -> Result<bool> {
        checkpoint_truncate(&self.conn)
    }

    pub(super) fn index_path(&self, scope: &str, extension: &str) -> Result<PathBuf> {
        Ok(self
            .home
            .join(INDEX_DIR)
            .join(format!("{}.{extension}", index_identity(scope)?)))
    }

    /// The checkout's derived index connection. A rebuildable sidecar must
    /// never make the authoritative journal unavailable: failure to open is
    /// reported to the caller, which degrades, and the next use retries.
    pub(super) fn index(&self, scope: &str) -> Result<RefMut<'_, Connection>> {
        let mut pool = self
            .indexes
            .try_borrow_mut()
            .context("Code index connection is already in use")?;
        let tick = pool.next_tick();
        if let Some((_, last_used)) = pool.connections.get_mut(scope) {
            *last_used = tick;
        } else {
            if pool.connections.len() >= MAX_OPEN_INDEXES
                && let Some(evict) = pool
                    .connections
                    .iter()
                    .min_by_key(|(_, (_, last_used))| *last_used)
                    .map(|(key, _)| key.clone())
            {
                pool.connections.remove(&evict);
            }
            let path = self.index_path(scope, "sqlite3")?;
            let connection = open_index(&path).context("Derived code index unavailable")?;
            pool.connections
                .insert(scope.to_owned(), (connection, tick));
        }
        Ok(RefMut::map(pool, |pool| {
            &mut pool
                .connections
                .get_mut(scope)
                .expect("index connection opened above")
                .0
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{Profile, SessionProfileRepository};
    use builder_core::domain::session::SessionRepository;

    /// Every file of the journal (database, WAL, shared-memory index) as bytes.
    fn journal_bytes(home: &Path) -> Vec<(String, Vec<u8>)> {
        ["buildog.sqlite3", "buildog.sqlite3-wal"]
            .iter()
            .map(|name| {
                let bytes = std::fs::read(home.join(name)).unwrap_or_default();
                (name.to_string(), bytes)
            })
            .collect()
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }

    /// A value inserted, rewritten and then dropped from the session journal (a
    /// legacy header literal dropped on resume) is in neither the database file
    /// nor its WAL afterwards.
    #[test]
    fn a_secret_the_journal_deletes_is_in_neither_the_database_nor_the_wal() {
        const FIRST: &str = "legacy-literal-first-6c1f0d";
        const SECOND: &str = "legacy-literal-second-b27e94";
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("scrub", "local", home.path(), "system")
            .unwrap();
        {
            let other = Connection::open(home.path().join("buildog.sqlite3")).unwrap();
            other.execute_batch("PRAGMA secure_delete=ON;").unwrap();
            let write = |literal: &str| {
                other
                    .execute(
                        "INSERT OR REPLACE INTO session_overrides(session_id, overrides, updated_at) VALUES (?1, ?2, 'now')",
                        rusqlite::params![
                            &session,
                            format!(
                                r#"{{"entries":{{"retired_setting":{{"action":"set","value":"{literal}"}}}}}}"#
                            )
                        ],
                    )
                    .unwrap();
            };
            write(FIRST);
            write(SECOND);
        }
        assert!(
            journal_bytes(home.path())
                .iter()
                .any(|(_, bytes)| contains(bytes, SECOND)),
            "the fixture never reached the journal"
        );
        // Every entry is dropped on resume, so the row is deleted.
        let base = Profile::default();
        let (kept, dropped) = store.session_overrides(&session, &base).unwrap();
        store
            .save_session_profile(&session, "local", &base.endpoint_key(), &kept)
            .unwrap();
        assert_eq!(dropped.len(), 1);
        for (name, bytes) in journal_bytes(home.path()) {
            for literal in [FIRST, SECOND] {
                assert!(!contains(&bytes, literal), "{literal} is still in {name}");
            }
        }
    }

    /// Pages freed before `secure_delete` was on are cleared by the one-time
    /// `VACUUM` the upgrade runs.
    #[test]
    fn upgrading_clears_what_an_older_journal_left_in_free_pages() {
        const LEGACY: &str = "legacy-free-page-literal-4d9a71";
        let home = tempfile::tempdir().unwrap();
        drop(Store::open(home.path()).unwrap());
        let path = home.path().join("buildog.sqlite3");
        {
            let old = Connection::open(&path).unwrap();
            old.execute_batch("PRAGMA secure_delete=OFF;").unwrap();
            old.execute(
                "INSERT INTO sessions(id,title,profile,workspace,updated_at) VALUES ('s',?1,'p','w','now')",
                [LEGACY],
            )
            .unwrap();
            old.execute("DELETE FROM sessions WHERE id='s'", [])
                .unwrap();
            old.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
            // The journal as a release before this one left it.
            old.execute_batch("PRAGMA user_version=19;").unwrap();
        }
        assert!(
            contains(&std::fs::read(&path).unwrap(), LEGACY),
            "the fixture left nothing in a free page"
        );
        drop(Store::open(home.path()).unwrap());
        for (name, bytes) in journal_bytes(home.path()) {
            assert!(!contains(&bytes, LEGACY), "still in {name}");
        }
    }

    #[test]
    fn scrub_wal_surfaces_busy_checkpoint_and_indexes_pool_is_bounded() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        // Open more scopes than MAX_OPEN_INDEXES and confirm eviction caps FD count.
        for idx in 0..(MAX_OPEN_INDEXES + 5) {
            let scope = format!("scope-{idx}");
            let _conn = store.index(&scope).unwrap();
        }
        assert!(
            store.indexes.borrow().connections.len() <= MAX_OPEN_INDEXES,
            "index pool grew past {MAX_OPEN_INDEXES}: {}",
            store.indexes.borrow().connections.len()
        );

        // Hold an active read transaction on a second connection so TRUNCATE reports busy=1.
        let id = store.create("wal", "local", home.path(), "system").unwrap();
        let reader = Connection::open(home.path().join("buildog.sqlite3")).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        // Write a new WAL frame while the reader holds the older snapshot.
        let _ = store.create("wal-2", "local", home.path(), &id).unwrap();
        // Busy checkpoint reports `Ok(false)` quickly without failing committed writes.
        assert!(!store.scrub_wal().unwrap());
        let base = Profile::default();
        store
            .save_session_profile(
                &id,
                "local",
                &base.endpoint_key(),
                &builder_config::ProfileOverrides::default(),
            )
            .unwrap();
        reader.execute_batch("COMMIT;").unwrap();
        // Once the reader finishes, scrub_wal truncates and reports `Ok(true)`.
        assert!(store.scrub_wal().unwrap());
    }

    #[test]
    fn corrupt_database_reports_path_and_recovery_tip() {
        let home = tempfile::tempdir().unwrap();
        let db_path = home.path().join("buildog.sqlite3");
        std::fs::write(&db_path, b"not a valid sqlite database").unwrap();
        let err = Store::open(home.path()).err().unwrap();
        let msg = format!("{err:#}");
        assert!(msg.contains(&db_path.display().to_string()), "{msg}");
        assert!(msg.contains("Back up"), "{msg}");
    }

    #[test]
    fn a_locked_database_is_not_called_damaged() {
        let locked = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        );
        let msg = format!(
            "{:#}",
            wrap_open_error(Path::new("chats.db"), locked.into())
        );
        assert!(
            msg.contains("chats.db") && !msg.contains("Back up"),
            "{msg}"
        );
    }
}
