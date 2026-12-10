//! Private database creation, connection lifetimes, and per-checkout index locks.
use super::{CodeIndexGuard, Store, private_lock_options};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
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

fn index_identity(scope: &str) -> Result<String> {
    ensure!(
        !scope.is_empty() && scope.len() <= 16 * 1024,
        "Invalid code index scope"
    );
    Ok(format!("{:x}", Sha256::digest(scope.as_bytes())))
}

fn open_index(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        crate::config::ensure_home(parent)?;
    }
    let options = private_database_options();
    match options.open(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(INDEX_BUSY_TIMEOUT)?;
    conn.execute_batch(&format!(
        "PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA journal_size_limit={INDEX_WAL_LIMIT_BYTES};"
    ))?;
    let mut version: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    ensure!(
        version <= 1,
        "Code index database was created by a newer Builder version; upgrade Builder"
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
            "Code index database was created by a newer Builder version; upgrade Builder"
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

impl Store {
    pub fn open(home: &Path) -> Result<Self> {
        crate::config::ensure_home(home)?;
        let path = home.join("builder.sqlite3");
        let options = private_database_options();
        // Seed a new database with private permissions; SQLite copies them to
        // its WAL and shm files. Never open an existing database here: POSIX
        // drops every advisory lock this process holds on a file whenever any
        // descriptor for it is closed, so opening and closing the file beside
        // a live SQLite connection released that connection's WAL-mode shared
        // lock. A second Builder process could then checkpoint and truncate the
        // WAL underneath it, and the next read failed with SQLITE_IOERR_SHORT_READ
        // ("disk I/O error: Error code 522 ... file truncated?").
        match options.open(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let mut conn = Connection::open(&path)?;
        conn.busy_timeout(JOURNAL_BUSY_TIMEOUT)?;
        conn.execute_batch(
            "PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;",
        )?;
        super::migrations::migrate(&mut conn)?;
        let journal_mode: String =
            conn.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))?;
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
    /// recycled by a later checkpoint and never zeroed.
    pub(super) fn scrub_wal(&self) -> Result<()> {
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    fn index_path(&self, scope: &str, extension: &str) -> Result<PathBuf> {
        Ok(self
            .home
            .join(INDEX_DIR)
            .join(format!("{}.{extension}", index_identity(scope)?)))
    }

    /// The checkout's derived index connection. A rebuildable sidecar must
    /// never make the authoritative journal unavailable: failure to open is
    /// reported to the caller, which degrades, and the next use retries.
    pub(super) fn index(&self, scope: &str) -> Result<RefMut<'_, Connection>> {
        let mut indexes = self
            .indexes
            .try_borrow_mut()
            .context("Code index connection is already in use")?;
        if !indexes.contains_key(scope) {
            let path = self.index_path(scope, "sqlite3")?;
            let connection = open_index(&path).context("Derived code index unavailable")?;
            indexes.insert(scope.to_owned(), connection);
        }
        Ok(RefMut::map(indexes, |indexes| {
            indexes
                .get_mut(scope)
                .expect("index connection opened above")
        }))
    }

    /// Nonblocking: `None` means another holder is writing this checkout's
    /// index, and callers continue on the last published generation.
    pub fn try_code_index_lock(&self, scope: &str) -> Result<Option<CodeIndexGuard>> {
        let path = self.index_path(scope, "lock")?;
        if let Some(parent) = path.parent() {
            crate::config::ensure_home(parent)?;
        }
        let file = private_lock_options().open(path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(CodeIndexGuard {
                file,
                scope: scope.to_owned(),
            })),
            Err(error) if super::lock_contended(&error) => Ok(None),
            Err(error) => Err(error).context("Could not acquire code index maintenance lock"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Profile;
    use crate::domain::session::SessionRepository;

    /// Every file of the journal (database, WAL, shared-memory index) as bytes.
    fn journal_bytes(home: &Path) -> Vec<(String, Vec<u8>)> {
        ["builder.sqlite3", "builder.sqlite3-wal"]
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
            let other = Connection::open(home.path().join("builder.sqlite3")).unwrap();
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
        let (_, dropped) = store
            .restore_session_overrides(&session, "local", &Profile::default())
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
        let path = home.path().join("builder.sqlite3");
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
}
