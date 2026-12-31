//! Import of the pre-rename `builder.sqlite3` journal, for `buildog migrate`.
//!
//! SQLite's backup API reads one consistent snapshot, so a Builder that is
//! still running cannot leave a torn copy, and it replaces an open destination
//! through SQLite's own locks rather than by swapping the file under it.
use super::database::ensure_private_file;
use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub const LEGACY_JOURNAL: &str = "builder.sqlite3";
const JOURNAL: &str = "buildog.sqlite3";
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, Default)]
pub struct ImportOptions {
    /// Report what would happen without writing anything.
    pub dry_run: bool,
    /// Replace a journal that already holds chats, schedules or memories.
    pub force: bool,
    /// Delete the old journal once its copy has been checked.
    pub remove_old: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyImport {
    /// There is no old journal.
    Missing,
    /// This path is a link, which is never followed.
    Symlink(PathBuf),
    /// The current journal has content of its own and was left alone.
    Kept(PathBuf),
    Imported {
        from: PathBuf,
        to: PathBuf,
    },
}

/// Copy the old journal in `old_home` into `new_home`. A current journal that
/// holds nothing yet, as one start of Buildog leaves behind, is replaced.
pub fn import_legacy_journal(
    old_home: &Path,
    new_home: &Path,
    options: ImportOptions,
) -> Result<LegacyImport> {
    let from = old_home.join(LEGACY_JOURNAL);
    let to = new_home.join(JOURNAL);
    for path in [&from, &to] {
        if path.is_symlink() {
            return Ok(LegacyImport::Symlink(path.clone()));
        }
    }
    if !from.is_file() {
        return Ok(LegacyImport::Missing);
    }
    if to.is_file() && !options.force && holds_content(&to)? {
        return Ok(LegacyImport::Kept(to));
    }
    if !options.dry_run {
        let old = open(&from)?;
        if options.remove_old {
            claim(&old).with_context(|| {
                format!(
                    "{} is in use. Close Builder everywhere, including its background services, then run this again",
                    from.display()
                )
            })?;
        }
        builder_config::ensure_home(new_home)?;
        ensure_private_file(&to)?;
        let mut new = open(&to)?;
        copy(&old, &mut new)
            .with_context(|| format!("Cannot copy {} to {}", from.display(), to.display()))?;
        if options.remove_old {
            let state: String = new.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
            ensure!(
                state == "ok",
                "The copy of {} is damaged ({state}); the original was kept",
                from.display()
            );
            drop(old);
            for suffix in ["", "-wal", "-shm"] {
                let path = old_home.join(format!("{LEGACY_JOURNAL}{suffix}"));
                match fs::remove_file(&path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error)
                            .with_context(|| format!("Cannot remove {}", path.display()));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(LegacyImport::Imported { from, to })
}

fn open(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Cannot open {}", path.display()))?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

/// Whether the journal has anything a person would miss.
fn holds_content(path: &Path) -> Result<bool> {
    let conn = open(path)?;
    for (table, rows) in [
        ("messages", "json_extract(body,'$.role')='user'"),
        ("schedules", "1"),
        ("memories", "1"),
    ] {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if exists
            && conn.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {rows})"),
                [],
                |row| row.get(0),
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Lock everyone else out of the journal until `conn` closes. Leaving WAL mode
/// needs the only connection there is, so this fails while a Builder has the
/// journal open, even an idle one. WAL mode is then restored, which Builder
/// requires of a journal it opens.
fn claim(conn: &Connection) -> Result<()> {
    conn.query_row("PRAGMA locking_mode=EXCLUSIVE", [], |_| Ok(()))?;
    for mode in ["delete", "wal"] {
        let now: String =
            conn.query_row(&format!("PRAGMA journal_mode={mode}"), [], |row| row.get(0))?;
        ensure!(now.eq_ignore_ascii_case(mode), "the journal is locked");
    }
    Ok(())
}

fn copy(old: &Connection, new: &mut Connection) -> Result<()> {
    let backup = Backup::new(old, new)?;
    ensure!(
        backup.step(-1)? == StepResult::Done,
        "a journal is busy; close Builder and Buildog, then run this again"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use builder_core::domain::{
        protocol::{Message, Role},
        session::{JournalRepository, SessionRepository},
    };

    /// An old journal with one chat in it, and the store that has it open.
    fn legacy(home: &Path, title: &str) -> Store {
        let mut store = Store::open(home).unwrap();
        let id = store.create(title, "local", home, "system").unwrap();
        store
            .append(&id, &Message::text(Role::User, "hello"))
            .unwrap();
        drop(store);
        fs::rename(home.join(JOURNAL), home.join(LEGACY_JOURNAL)).unwrap();
        // Hold it open as a running Builder would, with rows still in the WAL.
        let conn = Connection::open(home.join(LEGACY_JOURNAL)).unwrap();
        conn.execute_batch("PRAGMA wal_autocheckpoint=0; UPDATE sessions SET title=title;")
            .unwrap();
        let mut store = Store::open(tempfile::tempdir().unwrap().path()).unwrap();
        store.conn = conn;
        store
    }

    fn titles(home: &Path) -> Vec<String> {
        let store = Store::open(home).unwrap();
        let mut rows = store.conn.prepare("SELECT title FROM sessions").unwrap();
        rows.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    const MOVE: ImportOptions = ImportOptions {
        dry_run: false,
        force: false,
        remove_old: true,
    };

    #[test]
    fn a_journal_in_use_is_copied_whole_but_never_moved() {
        let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let running = legacy(old.path(), "old chat");
        running
            .conn
            .execute("UPDATE sessions SET title='only in the WAL'", [])
            .unwrap();

        let refused = import_legacy_journal(old.path(), new.path(), MOVE).unwrap_err();
        assert!(format!("{refused:#}").contains("in use"), "{refused:#}");
        assert!(!new.path().join(JOURNAL).exists());

        let preview = ImportOptions {
            dry_run: true,
            ..Default::default()
        };
        let imported = LegacyImport::Imported {
            from: old.path().join(LEGACY_JOURNAL),
            to: new.path().join(JOURNAL),
        };
        assert_eq!(
            import_legacy_journal(old.path(), new.path(), preview).unwrap(),
            imported
        );
        assert!(!new.path().join(JOURNAL).exists());

        assert_eq!(
            import_legacy_journal(old.path(), new.path(), Default::default()).unwrap(),
            imported
        );
        assert_eq!(titles(new.path()), ["only in the WAL"]);

        // The running Builder goes on, and once it closes the move works.
        running
            .conn
            .execute("UPDATE sessions SET title='later'", [])
            .unwrap();
        drop(running);
        let forced = ImportOptions {
            force: true,
            ..MOVE
        };
        import_legacy_journal(old.path(), new.path(), forced).unwrap();
        assert_eq!(titles(new.path()), ["later"]);
        for suffix in ["", "-wal", "-shm"] {
            assert!(
                !old.path()
                    .join(format!("{LEGACY_JOURNAL}{suffix}"))
                    .exists()
            );
        }
        assert_eq!(
            import_legacy_journal(old.path(), new.path(), MOVE).unwrap(),
            LegacyImport::Missing
        );
    }

    #[test]
    fn an_empty_journal_is_replaced_and_one_with_chats_is_kept() {
        let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        drop(legacy(old.path(), "old chat"));
        // What starting Buildog before migrating leaves: a journal, no chats.
        let mut store = Store::open(new.path()).unwrap();
        import_legacy_journal(old.path(), new.path(), Default::default()).unwrap();
        assert_eq!(titles(new.path()), ["old chat"]);

        let id = store
            .create("new chat", "local", new.path(), "system")
            .unwrap();
        store.append(&id, &Message::text(Role::User, "hi")).unwrap();
        assert_eq!(
            import_legacy_journal(old.path(), new.path(), MOVE).unwrap(),
            LegacyImport::Kept(new.path().join(JOURNAL))
        );
        assert_eq!(titles(new.path()).len(), 2);
        assert!(old.path().join(LEGACY_JOURNAL).exists());
    }

    #[test]
    fn a_home_that_was_kept_is_migrated_in_place() {
        let home = tempfile::tempdir().unwrap();
        drop(legacy(home.path(), "old chat"));
        import_legacy_journal(home.path(), home.path(), MOVE).unwrap();
        assert_eq!(titles(home.path()), ["old chat"]);
        assert!(!home.path().join(LEGACY_JOURNAL).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_journal_is_not_followed() {
        let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let link = old.path().join(LEGACY_JOURNAL);
        std::os::unix::fs::symlink(new.path().join("elsewhere"), &link).unwrap();
        assert_eq!(
            import_legacy_journal(old.path(), new.path(), MOVE).unwrap(),
            LegacyImport::Symlink(link)
        );
    }
}
